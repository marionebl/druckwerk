"""Stills from a camera worker that fails, and what the worker and the daemon are asked for."""
import json

import mock_cloud
import pytest
from test_server import Server, daemon_up, login, wait_for


@pytest.fixture
def server():
    made = []

    def make(code):
        s = Server(mock_cloud.start(), extra_env={"MOCK_WORKER": code})
        made.append(s)
        login(s, "a@example.com")
        assert daemon_up(s, s.base)
        return s

    yield make
    for s in made:
        s.close()


def test_a_worker_error_header_gives_its_status_and_body(server):
    s = server("""import sys
sys.stdin.readline()
print('{"status": 503, "content_type": "application/json"}')
print('{"stage": "dlopen"}')""")
    assert s.req("GET", "/api/camera/SERIAL001/snapshot") == (503, b'{"stage": "dlopen"}\n')
    assert s.req("GET", "/api/camera/SERIAL001/live") == (503, b'{"stage": "dlopen"}\n')


def test_a_worker_that_dies_gives_502_and_its_stderr_is_logged_without_the_url(server):
    s = server("import sys; sys.stdin.readline(); sys.stderr.write('boom\\n'); sys.exit(3)")
    for path in ("snapshot", "live"):
        status, body = s.req("GET", "/api/camera/SERIAL001/" + path)
        assert status == 502 and b"camera worker failed" in body
    assert wait_for(lambda: "] camera: boom" in s.logtext() and "live SERIAL001: boom" in s.logtext())
    assert "MOCKSECRET" not in s.logtext()


def test_the_daemon_is_asked_for_the_full_url_with_the_callers_protocols(server):
    s = server("""import json, sys
print(json.dumps({"status": 200, "content_type": "image/jpeg"}))
print(sys.stdin.readline().strip())""")
    assert b"authkey=MOCKSECRET" in s.req("GET", "/api/camera/SERIAL001/snapshot?protocols=tutk")[1]
    assert json.loads(s.req("GET", "/api/camera/SERIAL001/url?protocols=tutk")[1])["path"] == "/camera/SERIAL001/url?protocols=tutk"
    assert json.loads(s.req("GET", "/api/camera/SERIAL001/url?protocols=A%26b")[1])["path"] == "/camera/SERIAL001/url"


def test_an_undecodable_keyframe_gives_the_decoders_text(server):
    s = server("""import json
print(json.dumps({"status": 200, "content_type": "video/h264"}))
print("no video")""")
    status, body = s.req("GET", "/api/camera/SERIAL001/snapshot")
    assert status == 502 and json.loads(body)["stage"] == "decode"
