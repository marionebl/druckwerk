"""Expected start of queued jobs: one after another from the end of the printer's current print."""


def starts(q):
    return {j["id"]: j.get("expected_start") for j in q.snapshot()["jobs"]}


def test_jobs_follow_each_other_from_now_on_an_idle_printer(make, fake):
    a, b = make.add("a.gcode.3mf", target="S1"), make.add("b.gcode.3mf", target="S1")
    a["print_seconds"], b["print_seconds"] = 3600, 600
    c = make.add("c.gcode.3mf", target="S1")
    assert starts(make) == {a["id"]: 1000.0, b["id"]: 4600.0, c["id"]: 5200.0}


def test_the_current_print_and_an_unknown_length_shape_the_estimate(make, fake):
    make.busy_until = lambda serial: 2000.0 if serial == "S1" else None
    a, b = make.add("a.gcode.3mf", target="S1"), make.add("b.gcode.3mf", target="S1")  # a has no known length
    anyjob = make.add("c.gcode.3mf", target="any", model="H2S")
    got = starts(make)
    assert got[a["id"]] == 2000.0 and got[b["id"]] is None
    assert got[anyjob["id"]] is None


def test_a_broken_estimate_does_not_break_the_view(make, fake):
    def boom(serial):
        raise RuntimeError("bridge down")
    make.busy_until = boom
    a = make.add("a.gcode.3mf", target="S1")
    assert starts(make) == {a["id"]: 1000.0}
