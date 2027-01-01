"""Mock of the boocloud-bridge daemon: `python3 mock_daemon.py <credentials.toml> <port>`.
Serves the printers listed in that credentials file, reports it (and HOME) in /health, records /print bodies.
Test controls by environment (they survive a restart of the mock):
  MOCK_STARTS=<file>  one line is appended at every start
  MOCK_IGNORE_PUSHALL=<file>  while the file exists a pushall changes nothing, like a plugin that stopped delivering MQTT
The status is idle: sequence_id and t_utc change only when a pushall command arrives.
  MOCK_SNAPSHOT=<file>  when set: minting a camera URL (/camera/<serial>/url?full=1) answers the callback timeout while the file does
    not exist, and the camera worker's snapshot answers a JPEG
  MOCK_STATUS_LOG=<file>  one line is appended at every /status call
  MOCK_STATUS_SLOW=<file>  while the file exists /status waits the seconds written in it before it answers
  MOCK_STATUS_504=<file>  while the file exists /status answers 504 at once, like a daemon that has had no report for 180 s
  MOCK_SLOW=<seconds>  a /print for slow.gcode.3mf takes this long
  MOCK_LIVE_MINT_FAIL=<file>  while the file exists, the next camera URL mint answers the callback timeout and deletes it
  MOCK_LIVE_DROP=<file>  when the file exists, the running live stream of the serial in it ends, as when the cloud tunnel drops
  MOCK_WORKER=<Python code>  the camera worker runs this instead
  MOCK_PRINTER=<folder>  the printer behind the MQTT connection. The daemon connects to the port in the file "mqtt" and never reads,
    "state" holds its gcode_state, a /print or /command that finds "hang-print" or "hang-command" deletes it and does not answer,
    and "events" gets one line per start, status, pushall and print
`mock_daemon.py camera <live|snapshot>` is the camera worker: it reads the URL from stdin and writes the header line and the body
to stdout. Both processes record events in $HOME/mock_live_log (GET /live-log). The daemon's own /live and /snapshot routes
answer 404 and record "daemon-live" and "daemon-snapshot": nothing should ask for them any more."""
import base64
import json
import os
import socket
import subprocess
import sys
import tempfile
import time
import tomllib
from urllib.parse import parse_qs, urlsplit
from email.parser import BytesParser
from email.policy import default
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

AMS = {"ams": {"ams": [{"id": "0", "tray": [{"id": "0", "tray_type": "PLA", "tray_color": "FF0000FF"}]}]}, "vt_tray": {}}

# info: hex string, bits 0-3 AMS type (1 AMS, 3 AMS 2 Pro, 4 AMS HT), bits 4-7 dry status (0 off, 2 drying).
DRY_UNITS = [
    {"id": "0", "info": "23", "dry_time": 90, "temp": "30.5", "humidity": "3",
     "dry_setting": {"dry_filament": "PLA", "dry_temperature": 45, "dry_duration": 12}, "tray": []},
    {"id": "1", "info": "1", "tray": []},
    {"id": "128", "info": "4", "dry_time": 0, "tray": []},
]

H264_SERIAL, JPEG_SERIAL = "SERIAL001", "SERIAL002"  # which serial answers /live with which format
SAMPLE = os.path.join(tempfile.gettempdir(), "mock_testsrc_320x240_g15.h264")
FFMPEG = ["ffmpeg", "-loglevel", "error", "-f", "lavfi", "-i", "testsrc=size=320x240:rate=15"]


def sample_h264():
    """Two seconds of real H.264 (two GOPs, SPS+PPS before each keyframe), made once and reused.
    No B-frames and 4:2:0, like a camera feed: ffmpeg cannot stream-copy B-frames from a raw stream."""
    if not os.path.exists(SAMPLE):
        tmp = SAMPLE + ".%d" % os.getpid()
        subprocess.run(FFMPEG + ["-t", "2", "-pix_fmt", "yuv420p", "-c:v", "libx264", "-g", "15", "-bf", "0", "-bsf:v", "h264_mp4toannexb", "-f", "h264", tmp],
                       check=True)
        os.replace(tmp, SAMPLE)  # atomic: parallel mocks may race here
    with open(SAMPLE, "rb") as f:
        return f.read()


def sample_jpegs():
    out = subprocess.run(FFMPEG + ["-frames:v", "5", "-c:v", "mjpeg", "-f", "image2pipe", "-"],
                         check=True, capture_output=True).stdout
    starts = [i for i in range(len(out) - 2) if out[i:i + 3] == b"\xff\xd8\xff"]
    return [out[a:b] for a, b in zip(starts, starts[1:] + [len(out)])]


def events_path():
    return os.path.join(os.environ.get("HOME", tempfile.gettempdir()), "mock_live_log")


def record(kind, serial, pid=0):
    with open(events_path(), "a") as f:
        f.write(json.dumps([kind, serial, pid]) + "\n")


def alive(pid):
    try:
        os.kill(pid, 0)
        return True
    except ProcessLookupError:
        return False


