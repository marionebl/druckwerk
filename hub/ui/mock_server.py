#!/usr/bin/env python3
"""Mock of the Druckwerk API for UI work. Serves hub/ui/ under a fake ingress prefix so that
absolute URLs (which break behind HA ingress) fail here too.

  python3 hub/ui/mock_server.py [port]      then open  http://127.0.0.1:8099/?as=admin|user|admin-new
All serials, names and entities are fake. State lives in memory and resets on restart."""
import hashlib
import json
import mimetypes
import os
import re
import secrets
import shutil
import subprocess
import sys
import threading
import time
from http.cookies import SimpleCookie
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import parse_qs, urlparse

HERE = os.path.dirname(os.path.abspath(__file__))
PREFIX = "/api/hassio_ingress/MOCKTOKEN/"
# The browser slices with the WebAssembly engine. The mock serves a built one (version.json, presets/, runtime) from MOCK_ENGINE
# (see hub/slicer/engine/build.sh); without it New print cannot slice here.
ENGINE = os.environ.get("MOCK_ENGINE", "")
ENGINE_TYPES = {".wasm": "application/wasm", ".mjs": "text/javascript", ".js": "text/javascript", ".json": "application/json"}
CUBE = open(os.path.join(os.path.dirname(HERE), "tests", "fixtures", "cube20.stl"), "rb").read()  # what a stored model reads back as
LIVE_LOG = []  # start times of live camera streams
NOW = time.time

IDENT = {
    "admin": {"user_id": "u-alex", "name": "Alex Admin", "is_admin": True, "setup_done": True},
    "admin-new": {"user_id": "u-alex", "name": "Alex Admin", "is_admin": True, "setup_done": False},
    "user": {"user_id": "u-lena", "name": "Lena Tester", "is_admin": False, "setup_done": True},
}
USERS = {"u-alex": "Alex Admin", "u-lena": "Lena Tester", "u-jonas": "Jonas Example"}
# serial -> printer; "t0" is when the fake print started
SERIALS = {"H2S": "FAKE-H2S-0001", "P1S": "FAKE-P1S-0002", "X1C": "FAKE-X1C-0003"}
H2S, P1S, X1C = SERIALS["H2S"], SERIALS["P1S"], SERIALS["X1C"]
USER_PRINTERS = {H2S: "user", P1S: "user"}


def tray(slot, type_, colour, name, pct, spool=None):
    return {"slot": slot, "type": type_, "colour": colour, "name": name, "remain_pct": pct, "spool_id": spool}


PRINTERS = {
    H2S: {"serial": H2S, "name": "Workshop H2S", "model": "H2S", "online": True, "status": "running", "stage": "printing",
          "progress": 42, "remaining_min": 95, "layer": 128, "total_layers": 300, "nozzle_temp": 249, "nozzle_target": 250,
          "bed_temp": 59.6, "bed_target": 60, "chamber_temp": 38, "task_name": "Gridfinity bin 4x2",
          "active_tray": {"unit": 0, "slot": 1}, "light": False,
          "ams": [{"unit": 0, "humidity_index": 4, "temp": 27, "trays": [
              tray(0, "PLA", "F2F2F2", "Acme PLA White", 88, "5000"), tray(1, "PETG", "1F6FEB", "Prusament PETG Blue", 61, "5001"),
              tray(2, "PLA", "E4572E", "Sunlu PLA Red", 14, "5002"), tray(3, "", "", "", -1)]},
              {"unit": 1, "humidity_index": 2, "temp": 31, "trays": [tray(0, "TPU", "222222", "TPU 95A Black", 73, "5003")]}],
          "external": None, "hms": [{"code": "HMS_0C00_0300_0003_0008", "severity": "common", "text": "", "url": "https://example.com/hms",
                                     "err": 1, "actions": ["dismiss", "stop"]}],
          "nozzle": {"diameter": "0.4", "type": "hardened_steel"}, "skipped_objects": [],
          "nozzles": [{"diameter": "0.4", "type": "hardened_steel"}, {"diameter": "0.6", "type": "hardened_steel"}],
          "plate": "High Temp Plate"},
    P1S: {"serial": P1S, "name": "Office P1S", "model": "P1S", "online": True, "status": "idle", "stage": "idle",
          "progress": 0, "remaining_min": 0, "layer": 0, "total_layers": 0, "nozzle_temp": 31, "nozzle_target": 0,
          "bed_temp": 29, "bed_target": 0, "chamber_temp": 27, "task_name": "", "active_tray": None,
          "ams": [{"unit": 0, "humidity_index": 5, "temp": 24, "trays": [
              tray(0, "PLA", "2E2E2E", "Generic PLA Black", 95), tray(1, "PLA", "F2C94C", "Generic PLA Yellow", 40),
              tray(2, "", "", "", -1), tray(3, "", "", "", -1)]}],
          "external": None, "hms": [], "nozzle": {"diameter": "0.4", "type": "stainless_steel"}, "nozzles": [{"diameter": "0.4", "type": "stainless_steel"}],
          "plate": None},
    X1C: {"serial": X1C, "name": "Garage X1C", "model": "X1C", "online": False, "status": "offline", "stage": "offline",
          "progress": 0, "remaining_min": 0, "layer": 0, "total_layers": 0, "nozzle_temp": 22, "nozzle_target": 0,
          "bed_temp": 21, "bed_target": 0, "chamber_temp": 21, "task_name": "", "active_tray": None, "ams": [],
          "external": {"type": "PLA", "colour": "3FB68B", "name": "Spool on holder"},
          "hms": [{"code": "0300-0100-0001-0007", "severity": "serious", "text": "The nozzle temperature is abnormal; the heater may be loose.",
                   "url": "https://example.com/hms/0300_0100_0001_0007"}], "nozzle": None, "nozzles": [], "plate": None},
}
PLATES = ["Textured PEI Plate", "Cool Plate", "Engineering Plate", "High Temp Plate", "Supertack Plate"]
T0 = {H2S: NOW() - 58 * 60}
# Test hooks the UI check switches: a printer whose camera answers 502, one whose AMS slots are all empty, what was sent.
CAMERA_DOWN, EMPTY_AMS, MOCK_SLICES, MOCK_LIGHT, LIGHT_LAG = set(), set(), [], [], [0]
OFFLINE = set()  # test hook: these printers answer as offline
CONNECTING = set()  # test hook: no status seen yet (online null)
STALE = set()  # test hook: the status is 5 minutes old
# AMS units with a dryer, per serial; a drying unit counts down from "until".
DRYING = {H2S: {0: {"name": "AMS 2 Pro", "lo": 45, "hi": 65, "until": None, "filament": "", "temp": None},
                128: {"name": "AMS HT", "lo": 45, "hi": 85, "until": None, "filament": "", "temp": None}}}
RESTART = {"until": 0.0}  # while NOW() is before this, every API call answers like Home Assistant that restarts
START = {}  # serial -> {mode: sending|download|prepare, percent, stage}: a print start under way (test hook)
MOCK_QUEUED = []  # what the UI sent to queue a slice, for the tests
MOCK_GCODE_ASKED = []  # the ?variant of each queue G-code request
MOCK_DECISIONS = []  # the bodies of approve and reject calls on a review job
MOCK_SKIPPED = []  # the object id lists the UI sent to skip
MOCK_OBJECTS = [{"id": 1, "name": "bin_left"}, {"id": 2, "name": "bin_right"}]  # the two labelled objects of gcode()


def drying_out(s):
    out = []
    for ams_id, u in DRYING.get(s, {}).items():
        left = max(0, int((u["until"] - NOW()) / 60)) if u["until"] else 0
        active = bool(u["until"] and u["until"] > NOW())
        out.append({"ams_id": ams_id, "name": u["name"], "status": "drying" if active else "off", "active": active, "left_min": left,
                    "filament": u["filament"] if active else "", "temp": u["temp"] if active else None, "hours": None,
                    "temp_min": u["lo"], "temp_max": u["hi"]})
    return out


def job(id_, file, target, owner, state, model="", **kw):
    j = {"id": id_, "kind": "print", "name": file.replace(".gcode.3mf", ""), "file": file, "source": file.replace(".gcode.3mf", ""), "target": target, "model": model,
         "filaments": [{"type": "PLA", "colour": "F2F2F2"}], "options": {"timelapse": False, "bed_leveling": True, "use_ams": True, "flow_cali": True, "vibration_cali": True,
                                        "layer_inspect": False, "nozzle_offset_cali": False, "bed_type": "auto", "ext_change_assist": False, "quiet": False},
         "state": state, "error": None, "created_at": NOW() - 3600 * kw.pop("age", 2), "owner_user_id": owner, "owner_name": USERS[owner],
         "plate_png": f"api/queue/{id_}/plate.png"}
    if state in ("queued", "pending_approval"):  # the hub's snapshot gives only waiting jobs their plate
        j["bed"] = "Textured PEI Plate"
    j.update(kw)
    return j



JOBS = [
    job("a00000000001", "gridfinity_bin_4x2.gcode.3mf", H2S, "u-alex", "printing", printer=H2S, started_at=NOW() - 3500, grams=38.2, cost=0.84),
    job("a00000000002", "cable_clip_set.gcode.3mf", H2S, "u-lena", "queued", grams=12.5, cost=0.31, source_model="cable_clip_set_ab12cd.stl"),
    job("a00000000003", "phone_stand_v3.gcode.3mf", H2S, "u-jonas", "queued", grams=55.0, cost=1.20),
    job("a00000000004", "bracket_shelf_left.gcode.3mf", "any", "u-jonas", "queued", model="P1S", grams=71.4, cost=1.62),
    job("a00000000005", "toy_dragon_articulated.gcode.3mf", P1S, "u-lena", "pending_approval", grams=96.0, cost=2.10),
    job("a00000000006", "drawer_divider_s_2026-11-27_v4b_p1s_better_2629fa.gcode.3mf", P1S, "u-alex", "queued", grams=8.9, cost=0.22),
    job("a00000000007", "vase_wide_walls.gcode.3mf", H2S, "u-alex", "queued", grams=30.0, cost=0.66, nozzle="0.6", bed="High Temp Plate"),  # the printer has 0.4
]
REVIEW_ID = "a00000000008"
REVIEW_HEIGHT = {"good": 0.24, "better": 0.2, "best": 0.12}  # the mock G-code follows the layer height of the variant


def review_job():
    """A plate of three variants waiting for a decision, one point and one area comment as the hub keeps them."""
    t = int(NOW())
    variants = [{"id": v, "label": v.capitalize(), "file": f"plate_{v}.gcode.3mf", "seconds": sec, "grams": g, "layer_height": REVIEW_HEIGHT[v]}
                for v, sec, g in (("good", 6300, 73.7), ("better", 7500, 74.9), ("best", 11800, 76.2))]
    comments = [
        {"id": "c0ffee01", "at": t - 3600, "author": "Alex Admin", "user_id": "u-alex", "text": "The first wall looks rough here.", "variant": "better",
         "layer": 12, "z": 2.4, "x": 44.0, "y": 44.0, "rect": None, "object": "Object 1", "feature": "Outer wall", "label": "Better, layer 12, Object 1, Outer wall"},
        {"id": "c0ffee02", "at": t - 1800, "author": "Lena Tester", "user_id": "u-lena", "text": "Is this corner too thin?", "variant": "best",
         "layer": 40, "z": 4.8, "x": 180.0, "y": 160.0, "rect": [160.0, 140.0, 200.0, 180.0], "object": None, "feature": None, "label": "Best, layer 40, area"}]
    return job(REVIEW_ID, "plate_better.gcode.3mf", P1S, "u-lena", "pending_approval", name="Drawer divider plate", grams=74.9, cost=1.6,
               review={"variants": variants, "default": "better", "variant": None, "comments": comments, "decision": None})


