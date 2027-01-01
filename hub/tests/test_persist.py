"""Files on the SD card: a torn or empty file must not stop the app, a write must reach the disk, a cloud file has one writer."""
import glob
import os
import shutil
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import pytest

from hubfakes import ADMIN, HERE, SERIAL, FakeBridge, Hub

FIXTURE = os.path.join(HERE, "fixtures", "settings.gcode.3mf")


def corrupt(d, name, text=""):
    with open(os.path.join(d, name), "w") as f:
        f.write(text)


@pytest.fixture
def hub_at(tmp_path):
    hubs = []

    def start():
        h = Hub(tmp_path)
        hubs.append(h)
        return h
    yield start
    for h in hubs:
        h.close()


FILES = ("printers.json", "removed_printers.json", "queue.json", "grants.json", "sender.json", "integration.json", "spool_prices.json",
         "load_requests.json", "nozzle_requests.json")


@pytest.mark.parametrize("name", FILES)
def test_an_empty_file_is_set_aside_and_the_app_starts(tmp_path, hub_at, name):
    d = str(tmp_path / "data")
    os.makedirs(d)
    corrupt(d, name)
    assert hub_at().req("GET", "/api/queue", user=ADMIN)[0] == 200
    assert glob.glob(os.path.join(d, name + ".corrupt-*")), os.listdir(d)
    assert not os.path.exists(os.path.join(d, name))


def test_the_app_starts_with_an_empty_queue_json(tmp_path, hub_at):
    os.makedirs(tmp_path / "data")
    corrupt(str(tmp_path / "data"), "queue.json")
    hub = hub_at()
    assert hub.req("GET", "/api/queue", user=ADMIN)[0] == 200
    assert hub.app.queue.jobs == [] and glob.glob(str(tmp_path / "data" / "queue.json.corrupt-*"))


def test_a_torn_saved_settings_file_gives_the_next_source(tmp_path, hub_at):
    hub = hub_at()
    hub.setup_printers()
    jid = hub.sliced(owner=ADMIN)
    shutil.copyfile(FIXTURE, hub.s.jobs[jid]["result"])
    hub.app.queue.history.append({
        "id": "j1", "file": "cube.gcode.3mf", "source": "cube.gcode.3mf", "target": SERIAL, "model": "", "filaments": [], "error": None,
        "options": {}, "state": "done", "owner_user_id": ADMIN, "owner_name": "A", "created_at": 8990, "printer": SERIAL,
        "started_at": 8995, "finished_at": 9600, "name": "Cube", "slice_job": jid})
    hub.s.jobs.pop(jid)  # the slice is gone: only the saved file is left
    FakeBridge.tasks = {SERIAL: []}
    os.makedirs(tmp_path / "data" / "settings", exist_ok=True)
    corrupt(str(tmp_path / "data" / "settings"), "j1.json", '{"plate": {"pre')
    st, d = hub.req("GET", "/api/history/job-j1/settings", user=ADMIN)
    assert st == 200 and d["source"] != "saved", (st, d)


def test_job_json_stays_readable_for_other_users(tmp_path, hub_at):
    hub = hub_at()
    os.makedirs(os.path.join(hub.s.JOBS, "s1"))
    hub.s.save_job({"id": "s1", "state": "done"})
    # browser_test.sh reads it as the runner user while the image writes it as root
    assert os.stat(os.path.join(hub.s.JOBS, "s1", "job.json")).st_mode & 0o777 == 0o644


class Slow(BaseHTTPRequestHandler):
    data = open(FIXTURE, "rb").read()

    def log_message(self, *a):
        pass

    def do_GET(self):
        half = len(self.data) // 2
        self.send_response(200)
        self.send_header("Content-Length", str(len(self.data)))
        self.end_headers()
        self.wfile.write(self.data[:half])
        self.wfile.flush()
        time.sleep(0.5)
        self.wfile.write(self.data[half:])


def test_two_requests_for_one_cloud_file_both_get_it(tmp_path, hub_at, monkeypatch):
    monkeypatch.setenv("NO_PROXY", "127.0.0.1")
    hub = hub_at()
    dl = ThreadingHTTPServer(("127.0.0.1", 0), Slow)
    threading.Thread(target=dl.serve_forever, daemon=True).start()
    try:
        hub.setup_printers()
        FakeBridge.file_url = "http://127.0.0.1:%d/f" % dl.server_address[1]
        it = {"id": "8", "source": "cloud", "serial": SERIAL, "model_id": "M1", "profile_id": 55}
        out = []

        def get():
            try:
                out.append(os.path.basename(hub.app.cloud_file(it)))
            except Exception as e:  # noqa: BLE001
                out.append("error: %s" % e)
        ts = [threading.Thread(target=get) for _ in range(2)]
        [t.start() for t in ts]
        [t.join(20) for t in ts]
        assert out == ["8.gcode.3mf"] * 2, out
        assert os.listdir(tmp_path / "data" / "cloud") == ["8.gcode.3mf"]
    finally:
        dl.shutdown()
