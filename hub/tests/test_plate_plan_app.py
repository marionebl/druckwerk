"""Plate planning in the app: the queue view, the plate routes, the plate check and a print Druckwerk did not start."""
import os
import time

import pytest

import externals

from hubfakes import ADMIN, SERIAL, USER, st
from test_autostart import AI, ai_calls, armed_job, job_now, model_says, run
from test_plate_layout import FIXTURE, make_3mf
from test_plate_plan import scaled
from test_notify import push


@pytest.fixture
def hub(hub, monkeypatch):
    import autostart
    monkeypatch.setattr(autostart, "LIGHT_SETTLE", 0)
    hub.setup_printers()
    p = hub.app.registry.get(SERIAL)
    hub.app.registry.put(SERIAL, **{k: p[k] for k in p if k not in ("serial", "beside_parts")}, beside_parts=True)
    hub.set_print(gcode_state="IDLE")
    hub.ha.s.update({AI: st("2026-11-29"), "person.ada": st("not_home", user_id=ADMIN)})
    push(hub, {"person.ada": "mobile_app_ada"})
    # The guard reads the printer model from the header; the fixture names the vendor in a neutral way.
    text = open(FIXTURE).read().replace("vendor Lab", externals.CLOUD_NAME + " Lab")
    os.makedirs(hub.s.SHARE, exist_ok=True)
    for name in "abcd":  # four small prints that fit one plate together
        make_3mf(os.path.join(hub.s.SHARE, name + ".gcode.3mf"), scaled(text, 0.7))
    return hub


def measured(hub):
    end = time.time() + 30
    for j in hub.app.queue.jobs:
        while hub.app.plates.layout_of(j["file"])[0] == "measuring":
            assert time.time() < end
            time.sleep(0.02)


def add(hub, file="a"):
    status, job = hub.req("POST", "/api/queue", {"file": file + ".gcode.3mf", "target": SERIAL}, user=ADMIN)
    assert status == 200, job
    return job


def view(hub):
    measured(hub)
    return hub.req("GET", "/api/queue", user=ADMIN)[1]


def finish(hub, job_id):
    j = next(j for j in hub.app.queue.jobs if j["id"] == job_id)
    j["state"] = "printing"
    hub.set_print(gcode_state="FINISH")
    hub.app.tick_all()
    assert j in hub.app.queue.history and j["state"] == "done"
    hub.set_print(gcode_state="IDLE")


def test_with_the_printer_switch_off_every_job_waits_for_an_empty_plate(hub):
    hub.req("PUT", "/api/setup/printers/" + SERIAL, {"name": "Lab", "beside_parts": False}, user=ADMIN)
    add(hub, "a")
    add(hub, "b")
    p1, p2 = (j["placement"] for j in view(hub)["jobs"])
    assert (p1["status"], p2["status"]) == ("clear_first", "clear_first")
    assert (p1["dx"], p1["dy"], p2["dx"], p2["dy"]) == (0, 0, 0, 0)  # no corner shift either


def test_the_queue_view_carries_the_placement_and_the_plates(hub):
    first = add(hub, "a")
    add(hub, "b")
    snap = view(hub)
    p1, p2 = (j["placement"] for j in snap["jobs"])
    assert (p1["status"], p2["status"]) == ("clear_first", "ready")  # nothing is known about the plate yet
    assert p2["leftovers"][0]["name"] == "a" and set(p2) == {"status", "dx", "dy", "leftovers", "clearance", "bed"}
    assert snap["plates"][SERIAL]["state"] == "unknown" and snap["plates"][SERIAL]["parts"] == []
    assert hub.req("GET", "/api/queue/%s/gcode" % first["id"], user=ADMIN)[0] == 200  # still the unshifted file


def test_the_plate_view_is_limited_to_printers_the_user_can_see(hub):
    add(hub)
    assert hub.req("GET", "/api/queue", user=USER)[1]["plates"] == {}


def test_a_person_says_the_plate_is_clear(hub):
    add(hub)
    hub.app.plates.set_state(SERIAL, "parts", "x", [{"job_id": "x", "name": "x", "hull": [[1, 1], [9, 1], [9, 9]], "z": 4}])
    status, body = hub.req("POST", "/api/printers/%s/plate/clear" % SERIAL, {}, user=ADMIN)
    assert status == 200 and body["state"] == "empty" and body["parts"] == [] and body["since"] == hub.now
    assert hub.app.plates.plate(SERIAL)["state"] == "empty"
    assert view(hub)["jobs"][0]["placement"]["status"] == "ready"


def test_only_an_admin_of_the_printer_says_the_plate_is_clear(hub):
    status, _ = hub.req("POST", "/api/printers/%s/plate/clear" % SERIAL, {}, user=USER)
    assert status == 403 and hub.app.plates.plate(SERIAL)["state"] == "unknown"
    assert hub.req("POST", "/api/printers/NOSUCH/plate/clear", {}, user=ADMIN)[0] == 404


def test_the_detect_route_resets_the_plate_when_the_camera_sees_it_empty(hub):
    hub.app.plates.set_state(SERIAL, "parts", "x", [{"job_id": "x", "name": "x", "hull": [[1, 1], [9, 1], [9, 9]], "z": 4}])
    url = "/api/printers/%s/plate/detect" % SERIAL
    for result in ("not_empty", "unsure"):
        model_says(hub, result)
        status, response = hub.req("POST", url, {}, user=ADMIN)
        assert status == 200 and response["clear_since"] is None
        assert hub.app.plates.plate(SERIAL)["state"] == "parts"
    model_says(hub, "empty")
    status, response = hub.req("POST", url, {}, user=ADMIN)
    plate = hub.app.plates.plate(SERIAL)
    assert status == 200 and response["clear_since"] == plate["since"]
    assert plate["state"] == "empty"


