"""Plate review in the queue engine: variants on one job, comments, approve a variant, request changes."""
import pytest

from queue_access import Access, Caller, Forbidden, Grants
from queue_engine import NotFound, QueueError

USERS = {"ha": {"name": "ha", "is_admin": True}, "u1": {"name": "u1", "is_admin": False}, "u2": {"name": "u2", "is_admin": False}}
VARIANTS = [{"id": "good", "label": "Good", "file": "p_good.gcode.3mf", "seconds": 6300, "grams": 73.7, "layer_height": 0.24},
            {"id": "better", "label": "Better", "file": "p_better.gcode.3mf", "seconds": 7440, "grams": 75.2, "layer_height": 0.2},
            {"id": "best", "label": "Best", "file": "p_best.gcode.3mf", "seconds": 9000, "grams": 76.0, "layer_height": 0.12}]
SPOT = {"variant": "better", "layer": 12, "z": 2.4, "x": 120.5, "y": 88.0, "rect": None, "object": "clip", "feature": "Outer wall",
        "label": "Better, layer 12, clip, Outer wall", "text": "too rough here"}


@pytest.fixture
def q(make):
    make.dropped, make.adopted = [], []
    make.on_drop_file = make.dropped.append
    make.on_adopt = lambda job: make.adopted.append(job["file"])
    return make


def review(q, **kw):
    return q.add("p_better.gcode.3mf", target="S1", review={"variants": [dict(v) for v in VARIANTS], "default": "better"}, **kw)


def test_a_review_job_waits_for_approval_on_the_default_file(q):
    job = review(q)
    assert job["state"] == "pending_approval" and job["file"] == "p_better.gcode.3mf"
    r = job["review"]
    assert [v["id"] for v in r["variants"]] == ["good", "better", "best"]
    assert (r["default"], r["variant"], r["comments"], r["decision"]) == ("better", None, [], None)
    assert "review" not in q.add("x.gcode.3mf", target="S1")


@pytest.mark.parametrize("variants,default", [
    ([], "a"), ([{"id": "A!", "file": "a.gcode.3mf"}], "A!"), ([{"id": "a", "file": "a.txt"}], "a"),
    ([{"id": "a", "file": "a.gcode.3mf"}, {"id": "a", "file": "b.gcode.3mf"}], "a"),
    ([{"id": "a", "file": "a.gcode.3mf"}], "zz"), ([{"id": "a", "file": "../a.gcode.3mf"}], "a"),
    ([{"id": c, "file": c + ".gcode.3mf"} for c in "abcd"], "a")])
def test_bad_variants_are_refused(q, variants, default):
    with pytest.raises(ValueError):
        q.add("a.gcode.3mf", target="S1", review={"variants": variants, "default": default})
    assert q.jobs == []


def test_approve_a_variant_switches_the_file_and_removes_the_others(q):
    job = review(q)
    q.approve(job["id"], variant="best", by="Ada")
    assert job["state"] == "queued" and job["file"] == "p_best.gcode.3mf"
    assert job["review"]["variant"] == "best"
    d = job["review"]["decision"]
    assert (d["state"], d["variant"], d["note"], d["by"], d["at"]) == ("approved", "best", "", "Ada", 1000)
    assert sorted(q.dropped) == ["p_better.gcode.3mf", "p_good.gcode.3mf"]
    assert q.adopted == ["p_best.gcode.3mf"]  # the slice facts are read again from the chosen file


def test_approve_without_variant_takes_the_default_and_a_wrong_one_changes_nothing(q):
    job = review(q)
    with pytest.raises(ValueError, match="variant"):
        q.approve(job["id"], variant="nope")
    assert job["state"] == "pending_approval" and q.dropped == []
    q.approve(job["id"])
    assert job["file"] == "p_better.gcode.3mf" and job["review"]["variant"] == "better"


def test_a_file_that_cannot_be_read_keeps_the_job_waiting(q):
    def broken(job):
        raise OSError("gone")
    q.on_adopt = broken
    job = review(q)
    with pytest.raises(QueueError, match="p_good"):
        q.approve(job["id"], variant="good")
    assert job["state"] == "pending_approval" and job["file"] == "p_better.gcode.3mf" and q.dropped == []


def test_variant_is_refused_for_a_job_without_review(q):
    job = q.add("x.gcode.3mf", target="S1", pending=True)
    with pytest.raises(ValueError, match="variant"):
        q.approve(job["id"], variant="good")


def test_request_changes_cancels_with_decision_and_note(q):
    job = review(q)
    q.reject(job["id"], note="walls too thin", by="Ada")
    assert (job["state"], job["error"]) == ("cancelled", "changes requested: walls too thin")
    assert job["review"]["decision"] == {"state": "changes_requested", "variant": None, "note": "walls too thin", "by": "Ada", "at": 1000}
    assert sorted(q.dropped) == ["p_best.gcode.3mf", "p_better.gcode.3mf", "p_good.gcode.3mf"]
    assert q.find_any(job["id"]) is job and job in q.history
    other = review(q)
    q.reject(other["id"])
    assert other["error"] == "changes requested" and other["review"]["decision"]["note"] == ""
    with pytest.raises(ValueError):
        q.reject(review(q)["id"], note="x" * 2001)


def test_reject_without_review_keeps_today_text(q):
    job = q.add("x.gcode.3mf", target="S1", pending=True)
    q.reject(job["id"])
    assert job["error"] == "rejected" and "review" not in job


def test_cancel_removes_all_variant_files_but_not_after_approval(q):
    job = review(q)
    q.cancel(job["id"])
    assert len(q.dropped) == 3 and job["state"] == "cancelled"
    q.dropped.clear()
    approved = review(q)
    q.approve(approved["id"], variant="good")
    q.dropped.clear()
    q.cancel(approved["id"])
    assert q.dropped == []  # the chosen file stays until the job leaves the history, like any cancelled job


