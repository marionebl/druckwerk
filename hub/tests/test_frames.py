"""Each print in the history keeps the camera's last frame from before or at its end."""
import json
import os

from hubfakes import ADMIN, OTHER, SERIAL, USER, FakeBridge, task


def tick(hub):
    hub.app.tick_all()
    hub.app.wait_idle()


def items(hub, user=ADMIN):
    hub.app.clear_cache()
    st, body = hub.req("GET", "/api/history", user=user)
    assert st == 200, body
    return {i["id"]: i for i in body["items"]}


def printed(hub, end=1500):
    """The Lab printer prints from 1000 (the fake's default status) and finishes at `end`."""
    hub.setup_printers()
    tick(hub)
    while hub.now + 60 < end:  # the app's ticker sees the print every minute
        hub.now += 60
        tick(hub)
    hub.now = end
    hub.set_print(gcode_state="FINISH")
    tick(hub)


def test_a_finished_print_gets_the_frame_taken_at_its_end(hub):
    printed(hub)
    FakeBridge.tasks = {SERIAL: [task(1, "cube", 990, seconds=500), task(2, "older", 100, seconds=300)]}
    by = items(hub)
    assert by[1]["frame_url"] == "api/history/1/frame?v=1500"
    assert "frame_url" not in by[2]  # its print ended long before any frame
    st, body = hub.req("GET", "/api/history/1/frame?v=1500", user=ADMIN)
    assert (st, body) == (200, b"FRAME:/api/camera/%s/snapshot" % SERIAL.encode())
    assert hub.req("GET", "/api/history/2/frame", user=ADMIN)[0] == 404
    index = json.load(open(os.path.join(hub.app.data_dir, "frames", "index.json")))
    assert [(e["serial"], e["first"], e["last"], e["final"]) for e in index] == [(SERIAL, 1000, 1500, True)]


def test_while_printing_a_new_still_comes_once_a_minute_and_the_url_changes(hub):
    hub.setup_printers()
    FakeBridge.tasks = {SERIAL: [dict(task(1, "cube", 990), status="running", ended_at=None)]}
    tick(hub)
    hub.now = 1030
    tick(hub)
    assert items(hub)[1]["frame_url"].endswith("?v=1000")  # 30 s: no new still yet
    hub.now = 1061
    tick(hub)
    assert items(hub)[1]["frame_url"].endswith("?v=1061")


def test_an_end_seen_only_after_a_long_gap_keeps_the_last_still_from_the_print(hub):
    hub.setup_printers()
    tick(hub)
    hub.now = 5000  # the app was down when the print ended; the plate may be empty by now
    hub.set_print(gcode_state="FINISH")
    tick(hub)
    index = json.load(open(os.path.join(hub.app.data_dir, "frames", "index.json")))
    assert [(e["last"], e["final"]) for e in index] == [(1000, True)]


def test_the_frame_follows_the_history_rules_for_who_may_see_it(hub):
    printed(hub)
    hub.grant(USER, SERIAL)
    hub.grant(OTHER, SERIAL)
    FakeBridge.tasks = {SERIAL: [task(1, "cube", 990, seconds=500)]}
    hub.app.queue.history.append({"id": "j1", "file": "cube.gcode.3mf", "source": "cube.gcode.3mf", "target": SERIAL, "model": "",
                                  "filaments": [], "options": {}, "error": None, "state": "done", "owner_user_id": OTHER,
                                  "owner_name": "OTHER", "created_at": 980, "printer": SERIAL, "started_at": 985, "finished_at": 1500})
    assert "frame_url" in items(hub, OTHER)[1]
    assert hub.req("GET", "/api/history/1/frame", user=OTHER)[0] == 200
    assert hub.req("GET", "/api/history/1/frame", user=USER)[0] == 404


def test_an_idle_printer_takes_no_frames(hub):
    hub.setup_printers()
    hub.set_print(gcode_state="IDLE")
    asked = []
    FakeBridge.before = lambda method, path: asked.append(path)
    tick(hub)
    assert not os.path.exists(os.path.join(hub.app.data_dir, "frames"))
    assert not [p for p in asked if "/camera/" in p]


def test_a_cloud_end_before_start_plus_print_time_still_finds_the_end_frame(hub):
    printed(hub, end=2400)
    FakeBridge.tasks = {SERIAL: [dict(task(1, "cube", 990, seconds=1400), ended_at=1600)]}  # live: the end came 22 min early
    assert items(hub)[1]["frame_url"].endswith("?v=2400")


def test_the_frame_of_a_print_with_the_items_name_wins(hub):
    printed(hub)  # "cube" from 1000 to 1500
    hub.now = 1561
    hub.set_print(gcode_state="RUNNING", subtask_name="vase")  # the next print starts within the slack
    tick(hub)
    FakeBridge.tasks = {SERIAL: [task(1, "cube", 990, seconds=500), dict(task(2, "vase", 1540), status="running", ended_at=None)]}
    by = items(hub)
    assert by[1]["frame_url"].endswith("?v=1500") and by[2]["frame_url"].endswith("?v=1561")


def test_stills_go_on_while_the_bridge_has_no_status_for_up_to_30_minutes(hub):
    hub.setup_printers()
    tick(hub)
    FakeBridge.status_fail.add(SERIAL)  # live 2026-11-29: status timed out for an hour while the H2S printed
    while hub.now < 3400:  # the last view is from 1000: stills until 2800, then none
        hub.now += 60
        tick(hub)
    index = json.load(open(os.path.join(hub.app.data_dir, "frames", "index.json")))
    assert [(e["first"], e["last"]) for e in index] == [(1000, 2800)]
