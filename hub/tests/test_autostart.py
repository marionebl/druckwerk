"""Auto-start: a queued job starts by itself only on a free printer, with every condition met and a plate check that says empty."""
import json
import os
import zipfile

import pytest

from hubfakes import ADMIN, SERIAL, USER, FakeBridge, st, wait_threads
from test_notify import notes, push

AI = "ai_task.home"


@pytest.fixture
def hub(hub, monkeypatch):
    import autostart
    monkeypatch.setattr(autostart, "LIGHT_SETTLE", 0)
    hub.setup_printers()
    hub.set_print(gcode_state="IDLE")
    hub.ha.s.update({AI: st("2026-11-29"), "person.ada": st("not_home", user_id=ADMIN)})
    push(hub, {"person.ada": "mobile_app_ada"})
    return hub


def model_says(hub, plate, reason="seen", fail=None, **extra):
    """The AI task answers with plate (empty|not_empty|unsure) and extra fields (plate_type, plate_confidence); fail: it raises."""
    real = hub.ha.call_service

    def call(domain, service, data, response=False):
        if domain == "ai_task":
            hub.ha.calls.append((domain, service, data))
            if fail:
                raise RuntimeError(fail)
            return {"changed_states": [], "service_response": {"conversation_id": "c", "data": dict(extra, plate=plate, reason=reason)}}
        return real(domain, service, data, response)
    hub.ha.call_service = call


def ai_calls(hub):
    return [c for c in hub.ha.calls if c[0] == "ai_task"]


def armed_job(hub, file="a"):
    job = hub.queue_job(file=file)
    status, body = hub.req("POST", "/api/queue/%s/auto-start" % job["id"], {"on": True}, user=ADMIN)
    assert status == 200 and body["auto_start"] is True, body
    return job


def run(hub):
    hub.app.tick_all()
    wait_threads("druckwerk-autostart")


def job_now(hub, job_id):
    return next(j for j in hub.app.queue.jobs + hub.app.queue.history if j["id"] == job_id)


def test_an_empty_plate_starts_the_job_with_a_fresh_frame(hub):
    model_says(hub, "empty", "only marks on the sheet")
    job = armed_job(hub)
    run(hub)
    assert len(hub.sent()) == 1
    j = job_now(hub, job["id"])
    assert j["state"] == "starting" and j["plate_check"]["result"] == "empty"
    (_, _, data), = ai_calls(hub)
    image = data["attachments"][0]["media_content_id"]
    assert data["entity_id"] == AI and image == j["plate_check"]["image"]
    assert ("/api/light/" + SERIAL, {"on": True}) in [(p, b) for p, b in FakeBridge.log]
    saved = os.path.join(hub.app.media_dir, image.rsplit("/", 1)[1])
    with open(saved, "rb") as f:
        assert b"/api/camera/%s/snapshot?fresh=1" % SERIAL.encode() in f.read()  # the fake bridge echoes the path


@pytest.mark.parametrize("plate,fail", [("not_empty", None), ("unsure", None), ("empty", "model down")])
def test_anything_but_empty_holds_the_job_and_asks_the_admins_also_when_away(hub, plate, fail):
    model_says(hub, plate, "a part is on the plate", fail=fail)
    job = armed_job(hub)
    run(hub)
    hub.app.notifier.flush()
    assert hub.sent() == []
    j = job_now(hub, job["id"])
    assert j["state"] == "queued" and j["auto_hold"].startswith("Plate check: ")
    assert ("druckwerk_auto_start_held" in [e for e, _ in hub.ha.events])
    (service, data), = [n for n in notes(hub) if n[0] == "mobile_app_ada"]
    assert data["message"].startswith("Auto-start stopped for a.")
    assert data["message"].endswith("It checks the plate again every 5 minutes and starts when it is clear.")
    assert data["data"]["actions"][0]["action"] == "DRUCKWERK_START_%s_%s" % (SERIAL, job["id"])
    run(hub)  # not checked again before the recheck time
    assert len(ai_calls(hub)) == 1 and j["auto_recheck_at"] == hub.now + 300


