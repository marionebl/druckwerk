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
