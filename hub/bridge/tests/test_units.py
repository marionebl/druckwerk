"""Unit tests that import camera.py and server.py in the test process: Live and Daemon.restart need no subprocess."""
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
