"""The stdlib websocket client against a minimal fake HA websocket server."""
import base64
import hashlib
import json
import socket
import struct
import threading

import pytest

from rustlink import HA, HttpError

GUID = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"  # RFC 6455


def read_exact(c, n):
    out = b""
    while len(out) < n:
        chunk = c.recv(n - len(out))
        if not chunk:
            raise OSError("closed")
        out += chunk
    return out


def read_frame(c):
    b0, b1 = read_exact(c, 2)
    n = b1 & 0x7F
    if n == 126:
        n = struct.unpack(">H", read_exact(c, 2))[0]
    mask = read_exact(c, 4)
    assert b1 & 0x80, "client frames must be masked"
    return json.loads(bytes(b ^ mask[i % 4] for i, b in enumerate(read_exact(c, n))))


def write_frame(c, obj, big=False):
    data = json.dumps(obj).encode()
    head = bytes([0x81]) + (bytes([127]) + struct.pack(">Q", len(data)) if big else
                            bytes([126]) + struct.pack(">H", len(data)) if len(data) > 125 else bytes([len(data)]))
    c.sendall(head + data)


@pytest.fixture
def server():
    srv = socket.socket()
    srv.bind(("127.0.0.1", 0))
    srv.listen(1)
    seen = []

    def run():
        while True:
            try:
                c, _ = srv.accept()
            except OSError:
                return
            req = b""
            while b"\r\n\r\n" not in req:
                req += c.recv(1024)
            key = [l for l in req.decode().split("\r\n") if l.lower().startswith("sec-websocket-key")][0].split(": ")[1]
            acc = base64.b64encode(hashlib.sha1((key + GUID).encode()).digest()).decode()
            c.sendall(("HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: %s\r\n\r\n" % acc).encode())
            write_frame(c, {"type": "auth_required"})
            auth = read_frame(c)
            seen.append(auth)
            if auth.get("access_token") != "tok":
                write_frame(c, {"type": "auth_invalid"})
                continue
            write_frame(c, {"type": "auth_ok"})
            msg = read_frame(c)
            seen.append(msg)
            if msg["type"] == "subscribe_events":
                c.sendall(bytes([0x89, 0]))  # a ping first: must be answered or skipped
                write_frame(c, {"id": 1, "type": "event", "event": {"event_type": "state_changed", "data": {
                    "entity_id": "sensor.x_current_stage", "new_state": {"state": "changing_filament"}},
                    "context": {"id": "c1", "parent_id": None, "user_id": "u-phone"}}})
                c.close()
            elif msg["type"] == "boom":
                write_frame(c, {"id": 1, "type": "result", "success": False, "error": {"message": "nope"}})
            else:
                write_frame(c, {"id": 1, "type": "result", "success": True, "result": [{"n": "x" * 70000}]}, big=True)
            c.close()
    threading.Thread(target=run, daemon=True).start()
    yield "ws://127.0.0.1:%d/core/websocket" % srv.getsockname()[1], seen
    srv.close()


def test_command_roundtrip_with_a_large_frame(server):
    url, seen = server
    result = HA("http://x", url, "tok").command("config/auth/list", extra=1)
    assert result == [{"n": "x" * 70000}]
    assert seen[0] == {"type": "auth", "access_token": "tok"} and seen[1] == {"extra": 1, "id": 1, "type": "config/auth/list"}


def test_errors(server):
    url, _ = server
    with pytest.raises(HttpError, match="nope"):
        HA("http://x", url, "tok").command("boom")
    with pytest.raises(HttpError, match="refused"):
        HA("http://x", url, "bad").command("x")


def test_watch_state_changes(server):
    url, _ = server
    got, ha = [], HA("http://x", url, "tok")

    def heard(entity, state):
        got.append((entity, state))
        ha.stop()
    ha.watch_states(heard)
    assert got == [("sensor.x_current_stage", "changing_filament")]


def test_unreachable_ha_is_an_haerror_not_a_crash():
    with pytest.raises(HttpError, match="restarting"):
        HA("http://x", "ws://127.0.0.1:1/core/websocket", "tok").command("config/auth/list")


def test_watch_events_subscribes_to_the_type_and_hands_over_the_data_and_the_user(server):
    url, seen = server
    got, ha = [], HA("http://x", url, "tok")

    def heard(data, user):
        got.append((data, user))
        ha.stop()
    ha.watch_events("mobile_app_notification_action", heard)
    assert seen[1] == {"id": 1, "type": "subscribe_events", "event_type": "mobile_app_notification_action"}
    assert got == [({"entity_id": "sensor.x_current_stage", "new_state": {"state": "changing_filament"}}, "u-phone")]


