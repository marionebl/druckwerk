"""Unit tests that import camera.py and server.py in the test process: Live and Daemon.restart need no subprocess."""
import json
import os
import queue
import signal
import subprocess
import sys
import threading
import time
from types import SimpleNamespace

for _d in ("..",):
    sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), _d))
import camera  # noqa: E402


class Quiet(camera.Live):
    """A Live without its upstream thread."""

    def run(self):
        pass


def make(keep=False, serial="S1"):
    live = Quiet(SimpleNamespace(port=0), serial, "", keep=keep)
    live.first = 0.1
    return live


def test_idle_timer_does_not_close_a_live_that_got_a_client():
    live = make()
    camera.lives["S1"] = live
    live.leave(live.join())
    timer = live.idle_timer
    timer.cancel()
    c = live.join()  # joins in the moment between the timer firing and its callback taking the lock
    timer.function()
    assert not live.closed and c in live.clients and camera.lives.get("S1") is live
    live.close()


def test_idle_timer_removes_the_live_from_lives_with_the_close():
    live = make(serial="S2")
    camera.lives["S2"] = live
    live.leave(live.join())
    live.idle_timer.cancel()
    live.idle_timer.function()
    assert live.closed and "S2" not in camera.lives


def test_drop_survives_a_consumer_that_emptied_the_queue_first():
    class Racy(queue.Queue):
        def empty(self):
            return False  # the consumer took the last item between empty() and get_nowait()

        def get_nowait(self):
            raise queue.Empty

    live = make()
    c = Racy(maxsize=2048)
    live.clients.add(c)
    live.drop(c)
    assert c not in live.clients
    live.close()


def test_broadcast_arms_the_idle_timer_when_the_last_client_was_dropped():
    live = make()
    c = queue.Queue(maxsize=1)
    c.put(b"x")
    live.clients.add(c)
    live.broadcast(b"y")
    assert not live.clients and live.idle_timer is not None
    live.close()


def test_close_waits_for_ffmpeg_so_no_zombie_stays():
    live = make()
    live.proc = subprocess.Popen(["sleep", "60"], stdin=subprocess.PIPE, stdout=subprocess.PIPE)
    pid = live.proc.pid
    live.close()
    assert live.proc.returncode is not None and not os.path.exists("/proc/%d" % pid)
    assert live.proc.stdin.closed


def test_stills_of_one_keyframe_decode_once(monkeypatch):
    runs = []
    monkeypatch.setattr(camera, "ffmpeg_jpeg", lambda args, data: runs.append(1) or b"jpeg")
    live = make()
    live.gop = [b"key", b"p1"]
    assert [live.frame_jpeg() for _ in range(10)] == [b"jpeg"] * 10 and len(runs) == 1
    live.gop = [b"key2"]
    live.frame_jpeg()
    assert len(runs) == 2
    live.close()


def test_parallel_stills_of_one_keyframe_decode_once(monkeypatch):
    runs = []

    def decode(args, data):
        runs.append(1)
        time.sleep(0.2)
        return b"jpeg"

    monkeypatch.setattr(camera, "ffmpeg_jpeg", decode)
    live = make()
    live.gop = [b"key"]
    ts = [threading.Thread(target=live.frame_jpeg) for _ in range(10)]
    [t.start() for t in ts]
    [t.join() for t in ts]
    assert len(runs) == 1
    live.close()


def test_restart_kills_a_daemon_that_ignores_sigterm(monkeypatch):
    import server
    monkeypatch.setattr(server, "TERM_WAIT", 0.3, raising=False)
    proc = subprocess.Popen([sys.executable, "-c", "import signal,time;signal.signal(signal.SIGTERM,signal.SIG_IGN);print('up',flush=True);time.sleep(60)"],
                            stdout=subprocess.PIPE, text=True)
    assert proc.stdout.readline().strip() == "up"
    d = server.Daemon.__new__(server.Daemon)
    d.proc, d.wake = proc, threading.Event()
    try:
        d.restart()
        end = time.time() + 5
        while proc.poll() is None and time.time() < end:
            time.sleep(0.05)
        assert proc.poll() == -signal.SIGKILL
    finally:
        if proc.poll() is None:
            proc.kill()
        proc.wait()


