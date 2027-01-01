"""The Rust code for tests without a running hub: `druckwerk testlink` (hub/server/src/hub/testlink.rs, debug builds only).

One process per test run takes JSON calls on stdin. The Rust side asks back for what the app gives the queue (states, services).
"""
import base64
import itertools
import json
import os
import subprocess
import tempfile
import threading
import time

from rustapp import BINARY


class QueueError(Exception):
    pass


class NotFound(QueueError):
    pass


class Forbidden(QueueError):
    pass


class Unauthorized(Exception):
    pass


class HttpError(Exception):
    """Any other refusal, with its HTTP status."""

    def __init__(self, status, text):
        super().__init__(text)
        self.status = status


ERRORS = {400: ValueError, 401: Unauthorized, 403: Forbidden, 404: NotFound, 409: QueueError}


class Link:
    def __init__(self):
        self.process, self.errors = None, tempfile.TemporaryFile("w+")
        self.ids, self.wait, self.objects, self.lock = itertools.count(1), {}, {}, threading.Lock()

    def start(self):
        self.process = subprocess.Popen([BINARY, "testlink"], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=self.errors,
                                        text=True, bufsize=1)
        threading.Thread(target=self.read, daemon=True).start()

    def send(self, message):
        with self.lock:
            if not self.process:
                self.start()
            self.process.stdin.write(json.dumps(message) + "\n")
            self.process.stdin.flush()

    def read(self):
        for line in self.process.stdout:
            message = json.loads(line)
            if "answer" in message:
                waiting = self.wait.pop(message["answer"])
                waiting.answer = message
                waiting.set()
            else:
                threading.Thread(target=self.call_back, args=(message,), daemon=True).start()

    def call_back(self, m):
        out = {"callback": m["callback"]}
        try:
            out["value"] = self.objects[m["object"]].answer(m["name"], m["args"])
        except Exception as e:  # noqa: BLE001 - the Rust side gets each failure
            status = 400 if isinstance(e, ValueError) else getattr(e, "status", 500)
            out.update(error=str(e) or type(e).__name__, status=status, unsure=getattr(e, "unsure", False))
        self.send(out)

    def call(self, name, *args, object=0):
        waiting, id = threading.Event(), next(self.ids)
        self.wait[id] = waiting
        self.send({"id": id, "object": object, "name": name, "args": args})
        while not waiting.wait(1):
            if self.process.poll() is not None:
                raise RuntimeError("the Rust process ended")
        out = waiting.answer
        if "error" in out:
            status, text = out["status"], out["error"]
            raise ERRORS[status](text) if status in ERRORS else HttpError(status, text)
        return out["value"]

    def log(self):
        """What the Rust process wrote to its log."""
        return os.pread(self.errors.fileno(), 1 << 24, 0).decode()

    def new(self, object):
        id = next(self.ids)
        self.objects[id] = object
        return id


LINK = Link()
call = LINK.call


def from_base64(text):
    return None if text is None else base64.b64decode(text)


class Linked:
    """A Python object with a Rust one behind it; `calls` maps its methods to calls without special arguments."""

    calls = {}

    def __init__(self, kind, *args):
        self.id = LINK.new(self)
        self.call(kind, *args)

    def call(self, name, *args):
        return call(name, *args, object=self.id)

    def __getattr__(self, name):
        if name in type(self).calls:
            return lambda *args: self.call(type(self).calls[name], *args)
        raise AttributeError(name)


class Registry(Linked):
    calls = {n: "registry." + n for n in ("get", "all", "set_owner", "remove", "mark_removed", "is_removed")}

    def __init__(self, data_dir):
        super().__init__("Registry", str(data_dir))

    def put(self, serial, **fields):
        return self.call("registry.put", serial, fields)

    def set_plate(self, serial, plate, manual=True):
        return self.call("registry.set_plate", serial, plate, manual)


class PlatePlan(Linked):
    calls = {n: "plan." + n for n in ("plate", "layout_of", "finished", "shifted_file", "stop_measuring")}

    def __init__(self, data_dir, share, clock=time.time, keep=lambda path: False, beside=lambda serial: True):
        self.clock, self.keep, self.beside = clock, keep, beside
        super().__init__("PlatePlan", str(data_dir), str(share))

    def answer(self, name, args):
        return getattr(self, name)(*args)

    def set_state(self, serial, state, why="", parts=None):
        return self.call("plan.set_state", serial, state, why, parts)


