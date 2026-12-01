"""backup_exclude in config.yaml, matched the way Supervisor matches it (PurePath.match on the host path)."""
import os
import re
from pathlib import PurePath

CONFIG = os.path.join(os.path.dirname(__file__), "..", "config.yaml")
DATA = "/data/addons/data/c9a833d4_druckwerk"


def excluded(rel):
    with open(CONFIG) as f:  # the app suite runs without PyYAML in CI
        block = re.search(r"^backup_exclude:\n((?:  - .*\n)+)", f.read(), re.M)
    patterns = re.findall(r'^  - "(.*)"$', block.group(1), re.M) if block else []
    return any(PurePath(DATA, rel).match(p) for p in patterns)


def test_copies_made_on_demand_are_left_out():
    assert excluded("jobs/3f2a9c")  # a slicer job folder: Supervisor skips the folder and all in it
    assert excluded("cloud/123456.gcode.3mf")


def test_state_stays_in_the_backup():
    for rel in ("jobs", "cloud", "queue.json", "registry.json", "frames/index.json", "settings/abc.json",
                "plates/abc.png", "remotes.json", "options.json"):
        assert not excluded(rel), rel
