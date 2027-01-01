"""Failures are reported: an unexpected exception is a 500, a failed step leaves no half-made job, bad input is a 400."""
import os
import shutil
import socket
import struct
import time
import zipfile

import pytest

from hubfakes import ADMIN, SERIAL, USER, FakeBridge, make_3mf


def broken_share(hub):
    """A share that cannot be created, so the copy after the job was added fails."""
    shutil.rmtree(hub.app.share, ignore_errors=True)
    with open(hub.app.share, "w") as f:
        f.write("x")


def test_an_unexpected_exception_is_a_500_not_a_dropped_connection(hub):
    os.rmdir(os.path.join(hub.app.data_dir, "plates"))  # the plate picture of the job cannot be kept
    path = hub.media / "x.gcode.3mf"
    make_3mf(path)
    hub.setup_printers()
    st, body = hub.req("POST", "/api/queue", {"file": str(path), "target": SERIAL}, user=ADMIN)
    assert st == 500 and "error" in body


def test_a_grant_without_its_fields_is_refused(hub):
    assert hub.req("POST", "/api/grants", {}, user=ADMIN)[0] == 400


def test_a_failed_copy_leaves_no_job_when_a_file_is_queued_by_path(hub):
    hub.setup_printers()
    path = hub.media / "x.gcode.3mf"
    make_3mf(path)
    broken_share(hub)
    st, body = hub.req("POST", "/api/queue", {"file": str(path), "target": SERIAL}, user=ADMIN)
    assert st == 500 and "error" in body
    assert hub.req("GET", "/api/queue", user=ADMIN)[1]["jobs"] == []


def test_a_failed_copy_leaves_no_job_when_a_slice_is_queued(hub):
    hub.setup_printers()
    hub.grant(USER, SERIAL)
    jid = hub.sliced(owner=USER)
    broken_share(hub)
    assert hub.req("POST", "/api/jobs/%s/queue" % jid, {"target": SERIAL}, user=USER)[0] == 500
    assert hub.req("GET", "/api/queue", user=ADMIN)[1]["jobs"] == []


def test_a_failure_after_the_copy_removes_the_copied_file_too(hub):
    hub.setup_printers()
    path = hub.media / "x.gcode.3mf"
    make_3mf(path)
    with zipfile.ZipFile(path, "a") as z:
        z.writestr("Metadata/project_settings.config", '{"layer_height": "0.2"}')
    with open(os.path.join(hub.app.data_dir, "settings"), "w") as f:
        f.write("x")  # not a folder: the settings cannot be saved
    assert hub.req("POST", "/api/queue", {"file": str(path), "target": SERIAL}, user=ADMIN)[0] == 500
    assert hub.req("GET", "/api/queue", user=ADMIN)[1]["jobs"] == []
    assert not os.path.isdir(hub.app.share) or os.listdir(hub.app.share) == []


@pytest.mark.parametrize("bad", [
    {"filaments": "PLA"}, {"filaments": ["PLA"]}, {"filaments": {"type": "PLA"}}, {"filaments": [{"colour": "x"}]},
    {"options": []}, {"options": "fast"}, {"options": {"timelapse": [1]}},
])
def test_wrong_shape_of_filaments_or_options_is_a_400(hub, bad):
    hub.setup_printers()
    hub.seed_share()
    st, body = hub.req("POST", "/api/queue", dict({"file": "a.gcode.3mf", "target": SERIAL}, **bad), user=ADMIN)
    assert st == 400, body
    path = hub.media / "y.gcode.3mf"
    make_3mf(path)
    assert hub.req("POST", "/api/queue", dict({"file": str(path), "target": SERIAL}, **bad), user=ADMIN)[0] == 400
    assert hub.req("GET", "/api/queue", user=ADMIN)[1]["jobs"] == []


def test_a_client_that_went_away_is_one_log_line(hub):
    def gone(method, path):
        if path == "/api/printers":  # the hub asks the bridge: the client leaves before the answer
            c.setsockopt(socket.SOL_SOCKET, socket.SO_LINGER, struct.pack("ii", 1, 0))
            c.close()
            time.sleep(0.1)
    hub.setup_printers()
    FakeBridge.before = gone
    c = socket.create_connection(("127.0.0.1", hub.port))
    c.sendall(("GET /api/setup?x=1 HTTP/1.1\r\nX-Remote-User-Id: %s\r\n\r\n" % ADMIN).encode())
    end = time.time() + 5
    while "client went away" not in hub.app.log() and time.time() < end:
        time.sleep(0.02)
    lines = [line for line in hub.app.log().splitlines() if "client went away" in line]
    assert len(lines) == 1 and "/api/setup" in lines[0] and "x=1" not in lines[0]
