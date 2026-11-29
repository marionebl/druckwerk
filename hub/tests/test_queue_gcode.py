"""Queue job page: the 3D preview reads the G-code from the job's own file, also for jobs that never had a slicer job."""
from hubfakes import ADMIN, OTHER, SERIAL


def test_a_queued_job_serves_its_gcode_to_people_who_may_see_it(hub):
    hub.setup_printers()
    job = hub.queue_job()
    st, gc = hub.req("GET", "/api/queue/%s/gcode" % job["id"], user=ADMIN)
    assert st == 200 and len(gc) > 0, gc
    assert hub.req("GET", "/api/queue/%s/gcode" % job["id"], user=OTHER)[0] in (403, 404)
    assert hub.req("GET", "/api/queue/nosuchjob123/gcode", user=ADMIN)[0] == 404


def test_a_dry_job_has_no_gcode(hub):
    hub.setup_printers()
    st, job = hub.req("POST", "/api/queue", {"kind": "dry", "target": SERIAL, "ams_id": 0, "temp": 55, "hours": 4}, user=ADMIN)
    assert st == 200, job
    assert hub.req("GET", "/api/queue/%s/gcode" % job["id"], user=ADMIN)[0] == 404
