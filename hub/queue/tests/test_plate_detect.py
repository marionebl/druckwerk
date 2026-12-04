"""Every print start, by hand too, asks the camera for the build plate first, unless a person set the plate (override)."""
import threading

import pytest

from queue_engine import QueueError

TEXTURED, SMOOTH = "Textured PEI Plate", "High Temp Plate"


class Camera:
    """detect_plate(serial) -> the check. A confident answer stores its plate, as the app's callback does."""

    def __init__(self, registry, lock):
        self.registry, self.calls, self.check, self.free = registry, [], None, []
        self.lock = lock

    def __call__(self, serial):
        self.calls.append(serial)
        got = []  # another thread takes the queue lock only when the caller holds none
        t = threading.Thread(target=lambda: got.append(self.lock.acquire(timeout=1)) or got[0] and self.lock.release())
        t.start()
        t.join()
        self.free.append(got[0])
        if isinstance(self.check, Exception):
            raise self.check
        if self.check.get("plate_confidence") == "high":
            self.registry.set_plate(serial, self.check["plate_type"], manual=False)
        return self.check


def sure(plate):
    return {"result": "empty", "plate_type": plate, "plate_confidence": "high", "plate_reason": "printed name", "reason": "clear"}


UNSURE = {"result": "empty", "plate_type": None, "plate_confidence": "low", "plate_reason": "too dark", "reason": "clear"}


@pytest.fixture
def cam(make):
    make.get_bed = lambda job: TEXTURED
    make.detect_plate = Camera(make.registry, make.lock)
    return make.detect_plate


def sent(fake):
    return [c for c in fake.calls if c[1] == "print_file"]


def test_a_hand_start_of_a_print_detects_first(make, cam, fake):
    cam.check = sure(TEXTURED)
    make.add("a.gcode.3mf", target="S1")
    assert make.start("S1", plate_clear=True)["state"] == "starting"
    assert cam.calls == ["S1"] and make.registry.get("S1")["plate_type"] == TEXTURED


def test_a_confident_other_plate_makes_the_start_refuse_and_sends_nothing(make, cam, fake):
    cam.check = sure(SMOOTH)
    job = make.add("a.gcode.3mf", target="S1")
    with pytest.raises(QueueError, match=r"^This job is sliced for the Textured PEI Plate; the printer has the High Temp Plate\.$"):
        make.start("S1", plate_clear=True)
    assert job["state"] == "queued" and not sent(fake)


def test_an_unsure_detection_keeps_the_stored_plate_and_starts(make, cam):
    cam.check = UNSURE
    make.registry.set_plate("S1", TEXTURED, manual=False)
    make.add("a.gcode.3mf", target="S1")
    assert make.start("S1", plate_clear=True)["state"] == "starting"
    assert cam.calls == ["S1"]


@pytest.mark.parametrize("check", [UNSURE, RuntimeError("camera down")])
def test_no_stored_plate_and_no_answer_refuses_with_the_override_text(make, cam, fake, check):
    cam.check = check
    job = make.add("a.gcode.3mf", target="S1")
    reason = "too dark" if isinstance(check, dict) else "camera down"
    with pytest.raises(QueueError) as e:
        make.start("S1", plate_clear=True)
    assert str(e.value) == "The camera could not tell the build plate (%s). Choose the plate to override." % reason
    assert job["state"] == "queued" and not sent(fake)


def test_an_error_with_a_stored_plate_goes_on(make, cam):
    cam.check = RuntimeError("model down")
    make.registry.set_plate("S1", TEXTURED, manual=False)
    make.add("a.gcode.3mf", target="S1")
    assert make.start("S1", plate_clear=True)["state"] == "starting"


def test_an_override_skips_the_detection(make, cam):
    cam.check = sure(SMOOTH)
    make.registry.set_plate("S1", TEXTURED)  # set by a person
    make.add("a.gcode.3mf", target="S1")
    assert make.start("S1", plate_clear=True)["state"] == "starting"
    assert cam.calls == []


def test_a_plate_in_the_start_is_an_override_and_skips_the_detection(make, cam):
    cam.check = sure(SMOOTH)
    make.add("a.gcode.3mf", target="S1")
    assert make.start("S1", plate_clear=True, plate=TEXTURED)["state"] == "starting"
    assert cam.calls == [] and make.registry.get("S1")["plate_manual"] is True


def test_a_drying_job_never_detects(make, cam, fake):
    cam.check = sure(SMOOTH)
    make.dry = type("D", (), {"start": lambda self, serial, d: None})()
    make.add_dry("S1", 0, 55, 4)
    assert make.start("S1", confirmed=True)["state"] == "drying"
    assert cam.calls == []


def test_the_detection_runs_outside_the_queue_lock(make, cam):
    cam.check = sure(TEXTURED)
    make.add("a.gcode.3mf", target="S1")
    make.start("S1", plate_clear=True)
    assert cam.free == [True]


def test_start_without_detection_when_the_caller_already_checked(make, cam):
    cam.check = sure(SMOOTH)
    make.registry.set_plate("S1", TEXTURED, manual=False)
    make.add("a.gcode.3mf", target="S1")
    assert make.start("S1", plate_clear=True, detect=False)["state"] == "starting"
    assert cam.calls == []
