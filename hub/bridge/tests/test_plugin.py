"""The vendor plugin's download against a local HTTP server, seen through /api/health: hash check, extraction of only the five
libraries, retry, placement."""
import hashlib
import http.server
import io
import os
import sys
import threading
import time
import zipfile

import pytest

import mock_cloud
from test_server import HERE, Server, wait_for

sys.path.insert(0, os.path.join(HERE, "../.."))
import externals  # noqa: E402

LIBS = externals.PLUGIN_LIBS


def make_zip(names=LIBS, extra=("readme.txt", "sub/other.so")):
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w", zipfile.ZIP_DEFLATED) as z:
        for n in (*names, *extra):
            z.writestr(n, ("content of " + n).encode())
    return buf.getvalue()


@pytest.fixture
def cdn():
    state = {"body": make_zip(), "hits": 0, "status": 200}

    class H(http.server.BaseHTTPRequestHandler):
        def do_GET(self):
            state["hits"] += 1
            self.send_response(state["status"])
            self.end_headers()
            if state["status"] == 200:
                self.wfile.write(state["body"])

        def log_message(self, *a):
            pass

    srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), H)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    state["url"] = "http://127.0.0.1:%d/p.zip" % srv.server_address[1]
    yield state
    srv.shutdown()


class App:
    """Bridges that start one after the other on the same plugin folder."""

    def __init__(self, tmp_path, cdn):
        self.tmp, self.cdn, self.server = tmp_path, cdn, None
        self.lib, self.store = tmp_path / "lib", tmp_path / "data" / "plugin"
        self.dir = self.store / externals.PLUGIN_VERSION
        (tmp_path / "host").mkdir()

    def start(self, sha=None):
        self.stop()
        self.server = Server(mock_cloud.start(), extra_env={
            "DW_DATA": str(self.tmp / "data"), "DW_PLUGIN_LINK_DIR": str(self.lib), "DW_PLUGIN_HOST_LINK_DIR": str(self.tmp / "host"),
            "DW_PLUGIN_URL": self.cdn["url"], "DW_PLUGIN_SHA256": sha or hashlib.sha256(self.cdn["body"]).hexdigest(),
            "DW_PLUGIN_BACKOFF_MIN": "0.05", "DW_PLUGIN_BACKOFF_MAX": "0.2"})

    def status(self):
        return self.server.json("GET", "/api/health")[1]["plugin"]

    def wait(self, state):
        assert wait_for(lambda: self.status()["state"] == state, 5), self.status()
        return self.status()

    def stop(self):
        if self.server:
            self.server.close()


@pytest.fixture
def app(tmp_path, cdn):
    a = App(tmp_path, cdn)
    yield a
    a.stop()


def test_installs_only_the_five_libs(app):
    app.start()
    status = app.wait("ready")
    assert status == {"state": "ready", "version": externals.PLUGIN_VERSION, "error": None, "attempt": 1, "retry_in": None}
    assert sorted(os.listdir(app.dir)) == sorted([*LIBS, ".sha256"])
    assert sorted(os.listdir(app.lib)) == sorted(LIBS)
    assert (app.lib / LIBS[4]).read_bytes() == b"content of " + LIBS[4].encode()
    assert (app.lib / LIBS[0]).stat().st_mode & 0o777 == 0o755


def test_wrong_hash_installs_nothing_and_keeps_retrying(app, cdn):
    app.start(sha="0" * 64)
    assert "SHA-256 mismatch" in app.wait("failed")["error"]
    time.sleep(0.5)
    status = app.status()
    assert status["attempt"] >= 2 and cdn["hits"] >= 2 and status["retry_in"] in (0.05, 0.1, 0.2, None)
    assert not app.dir.exists() and not app.lib.exists()
    app.server.proc.kill()
    app.server.proc.wait(5)


def test_a_failed_try_leaves_no_work_folder(app):
    app.start(sha="0" * 64)
    app.wait("failed")
    assert wait_for(lambda: not [n for n in os.listdir(app.store) if n.startswith(".part")])


def test_recovers_when_the_cdn_comes_back(app, cdn):
    cdn["status"] = 503
    app.start()
    assert wait_for(lambda: "503" in (app.status()["error"] or ""), 5)
    cdn["status"] = 200
    app.wait("ready")


@pytest.mark.parametrize("body", [make_zip(names=LIBS[:4]), make_zip(extra=("sub/" + LIBS[4],))], ids=["missing", "twice"])
def test_a_zip_without_exactly_one_of_each_lib_is_rejected(app, cdn, body):
    cdn["body"] = body
    app.start()
    assert LIBS[4] in app.wait("failed")["error"] and not app.dir.exists()


def test_an_install_is_not_downloaded_again_and_its_placement_is_repaired(app, cdn):
    app.start()
    app.wait("ready")
    (app.lib / LIBS[1]).write_bytes(b"stale")
    app.start()
    app.wait("ready")
    assert cdn["hits"] == 1
    assert (app.lib / LIBS[1]).read_bytes() == b"content of " + LIBS[1].encode()


def test_host_links_of_the_first_two(app):
    app.start()
    app.wait("ready")
    host = app.tmp / "host"
    assert sorted(os.listdir(host)) == sorted(externals.PLUGIN_HOST_LINKED)
    assert os.path.realpath(host / LIBS[0]) == os.path.realpath(app.lib / LIBS[0])


def test_pinned_hash_looks_like_sha256():
    assert len(externals.PLUGIN_SHA256) == 64 and int(externals.PLUGIN_SHA256, 16) >= 0


def test_truncated_libs_trigger_a_new_download(app, cdn):
    app.start()
    app.wait("ready")
    for n in LIBS:
        (app.dir / n).write_bytes(b"x")
    app.start()
    app.wait("ready")
    assert cdn["hits"] == 2
    assert (app.lib / LIBS[0]).read_bytes() == b"content of " + LIBS[0].encode()


def test_another_pinned_zip_triggers_a_new_download(app, cdn):
    app.start()
    app.wait("ready")
    cdn["body"] = make_zip(extra=("readme.txt", "new.txt"))
    app.start()
    app.wait("ready")
    assert cdn["hits"] == 2