def reset_review():
    for lst in (JOBS, HISTORY):
        lst[:] = [x for x in lst if x["id"] != REVIEW_ID]
    JOBS.append(review_job())


JOBS[1]["name"] = "Cable clips for the desk"
JOBS[2]["bed"] = "High Temp Plate"  # the printer has the High Temp Plate
JOBS[3]["bed"] = None  # a file that does not say
# Expected starts: now, later today, tomorrow, unknown (a job for any printer).
for _i, _off in ((1, 0), (2, 2 * 3600), (6, 26 * 3600), (5, 3 * 3600)):
    JOBS[_i]["expected_start"] = NOW() + _off
JOBS[3]["expected_start"] = None
JOBS[1]["auto_start"] = JOBS[2]["auto_start"] = True
JOBS[5].update(auto_start=True, auto_hold="Plate check: not empty: a part is on the plate", auto_recheck_at=NOW() + 240)


def job_requests(jid):
    """Open change requests blocking a job, as the hub's queue snapshot shows them."""
    out = []
    for kind, items in (("load", LOAD_REQUESTS), ("nozzle", NOZZLE_REQUESTS)):
        for r in items:
            if r.get("job_id") == jid:
                wait = r["spool_label"] + " to be loaded" if kind == "load" else "%s mm %snozzle" % (r["diameter"], r["type"].replace("_", " ") + " " if r["type"] else "")
                out.append({"id": r["id"], "kind": kind, "wait": wait, "printer": r["printer"], "user_id": r["user_id"], "user_name": r["user_name"],
                            "note": r["note"], "created_at": r["created_at"]})
    return out


def request_job(b, s, uid, admin):
    jb = next((j for j in JOBS if j["id"] == b.get("job_id") and j["state"] in ("queued", "pending_approval") and j.get("kind") != "dry"), None)
    if not re.fullmatch(r"[0-9a-f]{12}", str(b.get("job_id") or "")):
        raise Err(400, "job_id is required: ask from a queue entry")
    if not jb:
        raise Err(404, "no such waiting print job")
    if not admin and jb["owner_user_id"] != uid:
        raise Err(403, "rule: only the job's owner or an admin of the printer can ask for a change for it")
    return jb


def slice_of(quality, seconds, grams, model):
    return {"quality": quality, "process": "0.20mm Standard @BBL H2S", "filament": "Bambu PLA Basic @BBL H2S", "bed": "Textured PEI Plate",
            "tray": {"ams": "0", "id": "0", "colour": "F2F2F2", "type": "PLA"}, "seconds": seconds, "grams": grams, "model": model,
            "filaments": [{"type": "PLA", "colour": "F2F2F2", "grams": grams}]}


SLICE_JOB = "d00000000001"  # a slice the slicer still keeps; the other jobs' slices are gone
JOBS[1].update(slice_job=SLICE_JOB, slice=slice_of("better", 2520, 12.5, "cable_clip_set.stl"), print_seconds=2520,
               options=dict(JOBS[1]["options"], timelapse=True, quiet=True, flow_cali="auto"))
JOBS[0].update(slice=slice_of("good", 6200, 38.2, "gridfinity_bin_4x2.stl"), print_seconds=6200)


def dry_job(id_, target, owner, ams_id, temp, hours, filament, state="queued", **kw):
    unit = "AMS %d" % (ams_id + 1) if ams_id < 128 else "AMS HT"
    label = "Dry %s (%s)" % (unit, filament)
    j = {"id": id_, "kind": "dry", "name": label, "file": "", "source": label, "target": target, "model": "", "filaments": [], "options": {},
         "dry": {"ams_id": ams_id, "temp": temp, "hours": hours, "filament": filament}, "state": state, "error": None,
         "created_at": NOW() - 600, "owner_user_id": owner, "owner_name": USERS[owner], "plate_png": None}
    j.update(kw)
    return j


JOBS.append(dry_job("a00000000008", H2S, "u-alex", 0, 55, 8, "PLA", expected_start=NOW() + 5 * 3600))

# Plate plan (docs: placement of a job and the snapshot's plates): the old parts, as convex CCW hulls in bed mm.
BED = [[0, 0], [256, 0], [256, 256], [0, 256]]
PART_A = {"job_id": "b00000000001", "name": "Benchy for the shelf", "hull": [[10, 20], [60, 20], [60, 70], [10, 70]], "z": 25.0}
PART_B = {"job_id": "b00000000005", "name": "Cable clip set (desk)", "hull": [[20, 170], [70, 170], [70, 230], [20, 230]], "z": 18.0}
PART_C = {"job_id": "b00000000002", "name": "Hook wall large", "hull": [[100, 100], [140, 100], [150, 130], [110, 140]], "z": 30.0}


def placement(status, dx=0.0, dy=0.0, left=()):
    return {"status": status, "dx": dx, "dy": dy, "leftovers": list(left), "clearance": 12.0, "bed": BED}


PLATES_OUT = {}


def reset_plan():
    """The plan as the page starts with: also the test hook that puts it back after a check cleared a plate."""
    JOBS[1]["placement"] = placement("ready", 40.0, 25.0, [PART_A, PART_B])  # beside two old parts
    JOBS[2]["placement"] = placement("clear_first")  # the plan has no room after the job before it
    JOBS[6]["placement"] = placement("measuring")
    JOBS[5]["placement"] = placement("clear_first")  # the plate of this printer has a part on it
    PLATES_OUT.update({H2S: {"state": "parts", "parts": [PART_A, PART_B], "since": NOW() - 7200, "why": "The last print is still on the plate."},
                       P1S: {"state": "parts", "parts": [PART_C], "since": NOW() - 3600, "why": "The last print is still on the plate."},
                       X1C: {"state": "empty", "parts": [], "since": NOW() - 600, "why": "The camera found the plate empty."}})


reset_plan()

HISTORY = [
    job("b00000000001", "benchy_test.gcode.3mf", H2S, "u-lena", "done", printer=H2S, grams=14.0, cost=0.35, age=30, finished_at=NOW() - 3600 * 28),
    job("b00000000002", "hook_wall_large.gcode.3mf", P1S, "u-jonas", "failed", printer=P1S, grams=3.1, cost=0.08, age=50,
        error="printer reported a failed print", finished_at=NOW() - 3600 * 47),
    job("b00000000003", "lens_cap.gcode.3mf", P1S, "u-alex", "cancelled", age=70, finished_at=NOW() - 3600 * 70),
    # never reached a printer: no cloud task explains it
    job("b00000000004", "wall_hook_test.gcode.3mf", H2S, "u-lena", "failed", age=5, finished_at=NOW() - 3600 * 4.5,
        error="The printer is busy; the job was not sent."),
    job("b00000000005", "cable_clip_set.gcode.3mf", H2S, "u-lena", "done", printer=H2S, grams=12.5, cost=0.31, age=4, finished_at=NOW() - 3600 * 2.8,
        started_at=NOW() - 3.5 * 3600, print_seconds=2520, spools_used=[{"spool_id": "5000", "grams": 12.5}],
        source_model="cable_clip_set_ab12cd.stl"),
]
HISTORY[4]["placement"] = placement("ready", 40.0, 25.0, [PART_A])  # frozen at its start
HISTORY[0].update(name="Benchy for the shelf", started_at=NOW() - 28 * 3600, print_seconds=3660, spools_used=[{"spool_id": "5000", "grams": 14.0}, {"spool_id": "5001", "grams": 0.4}],
                  slice=slice_of("better", 3660, 14.0, "benchy.stl"), options=dict(HISTORY[0]["options"], timelapse=True))
HISTORY[4].update(name="Cable clip set (desk)", slice_job=SLICE_JOB, slice=slice_of("best", 2520, 12.5, "cable_clip_set.stl"),
                  options=dict(HISTORY[4]["options"], timelapse=True, flow_cali="auto", bed_leveling=False))
HISTORY[3].pop("printer", None)
reset_review()
TASK_JOB = {5: "b00000000001", 4: "b00000000002", 3: "b00000000003", 8: "b00000000005"}
SLOW = {}  # test hook: path fragment -> seconds to wait before answering
# Cloud tasks: (id, title, printer, hours ago, status, minutes, grams, user id or None for "not started here", cost)
def _yesterday_at(hour):  # fixed local clock times, so the two timeline prints never cross midnight whenever the check runs
    t = time.localtime()
    return NOW() - time.mktime((t.tm_year, t.tm_mon, t.tm_mday - 1, hour, 0, 0, 0, 0, -1))


TASKS = [
    (11, "Timeline one hour", H2S, _yesterday_at(8) / 3600, "finished", 60, 20.0, "u-lena", 0.4),
    (12, "Timeline three hours", H2S, _yesterday_at(13) / 3600, "finished", 180, 50.0, "u-lena", 1.0),
    (9, "gridfinity_bin_4x2", H2S, 0.9, "running", 0, 0, "u-alex", None),
    (8, "cable_clip_set", H2S, 3.5, "finished", 42, 12.5, "u-lena", 0.31),
    (7, "Slicer plate 1", P1S, 5, "finished", 95, 61.0, None, None),
    (6, "phone_stand_v3", H2S, 20, "finished", 130, 55.0, "u-jonas", 1.2),
    (5, "benchy_test", H2S, 28, "finished", 61, 14.0, "u-lena", 0.35),
    (4, "hook_wall_large", P1S, 47, "failed", 12, 3.1, "u-jonas", 0.08),
    (3, "lens_cap", P1S, 70, "cancelled", 4, 0.6, "u-alex", None),
    (2, "knob_cylinder_20x13.stl + knob_cylinder_20x13.stl + v6_spigot_test.stl + testgewinde_satz_platte....", P1S, 75, "finished", 28, 6.2, None, None),
    (1, "test_plate_2026-11-27_v4b_h2s_better_2629fa", H2S, 150, "finished", 20, 8.9, "u-alex", 0.22),
    (10, "Slicer plate 3", H2S, 9, "finished", 33, 17.0, None, None),
]
OWNERS = {H2S: "u-jonas"}  # printer owner (HA user id); the P1S has none
BROKEN_COVERS = (7,)  # cloud covers whose image does not load


