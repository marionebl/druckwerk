"""Nozzles: the owner's library and requests to change the one in the printer (hub/printer_state.py reads what is installed)."""
import os
import threading

from queue_registry import read_json, write_json


def library(printer, now):
    """The owner's nozzles, with the installed one added when it is not among them."""
    out = list(printer.get("nozzles") or [])
    if now and not any(n["diameter"] == now["diameter"] and n["type"] == now["type"] for n in out):
        out.append(now)
    return out


def matches(now, diameter, type_=""):
    return bool(now) and now["diameter"] == diameter and (not type_ or now["type"] == type_)


class NozzleRequests:
    """Open requests to change a printer's nozzle; one per job (older ones have no job and block nothing)."""

    def __init__(self, data_dir):
        self.path = os.path.join(data_dir, "nozzle_requests.json")
        self.lock = threading.RLock()
        self.items = read_json(self.path, [])

    def add(self, req):
        """(request, created); the job's open request is returned as it is."""
        with self.lock:
            old = next((r for r in self.items if r.get("job_id") == req["job_id"]), None)
            if old:
                return old, False
            self.items.append(req)
            write_json(self.path, self.items)
            return req, True

    def remove(self, req_id):
        with self.lock:
            self.items = [r for r in self.items if r["id"] != req_id]
            write_json(self.path, self.items)

    def drop_jobs(self, active):
        """Close the requests of jobs that are no longer waiting; active is the set of waiting job ids."""
        with self.lock:
            left = [r for r in self.items if not r.get("job_id") or r["job_id"] in active]
            if len(left) != len(self.items):
                self.items = left
                write_json(self.path, self.items)

    def settle(self, now_of):
        """Close the requests whose nozzle the printer now has; now_of(serial) is its installed nozzle or None."""
        now = {serial: now_of(serial) for serial in {r["printer"] for r in list(self.items)}}  # may ask the bridge: not under the lock
        with self.lock:
            left = [r for r in self.items if not matches(now.get(r["printer"]), r["diameter"], r["type"])]
            if len(left) != len(self.items):
                self.items = left
                write_json(self.path, self.items)
