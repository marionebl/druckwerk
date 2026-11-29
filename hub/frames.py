"""Last camera frame of each print. While a printer prints, the app keeps its newest camera still (one a minute) and
takes one more when the print ends. A history item shows the newest frame taken during its print or just after its end.
"""
import http.client
import json
import os
import sys
import threading

import history
from queue_registry import write_json

ACTIVE = ("running", "pause", "prepare")
EVERY = 60  # seconds between stills while printing; the bridge's open stream makes a still cheap
GAP = 600  # a print seen again after this long (an app restart) gets no end frame: the plate may be cleared by now
SLACK = 120  # the cloud's end time and the app's end frame differ by a tick and the fetch
KEEP = 300  # prints with a frame kept on disk
TIMEOUT = 120
STALE = 1800  # the bridge can lose a printer's status while it prints; its last view still counts this long


def log(msg):
    print("druckwerk: frames: " + msg, file=sys.stderr, flush=True)


class Frames:
    def __init__(self, app):
        self.app = app
        self.dir = os.path.join(app.data_dir, "frames")
        self.lock = threading.Lock()
        self.busy, self.tried = set(), {}
        try:
            with open(os.path.join(self.dir, "index.json")) as f:
                self.index = json.load(f)
        except (OSError, ValueError):
            self.index = []  # [{serial, task, first, last, file, final}], oldest first

    def open_entry(self, serial):
        return next((e for e in reversed(self.index) if e["serial"] == serial and not e["final"]), None)

    def tick(self):
        """From the app's ticker: a still per minute while a printer prints, one more when the print ends."""
        now = self.app.clock()
        for p in self.app.registry.all():
            serial = p["serial"]
            try:
                v, age = self.app.status_entry(serial)
            except Exception as e:  # noqa: BLE001 - one printer must not stop the others
                log("%s: %s" % (serial, e))
                continue
            status = (v or {}).get("status")
            if status is None or age > STALE:
                continue
            with self.lock:
                cur = self.open_entry(serial)
                if cur and (now - cur["last"] > GAP or (status in ACTIVE and v.get("task_name") and cur["task"]
                                                         and v["task_name"] != cur["task"])):
                    cur["final"] = True  # the end was missed; its last still stays
                    self.save()
                    cur = None
            if status in ACTIVE:
                if now - self.tried.get(serial, float("-inf")) >= EVERY:
                    self.grab(serial, v.get("task_name"), final=False)
            elif cur:
                self.grab(serial, None, final=True)

    def grab(self, serial, task, final):
        with self.lock:
            if serial in self.busy:
                return
            self.busy.add(serial)
        self.tried[serial] = self.app.clock()
        threading.Thread(target=self._grab, args=(serial, task, final), name="druckwerk-frame", daemon=True).start()

    def _grab(self, serial, task, final):
        try:
            try:
                jpeg = self.fetch(serial)
            except Exception as e:  # noqa: BLE001 - camera or bridge down: the last still stays
                log("%s: %s" % (serial, e))
                jpeg = None
            now = self.app.clock()
            with self.lock:
                cur = self.open_entry(serial)
                if cur is None:
                    if final or not jpeg:
                        return
                    cur = {"serial": serial, "task": task, "first": now, "last": now,
                           "file": "%s-%d.jpg" % (serial, int(now * 1000)), "final": False}
                    self.index.append(cur)
                if jpeg:
                    os.makedirs(self.dir, exist_ok=True)
                    tmp = os.path.join(self.dir, cur["file"] + ".tmp")
                    with open(tmp, "wb") as f:
                        f.write(jpeg)
                    os.replace(tmp, os.path.join(self.dir, cur["file"]))
                    cur["last"], cur["task"] = now, task or cur["task"]
                cur["final"] = final
                self.prune()
                self.save()
        finally:
            with self.lock:
                self.busy.discard(serial)

    def fetch(self, serial):
        """The bridge's newest still (the open stream's last keyframe), as JPEG bytes."""
        conn = http.client.HTTPConnection(*self.app.bridge, timeout=TIMEOUT)
        try:
            conn.request("GET", "/api/camera/%s/snapshot" % serial)
            r = conn.getresponse()
            raw = r.read()
        finally:
            conn.close()
        if r.status != 200 or not (r.getheader("Content-Type") or "").startswith("image/jpeg"):
            raise RuntimeError("the camera gave no picture (HTTP %s)" % r.status)
        return raw

    def prune(self):
        for e in self.index[:-KEEP]:
            try:
                os.remove(os.path.join(self.dir, e["file"]))
            except OSError:
                pass
        self.index = self.index[-KEEP:]

    def save(self):
        os.makedirs(self.dir, exist_ok=True)
        write_json(os.path.join(self.dir, "index.json"), self.index)

    def match(self, serial, start, end, names=()):
        """The newest frame of `serial` taken from `start` to SLACK after `end` (end None: it still runs), or None.
        A frame of a print with one of `names` wins: a next print can start within the slack."""
        lo = start if start is not None else end
        if lo is None:
            return None
        hi = (end if end is not None else self.app.clock()) + SLACK
        with self.lock:
            hits = [e for e in self.index if e["serial"] == serial and lo <= e["last"] <= hi]
        hits = [e for e in hits if history.key(e["task"]) in names] or hits
        return max(hits, key=lambda e: e["last"]) if hits else None

    def path(self, entry):
        return os.path.join(self.dir, entry["file"])
