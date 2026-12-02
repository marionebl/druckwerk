"""Plans where each queued print sits on its printer's plate, so a job can print beside parts of earlier jobs.

Per printer it keeps what is on the plate (empty, parts, unknown) and, per queued file, the layout that
hub/plate_layout.py measures. plan() walks the queue in order: a job that fits beside the parts gets a shift, one that
does not needs the plate cleared first. The result is recomputed on demand, so any queue change re-plans by itself.
Standard library only.
"""
import hashlib
import json
import os
import queue as _queue
import threading
import time
import zipfile

import plate_layout
from queue_engine import QueueError
from queue_registry import read_json, write_json

STATES = ("empty", "parts", "unknown")
MEASURING = "Druckwerk is still measuring the job's footprint; try again in a moment"
SUFFIX = ".gcode.3mf"
DROP = ("first_layer_bbox", "body_macros")  # layout keys that plan and place do not read
DROP_FIXED = ("low_travels", "unknown_positions")  # the big lists of layout["fixed"]
LAYOUT_KEEP = 60  # layouts kept on disk
PRINTING = ("running", "pause", "prepare")  # printer status values of a print under way


def _round(poly, dx=0.0, dy=0.0):
    return [[round(x + dx, 3), round(y + dy, 3)] for x, y in poly]


def _slim(layout):
    out = {k: v for k, v in layout.items() if k not in DROP}
    out["fixed"] = {k: v for k, v in layout["fixed"].items() if k not in DROP_FIXED}
    return out


def _gcode_of(path):
    """The G-code text of the lowest plate in a .gcode.3mf, as rewrite_3mf reads it."""
    with zipfile.ZipFile(path) as z:
        found = sorted((int(m.group(1)), i.filename) for i in z.infolist() if (m := plate_layout._PLATE_GCODE.search(i.filename)))
        if not found:
            raise ValueError("no plate G-code in the file")
        return z.read(found[0][1]).decode("utf-8", "surrogateescape")