def test_comments_are_added_and_deleted(q):
    job = review(q)
    c = q.add_comment(job["id"], dict(SPOT, junk=1), "Ben", "u1")
    assert len(c["id"]) == 8 and c["at"] == 1000 and (c["author"], c["user_id"]) == ("Ben", "u1")
    assert {k: c[k] for k in SPOT} == SPOT and "junk" not in c
    assert job["review"]["comments"] == [c]
    area = q.add_comment(job["id"], dict(SPOT, rect=[1, 2, 3.5, 4]), "", "")
    assert area["rect"] == [1, 2, 3.5, 4] and area["user_id"] is None and area["author"] == "Someone"
    q.delete_comment(job["id"], c["id"])
    assert job["review"]["comments"] == [area]
    with pytest.raises(NotFound):
        q.delete_comment(job["id"], c["id"])


@pytest.mark.parametrize("change", [
    {"text": ""}, {"text": "x" * 2001}, {"text": 5}, {"variant": "nope"}, {"layer": "a"}, {"layer": True}, {"z": None}, {"x": "1"},
    {"rect": [1, 2, 3]}, {"rect": "abc"}, {"label": "x" * 201}, {"object": 4}])
def test_bad_comments_are_refused(q, change):
    job = review(q)
    with pytest.raises(ValueError):
        q.add_comment(job["id"], dict(SPOT, **change), "Ben", "u1")
    assert job["review"]["comments"] == []


def test_comments_only_while_waiting_and_only_on_review_jobs(q):
    job = review(q)
    plain = q.add("x.gcode.3mf", target="S1", pending=True)
    with pytest.raises(QueueError, match="review"):
        q.add_comment(plain["id"], SPOT, "Ben", "u1")
    c = q.add_comment(job["id"], SPOT, "Ben", "u1")
    q.approve(job["id"])
    with pytest.raises(QueueError, match="waiting"):
        q.add_comment(job["id"], SPOT, "Ben", "u1")
    with pytest.raises(QueueError, match="waiting"):
        q.delete_comment(job["id"], c["id"])


def test_a_finished_review_job_is_found_by_id_with_its_comments(q):
    job = review(q)
    q.add_comment(job["id"], SPOT, "Ben", "u1")
    q.reject(job["id"], note="n")
    got = q.find_any(job["id"])
    assert got["review"]["comments"][0]["text"] == "too rough here"
    with pytest.raises(NotFound):
        q.find_any("0" * 12)


# -- permissions
@pytest.fixture
def acc(q, fake, tmp_path):
    grants = Grants(q.registry, str(tmp_path), fake.get_state, lambda: fake.now)
    access = Access(q.registry, grants, USERS.get)
    q.job_allowed = access.job_allowed
    access.as_ = lambda uid: access.bind(q, Caller(uid, uid, uid.upper()))
    access.grants_ = grants
    return access


def test_a_review_job_waits_for_approval_even_with_an_admin_adding_it(q, acc):
    job = acc.as_("ha").add("p_better.gcode.3mf", target="S1", review={"variants": [dict(v) for v in VARIANTS], "default": "better"})
    assert job["state"] == "pending_approval"


def make_job(q, acc, owner="u1"):
    acc.grants_.add(owner, "S1")
    return acc.as_(owner).add("p_better.gcode.3mf", target="S1", review={"variants": [dict(v) for v in VARIANTS], "default": "better"})


def test_comment_permissions(q, acc):
    job = make_job(q, acc)
    acc.grants_.add("u2", "S1")
    with pytest.raises(Forbidden):
        acc.as_("u2").add_comment(job["id"], SPOT)  # a user with a grant, but not the owner
    mine = acc.as_("u1").add_comment(job["id"], SPOT)
    assert (mine["author"], mine["user_id"]) == ("U1", "u1")
    theirs = acc.as_("ha").add_comment(job["id"], SPOT)
    assert theirs["author"] == "HA"
    with pytest.raises(Forbidden):
        acc.as_("u1").delete_comment(job["id"], theirs["id"])
    with pytest.raises(Forbidden):
        acc.as_("u2").delete_comment(job["id"], mine["id"])
    acc.as_("u1").delete_comment(job["id"], mine["id"])
    acc.as_("ha").delete_comment(job["id"], theirs["id"])
    assert job["review"]["comments"] == []


def test_a_stranger_cannot_comment_or_read_the_job(q, acc):
    job = make_job(q, acc)
    with pytest.raises(Forbidden):
        acc.as_("u2").add_comment(job["id"], SPOT)
    with pytest.raises(Forbidden):
        acc.as_("u2").get_job(job["id"])
    assert acc.as_("u1").get_job(job["id"])["id"] == job["id"]


def test_only_an_admin_approves_or_requests_changes_and_the_decider_is_named(q, acc):
    job = make_job(q, acc)
    with pytest.raises(Forbidden):
        acc.as_("u1").approve(job["id"], variant="good")
    with pytest.raises(Forbidden):
        acc.as_("u1").reject(job["id"], note="x")
    acc.as_("ha").approve(job["id"], variant="good")
    assert job["review"]["decision"]["by"] == "HA"


def test_history_lookup_follows_the_visibility_rule(q, acc):
    job = make_job(q, acc)
    acc.as_("ha").reject(job["id"], note="n")
    assert acc.as_("u1").get_job(job["id"])["review"]["decision"]["state"] == "changes_requested"
    with pytest.raises(Forbidden):
        acc.as_("u2").get_job(job["id"])