def test_a_taken_plate_is_checked_again_every_5_minutes_and_starts_once_empty(hub):
    model_says(hub, "not_empty", "a print is on the plate")
    job = armed_job(hub)
    run(hub)
    hub.now += 299
    run(hub)
    assert len(ai_calls(hub)) == 1
    hub.now += 1
    run(hub)
    hub.app.notifier.flush()
    assert len(ai_calls(hub)) == 2 and hub.sent() == []
    assert len([n for n in notes(hub) if n[0] == "mobile_app_ada"]) == 1  # one notice for the hold, none per recheck
    assert job_now(hub, job["id"])["auto_recheck_at"] == hub.now + 300
    model_says(hub, "empty", "the plate is clear")
    hub.now += 300
    run(hub)
    j = job_now(hub, job["id"])
    assert len(hub.sent()) == 1 and j["state"] == "starting" and not j.get("auto_hold") and j["plate_check"]["result"] == "empty"


def test_a_failed_start_is_not_retried(hub):
    model_says(hub, "empty")
    job = armed_job(hub)
    hub.app.queue.start = lambda *a, **k: (_ for _ in ()).throw(RuntimeError("upload refused"))
    run(hub)
    j = job_now(hub, job["id"])
    assert j["auto_hold"] == "Start failed: upload refused" and not j.get("auto_recheck_at")
    hub.now += 3600
    run(hub)
    assert len(ai_calls(hub)) == 1


def test_turning_it_on_again_clears_the_hold(hub):
    model_says(hub, "not_empty")
    job = armed_job(hub)
    run(hub)
    model_says(hub, "empty")
    armed = hub.req("POST", "/api/queue/%s/auto-start" % job["id"], {"on": True}, user=ADMIN)[1]
    assert armed["auto_hold"] is None
    run(hub)
    assert len(hub.sent()) == 1


def test_a_job_without_auto_start_waits_for_a_person(hub):
    model_says(hub, "empty")
    hub.queue_job()
    run(hub)
    assert hub.sent() == [] and ai_calls(hub) == []


@pytest.mark.parametrize("change,why", [
    (lambda hub: hub.set_print(gcode_state="RUNNING"), "the printer is not ready"),
    (lambda hub: setattr(FakeBridge, "drying", [{"ams_id": 0, "active": True, "left_min": 30}]), "the AMS is drying"),
    # During drying the AMS reports its trays as empty.
    (lambda hub: hub.set_print(ams={"ams": [{"id": "0", "tray": [{"id": "0", "state": 0}]}]}), "the loaded filament"),
    (lambda hub: hub.app.registry.printers[SERIAL].update(plate_type="Textured PEI Plate"), "the job is sliced for the High Temp Plate"),
])
def test_an_unmet_condition_waits_without_a_check_and_says_why(hub, change, why):
    model_says(hub, "empty")
    job = armed_job(hub, file="e")
    change(hub)
    run(hub)
    assert hub.sent() == [] and ai_calls(hub) == []
    j = job_now(hub, job["id"])
    assert j["state"] == "queued" and j["auto_wait"].startswith(why) and not j.get("auto_hold")


def test_an_unset_printer_plate_waits_when_the_job_plate_is_known(hub):
    model_says(hub, "empty")
    job = armed_job(hub, file="e")
    assert hub.app.registry.get(SERIAL)["plate_type"] == ""
    run(hub)
    assert hub.sent() == [] and ai_calls(hub) == []
    assert job_now(hub, job["id"])["auto_wait"] == "the build plate of the printer is not set"


def test_an_unset_printer_plate_does_not_block_a_job_of_unknown_plate(hub):
    model_says(hub, "empty")
    armed_job(hub, file="a")
    run(hub)
    assert len(hub.sent()) == 1


