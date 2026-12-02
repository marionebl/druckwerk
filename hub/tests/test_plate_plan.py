"""Plate planning: where a queued print sits beside parts of earlier prints, and what is on each plate."""
import os
import re
import sys
import time
import zipfile

import pytest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import plate_layout as pl  # noqa: E402
import plate_plan  # noqa: E402
from queue_engine import Queue, QueueError  # noqa: E402
from queue_registry import Registry  # noqa: E402
from test_plate_layout import FIXTURE, make_3mf  # noqa: E402

BIG, SMALL = "big.gcode.3mf", "small.gcode.3mf"
S = "S1"


def scaled(text, f):
    """The fixture's job at a fraction of its size (body and bed leveling area, about its centre): small enough to share a plate."""
    lines = text.split("\n")
    s, e = pl._sections(lines)

    def pos(m, c):
        return "%s%.3f" % (m.group(1), c + (float(m.group(2)) - c) * f)
    for i, line in enumerate(lines):
        if (s <= i < e and line[:3] in ("G1 ", "G0 ", "G2 ", "G3 ")) or line.strip().startswith("G29 A"):
            line = re.sub(r"(X)(-?[\d.]+)", lambda m: pos(m, 170), line)
            line = re.sub(r"(Y)(-?[\d.]+)", lambda m: pos(m, 160), line)
            lines[i] = re.sub(r"([IJ])(-?[\d.]+)", lambda m: "%s%.3f" % (m.group(1), float(m.group(2)) * f), line)
    return "\n".join(lines)


@pytest.fixture(scope="module")
def share_files(tmp_path_factory):
    d = tmp_path_factory.mktemp("share-src")
    text = open(FIXTURE).read()
    make_3mf(str(d / BIG), text)
    make_3mf(str(d / SMALL), scaled(text, 0.7))
    return str(d)


class Env:
    def __init__(self, tmp_path, share_files):
        self.share = str(tmp_path / "share")
        os.makedirs(self.share)
        self.now = 1000.0
        self.sent = []
        self.refuse = None
        for n in (BIG, SMALL):
            with open(os.path.join(share_files, n), "rb") as f, open(os.path.join(self.share, n), "wb") as g:
                g.write(f.read())
        reg = Registry(str(tmp_path))
        reg.put(S, name="One", model="H2S", account="a", prefix="one")
        reg.put("S2", name="Two", model="H2S", account="a", prefix="two")
        self.states = {"sensor.one_print_status": "idle", "sensor.two_print_status": "idle"}
        self.plan = plate_plan.PlatePlan(str(tmp_path), self.share, lambda: self.now)
        self.q = Queue(reg, str(tmp_path), self.states.get, lambda *a: None, clock=lambda: self.now, send_print=self.send, planner=self.plan)

    def send(self, data):
        if self.refuse:
            raise RuntimeError(self.refuse)
        self.sent.append(data)

    def add(self, file, target=S, name=None):
        return self.q.add(file, target=target, name=name or file.split(".")[0])

    def measured(self, *files):
        """Waits for the layout worker."""
        end = time.time() + 30
        for f in files:
            while self.plan.layout_of(f)[0] == "measuring":
                assert time.time() < end, "the layout of %s was not measured" % f
                time.sleep(0.02)

    def placements(self):
        self.measured(*{j["file"] for j in self.q.jobs})
        return [(j["name"], j["placement"]) for j in self.q.snapshot()["jobs"]]

    def statuses(self):
        return [p["status"] for _n, p in self.placements()]

    def finish(self, job, state="done"):
        with self.q.lock:
            self.q._finish(job, state)


@pytest.fixture
def env(tmp_path, share_files):
    return Env(tmp_path, share_files)


def empty_plate(env):
    env.plan.set_state(S, "empty", "test")


# ---------------------------------------------------------------- plan

def test_an_unknown_plate_puts_the_first_job_behind_a_clear_the_plate_row(env):
    env.add(SMALL)
    env.add(SMALL)
    assert env.statuses() == ["clear_first", "ready"]
    first, second = (p for _n, p in env.placements())
    assert first["leftovers"] == [] and second["leftovers"][0]["name"] == "small"
    assert first["clearance"] == 81.0 and first["bed"] == [[0, 0], [340, 0], [340, 320], [0, 320]]


