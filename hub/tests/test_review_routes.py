"""Plate review through the real server: routes, agent tools, plates inbox and the notification."""
import json
import os
import zipfile

import pytest

from hubfakes import ADMIN, GCODE, OTHER, SERIAL, SLICE_INFO, USER
from rustlink import call

ACT = "X-Druckwerk-Act-As"
SPOT = {"variant": "better", "layer": 12, "z": 2.4, "x": 120.5, "y": 88.0, "rect": None, "object": "clip", "feature": "Outer wall",
        "label": "Better, layer 12, clip, Outer wall", "text": "too rough"}
FACTS = {"good": (6300, "50.10", "0.24"), "better": (7440, "75.22", "0.2"), "best": (9000, "90.50", "0.12")}


def make_variant(path, seconds, grams, layer, gcode=GCODE):
    info = SLICE_INFO.replace('"prediction" value="7440"', '"prediction" value="%d"' % seconds) \
        .replace('"weight" value="75.22"', '"weight" value="%s"' % grams).replace('used_g="75.22"', 'used_g="%s"' % grams)
    with zipfile.ZipFile(path, "w") as z:
        z.writestr("Metadata/slice_info.config", info)
        z.writestr("Metadata/plate_1.gcode", gcode + "; variant %s\n" % grams)
        z.writestr("Metadata/plate_1.png", b"\x89PNG\r\n\x1a\nfake")
        z.writestr("Metadata/project_settings.config", json.dumps({"layer_height": layer}))


@pytest.fixture
def hub(hub):
    hub.setup_printers()
    os.makedirs(hub.s.SHARE, exist_ok=True)
    for vid, (sec, g, lh) in FACTS.items():
        make_variant(os.path.join(hub.s.SHARE, "plate_%s.gcode.3mf" % vid), sec, g, lh)
    return hub


def body(**kw):
    return dict({"target": SERIAL, "name": "Clip", "default": "better",
                 "variants": [{"id": v, "label": v.capitalize(), "file": "plate_%s.gcode.3mf" % v} for v in FACTS]}, **kw)


def new(hub, user=ADMIN, **kw):
    st, job = hub.req("POST", "/api/queue", body(**kw), user=user)
    assert st == 200, job
    return job


def fresh(hub):
    """The variant files again, after a test removed them."""
    for vid, (sec, g, lh) in FACTS.items():
        make_variant(share(hub, "plate_%s.gcode.3mf" % vid), sec, g, lh)
    make_variant(share(hub, "x.gcode.3mf"), 100, "1.00", "0.2")


def share(hub, name):
    return os.path.join(hub.s.SHARE, name)


# 2: routes
def test_post_queue_with_variants_makes_one_review_job_with_facts_from_the_files(hub):
    job = new(hub)
    assert job["state"] == "pending_approval" and job["file"] == "plate_better.gcode.3mf" and job["name"] == "Clip"
    got = {v["id"]: (v["seconds"], v["grams"], v["layer_height"], v["label"]) for v in job["review"]["variants"]}
    assert got == {"good": (6300, 50.1, 0.24, "Good"), "better": (7440, 75.22, 0.2, "Better"), "best": (9000, 90.5, 0.12, "Best")}
    assert job["review"]["default"] == "better" and job["review"]["comments"] == []
    assert (job["print_seconds"], job["grams"]) == (7440, 75.22)
    assert len(hub.req("GET", "/api/queue", user=ADMIN)[1]["jobs"]) == 1


def test_a_user_with_a_grant_creates_a_review_job_and_it_waits_even_without_approval_rule(hub):
    hub.grant(USER, SERIAL)
    assert new(hub, user=USER)["state"] == "pending_approval"


def test_review_true_with_one_file_makes_a_one_variant_review(hub):
    st, job = hub.req("POST", "/api/queue", {"file": "plate_good.gcode.3mf", "target": SERIAL, "review": True}, user=ADMIN)
    assert st == 200 and job["state"] == "pending_approval" and job["file"] == "plate_good.gcode.3mf"
    assert [v["file"] for v in job["review"]["variants"]] == ["plate_good.gcode.3mf"]


@pytest.mark.parametrize("change,text", [
    ({"variants": [{"id": "x", "file": "missing.gcode.3mf"}], "default": "x"}, "no such"),
    ({"variants": [{"id": "x", "file": "plate_good.gcode.3mf"}, {"id": "x", "file": "plate_best.gcode.3mf"}], "default": "x"}, "differ"),
    ({"default": "nope"}, "default"),
    ({"variants": "plate_good.gcode.3mf"}, "variants")])
def test_bad_variants_are_400_and_leave_nothing(hub, change, text):
    st, err = hub.req("POST", "/api/queue", body(**change), user=ADMIN)
    assert st == 400 and text in err["error"], err
    assert hub.req("GET", "/api/queue", user=ADMIN)[1]["jobs"] == []