def events():
    """[kind, serial] per event. A worker that was killed cannot log its end, so its "disconnect" is added once its pid is gone."""
    try:
        with open(events_path()) as f:
            rows = [json.loads(line) for line in f]
    except OSError:
        return []
    ended = {pid for kind, _, pid in rows if kind == "disconnect"}
    for kind, serial, pid in rows:
        if kind == "connect" and pid not in ended and not alive(pid):
            record("disconnect", serial, pid)
            ended.add(pid)
    with open(events_path()) as f:
        return [row[:2] for row in map(json.loads, f)]


def printer(name, default=""):
    """A file of the MOCK_PRINTER folder."""
    try:
        with open(os.path.join(os.environ["MOCK_PRINTER"], name)) as f:
            return f.read()
    except (KeyError, OSError):
        return default


def event(name):
    if "MOCK_PRINTER" in os.environ:
        with open(os.path.join(os.environ["MOCK_PRINTER"], "events"), "a") as f:
            f.write(name + "\n")


def hang(name):
    path = os.path.join(os.environ.get("MOCK_PRINTER", "/nonexistent"), name)
    if os.path.exists(path):
        os.remove(path)
        time.sleep(600)


def worker(mode):
    """The camera worker: stream like the real one, at real time, until stdout closes."""
    if "MOCK_WORKER" in os.environ:
        return exec(os.environ["MOCK_WORKER"], {})
    url = urlsplit(sys.stdin.readline().strip())
    serial = parse_qs(url.query)["serial"][0]
    out = sys.stdout.buffer

    def header(ctype, info):
        out.write(json.dumps({"status": 200, "content_type": ctype, "info": info}).encode() + b"\n")

    pid = os.getpid()
    if mode == "snapshot":
        record("snapshot", serial, pid)
        header("image/jpeg", {"sub_type": 1, "format_type": 1, "width": 320, "height": 240})
        out.write(sample_jpegs()[0])
        return
    h264 = serial == H264_SERIAL
    if h264:
        data = sample_h264()
        step, pause = len(data) // 40, 0.05  # about 2 s of video in 40 chunks
        frames = [data[i:i + step] for i in range(0, len(data), step)]
        ctype, rate = "video/h264", 15
    else:
        frames = sample_jpegs()
        step, pause, ctype, rate = 0, 0.2, "multipart/x-mixed-replace; boundary=frame", 5
    header(ctype, {"sub_type": 1, "format_type": 1, "width": 320, "height": 240, "frame_rate": rate})
    out.flush()
    record("connect", serial, pid)
    try:
        i = 0
        while True:
            piece = frames[i % len(frames)]
            if not h264:
                piece = b"--frame\r\nContent-Type: image/jpeg\r\nContent-Length: %d\r\n\r\n" % len(piece) + piece + b"\r\n"
            out.write(piece)
            out.flush()
            i += 1
            time.sleep(pause)
            drop = os.environ.get("MOCK_LIVE_DROP", "/nonexistent")
            if os.path.exists(drop) and open(drop).read() == serial:
                os.remove(drop)
                record("drop", serial, pid)
                break
    except OSError:
        pass
    record("disconnect", serial, pid)


