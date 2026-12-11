"""Auto-start: the first queued job of a printer starts by itself when it has auto_start on and the printer is free.

It waits while a condition is unmet (printer busy, AMS drying, nozzle, filament or build plate mismatch) and says why on
the job (auto_wait). Before a print it takes a fresh camera frame and asks a vision model (a Home Assistant AI task)
whether the plate is empty and which kind of build plate it is (stored when the model is sure). Any answer but "empty", or an error, holds the job (auto_hold), asks the printer's admins
once and checks the plate again every 5 minutes. A failed start holds the job until a person acts.
"""
import http.client
import json
import os
import re
import sys
import threading
import time
import zipfile

import filament
import files
from queue_engine import START_STATUS_AGE, STARTABLE, QueueError

IMAGE_KEEP = 20  # plate check frames kept per printer
FRAME_TIMEOUT = 120  # minting plus the first keyframe can take a minute
REREAD_EVERY = 600  # seconds between tray re-reads per printer; a read moves the AMS
LIGHT_SETTLE = 3  # seconds for the camera's exposure after the chamber light comes on
RECHECK_EVERY = 300  # seconds between plate checks while the plate is taken or the model is unsure
BED_NAMES = {"cool_plate": "Cool Plate", "eng_plate": "Engineering Plate", "hot_plate": "High Temp Plate",
             "textured_plate": "Textured PEI Plate", "supertack_plate": "Supertack Plate"}
PLATE_TYPES = {"textured_pei": "Textured PEI Plate", "high_temp": "High Temp Plate", "cool_plate": "Cool Plate",
               "engineering": "Engineering Plate", "supertack": "Supertack Plate"}  # the model's answer -> the registry's name
PROMPT = (
    "This is a frame from the chamber camera of a 3D printer, taken just before a new print starts. Decide if the "
    "build plate (the flat sheet on the bed) is free of objects that the nozzle or the new print could hit. Only "
    "count an object of print size: a finished print or part, a tool, a scraper, a tangle of filament, or a purge "
    "blob or piece about the size of a fingertip or larger. Ignore dust, specks, small crumbs, thin strings, faint "
    "marks, residue, scratches, reflections and the logo or grid printed on the sheet: answer empty when that is all "
    "there is. Answer not_empty when you see an object of print size on the plate. Answer unsure only when a part of "
    "the plate large enough to hide such an object cannot be seen (too dark, covered, out of frame); a slightly "
    "blurred or partly hidden edge alone is not a reason. Also say which kind of build plate this is. First read the "
    "printed plate name or marking on the sheet (often near an edge or corner), then judge the surface. "
    "Textured PEI has a pebbled, powder-coated grain that sparkles with many tiny highlights; a smooth PEI sheet "
    "(marked smooth or high temp) is high_temp. Cool, engineering and supertack plates are told apart by their printed "
    "name. Give the confidence high only when you read the name, or for the unmistakable textured PEI grain; a smooth "
    "sheet without a readable name is medium at most. Answer unsure when neither the name nor the surface decides it.")
STRUCTURE = {
    "plate": {"description": "empty, not_empty or unsure", "required": True,
              "selector": {"select": {"options": ["empty", "not_empty", "unsure"]}}},
    "plate_type": {"description": "the kind of build plate on the bed", "required": True,
                   "selector": {"select": {"options": list(PLATE_TYPES) + ["unsure"]}}},
    "plate_confidence": {"description": "how sure you are of plate_type", "required": True,
                         "selector": {"select": {"options": ["high", "medium", "low"]}}},
    "plate_reason": {"description": "one short sentence: the printed name you read, or what the surface looks like", "required": True,
                     "selector": {"text": {}}},
    "reason": {"description": "one short sentence on what you see on the plate", "required": True, "selector": {"text": {}}},
}
# Asked instead of the plain structure when parts of earlier prints stay on the plate on purpose.
BARE = {"description": "yes: the plate is completely free, the listed parts too. no: any listed part is still there",
        "required": True, "selector": {"select": {"options": ["yes", "no"]}}}


