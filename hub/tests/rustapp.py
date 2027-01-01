"""The Rust hub for the tests: the `druckwerk hub` process, a Home Assistant on HTTP and websocket, and the test hook.

Only a debug build has the hook (hub/server/src/hub/testhook.rs). `App` gives the parts without a route the names that the tests use.
"""
import base64
import hashlib
import json
import os
import socket
import struct
import subprocess
import threading
import time
import urllib.error
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

SERVER = os.path.join(os.path.dirname(os.path.dirname(os.path.abspath(__file__))), "server")
BINARY = os.environ.get("DRUCKWERK", os.path.join(SERVER, "target", "debug", "druckwerk"))


class CoreHandler(BaseHTTPRequestHandler):
    """Serves one FakeHA (server.ha) as Home Assistant's REST API and websocket."""

    protocol_version = "HTTP/1.1"

    def log_message(self, *a):
        pass

    def answer(self, code, body):
        data = json.dumps(body).encode()
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def run(self, call):
        try:
            self.answer(200, call())
        except Exception as e:  # noqa: BLE001 - a fake that raises is a Home Assistant that refuses
            self.answer(getattr(e, "status", 500), {"message": str(e)})

    def do_GET(self):
        if self.headers.get("Upgrade"):
            return self.websocket()
        if self.path == "/states":
            return self.run(lambda: list(self.server.ha.states().values()))
        if self.path == "/addons/self/info":
            return self.answer(200, {"data": {"hostname": "hub-host"}})
        self.answer(404, {"message": "no"})

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers.get("Content-Length") or 0)) or b"{}")
        path, _, query = self.path.partition("?")
        kind, *rest = path.strip("/").split("/")
        if kind == "services":
            return self.run(lambda: self.server.ha.call_service(rest[0], rest[1], body, **({"response": True} if query else {})))
        if kind == "events":
            return self.run(lambda: self.server.ha.fire_event(rest[0], body))
        self.answer(404, {"message": "no"})

    def websocket(self):
        key = self.headers["Sec-WebSocket-Key"] + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"
        self.send_response(101)
        self.send_header("Upgrade", "websocket")
        self.send_header("Connection", "Upgrade")
        self.send_header("Sec-WebSocket-Accept", base64.b64encode(hashlib.sha1(key.encode()).digest()).decode())
        self.end_headers()
        self.close_connection = True
        try:
            self.say({"type": "auth_required"})
            self.hear()
            self.say({"type": "auth_ok"})
            m = self.hear()
            mid, kind = m.pop("id"), m.pop("type")
            try:
                self.say({"id": mid, "type": "result", "success": True, "result": self.server.ha.command(kind, **m)})
            except Exception as e:  # noqa: BLE001
                self.say({"id": mid, "type": "result", "success": False, "error": {"message": str(e)}})
        except (OSError, EOFError):
            pass

    def say(self, message):
        data = json.dumps(message).encode()
        head = bytes([0x81, len(data)]) if len(data) < 126 else struct.pack("!BBH" if len(data) < 65536 else "!BBQ", 0x81,
                                                                            126 if len(data) < 65536 else 127, len(data))
        self.wfile.write(head + data)
        self.wfile.flush()

    def hear(self):
        head = self.take(2)
        n = head[1] & 127
        n = struct.unpack("!H", self.take(2))[0] if n == 126 else struct.unpack("!Q", self.take(8))[0] if n == 127 else n
        mask = self.take(4)
        data = bytes(b ^ mask[i % 4] for i, b in enumerate(self.take(n)))
        if head[0] & 15 == 8:
            raise EOFError
        return json.loads(data)

    def take(self, n):
        data = self.rfile.read(n)
        if len(data) < n:
            raise EOFError
        return data


class HAError(Exception):
    """A fake Home Assistant that raises this answers 500 with the text."""


class HAUnavailable(HAError):
    """The gateway's answer while Home Assistant starts."""

    status = 502


class HubError(Exception):
    def __init__(self, status, text):
        super().__init__(text)
        self.status, self.code = status, status