def clear_first_names(env):
    return [n for n, p in env.placements() if p["status"] == "clear_first"]


def test_small_jobs_share_the_plate_until_it_is_full(env):
    empty_plate(env)
    for k in range(5):
        env.add(SMALL, name="s%d" % k)
    assert env.statuses() == ["ready"] * 4 + ["clear_first"]
    plans = [p for _n, p in env.placements()]
    assert plans[0]["leftovers"] == []
    assert {x["name"] for x in plans[2]["leftovers"]} == {"s0", "s1"}
    assert len({(p["dx"], p["dy"]) for p in plans[:4]}) == 4  # four different spots
    assert plans[4]["leftovers"] == []  # the plate is cleared before it
    for lo in plans[1]["leftovers"]:
        assert lo["job_id"] and lo["hull"] and lo["z"] > 0


def test_reordering_the_queue_plans_again(env):
    empty_plate(env)
    big = env.add(BIG, name="big")
    for k in range(4):
        env.add(SMALL, name="s%d" % k)
    assert clear_first_names(env) == ["s3"]
    env.q.reorder(big["id"], 4)
    assert clear_first_names(env) == ["big"]


def test_a_busy_jobs_objects_count_for_the_next_job(env):
    empty_plate(env)
    env.add(SMALL, name="s1")
    env.add(SMALL, name="s2")
    env.measured(SMALL)
    busy = env.q.start(S, plate_clear=True)
    assert busy["placement"]["status"] == "ready" and busy["placement"]["objects"]
    (_, busy_view), (_, nxt) = env.placements()
    assert busy_view["leftovers"] == [] and busy_view["status"] == "ready"  # frozen at its start
    assert nxt["status"] == "ready" and {x["name"] for x in nxt["leftovers"]} == {"s1"}


def test_a_job_that_is_still_measured_blocks_those_behind_it(env, monkeypatch):
    empty_plate(env)
    monkeypatch.setattr(env.plan, "_work", lambda: None)  # the worker never answers
    env.add(SMALL)
    env.add(BIG)
    jobs = env.q.snapshot()["jobs"]
    assert [j["placement"]["status"] for j in jobs] == ["measuring", "measuring"]
    assert jobs[0]["placement"]["leftovers"] == [] and jobs[0]["placement"]["clearance"] == 81.0


def test_a_waiting_job_for_any_printer_is_ready_only_on_an_empty_plate(env):
    env.q.add(SMALL, target="any", model="H2S")
    env.measured(SMALL)
    assert env.q.snapshot()["jobs"][0]["placement"]["status"] == "clear_first"
    empty_plate(env)
    assert env.q.snapshot()["jobs"][0]["placement"]["status"] == "ready"


def test_the_layout_is_cached_on_disk_by_name_size_and_time(env, tmp_path):
    env.add(SMALL)
    env.measured(SMALL)
    again = plate_plan.PlatePlan(str(tmp_path), env.share)
    assert again.layout_of(SMALL)[0] == "ready"  # no worker needed: read from disk
    assert "low_travels" not in again.layout_of(SMALL)[1]["fixed"]
    os.utime(os.path.join(env.share, SMALL), (1, 1))  # another file under the same name
    assert again.layout_of(SMALL)[0] == "measuring"


# ---------------------------------------------------------------- start

def start(env, plate_clear=True):
    env.measured(*{j["file"] for j in env.q.jobs})
    return env.q.start(S, plate_clear=plate_clear)