def leftover_prompt(parts, bed):
    """PROMPT plus the parts that stay on purpose, each by position in words and mm. x = 0 is the plate's left edge,
    y = 0 its front edge, seen from the printer front."""
    xs, ys = [p[0] for p in bed], [p[1] for p in bed]
    x0, y0, w, d = min(xs), min(ys), max(xs) - min(xs), max(ys) - min(ys)
    jobs = {}  # one entry per earlier print: its objects stand close together
    for part in parts:
        jobs.setdefault(part.get("job_id"), []).append(part)
    lines = []
    for k, group in enumerate(jobs.values(), 1):
        hx, hy = [p[0] for g in group for p in g["hull"]], [p[1] for g in group for p in g["hull"]]
        cx, cy = (min(hx) + max(hx)) / 2 - x0, (min(hy) + max(hy)) / 2 - y0
        where = place(cx, cy, w, d)
        lines.append("%d. %s: %s, centre %d mm from the left edge and %d mm from the front edge, %d mm wide, %d mm deep, %d mm tall"
                     % (k, group[0]["name"], where, cx, cy, max(hx) - min(hx), max(hy) - min(hy), max(g["z"] for g in group)))
    return (PROMPT + " Parts of earlier prints stay on the plate on purpose; do not count them as objects. The plate is %d mm wide "
            "(x) and %d mm deep (y); x = 0 is the left edge and y = 0 the front edge, seen from the printer front. The parts: "
            "%s. Answer empty when nothing else of print size is on the plate. Set bare to yes only when the plate is completely "
            "free, these parts included." % (w, d, "; ".join(lines)))


def place(cx, cy, w, d):
    """A place on the plate in words, seen from the printer front: "at the back right", "in the middle"."""
    side = "left" if cx < w / 3 else "right" if cx > 2 * w / 3 else "middle"
    depth = "front" if cy < d / 3 else "back" if cy > 2 * d / 3 else "middle"
    return "in the middle" if side == depth == "middle" else "at the " + " ".join(x for x in (depth, side) if x != "middle")


FAILED_PROMPT = (
    "This is a frame from the chamber camera of a 3D printer during a print with several objects. The printer's own "
    "camera check reported a possible failure, such as spaghetti (loose strands of filament), an object that came loose "
    "or moved, or a blob on the nozzle. The plate is %d mm wide (x) and %d mm deep (y); x = 0 is the left edge and y = 0 "
    "the front edge, seen from the printer front. The camera looks at the plate from the front. The objects: %s. "
    "Name the objects that are failing or caused the failure, by their numbers, comma separated, or none when every "
    "object looks fine. Name an object only when you see the failure at its place.")
FAILED_STRUCTURE = {
    "failed": {"description": "numbers of the failing objects, comma separated, or none", "required": True, "selector": {"text": {}}},
    "reason": {"description": "one short sentence on what you see", "required": True, "selector": {"text": {}}},
}


def log(msg):
    print("druckwerk: auto-start: " + msg, file=sys.stderr, flush=True)


def slice_bed(path):
    """The build plate a .gcode.3mf was sliced for ("High Temp Plate"), or None."""
    try:
        with zipfile.ZipFile(path) as z:
            s = json.loads(files.read_member(z, "Metadata/project_settings.config", files.CONFIG_MAX))
        return s.get("curr_bed_type") or None if isinstance(s, dict) else None
    except (OSError, KeyError, ValueError, zipfile.BadZipFile):
        return None