class Record(dict):
    """A dict of the server's state: a read asks the server again, a write goes back to it."""

    def __init__(self, data, read, write):
        super().__init__(data)
        self._read, self._write = read, write

    def _fresh(self):
        now = self._read()
        if now is not None:
            dict.clear(self)
            dict.update(self, now)
        return self

    def __getitem__(self, key):
        return dict.__getitem__(self._fresh(), key)

    def get(self, key, default=None):
        return dict.get(self._fresh(), key, default)

    def __contains__(self, key):
        return dict.__contains__(self._fresh(), key)

    def __eq__(self, other):
        return dict.__eq__(self._fresh(), other._fresh() if isinstance(other, Record) else other)

    def __ne__(self, other):
        return not self == other

    __hash__ = None

    def update(self, *a, **kw):
        dict.update(self._fresh(), *a, **kw)
        self._write(dict(self))

    def __setitem__(self, key, value):
        self.update({key: value})

    def pop(self, key, *default):
        out = dict.pop(self._fresh(), key, *default)
        self._write(dict(self))
        return out


class Jobs:
    """The queue's jobs, or its history, as a list."""

    def __init__(self, app, which):
        self.app, self.which = app, which

    def all(self):
        return self.app.hook(self.which)

    def put(self, jobs):
        self.app.hook("set_jobs", *((jobs, None) if self.which == "jobs" else (None, jobs)))

    def record(self, job):
        def read():
            return next((j for w in ("jobs", "history") for j in self.app.hook(w) if j["id"] == job["id"]), None)

        def write(data):
            self.put([data if j["id"] == job["id"] else j for j in self.all()])
        return Record(job, read, write)

    def __iter__(self):
        return iter([self.record(j) for j in self.all()])

    def __len__(self):
        return len(self.all())

    def __getitem__(self, i):
        got = self.all()[i]
        return [self.record(j) for j in got] if isinstance(i, slice) else self.record(got)

    def __eq__(self, other):
        return self.all() == other

    def __add__(self, other):
        return list(self) + list(other)

    def __repr__(self):
        return repr(self.all())

    def append(self, job):
        self.put(self.all() + [job])

    def insert(self, i, job):
        jobs = self.all()
        jobs.insert(i, job)
        self.put(jobs)

    def pop(self, i=-1):
        jobs = self.all()
        out = jobs.pop(i)
        self.put(jobs)
        return out

    def clear(self):
        self.put([])

    def __setitem__(self, i, value):
        jobs = self.all()
        jobs[i] = value
        self.put(jobs)


class Part:
    """`part.name(*args)` calls the hook `<prefix><name>`."""

    def __init__(self, app, **names):
        self.__dict__.update({k: (lambda *a, _hook=v: app.hook(_hook, *a)) for k, v in names.items()})


class App:
    def __init__(self, hub, env):
        self.hub, self.data_dir = hub, env["HUB_DATA"]
        self.media_dir, self.share = os.path.join(env["HUB_MEDIA"], "druckwerk"), env["SLICER_SHARE"]
        with socket.socket() as s:
            s.bind(("127.0.0.1", 0))
            self.port = s.getsockname()[1]
        os.makedirs(self.data_dir, exist_ok=True)
        self.log_path = os.path.join(self.data_dir, "..", "hub.log")
        self.seen_states = None
        env = dict(os.environ, SLICER_PORT=str(self.port), SLICER_HOST="127.0.0.1", RUST_BACKTRACE="1", **env)
        with open(self.log_path, "ab") as log:
            self.process = subprocess.Popen([BINARY, "hub"], env=env, stderr=log, stdout=log)
        for _ in range(500):
            try:
                socket.create_connection(("127.0.0.1", self.port), 1).close()
                break
            except OSError:
                if self.process.poll() is not None:
                    raise RuntimeError("the hub ended: " + self.log())
                time.sleep(0.01)
        self.secret = self.hook("secret")
        self.registry = Registry(self)
        self.queue = Queue(self)
        self.plates = Part(self, plate="plate", set_state="set_plate_state", layout_of="layout_of", stop_measuring="stop_measuring")
        self.grants = Grants(self)
        self.peers = Peers(self)
        self.loads, self.nozzle_requests = Requests(self, "loads"), Requests(self, "nozzle_requests")
        self.prices = Part(self, set="prices_set", get="price")
        self.watchdog = Part(self, started="watch", tick="watch_tick", watches="watches")
        self.notifier = Part(self, flush="flush", on_action="on_action", recipients="recipients", pushed="pushed")
        self.sender = Part(self, result="sender_result", set="sender_set")
        self.get_user = lambda id: self.hook("user", id)
        self.cloud_file = lambda item: self.hook("cloud_file", item)
        self.drop_job_files = lambda job: self.hook("drop_job_files", job)
        self.autostart = Part(self, plate_check="plate_check", apply_plate="apply_plate")
        self.tick_all = lambda: self.hook("tick_all")
        self.printer_status = lambda serial, max_age=None: self.hook("status", serial, max_age)
        self.on_state = lambda entity, state: self.hook("on_state", entity, state)
        self.discovery = lambda: self.hook("discovery")
        self.settle = lambda job: self.hook("settle", job)
        self.clear_cache = lambda key="": self.hook("forget_cache", key)
        self.wait_idle = lambda: self.hook("wait_idle")

    def log(self):
        with open(self.log_path) as f:
            return f.read()

    def hook(self, name, *args):
        self.look_at_home_assistant()
        return self.call(name, *args)

    def call(self, name, *args):
        req = urllib.request.Request("http://127.0.0.1:%d/__test/%s" % (self.port, name), json.dumps(args).encode(), method="POST")
        try:
            with urllib.request.urlopen(req, timeout=60) as r:
                return json.loads(r.read())
        except urllib.error.HTTPError as e:
            raise HubError(e.code, json.loads(e.read())["error"]) from None

    def look_at_home_assistant(self):
        """The hub keeps the states for 3 s and the test clock stands still, so a changed fake needs a push."""
        now = repr(self.hub.ha.s) + str(self.hub.ha.__dict__.get("states"))
        if now != self.seen_states:
            self.seen_states = now
            self.call("forget_states")

    def stop(self):
        self.process.kill()
        self.process.wait()

    def entity(self, printer, name):
        kinds = {"stage": "current_stage", "print_status": "print_status"}
        return "sensor.%s_%s" % (printer["prefix"], kinds.get(name, name))