def history_out(ident, q):
    """Same rules as the hub: admins see all and may filter; others only their own prints on their printers."""
    admin, uid = IDENT[ident]["is_admin"], IDENT[ident]["user_id"]
    out = []
    for id_, title, serial, ago, status, minutes, grams, user, cost in TASKS:
        if serial not in visible(ident) or (q.get("printer") and q["printer"][0] != serial):
            continue
        if admin:
            if q.get("user") and q["user"][0] != (user or "unknown"):
                continue
        elif user != uid:
            continue
        started = NOW() - ago * 3600
        jb = next((j for j in HISTORY if j["id"] == TASK_JOB.get(id_)), None)
        out.append({"id": id_, "serial": serial, "title": title, "status": status, "status_code": status, "started_at": int(started),
                    "ended_at": None if status == "running" else int(started + minutes * 60), "seconds": minutes * 60 or None,
                    "grams": grams or None, "cover_url": f"api/history/{id_}/cover" if id_ % 2 else "", "plate": 1, "design_title": "",
                    "printer_name": PRINTERS[serial]["name"], "job_id": None, "user_id": user, "user_name": USERS.get(user),
                    "cost": cost, "source": "druckwerk" if user else "cloud", "job": jb and job_view(jb), "when": int(started)})
        if id_ % 3:  # the camera's last frame: also on items without a cover, where it becomes the thumbnail
            out[-1]["frame_url"] = f"api/history/{id_}/frame?v={int(started)}"
        if not user:
            out[-1]["printer_owner"] = USERS.get(OWNERS.get(serial))
        if jb:
            out[-1].update(job_id=jb["id"], user_id=jb["owner_user_id"], user_name=jb["owner_name"], cost=jb.get("cost"))
    matched = set(TASK_JOB.values())
    for j in HISTORY:
        if j["id"] in matched or not sees(ident, j) or (not admin and j["owner_user_id"] != uid):
            continue
        if q.get("printer") and q["printer"][0] != (j.get("printer") or j["target"]):
            continue
        if admin and q.get("user") and q["user"][0] != j["owner_user_id"]:
            continue
        out.append({"id": "job-" + j["id"], "serial": j["target"], "title": j["name"], "status": {"done": "finished"}.get(j["state"], j["state"]),
                    "started_at": j.get("started_at"), "ended_at": int(j["finished_at"]), "seconds": j.get("print_seconds"), "grams": j.get("grams"),
                    "cover_url": None, "printer_name": PRINTERS[j["target"]]["name"], "job_id": j["id"], "user_id": j["owner_user_id"],
                    "user_name": j["owner_name"], "cost": j.get("cost"), "source": "job", "error": j["error"], "job": job_view(j),
                    "when": int(j.get("started_at") or j["finished_at"])})
    out.sort(key=lambda i: i["when"], reverse=True)
    return {"items": out, "unavailable": []}


SETTINGS_ALL = [["curr_bed_type", "Textured PEI Plate"], ["filament_flow_ratio", "0.98"], ["layer_height", "0.2"], ["nozzle_diameter", "0.4"],
                ["outer_wall_speed", "200 / 500"], ["printer_model", "Bambu Lab H2S"], ["sparse_infill_density", "15%"], ["wall_loops", "2"]]
SETTINGS_GROUPS = [
    ("Quality", [("Layer height", "0.2 mm"), ("First layer height", "0.2 mm"), ("Outer wall line width", "0.42 mm"), ("Seam position", "aligned")]),
    ("Strength", [("Wall loops", "2"), ("Top shell layers", "5"), ("Bottom shell layers", "3"), ("Infill density", "15%"), ("Infill pattern", "grid")]),
    ("Support and adhesion", [("Support", "Off"), ("Brim", "auto_brim"), ("Prime tower", "On")]),
    ("Speed", [("Outer wall", "200 / 500 mm/s"), ("Infill", "350 / 600 mm/s"), ("Travel", "1000 mm/s")]),
    ("Filament", [("Preset", "Bambu PLA Basic @BBL H2S"), ("Type", "PLA"), ("Nozzle temperature", "220 °C"), ("Flow ratio", "0.98")]),
    ("Plate and bed", [("Build plate", "Textured PEI Plate"), ("Bed temperature", "55 °C")]),
    ("Printer", [("Printer model", "Bambu Lab H2S"), ("Nozzle diameter", "0.4 mm"), ("Process preset", "0.20mm Standard @BBL H2S")])]
# task id -> (source, can_reprint) of the settings the mock has; other items have none
SETTINGS_OF = {"8": ("slice", True), "5": ("saved", False), "10": ("cloud", True)}


# Files the hub still holds per cloud task: (kind, name). Item 8 has its model, 10 and the running 9 only the cloud's sliced file; the others have none.
FILES_OF = {"8": ("model", "cable_clip_set.stl"), "10": ("sliced", "Slicer_plate_3.gcode.3mf"), "9": ("sliced", "gridfinity_bin_4x2.gcode.3mf")}


def settings_out(item):
    src, again = SETTINGS_OF.get(str(item["id"]), (None, False))
    task = {k: item[k] for k in ("title", "design_title", "plate", "status_code") if item.get(k) not in (None, "")}
    kind, fname = FILES_OF.get(str(item["id"]), (None, None))
    dl = {"download": kind and {"kind": kind, "name": fname}, "preview": bool(kind)}
    if not src:
        return {**dl, "available": False, "source": None, "can_reprint": False, "task": dict(task, model_id="US1", profile_id=4711) if item["source"] == "cloud" else task,
                "reason": "The printer cloud did not give the file (cloud file: HTTP Error 404)." if item["source"] == "cloud" else "The sliced file is gone.",
                "groups": [], "all": [], "plate": {}, "slicer": None}
    return {**dl, "available": True, "source": src, "reason": "", "can_reprint": again, "task": task, "slicer": "02.09.02.62", "plate": {},
            "groups": [{"title": t, "rows": [{"key": l, "label": l, "value": v, "unit": ""} for l, v in rows]} for t, rows in SETTINGS_GROUPS],
            "all": SETTINGS_ALL}


JOB_FIELDS = ("review", "placement", "id", "name", "state", "error", "file", "source", "source_model", "target", "model", "filaments", "options", "spools_used", "grams", "print_seconds",
              "cost", "plate_png", "slice_job", "slice", "owner_user_id", "owner_name", "created_at", "started_at", "finished_at")


def job_view(j):
    return {k: j[k] for k in JOB_FIELDS if j.get(k) is not None}


# The printer cloud filament library as the hub lists it; prices live in the hub (PRICES), the cloud has none.
def cloud_spool(id_, brand, type_, name, colour, left, total, loaded=None):
    p, u, sl = loaded or (None, None, None)
    return {"id": id_, "brand": brand, "type": type_, "name": name, "colour": colour, "grams_left": left, "grams_total": total,
            "printer": p, "unit": u, "slot": sl, "in_printer": p is not None, "rfid": None, "account": "acc1"}


SPOOLS = [
    cloud_spool("5000", "Acme", "PLA", "PLA Basic White", "F2F2F2", 880, 1000, (H2S, 0, 0)),
    cloud_spool("5001", "Prusament", "PETG", "PETG Blue", "1F6FEB", 610, 1000, (H2S, 0, 1)),
    cloud_spool("5002", "Sunlu", "PLA", "PLA Red", "E4572E", 140, 1000, (H2S, 0, 2)),
    cloud_spool("5003", "Generic", "TPU", "TPU 95A Black", "222222", 730, 1000, (H2S, 1, 0)),
    cloud_spool("5004", "Bambu Lab", "PLA", "PLA Matte Charcoal", "2E2E2E", None, None),
    cloud_spool("5005", "Extrudr", "PETG", "PETG_Silk_Dual_Colour_Gradient_Sunset_Edition_1.75mm", "C04040", 990, 1000),
]
PRICES = {"5000": 19.99, "5001": 27.5, "5002": 14.0, "5003": 32.0}
LOAD_REQUESTS = []  # open "ask to load" requests (each for a queue job)
NOZZLE_REQUESTS = []  # open "change the nozzle" requests
SPOOLS_DOWN = {"on": False}  # test hook: the cloud library does not answer
GRANTS = [
    {"id": "c00000000001", "user_id": "u-lena", "user_name": "Lena Tester", "printer": H2S, "role": "user",
     "until": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(NOW() + 86400 * 30)), "condition_entity": "schedule.workshop_hours", "needs_approval": False, "active": True},
    {"id": "c00000000002", "user_id": "u-jonas", "user_name": "Jonas Example", "printer": "*", "role": "user",
     "until": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(NOW() - 86400)), "condition_entity": None, "needs_approval": True, "active": False},
]
HA_USERS = [{"id": "u-alex", "name": "Alex Admin", "is_admin": True}, {"id": "u-lena", "name": "Lena Tester", "is_admin": False},
            {"id": "u-jonas", "name": "Jonas Example", "is_admin": False}]
ENTITIES = [
    {"entity_id": "schedule.workshop_hours", "name": "Workshop hours", "state": "on"},
    {"entity_id": "input_boolean.guests_home", "name": "Guests home", "state": "off"},
    {"entity_id": "binary_sensor.workshop_door", "name": "Workshop door", "state": "off"},
    {"entity_id": "person.lena", "name": "Lena", "state": "home"},
]
SETUP = {"accounts": [{"id": "acc1", "email": "owner@example.invalid", "logged_in": True, "daemon_running": True}],
         "printers": {s: {"serial": s, "device_name": PRINTERS[s]["name"], "model": PRINTERS[s]["model"], "account": "acc1",
                          "configured": s != X1C, "config": None, "suggested_prefix": {H2S: "h2s_fake0001", P1S: "p1s_fake0002"}.get(s)} for s in PRINTERS}}
FEEDBACK = []  # what the feedback button posted, for the UI proof
SLICES = {SLICE_JOB: {"id": SLICE_JOB, "filename": "cable_clip_set.stl", "state": "done", "sliced_at": 1.0, "quality": "better", "tray": "0:0", "bed": "Textured PEI Plate"}}
LOCK = threading.Lock()
QUALITY = {"good": (7800, 41.0, "0.24mm Draft"), "better": (10500, 42.5, "0.20mm Standard"), "best": (14700, 44.1, "0.16mm High Quality")}
WAITING = ("queued", "pending_approval")


def hue(s):
    return int(hashlib.md5(s.encode()).hexdigest()[:4], 16) % 360


def plate_svg(seed):
    c = hue(seed)
    return (f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 120 120"><rect width="120" height="120" fill="#e9ecef"/>'
            f'<path d="M20 78l40-22 40 22-40 22z" fill="#cfd4da"/><path d="M34 70l26-14 26 14v22l-26 14-26-14z" fill="hsl({c} 60% 55%)"/>'
            f'<path d="M34 70l26-14 26 14-26 14z" fill="hsl({c} 60% 68%)"/></svg>')


