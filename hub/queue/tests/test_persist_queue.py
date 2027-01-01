"""A tick rewrites queue.json only when a job changed."""


def test_a_tick_writes_only_when_the_job_changed(make, fake, tmp_path):
    make.add("a.gcode.3mf", target="S1")
    make.jobs[0].update(state="printing", printer="S1", started_at=fake.now)
    fake.states["sensor.one_print_status"] = "running"
    make.tick("S1")
    written = lambda: (tmp_path / "queue.json").stat().st_ino  # noqa: E731 - each write is a new file
    first = written()
    for _ in range(30):
        make.tick("S1")
    assert written() == first
    fake.states["sensor.one_print_status"] = "finish"
    make.tick("S1")
    assert written() != first and make.history[-1]["state"] == "done"
