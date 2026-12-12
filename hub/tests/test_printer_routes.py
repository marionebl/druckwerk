"""GET /api/printers, camera and cover proxies."""
import json
import os

from hubfakes import ADMIN, OTHER, SERIAL, SERIAL2, USER, FakeBridge


def test_printer_view_from_the_bridge_status(hub):
    hub.setup_printers()
    st, plist = hub.req("GET", "/api/printers", user=ADMIN)
    assert st == 200 and [p["serial"] for p in plist] == [SERIAL, SERIAL2]
    p = plist[0]
    assert (p["name"], p["model"], p["role"], p["online"], p["status"], p["stage"]) == ("Lab", "H2S", "admin", True, "running", "printing")
    assert (p["progress"], p["remaining_min"], p["layer"], p["total_layers"]) == (42.0, 73, 10, 50)
    assert (p["nozzle_temp"], p["nozzle_target"], p["bed_temp"], p["bed_target"], p["chamber_temp"]) == (220, 220, 60, 60, 30)
    assert p["task_name"] == "cube" and p["end_time"] == "1970-01-01T01:29:00+00:00"  # the fake clock stands at 1000 s
    assert p["active_tray"] == {"unit": 0, "slot": 1}
    assert p["hms"] == [{"code": "HMS_0300_0100_0002_0007", "severity": "serious", "text": "", "url": "https://wiki.bambulab.com/en/hms/home",
                          "err": 0x03000100_00020007, "actions": ["dismiss", "stop"]}]
    assert p["camera_url"] == "api/printers/%s/camera" % SERIAL and p["cover_url"] == "api/printers/%s/cover" % SERIAL
    assert p["ams"] == [{"unit": 0, "humidity_index": 4, "temp": 28.5, "trays": [
        {"slot": 0, "type": "PETG", "colour": "ADB1B2", "name": "PETG HF", "remain_pct": 80, "spool_id": None},
        {"slot": 1, "type": "PLA", "colour": "BB3D43", "name": "PLA Basic", "remain_pct": 55, "spool_id": None}]}]
    assert p["current_job"] is None and p["queue_length"] == 0 and p["external"] is None
    other = plist[1]
    assert (other["status"], other["stage"], other["task_name"], other["cover_url"], other["ams"]) == ("idle", "idle", None, None, [])


def test_a_printer_never_seen_is_connecting_with_empty_values(hub):
    hub.setup_printers()
    FakeBridge.status_fail = {SERIAL}
    p = hub.req("GET", "/api/printers", user=ADMIN)[1][0]
    assert (p["online"], p["status"], p["progress"], p["task_name"], p["ams"], p["hms"], p["active_tray"]) == (None, "connecting", None, None, [], [], None)


def test_tray_gets_spool_id(hub):
    hub.setup_printers()
    spool = hub.cloud_spool(type="PETG", colour="ADB1B2", grams_left=900, printer=SERIAL, unit=0, slot=0)
    hub.req("GET", "/api/spools", user=ADMIN)  # the printer list only reads a library that was fetched
    tray = hub.req("GET", "/api/printers", user=ADMIN)[1][0]["ams"][0]["trays"][0]
    assert tray["spool_id"] == spool["id"]


def test_printers_filtered_by_active_grant(hub):
    hub.setup_printers()
    assert hub.req("GET", "/api/printers", user=USER)[1] == []
    hub.grant(USER, SERIAL)
    st, plist = hub.req("GET", "/api/printers", user=USER)
    assert [(p["serial"], p["role"]) for p in plist] == [(SERIAL, "user")]
    hub.grant(OTHER, SERIAL, condition_entity="schedule.workday")
    assert len(hub.req("GET", "/api/printers", user=OTHER)[1]) == 1
    hub.ha.s["schedule.workday"]["state"] = "off"  # HA decides: the grant lapses
    assert hub.req("GET", "/api/printers", user=OTHER)[1] == []


def test_camera_and_cover_proxies_need_a_grant(hub):
    hub.setup_printers()
    assert hub.req("GET", "/api/printers/%s/camera" % SERIAL, user=USER)[0] == 403
    hub.grant(USER, SERIAL)
    st, body = hub.req("GET", "/api/printers/%s/camera?protocols=rtsp" % SERIAL, user=USER)
    assert st == 200 and body == b"FRAME:/api/camera/%s/live?protocols=rtsp" % SERIAL.encode()
    assert hub.req("GET", "/api/printers/%s/camera?mode=snapshot" % SERIAL, user=USER)[1].endswith(b"/snapshot")
    assert hub.req("GET", "/api/printers/%s/cover" % SERIAL, user=OTHER)[0] == 403
    assert hub.req("GET", "/api/printers/NOPE/camera", user=USER)[0] == 404