def camera_svg(p):
    t = int(NOW()) % 60
    if p["status"] == "running":
        h = min(80, 20 + p["progress"] * 0.8)
        obj = f'<rect x="250" y="{210 - h}" width="140" height="{h}" rx="6" fill="#e4572e"/><rect x="250" y="{210 - h}" width="140" height="6" fill="#f08a6a"/>'
        nozzle = f'<rect x="305" y="{150 - h}" width="30" height="40" fill="#555"/><rect x="316" y="{185 - h}" width="8" height="12" fill="#d8a"/>'
    else:
        obj, nozzle = "", '<rect x="305" y="60" width="30" height="40" fill="#555"/>'
    return (f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 640 360"><rect width="640" height="360" fill="#23272d"/>'
            f'<rect x="40" y="20" width="560" height="10" fill="#3a4048"/><path d="M110 270l60-70h300l60 70z" fill="#3b4a40"/>'
            f'<rect x="110" y="270" width="420" height="14" fill="#2c3238"/>{obj}{nozzle}'
            f'<text x="16" y="344" font-size="14" fill="#8b949e" font-family="monospace">mock camera {t:02d}s</text></svg>')


def gcode(height=0.2):
    if os.environ.get("MOCK_GCODE"):  # try the viewer on a real file
        return open(os.environ["MOCK_GCODE"], encoding="latin-1").read()
    """Two objects the way the vendor slicer writes them: label markers, ; FEATURE: comments, config tail with the plate."""
    out = ["; mock gcode", "M83"]
    total = round(12 / height)  # the plate is 12 mm high at every layer height
    box = {1: (40, 40, 100, 100, total), 2: (150, 130, 210, 190, round(total * 2 / 3))}  # x0, y0, x1, y1, layers
    for n in range(total):
        z = height * (n + 1)
        out += ["; CHANGE_LAYER", f"; Z_HEIGHT: {z:.2f}", f"G1 Z{z:.2f}"]
        for oid, (x0, y0, x1, y1, layers) in box.items():
            if n >= layers:
                continue
            out += [f"; OBJECT_ID: {oid}", f"; start printing object, unique label id: {oid}", "M624 AQAAAAAAAAA="]
            out.append(f"G1 X{x0} Y{y0} F9000")  # travel
            for feat, inset in (("Outer wall", 0), ("Inner wall", 0.8)):
                out.append(f"; FEATURE: {feat}")
                a, b, c, d = x0 + inset, y0 + inset, x1 - inset, y1 - inset
                out.append(f"G1 X{a} Y{b}")
                for x, y in ((c, b), (c, d), (a, d), (a, b)):
                    out.append(f"G1 X{x} Y{y} E0.05")
            out.append("; FEATURE: Top surface" if n == layers - 1 else "; FEATURE: Sparse infill")
            for k in range(x0 + 4, x1 - 3, 6):
                out += [f"G1 X{k} Y{y0 + 4}", f"G1 X{k + (n % 3) * 2} Y{y1 - 4} E0.04"]
            if oid == 2 and n < 8:
                out.append("; FEATURE: Support")
                out += [f"G1 X{x0 + 10} Y{y0 + 10}", f"G1 X{x1 - 10} Y{y1 - 10} E0.04"]
            out += ["; stop printing object, unique label id: " + str(oid), "M625"]
    out += ["; CONFIG_BLOCK_START", "; printable_area = 0x0,256x0,256x256,0x256", "; CONFIG_BLOCK_END"]
    return "\n".join(out)


def me(ident):
    base = dict(IDENT[ident])
    base["printers"] = [] if base["is_admin"] else [{"serial": s, "role": r} for s, r in USER_PRINTERS.items()]
    if base["is_admin"]:
        base["printers"] = [{"serial": s, "role": "admin"} for s in PRINTERS]
    return base


def visible(ident):
    return list(PRINTERS) if IDENT[ident]["is_admin"] else list(USER_PRINTERS)


def start_steps(mode, percent=None, stage=None):
    """What the hub answers for a start under way; hub/tests/test_progress.py compares it with the hub."""
    ids = ["upload", "download", "prepare", "print"]
    at = ids.index("upload" if mode == "sending" else mode)
    steps = [{"id": id, "state": "done" if i < at else "active" if i == at else "pending", "percent": None, "detail": None}
             for i, id in enumerate(ids)]
    steps[at]["percent"] = None if mode == "prepare" else percent
    steps[at]["detail"] = {"sending": "Uploading", "prepare": stage}.get(mode)
    return steps


def start_out(p):
    """The steps of a start the hook set up, and the queued job that is being sent."""
    h = START.get(p["serial"])
    if not h:
        return None, None
    if h["mode"] != "sending":
        p["status"] = "prepare"
    job = next((j for j in JOBS if j["state"] == "queued" and j.get("kind") != "dry" and (j["target"] == p["serial"] or (j["target"] == "any" and j["model"] == p["model"]))), None)
    return start_steps(h["mode"], h.get("percent"), h.get("stage")), job and job["id"]


def printer_out(ident, p):
    p = json.loads(json.dumps(p))
    s = p["serial"]
    p["role"] = "admin" if IDENT[ident]["is_admin"] else USER_PRINTERS.get(s)
    p["account"] = "acc1"
    p["stale"], p["status_age"] = s in STALE, 300 if s in STALE else 0
    if s in OFFLINE:
        p["online"], p["status"] = False, "offline"
    if s in CONNECTING:
        p.update(online=None, status="connecting", stage=None, progress=None, remaining_min=None, task_name=None, layer=None,
                 total_layers=None, nozzle_temp=None, nozzle_target=None, bed_temp=None, bed_target=None, chamber_temp=None,
                 active_tray=None, ams=[], external=None, hms=[], light=None)
    if s in EMPTY_AMS:
        for u in p["ams"]:
            u["trays"] = [tray(t["slot"], "", "", "", -1) for t in u["trays"]]
        p["active_tray"] = None
    if p["status"] == "running":
        elapsed = (NOW() - T0[s]) / 60
        p["remaining_min"] = max(1, int(95 - (elapsed - 58)))
        p["end_time"] = time.strftime("%Y-%m-%dT%H:%M:%S", time.localtime(NOW() + p["remaining_min"] * 60))
    else:
        p["end_time"] = None
    p["cover_url"] = f"api/printers/{s}/cover" if p["online"] else None
    p["camera_url"] = f"api/printers/{s}/camera" if p["online"] else None
    p["camera_live"] = "mjpeg" if p["model"].startswith(("P1", "A1")) else "mpegts"
    p["current_job"] = next((j for j in JOBS if j["state"] == "printing" and j.get("printer") == s), None)
    p["start"], p["start_job"] = start_out(p)
    p["drying"] = drying_out(s)
    p["queue_length"] = sum(1 for j in JOBS if j["state"] in WAITING and (j["target"] == s or (j["target"] == "any" and j["model"] == p["model"])))
    return p


def sees(ident, j):
    if IDENT[ident]["is_admin"]:
        return True
    vis = visible(ident)
    return j["target"] in vis or (j["target"] == "any" and any(PRINTERS[s]["model"] == j["model"] for s in vis))


def start_dry(serial, d):
    u = DRYING.get(serial, {}).get(d.get("ams_id"))
    if not u:
        raise Err(400, "This printer reports no dryer on AMS unit %s." % d.get("ams_id"))
    if not (isinstance(d.get("temp"), int) and u["lo"] <= d["temp"] <= u["hi"]):
        raise Err(400, "temp must be %d to %d for %s." % (u["lo"], u["hi"], u["name"]))
    if not (isinstance(d.get("hours"), int) and 1 <= d["hours"] <= 72):
        raise Err(400, "hours must be 1 to 72.")
    u.update(until=NOW() + d["hours"] * 3600, filament=d.get("filament", ""), temp=d["temp"])


PEERS = [{"peer": "tillmann", "name": "Tillmann", "created_at": int(time.time()) - 5 * 86400}]
# Shared printers (peer side): one remote with one printer, as the hub would read its state.json
RSERIAL = "FAKE-H2S-HOST1"
REMOTE = {"repos": [{"repo": "tillmann/druckwerk-plates", "host": "Tillmann's workshop", "peer": "mario", "added_at": int(time.time()) - 86400}],
          "sent": [], "asked": [], "late": False}


def remote_state():
    t = int(time.time())
    q = [{"id": "aaaaaaaaaaaa", "name": "Gridfinity base", "state": "printing", "owner_name": "Tillmann", "peer": None, "position": None, "expected_start": None, "error": None, "grams": 40, "print_seconds": 5000},
         {"id": "bbbbbbbbbbbb", "name": "Bracket v2", "state": "queued", "owner_name": "Mario (peer)", "peer": "mario", "position": 0, "expected_start": t + 3600, "error": None, "grams": 12, "print_seconds": 1800},
         {"id": "cccccccccccc", "name": "Cable clip", "state": "queued", "owner_name": "Tillmann", "peer": None, "position": 1, "expected_start": t + 5400, "error": None, "grams": 3, "print_seconds": 600},
         {"id": "dddddddddddd", "name": "Phone stand", "state": "pending_approval", "owner_name": "Mario (peer)", "peer": "mario", "position": 2, "expected_start": None, "error": None, "grams": 30, "print_seconds": 4000}]
    return {"v": 1, "host": "Tillmann's workshop", "serial": RSERIAL, "name": "Tillmann's H2S", "model": "H2S", "nozzle": "0.4", "plate_type": "", "updated_at": t - (3000 if REMOTE["late"] else 40),
            "online": True, "status": "running", "progress": 40, "remaining_min": 75, "queue": q,
            "done": [{"id": "eeeeeeeeeeee", "name": "Hook", "state": "done", "peer": "mario", "finished_at": t - 7200, "error": None},
                     {"id": "ffffffffffff", "name": "Knob", "state": "failed", "peer": "mario", "finished_at": t - 90000, "error": "spaghetti detected"}],
            "requests": [{"id": "111111111111", "peer": "mario", "ok": False, "error": "rule: you can only change your own jobs", "at": t - 3600}],
            "rejected": [{"folder": "222222222222", "file": "Big.gcode.3mf", "peer": "mario", "error": "invalid signature", "at": t - 1800}]}


class Err(Exception):
    def __init__(self, code, msg):
        self.code, self.msg = code, msg


def is_admin_for(ident, j):
    return IDENT[ident]["is_admin"]


def find_any(id_):
    return next((j for j in JOBS + HISTORY if j["id"] == id_), None)


def review_comment(ident, j, b, cid=None):
    """POST/DELETE of a comment: an admin or the owner may add while the job waits; the author or an admin may delete."""
    uid, admin = IDENT[ident]["user_id"], IDENT[ident]["is_admin"]
    rv = j.get("review")
    if not rv:
        raise Err(404, "this job has no review")
    if j["state"] != "pending_approval":
        raise Err(409, "comments are only possible while the job waits for approval")
    if cid:
        c = next((x for x in rv["comments"] if x["id"] == cid), None)
        if not c:
            raise Err(404, "no such comment")
        if not (admin or c["user_id"] == uid):
            raise Err(403, "rule: only the author or an admin may delete a comment")
        rv["comments"].remove(c)
        return {"deleted": cid}
    if not (admin or j["owner_user_id"] == uid):
        raise Err(403, "rule: only the owner or an admin may comment")
    text = str(b.get("text") or "").strip()
    if not text or len(text) > 2000:
        raise Err(400, "text must have 1 to 2000 characters")
    if b.get("variant") not in [v["id"] for v in rv["variants"]]:
        raise Err(400, "unknown variant")
    c = {"id": secrets.token_hex(4), "at": int(NOW()), "author": IDENT[ident]["name"], "user_id": uid, "text": text}
    for k in ("variant", "layer", "z", "x", "y", "rect", "object", "feature"):
        c[k] = b.get(k)
    c["label"] = str(b.get("label") or "")[:200]
    rv["comments"].append(c)
    return c


