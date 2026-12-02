"""Placement of a sliced print beside leftover parts: parse, rules, rewrite, verify, .gcode.3mf."""
import hashlib
import json
import os
import sys
import time
import zipfile

import pytest

sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), ".."))
import plate_layout as pl  # noqa: E402

FIXTURE = os.path.join(os.path.dirname(os.path.abspath(__file__)), "fixtures", "plate_layout", "h2s_2_layers.gcode")
# Top right corner of the bed for the fixture's job, and a leftover on the way from the purge line to the job.
CORNER = (114, 96)
ON_THE_WAY = {"hull": [[300, 85], [338, 85], [338, 105], [300, 105]], "z": 20}
BOTTOM_LEFT = {"hull": [[10, 10], [60, 10], [60, 60], [10, 60]], "z": 20}
CENTRE = {"hull": [[150, 140], [190, 140], [190, 180], [150, 180]], "z": 20}
WHOLE_BED = {"hull": [[0, 0], [340, 0], [340, 320], [0, 320]], "z": 20}


@pytest.fixture(scope="module")
def text():
    with open(FIXTURE) as f:
        return f.read()


@pytest.fixture(scope="module")
def layout(text):
    return pl.parse(text)


def lines_of(t):
    return t.split("\n")


# ---------------------------------------------------------------- parse

def test_parse_finds_the_fixed_spots(layout):
    f = layout["fixed"]
    probes = {(p["x"], p["y"]): p["kind"] for p in f["probes"]}
    assert probes[(170.0, 160.0)] == "G28 Z"
    assert probes[(270.0, -0.5)] in ("G28.14", "G28.140")  # front right
    assert {(s["x"], s["y"]) for s in f["sweeps"]} == {(187.0, 160.0)}
    assert [g["rect"] for g in f["g29"]] == [[116.558, 97.88, 223.481, 222.12]]
    assert f["g29"][0]["moves_with_job"]
    assert f["extrusions"] == [{"from": [250.0, -0.5], "to": [290.0, -0.5], "line": f["extrusions"][0]["line"]}]
    assert any(t["z"] == 5.0 and t["to"] == [275.0, 300.0] for t in f["low_travels"])


def test_parse_reads_header_objects_and_bounds(layout):
    assert layout["clearance"] == 81.0
    assert layout["bed"] == [[0, 0], [340, 0], [340, 320], [0, 320]]
    assert len(layout["objects"]) == 15
    assert {o["id"] for o in layout["objects"]} == {8, 12, 16, 20, 24, 28, 32, 36, 40, 44, 48, 52, 56, 60, 64}
    assert {round(o["z"], 2) for o in layout["objects"]} == {0.2, 0.36}  # the last object has only its first layer
    assert layout["max_z"] == pytest.approx(0.36)
    x0, y0, x1, y1 = layout["first_layer_bbox"]
    assert (x0, y0) == pytest.approx((117.124, 98.28)) and (x1, y1) == pytest.approx((223.081, 221.738))
    xs = [p[0] for p in layout["body_hull"]]
    assert min(xs) < x0 and max(xs) > x1  # travels and wipes reach beyond the first layer
    assert layout["body_macros"] == []


def test_parse_other_label_form_no_labels_and_clearance_key():
    gcode = "\n".join([
        "; extruder_clearance_radius = 40",
        "; printable_area = 0x0,100x0,100x100,0x100",
        "; MACHINE_START_GCODE_END",
        "G90", "M83",
        "; printing object cup id:7 copy 0",
        "G1 X10 Y10 F3000", "G1 X20 Y10 E1", "G1 X20 Y20 E1",
        "; stop printing object cup id:7 copy 0",
        "G1 X50 Y50",
        "; MACHINE_END_GCODE_START", ""])
    lay = pl.parse(gcode)
    assert lay["clearance"] == 40.0
    assert [(o["id"], o["name"]) for o in lay["objects"]] == [(7, "cup")]
    assert lay["objects"][0]["hull"] == [[10, 10], [20, 10], [20, 20]]
    assert [50, 50] in lay["body_hull"]
    no_labels = pl.parse(gcode.replace("; printing object cup id:7 copy 0", ";").replace("; stop printing object cup id:7 copy 0", ";"))
    assert [(o["id"], o["name"]) for o in no_labels["objects"]] == [(0, None)]
    assert pl.parse("G1 X1 Y1\n")["clearance"] == pl.DEFAULT_CLEARANCE