class Registry:
    def __init__(self, app):
        self.app = app
        self.is_removed = lambda serial: app.hook("registry_is_removed", serial)
        self.remove = lambda serial: app.hook("registry_remove", serial)
        self.mark_removed = lambda serial: app.hook("registry_mark_removed", serial)
        self.set_owner = lambda serial, user: app.hook("set_owner", serial, user)
        self.set_plate = lambda serial, plate, manual=True: app.hook("set_plate", serial, plate, manual)

    def put(self, serial, **fields):
        return self.app.hook("registry_put", serial, fields)

    def all(self):
        return self.app.hook("printers")

    def get(self, serial):
        data = self.app.hook("registry_get", serial)
        return data and Record(data, lambda: self.app.hook("registry_get", serial), lambda d: self.app.hook("registry_set", serial, d))

    @property
    def printers(self):
        return {p["serial"]: self.get(p["serial"]) for p in self.all()}


class Peers:
    def __init__(self, app):
        self.app = app

    def add(self, name):
        return self.app.hook("peer_add", name)

    @property
    def items(self):
        return self.app.hook("peers")


class Requests:
    """Open requests to load a spool or to change the nozzle."""

    def __init__(self, app, name):
        self.app, self.name = app, name

    @property
    def items(self):
        return self.app.hook(self.name)

    def add(self, request):
        return self.app.hook("load_add", request)


class Queue:
    def __init__(self, app):
        self.app, self._jobs, self._history = app, Jobs(app, "jobs"), Jobs(app, "history")

    jobs = property(lambda self: self._jobs, lambda self, v: self._jobs.put(list(v)))
    history = property(lambda self: self._history, lambda self, v: self._history.put(list(v)))

    def _finish(self, job, state, error=None):
        return self.app.hook("finish", job["id"], state, error)

    def _save(self):
        self.app.hook("save_queue")

    def get_job(self, id):
        return next(j for j in self._jobs if j["id"] == id)


class Grants:
    def __init__(self, app):
        self.app = app

    def add(self, user, printer, **kw):
        return self.app.hook("grant_add", dict(kw, user_id=user, printer=printer))

    def remove(self, id):
        return self.app.hook("grant_remove", id)

    @property
    def items(self):
        return self.app.hook("grants")

    def clear(self):
        for g in self.items:
            self.remove(g["id"])


class SliceJobs:
    """The slicer's jobs by id."""

    def __init__(self, hub):
        self.hub = hub

    def __getitem__(self, id):
        app = self.hub.app
        return Record(app.hook("slice_job", id), lambda: app.hook("slice_job", id), lambda d: app.hook("slice_save", d))

    def __setitem__(self, id, job):
        self.hub.app.hook("slice_save", job)

    def __contains__(self, id):
        return self.hub.app.hook("slice_job", id) is not None

    def pop(self, id):
        self.hub.app.hook("slice_forget", id)


def serve_core(ha):
    server = ThreadingHTTPServer(("127.0.0.1", 0), CoreHandler)
    server.ha, server.daemon_threads = ha, True
    threading.Thread(target=server.serve_forever, kwargs={"poll_interval": 0.02}, daemon=True).start()
    return server
