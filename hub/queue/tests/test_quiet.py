"""Quiet jobs: the silent speed level goes out once, after the start G-code has run."""
from queue_engine import Queue
from queue_registry import Registry

F = "a.gcode.3mf"


def speed_calls(fake):
    return [c for c in fake.calls if c[0] == "speed"]


def start(make, **opts):
    job = make.add(F, target="S1", options=opts)
    make.start("S1", plate_clear=True)
    return job


def running(fake, stage="printing", progress="3"):
    fake.states.update({"sensor.one_print_status": "running", "sensor.one_current_stage": stage,
                        "sensor.one_active_tray": "1", "sensor.one_print_progress": progress})


def test_quiet_job_gets_one_silent_call_once_printing(make, fake):
    job = start(make, quiet=True)
    fake.states.update({"sensor.one_current_stage": "heatbed_preheating", "sensor.one_active_tray": "none"})
    make.tick("S1")
    assert job["state"] == "starting" and speed_calls(fake) == []
    make.observe("S1", "changing_filament")
    fake.states.update({"sensor.one_active_tray": "1", "sensor.one_current_stage": "auto_bed_leveling"})
    make.tick("S1")
    assert job["state"] == "printing" and speed_calls(fake) == []  # start G-code still running
    running(fake)
    make.tick("S1")
    make.tick("S1")
    assert speed_calls(fake) == [("speed", "S1", "silent")]


def test_quiet_flag_is_not_sent_with_the_file(make, fake):
    start(make, quiet=True)
    data = [c for c in fake.calls if c[1] == "print_file"][0][2]
    assert "quiet" not in data


def test_normal_job_gets_no_call(make, fake):
    start(make)
    running(fake)
    make.tick("S1")
    make.tick("S1")
    assert speed_calls(fake) == []


def test_failed_call_is_retried_next_tick(make, fake):
    job = start(make, quiet=True)
    running(fake)
    fake.fail["speed"] = True
    make.tick("S1")
    make.tick("S1")
    assert job["state"] == "printing" and len(speed_calls(fake)) == 2
    del fake.fail["speed"]
    make.tick("S1")
    make.tick("S1")
    assert len(speed_calls(fake)) == 3


def test_gives_up_after_a_few_failures(make, fake):
    start(make, quiet=True)
    running(fake)
    fake.fail["speed"] = True
    for _ in range(10):
        make.tick("S1")
    assert len(speed_calls(fake)) == 3


def test_flag_survives_a_restart(make, fake, tmp_path):
    start(make, quiet=True)
    running(fake)
    make.tick("S1")
    assert len(speed_calls(fake)) == 1
    again = Queue(Registry(str(tmp_path)), str(tmp_path), fake.get_state, fake.call_service,
                  lambda s: [], clock=lambda: fake.now, send_print=fake.send_print)
    again.set_speed = fake.set_speed
    assert again.jobs[0]["state"] == "printing"
    again.tick("S1")
    assert len(speed_calls(fake)) == 1


def test_old_jobs_without_the_option_are_not_quiet(make, fake):
    job = start(make)
    del job["options"]["quiet"]
    running(fake)
    make.tick("S1")
    assert speed_calls(fake) == []