class Caller:
    def __init__(self, user_id="", name="", display="", internal=False):
        self.user_id, self.name, self.display, self.internal = user_id, name, display or name, internal

    @property
    def fields(self):
        return [self.user_id, self.name, self.display, self.internal]


class Grants(Linked):
    calls = {"remove": "grants.remove", "is_active": "grants.is_active", "migrate_owners": "grants.migrate_owners"}

    def __init__(self, registry, data_dir, get_state, clock):
        self.get_state, self.clock, self.get_user = get_state, clock, lambda user_id: None
        super().__init__("Access", registry.id, str(data_dir))

    def answer(self, name, args):
        if name == "is_admin":
            return bool((self.get_user(*args) or {}).get("is_admin"))
        return getattr(self, name)(*args)

    @property
    def items(self):
        return self.call("grants.all")

    def add(self, user_id, printer, **fields):
        return self.call("grants.add", dict(fields, user_id=user_id, printer=printer))


class Access:
    def __init__(self, registry, grants, get_user):
        self.registry, self.grants, self.get_user = registry, grants, get_user
        grants.get_user = lambda user_id: self.get_user(user_id)

    def is_global_admin(self, caller):
        return self.grants.call("is_global_admin", caller.fields)

    def role(self, caller, serial):
        return self.grants.call("role", caller.fields, serial)

    def serials_of(self, job):
        return self.grants.call("serials_of", job)

    def job_allowed(self, job, serial):
        return self.grants.call("job_allowed", job, serial)

    def bind(self, queue, caller):
        queue.access = self
        return Bound(lambda name, *args: queue.fresh(lambda: self.grants.call("bound." + name, queue.id, caller.fields, args)))


NEW_JOB = ("file", "source", "target", "model", "filaments", "options", "name", "review", "source_model")


class Calls:
    """The queue's methods with their defaults, on `self.do(name, *args)`."""

    def start(self, serial, plate_clear=False, job_id=None, confirmed=False, plate=None, detect=True):
        return self.do("start", serial, plate_clear, job_id, confirmed, plate, detect)

    def cancel(self, id, force=False):
        return self.do("cancel", id, force)

    def move(self, id, target, model=""):
        return self.do("move", id, target, model)

    def edit(self, id, name=None, options=None):
        return self.do("edit", id, name, options)


class Bound(Calls):
    def __init__(self, do):
        self.do = do

    def add(self, file, source="", target="any", **fields):
        return self.do("add", dict(fields, file=file, source=source, target=target))

    def add_dry(self, target, ams_id, temp, hours, filament="", name=None):
        return self.do("add_dry", target, {"ams_id": ams_id, "temp": temp, "hours": hours, "filament": filament}, name)

    def reorder(self, id, position, scope=None):
        return self.do("reorder", id, position, scope)

    def reject(self, id, note=None):
        return self.do("reject", id, note)

    def approve(self, id, variant=None):
        return self.do("approve", id, variant)

    def grants_add(self, **fields):
        return self.do("grants_add", fields)

    def __getattr__(self, name):
        return lambda *args: self.do(name, *args)


class Job(dict):
    """One object per job, kept equal to the Rust one; a write goes to the Rust side."""

    queue = None

    def __setitem__(self, key, value):
        dict.__setitem__(self, key, value)
        self.queue.push()

    def update(self, *args, **fields):
        dict.update(self, *args, **fields)
        self.queue.push()

    def pop(self, *args):
        out = dict.pop(self, *args)
        self.queue.push()
        return out