def test_a_start_beside_a_leftover_sends_the_shifted_file_and_freezes_the_placement(env):
    empty_plate(env)
    env.add(SMALL, name="s1")
    second = env.add(SMALL, name="s2")
    env.add(SMALL, name="s3")  # a job behind makes the corner spots worth taking
    first = start(env)
    env.finish(first)
    assert env.plan.plate(S)["state"] == "parts"
    job = start(env)
    assert job["id"] == second["id"]
    name = "small.dw-%s.gcode.3mf" % job["id"]
    assert env.sent[-1]["file"] == name and os.path.exists(os.path.join(env.share, name))
    p = job["placement"]
    assert p["status"] == "ready" and (p["dx"], p["dy"]) != (0, 0) and p["leftovers"][0]["name"] == "s1"
    with zipfile.ZipFile(os.path.join(env.share, name)) as z:
        text = z.read("Metadata/plate_1.gcode").decode()
    assert pl.verify(text, p["leftovers"], p["clearance"]) == []
    env.finish(job)  # done
    assert not os.path.exists(os.path.join(env.share, name))
    assert os.path.exists(os.path.join(env.share, SMALL))  # the original stays until it is settled
    assert env.q.history[-1]["placement"]["leftovers"][0]["name"] == "s1"


def test_a_failed_verification_refuses_the_start_with_the_problem(env, monkeypatch):
    empty_plate(env)
    env.add(SMALL)
    env.add(SMALL)
    env.finish(start(env))
    monkeypatch.setattr(pl, "verify", lambda text, leftovers, clearance: ["line 7: travel 3.0 mm from a leftover"])
    with pytest.raises(QueueError, match="line 7: travel 3.0 mm from a leftover"):
        start(env)
    (job,) = env.q.jobs
    assert job["state"] == "queued" and "placement" not in job
    assert not [n for n in os.listdir(env.share) if ".dw-" in n]
    assert len(env.sent) == 1  # only the first job went out


def test_a_start_that_needs_the_plate_cleared_clears_the_state(env):
    env.add(BIG)
    job = start(env)
    assert env.plan.plate(S)["state"] == "empty"
    assert env.sent[-1]["file"] == BIG and job["placement"]["leftovers"] == []


def test_a_start_with_parts_on_the_plate_waits_for_the_measuring(env, monkeypatch):
    env.plan.set_state(S, "parts", "test", [{"job_id": "x", "name": "x", "hull": [[10, 10], [20, 10], [20, 20]], "z": 5}])
    monkeypatch.setattr(env.plan, "_work", lambda: None)
    env.add(SMALL)
    with pytest.raises(QueueError, match="still measuring"):
        env.q.start(S, plate_clear=True)
    assert env.q.jobs[0]["state"] == "queued" and env.sent == []


def test_a_refused_send_removes_the_shifted_file_and_the_placement(env):
    empty_plate(env)
    env.add(SMALL)
    env.add(SMALL)
    env.finish(start(env))
    env.refuse = "printer says no"
    with pytest.raises(QueueError, match="printer says no"):
        start(env)
    assert "placement" not in env.q.jobs[0]


# ---------------------------------------------------------------- plate state

def test_a_finished_print_leaves_its_objects_on_the_plate(env):
    empty_plate(env)
    env.add(SMALL, name="s1")
    job = start(env)
    env.finish(job)
    plate = env.plan.plate(S)
    assert plate["state"] == "parts" and {x["name"] for x in plate["parts"]} == {"s1"} and plate["parts"][0]["z"] > 0
    assert plate["since"] == env.now


@pytest.mark.parametrize("state", ["failed", "cancelled"])
def test_a_stopped_print_makes_the_plate_unknown(env, state):
    empty_plate(env)
    env.add(SMALL, name="s1")
    job = start(env)
    job["state"] = "printing"
    env.finish(job, state)
    plate = env.plan.plate(S)
    assert plate["state"] == "unknown" and plate["why"] == "the print of s1 stopped; parts may be left"


def test_a_job_cancelled_before_it_started_leaves_the_plate_alone(env):
    empty_plate(env)
    job = env.add(SMALL)
    env.q.cancel(job["id"])
    assert env.plan.plate(S)["state"] == "empty"


def test_the_plate_state_survives_a_restart(env, tmp_path):
    env.plan.set_state(S, "parts", "kept", [{"job_id": "x", "name": "x", "hull": [[1, 1], [2, 2], [3, 1]], "z": 3}])
    again = plate_plan.PlatePlan(str(tmp_path), env.share)
    assert again.plate(S)["state"] == "parts" and again.plate(S)["why"] == "kept"
    assert again.plate("other")["state"] == "unknown"