def test_an_unsliced_variant_file_is_refused(hub):
    with zipfile.ZipFile(share(hub, "plain.gcode.3mf"), "w") as z:
        z.writestr("x", "y")
    st, err = hub.req("POST", "/api/queue", body(variants=[{"id": "x", "file": "plain.gcode.3mf"}], default="x"), user=ADMIN)
    assert st == 400 and "not sliced" in err["error"]


def test_gcode_of_a_variant(hub):
    job = new(hub)
    url = "/api/queue/%s/gcode" % job["id"]
    assert b"variant 75.22" in hub.req("GET", url, user=ADMIN)[1]
    assert b"variant 50.10" in hub.req("GET", url + "?variant=good", user=ADMIN)[1]
    assert hub.req("GET", url + "?variant=nope", user=ADMIN)[0] == 404
    assert hub.req("GET", url + "?variant=good", user=OTHER)[0] in (403, 404)


def test_comment_routes(hub):
    hub.grant(USER, SERIAL)
    job = new(hub, user=USER)
    url = "/api/queue/%s/comments" % job["id"]
    st, c = hub.req("POST", url, SPOT, user=USER)
    assert st == 200 and (c["author"], c["user_id"], c["text"]) == ("U-USER", USER, "too rough") and len(c["id"]) == 8
    assert hub.req("POST", url, dict(SPOT, text=""), user=USER)[0] == 400
    assert hub.req("POST", url, SPOT, user=OTHER)[0] == 403
    mine = hub.req("POST", url, SPOT, user=ADMIN)[1]
    assert hub.req("DELETE", "%s/%s" % (url, mine["id"]), user=USER)[0] == 403
    assert hub.req("DELETE", "%s/%s" % (url, c["id"]), user=USER)[1] == {"removed": c["id"]}
    assert hub.req("DELETE", "%s/%s" % (url, mine["id"]), user=ADMIN)[0] == 200
    assert hub.req("DELETE", "%s/%s" % (url, "0" * 8), user=ADMIN)[0] == 404
    assert hub.req("GET", "/api/queue/%s" % job["id"], user=USER)[1]["review"]["comments"] == []


def test_approve_with_a_variant_switches_file_facts_and_share(hub):
    job = new(hub)
    hub.req("POST", "/api/queue/%s/comments" % job["id"], SPOT, user=ADMIN)
    st, got = hub.req("POST", "/api/queue/%s/approve" % job["id"], {"variant": "best"}, user=ADMIN)
    assert st == 200 and got["state"] == "queued" and got["file"] == "plate_best.gcode.3mf"
    assert (got["print_seconds"], got["grams"], got["filament_grams"]) == (9000, 90.5, [90.5])
    assert got["review"]["variant"] == "best" and got["review"]["decision"]["state"] == "approved" and got["review"]["decision"]["by"] == "U-ADMIN"
    assert len(got["review"]["comments"]) == 1
    assert os.listdir(hub.s.SHARE) and not os.path.exists(share(hub, "plate_good.gcode.3mf")) and not os.path.exists(share(hub, "plate_better.gcode.3mf"))
    assert os.path.exists(share(hub, "plate_best.gcode.3mf"))
    assert b"variant 90.50" in hub.req("GET", "/api/queue/%s/gcode" % job["id"], user=ADMIN)[1]
    assert hub.req("POST", "/api/queue/%s/approve" % job["id"], {}, user=ADMIN)[0] == 409


def test_approve_without_variant_takes_the_default_and_a_bad_one_is_400(hub):
    job = new(hub)
    assert hub.req("POST", "/api/queue/%s/approve" % job["id"], {"variant": "nope"}, user=ADMIN)[0] == 400
    assert os.path.exists(share(hub, "plate_good.gcode.3mf"))
    assert hub.req("POST", "/api/queue/%s/approve" % job["id"], {}, user=ADMIN)[1]["file"] == "plate_better.gcode.3mf"


def test_request_changes_keeps_the_job_readable_in_the_history_and_removes_files(hub):
    job = new(hub)
    make_variant(share(hub, "x.gcode.3mf"), 100, "1.00", "0.2")
    hub.req("POST", "/api/queue/%s/comments" % job["id"], SPOT, user=ADMIN)
    st, got = hub.req("POST", "/api/queue/%s/reject" % job["id"], {"note": "thinner walls"}, user=ADMIN)
    assert st == 200 and got["state"] == "cancelled" and got["error"] == "changes requested: thinner walls"
    assert not [n for n in os.listdir(hub.s.SHARE) if n.startswith("plate_")]
    snap = hub.req("GET", "/api/queue", user=ADMIN)[1]
    assert [j["id"] for j in snap["history"]] == [job["id"]] and snap["jobs"] == []
    one = hub.req("GET", "/api/queue/%s" % job["id"], user=ADMIN)
    assert one[0] == 200 and one[1]["review"]["decision"]["note"] == "thinner walls" and len(one[1]["review"]["comments"]) == 1
    assert hub.req("GET", "/api/queue/%s" % job["id"], user=OTHER)[0] == 403
    assert hub.req("GET", "/api/queue/%s" % ("0" * 12), user=ADMIN)[0] == 404
    assert hub.req("POST", "/api/queue/%s/reject" % job["id"], {}, user=ADMIN)[0] == 404
    again = new(hub, variants=[{"id": "x", "file": "x.gcode.3mf"}], default="x")
    assert hub.req("POST", "/api/queue/%s/reject" % again["id"], {"note": "x" * 2001}, user=ADMIN)[0] == 400