class Queue(Linked, Calls):
    calls = {n: n for n in ("set_auto_start", "retry", "delete_comment", "skip", "find_any", "stop_dry", "observe", "tick", "_busy")}
    HOOKS = ("get_state", "call_service", "get_trays", "send_print", "get_nozzle", "get_bed", "get_requests", "has_file", "on_drop", "on_drop_file", "on_adopt",
             "stop_print", "busy_until", "set_speed", "detect_plate", "get_start_state", "job_allowed")

    def __init__(self, registry, data_dir, get_state, call_service, get_trays=None, clock=time.time, start_timeout=600, dry=None, planner=None, **hooks):
        self.lock = threading.RLock()
        self.__dict__.update(dict.fromkeys(self.HOOKS), registry=registry, get_state=get_state, call_service=call_service, get_trays=get_trays,
                             clock=clock, dry=dry, access=None, known={}, lists=([], []), **hooks)
        super().__init__("Queue", registry.id, str(data_dir), start_timeout, planner.id if planner else None)

    def answer(self, name, args):
        if name == "clock":
            return self.clock()
        if name == "is_admin":
            return bool((self.access.get_user(*args) or {}).get("is_admin"))
        if name == "get_start_state":
            return (self.get_start_state or self.get_state)(*args)
        if name.startswith("dry_"):
            if self.dry:
                out = getattr(self.dry, name[4:])(*args)
                return out if name == "dry_state" else None
            if name == "dry_start":
                raise RuntimeError("drying is not available")
            return None
        if name == "stop_print" and not self.stop_print:
            raise QueueError("this app cannot stop a print; stop it on the printer")
        hook = getattr(self, name)
        if not hook:
            return {"job_allowed": True, "has_file": True, "get_requests": [], "on_adopt": args and args[0]}.get(name)
        out = hook(*args)
        if name == "on_adopt":
            return args[0]
        return bool(out) if name in ("job_allowed", "has_file") else None if name in ("call_service", "send_print", "set_speed", "on_drop", "on_drop_file") else out

    def do(self, name, *args):
        return self.fresh(lambda: self.call(name, *args))

    def fresh(self, run):
        try:
            return self.live(run())
        finally:
            self.lists = (self.jobs, self.history)

    def live(self, out):
        if not isinstance(out, dict) or "state" not in out or "id" not in out:
            return out
        job = self.known.setdefault(out["id"], Job())
        job.queue = self
        if dict(job) != out:
            dict.clear(job)
            dict.update(job, out)
        return job

    def push(self):
        self.call("set_lists", *self.lists)

    def __getattr__(self, name):
        if name in self.calls:
            return lambda *args: self.do(name, *args)
        raise AttributeError(name)

    @property
    def jobs(self):
        self.lists = ([self.live(j) for j in self.call("jobs")], self.lists[1])
        return self.lists[0]

    @property
    def history(self):
        self.lists = (self.lists[0], [self.live(j) for j in self.call("history")])
        return self.lists[1]

    def add(self, file, source="", target="any", model="", filaments=None, options=None, owner_user_id=None, owner_name="", pending=False, name=None,
            review=None, source_model=None):
        fields = dict(zip(NEW_JOB, (file, source, target, model, filaments, options, name, review, source_model), strict=True))
        return self.do("add", fields, owner_user_id, owner_name, pending)

    def add_dry(self, target, ams_id, temp, hours, filament="", owner_user_id=None, owner_name="", pending=False, name=None):
        fields = {"ams_id": ams_id, "temp": temp, "hours": hours, "filament": filament}
        return self.do("add_dry", target, fields, name, owner_user_id, owner_name, pending)

    def reorder(self, id, position, owner=None, scope=None):
        return self.do("reorder", id, position, owner, scope)

    def hold_auto_start(self, id, why, check=None, recheck_at=None):
        return self.do("hold_auto_start", id, why, check, recheck_at)

    def approve(self, id, variant=None, by=""):
        return self.do("approve", id, variant, by)

    def reject(self, id, note=None, by=""):
        return self.do("reject", id, note, by)

    def add_comment(self, id, fields, author="", user_id=""):
        return self.do("add_comment", id, fields, author, user_id)

    def blocked(self, job, fresh=False):
        return self.do("blocked", job, fresh)

    def next_for(self, serial, fresh=False):
        return self.do("next_for", serial, fresh)

    def snapshot(self):
        return self.do("snapshot")

    def expected_starts(self):
        return self.do("expected_starts")

    def _save(self):
        self.do("save")

    def _finish(self, job, state, error=None):
        return self.do("_finish", job["id"], state, error)


class HA(Linked):
    """Home Assistant at the given addresses."""

    def __init__(self, core, ws_url, token, idle=600):
        self.address, self.idle, self.heard = [core, ws_url, token], idle, None
        self.id = LINK.new(self)

    def answer(self, name, args):
        self.heard(*args)

    def command(self, kind, **fields):
        return self.call("ha.command", *self.address, kind, fields)

    def states(self):
        return self.call("ha.states", *self.address)

    def fire_event(self, kind, data):
        return self.call("ha.fire_event", *self.address, kind, data)

    def watch_events(self, kind, heard):
        """Calls heard(data, user id) until stop()."""
        self.heard = heard
        self.call("ha.watch_events", *self.address, kind, self.idle)

    def watch_states(self, heard):
        self.heard = heard
        self.call("ha.watch_states", *self.address)

    def stop(self):
        self.call("ha.stop")
