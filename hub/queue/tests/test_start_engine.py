"""Start safety in the engine: an unsure send fails the job, a refusal keeps it; a start reads a fresh status; force-cancel."""
import pytest

from queue_engine import QueueError

F = "a.gcode.3mf"
LOST = "send timed out; check the printer before you retry"


class Unsure(Exception):
    unsure = True  # as the sender marks a send whose file may have reached the printer


def test_an_unsure_send_fails_the_job_and_sends_nothing_twice(make, fake):
    fake.fail[("druckwerk", "print_file")] = "timed out"
    make.send_print = lambda data: (_ for _ in ()).throw(Unsure("timed out"))
    make.add(F, target="S1")
    with pytest.raises(QueueError, match="send timed out"):
        make.start("S1", plate_clear=True)
    assert make.jobs == []
    (job,) = make.history
    assert (job["state"], job["error"]) == ("failed", LOST)
    with pytest.raises(QueueError):
        make.start("S1", plate_clear=True)


def test_a_refused_send_keeps_the_job_first(make, fake):
    fake.fail[("druckwerk", "print_file")] = "model mismatch"
    make.add(F, target="S1")
    with pytest.raises(QueueError, match="model mismatch"):
        make.start("S1", plate_clear=True)
    assert [j["state"] for j in make.jobs] == ["queued"] and make.history == []


def test_a_start_reads_the_status_through_the_fresh_reader(make, fake):
    seen = []

    def fresh(eid):
        seen.append(eid)
        return None  # older than the start limit
    make.get_start_state = fresh
    make.add(F, target="S1")
    with pytest.raises(QueueError, match="older than 60 s"):
        make.start("S1", plate_clear=True)
    assert seen == ["sensor.one_print_status"] and not [c for c in fake.calls if c[0] == "druckwerk"]


def test_force_cancel_ends_a_printing_job_as_failed(make, fake):
    job = make.add(F, target="S1")
    make.start("S1", plate_clear=True)
    job["state"] = "printing"
    with pytest.raises(QueueError, match="cannot stop a print"):
        make.cancel(job["id"])  # no stop_print: a plain cancel does not pretend
    done = make.cancel(job["id"], force=True)
    assert (done["state"], done["error"]) == ("failed", "removed by admin")
    assert make.jobs == [] and make.history[-1]["id"] == job["id"]


def test_force_cancel_does_not_touch_a_job_that_is_drying(make):
    make.dry = object()
    job = make.add_dry("S1", 0, 55, 4)
    job["state"], job["printer"] = "drying", "S1"
    with pytest.raises(QueueError, match="stop it first"):
        make.cancel(job["id"], force=True)


@pytest.mark.parametrize("state", ["starting", "printing"])
def test_cancel_of_a_started_job_stops_the_print_on_the_printer(make, state):
    stopped = []
    make.stop_print = stopped.append
    job = make.add(F, target="S1")
    make.start("S1", plate_clear=True)
    job["state"] = state
    done = make.cancel(job["id"])
    assert stopped == ["S1"]
    assert (done["state"], done["error"]) == ("cancelled", "stopped on the printer")
    assert make.jobs == [] and make.history[-1]["id"] == job["id"]


def test_a_refused_stop_keeps_the_started_job(make):
    def refuse(serial):
        raise RuntimeError("daemon not reachable")
    make.stop_print = refuse
    job = make.add(F, target="S1")
    make.start("S1", plate_clear=True)
    with pytest.raises(QueueError, match="could not stop the print on the printer: daemon not reachable"):
        make.cancel(job["id"])
    assert [j["state"] for j in make.jobs] == ["starting"] and make.history == []


def _cancel_during_send(make, send):
    """Starts a job whose send runs send(job) after a cancel arrives mid-upload."""
    stopped = []
    make.stop_print = stopped.append
    job = make.add(F, target="S1")

    def upload(data):
        assert make.cancel(job["id"])["state"] == "sending"  # accepted at once; the upload is still running
        return send(job)
    make.send_print = upload
    return job, stopped


def test_cancel_while_the_file_is_sent_stops_the_print_once_it_arrives(make):
    job, stopped = _cancel_during_send(make, lambda job: None)
    with pytest.raises(QueueError, match="cancelled while the file was sent"):
        make.start("S1", plate_clear=True)
    assert stopped == ["S1"]
    assert (job["state"], job["error"]) == ("cancelled", "stopped on the printer")
    assert make.jobs == [] and make.history[-1]["id"] == job["id"]


def test_cancel_while_the_file_is_sent_ends_a_refused_send_as_cancelled(make):
    def refuse(job):
        raise RuntimeError("upload cancelled")
    job, stopped = _cancel_during_send(make, refuse)
    with pytest.raises(QueueError, match="cancelled while the file was sent"):
        make.start("S1", plate_clear=True)
    assert stopped == [] and (job["state"], job["error"]) == ("cancelled", "cancelled during the upload")
    assert make.jobs == []


def test_cancel_while_the_file_is_sent_stops_an_unsure_send(make):
    def lost(job):
        raise Unsure("timed out")
    job, stopped = _cancel_during_send(make, lost)
    with pytest.raises(QueueError, match="cancelled while the file was sent"):
        make.start("S1", plate_clear=True)
    assert stopped == ["S1"] and (job["state"], job["error"]) == ("cancelled", "stopped on the printer")


def test_a_refused_stop_after_the_upload_keeps_the_job_starting(make):
    job, _ = _cancel_during_send(make, lambda job: None)

    def refuse(serial):
        raise RuntimeError("daemon not reachable")
    make.stop_print = refuse
    with pytest.raises(QueueError, match="could not stop the print on the printer: daemon not reachable"):
        make.start("S1", plate_clear=True)
    assert [j["state"] for j in make.jobs] == ["starting"] and not make.jobs[0].get("cancel_requested")
    assert "daemon not reachable" in make.jobs[0]["error"]
