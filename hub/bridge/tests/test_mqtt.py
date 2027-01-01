"""The plugin's MQTT connection: when the broker closes it (CLOSE_WAIT in /proc), the bridge restarts the daemon. A print start in
flight is then sent once more, but only when a fresh status shows that the printer did not take the job."""
import base64
import json
import os
import re
import socket
import threading
import time

import mock_cloud
import pytest
from test_server import Server, daemon_up, login, read, wait_for


class World:
    """A bridge whose daemon holds a connection to a broker in this process."""

    def __init__(self, tmp_path, closed=1.0, gap=0.0, env=None):
        self.dir = tmp_path
        self.broker = socket.create_server(("127.0.0.1", 0))
        self.broker.settimeout(10)
        port = self.broker.getsockname()[1]
        self.put("mqtt", str(port))
        self.s = Server(mock_cloud.start(), extra_env={
            "MOCK_PRINTER": str(tmp_path), "MOCK_IGNORE_PUSHALL": str(tmp_path / "ignore-pushall"), "DW_MQTT_PORT": str(port),
            "DW_MQTT_CLOSED": str(closed), "DW_MQTT_GAP": str(gap), "DW_STATUS_SAMPLE": "0.1", "DW_PRINT_TIMEOUT": "8",
            "DW_RETRY_WINDOW": "3", "DW_PROBE_WAIT": "2", "DW_FRESH_WAIT": "3", **(env or {})})
        login(self.s, "a@example.com")
        assert daemon_up(self.s, self.s.base), self.s.logtext()
        self.mqtt = self.broker.accept()[0]

    def put(self, name, text=""):
        (self.dir / name).write_text(text)

    def events(self):
        return read(self.dir / "events").split()

    def close_mqtt(self, unread=3600):
        self.mqtt.sendall(b"x" * unread)
        self.mqtt.close()

    def post(self):
        st, d = self.s.json("POST", "/api/print", {"serial": "SERIAL001", "filename": "part.gcode.3mf",
                                                   "file_b64": base64.b64encode(b"x").decode()})
        return st, d

    def post_cut(self, state):
        """A print start that hangs while the broker closes the connection."""
        self.put("state", state)
        self.put("hang-print")
        out = []
        t = threading.Thread(target=lambda: out.append(self.post()))
        t0 = time.time()
        t.start()
        assert wait_for(lambda: "print" in self.events())
        progress = self.s.json("GET", "/api/print-progress/SERIAL001")[1]
        assert progress["stage"] == "create"
        self.close_mqtt()
        t.join(20)
        assert time.time() - t0 < 7, "only the print timeout ended the call"
        assert self.s.json("GET", "/api/print-progress/SERIAL001")[1] == {}
        return out[0]


@pytest.fixture
def world(tmp_path):
    made = []

    def make(**kw):
        made.append(World(tmp_path, **kw))
        return made[-1]

    yield make
    for w in made:
        w.s.close()
        w.broker.close()


def test_a_closed_connection_restarts_the_daemon_once_and_logs_its_sockets(world):
    w = world()
    w.close_mqtt()
    time.sleep(0.5)
    assert w.events().count("start") == 1  # not closed for long enough
    assert wait_for(lambda: w.events().count("start") == 2)
    log = w.s.logtext()
    # The kernel counts the end of the stream as one more byte.
    assert re.search(r"MQTT connection closed by the broker for 1s \(CLOSE_WAIT, 360[01] bytes unread\), restarting daemon", log), log
    assert re.search(r"\] tcp .* CLOSE_WAIT .*rx_queue=360[01]", log), log
    time.sleep(1.5)
    assert w.events().count("start") == 2  # the new connection is open


def test_an_open_connection_restarts_nothing(world):
    w = world(closed=0.3)
    time.sleep(1.5)
    assert w.events().count("start") == 1


def test_a_young_daemon_is_not_restarted(world):
    w = world(closed=0.3, gap=4)
    w.close_mqtt()
    time.sleep(1.5)
    assert w.events().count("start") == 1
    assert wait_for(lambda: w.events().count("start") == 2)


def test_a_command_in_flight_defers_the_restart(world):
    w = world(closed=0.3)
    w.put("hang-command")
    t = threading.Thread(target=lambda: w.s.req("POST", "/api/pause/SERIAL001"))
    t.start()
    assert wait_for(lambda: not (w.dir / "hang-command").exists())
    w.close_mqtt()
    time.sleep(1.5)
    assert w.events().count("start") == 1
    os.kill(w.s.daemon(w.s.base, "/health")["pid"], 9)  # ends the command
    t.join(10)


def test_closed_before_the_print_restarts_the_daemon_first(world):
    w = world(closed=60)
    w.close_mqtt()
    time.sleep(0.3)
    assert w.post()[0] == 200
    events = w.events()
    assert events.count("start") == 2 and events.count("print") == 1
    restarted = len(events) - events[::-1].index("start")
    assert "status" in events[restarted:events.index("print")]  # it waited for a status of the new daemon
    assert "before a print start, restarting daemon" in w.s.logtext()


@pytest.mark.parametrize("state", ["IDLE", "FINISH", "FAILED"])
def test_a_cut_print_is_sent_again_when_the_printer_did_not_take_it(world, state):
    w = world()
    st, d = w.post_cut(state)
    assert (st, d["result"]) == (200, "sent")
    events = w.events()
    assert events.count("print") == 2 and events.count("start") == 2
    assert "pushall" in events[events.index("print"):]  # a full report before the decision
    assert "MQTT connection closed during a print start, restarting daemon" in w.s.logtext()


@pytest.mark.parametrize("state", ["PREPARE", "SLICING", "RUNNING", "PAUSE"])
def test_a_cut_print_is_not_sent_again_when_the_printer_has_the_job(world, state):
    w = world()
    st, d = w.post_cut(state)
    assert (st, d["result"], d["device_id"]) == (200, "sent", "SERIAL001")
    assert w.events().count("print") == 1


@pytest.mark.parametrize("state, silent", [("FINISH", True), ("SOMETHING", False)])
def test_any_doubt_about_a_cut_print_is_504_and_no_second_send(world, state, silent):
    w = world()
    if silent:
        w.put("ignore-pushall")
    st, d = w.post_cut(state)
    assert st == 504 and "may have started" in d["error"], json.dumps(d)
    assert w.events().count("print") == 1