def test_parse_arcs_cover_the_whole_circle():
    gcode = "; MACHINE_START_GCODE_END\nG90\nM83\nG1 X50 Y50 F3000\nG3 X50 Y50 I10 J0 E1\n; MACHINE_END_GCODE_START\n"
    xs = [p[0] for p in pl.parse(gcode)["body_hull"]]
    ys = [p[1] for p in pl.parse(gcode)["body_hull"]]
    # centre (60, 50), radius 10: the far side of the circle is part of the hull
    assert max(xs) >= 70 and min(xs) <= 50 and max(ys) >= 60 and min(ys) <= 40


def test_parse_without_slicer_markers_finds_the_start_spots(text):
    # browser-sliced files have no MACHINE_START/END markers; the body starts at the filament start comment
    bare = text.replace("; MACHINE_START_GCODE_END\n", "").replace("; MACHINE_END_GCODE_START\n", "; filament end gcode \n")
    bare = bare.replace("; remaining object ids: 8,12", "; filament start gcode\n; remaining object ids: 8,12", 1)
    lay = pl.parse(bare)
    ref = pl.parse(text)
    assert lay["fixed"]["probes"] and lay["fixed"]["sweeps"] and len(lay["fixed"]["g29"]) == 1
    assert [(p["x"], p["y"]) for p in lay["fixed"]["probes"]] == [(p["x"], p["y"]) for p in ref["fixed"]["probes"]]
    assert lay["hazards_ok"] and len(lay["objects"]) == 15


def test_missing_hazard_data_fails_closed(text):
    broken = text.replace("G28 Z P0 T250", "; gone").replace("G29 A1", ";G29").replace("G29 A2", ";G29")
    lay = pl.parse(broken)
    assert lay["hazards_ok"] is False and "G28 Z" in lay["hazards_reason"] and "G29" in lay["hazards_reason"]
    assert pl.parse(text)["hazards_ok"] is True
    assert pl.conflicts(lay, 0, 0, [BOTTOM_LEFT]) != []
    assert pl.conflicts(lay, *CORNER, [BOTTOM_LEFT]) != []
    assert not pl.keepable(lay, *CORNER)
    assert pl.place(lay, [BOTTOM_LEFT]) is None
    # an empty plate prints as sliced
    assert pl.conflicts(lay, 0, 0, []) == []
    assert pl.place(lay, []) == (0, 0)


# ---------------------------------------------------------------- rules

def test_conflicts_rejects_a_leftover_at_the_centre(layout):
    why = pl.conflicts(layout, 0, 0, [CENTRE])
    assert why
    assert any("G28 Z" in w for w in why)  # the homing spot is the first thing in the way
    assert any("job" in w for w in why)


def test_conflicts_accepts_a_far_corner_with_a_far_shift(layout):
    assert pl.conflicts(layout, *CORNER, [BOTTOM_LEFT]) == []
    assert pl.conflicts(layout, 0, 0, [BOTTOM_LEFT]) != []  # leveling area is too close at the original spot


def test_conflicts_bed_limits_and_empty_plate(layout):
    assert pl.conflicts(layout, 0, 0, []) == []
    assert any("leave the bed" in w for w in pl.conflicts(layout, 300, 0, []))
    assert any("leave the bed" in w for w in pl.conflicts(layout, -200, 0, []))


