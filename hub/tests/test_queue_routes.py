"""The queue and grant routes: who may call them, and the way of a job from add to start."""
import os

from hubfakes import ADMIN, SERIAL, SERIAL2, USER, make_3mf


def test_missing_identity_is_401_and_the_secret_sees_every_printer(hub):
    hub.setup_printers()
    assert hub.req("GET", "/api/queue")[0] == 401
    status, body = hub.req("GET", "/api/queue", secret=True)
    assert status == 200 and {p["serial"] for p in body["printers"]} == {SERIAL, SERIAL2}


def test_add_list_start_flow(hub):
    hub.setup_printers()
    hub.set_print(gcode_state="IDLE")
    os.makedirs(hub.s.SHARE, exist_ok=True)
    make_3mf(hub.s.SHARE + "/a.gcode.3mf")
    status, job = hub.req("POST", "/api/queue", {"file": "a.gcode.3mf", "target": SERIAL}, user=ADMIN)
    assert status == 200, job
    assert hub.req("GET", "/api/queue", user=ADMIN)[1]["jobs"][0]["id"] == job["id"]
    start = "/api/printers/%s/start-next" % SERIAL
    assert hub.req("POST", start, {}, user=ADMIN)[0] == 409
    assert hub.req("POST", start, {"plate_clear": True}, user=ADMIN)[1]["state"] == "starting"
    assert hub.req("POST", "/api/queue/" + "0" * 12 + "/cancel", user=ADMIN)[0] == 404


def test_grants_routes_are_for_admins_only(hub):
    hub.setup_printers()
    new = {"user_id": USER, "printer": SERIAL, "role": "user"}
    assert hub.req("GET", "/api/grants", user=USER)[0] == 403
    status, grant = hub.req("POST", "/api/grants", new, user=ADMIN)
    assert status == 200
    assert hub.req("POST", "/api/grants", new, user=USER)[0] == 403
    assert hub.req("DELETE", "/api/grants/" + grant["id"], user=USER)[0] == 403
    assert hub.req("DELETE", "/api/grants/" + grant["id"], user=ADMIN)[0] == 200
    assert hub.req("GET", "/api/grants", user=ADMIN)[1] == []
