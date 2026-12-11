"""Suspected failed objects: a camera frame and the objects' places on the plate go to the AI task, which names the ids."""
import pytest

from hubfakes import ADMIN, SERIAL, USER, st

AI = "ai_task.home"
BED = [[0, 0], [256, 0], [256, 256], [0, 256]]
OBJECTS = [{"id": 101, "name": "fan_elbow", "box": [10, 10, 60, 60], "z": 40},
           {"id": 102, "name": "relay_lid", "box": [190, 200, 240, 250], "z": 5}]


@pytest.fixture
def hub(hub, monkeypatch):
    import autostart
    monkeypatch.setattr(autostart, "LIGHT_SETTLE", 0)
    hub.setup_printers()
    hub.ha.s.update({AI: st("2026-12-11")})
    return hub


def model_says(hub, failed, reason="spaghetti at the back right"):
    real = hub.ha.call_service

    def call(domain, service, data, response=False):
        if domain == "ai_task":
            hub.ha.calls.append((domain, service, data))
            return {"service_response": {"data": {"failed": failed, "reason": reason}}}
        return real(domain, service, data, response)
    hub.ha.call_service = call


def suggest(hub, body=None, user=ADMIN):
    return hub.req("POST", "/api/printers/%s/skip/suggest" % SERIAL, {"objects": OBJECTS, "bed": BED} if body is None else body, user=user)


def test_the_model_names_the_failed_objects(hub):
    model_says(hub, "102, 999")  # an id that is not on the plate is dropped
    st_, r = suggest(hub)
    assert st_ == 200 and r["ids"] == [102] and r["reason"] == "spaghetti at the back right", r
    (call,) = [c for c in hub.ha.calls if c[0] == "ai_task"]
    text = call[2]["instructions"]
    assert "101: fan_elbow, at the front left" in text and "102: relay_lid, at the back right" in text, text
    assert call[2]["attachments"][0]["media_content_type"] == "image/jpeg"


def test_none_failed(hub):
    model_says(hub, "none")
    assert suggest(hub)[1]["ids"] == []


def test_only_an_admin_while_printing(hub):
    model_says(hub, "101")
    hub.grant(USER, SERIAL)
    assert suggest(hub, user=USER)[0] == 403
    hub.set_print(gcode_state="IDLE")
    assert suggest(hub)[0] == 409
    assert [c for c in hub.ha.calls if c[0] == "ai_task"] == []


def test_a_bad_body(hub):
    for bad in ({}, {"objects": [], "bed": BED}, {"objects": [{"id": "x"}], "bed": BED}, {"objects": OBJECTS, "bed": [[0, 0]]}):
        assert suggest(hub, bad)[0] == 400, bad