def fake_acc(monkeypatch, worker_code, mint=(200, b'{"url": "cam:///x?authkey=SECRETURL"}')):
    """camera.srv with a daemon whose mint answers `mint` and a camera worker that runs `worker_code`."""
    logs = []
    monkeypatch.setattr(camera, "srv", SimpleNamespace(
        log=logs.append, call=lambda *a, **k: mint + ("application/json",), Upstream=OSError,
        DAEMON_CMD=[sys.executable, "-c", worker_code]))
    return SimpleNamespace(id="acc", home="/tmp", url=lambda path: path), logs


def test_snapshot_worker_error_header_gives_its_status_and_body(monkeypatch):
    code = "import sys;sys.stdin.readline();print('{\"status\": 502, \"content_type\": \"application/json\"}');print('{\"stage\": \"dlopen\"}')"
    acc, _ = fake_acc(monkeypatch, code)
    assert camera.worker_snapshot(acc, "S1", "") == (502, b'{"stage": "dlopen"}\n', "application/json")


def test_snapshot_worker_that_dies_gives_502_and_its_stderr_is_logged_without_the_url(monkeypatch):
    code = "import sys;u=sys.stdin.readline();sys.stderr.write('boom\\n');sys.exit(3)"
    acc, logs = fake_acc(monkeypatch, code)
    status, body, _ = camera.worker_snapshot(acc, "S1", "")
    assert status == 502 and b"camera worker failed" in body
    time.sleep(0.3)
    assert logs == ["[acc] camera: boom"] and not any("SECRETURL" in line for line in logs)


def test_snapshot_without_a_minted_url_passes_the_mint_error_on(monkeypatch):
    acc, _ = fake_acc(monkeypatch, "raise SystemExit", mint=(502, b'{"error": "waiting for camera URL callback"}'))
    assert camera.worker_snapshot(acc, "S1", "")[:2] == (502, b'{"error": "waiting for camera URL callback"}')


def test_mint_asks_for_the_full_url_and_keeps_the_protocols(monkeypatch):
    paths = []
    acc, _ = fake_acc(monkeypatch, "pass")
    monkeypatch.setattr(camera.srv, "call", lambda method, url, **k: paths.append(url) or (200, b'{"url": "u"}', "application/json"))
    assert camera.mint_url(acc, "S1", "?protocols=tutk") == ("u", None)
    assert paths == ["/camera/S1/url?full=1&protocols=tutk"]


def fake_proc(tmp_path):
    base = tmp_path / "42"
    for tid, comm, stat, call in (("42", "main", "S", "98 0x1 0x80"), ("43", "mqtt", "S", "73 0x2")):
        t = base / "task" / tid
        t.mkdir(parents=True)
        (t / "comm").write_text(comm + "\n")
        (t / "stat").write_text("%s (%s) %s 1 1\n" % (tid, comm, stat))
        (t / "wchan").write_text("0\n")
        (t / "syscall").write_text(call + "\n")
    (base / "fd").mkdir()
    os.symlink("socket:[555]", base / "fd" / "3")
    os.symlink("/dev/null", base / "fd" / "4")
    (base / "net").mkdir()
    (base / "net" / "tcp").write_text(
        "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n"
        "   0: 0100007F:1F90 00000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 111 1\n"
        "   1: 0A00000A:C350 0100A8C0:22B3 01 00001F40:00000000 01:00000064 00000005  1000        0 555 2\n")
    (base / "net" / "tcp6").write_text("  sl  local_address rem_address   st\n")
    return tmp_path