def test_conflicts_clearance_is_a_distance_not_an_overlap(layout):
    # job at the corner; a leftover 70 mm from its hull is too close, 90 mm is fine
    top = max(p[1] for p in layout["body_hull"]) + CORNER[1]
    near = {"hull": [[300, top - 220 - 70 - 10], [338, top - 220 - 70 - 10], [338, top - 220 - 70], [300, top - 220 - 70]], "z": 5}
    assert pl.conflicts(layout, *CORNER, [near]) != []
    far = {"hull": [[300, 85], [338, 85], [338, 105], [300, 105]], "z": 5}
    assert pl.conflicts(layout, *CORNER, [far]) == []


def test_keepable():
    lay = {"hazards_ok": True, "clearance": 10.0, "objects": [{"hull": [[0, 0], [20, 0], [20, 20], [0, 20]]}],
           "fixed": {"probes": [{"x": 50.0, "y": 50.0, "kind": "G28 Z"}], "sweeps": [], "extrusions": [], "g29": []}}
    assert pl.keepable(lay, 0, 0)
    assert not pl.keepable(lay, 35, 35)  # 20 mm from the object's corner is fine, 10 mm shifted in is not
    assert pl.keepable(lay, 20, 20)
    assert not pl.keepable(lay, 40, 40)


def test_keepable_real_layout(layout):
    assert not pl.keepable(layout, 0, 0)  # the homing spot is under the objects
    assert pl.keepable(layout, 114.59, 92.4)  # a top right corner is clear of every start spot


def test_place_empty_plate_prefers_a_keepable_corner(layout):
    dx, dy = pl.place(layout, [])
    assert pl.keepable(layout, dx, dy)
    assert pl.conflicts(layout, dx, dy, []) == []
    plain = pl.place(layout, [], prefer_keepable=False)
    assert plain == (0, 0)


def test_place_beside_a_leftover(layout):
    t0 = time.time()
    off = pl.place(layout, [BOTTOM_LEFT])
    assert time.time() - t0 < 2
    assert off is not None
    assert pl.conflicts(layout, *off, [BOTTOM_LEFT]) == []
    xs = [p[0] + off[0] for p in layout["body_hull"]]
    ys = [p[1] + off[1] for p in layout["body_hull"]]
    assert max(xs) == pytest.approx(340, abs=0.5) and max(ys) == pytest.approx(320, abs=0.5)  # packed into the far corner


def test_place_returns_none_when_the_plate_is_full(layout):
    assert pl.place(layout, [WHOLE_BED]) is None
    assert pl.place(layout, [{"hull": [[165, 155], [175, 155], [175, 165], [165, 165]], "z": 5}]) is None  # on the homing spot


def test_place_ranking_keepable_then_origin():
    lay = {"hazards_ok": True, "clearance": 10.0, "bed": [[0, 0], [100, 0], [100, 100], [0, 100]],
           "body_hull": [[40, 40], [60, 40], [60, 60], [40, 60]],
           "objects": [{"hull": [[40, 40], [60, 40], [60, 60], [40, 60]]}],
           "fixed": {"probes": [{"x": 50.0, "y": 50.0, "kind": "G28 Z"}], "sweeps": [], "extrusions": [], "g29": []}}
    assert pl.place(lay, [], prefer_keepable=False) == (0, 0)
    dx, dy = pl.place(lay, [])
    assert pl.keepable(lay, dx, dy) and (dx, dy) != (0, 0)
    assert (dx, dy) == (-40, -40)  # flush into a corner, the first of four equal ones


# ---------------------------------------------------------------- rewrite

def test_rewrite_without_change_is_byte_identical(text):
    new, report = pl.rewrite(text, 0, 0, [])
    assert new == text
    assert report["shifted_lines"] == 0 and report["lifts"] == [] and report["problems"] == []
    assert pl.rewrite("G1 X.5 Y1\r\nG28 Z\r\n", 0, 0, [])[0] == "G1 X.5 Y1\r\nG28 Z\r\n"


