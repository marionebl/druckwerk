"""A print starts only when the build plate it is sliced for is the plate in the printer."""
import pytest

from queue_engine import QueueError

TEXTURED, SMOOTH = "Textured PEI Plate", "High Temp Plate"


def job_for(make, bed, installed):
    make.get_bed = lambda job: bed
    if installed:
        make.registry.set_plate("S1", installed)
    return make.add("a.gcode.3mf", target="S1")


def test_start_is_refused_for_another_plate(make, fake):
    job = job_for(make, TEXTURED, SMOOTH)
    with pytest.raises(QueueError, match=r"^This job is sliced for the Textured PEI Plate; the printer has the High Temp Plate\.$"):
        make.start("S1", plate_clear=True)
    assert job["state"] == "queued" and not [c for c in fake.calls if c[1] == "print_file"]


def test_start_is_refused_when_the_printer_plate_is_not_set(make, fake):
    job = job_for(make, TEXTURED, None)
    with pytest.raises(QueueError, match=r"^Set the build plate of this printer first: this job is sliced for the Textured PEI Plate\.$"):
        make.start("S1", plate_clear=True)
    assert job["state"] == "queued" and not [c for c in fake.calls if c[1] == "print_file"]


def test_start_with_a_plate_saves_it_and_goes_on(make):
    job = job_for(make, TEXTURED, None)
    assert make.start("S1", plate_clear=True, plate=TEXTURED)["id"] == job["id"]
    assert make.registry.get("S1")["plate_type"] == TEXTURED


def test_start_with_the_wrong_plate_saves_it_and_still_refuses(make):
    job_for(make, TEXTURED, TEXTURED)
    with pytest.raises(QueueError, match="the printer has the High Temp Plate"):
        make.start("S1", plate_clear=True, plate=SMOOTH)
    assert make.registry.get("S1")["plate_type"] == SMOOTH


def test_start_with_an_unknown_plate_name_is_a_bad_request(make):
    job_for(make, None, None)
    with pytest.raises(ValueError):
        make.start("S1", plate_clear=True, plate="Gold Plate")
    assert make.registry.get("S1")["plate_type"] == ""


def test_start_keeps_the_other_printer_fields(make):
    job_for(make, None, None)
    make.start("S1", plate_clear=True, plate=SMOOTH)
    p = make.registry.get("S1")
    assert (p["name"], p["model"], p["prefix"], p["pause_entities"]) == ("One", "H2S", "one", ["automation.snap"])


@pytest.mark.parametrize("installed", [None, SMOOTH])
def test_a_job_with_an_unknown_plate_does_not_block(make, installed):
    job = job_for(make, None, installed)
    assert make.start("S1", plate_clear=True)["id"] == job["id"]


def test_the_snapshot_gives_each_waiting_job_its_plate(make):
    job_for(make, TEXTURED, None)
    assert make.snapshot()["jobs"][0]["bed"] == TEXTURED