def test_thread_dump_reads_threads_and_sockets(tmp_path):
    import server
    lines = server.thread_dump(42, str(fake_proc(tmp_path)))
    assert "thread x1 tid=42 comm=main state=S wchan=0 syscall=futex" in lines
    assert "thread x1 tid=43 comm=mqtt state=S wchan=0 syscall=ppoll" in lines
    assert ("tcp 10.0.0.10:50000 -> 192.168.0.1:8883 ESTABLISHED tx_queue=8000 rx_queue=0 retransmits=5 timer=01:00000064"
            in lines)
    assert len(lines) == 3


def test_thread_dump_survives_a_missing_process(tmp_path):
    import server
    assert server.thread_dump(1, str(tmp_path))[0].startswith("thread dump failed")


def mqtt_proc(tmp_path, *socks):
    """A fake /proc/42 whose sockets go to the MQTT port; socks are (state, rx_bytes) pairs."""
    base = tmp_path / "42"
    (base / "fd").mkdir(parents=True)
    (base / "net").mkdir()
    (base / "task" / "42").mkdir(parents=True)
    (base / "task" / "42" / "comm").write_text("main\n")
    rows = ["  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode"]
    for i, (state, rx) in enumerate(socks):
        os.symlink("socket:[%d]" % (700 + i), base / "fd" / str(3 + i))
        rows.append("   %d: 0A00000A:C35%d 0100A8C0:22B3 %s 00000000:%08X 00:00000000 00000000  1000        0 %d 2"
                    % (i, i, state, rx, 700 + i))
    (base / "net" / "tcp").write_text("\n".join(rows) + "\n")
    (base / "net" / "tcp6").write_text("  sl  local_address rem_address   st\n")
    return str(tmp_path)


def mqtt_daemon(monkeypatch, busy=0):
    import server
    d = server.Daemon.__new__(server.Daemon)
    d.acc, d.proc = SimpleNamespace(id="a1"), SimpleNamespace(pid=42, poll=lambda: None)
    d.busy_lock, d.busy = threading.Lock(), busy
    d.printing, d.print_cut = 0, False
    d.started, d.last_restart, d.mqtt_since, d.last_mqtt_restart = 0.0, 0.0, None, 0.0
    d.restarts_seen, logs = [], []
    d.restart = lambda: d.restarts_seen.append(1)
    monkeypatch.setattr(server, "log", logs.append)
    return d, logs


def test_mqtt_closed_for_15s_restarts_once_and_logs_a_dump(tmp_path, monkeypatch):
    proc = mqtt_proc(tmp_path, ("08", 3600))
    d, logs = mqtt_daemon(monkeypatch)
    d.check_mqtt(1000.0, proc)
    d.check_mqtt(1010.0, proc)
    assert d.restarts_seen == []
    d.check_mqtt(1015.0, proc)
    assert d.restarts_seen == [1]
    assert logs[0] == "[a1] MQTT connection closed by the broker for 15s (CLOSE_WAIT, 3600 bytes unread), restarting daemon"
    assert any("CLOSE_WAIT" in line and line.startswith("[a1] tcp ") for line in logs[1:])
    d.check_mqtt(1020.0, proc)
    d.check_mqtt(1040.0, proc)  # timer restarted, and the last restart is under 60 s old
    assert d.restarts_seen == [1]


def test_mqtt_closed_for_less_than_15s_does_not_restart(tmp_path, monkeypatch):
    d, _ = mqtt_daemon(monkeypatch)
    d.check_mqtt(1000.0, mqtt_proc(tmp_path, ("08", 10)))
    d.check_mqtt(1014.0, mqtt_proc(tmp_path / "x", ("08", 10)))
    assert d.restarts_seen == []


def test_an_established_mqtt_socket_next_to_close_wait_does_not_restart(tmp_path, monkeypatch):
    proc = mqtt_proc(tmp_path, ("08", 10), ("01", 0))
    d, _ = mqtt_daemon(monkeypatch)
    d.check_mqtt(1000.0, proc)
    d.check_mqtt(1100.0, proc)
    assert d.restarts_seen == [] and d.mqtt_since is None


