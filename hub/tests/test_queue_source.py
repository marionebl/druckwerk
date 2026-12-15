"""A queue job can keep the source model (.stl, .3mf) of its slice: added with the job, kept after the print, downloadable."""
import os

import pytest

from hubfakes import ADMIN, OTHER, SERIAL, USER, make_3mf
from test_review_routes import FACTS, make_variant

STL = b"solid box\nendsolid box\n"


def stl(hub, name="box.stl", where="druckwerk", data=STL):
    path = hub.media / where / name if where else hub.media / name
    path.write_bytes(data)
    return path


def add(hub, **extra):
    hub.seed_share()
    return hub.req("POST", "/api/queue", dict({"file": "a.gcode.3mf", "target": SERIAL}, **extra), user=ADMIN)


def test_a_source_model_from_the_file_list_is_stored_and_downloadable(hub):
    hub.setup_printers()
    stl(hub)
    st, job = add(hub, source_model="box.stl")
    assert st == 200, job
    assert job["source_model"].startswith("box_") and job["source_model"].endswith(".stl")
    assert os.path.isfile(os.path.join(hub.s.SHARE, job["source_model"]))
    assert hub.req("GET", "/api/queue/%s/source" % job["id"], user=ADMIN) == (200, STL)
    assert hub.req("GET", "/api/queue/%s/source" % job["id"], user=OTHER)[0] in (403, 404)


def test_a_source_model_by_absolute_path_with_an_absolute_sliced_file(hub):
    hub.setup_printers()
    make_3mf(hub.media / "plate.gcode.3mf")
    path = stl(hub, "part.3mf", where=None)
    st, job = hub.req("POST", "/api/queue", {"file": str(hub.media / "plate.gcode.3mf"), "target": SERIAL, "source_model": str(path)}, user=ADMIN)
    assert st == 200, job
    assert job["source_model"].endswith(".3mf") and job["grams"] == 75.22
    assert hub.req("GET", "/api/queue/%s/source" % job["id"], user=ADMIN) == (200, STL)


def test_each_job_has_its_own_copy_of_a_source_model_in_the_share(hub):
    # Two jobs on one share file would lose it when the older one leaves the history.
    hub.setup_printers()
    os.makedirs(hub.s.SHARE, exist_ok=True)
    with open(os.path.join(hub.s.SHARE, "keep.stl"), "wb") as f:
        f.write(STL)
    first = add(hub, source_model="keep.stl")[1]
    second = add(hub, source_model=first["source_model"])[1]
    assert first["source_model"] != second["source_model"]
    hub.app.drop_job_files(first)
    assert hub.req("GET", "/api/queue/%s/source" % second["id"], user=ADMIN) == (200, STL)


def test_a_job_without_a_source_model_has_none_to_download(hub):
    hub.setup_printers()
    job = add(hub)[1]
    assert not job.get("source_model")
    assert hub.req("GET", "/api/queue/%s/source" % job["id"], user=ADMIN)[0] == 404


@pytest.mark.parametrize("name", ["notes.txt", "plate.gcode.3mf", "../box.stl", "missing.stl"])
def test_a_bad_source_model_is_refused_and_leaves_nothing(hub, name):
    hub.setup_printers()
    stl(hub, "notes.txt")
    stl(hub, "plate.gcode.3mf")
    before = set(os.listdir(hub.s.SHARE)) if os.path.isdir(hub.s.SHARE) else set()
    st, body = add(hub, source_model=name)
    assert st == 400, body
    assert hub.app.queue.jobs == [] and set(os.listdir(hub.s.SHARE)) == before | {"a.gcode.3mf", "b.gcode.3mf", "c.gcode.3mf", "d.gcode.3mf"}


def test_a_path_outside_the_media_folders_is_refused(hub, tmp_path):
    hub.setup_printers()
    out = tmp_path / "elsewhere.stl"
    out.write_bytes(STL)
    assert add(hub, source_model=str(out))[0] == 400