def find(id_):
    for j in JOBS:
        if j["id"] == id_:
            return j
    raise Err(404, "no such job")


def job_action(ident, jid, action, body):
    uid = IDENT[ident]["user_id"]
    j = find(jid) if action != "retry" else next((x for x in HISTORY if x["id"] == jid), None)
    if j is None:
        raise Err(404, "no such finished job")
    own, admin = j["owner_user_id"] == uid, IDENT[ident]["is_admin"]
    if action == "cancel":
        if not (own or admin):
            raise Err(403, "rule: users may only cancel their own jobs; admins cancel any job")
        if j["state"] == "sending":  # as the hub: the cancel waits for the send to return
            j["cancel_requested"] = True
            return j
        j["state"] = "cancelled"; JOBS.remove(j); HISTORY.insert(0, j); j["finished_at"] = NOW()
    elif action == "reorder":
        if not (own or admin):
            raise Err(403, "rule: users may only reorder their own jobs; admins reorder any job")
        pos = body.get("position")
        if not isinstance(pos, int):
            raise Err(400, "position must be an integer")
        slots = [i for i, x in enumerate(JOBS) if x["state"] in WAITING and (admin or x["owner_user_id"] == uid)
                 and (not body.get("scope") or body["scope"] in (x["target"], x.get("printer")))]
        pool = [JOBS[i] for i in slots]
        if j not in pool:
            raise Err(409, "job is not in this reorder scope")
        pool.remove(j); pool.insert(max(0, min(pos, len(pool))), j)
        for i, x in zip(slots, pool):
            JOBS[i] = x
    elif action == "stop":
        if not admin or j.get("kind") != "dry" or j["state"] != "drying":
            raise Err(403 if not admin else 409, "rule: only admins stop a drying" if not admin else "this job is not drying")
        DRYING[j["printer"]][j["dry"]["ams_id"]]["until"] = None
        j.update(state="cancelled", error="stopped", finished_at=NOW()); JOBS.remove(j); HISTORY.insert(0, j)
    elif action in ("approve", "reject", "skip", "move"):
        if not admin:
            raise Err(403, "rule: only admins of the printer may %s jobs" % action)
        rv = j.get("review")
        if action == "approve":
            if rv:
                v = next((x for x in rv["variants"] if x["id"] == (body.get("variant") or rv["default"])), None)
                if not v:
                    raise Err(400, "unknown variant")
                j.update(file=v["file"], grams=v["grams"])
                rv["variant"] = v["id"]
                rv["decision"] = {"state": "approved", "variant": v["id"], "note": "", "by": IDENT[ident]["name"], "at": int(NOW())}
                MOCK_DECISIONS.append(dict(body))
            j["state"] = "queued"
        elif action == "reject":
            note = str(body.get("note") or "").strip()
            if len(note) > 2000:
                raise Err(400, "note is too long")
            j["state"] = "cancelled"; j["error"] = "rejected by an admin"; JOBS.remove(j); HISTORY.insert(0, j); j["finished_at"] = NOW()
            if rv:
                j["error"] = "changes requested: " + note if note else "changes requested"
                rv["decision"] = {"state": "changes_requested", "variant": None, "note": note, "by": IDENT[ident]["name"], "at": int(NOW())}
                MOCK_DECISIONS.append(dict(body))
        elif action == "skip":
            JOBS.remove(j); JOBS.append(j)
        else:
            j["target"], j["model"] = body.get("target", "any"), body.get("model", "")
    elif action == "edit":
        if not (own or admin):
            raise Err(403, "rule: users may only edit their own jobs; admins edit any job")
        if j["state"] not in WAITING:
            raise Err(409, "only waiting jobs can be edited")
        if body.get("name") is not None:
            j["name"] = body["name"].strip()[:80] or j["name"]
        j["options"] = dict(j["options"], **(body.get("options") or {}))
    elif action == "retry":
        if not (own or admin):
            raise Err(403, "rule: users may only retry their own jobs")
        HISTORY.remove(j); j.update(state="queued", error=None); JOBS.append(j)
    return j


def make_job_state(sl):
    """A fake slice finishes 3 s after /slice."""
    if sl.get("sliced_at") is None:
        return {"state": "uploaded"}
    el = NOW() - sl["sliced_at"]
    if el < 3.0:
        return {"state": "slicing", "elapsed": int(el), "progress": {"percent": int(el / 3 * 100), "message": "Generating infill"}}
    sec, g, proc = QUALITY[sl["quality"]]
    if "seconds" in sl:
        sec, g = sl["seconds"], sl["grams"]
    return {"state": "done", "quality": sl["quality"], "info": {"seconds": sec, "grams": g, "warnings": [], "has_png": True, "filaments": []},
            "settings": {"process": proc + " @BBL", "tray": sl["tray"], "bed": sl["bed"]}}