class Handler(BaseHTTPRequestHandler):
    def mint(self, serial):
        """The camera URL, or the callback timeout the plugin gives now and then."""
        fail = os.environ.get("MOCK_LIVE_MINT_FAIL", "/nonexistent")
        snap = os.environ.get("MOCK_SNAPSHOT")
        if os.path.exists(fail):
            os.remove(fail)
            record("mint-timeout", serial)
        elif snap and not os.path.exists(snap):
            record("snapshot-timeout", serial)  # seen live: the plugin never calls back, and the daemon stops serving status until restarted
        else:
            return self.reply(200, {"ok": True, "path": self.path, "url": "cam:///mock?serial=%s&authkey=MOCKSECRET" % serial})
        self.reply(502, {"ok": False, "error": "timeout after 20s waiting for camera URL callback"})

    def reply(self, status, obj):
        data = json.dumps(obj).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self):
        s = self.server
        if self.path == "/health":
            self.reply(200, {"status": "ok", "mqtt_connected": True, "cached_devices": len(s.serials),
                             "credentials": s.creds, "home": os.environ.get("HOME"), "env": sorted(os.environ), "pid": os.getpid()})
        elif self.path == "/printers":
            self.reply(200, {"printers": [{"name": "p", "serial": x, "gcode_state": "IDLE"} for x in s.serials[:1]]})
        elif self.path == "/commands":  # mock only: what /command received
            self.reply(200, s.commands)
        elif self.path == "/prints":  # mock only: what /print received
            self.reply(200, [{"file_b64": base64.b64encode(p["file"]).decode(), "params": p["params"]} for p in s.prints])
        elif self.path.startswith("/status/") and self.path[8:] in s.serials:
            event("status")
            if os.environ.get("MOCK_STATUS_LOG"):
                with open(os.environ["MOCK_STATUS_LOG"], "a") as f:
                    f.write("status\n")
            if os.path.exists(os.environ.get("MOCK_STATUS_504", "/nonexistent")):
                return self.reply(504, {"error": "no report"})
            slow = os.environ.get("MOCK_STATUS_SLOW", "/nonexistent")
            if os.path.exists(slow):
                with open(slow) as f:
                    time.sleep(float(f.read() or 0))
            # SERIALB01 (the H2S) answers like a new-protocol printer, the others like a P1S.
            np = {"cfg": "0", "fun": "0", "aux": "0", "stat": "0"} if self.path.endswith("SERIALB01") else {}
            extra = {"fun2": "20", "ams": {"ams": DRY_UNITS}} if self.path.endswith("SERIAL001") else {}
            if self.path.endswith("SERIAL002"):
                extra = {"fun2": "0", "ams": {"ams": DRY_UNITS}}  # a printer without remote drying
            self.reply(200, {"print": dict({"gcode_state": printer("state", "IDLE"), "nozzle_temper": 21.5, "sequence_id": str(s.stamp),
                                            "t_utc": s.stamp}, **np, **extra),
                             "served_by": s.creds})
        elif self.path == "/live-log":  # mock only: stream connects and disconnects
            self.reply(200, events())
        elif self.path.startswith("/camera/") and self.path.split("/")[3:4] and self.path.split("/")[3].split("?")[0] in ("live", "snapshot"):
            parts = self.path.split("/")
            record("daemon-" + parts[3].split("?")[0], parts[2])
            self.reply(404, {"error": "no longer served"})
        elif self.path.startswith("/camera/") and "/url?" in self.path and "full=1" in self.path:
            self.mint(self.path.split("/")[2])
        elif self.path.startswith("/camera/") and "/url" in self.path:
            self.reply(200, {"ok": True, "path": self.path})
        elif self.path.startswith("/ams/") and self.path[5:] in s.serials:
            self.reply(200, dict(AMS, served_by=s.creds))
        else:
            self.reply(404, {"error": "unknown"})

    def do_POST(self):
        if self.path.startswith("/command/") and self.path[9:] in self.server.serials:
            cmd = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            self.server.commands.append(cmd)
            if "pushing" in cmd:
                event("pushall")
            else:
                hang("hang-command")
            if cmd.get("pushing", {}).get("command") == "pushall" and not os.path.exists(os.environ.get("MOCK_IGNORE_PUSHALL", "/nonexistent")):
                self.server.stamp += 1
            return self.reply(200, {"sent": True})
        if self.path != "/print":
            return self.reply(404, {"error": "unknown"})
        body = self.rfile.read(int(self.headers["Content-Length"]))
        msg = BytesParser(policy=default).parsebytes(
            b"Content-Type: " + self.headers["Content-Type"].encode() + b"\r\n\r\n" + body)
        parts = {p.get_param("name", header="content-disposition"): p.get_payload(decode=True) for p in msg.iter_parts()}
        if "file" not in parts or "params" not in parts:
            return self.reply(400, {"error": "missing file or params"})
        params = json.loads(parts["params"])
        event("print")
        hang("hang-print")
        self.server.prints.append({"file": parts["file"], "params": params})
        if params["filename"] == "progress.gcode.3mf":  # log the vendor stages like the real daemon (tracing, with colour codes), then take a while
            print('2026-01-01T00:00:00Z  INFO boocloud_bridge::agent: print progress stage="Create" code=0 msg=""', flush=True)
            print('2026-01-01T00:00:01Z \x1b[32m INFO\x1b[0m \x1b[2mboocloud_bridge::agent\x1b[0m\x1b[2m:\x1b[0m print progress '
                  '\x1b[3mstage\x1b[0m\x1b[2m=\x1b[0m"Upload" \x1b[3mcode\x1b[0m\x1b[2m=\x1b[0m45 \x1b[3mmsg\x1b[0m\x1b[2m=\x1b[0m""', flush=True)
            time.sleep(2)
        if params["filename"] == "slow.gcode.3mf":
            time.sleep(float(os.environ.get("MOCK_SLOW", "3")))
        if params["filename"] == "fail.gcode.3mf":
            return self.reply(502, {"result": "error", "return_code": -3140})
        self.reply(200, {"result": "sent", "return_code": -1, "print_result": -999,
                         "device_id": params["device_id"], "file": params["filename"]})

    def log_message(self, *a):
        pass


if __name__ == "__main__" and sys.argv[1] == "camera":
    worker(sys.argv[2])
elif __name__ == "__main__":
    creds, port = sys.argv[1], int(sys.argv[2])
    with open(creds, "rb") as f:
        serials = [p["serial"] for p in tomllib.load(f).get("printers", {}).values()]
    server = ThreadingHTTPServer(("127.0.0.1", port), Handler)
    server.creds, server.serials, server.prints, server.commands = creds, serials, [], []
    server.stamp = 1000
    if os.environ.get("MOCK_STARTS"):
        with open(os.environ["MOCK_STARTS"], "a") as f:
            f.write("start\n")
    event("start")
    if printer("mqtt"):
        server.mqtt = socket.create_connection(("127.0.0.1", int(printer("mqtt"))))
    print("mock daemon up for " + creds, flush=True)
    server.serve_forever()