def test_printer_light_is_for_admins_of_the_printer(hub):
    hub.setup_printers()
    url = "/api/printers/%s/light" % SERIAL
    assert hub.req("GET", "/api/printers", user=ADMIN)[1][0]["light"] is True  # lights_report: chamber_light on
    assert hub.req("POST", url, {"on": False}, user=USER)[0] == 403  # no grant
    hub.grant(USER, SERIAL)
    assert hub.req("POST", url, {"on": False}, user=USER)[0] == 403  # a plain user
    assert hub.req("POST", url, {"on": "no"}, user=ADMIN)[0] == 400
    assert hub.req("POST", url, {"on": False}, user=ADMIN) == (200, {"on": False})
    assert ("/api/light/" + SERIAL, {"on": False}) in FakeBridge.log
    hub.owner(USER, "FAKE0002")  # owner of the other printer: no rights here
    assert hub.req("POST", url, {"on": True}, user=USER)[0] == 403
    hub.grant(OTHER, SERIAL)
    assert hub.req("POST", url, {"on": True}, user=OTHER)[0] == 403
    hub.owner(OTHER)  # the printer's owner is its admin
    assert hub.req("POST", url, {"on": True}, user=OTHER)[0] == 200
    hub.set_print(lights_report=[])
    assert hub.req("GET", "/api/printers", user=ADMIN)[1][0]["light"] is None


def test_printer_plate_is_set_by_admins_of_the_printer(hub):
    hub.setup_printers()
    url = "/api/printers/%s/plate" % SERIAL
    assert hub.req("GET", "/api/printers", user=ADMIN)[1][0]["plate"] is None
    assert hub.req("POST", url, {"plate": "Cool Plate"}, user=USER)[0] == 403  # no grant
    hub.grant(USER, SERIAL)
    assert hub.req("POST", url, {"plate": "Cool Plate"}, user=USER)[0] == 403  # a plain user
    for bad in ("Gold Plate", "", 3):
        assert hub.req("POST", url, {"plate": bad}, user=ADMIN)[0] == 400
    assert hub.req("POST", url, {}, user=ADMIN)[0] == 400  # null ends the override; a missing key is a mistake
    assert hub.req("POST", url, {"plate": "High Temp Plate"}, user=ADMIN) == (200, {"plate": "High Temp Plate", "plate_manual": True})
    assert hub.req("GET", "/api/printers", user=ADMIN)[1][0]["plate"] == "High Temp Plate"
    p = hub.app.registry.get(SERIAL)
    assert (p["plate_type"], p["name"], p["prefix"], p["electricity_kwh_price"]) == ("High Temp Plate", "Lab", "lab_h2s", 0.4)


def test_one_failed_status_call_keeps_the_printer_online_with_its_last_status(hub):
    hub.setup_printers()
    assert hub.req("GET", "/api/printers", user=ADMIN)[1][0]["stale"] is False
    FakeBridge.status_fail = {SERIAL}
    p = hub.req("GET", "/api/printers", user=ADMIN)[1][0]
    assert (p["online"], p["status"], p["progress"], p["stale"]) == (True, "running", 42.0, False)
    hub.now += 120
    p = hub.req("GET", "/api/printers", user=ADMIN)[1][0]
    assert (p["online"], p["status"], p["stale"], p["status_age"]) == (True, "running", True, 120)


def cloud(hub, online, dt=0):
    """One reading of the bridge's printer list, `dt` seconds after the last (the list is reused for 5 s)."""
    hub.now += dt
    FakeBridge.printer_extra = {SERIAL: {"online": online}}
    return hub.req("GET", "/api/printers", user=ADMIN)[1][0]


def test_one_cloud_false_reading_keeps_the_printer_online(hub):
    hub.setup_printers()
    hub.req("GET", "/api/printers", user=ADMIN)
    FakeBridge.status_fail = {SERIAL}
    p = cloud(hub, False, 10)
    assert (p["online"], p["status"], p["progress"]) == (True, "running", 42.0)
    p = cloud(hub, True, 10)  # back: the count starts again
    assert p["online"] is True
    assert cloud(hub, False, 10)["online"] is True and cloud(hub, False, 40)["online"] is True


def test_a_printer_goes_offline_after_a_minute_of_cloud_false(hub):
    hub.setup_printers()
    hub.req("GET", "/api/printers", user=ADMIN)
    FakeBridge.status_fail = {SERIAL}
    assert cloud(hub, False, 10)["online"] is True
    assert cloud(hub, False, 25)["online"] is True  # 25 s
    assert cloud(hub, False, 25)["online"] is True  # 50 s
    p = cloud(hub, False, 15)  # 65 s
    assert (p["online"], p["status"], p["progress"], p["stale"]) == (False, None, None, False)
    assert cloud(hub, True, 10)["online"] is True  # the cloud says online again


def test_a_status_that_says_offline_is_offline_at_once(hub):
    hub.setup_printers()
    hub.set_print(gcode_state="OFFLINE")
    p = hub.req("GET", "/api/printers", user=ADMIN)[1][0]
    assert (p["online"], p["status"]) == (False, "offline")


