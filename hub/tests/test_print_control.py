"""Pause, resume and stop of the running print from the printer page."""
from hubfakes import ADMIN, SERIAL, USER, FakeBridge


def sent(path):
    return [b for p, b in FakeBridge.log if p == path]


def test_resume_after_an_error_sends_the_error_and_job(hub):
    hub.setup_printers()
    hub.set_print(gcode_state="PAUSE", print_error=0x0C00C004, job_id="77")
    st, body = hub.req("POST", "/api/printers/%s/resume" % SERIAL, {}, user=ADMIN)
    assert st == 200, body
    assert sent("/api/resume/" + SERIAL) == [{"err": 0x0C00C004, "job_id": "77"}]


def test_resume_after_a_plain_pause(hub):
    hub.setup_printers()
    hub.set_print(gcode_state="PAUSE", print_error=0)
    assert hub.req("POST", "/api/printers/%s/resume" % SERIAL, {}, user=ADMIN)[0] == 200
    assert sent("/api/resume/" + SERIAL) == [{}]


def test_resume_needs_a_paused_printer(hub):
    hub.setup_printers()  # the default print runs
    st, body = hub.req("POST", "/api/printers/%s/resume" % SERIAL, {}, user=ADMIN)
    assert st == 409 and sent("/api/resume/" + SERIAL) == []


def test_pause_and_stop(hub):
    hub.setup_printers()
    assert hub.req("POST", "/api/printers/%s/pause" % SERIAL, {}, user=ADMIN)[0] == 200
    assert hub.req("POST", "/api/printers/%s/stop" % SERIAL, {}, user=ADMIN)[0] == 200
    assert sent("/api/pause/" + SERIAL) == [{}] and sent("/api/stop/" + SERIAL) == [{}]
    hub.set_print(gcode_state="IDLE")
    assert hub.req("POST", "/api/printers/%s/stop" % SERIAL, {}, user=ADMIN)[0] == 409
    assert hub.req("POST", "/api/printers/%s/pause" % SERIAL, {}, user=ADMIN)[0] == 409


def test_only_an_admin_of_the_printer(hub):
    hub.setup_printers()
    hub.grant(USER, SERIAL)
    hub.set_print(gcode_state="PAUSE")
    for act in ("pause", "resume", "stop"):
        assert hub.req("POST", "/api/printers/%s/%s" % (SERIAL, act), {}, user=USER)[0] == 403
    assert [p for p, _ in FakeBridge.log if p.startswith(("/api/pause", "/api/resume", "/api/stop"))] == []


FIRST_LAYER = {"attr": 0x0C000300, "code": 0x00030008}
FIRST_LAYER_ERR, FIRST_LAYER_CODE = 0x0C000300_00030008, "HMS_0C00_0300_0003_0008"


def hms_act(hub, action, code=FIRST_LAYER_CODE, user=ADMIN):
    return hub.req("POST", "/api/printers/%s/hms" % SERIAL, {"code": code, "action": action}, user=user)


def test_actions_of_an_hms_error_follow_the_printer_state(hub):
    hub.setup_printers()
    hub.set_print(hms=[FIRST_LAYER], gcode_state="RUNNING")
    (e,) = [
        x for p in hub.req("GET", "/api/printers", user=ADMIN)[1] if p["serial"] == SERIAL for x in p["hms"]]
    assert e["actions"] == ["dismiss", "stop"]
    hub.set_print(gcode_state="PAUSE")
    (e,) = [x for p in hub.req("GET", "/api/printers", user=ADMIN)[1] if p["serial"] == SERIAL for x in p["hms"]]
    assert e["actions"] == ["resume", "ignore", "stop"]


def test_hms_actions_go_to_the_bridge_with_the_error_and_job(hub):
    hub.setup_printers()
    hub.set_print(hms=[FIRST_LAYER], gcode_state="PAUSE", job_id="77")
    assert hms_act(hub, "resume")[0] == 200
    assert hms_act(hub, "ignore")[0] == 200
    assert hms_act(hub, "stop")[0] == 200
    assert sent("/api/resume/" + SERIAL) == [{"err": FIRST_LAYER_ERR, "job_id": "77"}]
    assert sent("/api/hms/" + SERIAL) == [{"action": "ignore", "err": FIRST_LAYER_ERR, "job_id": "77"},
                                          {"action": "stop", "err": FIRST_LAYER_ERR, "job_id": "77"}]
    hub.set_print(gcode_state="RUNNING")
    assert hms_act(hub, "dismiss")[0] == 200
    assert sent("/api/hms/" + SERIAL)[-1] == {"action": "dismiss", "err": FIRST_LAYER_ERR, "job_id": "77"}


def test_hms_action_refused_when_it_does_not_fit(hub):
    hub.setup_printers()
    hub.set_print(hms=[FIRST_LAYER], gcode_state="RUNNING")
    assert hms_act(hub, "resume")[0] == 409  # the print is not paused
    assert hms_act(hub, "dismiss", code="HMS_0700_8000_0001_0003")[0] == 409  # the printer does not report it
    assert hms_act(hub, "format")[0] == 400
    hub.grant(USER, SERIAL)
    assert hms_act(hub, "dismiss", user=USER)[0] == 403
    assert sent("/api/hms/" + SERIAL) == [] and sent("/api/resume/" + SERIAL) == []