def test_a_print_that_druckwerk_did_not_start_makes_the_plate_unknown(hub):
    hub.app.plates.set_state(SERIAL, "empty", "test")
    hub.app.tick_all()
    assert hub.app.plates.plate(SERIAL)["state"] == "empty"
    hub.set_print(gcode_state="RUNNING")
    hub.app.tick_all()
    plate = hub.app.plates.plate(SERIAL)
    assert plate["state"] == "unknown" and "did not start" in plate["why"]


def test_a_print_druckwerk_started_leaves_the_plate_known(hub):
    hub.app.plates.set_state(SERIAL, "empty", "test")
    job = add(hub)
    measured(hub)
    status, body = hub.req("POST", "/api/printers/%s/start-next" % SERIAL, {"plate_clear": True}, user=ADMIN)
    assert status == 200, body
    hub.set_print(gcode_state="RUNNING")
    hub.app.tick_all()
    assert hub.app.plates.plate(SERIAL)["state"] == "empty"
    finish(hub, job["id"])
    plate = hub.app.plates.plate(SERIAL)
    assert plate["state"] == "parts" and {x["job_id"] for x in plate["parts"]} == {job["id"]}


def test_the_second_job_prints_a_shifted_file_beside_the_first(hub):
    hub.app.plates.set_state(SERIAL, "empty", "test")
    first, second = add(hub, "a"), add(hub, "b")
    measured(hub)
    assert hub.req("POST", "/api/printers/%s/start-next" % SERIAL, {"plate_clear": True}, user=ADMIN)[0] == 200
    hub.ha.calls.clear()  # the hand start asked the camera for the plate; the tests count the auto-start's calls
    finish(hub, first["id"])
    status, body = hub.req("POST", "/api/printers/%s/start-next" % SERIAL, {"plate_clear": True}, user=ADMIN)
    assert status == 200, body
    assert hub.sent()[-1]["filename"] == "b.dw-%s.gcode.3mf" % second["id"]
    assert body["placement"]["leftovers"][0]["name"] == "a"
    assert not os.path.exists(os.path.join(hub.s.SHARE, "a.gcode.3mf"))  # settled as before


# ---------------------------------------------------------------- auto-start

def first_of_two(hub):
    """Job a prints and finishes; job b waits. a had b behind it, so it sits in a corner and leaves room."""
    hub.app.plates.set_state(SERIAL, "empty", "test")
    first, second = add(hub, "a"), add(hub, "b")
    measured(hub)
    assert hub.req("POST", "/api/printers/%s/start-next" % SERIAL, {"plate_clear": True}, user=ADMIN)[0] == 200
    hub.ha.calls.clear()  # the hand start asked the camera for the plate; the tests count the auto-start's calls
    finish(hub, first["id"])
    assert hub.req("POST", "/api/queue/%s/auto-start" % second["id"], {"on": True}, user=ADMIN)[0] == 200
    return second


def test_auto_start_names_the_parts_that_stay_and_starts_beside_them(hub):
    second = first_of_two(hub)
    model_says(hub, "empty", "only the listed part", bare="no")
    run(hub)
    (_, _, data), = ai_calls(hub)
    assert "stay on the plate on purpose" in data["instructions"] and "1. a: " in data["instructions"]
    assert "340 mm wide" in data["instructions"] and "mm from the front edge" in data["instructions"]
    assert data["structure"]["bare"]["selector"]["select"]["options"] == ["yes", "no"]
    j = job_now(hub, second["id"])
    assert j["state"] == "starting" and j["placement"]["leftovers"]
    assert hub.app.plates.plate(SERIAL)["state"] == "parts"


def test_auto_start_with_a_bare_plate_resets_the_plate_and_plans_again(hub):
    second = first_of_two(hub)
    model_says(hub, "empty", "nothing at all", bare="yes")
    run(hub)
    j = job_now(hub, second["id"])
    assert j["state"] == "starting" and j["placement"]["leftovers"] == []
    assert j["placement"]["dx"] == j["placement"]["dy"] == 0  # a lone job on a free plate prints as sliced
    hub.app.tick_all()  # a's shifted copy goes once b's file is the printer's last
    assert not [n for n in os.listdir(hub.s.SHARE) if ".dw-" in n]


def test_auto_start_without_parts_uses_the_plain_prompt_and_an_empty_answer_resets_the_plate(hub):
    import autostart
    model_says(hub, "empty")
    armed_job(hub, "a")
    measured(hub)
    run(hub)
    (_, _, data), = ai_calls(hub)
    assert data["instructions"] == autostart.PROMPT and "bare" not in data["structure"]
    assert hub.app.plates.plate(SERIAL)["state"] == "empty"


def test_auto_start_waits_while_the_footprint_is_measured_and_parts_are_on_the_plate(hub, monkeypatch):
    hub.app.plates.set_state(SERIAL, "parts", "x", [{"job_id": "x", "name": "x", "hull": [[1, 1], [9, 1], [9, 9]], "z": 4}])
    monkeypatch.setattr(hub.app.plates, "_work", lambda: None)
    model_says(hub, "empty")
    job = armed_job(hub, "a")
    run(hub)
    assert ai_calls(hub) == [] and "measuring" in job_now(hub, job["id"])["auto_wait"]
