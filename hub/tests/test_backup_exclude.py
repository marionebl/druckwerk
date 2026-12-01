"""backup_exclude in config.yaml, matched the way Supervisor matches it (PurePath.match on the host path)."""
import os
from pathlib import PurePath

import yaml

CONFIG = os.path.join(os.path.dirname(__file__), "..", "config.yaml")
DATA = "/data/addons/data/c9a833d4_druckwerk"


def excluded(rel):
    with open(CONFIG) as f:
        patterns = yaml.safe_load(f).get("backup_exclude") or []
    return any(PurePath(DATA, rel).match(p) for p in patterns)


def test_copies_made_on_demand_are_left_out():
    assert excluded("jobs/3f2a9c")  # a slicer job folder: Supervisor skips the folder and all in it
    assert excluded("cloud/123456.gcode.3mf")
    assert excluded("drive/a1b2c3.gcode.3mf")  # a print fetched back from Drive


def test_state_stays_in_the_backup():
    for rel in ("jobs", "cloud", "queue.json", "registry.json", "frames/index.json", "settings/abc.json",
                "plates/abc.png", "remotes.json", "options.json", "drive.json", "drive_map.json"):
        assert not excluded(rel), rel