class AutoStart:
    def __init__(self, app):
        self.app = app
        self.running = set()  # serials with a check under way; a check takes up to two minutes
        self.lock = threading.Lock()
        self.reread_at = {}  # serial -> time of the last tray re-read

    def tick(self):
        """From the app's ticker: start a check thread for each printer whose first job may start by itself."""
        for p in self.app.registry.all():
            serial = p["serial"]
            with self.lock:
                if serial in self.running:
                    continue
            try:
                job = self.candidate(serial)
            except Exception as e:  # noqa: BLE001 - one printer's error must not stop the others
                log("%s: %s" % (serial, e))
                continue
            if job:
                with self.lock:
                    self.running.add(serial)
                threading.Thread(target=self.run, args=(serial, job["id"]), name="druckwerk-autostart", daemon=True).start()

    def candidate(self, serial):
        q = self.app.queue
        with q.lock:
            if q._busy(serial):
                return None
            job = q.next_for(serial)
            if not job or not job.get("auto_start"):
                return None
            due = job.get("auto_recheck_at") is not None and self.app.clock() >= job["auto_recheck_at"]
            return dict(job) if not job.get("auto_hold") or due else None

    def run(self, serial, job_id):
        try:
            self.attempt(serial, job_id)
        except Exception as e:  # noqa: BLE001 - nobody waits for this thread
            log("%s: %s" % (serial, e))
        finally:
            with self.lock:
                self.running.discard(serial)

    def attempt(self, serial, job_id):
        q = self.app.queue
        with q.lock:
            job = next((j for j in q.jobs if j["id"] == job_id), None)
            if not job or job["state"] != "queued":
                return
            job = dict(job)
        why = self.unmet(serial, job)
        self.set_wait(job_id, why)
        if why:
            return
        check = None  # the start below skips its own detection: this check is the one for the print
        if job.get("kind") != "dry":
            plates = self.app.plates
            ahead = plates.behind(job, q.jobs, serial)
            place = plates.preview(serial, job, ahead)
            parts = place["leftovers"] if place["status"] == "ready" else []
            check = self.plate_check(serial, parts, place["bed"])
            self.apply_plate(serial, check)
            if check["result"] != "empty":
                return self.hold(serial, job, "Plate check: %s: %s" % (check["result"].replace("_", " "), check["reason"]), check,
                                 recheck_at=self.app.clock() + RECHECK_EVERY)
            if not parts or check.get("bare"):  # an empty plate is empty, whatever was planned
                try:
                    self.app.plate_is_empty(serial, "the plate check found it empty")
                except QueueError:
                    return
                if parts and plates.preview(serial, job, ahead)["status"] == "clear_first":
                    return
            why = self.unmet(serial, job)  # the check takes up to two minutes; the printer may have changed meanwhile
            self.set_wait(job_id, why)
            if why:
                return
        try:
            q.start(serial, plate_clear=True, job_id=job_id, confirmed=True, detect=False)
        except Exception as e:  # noqa: BLE001 - a refusal must not repeat every tick
            with q.lock:
                if next((j["state"] for j in q.jobs if j["id"] == job_id), None) != "queued":
                    return  # a person started or removed it meanwhile
            return self.hold(serial, job, "Start failed: %s" % (str(e) or e.__class__.__name__), check)
        with q.lock:
            job = next((j for j in q.jobs if j["id"] == job_id), None)
            if job:
                job.update(auto_hold=None, auto_recheck_at=None)
                if check:
                    job["plate_check"] = check
                q._save()
        log("%s: started %s (%s)" % (serial, job_id, check["reason"] if check else "drying"))
        self.app.sync()

    # -- conditions --
    def unmet(self, serial, job):
        """Why the job cannot start now, or None. These clear by themselves or by a person, so they only wait."""
        app, q = self.app, self.app.queue
        status = app.state(app.registry.entities(serial)["print_status"], START_STATUS_AGE)
        if status not in STARTABLE:
            return "the printer is not ready (status: %s)" % (status or "unknown")
        units = app.drying(serial, max_age=0)
        if units is None:
            return "the AMS drying state is unknown"
        if any(u.get("active") for u in units):
            return "the AMS is drying"
        if job.get("kind") == "dry":
            return None
        path = os.path.join(app.share, job["file"])
        need = job.get("filaments") or self.file_filaments(path)
        if need and not q._filaments_fit(dict(job, filaments=need), serial):
            return "the loaded filament does not match the job" + (" (re-reading the empty AMS slots)" if self.reread(serial) else "")
        need, have = job.get("nozzle"), q.get_nozzle(serial)
        if need and have and float(need) != float(have):
            return "the job needs a %s mm nozzle; the printer has %s mm" % (need, have)
        if app.plates.waiting_for_layout(serial, job):
            return "Druckwerk is still measuring the job's footprint"
        want, plate = q.get_bed(job), (app.registry.get(serial) or {}).get("plate_type")
        if want and not plate:
            return "the build plate of the printer is not set"
        if want and want != plate:
            return "the job is sliced for the %s; the printer has the %s" % (want, plate)
        return None

    def reread(self, serial):
        """Ask the AMS to read the slots that report no spool: after a drying they can stay empty until read again."""
        now = self.app.clock()
        if now - self.reread_at.get(serial, -REREAD_EVERY) < REREAD_EVERY:
            return False
        self.reread_at[serial] = now
        slots = [(u["unit"], t["slot"]) for u in self.app.ams(serial) if u["unit"] < 8 for t in u["trays"]
                 if not t.get("type") and t.get("slot") is not None]
        for unit, slot in slots:
            try:
                self.app.bridge_ok("POST", "/api/rfid/" + serial, {"ams_id": unit, "slot_id": slot}, timeout=60)
            except Exception as e:  # noqa: BLE001 - the next check tries again
                log("%s: re-read AMS %s slot %s: %s" % (serial, unit, slot, e))
        if slots:
            log("%s: re-read %d empty AMS slots" % (serial, len(slots)))
        return bool(slots)

    @staticmethod
    def file_filaments(path):
        try:
            return [{"type": x["type"], "colour": x["colour"]} for x in filament.slice_usage(path)["filaments"]]
        except Exception:  # noqa: BLE001 - a file that says nothing does not block
            return []

    def set_wait(self, job_id, why):
        q = self.app.queue
        with q.lock:
            job = next((j for j in q.jobs if j["id"] == job_id), None)
            if job and job.get("auto_wait") != why:
                job["auto_wait"] = why
                q._save()

    # -- plate check --
    def plate_check(self, serial, parts=None, bed=None):
        """{result: empty|not_empty|unsure|error, reason, at, image, plate_type, plate_confidence, plate_reason, bare}; image is the frame's media source id.
        parts (with the bed outline): parts of earlier prints that stay on the plate; "empty" then means nothing else is there."""
        at = self.app.clock()
        try:
            try:  # a dark chamber gives "unsure"; the light is on during a print anyway
                self.app.bridge_ok("POST", "/api/light/" + serial, {"on": True}, timeout=60)
                time.sleep(LIGHT_SETTLE)
            except Exception as e:  # noqa: BLE001 - the model still judges the frame
                log("%s: light: %s" % (serial, e))
            image = self.save_frame(serial, "autostart", at)
            entity = self.ai_task()
            if not entity:
                return {"result": "error", "reason": "Home Assistant has no AI task entity", "at": at, "image": image}
            answer = self.app.ha.call_service("ai_task", "generate_data", {
                "entity_id": entity, "task_name": "Druckwerk plate check", "instructions": leftover_prompt(parts, bed) if parts else PROMPT,
                "structure": dict(STRUCTURE, bare=BARE) if parts else STRUCTURE,
                "attachments": [{"media_content_id": image, "media_content_type": "image/jpeg"}]}, response=True)
            data = ((answer or {}).get("service_response") or {}).get("data") or {}
            result = data.get("plate") if data.get("plate") in ("empty", "not_empty", "unsure") else "unsure"
            conf = data.get("plate_confidence") if data.get("plate_confidence") in ("high", "medium", "low") else "low"
            return {"result": result, "reason": str(data.get("reason") or "no reason given")[:300], "at": at, "image": image,
                    "plate_type": PLATE_TYPES.get(data.get("plate_type")), "plate_confidence": conf,
                    "plate_reason": str(data.get("plate_reason") or "no reason given")[:300], "bare": data.get("bare") == "yes"}
        except Exception as e:  # noqa: BLE001 - no answer is not an empty plate
            return {"result": "error", "reason": str(e) or e.__class__.__name__, "at": at, "image": None}

    def failed_objects(self, serial, objects, bed):
        """{ids, reason, image}: the objects (id, name, box [x0, y0, x1, y1] in bed mm, z) that a camera frame shows failing."""
        at = self.app.clock()
        image = self.save_frame(serial, "skipcheck", at)
        entity = self.ai_task()
        if not entity:
            raise RuntimeError("Home Assistant has no AI task entity")
        xs, ys = [p[0] for p in bed], [p[1] for p in bed]
        x0, y0, w, d = min(xs), min(ys), max(xs) - min(xs), max(ys) - min(ys)
        lines = []
        for o in objects:
            cx, cy = (o["box"][0] + o["box"][2]) / 2 - x0, (o["box"][1] + o["box"][3]) / 2 - y0
            lines.append("%d: %s, %s, centre %d mm from the left edge and %d mm from the front edge, %d mm wide, %d mm deep, %d mm tall"
                         % (o["id"], o["name"], place(cx, cy, w, d), cx, cy, o["box"][2] - o["box"][0], o["box"][3] - o["box"][1], o["z"]))
        answer = self.app.ha.call_service("ai_task", "generate_data", {
            "entity_id": entity, "task_name": "Druckwerk failed objects", "instructions": FAILED_PROMPT % (w, d, "; ".join(lines)),
            "structure": FAILED_STRUCTURE, "attachments": [{"media_content_id": image, "media_content_type": "image/jpeg"}]}, response=True)
        data = ((answer or {}).get("service_response") or {}).get("data") or {}
        known = {o["id"] for o in objects}
        ids = sorted({int(t) for t in re.findall(r"\d+", str(data.get("failed") or ""))} & known)
        return {"ids": ids, "reason": str(data.get("reason") or "no reason given")[:300], "image": image}

    def save_frame(self, serial, prefix, at):
        """A fresh camera frame in the media folder (the newest IMAGE_KEEP per prefix stay), as a media source id."""
        jpeg = self.frame(serial)
        name = "%s-%s-%d.jpg" % (prefix, serial, at)
        os.makedirs(self.app.media_dir, exist_ok=True)
        with open(os.path.join(self.app.media_dir, name), "wb") as f:
            f.write(jpeg)
        old = sorted(n for n in os.listdir(self.app.media_dir) if n.startswith("%s-%s-" % (prefix, serial)))
        for n in old[:-IMAGE_KEEP]:
            os.remove(os.path.join(self.app.media_dir, n))
        return "media-source://media_source/local/%s/%s" % (os.path.basename(self.app.media_dir), name)

    def apply_plate(self, serial, check):
        """Store the detected plate in the registry when the model is sure (True then). A medium or low guess, or a plate
        a person set (override), leaves it as it is."""
        plate = check.get("plate_type")
        printer = self.app.registry.get(serial) or {}
        if plate and check.get("plate_confidence") == "high" and not printer.get("plate_manual"):
            if printer.get("plate_type") != plate:
                self.app.registry.set_plate(serial, plate, manual=False)
                log("%s: the camera shows the %s (%s)" % (serial, plate, check.get("plate_reason")))
            return True
        return False

    def frame(self, serial):
        """A camera frame taken after this call began, as JPEG bytes."""
        conn = http.client.HTTPConnection(*self.app.bridge, timeout=FRAME_TIMEOUT)
        try:
            conn.request("GET", "/api/camera/%s/snapshot?fresh=1" % serial)
            r = conn.getresponse()
            raw = r.read()
        finally:
            conn.close()
        if r.status != 200 or not (r.getheader("Content-Type") or "").startswith("image/jpeg"):
            raise RuntimeError("the camera gave no picture (HTTP %s)" % r.status)
        return raw

    def ai_task(self):
        return next(iter(sorted(e for e in self.app.ha.states() if e.startswith("ai_task."))), None)

    # -- escalation --
    def hold(self, serial, job, why, check=None, recheck_at=None):
        log("%s: holding %s: %s" % (serial, job["id"], why))
        try:
            self.app.queue.hold_auto_start(job["id"], why, check, recheck_at)
        except Exception as e:  # noqa: BLE001 - the job may be gone; the notice still goes out
            log("hold %s: %s" % (job["id"], e))
        if not job.get("auto_hold"):  # a recheck that finds the plate still taken does not notify again
            self.app.emit("auto_start_held", serial, job, reason=why, recheck=recheck_at is not None)
        self.app.sync()