class PlatePlan:
    def __init__(self, data_dir, share, clock=time.time, keep=None, beside=None):
        # beside(serial) -> True when the printer may print beside old parts; off, every job wants an empty plate as before
        self.beside = beside or (lambda serial: True)
        # keep(path) -> True while a file must stay on disk (the printer's last sent file feeds the cover picture)
        self.share, self.clock, self.keep = share, clock, keep or (lambda path: False)
        self.path = os.path.join(data_dir, "plates_state.json")
        self.cache_dir = os.path.join(data_dir, "layouts")
        os.makedirs(self.cache_dir, exist_ok=True)
        self.lock = threading.RLock()
        self.plates = read_json(self.path, {})
        self.layouts = {}  # file name -> (signature, layout | None); None: the file cannot be measured
        self.pending = set()
        self.todo = _queue.Queue()
        self.worker = None
        self.memo = {}  # serial -> (key, plan)

    # -- plate state --
    def plate(self, serial):
        with self.lock:
            p = self.plates.get(serial) or {"state": "unknown", "parts": [], "since": 0, "why": "nothing is known about this plate yet"}
            return {"state": p["state"], "parts": [dict(x) for x in p["parts"]], "since": p["since"], "why": p["why"]}

    def set_state(self, serial, state, why="", parts=None):
        if state not in STATES:
            raise ValueError("bad plate state")
        with self.lock:
            self.plates[serial] = {"state": state, "parts": list(parts or []) if state == "parts" else [],
                                   "since": self.clock(), "why": why}
            write_json(self.path, self.plates)
            return self.plate(serial)

    def view(self, serials):
        return {s: self.plate(s) for s in serials}

    # -- layouts --
    def _sig(self, file):
        path = os.path.join(self.share, os.path.basename(file))
        try:
            st = os.stat(path)
        except OSError:
            return None, path
        return "%s|%d|%d" % (os.path.basename(file), st.st_size, int(st.st_mtime * 1000)), path

    def layout_of(self, file):
        """("ready", layout), ("measuring", None) or ("failed", None). The first call for a file queues the measuring."""
        sig, path = self._sig(file)
        if sig is None:
            return "failed", None
        with self.lock:
            hit = self.layouts.get(file)
            if hit and hit[0] == sig:
                return ("ready", hit[1]) if hit[1] else ("failed", None)
            disk = os.path.join(self.cache_dir, hashlib.sha1(sig.encode()).hexdigest() + ".json")
            saved = read_json(disk, None) if os.path.exists(disk) else None
            if isinstance(saved, dict) and saved.get("sig") == sig:
                self.layouts[file] = (sig, saved.get("layout"))
                return ("ready", saved["layout"]) if saved.get("layout") else ("failed", None)
            if sig not in self.pending:
                self.pending.add(sig)
                self.todo.put((file, sig, path, disk))
                if not self.worker or not self.worker.is_alive():
                    self.worker = threading.Thread(target=self._work, name="druckwerk-layout", daemon=True)
                    self.worker.start()
            return "measuring", None

    def _work(self):
        # One thread for all files: a parse takes seconds on a small board and holds a big G-code text.
        while True:
            file, sig, path, disk = self.todo.get()
            try:
                layout = _slim(plate_layout.parse(_gcode_of(path)))
                if not layout["objects"] or not layout["body_hull"]:
                    layout = None
            except Exception as e:  # noqa: BLE001 - a file that cannot be measured is planned as a full plate
                print("druckwerk: plate layout of %s: %s" % (file, e), flush=True)
                layout = None
            with self.lock:
                self.layouts[file] = (sig, layout)
                self.pending.discard(sig)
                try:
                    write_json(disk, {"sig": sig, "layout": layout})
                    self._prune()
                except OSError:
                    pass

    def _prune(self):
        names = sorted((os.path.getmtime(os.path.join(self.cache_dir, n)), n) for n in os.listdir(self.cache_dir) if n.endswith(".json"))
        for _t, n in names[:-LAYOUT_KEEP]:
            os.remove(os.path.join(self.cache_dir, n))

    # -- planning --
    @staticmethod
    def _placement(status, d=(0.0, 0.0), leftovers=(), layout=None):
        return {"status": status, "dx": d[0], "dy": d[1], "leftovers": [dict(x) for x in leftovers],
                "clearance": layout["clearance"] if layout else plate_layout.DEFAULT_CLEARANCE,
                "bed": layout["bed"] if layout else []}

    def plan(self, plate, busy, jobs, beside=True):
        """{job id: placement} for the queued print jobs of one printer, in queue order.

        plate: the plate entry; busy: the print job running on it (its objects are on the plate when it ends) or None.
        A waiting job that needs approval is shown against the parts so far but adds none: it cannot start yet.
        """
        parts = [dict(x) for x in plate["parts"]] if plate["state"] == "parts" else []
        blind = plate["state"] == "unknown"  # parts of unknown shape may be on the plate
        if busy:
            objs = (busy.get("placement") or {}).get("objects")
            if objs is None:
                blind = True
            else:
                parts += [dict(x) for x in objs]
        out, measuring = {}, False
        jobs = [j for j in jobs if j.get("kind") != "dry"]
        for i, job in enumerate(jobs):
            counts = job.get("state") != "pending_approval"
            # A corner spot that leaves room is worth a shifted file only when a job follows; a lone job prints as sliced.
            later = any(j.get("state") != "pending_approval" for j in jobs[i + 1:])
            kind, layout = self.layout_of(job["file"])
            if measuring or kind == "measuring":
                measuring = measuring or counts
                out[job["id"]] = self._placement("measuring")
                continue
            if kind == "failed":
                # Nothing is known about its shape: it only prints on an empty plate, and leaves parts of unknown shape.
                status = "ready" if not parts and not blind else "clear_first"
                out[job["id"]] = self._placement(status)
                out[job["id"]]["objects"] = None
                if counts:
                    parts, blind = [], True
                continue
            later = later and beside
            d = None if blind or (parts and not beside) else plate_layout.place(layout, parts, prefer_keepable=later)
            status, here = ("ready", parts) if d is not None else ("clear_first", [])
            if d is None:
                d = plate_layout.place(layout, [], prefer_keepable=later) or (0.0, 0.0)
            objects = [{"job_id": job["id"], "name": job["name"], "hull": _round(o["hull"], *d), "z": o["z"]}
                       for o in layout["objects"]]
            out[job["id"]] = dict(self._placement(status, d, here, layout), objects=objects)
            if counts:
                parts = list(here) + objects
                blind = False
        return out

    def _plan_serial(self, serial, jobs, busy):
        """plan() for one printer, reused while nothing it reads has changed."""
        plate = self.plate(serial)
        ready = tuple(self.layout_of(j["file"])[0] for j in jobs if j.get("kind") != "dry")
        key = (self.beside(serial), json.dumps(plate, sort_keys=True), busy["id"] if busy else None, json.dumps((busy or {}).get("placement")),
               tuple((j["id"], j["file"], j["state"], j["name"]) for j in jobs if j.get("kind") != "dry"), ready)
        with self.lock:
            hit = self.memo.get(serial)
            if hit and hit[0] == key:
                return hit[1]
        out = self.plan(plate, busy, jobs, key[0])
        with self.lock:
            self.memo[serial] = (key, out)
        return out

    def placements(self, jobs, printers):
        """{job id: placement} for every waiting print job of a queue; the objects stay internal."""
        out = {}
        for p in printers:
            serial = p["serial"]
            busy = next((j for j in jobs if j["state"] in ("sending", "starting", "printing") and j.get("printer") == serial
                         and j.get("kind") != "dry"), None)
            mine = [j for j in jobs if j["state"] in ("queued", "pending_approval") and j["target"] == serial]
            if mine:
                out.update(self._plan_serial(serial, mine, busy))
        for j in jobs:
            if j["state"] not in ("queued", "pending_approval") or j["target"] != "any" or j.get("kind") == "dry":
                continue
            # Which printer takes an "any" job is not known yet: it is ready on an empty plate, at the sliced position.
            kind, layout = self.layout_of(j["file"])
            model = str(j.get("model") or "").lower()
            empty = any(self.plate(p["serial"])["state"] == "empty" for p in printers if p["model"].lower() == model)
            out[j["id"]] = self._placement("measuring" if kind == "measuring" else "ready" if empty else "clear_first", layout=layout)
        return {k: {a: b for a, b in v.items() if a != "objects"} for k, v in out.items()}

    # -- start --
    def start_plan(self, serial, job, following=()):
        """The placement a job is sent with. A job that needs the plate cleared gets it cleared here: the person (or the
        plate check) said it is clear. While the layout is unknown a job may start only on a plate without parts.
        following: the printer's waiting jobs behind it; they decide whether a corner spot is worth taking."""
        plate = self.plate(serial)
        p = self.plan(plate, None, [job] + list(following), self.beside(serial))[job["id"]]
        if p["status"] == "measuring":
            if plate["state"] == "parts" and self.beside(serial):
                raise QueueError(MEASURING)
            p = dict(self._placement("ready"), objects=None)
        if p["status"] == "clear_first":
            if plate["state"] != "empty":
                self.set_state(serial, "empty", "the plate was cleared before %s" % job["name"])
            p["status"] = "ready"
        return p

    def waiting_for_layout(self, serial, job):
        """True when start_plan would refuse: parts are on the plate and the job's footprint is not measured yet."""
        return self.plate(serial)["state"] == "parts" and self.beside(serial) and self.layout_of(job["file"])[0] == "measuring"

    def preview(self, serial, job, following=()):
        """The placement the job would get now, without clearing anything."""
        return self.plan(self.plate(serial), None, [job] + list(following), self.beside(serial))[job["id"]]

    @staticmethod
    def behind(job, jobs, serial):
        """The waiting print jobs of one printer after `job` in queue order."""
        at = next((i for i, j in enumerate(jobs) if j["id"] == job["id"]), None)
        rest = jobs[at + 1:] if at is not None else []
        return [j for j in rest if j["state"] in ("queued", "pending_approval") and j["target"] == serial and j.get("kind") != "dry"]

    def shifted_file(self, job):
        """Writes the shifted copy of a job's file into the share and returns its name, or None when none is needed.
        verify() reads the result again, so a flaw in the rewrite stops the start."""
        p = job["placement"]
        if not p["dx"] and not p["dy"] and not p["leftovers"]:
            return None
        src = os.path.join(self.share, os.path.basename(job["file"]))
        name = self.shifted_name(job)
        dst = os.path.join(self.share, name)
        try:
            plate_layout.rewrite_3mf(src, dst, p["dx"], p["dy"], p["leftovers"])
            problems = plate_layout.verify(_gcode_of(dst), p["leftovers"], p["clearance"])
        except (OSError, ValueError, zipfile.BadZipFile) as e:
            self.remove(dst)
            raise QueueError("Druckwerk could not shift %s: %s" % (job["name"], e))
        if problems:
            self.remove(dst)
            raise QueueError("Druckwerk cannot print %s beside the parts on the plate: %s" % (job["name"], "; ".join(problems[:3])))
        return name

    @staticmethod
    def shifted_name(job):
        f = os.path.basename(job["file"])
        return "%s.dw-%s%s" % (f[:-len(SUFFIX)] if f.endswith(SUFFIX) else f, job["id"], SUFFIX)

    def remove(self, path):
        try:
            if not self.keep(path):
                os.remove(path)
        except OSError:
            pass

    # -- after a job --
    def finished(self, job, before):
        """A print job left the queue: drop its shifted copy and say what is on the plate now."""
        if job.get("file"):
            self.remove(os.path.join(self.share, self.shifted_name(job)))
        serial = job.get("printer")
        if not serial:
            return
        if job["state"] == "done":
            plate = self.plate(serial)
            objs = (job.get("placement") or {}).get("objects")
            if plate["state"] == "unknown":
                return
            if objs is None:
                self.set_state(serial, "unknown", "the footprint of %s was not measured" % job["name"])
            elif objs:
                self.set_state(serial, "parts", "%s finished" % job["name"], plate["parts"] + objs)
        elif before in ("sending", "starting", "printing"):
            self.set_state(serial, "unknown", "the print of %s stopped; parts may be left" % job["name"])

    def sweep(self, active_ids):
        """Removes shifted copies of jobs that are not under way (a restart can leave one)."""
        try:
            names = os.listdir(self.share)
        except OSError:
            return
        for n in names:
            if ".dw-" in n and n.endswith(SUFFIX) and not any(".dw-%s%s" % (i, SUFFIX) in n for i in active_ids):
                self.remove(os.path.join(self.share, n))