# ---- the watcher survives a failing callback and a silent connection
def read_any(c):
    b0, b1 = read_exact(c, 2)
    n = b1 & 0x7F
    mask = read_exact(c, 4)
    return b0 & 0x0F, bytes(b ^ mask[i % 4] for i, b in enumerate(read_exact(c, n)))


def event(n):
    return {"id": 1, "type": "event", "event": {"event_type": "t", "data": {"n": n}}}


def handshake(c):
    req = b""
    while b"\r\n\r\n" not in req:
        req += c.recv(1024)
    key = [l for l in req.decode().split("\r\n") if l.lower().startswith("sec-websocket-key")][0].split(": ")[1]
    acc = base64.b64encode(hashlib.sha1((key + GUID).encode()).digest()).decode()
    c.sendall(("HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n"
               "Sec-WebSocket-Accept: %s\r\n\r\n" % acc).encode())
    write_frame(c, {"type": "auth_required"})


def serve(script):
    """A fake HA that logs each connection in and hands it to script(conn, index)."""
    srv = socket.socket()
    srv.bind(("127.0.0.1", 0))
    srv.listen(5)
    conns = []

    def run():
        while True:
            try:
                c, _ = srv.accept()
            except OSError:
                return
            handshake(c)
            read_frame(c)
            write_frame(c, {"type": "auth_ok"})
            read_frame(c)  # subscribe
            conns.append(c)
            threading.Thread(target=script, args=(c, len(conns) - 1), daemon=True).start()
    threading.Thread(target=run, daemon=True).start()
    return "ws://127.0.0.1:%d/core/websocket" % srv.getsockname()[1], srv, conns


def watch(url, heard, idle=600):
    ha = HA("http://x", url, "tok", idle)
    t = threading.Thread(target=ha.watch_events, args=("t", lambda data, user: heard(data)), daemon=True)
    t.start()
    return t, ha


def wait_until(fn, seconds=5):
    import time
    end = time.time() + seconds
    while time.time() < end and not fn():
        time.sleep(0.02)
    return fn()


def test_a_failing_callback_does_not_end_the_watcher():
    def script(c, i):
        write_frame(c, event(1))
        write_frame(c, event(2))
    url, srv, _ = serve(script)
    got = []

    def cb(d):
        got.append(d["n"])
        if d["n"] == 1:
            raise RuntimeError("boom")
    t, ha = watch(url, cb)
    try:
        assert wait_until(lambda: 2 in got)
        assert t.is_alive()
    finally:
        ha.stop()
        srv.close()


def test_a_silent_connection_gets_pings_and_stays_open_while_it_answers():
    pings = []

    def script(c, i):
        try:
            while True:
                op, _ = read_any(c)
                if op == 9:
                    pings.append(i)
                    c.sendall(bytes([0x8A, 0]))  # pong
        except OSError:
            pass  # the test ended
    url, srv, conns = serve(script)
    t, ha = watch(url, lambda d: None, 0.2)
    try:
        assert wait_until(lambda: len(pings) >= 3)
        assert len(conns) == 1 and t.is_alive()  # an idle socket is normal: no reconnect
    finally:
        ha.stop()
        srv.close()


def test_a_connection_that_does_not_answer_the_ping_is_replaced():
    got = []

    def script(c, i):
        if i == 1:
            write_frame(c, event(7))
    url, srv, conns = serve(script)
    _, ha = watch(url, lambda d: got.append(d["n"]), 0.2)
    try:
        assert wait_until(lambda: got == [7], 10)
        assert len(conns) == 2
    finally:
        ha.stop()
        srv.close()


def test_a_stall_in_the_auth_exchange_ends_the_connection_after_the_idle_time():
    greeted = []

    def run():
        while True:
            try:
                c, _ = srv.accept()
            except OSError:
                return
            greeted.append(c)
            handshake(c)  # then silence: no auth_ok
    srv = socket.socket()
    srv.bind(("127.0.0.1", 0))
    srv.listen(5)
    threading.Thread(target=run, daemon=True).start()
    t, ha = watch("ws://127.0.0.1:%d/core/websocket" % srv.getsockname()[1], lambda d: None, 0.2)
    try:
        assert wait_until(lambda: len(greeted) == 2, 10) and t.is_alive()  # it tries again
    finally:
        ha.stop()
        srv.close()