class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, fmt, *a):
        if os.environ.get("MOCK_LOG"):
            sys.stderr.write("%s\n" % (fmt % a))

    def send(self, code, body, ctype="application/json", extra=()):
        data = body if isinstance(body, bytes) else json.dumps(body).encode()
        self.send_response(code)
        self.send_header("Content-Type", ctype)
        self.send_header("Content-Length", str(len(data)))
        self.send_header("Cache-Control", "no-store")
        for k, v in extra:
            self.send_header(k, v)
        self.end_headers()
        self.wfile.write(data)

    def body(self):
        n = int(self.headers.get("Content-Length") or 0)
        raw = self.rfile.read(n) if n else b""
        return raw

    def js(self, raw):
        try:
            return json.loads(raw or b"{}")
        except ValueError:
            raise Err(400, "bad JSON")

    def handle_any(self, method):
        u = urlparse(self.path)
        q = parse_qs(u.query)
        cookies = SimpleCookie(self.headers.get("Cookie", ""))
        ident = (q.get("as") or [cookies["as"].value if "as" in cookies else "admin"])[0]
        if ident not in IDENT:
            ident = "admin"
        extra = [("Set-Cookie", f"as={ident}; Path=/")] if "as" in q else []
        if u.path == "/favicon.ico":  # the system Chrome asks for it; a 404 would count as a console error
            return self.send(204, b"")
        if u.path == "/" or u.path == PREFIX.rstrip("/"):
            return self.send(302, b"", extra=[("Location", PREFIX + ("?as=" + ident if "as" in q else ""))] + extra)
        if not u.path.startswith(PREFIX):
            return self.send(404, {"error": "outside the ingress prefix: " + u.path})
        path = u.path[len(PREFIX):]
        raw = self.body()
        if path == "api/_mock/restart":  # test hook: answer 502 for ?s= seconds
            RESTART["until"] = NOW() + float((q.get("s") or ["6"])[0])
            return self.send(200, {"until": RESTART["until"]})
        if path.startswith("api/") and NOW() < RESTART["until"]:
            return self.send(502, b"<html><body>502: Bad Gateway</body></html>", "text/html")
        live = re.fullmatch(r"api/printers/([^/]+)/camera", path)
        if live and method == "GET" and "mode" not in q and live.group(1) in visible(ident) and live.group(1) not in CAMERA_DOWN \
                and not PRINTERS[live.group(1)]["model"].startswith(("P1", "A1")) and shutil.which("ffmpeg"):
            return self.stream_ts()
        try:
            for frag, secs in list(SLOW.items()):  # outside the lock: a slow answer must not block the others
                if frag in u.path:
                    time.sleep(secs)
            with LOCK:
                if path.startswith("api/"):
                    code, out, ct = self.api(method, path, q, raw, ident)
                    return self.send(code, out, ct, extra)
            return self.static(path or "index.html", extra)
        except Err as e:
            return self.send(e.code, {"error": e.msg}, extra=extra)

    def stream_ts(self):
        """A real-time H.264 test picture as MPEG-TS, like the bridge's live route of an H.264 printer."""
        LIVE_LOG.append(time.time())
        proc = subprocess.Popen(["ffmpeg", "-loglevel", "error", "-re", "-f", "lavfi", "-i", "testsrc=size=640x360:rate=15",
                                 "-pix_fmt", "yuv420p", "-c:v", "libx264", "-preset", "ultrafast", "-tune", "zerolatency",
                                 "-g", "15", "-bf", "0", "-f", "mpegts", "-"], stdout=subprocess.PIPE)
        self.send_response(200)
        self.send_header("Content-Type", "video/mp2t")
        self.send_header("Cache-Control", "no-store")
        self.end_headers()
        self.close_connection = True
        try:
            while chunk := proc.stdout.read1(65536):
                self.wfile.write(chunk)
                self.wfile.flush()
        except OSError:
            pass  # the viewer left
        finally:
            proc.kill()

    def static(self, rel, extra):
        if rel.startswith("engine/") and ENGINE:
            root = os.path.realpath(ENGINE)
            f = os.path.realpath(os.path.join(root, rel[7:]))
            if not f.startswith(root + os.sep) or not os.path.isfile(f):
                return self.send(404, {"error": "not found"})
            with open(f, "rb") as fh:
                return self.send(200, fh.read(), ENGINE_TYPES.get(os.path.splitext(f)[1], "application/octet-stream"), extra)
        f = os.path.normpath(os.path.join(HERE, rel))
        if not f.startswith(HERE + os.sep) or f.endswith(".py") or not os.path.isfile(f):
            return self.send(404, {"error": "not found"})
        ct = mimetypes.guess_type(f)[0] or "application/octet-stream"
        with open(f, "rb") as fh:
            self.send(200, fh.read(), ct, extra)

    def api(self, m, path, q, raw, ident):
        J, admin = (lambda: self.js(raw)), IDENT[ident]["is_admin"]
        uid = IDENT[ident]["user_id"]
        ok = lambda o: (200, o, "application/json")
        svg = lambda s: (200, s.encode(), "image/svg+xml")
        need_admin = lambda: None if admin else (_ for _ in ()).throw(Err(403, "rule: only Home Assistant admins can do this"))
        if path == "api/_mock/live":  # how many live streams were opened
            return ok({"opened": len(LIVE_LOG)})
        if path == "api/_mock/plan":
            reset_plan()
            if q.get("measured"):  # the footprint of the measuring job is known now: it also fits beside an old part
                JOBS[6]["placement"] = placement("ready", 30.0, 10.0, [PART_C])
            return ok({"reset": True})
        if path == "api/_mock/slow":
            SLOW.clear()
            for frag in q.get("path") or []:
                SLOW[frag] = float((q.get("s") or ["2"])[0])
            return ok(SLOW)
        if path == "api/me":
            return ok(me(ident))
        if path == "api/printers" and m == "GET":
            return ok([printer_out(ident, PRINTERS[s]) for s in visible(ident)])
        if path == "api/_mock/queued":
            return ok(MOCK_QUEUED)
        if path == "api/_mock/skipped":
            if q.get("reset"):  # every size of a check starts with nothing skipped
                MOCK_SKIPPED.clear()
                PRINTERS[H2S]["skipped_objects"] = []
            return ok(MOCK_SKIPPED)
        if path == "api/_mock/hook":  # ?set=camera_down|empty_ams|offline|connecting|stale&serial=..&on=1|0
            target = {"camera_down": CAMERA_DOWN, "empty_ams": EMPTY_AMS, "offline": OFFLINE, "connecting": CONNECTING, "stale": STALE}[q["set"][0]]
            (target.add if (q.get("on") or ["1"])[0] == "1" else target.discard)(q["serial"][0])
            return ok({})
        if path == "api/_mock/start":  # ?serial=..&mode=sending|download|prepare|off&percent=..&stage=..
            mode = q["mode"][0]
            if mode == "off":
                START.pop(q["serial"][0], None)
            else:
                START[q["serial"][0]] = {"mode": mode, "percent": int((q.get("percent") or ["0"])[0]), "stage": (q.get("stage") or [""])[0]}
            return ok({})
        if path == "api/_mock/slices":
            return ok(MOCK_SLICES)
        if path == "api/_mock/light":  # ?lag=s delays the reported state
            if q.get("lag"):
                LIGHT_LAG[0] = float(q["lag"][0])
            return ok(MOCK_LIGHT)
        r = re.fullmatch(r"api/printers/([^/]+)/light", path)
        if r and m == "POST":
            b = J()
            if r.group(1) not in visible(ident):
                raise Err(404, "no such printer")
            if not admin:
                raise Err(403, "rule: only an admin of the printer can switch its light")
            MOCK_LIGHT.append({"serial": r.group(1), "on": b["on"]})
            if LIGHT_LAG[0]:  # like the printer: its report has the new state some seconds after the command
                threading.Timer(LIGHT_LAG[0], lambda pr=PRINTERS[r.group(1)], on=b["on"]: pr.update(light=on)).start()
            else:
                PRINTERS[r.group(1)]["light"] = b["on"]
            return ok({"on": b["on"]})
        r = re.fullmatch(r"api/printers/([^/]+)/hms", path)
        if r and m == "POST":
            if r.group(1) not in visible(ident):
                raise Err(404, "no such printer")
            if not admin:
                raise Err(403, "rule: only an admin of the printer can act on its errors")
            pr = PRINTERS[r.group(1)]
            e = next((e for e in pr["hms"] if e["code"] == b.get("code")), None)
            if not e or b.get("action") not in e["actions"]:
                raise Err(409, "no such action")
            if b["action"] == "stop":
                pr["status"] = "idle"
            if b["action"] != "dismiss":
                pr["hms"] = []
            return ok({"sent": b["action"]})
        r = re.fullmatch(r"api/printers/([^/]+)/(pause|resume|stop)", path)
        if r and m == "POST":
            if r.group(1) not in visible(ident):
                raise Err(404, "no such printer")
            if not admin:
                raise Err(403, "rule: only an admin of the printer can %s a print" % r.group(2))
            pr = PRINTERS[r.group(1)]
            want = {"pause": ("running",), "resume": ("pause",), "stop": ("running", "pause")}[r.group(2)]
            if pr["status"] not in want:
                raise Err(409, "the printer is %s; nothing to %s" % (pr["status"], r.group(2)))
            pr["status"] = {"pause": "pause", "resume": "running", "stop": "idle"}[r.group(2)]
            for e in pr["hms"]:
                e["actions"] = ["resume", "ignore", "stop"] if pr["status"] == "pause" else ["dismiss", "stop"]
            return ok({"sent": r.group(2)})
        if re.fullmatch(r"api/printers/[^/]+/skip/suggest", path) and m == "POST":
            if not admin:
                raise Err(403, "rule: only an admin of the printer can check the objects of a print")
            return ok({"ids": [2], "reason": "strands of filament at the right bin", "image": None})
        r = re.fullmatch(r"api/printers/([^/]+)/skip", path)
        if r and m == "POST":
            if r.group(1) not in visible(ident):
                raise Err(404, "no such printer")
            if not admin:
                raise Err(403, "rule: only an admin of the printer can skip objects of a print")
            pr, ids = PRINTERS[r.group(1)], J().get("objects")
            if pr["status"] not in ("running", "pause"):
                raise Err(409, "the printer is %s; nothing to skip objects of" % pr["status"])
            if not isinstance(ids, list) or not 1 <= len(ids) <= 64 or any(isinstance(i, bool) or not isinstance(i, int) or i <= 0 for i in ids):
                raise Err(400, 'Body must be {"objects": [<object id>, ...]}, 1 to 64 positive integers.')
            MOCK_SKIPPED.append(ids)
            pr["skipped_objects"] = sorted(set(pr["skipped_objects"]) | set(ids))
            return ok({"sent": "skip"})
        r = re.fullmatch(r"api/printers/([^/]+)/(camera|cover)", path)
        if r:
            if r.group(1) not in visible(ident):
                raise Err(404, "no such printer")
            if r.group(1) in CAMERA_DOWN:
                raise Err(502, "waiting for camera URL callback")
            return svg(camera_svg(PRINTERS[r.group(1)]))
        r = re.fullmatch(r"api/printers/([^/]+)/plate", path)
        if r and m == "POST":
            b = J()
            if r.group(1) not in visible(ident):
                raise Err(404, "no such printer")
            if not admin:
                raise Err(403, "rule: only an admin of the printer can set its build plate")
            if b.get("plate") is not None and b.get("plate") not in PLATES:
                raise Err(400, "plate must be one of: " + ", ".join(PLATES))
            if b.get("plate") is not None:
                PRINTERS[r.group(1)]["plate"] = b["plate"]
            PRINTERS[r.group(1)]["plate_manual"] = b.get("plate") is not None
            return ok({"plate": PRINTERS[r.group(1)]["plate"], "plate_manual": b.get("plate") is not None})
        r = re.fullmatch(r"api/printers/([^/]+)/plate/clear", path)
        if r and m == "POST":
            if r.group(1) not in visible(ident):
                raise Err(404, "no such printer")
            if not admin:
                raise Err(403, "rule: only an admin of the printer can mark its plate clear")
            entry = PLATES_OUT[r.group(1)] = {"state": "empty", "parts": [], "since": NOW(), "why": "Marked clear by a person."}
            first = next((j for j in JOBS if j["state"] == "queued" and j["target"] == r.group(1) and j.get("kind") != "dry"), None)
            if first and (first.get("placement") or {}).get("status") == "clear_first":  # the hub replans: the first job has the whole plate now
                first["placement"] = placement("ready")
            return ok(entry)
        r = re.fullmatch(r"api/printers/([^/]+)/plate/detect", path)
        if r and m == "POST":
            if r.group(1) not in visible(ident):
                raise Err(404, "no such printer")
            if not admin:
                raise Err(403, "rule: only an admin of the printer can detect its build plate")
            manual = PRINTERS[r.group(1)].get("plate_manual")
            if not manual:
                PRINTERS[r.group(1)]["plate"] = "Textured PEI Plate"
            clear_since = None
            if PRINTERS[r.group(1)]["status"] == "idle":
                clear_since = NOW()
                PLATES_OUT[r.group(1)] = {"state": "empty", "parts": [], "since": clear_since, "why": "The camera saw an empty plate."}
            return ok({"plate": "Textured PEI Plate", "clear_since": clear_since, "confidence": "high", "reason": "The plate is marked as a textured PEI plate.",
                       "set": not manual, "image": "media-source://media_source/local/druckwerk/autostart-mock.jpg"})
        r = re.fullmatch(r"api/printers/([^/]+)/(start-next|start)", path)
        if r and m == "POST":
            s, b = r.group(1), J()
            if not admin:
                raise Err(403, "rule: only admins of the printer may start prints")
            nxt = next((j for j in JOBS if j["id"] == b.get("job_id")), None) if r.group(2) == "start" else \
                next((j for j in JOBS if j["state"] == "queued" and (j["target"] == s or j["target"] == "any") and not job_requests(j["id"])), None)
            if not nxt:
                raise Err(409, "no job to start")
            if job_requests(nxt["id"]):
                raise Err(409, "This job is waiting for %s." % " and ".join(x["wait"] for x in job_requests(nxt["id"])))
            if nxt.get("kind") == "dry":
                if b.get("confirmed") is not True:
                    raise Err(409, "confirm the start of the drying")
                start_dry(s, nxt["dry"])
                nxt.update(state="drying", printer=s, started_at=NOW())
                return ok(nxt)
            if b.get("plate_clear") is not True:
                raise Err(409, "confirm that the plate is clear")
            if b.get("plate") in PLATES:
                PRINTERS[s].update(plate=b["plate"], plate_manual=True)
            want, have = nxt.get("bed"), PRINTERS[s].get("plate")
            if want and not have:
                raise Err(409, "The camera could not tell the build plate (no reason given). Choose the plate to override.")
            if want and want != have:
                raise Err(409, "This job is sliced for the %s; the printer has the %s." % (want, have))
            nxt.update(state="printing", printer=s, started_at=NOW())
            return ok(nxt)
        r = re.fullmatch(r"api/printers/([^/]+)/drying(/stop)?", path)
        if r and m == "POST":
            s, b = r.group(1), J()
            if not admin or s not in visible(ident):
                raise Err(403, "rule: only an admin of the printer can dry an AMS")
            if r.group(2):
                DRYING.get(s, {}).get(b.get("ams_id"), {})["until"] = None
                for j in [x for x in JOBS if x.get("kind") == "dry" and x["state"] == "drying" and x.get("printer") == s]:
                    j.update(state="cancelled", error="stopped", finished_at=NOW()); JOBS.remove(j); HISTORY.insert(0, j)
                return ok({"stopped": b.get("ams_id")})
            if b.get("confirmed") is not True:
                raise Err(409, "confirm the start of the drying")
            start_dry(s, b)
            jb = dry_job(secrets.token_hex(6), s, uid, b["ams_id"], b["temp"], b["hours"], b.get("filament", ""), "drying", printer=s, started_at=NOW())
            JOBS.append(jb)
            return ok(jb)
        if path == "api/queue" and m == "POST":
            b = J()
            if b.get("kind") != "dry":
                raise Err(400, "file must be a .gcode.3mf name in the share")
            if not (admin or visible(ident)):
                raise Err(403, "rule: adding a job needs an active grant on the target printer")
            jb = dry_job(secrets.token_hex(6), b["target"], uid, b["ams_id"], b["temp"], b["hours"], b.get("filament", ""))
            JOBS.append(jb)
            return ok(jb)
        if path == "api/queue" and m == "GET":
            vis = [dict(j, requests=job_requests(j["id"])) if j["state"] in ("queued", "pending_approval") else j for j in JOBS if sees(ident, j)]
            return ok({"jobs": vis, "history": [j for j in HISTORY if sees(ident, j)], "printers": [{"serial": s} for s in visible(ident)],
                       "plates": {s: PLATES_OUT[s] for s in visible(ident) if s in PLATES_OUT}})
        r = re.fullmatch(r"api/queue/([0-9a-f]{12})/plate\.png", path)
        if r:
            return svg(plate_svg(r.group(1)))
        r = re.fullmatch(r"api/queue/([0-9a-f]{12})/gcode", path)
        if r and m == "GET":
            v, jb = (q.get("variant") or [None])[0], find_any(r.group(1))
            if v and not (jb and jb.get("review") and any(x["id"] == v for x in jb["review"]["variants"])):
                raise Err(404, "no such variant")
            MOCK_GCODE_ASKED.append(v)
            return (200, gcode(REVIEW_HEIGHT.get(v, 0.2)).encode(), "text/plain")
        r = re.fullmatch(r"api/queue/([0-9a-f]{12})/source", path)
        if r and m == "GET":
            if not (find_any(r.group(1)) or {}).get("source_model"):
                raise Err(404, "this job has no source model")
            return (200, b"solid mock\nendsolid mock\n", "application/octet-stream")
        r = re.fullmatch(r"api/queue/([0-9a-f]{12})", path)
        if r and m == "GET":  # a review job stays readable after it left the queue
            jb = find_any(r.group(1))
            if not jb or not sees(ident, jb):
                raise Err(404, "no such job")
            return ok(jb)
        r = re.fullmatch(r"api/queue/([0-9a-f]{12})/comments(?:/([0-9a-f]{8}))?", path)
        if r and m in ("POST", "DELETE"):
            jb = find_any(r.group(1))
            if not jb or not sees(ident, jb):
                raise Err(404, "no such job")
            return ok(review_comment(ident, jb, J() if m == "POST" else {}, r.group(2) if m == "DELETE" else None))
        if path == "api/_mock/review/reset":  # test hook: the review job as the page starts with
            reset_review(); MOCK_DECISIONS.clear(); MOCK_GCODE_ASKED.clear()
            return ok({"id": REVIEW_ID})
        r = re.fullmatch(r"api/queue/([0-9a-f]{12})/auto-start", path)
        if r and m == "POST":
            if not admin:
                raise Err(403, "rule: only an admin of the printer can change auto-start")
            jb = find(r.group(1))
            if jb["state"] not in WAITING:
                raise Err(409, "only waiting jobs can auto-start")
            on = bool(J().get("on"))
            jb["auto_start"] = on
            if on:
                jb["auto_hold"] = jb["auto_recheck_at"] = None
            return ok(jb)
        r = re.fullmatch(r"api/queue/([0-9a-f]{12})/(\w+)", path)
        if r and m == "POST":
            return ok(job_action(ident, r.group(1), r.group(2), J()))
        # slicing
        if path == "api/engine/filament":  # the first PLA of the printer's presets stands in for the real tray matching
            serial = (q.get("serial") or [""])[0]
            printer = PRINTERS.get(serial) or ({"model": "H2S"} if serial == RSERIAL else None)
            if not printer or not ENGINE:
                raise Err(404, "no engine")
            with open(os.path.join(ENGINE, "presets", printer["model"] + ".json")) as fh:
                names = [f["name"] for f in json.load(fh)["filaments"]]
            return ok({"filament": next(n for n in names if n.startswith("Bambu PLA Basic"))})
        if path == "api/jobs" and m == "POST":
            name = (q.get("name") or [""])[0]
            if not re.search(r"\.(stl|3mf|step|stp|obj)$", name, re.I):
                raise Err(400, "Upload an .stl, .3mf, .obj or .step file.")
            jid = secrets.token_hex(6)
            SLICES[jid] = {"id": jid, "filename": name, "state": "uploaded", "model": bytearray(raw)}
            return ok({"id": jid, "filename": name, "state": "uploaded"})
        r = re.fullmatch(r"api/jobs/([0-9a-f]{12})(?:/(\w+)(?:\.(\w+))?)?", path)
        if r and r.group(1) in SLICES:
            sl, what = SLICES[r.group(1)], r.group(2)
            shown = lambda: {**{k: v for k, v in sl.items() if k not in ("model", "gcode", "gcode_text")}, **make_job_state(sl)}
            if what is None and m == "GET":
                return ok(shown())
            if what == "slice" and m == "POST":
                b = J()
                if b.get("quality") not in QUALITY:
                    raise Err(400, "Unknown quality or plate.")
                MOCK_SLICES.append(b)
                sl.update(sliced_at=NOW(), quality=b["quality"], tray=b.get("tray"), bed=b.get("bed"), serial=b.get("serial"))
                return (202, {**sl, "state": "queued"}, "application/json")
            if what == "model" and m == "POST":  # a later part of the model
                sl["model"] += raw
                return ok({"id": sl["id"], "filename": sl["filename"], "state": "uploaded"})
            if what == "model" and m == "GET":
                return (200, bytes(sl.get("model") or CUBE), "application/octet-stream")
            if what == "gcode" and m == "POST":  # the browser's slice: the G-code is dropped, the numbers are kept
                sl.setdefault("gcode", bytearray()).extend(raw)
                if len(sl["gcode"]) >= int((q.get("total") or [len(raw)])[0]):
                    a = {k: v[0] for k, v in q.items()}
                    sl.update(sliced_at=NOW() - 10, quality=a["quality"], tray=a.get("tray"), bed=a.get("bed"), serial=a.get("serial"),
                              seconds=int(float(a.get("seconds", 0))), grams=float(a.get("grams", 0)), gcode_text=bytes(sl["gcode"]).decode("utf8", "replace"))
                    MOCK_SLICES.append({k: v for k, v in a.items() if k not in ("seconds", "grams", "metres", "slice_s", "engine", "filament", "offset", "total")})
                return ok(shown())
            if what == "plate" and r.group(3) == "png":
                return svg(plate_svg(sl["id"] + sl.get("quality", "")))
            if what == "plate" and r.group(3) == "gcode":
                return (200, gcode().encode(), "text/plain")
            if what == "queue" and m == "POST":
                b = J()
                if make_job_state(sl).get("state") != "done":
                    raise Err(409, "slice first")
                if b.get("target") == RSERIAL:
                    need_admin()
                    sent = {"folder": secrets.token_hex(6), "name": b.get("name") or sl["filename"], "sent_at": int(time.time())}
                    REMOTE["sent"].append(sent)
                    return ok({"remote": True, "folder": sent["folder"], "printer": RSERIAL, "host": REMOTE["repos"][0]["host"], "name": sent["name"]})
                if not (admin or visible(ident)):
                    raise Err(403, "rule: adding a job needs an active grant on the target printer")
                if b.get("target") not in ("any", *PRINTERS) or (b["target"] == "any" and not b.get("model")):
                    raise Err(400, "model is required for target any")
                st = make_job_state(sl)
                jb = job(secrets.token_hex(6), re.sub(r"\.\w+$", "", sl["filename"]) + ".gcode.3mf", b["target"], uid, "queued",
                         model=b.get("model", ""), grams=st["info"]["grams"], age=0)
                jb["options"].update(b.get("options") or {})
                if b.get("name"):
                    jb["name"] = b["name"]
                MOCK_QUEUED.append({"options": b.get("options"), "name": b.get("name")})
                if uid == "u-jonas":
                    jb["state"] = "pending_approval"
                JOBS.append(jb)
                return ok(jb)
        if path == "api/_mock/spools-down":
            SPOOLS_DOWN["on"] = (q.get("on") or ["1"])[0] == "1"
            return ok({"on": SPOOLS_DOWN["on"]})
        if path.startswith("api/spools") and SPOOLS_DOWN["on"]:
            raise Err(502, "Printer cloud filament library: Cloud answered HTTP 401 for /v1/design-user-service/my/filament/v2")
        if path == "api/_mock/nozzles":  # ?serial=..&d=0.4,0.6: the owner's library of a printer (hardened steel)
            PRINTERS[q["serial"][0]]["nozzles"] = [{"diameter": d, "type": "hardened_steel"} for d in q["d"][0].split(",") if d]
            return ok(PRINTERS[q["serial"][0]]["nozzles"])
        if path == "api/_mock/installed":  # ?serial=..&d=0.4&type=..: what the printer reports
            PRINTERS[q["serial"][0]]["nozzle"] = {"diameter": q["d"][0], "type": (q.get("type") or [""])[0]}
            return ok(PRINTERS[q["serial"][0]]["nozzle"])
        if path == "api/_mock/settle":  # ?kind=nozzle|load: the change happened, so its requests close
            items = NOZZLE_REQUESTS if q["kind"][0] == "nozzle" else LOAD_REQUESTS
            for r in list(items):
                if q["kind"][0] == "nozzle":
                    PRINTERS[r["printer"]]["nozzle"] = {"diameter": r["diameter"], "type": r["type"]}
                items.remove(r)
            return ok({"closed": True})
        if path == "api/nozzle-requests" and m == "GET":
            return ok([r for r in NOZZLE_REQUESTS if admin or r["printer"] in USER_PRINTERS])
        r = re.fullmatch(r"api/nozzle-requests/([0-9a-f]{12})", path)
        if r and m == "DELETE":
            req = next((x for x in NOZZLE_REQUESTS if x["id"] == r.group(1)), None)
            if not req:
                raise Err(404, "no such nozzle request")
            if not admin and req["user_id"] != uid:
                raise Err(403, "rule: only the requester or an admin of the printer can cancel this request")
            NOZZLE_REQUESTS.remove(req)
            return ok({"removed": req["id"]})
        r = re.fullmatch(r"api/printers/([^/]+)/nozzle-request", path)
        if r and m == "POST":
            b, s = J(), r.group(1)
            if s not in PRINTERS or not (admin or s in USER_PRINTERS):
                raise Err(403, "rule: you have no active grant on this printer")
            jb = request_job(b, s, uid, admin)
            old = next((x for x in NOZZLE_REQUESTS if x["job_id"] == jb["id"]), None)
            if old:
                return ok(old)
            req = {"id": secrets.token_hex(6), "printer": s, "diameter": b.get("diameter"), "type": b.get("type") or "", "note": b.get("note") or "",
                   "job_id": jb["id"], "job_name": jb["name"], "user_id": uid, "user_name": IDENT[ident]["name"], "created_at": int(NOW())}
            NOZZLE_REQUESTS.append(req)
            return ok(req)
        if path == "api/load-requests" and m == "GET":
            return ok([r for r in LOAD_REQUESTS if admin or r["printer"] in USER_PRINTERS])
        r = re.fullmatch(r"api/load-requests/([0-9a-f]{12})", path)
        if r and m == "DELETE":
            req = next((x for x in LOAD_REQUESTS if x["id"] == r.group(1)), None)
            if not req:
                raise Err(404, "no such load request")
            if not admin and req["user_id"] != uid:
                raise Err(403, "rule: only the requester or an admin of the printer can cancel this request")
            LOAD_REQUESTS.remove(req)
            return ok({"removed": req["id"]})
        r = re.fullmatch(r"api/spools/(\d+)/load-request", path)
        if r and m == "POST":
            b = J()
            sp = next((s for s in SPOOLS if s["id"] == r.group(1)), None)
            if not sp:
                raise Err(404, "no such spool")
            if b.get("printer") not in PRINTERS or not (admin or b["printer"] in USER_PRINTERS):
                raise Err(403, "rule: you have no active grant on this printer")
            if not PRINTERS[b["printer"]]["ams"]:
                raise Err(400, "this printer has no AMS")
            jb = request_job(b, b["printer"], uid, admin)
            old = next((x for x in LOAD_REQUESTS if x["job_id"] == jb["id"]), None)
            if old:
                return ok(old)
            req = {"id": secrets.token_hex(6), "spool_id": sp["id"], "spool_label": f"{sp['brand']} {sp['type']} {sp['name']}", "colour": sp["colour"],
                   "printer": b["printer"], "job_id": jb["id"], "job_name": jb["name"], "user_id": uid, "user_name": IDENT[ident]["name"],
                   "note": b.get("note") or "", "created_at": int(NOW())}
            LOAD_REQUESTS.append(req)
            return ok(req)
        if path == "api/spools":
            if m == "GET":
                return ok([dict(s, price_per_kg=PRICES.get(s["id"])) for s in SPOOLS])
            if not admin:
                raise Err(403, "rule: only admins of the spool's printer may change it")
            b = J(); price = b.pop("price_per_kg", None)
            sp = dict(cloud_spool("5" + secrets.token_hex(2), "", "", "", "", None, None), **b)
            SPOOLS.append(sp); PRICES[sp["id"]] = price
            return ok(dict(sp, price_per_kg=price))
        r = re.fullmatch(r"api/spools/(\d+)/prints", path)
        if r:
            its = []
            for it in history_out(ident, {})["items"]:
                used = [u for u in (it["job"] or {}).get("spools_used", []) if u["spool_id"] == r.group(1)]
                if used:
                    its.append(dict(it, spool_grams=sum(u["grams"] for u in used)))
            return ok({"items": its})
        r = re.fullmatch(r"api/spools/(\d+)", path)
        if r:
            sp = next((s for s in SPOOLS if s["id"] == r.group(1)), None)
            if not sp:
                raise Err(404, "no such spool")
            if not admin:
                raise Err(403, "rule: only admins of the spool's printer may change it")
            if m == "DELETE":
                SPOOLS.remove(sp)
                return ok({"removed": sp["id"]})
            b = J()
            if "price_per_kg" in b:
                PRICES[sp["id"]] = b.pop("price_per_kg")
            sp.update(b)
            return ok(dict(sp, price_per_kg=PRICES.get(sp["id"])))
        if path == "api/feedback" and m == "POST":
            b = J()
            if not isinstance(b.get("item"), str) or not b["item"] or not isinstance(b.get("description"), str) or not b["description"]:
                raise Err(400, "expected item and description")
            FEEDBACK.append(b)
            return ok({"ok": True})
        # admin-only
        if path.startswith("api/remote") or path.startswith("api/peers"):
            need_admin()
        if path == "api/peers" and m == "GET":
            return ok(PEERS)
        if path == "api/peers" and m == "POST":
            name = str(J().get("name") or "").strip()
            if not name:
                raise Err(400, "name must be 1 to 40 characters with a letter or digit in it")
            PEERS.append({"peer": re.sub(r"[^a-z0-9]+", "-", name.lower()).strip("-"), "name": name, "created_at": int(time.time())})
            return ok({**PEERS[-1], "code": "dwpeer1." + secrets.token_urlsafe(60)})
        r = re.fullmatch(r"api/peers/([a-z0-9-]+)", path)
        if r and m == "DELETE":
            PEERS[:] = [x for x in PEERS if x["peer"] != r.group(1)]
            return ok({})
        if path == "api/remotes" and m == "GET":
            return ok([{**r, "last_poll": int(time.time()) - 20, "last_error": None, "printers": 1} for r in REMOTE["repos"]])
        if path == "api/remotes" and m == "POST":
            b = J()
            if not str(b.get("code", "")).startswith("dwpeer1.") or not b.get("token"):
                raise Err(400, "not a valid Druckwerk pairing code")
            REMOTE["repos"].append({"repo": "friend/plates-" + secrets.token_hex(2), "host": "Friend", "peer": "mario", "added_at": int(time.time())})
            return ok(REMOTE["repos"][-1])
        r = re.fullmatch(r"api/remotes/([\w.%-]+)", path)
        if r and m == "DELETE":
            REMOTE["repos"][:] = [x for x in REMOTE["repos"] if x["repo"].replace("/", "%2F") != r.group(1)]
            return ok({})
        if path == "api/remote-printers" and m == "GET":
            if not REMOTE["repos"]:
                return ok([])
            host = REMOTE["repos"][0]
            t = int(time.time())
            return ok([{"host": host["host"], "repo": host["repo"], "peer": "mario", "serial": RSERIAL, "state": remote_state(), "read_at": t - (400 if REMOTE["late"] else 20),
                        "error": "GitHub not reachable: timed out" if REMOTE["late"] else None, "sent": REMOTE["sent"], "requests": REMOTE["asked"]}])
        r = re.fullmatch(r"api/remote-printers/([^/]+)/jobs/([0-9a-f]{12})/(cancel|move)", path)
        if r and m == "POST":
            rid = secrets.token_hex(6)
            REMOTE["asked"].append({"id": rid, "action": r.group(3), "job_id": r.group(2), "position": (J() or {}).get("position"), "created_at": int(time.time())})
            return ok({"id": rid})
        if path == "api/_mock/remote-late":  # ?on=1: the host repo cannot be read and its app is quiet
            REMOTE["late"] = (q.get("on") or ["1"])[0] == "1"
            return ok({})
        if path.startswith("api/grants") or path.startswith("api/ha/") or path.startswith("api/setup") or path == "api/integration":
            need_admin()
        if path == "api/grants" and m == "GET":
            return ok(GRANTS)
        if path == "api/grants" and m == "POST":
            b = J()
            g = {"id": secrets.token_hex(6), "user_id": b["user_id"], "user_name": USERS.get(b["user_id"], b["user_id"]), "printer": b["printer"],
                 "role": b.get("role", "user"), "until": b.get("until"), "condition_entity": b.get("condition_entity"),
                 "needs_approval": bool(b.get("needs_approval")), "active": True}
            GRANTS.append(g)
            return ok(g)
        r = re.fullmatch(r"api/grants/(\w+)", path)
        if r and m == "DELETE":
            GRANTS[:] = [g for g in GRANTS if g["id"] != r.group(1)]
            return ok({})
        if path == "api/ha/switches" and m == "POST":
            b = J()
            who, pr = USERS.get(b.get("user_id")), PRINTERS.get(b.get("printer"))
            if not who or not (pr or b.get("printer") == "*"):
                raise Err(400, "unknown user or printer")
            name = "Druckwerk %s %s" % (who, pr["name"] if pr else "All printers")
            return ok({"entity_id": "input_boolean." + re.sub(r"[^a-z0-9]+", "_", name.lower()), "name": name, "state": "off"})
        if path == "api/history":
            return ok(history_out(ident, q))
        if re.fullmatch(r"api/history/9/objects", path):
            return ok({"objects": MOCK_OBJECTS})
        r = re.fullmatch(r"api/history/([\w-]+)/(settings|queue|file|gcode)", path)
        if r:
            item = next((i for i in history_out(ident, {})["items"] if str(i["id"]) == r.group(1)), None)
            if not item:
                raise Err(404, "unknown history item")
            out = settings_out(item)
            if r.group(2) == "settings":
                return ok(out)
            if r.group(2) == "gcode":
                if not out["preview"]:
                    raise Err(404, "no G-code for this print")
                return (200, gcode().encode(), "text/plain")
            if r.group(2) == "file":
                if not out["download"]:
                    raise Err(404, "no stored file for this print")
                return (200, b"solid mock\nendsolid mock\n", "application/octet-stream")
            if not out["can_reprint"]:
                raise Err(409, "No stored file for this print: " + out["reason"] + " Slice the model again.")
            old = item.get("job") or {}
            jb = job(secrets.token_hex(6), re.sub(r"\W+", "_", item["title"]) + ".gcode.3mf", item["serial"], uid, "queued", age=0, grams=item.get("grams"))
            jb["options"] = dict(old.get("options") or jb["options"])
            jb["name"] = old.get("name") or item["title"]
            MOCK_QUEUED.append({"options": jb["options"], "name": jb["name"], "target": jb["target"], "history": str(item["id"])})
            JOBS.append(jb)
            return ok(jb)
        r = re.fullmatch(r"api/history/(\d+)/frame", path)
        if r:
            return svg(camera_svg(PRINTERS[H2S]))
        r = re.fullmatch(r"api/history/(\d+)/cover", path)  # the hub fetches the cloud's image and serves it itself
        if r:
            if int(r.group(1)) in BROKEN_COVERS:
                return (200, b"this is not an image", "image/png")
            return svg(plate_svg(r.group(1)))
        if path == "api/ha/users":
            need_admin()
            return ok(HA_USERS)
        if path == "api/ha/entities":
            doms = (q.get("domains") or [""])[0].split(",")
            return ok([e for e in ENTITIES if e["entity_id"].split(".")[0] in doms])
        if path == "api/integration":
            return ok({"url": "http://local-druckwerk:8099", "secret": "mock-secret-" + "0" * 20, "connected": False})
        if path == "api/setup" and m == "GET":
            return ok({"accounts": SETUP["accounts"], "printers": list(SETUP["printers"].values())})
        if path == "api/setup/login/start":
            b = J(); em = b.get("email", "")
            if not em or not b.get("password"):
                raise Err(400, "email and password are required")
            if "code" in em:
                return ok({"state": "need_code", "account": em})
            if "tfa" in em:
                return ok({"state": "need_tfa", "account": em})
            SETUP["accounts"].append({"id": secrets.token_hex(3), "email": em, "logged_in": True, "daemon_running": True})
            return ok({"state": "done", "account": em})
        if path == "api/setup/login/code":
            b = J()
            SETUP["accounts"].append({"id": secrets.token_hex(3), "email": b.get("email"), "logged_in": True, "daemon_running": True})
            return ok({"state": "done", "account": b.get("email")})
        r = re.fullmatch(r"api/setup/accounts/(\w+)", path)
        if r and m == "DELETE":
            SETUP["accounts"][:] = [a for a in SETUP["accounts"] if a["id"] != r.group(1)]
            return ok({})
        r = re.fullmatch(r"api/setup/printers/([^/]+)", path)
        if r and r.group(1) in SETUP["printers"]:
            p = SETUP["printers"][r.group(1)]
            if m == "PUT":
                p["configured"] = True; p["config"] = J(); OWNERS[r.group(1)] = p["config"].get("owner") or None
            else:
                p["configured"] = False
            return ok(p)
        raise Err(404, "no route " + m + " " + path)

    def do_GET(self): self.handle_any("GET")
    def do_POST(self): self.handle_any("POST")
    def do_PUT(self): self.handle_any("PUT")
    def do_DELETE(self): self.handle_any("DELETE")


if __name__ == "__main__":
    port = int(sys.argv[1]) if len(sys.argv) > 1 else 8099
    print(f"mock hub on http://127.0.0.1:{port}/?as=admin  (also user, admin-new)", flush=True)
    ThreadingHTTPServer(("127.0.0.1", port), H).serve_forever()