@pytest.fixture(autouse=True)
def sliced_e(hub):
    """e.gcode.3mf: sliced for the High Temp Plate with one PETG filament the printer has."""
    hub.seed_share()
    src = os.path.join(hub.s.SHARE, "a.gcode.3mf")
    dest = os.path.join(hub.s.SHARE, "e.gcode.3mf")
    with zipfile.ZipFile(src) as zin, zipfile.ZipFile(dest, "w") as z:
        for n in zin.namelist():
            z.writestr(n, zin.read(n))
        z.writestr("Metadata/project_settings.config", json.dumps({"curr_bed_type": "High Temp Plate"}))
    return dest


def test_a_matching_plate_type_starts(hub):
    model_says(hub, "empty")
    hub.app.registry.printers[SERIAL].update(plate_type="High Temp Plate")
    armed_job(hub, file="e")
    run(hub)
    assert len(hub.sent()) == 1


def test_only_an_admin_turns_it_on_and_only_for_waiting_jobs(hub):
    job = hub.queue_job()
    hub.grant(USER)
    assert hub.req("POST", "/api/queue/%s/auto-start" % job["id"], {"on": True}, user=USER)[0] == 403
    assert hub.req("POST", "/api/queue/%s/auto-start" % job["id"], {"on": "yes"}, user=ADMIN)[0] == 400
    off = hub.req("POST", "/api/queue/%s/auto-start" % job["id"], {"on": False}, user=ADMIN)[1]
    assert off["auto_start"] is False


def test_empty_trays_are_re_read_at_most_every_10_minutes(hub):
    model_says(hub, "empty")
    job = armed_job(hub, file="e")
    hub.set_print(ams={"ams": [{"id": "0", "tray": [{"id": "0", "state": 0}, {"id": "1", "state": 0}]}]})
    run(hub)
    reads = [b for p, b in FakeBridge.log if p == "/api/rfid/" + SERIAL]
    assert reads == [{"ams_id": 0, "slot_id": 0}, {"ams_id": 0, "slot_id": 1}]
    assert job_now(hub, job["id"])["auto_wait"].endswith("(re-reading the empty AMS slots)")
    run(hub)
    hub.now += 599
    run(hub)
    assert len([p for p, b in FakeBridge.log if p == "/api/rfid/" + SERIAL]) == 2
    hub.now += 2
    run(hub)
    assert len([p for p, b in FakeBridge.log if p == "/api/rfid/" + SERIAL]) == 4


def test_a_printer_that_changes_during_the_check_waits_instead_of_holding(hub):
    model_says(hub, "empty")
    real = hub.ha.call_service

    def slow(domain, service, data, response=False):
        if domain == "ai_task":
            hub.set_print(gcode_state="RUNNING")  # a person started a print while the check ran
        return real(domain, service, data, response)
    hub.ha.call_service = slow
    job = armed_job(hub)
    run(hub)
    j = job_now(hub, job["id"])
    assert hub.sent() == [] and j["state"] == "queued" and not j.get("auto_hold"), (len(hub.sent()), j["state"], j.get("auto_hold"))
    assert j["auto_wait"].startswith("the printer is not ready")

def test_start_route_passes_the_plate_and_refuses_a_mismatch(hub):
    hub.setup_printers()
    hub.set_print(gcode_state="IDLE")
    job = hub.queue_job(file="e")
    url = "/api/printers/%s/start" % SERIAL
    body = {"job_id": job["id"], "plate_clear": True}
    st, r = hub.req("POST", url, body, user=ADMIN)
    assert st == 409 and r["error"] == "The camera could not tell the build plate (no reason given). Choose the plate to override."
    st, r = hub.req("POST", url, dict(body, plate="Cool Plate"), user=ADMIN)
    assert st == 409 and "the printer has the Cool Plate" in r["error"]
    assert hub.sent() == []
    assert hub.req("POST", url, dict(body, plate="High Temp Plate"), user=ADMIN)[0] == 200
    assert len(hub.sent()) == 1 and hub.app.registry.get(SERIAL)["plate_type"] == "High Temp Plate"