def test_a_busy_daemon_defers_the_mqtt_restart_to_the_next_tick(tmp_path, monkeypatch):
    proc = mqtt_proc(tmp_path, ("08", 10))
    d, _ = mqtt_daemon(monkeypatch, busy=1)
    d.check_mqtt(1000.0, proc)
    d.check_mqtt(1020.0, proc)
    assert d.restarts_seen == []
    d.busy = 0
    d.check_mqtt(1025.0, proc)
    assert d.restarts_seen == [1]


def test_a_young_daemon_is_not_restarted_for_a_closed_mqtt_socket(tmp_path, monkeypatch):
    proc = mqtt_proc(tmp_path, ("08", 10))
    d, _ = mqtt_daemon(monkeypatch)
    d.started = 990.0
    d.check_mqtt(1000.0, proc)
    d.check_mqtt(1030.0, proc)
    assert d.restarts_seen == []
    d.check_mqtt(1050.0, proc)
    assert d.restarts_seen == [1]


def test_a_missing_proc_never_raises_and_restarts_nothing(tmp_path, monkeypatch):
    d, _ = mqtt_daemon(monkeypatch)
    d.check_mqtt(1000.0, str(tmp_path))
    d.check_mqtt(1100.0, str(tmp_path))
    assert d.restarts_seen == []


class World:
    """A scripted daemon for post_print: /status, /command and /print answer from here, a restart cuts a /print in flight."""

    def __init__(self, server, monkeypatch, prints=("hang", "ok"), state="IDLE", subtask="", ignore_pushall=False):
        self.events, self.print_calls, self.restarts, self.uploads = [], 0, 0, []
        self.script, self.state, self.subtask, self.ignore_pushall = list(prints), state, subtask, ignore_pushall
        self.stamp, self.gen, self.up_at = 1, 0, 0.0
        self.in_flight, self.closed = threading.Event(), {}  # closed: pid -> bytes unread on a closed MQTT socket
        d, self.logs = mqtt_daemon(monkeypatch)
        self.d = d
        d.printing, d.print_cut, d.dead, d.status_bad = 0, False, False, {}
        d.acc = self.acc = SimpleNamespace(id="a1", upload=None, url=lambda p: "http://daemon" + p)
        self.acc.daemon = d
        d.restart = self.restart
        monkeypatch.setattr(server, "call", self.call)
        monkeypatch.setattr(server, "mqtt_closed", lambda pid, proc="/proc": self.closed.get(pid))
        monkeypatch.setattr(server, "owner", lambda serial: self.acc)
        for name, value in (("PRINT_DAEMON_TIMEOUT", 6.0), ("RETRY_WINDOW", 3.0), ("PROBE_WAIT", 2.0), ("FRESH_WAIT", 3.0)):
            monkeypatch.setattr(server, name, value, raising=False)

    def restart(self):
        self.events.append("restart")
        self.restarts += 1
        self.gen += 1
        self.up_at = time.time() + 0.3  # the new daemon refuses connections for a moment
        self.d.proc = SimpleNamespace(pid=43 + self.restarts, poll=lambda: None)

    def call(self, method, url, headers=None, body=None, timeout=15):
        import server
        path = url.split("daemon", 1)[1]
        if time.time() < self.up_at:
            raise server.Upstream("ConnectionRefusedError", refused=True)
        if path.startswith("/status/"):
            self.events.append("status")
            p = {"sequence_id": str(self.stamp), "t_utc": self.stamp, "gcode_state": self.state, "subtask_name": self.subtask}
            return 200, json.dumps({"print": p}).encode(), "application/json"
        if path.startswith("/command/"):
            self.events.append("pushall")
            if not self.ignore_pushall:
                self.stamp += 1
            return 200, b"{}", "application/json"
        assert path == "/print", path
        self.events.append("print")
        self.print_calls += 1
        self.uploads.append(dict(self.acc.upload) if self.acc.upload else None)
        kind, gen = self.script.pop(0), self.gen
        if kind == "ok":
            return 200, json.dumps({"result": "sent", "device_id": "S1"}).encode(), "application/json"
        self.in_flight.set()
        end = time.time() + timeout
        while self.gen == gen:
            if time.time() > end:
                raise server.Upstream("TimeoutError")
            time.sleep(0.02)
        raise server.Upstream("RemoteDisconnected")

    def cut(self, t0=1000.0):
        """The broker closes MQTT during the /print call: the monitor ticks 10 s and 15 s later."""
        assert self.in_flight.wait(5)
        self.closed[self.d.proc.pid] = 3600
        self.d.check_mqtt(t0)
        self.d.check_mqtt(t0 + 10)
        self.cut_early = self.restarts
        self.d.check_mqtt(t0 + MQTT_CLOSED_S)

    def post(self, with_cut=True):
        import server
        sent = []
        h = SimpleNamespace(send=lambda *a, **k: sent.append(a))
        body = {"serial": "S1", "filename": "part.gcode.3mf", "file_b64": "eA=="}
        t = threading.Thread(target=server.post_print, args=(h, None, body))
        t0 = time.time()
        t.start()
        if with_cut:
            self.cut()
        t.join(20)
        assert not t.is_alive()
        self.took = time.time() - t0
        return sent