def test_rewrite_shifts_g29_and_body_moves_not_relative_moves():
    gcode = "\n".join([
        "G90",
        "    G29 A1 O X116.558 Y97.88 I106.923 J124.24",
        "G1 X500 Y500",
        "; MACHINE_START_GCODE_END",
        "G90", "G1 X10 Y20 Z.2 F1000", "G91", "G1 X5 Y5", "G3 X1 Y1 I-1 J.5", "G90",
        "G1 X30 Y40 E1 ;X99",
        "G3 X10 Y10 I-1 J0 E1",
        "; MACHINE_END_GCODE_START",
        "G1 X1 Y1", ""])
    new, report = pl.rewrite(gcode, 3, -4, [])
    lines = lines_of(new)
    assert lines[1] == "    G29 A1 O X119.558 Y93.88 I106.923 J124.24"
    assert lines[2] == "G1 X500 Y500"  # other start G-code is not shifted
    assert lines[5] == "G1 X13 Y16 Z.2 F1000"
    assert lines[7:9] == ["G1 X5 Y5", "G3 X1 Y1 I-1 J.5"]  # G91 stays
    assert lines[10] == "G1 X33 Y36 E1 ;X99"
    assert lines[11] == "G3 X13 Y6 I-1 J0 E1"  # I and J stay
    assert lines[13] == "G1 X1 Y1"
    assert report["shifted_lines"] == 4


def test_rewrite_fixture_changes_only_the_g29_lines_outside_the_body(text):
    new, _ = pl.rewrite(text, 10, -5, [])
    a, b = lines_of(text), lines_of(new)
    sa, ea = a.index("; MACHINE_START_GCODE_END"), a.index("; MACHINE_END_GCODE_START")
    assert len(a) == len(b)
    changed = [i for i in range(len(a)) if a[i] != b[i]]
    g29 = [i for i in range(sa) if a[i].lstrip().startswith("G29 A")]
    assert len(g29) == 2
    assert [i for i in changed if i < sa or i >= ea] == g29
    for i in g29:
        assert b[i] == a[i].replace("X116.558 Y97.88", "X126.558 Y92.88")
    moves = [i for i in range(sa + 1, ea) if a[i][:3] in ("G1 ", "G0 ", "G2 ", "G3 ") and (" X" in a[i] or " Y" in a[i])]
    assert len(moves) > 4000 and [i for i in changed if sa < i < ea] == moves


def test_rewrite_lifts_the_travel_from_the_purge_line(text):
    new, report = pl.rewrite(text, *CORNER, [ON_THE_WAY])
    assert report["problems"] == []
    assert report["lift_z"] == 22.0
    travels = [x for x in report["lifts"] if x["kind"] == "travel"]
    first_body = lines_of(text).index("; MACHINE_START_GCODE_END") + 1
    assert any(x["line"] > first_body for x in travels)
    a = lines_of(new)
    i = a.index("G1 Z22 F1200", a.index("; MACHINE_START_GCODE_END"))
    assert a[i - 1] == "G90"
    j = next(n for n in range(i + 1, i + 5) if a[n].startswith("G1 X"))  # the travel, without a Z word
    assert "Z" not in a[j] and a[j + 1] == "G90" and a[j + 2].startswith("G1 Z") and a[j + 2].endswith("F1200")
    assert pl.verify(new, [ON_THE_WAY], 81) == []


def test_rewrite_wraps_a_start_travel_and_restores_the_state(text):
    new, report = pl.rewrite(text, *CORNER, [ON_THE_WAY])
    a = lines_of(new)
    i = next(n for n, ln in enumerate(a) if ln == "    G1 X270 Y-0.5 F60000")
    assert a[i - 2:i] == ["G90", "G1 Z22 F1200"]
    assert a[i + 1:i + 4] == ["G90", "G1 Z5 F1200", "G1 F60000"]  # back to Z 5 and to the original feed
    assert a[i + 4].strip() == "G28.14 R0"