def test_a_view_older_than_the_stale_limit_is_offline(hub):
    hub.setup_printers()
    hub.req("GET", "/api/printers", user=ADMIN)
    FakeBridge.status_fail = {SERIAL}
    hub.now += 601
    p = hub.req("GET", "/api/printers", user=ADMIN)[1][0]
    assert (p["online"], p["status"]) == (False, None)
    assert hub.app.printer_status(SERIAL) is None  # the queue's rule is unchanged


def test_the_last_view_survives_a_restart(hub):
    hub.setup_printers()
    assert hub.req("GET", "/api/printers", user=ADMIN)[1][0]["online"] is True
    hub.restart()
    FakeBridge.status_fail = {SERIAL, SERIAL2}  # the bridge needs a while after a restart
    hub.now += 90
    p = hub.req("GET", "/api/printers", user=ADMIN)[1][0]
    assert (p["online"], p["status"], p["progress"], p["stale"], p["status_age"]) == (True, "running", 42.0, True, 90)


def test_the_view_is_written_at_most_every_30_s(hub):
    hub.setup_printers()
    path = os.path.join(hub.app.data_dir, "status_cache.json")
    hub.req("GET", "/api/printers", user=ADMIN)
    hub.set_print(mc_percent=50)
    hub.now += 10
    hub.req("GET", "/api/printers", user=ADMIN)
    assert json.load(open(path))[SERIAL]["view"]["progress"] == 42.0
    hub.now += 25
    hub.req("GET", "/api/printers", user=ADMIN)
    assert json.load(open(path))[SERIAL]["view"]["progress"] == 50.0
    assert not [f for f in os.listdir(hub.app.data_dir) if f.endswith(".tmp")]


def test_time_left_is_minutes_and_matches_the_finish_time():
    """The feedback case: layer 794 of 831 with 40 min left must not read as 0 min (the old vendor sensor was in hours)."""
    import printer_state
    v = printer_state.view({"gcode_state": "RUNNING", "mc_percent": 95, "mc_remaining_time": 40, "layer_num": 794, "total_layer_num": 831}, 0)
    assert (v["remaining_min"], v["end_time"]) == (40, "1970-01-01T00:40:00+00:00")


def test_camera_proxy_forwards_the_first_bytes_at_once(hub):
    import http.client
    import time
    hub.setup_printers()
    hub.grant(USER, SERIAL)
    c = http.client.HTTPConnection("127.0.0.1", hub.port, timeout=20)
    c.request("GET", "/api/printers/%s/camera?protocols=trickle" % SERIAL,
              headers={"X-Remote-User-Id": USER, "X-Remote-User-Name": USER, "X-Remote-User-Display-Name": USER})
    t0 = time.time()
    r = c.getresponse()
    first = r.read1(65536)
    assert first[:1] == b"a" and time.time() - t0 < 0.7  # the bridge pauses 1.5 s after 1 kB
    c.close()


def test_plate_detect_sets_the_plate_for_admins_of_the_printer_only(hub, monkeypatch):
    import autostart
    monkeypatch.setattr(autostart, "LIGHT_SETTLE", 0)
    hub.setup_printers()
    hub.ha.s["ai_task.home"] = {"state": "2026-11-29"}
    answer = {"plate": "empty", "reason": "clear", "plate_type": "textured_pei", "plate_confidence": "high", "plate_reason": "printed name"}
    real = hub.ha.call_service
    hub.ha.call_service = lambda d, s, data, response=False: (
        {"service_response": {"data": answer}} if d == "ai_task" else real(d, s, data, response))
    url = "/api/printers/%s/plate/detect" % SERIAL
    assert hub.req("POST", url, {}, user=USER)[0] == 403
    status, r = hub.req("POST", url, {}, user=ADMIN)
    assert status == 200, r
    assert (r["plate"], r["confidence"], r["reason"], r["set"]) == ("Textured PEI Plate", "high", "printed name", True)
    assert r["image"].startswith("media-source://") and hub.app.registry.get(SERIAL)["plate_type"] == "Textured PEI Plate"
    answer.update(plate_type="cool_plate", plate_confidence="low")
    status, r = hub.req("POST", url, {}, user=ADMIN)
    assert (r["plate"], r["confidence"], r["set"]) == ("Cool Plate", "low", False)
    assert hub.app.registry.get(SERIAL)["plate_type"] == "Textured PEI Plate"


def test_a_chosen_plate_overrides_the_camera_and_null_ends_it(hub):
    hub.setup_printers()
    url = "/api/printers/%s/plate" % SERIAL

    def printer():
        return hub.req("GET", "/api/printers", user=ADMIN)[1][0]
    assert printer()["plate_manual"] is False
    assert hub.req("POST", url, {"plate": "Cool Plate"}, user=ADMIN) == (200, {"plate": "Cool Plate", "plate_manual": True})
    assert (printer()["plate"], printer()["plate_manual"]) == ("Cool Plate", True)
    assert hub.req("POST", url, {"plate": None}, user=ADMIN) == (200, {"plate": "Cool Plate", "plate_manual": False})
    assert (printer()["plate"], printer()["plate_manual"]) == ("Cool Plate", False)
    assert hub.req("POST", url, {"plate": None}, user=USER)[0] == 403