MQTT_CLOSED_S = 15.0


def world(monkeypatch, **kw):
    import server
    return World(server, monkeypatch, **kw)


def test_closed_mqtt_before_the_print_restarts_the_daemon_first(monkeypatch):
    w = world(monkeypatch, prints=("ok",))
    w.closed[42] = 3600
    sent = w.post(with_cut=False)
    assert w.events.index("restart") < w.events.index("print")
    assert "status" in w.events[w.events.index("restart"):w.events.index("print")]  # it waited for a status of the new daemon
    assert any("MQTT connection closed" in line and "before a print start" in line for line in w.logs)
    assert [s[0] for s in sent] == [200] and w.print_calls == 1


def test_closed_mqtt_during_the_print_restarts_after_mqtt_closed_not_after_the_print_timeout(monkeypatch):
    w = world(monkeypatch, prints=("hang", "ok"), state="IDLE")
    sent = w.post()
    assert w.cut_early == 0  # 10 s of a closed socket is not enough
    assert w.restarts == 1 and w.took < 4  # the print timeout is 6 s here, so this was not the timeout
    assert any("MQTT connection closed during a print start, restarting daemon" in line for line in w.logs)
    assert sent


def test_retry_when_the_printer_status_says_the_job_was_not_taken(monkeypatch):
    w = world(monkeypatch, prints=("hang", "ok"), state="FINISH", subtask="old_task")
    sent = w.post()
    assert w.print_calls == 2 and [s[0] for s in sent] == [200]
    assert json.loads(sent[0][1])["result"] == "sent"
    assert "pushall" in w.events[w.events.index("restart"):]  # a fresh full report before the decision
    assert all(u and u["serial"] == "S1" for u in w.uploads)  # get_print_progress works in both attempts
    assert w.acc.upload is None


def test_no_retry_when_the_printer_is_running_the_job(monkeypatch):
    w = world(monkeypatch, prints=("hang", "ok"), state="RUNNING", subtask="other")
    sent = w.post()
    assert w.print_calls == 1 and [s[0] for s in sent] == [200]
    assert json.loads(sent[0][1])["result"] == "sent"


def test_retry_when_only_the_subtask_name_matches(monkeypatch):
    # The last print of the same file finished: same subtask_name, but the printer did not take the new job.
    w = world(monkeypatch, prints=("hang", "ok"), state="FINISH", subtask="part")
    sent = w.post()
    assert w.print_calls == 2 and [s[0] for s in sent] == [200]


def test_no_retry_and_504_when_no_fresh_status_arrives(monkeypatch):
    w = world(monkeypatch, prints=("hang", "ok"), state="FINISH", ignore_pushall=True)
    sent = w.post()
    assert w.restarts == 1  # the broken connection was cut
    assert w.print_calls == 1 and [s[0] for s in sent] == [504]
    assert "may have started" in sent[0][1]["error"]