def test_rewrite_restores_relative_mode():
    gcode = "\n".join(["; extruder_clearance_radius = 10", "G90", "G1 X0 Y0 F100", "G28 Z", "G1 Z5 F1200", "G91", "G1 X20 Y0 F12000", "G90", ""])
    lefts = [{"hull": [[25, 0], [35, 0], [35, 10], [25, 10]], "z": 8}]
    new, report = pl.rewrite(gcode, 0, 0, lefts)
    a = lines_of(new)
    i = a.index("G1 X20 Y0 F12000")
    assert a[i - 3:i] == ["G90", "G1 Z10 F1200", "G91"]  # the move itself stays relative
    assert a[i + 1:i + 5] == ["G90", "G1 Z5 F1200", "G91", "G1 F12000"]
    assert pl.verify(gcode, lefts, 10) != []
    assert pl.verify(new, lefts, 10) == []


def test_rewrite_lifts_before_macros_when_low():
    gcode = "\n".join(["G90", "G1 X200 Y200 F100", "G28 Z", "G1 Z5 F1200", "G150.3", "G1 Z3", "G150.1", ""])
    lefts = [{"hull": [[0, 0], [10, 0], [10, 10], [0, 10]], "z": 8}]
    new, report = pl.rewrite(gcode, 0, 0, lefts)
    a = lines_of(new)
    assert a[a.index("G150.3") - 2:a.index("G150.3")] == ["G90", "G1 Z10 F1200"]
    assert [x["cmd"] for x in report["lifts"] if x["kind"] == "macro"] == ["G150.3", "G150.1"]
    assert pl.verify(gcode, lefts, 5) != []
    assert pl.verify(new, lefts, 5) == []


def test_rewrite_macro_needs_no_lift_when_high_or_before_homing():
    lefts = [{"hull": [[0, 0], [10, 0], [10, 10], [0, 10]], "z": 8}]
    before = "G150.3\nG28 Z\nG1 Z30\nG150.3\n"
    new, report = pl.rewrite(before, 0, 0, lefts)
    assert new == before and report["lifts"] == []


def test_rewrite_end_gcode_macro_is_lifted_below_the_leftover(text):
    tall = {"hull": ON_THE_WAY["hull"], "z": 45}
    new, report = pl.rewrite(text, *CORNER, [tall])
    a = lines_of(new)
    e = a.index("; MACHINE_END_GCODE_START")
    k = next(n for n in range(e, len(a)) if a[n].strip().startswith("G150.3"))
    assert a[k - 2:k] == ["G90", "G1 Z47 F1200"]
    assert pl.verify(new, [tall], 81) == []
    # a short leftover needs none: the end G-code is already at Z 30.36
    new2, _ = pl.rewrite(text, *CORNER, [ON_THE_WAY])
    b = lines_of(new2)
    assert "G1 Z22 F1200" not in b[b.index("; MACHINE_END_GCODE_START"):]


def test_rewrite_uses_the_arc_points_not_only_the_end_point():
    gcode = "\n".join(["; extruder_clearance_radius = 10", "G90", "G1 X100 Y100 F3000", "G28 Z", "G1 Z5 F1200",
                       "G3 X100 Y160 I0 J30 F3000", ""])
    # a half circle that bulges to x = 130; the leftover sits at its far side, 37 mm from either end
    lefts = [{"hull": [[128, 125], [140, 125], [140, 135], [128, 135]], "z": 8}]
    new, report = pl.rewrite(gcode, 0, 0, lefts)
    assert [x["kind"] for x in report["lifts"]] == ["travel"]
    assert pl.verify(gcode, lefts, 10) != []
    assert pl.verify(new, lefts, 10) == []
    assert pl._Near([h["hull"] for h in lefts], 10).seg(100, 100, 100, 160) is None  # the chord alone would pass