@pytest.mark.parametrize("confidence,plate_type,set_to", [
    ("high", "textured_pei", "Textured PEI Plate"), ("high", "supertack", "Supertack Plate"), ("high", "engineering", "Engineering Plate"),
    ("medium", "textured_pei", ""), ("low", "textured_pei", ""), ("high", "unsure", ""), ("high", "mystery", "")])
def test_a_confident_plate_type_is_stored_in_the_registry(hub, confidence, plate_type, set_to):
    model_says(hub, "empty", plate_type=plate_type, plate_confidence=confidence, plate_reason="printed name")
    job = armed_job(hub)
    hub.app.registry.printers[SERIAL].update(plate_type="")
    run(hub)
    assert hub.app.registry.get(SERIAL)["plate_type"] == set_to
    assert job_now(hub, job["id"])["plate_check"]["plate_confidence"] == confidence


def test_a_job_for_another_plate_waits_when_the_camera_sees_that_plate(hub):
    model_says(hub, "empty", plate_type="textured_pei", plate_confidence="high")
    job = armed_job(hub, file="e")  # sliced for the High Temp Plate
    hub.app.registry.printers[SERIAL].update(plate_type="High Temp Plate")  # what a person set before
    run(hub)
    assert hub.sent() == [] and hub.app.registry.get(SERIAL)["plate_type"] == "Textured PEI Plate"
    j = job_now(hub, job["id"])
    assert j["state"] == "queued" and j["auto_wait"] == "the job is sliced for the High Temp Plate; the printer has the Textured PEI Plate"
    assert not j.get("auto_hold")


def test_an_unsure_plate_type_keeps_what_a_person_set(hub):
    model_says(hub, "empty", plate_type="cool_plate", plate_confidence="medium")
    armed_job(hub, file="e")
    hub.app.registry.printers[SERIAL].update(plate_type="High Temp Plate")
    run(hub)
    assert len(hub.sent()) == 1 and hub.app.registry.get(SERIAL)["plate_type"] == "High Temp Plate"


def test_a_hand_start_detects_the_plate_and_refuses_what_the_camera_sees_wrong(hub):
    model_says(hub, "empty", plate_type="textured_pei", plate_confidence="high", plate_reason="printed name")
    hub.setup_printers()
    hub.set_print(gcode_state="IDLE")
    job = hub.queue_job(file="e")  # sliced for the High Temp Plate
    url = "/api/printers/%s/start" % SERIAL
    st_, r = hub.req("POST", url, {"job_id": job["id"], "plate_clear": True}, user=ADMIN)
    assert st_ == 409 and r["error"] == "This job is sliced for the High Temp Plate; the printer has the Textured PEI Plate."
    assert hub.sent() == [] and len(ai_calls(hub)) == 1
    p = hub.app.registry.get(SERIAL)
    assert (p["plate_type"], p["plate_manual"]) == ("Textured PEI Plate", False)


def test_an_override_stops_the_camera_from_changing_the_plate_but_it_still_reports(hub):
    model_says(hub, "empty", plate_type="textured_pei", plate_confidence="high")
    hub.setup_printers()
    hub.app.registry.set_plate(SERIAL, "High Temp Plate")
    check = hub.app.autostart.plate_check(SERIAL)
    assert hub.app.autostart.apply_plate(SERIAL, check) is False and check["plate_type"] == "Textured PEI Plate"
    assert hub.app.registry.get(SERIAL)["plate_type"] == "High Temp Plate"


def test_auto_start_detects_once_before_its_start(hub):
    model_says(hub, "empty", plate_type="high_temp", plate_confidence="high")
    hub.app.registry.printers[SERIAL].update(plate_type="High Temp Plate")
    job = armed_job(hub, "e")
    run(hub)
    assert job_now(hub, job["id"])["state"] == "starting" and len(ai_calls(hub)) == 1
