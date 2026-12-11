"""Skip objects of the running print: the hub route, the skipped ids in the printer view, and the object names of a print."""
from hubfakes import ADMIN, SERIAL, SLICE_INFO, USER, FakeBridge, make_3mf
from test_history_settings import scene


def skip(hub, objects, user=ADMIN):
    return hub.req("POST", "/api/printers/%s/skip" % SERIAL, {"objects": objects}, user=user)


def sent():
    return [b for p, b in FakeBridge.log if p == "/api/skip/" + SERIAL]


def test_skip_forwards_the_ids_to_the_bridge(hub):
    hub.setup_printers()
    st, body = skip(hub, [101, 103])
    assert st == 200 and body == {"sent": "skip"}, body
    assert sent() == [{"objects": [101, 103]}]


def test_skip_works_in_a_pause_and_not_when_idle(hub):
    hub.setup_printers()
    hub.set_print(gcode_state="PAUSE")
    assert skip(hub, [5])[0] == 200
    hub.set_print(gcode_state="IDLE")
    assert skip(hub, [6])[0] == 409
    assert sent() == [{"objects": [5]}]


def test_skip_only_for_an_admin_of_the_printer(hub):
    hub.setup_printers()
    hub.grant(USER, SERIAL)
    assert skip(hub, [101], user=USER)[0] == 403
    assert sent() == []


def test_skip_rejects_a_bad_list(hub):
    hub.setup_printers()
    for bad in ([], "101", [0], [-4], ["1"], [True], [1.5], list(range(1, 66)), None):
        assert skip(hub, bad)[0] == 400, bad
    assert hub.req("POST", "/api/printers/%s/skip" % SERIAL, {}, user=ADMIN)[0] == 400
    assert sent() == []


def test_the_view_lists_the_skipped_objects_sorted(hub):
    hub.setup_printers()
    hub.set_print(s_obj=[103, 101])
    st, ps = hub.req("GET", "/api/printers", user=ADMIN)
    assert next(p for p in ps if p["serial"] == SERIAL)["skipped_objects"] == [101, 103]
    hub.set_print(s_obj=None)
    st, ps = hub.req("GET", "/api/printers", user=ADMIN)
    assert next(p for p in ps if p["serial"] == SERIAL)["skipped_objects"] == []


INFO = SLICE_INFO.replace('<object identify_id="15" name="t.stl" skipped="false" />',
                          '<object identify_id="101" name="fan_elbow" skipped="false" />\n'
                          '    <object identify_id="102" name="" skipped="false" />\n'
                          '    <object identify_id="x" name="bad" skipped="false" />')


def test_object_names_of_a_print(hub):
    jid = scene(hub)
    make_3mf(hub.s.jobs[jid]["result"], slice_info=INFO)
    st, d = hub.req("GET", "/api/history/7/objects", user=USER)
    assert st == 200 and d == {"objects": [{"id": 101, "name": "fan_elbow"}, {"id": 102, "name": "Object 102"}]}, d


def test_object_names_follow_the_visibility_of_the_print(hub):
    scene(hub)
    assert hub.req("GET", "/api/history/7/objects", user="u-other")[0] == 404
    assert hub.req("GET", "/api/history/7/objects")[0] == 401


def test_a_print_without_a_stored_file_has_no_names(hub):
    scene(hub, slice_alive=False)
    assert hub.req("GET", "/api/history/7/objects", user=USER)[0] == 404


def test_a_file_without_slice_info_has_no_objects(hub):
    jid = scene(hub)
    make_3mf(hub.s.jobs[jid]["result"], slice_info="<config/>")
    assert hub.req("GET", "/api/history/7/objects", user=USER)[1] == {"objects": []}