def test_rewrite_reports_an_extruding_move_it_cannot_lift():
    gcode = "\n".join(["; extruder_clearance_radius = 10", "G90", "M83", "G1 X0 Y0 F3000", "G28 Z", "G1 X50 Y50 E1", ""])
    lefts = [{"hull": [[45, 45], [60, 45], [60, 60], [45, 60]], "z": 8}]
    new, report = pl.rewrite(gcode, 0, 0, lefts)
    assert len(report["problems"]) >= 1 and "extruding" in report["problems"][0]
    assert any("extruding" in p for p in pl.verify(gcode, lefts, 10))


def test_rewrite_reports_a_probe_next_to_a_leftover(text):
    new, report = pl.rewrite(text, 0, 0, [CENTRE])
    assert any("G28 Z" in p for p in report["problems"])
    assert any("G28 Z" in p for p in pl.verify(text, [CENTRE], 81))


# ---------------------------------------------------------------- verify

def test_verify_flags_the_original_and_passes_the_rewrite(text):
    assert pl.conflicts(pl.parse(text), *CORNER, [ON_THE_WAY]) == []
    shifted_only, _ = pl.rewrite(text, *CORNER, [])
    first_body = lines_of(text).index("; MACHINE_START_GCODE_END") + 1
    flags = pl.verify(shifted_only, [ON_THE_WAY], 81)
    travel = [f for f in flags if "travel" in f and "unknown" not in f]
    assert travel and any(int(f.split()[1].rstrip(":")) > first_body for f in travel)  # the purge line to first object travel
    fixed, report = pl.rewrite(text, *CORNER, [ON_THE_WAY])
    assert report["problems"] == []
    assert pl.verify(fixed, [ON_THE_WAY], 81) == []


def test_verify_without_leftovers_is_empty(text):
    assert pl.verify(text, [], 81) == []


def test_verify_ignores_the_lowered_bed_before_the_first_homing():
    gcode = "G90\nG150.3\nG1 X5 Y5 F100\nG28 Z\nG1 Z20 F1200\nG1 X6 Y6\n"
    lefts = [{"hull": [[0, 0], [10, 0], [10, 10], [0, 10]], "z": 8}]
    flags = pl.verify(gcode, lefts, 3)
    assert all(not f.startswith("line 2:") and not f.startswith("line 3:") for f in flags)
    assert any("G28 Z" in f for f in flags)  # the probe itself is checked


# ---------------------------------------------------------------- .gcode.3mf

def make_3mf(path, text, order=("md5", "gcode", "json")):
    gcode = text.encode()
    json_text = json.dumps({"bbox_all": [116.5, 97.8, 223.4, 222.1], "bbox_objects": [
        {"area": 1.0, "bbox": [116.5, 97.8, 150.0, 130.0], "id": 8, "name": "a"},
        {"area": 2.0, "bbox": [160.0, 140.0, 223.4, 222.1], "id": 12, "name": "b"}], "is_seq_print": False},
        separators=(",", ":"), sort_keys=True)
    entries = {"md5": ("Metadata/plate_1.gcode.md5", hashlib.md5(gcode).hexdigest().upper().encode()),
               "gcode": ("Metadata/plate_1.gcode", gcode),
               "json": ("Metadata/plate_1.json", json_text.encode())}
    with zipfile.ZipFile(path, "w", zipfile.ZIP_DEFLATED) as z:
        z.writestr("[Content_Types].xml", "<Types/>")
        for k in order:
            z.writestr(*entries[k])
        z.writestr("3D/3dmodel.model", b"<model>\x00\x01</model>")
        z.writestr("Metadata/slice_info.config", "<config>X 116.5 Y 97.8</config>")