def test_cancel_removes_all_variant_files_and_retry_is_refused(hub):
    job = new(hub)
    hub.req("POST", "/api/queue/%s/cancel" % job["id"], {}, user=ADMIN)
    assert not [n for n in os.listdir(hub.s.SHARE) if n.startswith("plate_")]
    assert hub.req("POST", "/api/queue/%s/retry" % job["id"], {}, user=ADMIN)[0] == 409


def test_an_approved_review_job_starts_with_the_chosen_file(hub):
    hub.set_print(gcode_state="IDLE")
    job = new(hub)
    hub.req("POST", "/api/queue/%s/approve" % job["id"], {"variant": "good"}, user=ADMIN)
    st, got = hub.req("POST", "/api/printers/%s/start-next" % SERIAL, {"plate_clear": True}, user=ADMIN)
    assert st == 200 and got["state"] == "starting" and got["file"] == "plate_good.gcode.3mf"


# 3: agent tools
def tool(hub, name, data=None, user=None):
    return hub.req("POST", "/api/tools/" + name, data or {}, secret=True, headers={ACT: user} if user else None)


def test_the_tools_add_approve_reject_and_read_a_review(hub):
    st, got = tool(hub, "druckwerk_add_to_queue", {"file": "plate_good.gcode.3mf", "target": SERIAL, "default": "good", "variants": body()["variants"]})
    assert st == 200, got
    job = got["result"]["job"]
    assert job["state"] == "pending_approval" and job["file"] == "plate_good.gcode.3mf"
    hub.req("POST", "/api/queue/%s/comments" % job["id"], SPOT, user=ADMIN)
    st, got = tool(hub, "druckwerk_get_review", {"job_id": job["id"]})
    r = got["result"]
    assert st == 200 and (r["state"], r["name"]) == ("pending_approval", job["name"])
    assert [v["id"] for v in r["review"]["variants"]] == ["good", "better", "best"] and r["review"]["comments"][0]["text"] == "too rough"
    assert r["review"]["decision"] is None
    assert tool(hub, "druckwerk_approve_job", {"job_id": job["id"], "variant": "best"})[1]["result"]["job"]["file"] == "plate_best.gcode.3mf"
    assert tool(hub, "druckwerk_get_review", {"job_id": job["id"]})[1]["result"]["review"]["decision"]["variant"] == "best"
    fresh(hub)
    two = tool(hub, "druckwerk_add_to_queue", {"file": "plate_good.gcode.3mf", "target": SERIAL, "review": True, "variants": body()["variants"]})[1]["result"]["job"]
    assert tool(hub, "druckwerk_reject_job", {"job_id": two["id"], "note": "redo"})[1]["result"]["job"]["error"] == "changes requested: redo"
    again = tool(hub, "druckwerk_get_review", {"job_id": two["id"]})[1]["result"]  # a job in the history
    assert again["state"] == "cancelled" and again["review"]["decision"]["note"] == "redo"


def test_get_review_follows_the_users_rules_and_is_read_only(hub):
    job = new(hub)
    assert tool(hub, "druckwerk_get_review", {"job_id": job["id"]}, user=OTHER)[0] == 403
    assert tool(hub, "druckwerk_get_review", {"job_id": "0" * 12})[0] == 404
    t = {t["name"]: t for t in call("manifest")["llm"]["tools"]}["druckwerk_get_review"]
    assert t["annotations"]["read_only"] is True and t["parameters"]["required"] == ["job_id"]
    plain = hub.queue_job()
    assert tool(hub, "druckwerk_get_review", {"job_id": plain["id"]})[1]["result"]["review"] is None


def test_the_manifest_keeps_the_formats_the_integration_reads(hub):
    tools = {t["name"]: t for t in call("manifest")["llm"]["tools"]}
    props = tools["druckwerk_add_to_queue"]["parameters"]["properties"]
    assert props["review"] == {"type": "boolean", "description": props["review"]["description"]}
    assert props["default"]["type"] == "string"
    v = props["variants"]
    assert v["type"] == "array" and v["items"]["type"] == "object" and v["items"]["required"] == ["id", "file"]
    assert {k: p["type"] for k, p in v["items"]["properties"].items()} == {"id": "string", "label": "string", "file": "string"}
    assert tools["druckwerk_approve_job"]["parameters"]["properties"]["variant"]["type"] == "string"
    assert tools["druckwerk_reject_job"]["parameters"]["properties"]["note"]["type"] == "string"
    by = {a["name"]: a for a in call("manifest")["actions"]}
    assert by["add_to_queue"]["fields"]["variants"]["selector"] == {"object": {}} and "get_review" in by