def test_the_source_model_survives_a_cancel_and_is_in_the_history(hub):
    hub.setup_printers()
    stl(hub)
    job = add(hub, source_model="box.stl")[1]
    assert hub.req("POST", "/api/queue/%s/cancel" % job["id"], {}, user=ADMIN)[0] == 200
    assert os.path.isfile(os.path.join(hub.s.SHARE, job["source_model"]))
    assert hub.req("GET", "/api/queue/%s/source" % job["id"], user=ADMIN) == (200, STL)
    hist = hub.req("GET", "/api/queue", user=ADMIN)[1]["history"][0]
    assert hist["id"] == job["id"] and hist["source_model"] == job["source_model"]
    assert hub.req("GET", "/api/history/job-%s/file" % job["id"], user=ADMIN) == (200, STL)


def test_the_source_model_survives_a_finished_print(hub):
    hub.setup_printers()
    stl(hub)
    job = add(hub, source_model="box.stl")[1]
    hub.set_print(gcode_state="IDLE")
    assert hub.req("POST", "/api/printers/%s/start-next" % SERIAL, {"plate_clear": True}, user=ADMIN)[1]["state"] == "starting"
    hub.set_print(stg_cur=4)
    hub.app.tick_all()
    hub.set_print(gcode_state="FINISH")
    hub.app.tick_all()
    done = hub.req("GET", "/api/queue", user=ADMIN)[1]["history"][0]
    assert done["id"] == job["id"] and done["state"] == "done"
    assert not os.path.exists(os.path.join(hub.s.SHARE, done["file"]))  # the sliced copy goes as before
    assert hub.req("GET", "/api/queue/%s/source" % job["id"], user=ADMIN) == (200, STL)


def test_the_source_model_goes_when_the_job_leaves_the_history(hub):
    hub.setup_printers()
    stl(hub)
    job = add(hub, source_model="box.stl")[1]
    hub.app.drop_job_files(job)
    assert not os.path.exists(os.path.join(hub.s.SHARE, job["source_model"]))


def test_a_review_job_has_one_source_model_for_all_variants(hub):
    hub.setup_printers()
    os.makedirs(hub.s.SHARE, exist_ok=True)
    for vid, (sec, g, lh) in FACTS.items():
        make_variant(os.path.join(hub.s.SHARE, "plate_%s.gcode.3mf" % vid), sec, g, lh)
    stl(hub)
    body = {"target": SERIAL, "default": "better", "source_model": "box.stl",
            "variants": [{"id": v, "label": v.capitalize(), "file": "plate_%s.gcode.3mf" % v} for v in FACTS]}
    st, job = hub.req("POST", "/api/queue", body, user=ADMIN)
    assert st == 200, job
    assert job["state"] == "pending_approval" and job["source_model"].endswith(".stl")
    assert hub.req("GET", "/api/queue/%s/source" % job["id"], user=ADMIN) == (200, STL)
    approved = hub.req("POST", "/api/queue/%s/approve" % job["id"], {"variant": "best"}, user=ADMIN)[1]
    assert approved["source_model"] == job["source_model"]
    assert hub.req("GET", "/api/queue/%s/source" % job["id"], user=ADMIN) == (200, STL)
    assert hub.req("POST", "/api/queue", dict(body, source_model="notes.txt"), user=ADMIN)[0] == 400
    assert len(hub.app.queue.jobs) == 1


def test_a_model_sliced_here_becomes_the_source_model(hub):
    hub.setup_printers()
    hub.grant(USER, SERIAL)
    jid = hub.sliced(owner=USER)
    with open(hub.s.jobs[jid]["model"], "wb") as f:
        f.write(STL)
    st, job = hub.req("POST", "/api/jobs/%s/queue" % jid, {"target": SERIAL}, user=USER)
    assert st == 200, job
    assert job["source_model"].endswith(os.path.splitext(hub.s.jobs[jid]["filename"])[1])
    assert hub.req("GET", "/api/queue/%s/source" % job["id"], user=USER) == (200, STL)
    assert hub.req("GET", "/api/queue/%s/source" % job["id"], user=OTHER)[0] in (403, 404)