def test_rewrite_3mf(tmp_path, text, layout):
    src, dst = str(tmp_path / "in.gcode.3mf"), str(tmp_path / "out.gcode.3mf")
    make_3mf(src, text)
    report = pl.rewrite_3mf(src, dst, *CORNER, [ON_THE_WAY])
    assert report["problems"] == [] and report["plate"] == 1
    with zipfile.ZipFile(src) as a, zipfile.ZipFile(dst) as b:
        assert [i.filename for i in a.infolist()] == [i.filename for i in b.infolist()]
        new_gcode = b.read("Metadata/plate_1.gcode")
        assert new_gcode != a.read("Metadata/plate_1.gcode")
        assert new_gcode.decode() == pl.rewrite(text, *CORNER, [ON_THE_WAY])[0]
        md5 = b.read("Metadata/plate_1.gcode.md5")
        assert md5 == hashlib.md5(new_gcode).hexdigest().upper().encode()  # upper case, no newline, like the source
        assert report["md5"] == md5.decode().lower()
        for name in ("[Content_Types].xml", "3D/3dmodel.model", "Metadata/slice_info.config"):
            assert a.read(name) == b.read(name)
        meta = json.loads(b.read("Metadata/plate_1.json"))
        assert meta["bbox_all"] == pytest.approx([116.5 + 114, 97.8 + 96, 223.4 + 114, 222.1 + 96])
        assert meta["bbox_objects"][1]["bbox"] == pytest.approx([160 + 114, 140 + 96, 223.4 + 114, 222.1 + 96])
        assert meta["bbox_objects"][0]["area"] == 1.0 and meta["is_seq_print"] is False
        assert [i.compress_type for i in a.infolist()] == [i.compress_type for i in b.infolist()]


def test_rewrite_3mf_without_change_keeps_every_byte(tmp_path, text):
    src, dst = str(tmp_path / "in.gcode.3mf"), str(tmp_path / "out.gcode.3mf")
    make_3mf(src, text, order=("gcode", "md5", "json"))
    pl.rewrite_3mf(src, dst, 0, 0, [])
    with zipfile.ZipFile(src) as a, zipfile.ZipFile(dst) as b:
        for i in a.infolist():
            assert a.read(i) == b.read(i.filename), i.filename
        assert [i.filename for i in a.infolist()] == [i.filename for i in b.infolist()]


def test_rewrite_3mf_lower_case_md5_with_newline_is_mirrored(tmp_path, text):
    src, dst = str(tmp_path / "in.gcode.3mf"), str(tmp_path / "out.gcode.3mf")
    with zipfile.ZipFile(src, "w") as z:
        z.writestr("Metadata/plate_2.gcode.md5", hashlib.md5(text.encode()).hexdigest() + "\n")
        z.writestr("Metadata/plate_2.gcode", text)
    pl.rewrite_3mf(src, dst, *CORNER, [])
    with zipfile.ZipFile(dst) as z:
        assert z.read("Metadata/plate_2.gcode.md5").decode() == hashlib.md5(z.read("Metadata/plate_2.gcode")).hexdigest() + "\n"


def test_rewrite_3mf_without_a_plate_fails(tmp_path):
    src = str(tmp_path / "in.gcode.3mf")
    with zipfile.ZipFile(src, "w") as z:
        z.writestr("x", "y")
    with pytest.raises(ValueError):
        pl.rewrite_3mf(src, str(tmp_path / "out.zip"), 0, 0, [])


# ---------------------------------------------------------------- geometry

def test_geometry_helpers():
    assert pl._hull([(0, 0), (2, 0), (2, 2), (0, 2), (1, 1), (1, 0)]) == [(0, 0), (2, 0), (2, 2), (0, 2)]
    a = [(0, 0), (10, 0), (10, 10), (0, 10)]
    assert pl._poly_dist(a, [(13, 0), (20, 0), (20, 10), (13, 10)]) == 3
    assert pl._poly_dist(a, [(5, 5), (6, 5), (6, 6)]) == 0  # inside
    assert pl._poly_dist(a, [(-5, 4), (15, 4), (15, 6), (-5, 6)]) == 0  # a cross: no vertex inside the other
    assert pl._pt_poly(5, 15, a) == 5 and pl._pt_poly(5, 5, a) == 0
    assert pl._seg_poly((-5, 5), (15, 5), a) == 0 and pl._seg_poly((-5, 20), (15, 20), a) == 10
