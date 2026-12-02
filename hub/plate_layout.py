"""Lets a sliced print share the plate with parts of earlier prints, without reslicing.

The G-code is shifted in X/Y to a free spot, and travels that come near an old part get a Z lift. The start G-code
stays at its fixed bed positions (homing, probing, purge line), so those spots are checked against the old parts too.
Standard library only.
"""

import hashlib
import math
import re
import zipfile
from copy import copy

DEFAULT_CLEARANCE = 81.0  # mm; the toolhead footprint radius when the header has none
LIFT_FEED = 1200  # mm/min for lifts and drops; the Z axis is slow
LOW_Z = 30.0  # travels below this height are listed in layout["fixed"]["low_travels"]
ARC_TOLERANCE = 0.05  # mm; arcs are sampled so the polygon stays outside the true arc by at most this
EPS = 1e-6
_MAX_PROBLEMS = 20
_MOVES = ("G1 ", "G0 ", "G2 ", "G3 ")
_PLATE_GCODE = re.compile(r"Metadata/plate_(\d+)\.gcode$")
_BBOX_JSON = re.compile(r'("bbox(?:_all)?"\s*:\s*)\[([^\]]*)\]')


# ---------------------------------------------------------------- geometry

def _hull(points):
    """Convex hull, counter-clockwise, collinear points dropped (monotone chain)."""
    pts = sorted(set(points))
    if len(pts) < 3:
        return pts

    def half(seq):
        h = []
        for p in seq:
            while len(h) >= 2 and (h[-1][0] - h[-2][0]) * (p[1] - h[-2][1]) - (h[-1][1] - h[-2][1]) * (p[0] - h[-2][0]) <= 0:
                h.pop()
            h.append(p)
        return h
    lo = half(pts)
    up = half(reversed(pts))
    return lo[:-1] + up[:-1]


def _bbox(poly):
    xs = [p[0] for p in poly]
    ys = [p[1] for p in poly]
    return min(xs), min(ys), max(xs), max(ys)


def _edges(poly):
    n = len(poly)
    if n == 1:
        return [(poly[0], poly[0])]
    if n == 2:
        return [(poly[0], poly[1])]
    return [(poly[i], poly[(i + 1) % n]) for i in range(n)]


def _pt_seg(px, py, a, b):
    ax, ay = a
    dx, dy = b[0] - ax, b[1] - ay
    L = dx * dx + dy * dy
    t = 0.0 if L == 0 else max(0.0, min(1.0, ((px - ax) * dx + (py - ay) * dy) / L))
    return math.hypot(px - ax - t * dx, py - ay - t * dy)


def _orient(a, b, c):
    return (b[0] - a[0]) * (c[1] - a[1]) - (b[1] - a[1]) * (c[0] - a[0])


def _seg_seg(a, b, c, d):
    o1, o2, o3, o4 = _orient(a, b, c), _orient(a, b, d), _orient(c, d, a), _orient(c, d, b)
    if ((o1 > 0 > o2) or (o1 < 0 < o2)) and ((o3 > 0 > o4) or (o3 < 0 < o4)):
        return 0.0
    return min(_pt_seg(a[0], a[1], c, d), _pt_seg(b[0], b[1], c, d), _pt_seg(c[0], c[1], a, b), _pt_seg(d[0], d[1], a, b))


def _in_poly(px, py, poly):
    """Ray casting; points on the boundary may count either way."""
    inside = False
    n = len(poly)
    if n < 3:
        return False
    j = n - 1
    for i in range(n):
        xi, yi = poly[i]
        xj, yj = poly[j]
        if (yi > py) != (yj > py) and px < (xj - xi) * (py - yi) / (yj - yi) + xi:
            inside = not inside
        j = i
    return inside


def _pt_poly(px, py, poly):
    if _in_poly(px, py, poly):
        return 0.0
    return min(_pt_seg(px, py, a, b) for a, b in _edges(poly))


def _seg_poly(p0, p1, poly):
    if _in_poly(p0[0], p0[1], poly):
        return 0.0
    return min(_seg_seg(p0, p1, a, b) for a, b in _edges(poly))


def _poly_dist(A, B):
    """Distance between two polygons, 0 when they touch or overlap."""
    if _in_poly(B[0][0], B[0][1], A) or _in_poly(A[0][0], A[0][1], B):
        return 0.0
    best = math.inf
    for a0, a1 in _edges(A):
        for b0, b1 in _edges(B):
            d = _seg_seg(a0, a1, b0, b1)
            if d < best:
                best = d
                if d == 0.0:
                    return 0.0
    return best


def _rect(r):
    return [(r[0], r[1]), (r[2], r[1]), (r[2], r[3]), (r[0], r[3])]


def _shifted(poly, dx, dy):
    return [(x + dx, y + dy) for x, y in poly]


def _tuples(poly):
    return [(float(p[0]), float(p[1])) for p in poly]


def _arc_points(x0, y0, x1, y1, i, j, cw):
    """Points along an arc, end point included. The polygon stays outside the true arc."""
    cx, cy = x0 + i, y0 + j
    r = math.hypot(i, j)
    if r < 1e-9:
        return [(x1, y1)]
    full = abs(x1 - x0) < 1e-6 and abs(y1 - y0) < 1e-6
    a0 = math.atan2(y0 - cy, x0 - cx)
    if full:
        sweep = 2 * math.pi
    else:
        a1 = math.atan2(y1 - cy, x1 - cx)
        sweep = (a0 - a1) % (2 * math.pi) if cw else (a1 - a0) % (2 * math.pi)
    step = 2 * math.acos(1 - ARC_TOLERANCE / r) if r > ARC_TOLERANCE else math.pi
    n = max(1, math.ceil(sweep / step))
    rr = r + ARC_TOLERANCE
    sign = -1.0 if cw else 1.0
    pts = []
    for k in range(1, n):
        a = a0 + sign * sweep * k / n
        pts.append((cx + rr * math.cos(a), cy + rr * math.sin(a)))
    pts.append((x1, y1))
    return pts


def _fmt(v):
    s = ("%.3f" % v).rstrip("0").rstrip(".")
    return "0" if s in ("-0", "") else s


# ---------------------------------------------------------------- G-code state

class _Sim:
    """Follows position, Z, feed and modes line by line. step() returns an event or None.

    Events: ("move", x0, y0, z0, x1, y1, z1, extruding, arc_points, has_xy), ("probe", kind, x, y),
    ("sweep", x, y), ("g29", x, y, i, j), ("macro", name). Unknown values are None.
    """
    __slots__ = ("x", "y", "z", "f", "rel", "eabs", "e", "homed")

    def __init__(self):
        self.x = self.y = self.z = self.f = None
        self.rel = False
        self.eabs = False
        self.e = 0.0
        self.homed = False

    def step(self, line):
        c = line[:1]
        if c == " " or c == "\t":
            line = line.lstrip()
            c = line[:1]
        if c != "G" and c != "M":
            return None
        i = line.find(";")
        if i >= 0:
            line = line[:i]
        t = line.split()
        if not t:
            return None
        cmd = t[0]
        if cmd == "G1" or cmd == "G0" or cmd == "G2" or cmd == "G3":
            return self._move(cmd, t)
        if cmd == "G90":
            self.rel = False
        elif cmd == "G91":
            self.rel = True
        elif cmd == "M83":
            self.eabs = False
        elif cmd == "M82":
            self.eabs = True
        elif cmd == "G92":
            for w in t[1:]:
                h = w[:1]
                if h == "E":
                    self.e = float(w[1:] or 0)
                elif h == "X":
                    self.x = None
                elif h == "Y":
                    self.y = None
                elif h == "Z":
                    self.z = None
        elif cmd == "G28":
            axes = [w[:1] for w in t[1:] if w[:1] in ("X", "Y", "Z")]
            if axes == ["Z"]:
                ev = ("probe", "G28 Z", self.x, self.y)
                self.z = 0.0
                self.homed = True
                return ev
            self.x = self.y = None
            if not axes or "Z" in axes:
                self.z = None
            return ("macro", "G28")
        elif cmd.startswith("G28.14"):
            if any(w[:1] == "D" for w in t[1:]):  # reset of the stored value, no motion
                return None
            self.z = 0.0  # the probe ends with the nozzle on the bed; the purge line is relative to it
            return ("probe", cmd, self.x, self.y)
        elif cmd == "G29":
            v = {w[:1]: w[1:] for w in t[1:]}
            if all(k in v and v[k] for k in "XYIJ"):
                return ("g29", float(v["X"]), float(v["Y"]), float(v["I"]), float(v["J"]))
        elif cmd.startswith("G150"):
            self.x = self.y = None  # wiper and trash can: the end position is not known, Z is kept
            return ("macro", cmd)
        elif cmd.startswith("M970"):
            return ("sweep", self.x, self.y)
        elif cmd == "G380":
            self.z = None  # lowers the bed
        return None

    def _move(self, cmd, t):
        nx = ny = nz = e = f = ci = cj = None
        try:
            for w in t[1:]:
                h = w[0]
                if h == "X":
                    nx = float(w[1:])
                elif h == "Y":
                    ny = float(w[1:])
                elif h == "Z":
                    nz = float(w[1:])
                elif h == "E":
                    e = float(w[1:])
                elif h == "F":
                    f = float(w[1:])
                elif h == "I":
                    ci = float(w[1:])
                elif h == "J":
                    cj = float(w[1:])
        except ValueError:
            return None
        x0, y0, z0 = self.x, self.y, self.z
        if self.rel:
            x1 = x0 if nx is None else (None if x0 is None else x0 + nx)
            y1 = y0 if ny is None else (None if y0 is None else y0 + ny)
            z1 = z0 if nz is None else (None if z0 is None else z0 + nz)
        else:
            x1 = x0 if nx is None else nx
            y1 = y0 if ny is None else ny
            z1 = z0 if nz is None else nz
        ext = False
        if e is not None:
            if self.eabs:
                ext = e > self.e + 1e-9
                self.e = e
            else:
                ext = e > 0
        if f is not None:
            self.f = f
        self.x, self.y, self.z = x1, y1, z1
        arc = None
        has_xy = nx is not None or ny is not None
        if cmd == "G2" or cmd == "G3":
            has_xy = True
            if x0 is None or y0 is None or x1 is None or y1 is None:
                arc = [] if x1 is None or y1 is None else [(x1, y1)]
            else:
                arc = _arc_points(x0, y0, x1, y1, ci or 0.0, cj or 0.0, cmd == "G2")
        return ("move", x0, y0, z0, x1, y1, z1, ext, arc, has_xy)


class _Near:
    """Distance of points, paths and polygons to the leftover hulls; None when all are at least r away."""

    def __init__(self, hulls, r):
        self.r = r
        self.items = []
        for h in hulls:
            h = _tuples(h)
            x0, y0, x1, y1 = _bbox(h)
            self.items.append((h, x0 - r, y0 - r, x1 + r, y1 + r))

    def _best(self, best, d):
        return d if d < self.r - EPS and (best is None or d < best) else best

    def point(self, x, y):
        best = None
        for h, a, b, c, d in self.items:
            if a <= x <= c and b <= y <= d:
                best = self._best(best, _pt_poly(x, y, h))
        return best

    def seg(self, x0, y0, x1, y1):
        best = None
        lx, hx = (x0, x1) if x0 < x1 else (x1, x0)
        ly, hy = (y0, y1) if y0 < y1 else (y1, y0)
        for h, a, b, c, d in self.items:
            if hx >= a and lx <= c and hy >= b and ly <= d:
                best = self._best(best, _seg_poly((x0, y0), (x1, y1), h))
        return best

    def path(self, x0, y0, x1, y1, arc):
        pts = [(x0, y0)] + (arc if arc is not None else [(x1, y1)])
        best = None
        for k in range(len(pts) - 1):
            d = self.seg(pts[k][0], pts[k][1], pts[k + 1][0], pts[k + 1][1])
            if d is not None and (best is None or d < best):
                best = d
        return best

    def poly(self, poly):
        best = None
        x0, y0, x1, y1 = _bbox(poly)
        for h, a, b, c, d in self.items:
            if x1 >= a and x0 <= c and y1 >= b and y0 <= d:
                best = self._best(best, _poly_dist(h, poly))
        return best


# ---------------------------------------------------------------- reading

def _sections(lines):
    """Index range [s, e) of the print body between the start and end G-code.

    The slicer's markers come first. Browser-sliced files have none, so the body then starts at the
    `; filament start gcode` comment (or the first layer change) and ends at `; filament end gcode`.
    """
    n = len(lines)
    s = None
    for i, ln in enumerate(lines):
        if ln.startswith("; MACHINE_START_GCODE_END"):
            s = i + 1
            break
    if s is None:
        for i, ln in enumerate(lines):
            if ln.startswith("; filament start gcode") or ln.startswith("; CHANGE_LAYER") or ln.startswith(";LAYER_CHANGE"):
                s = i
                break
    if s is None:
        s = 0
    e = None
    for i in range(n - 1, s - 1, -1):
        if lines[i].startswith("; MACHINE_END_GCODE_START"):
            e = i
            break
    if e is None:
        for i in range(n - 1, s - 1, -1):
            if lines[i].startswith("; filament end gcode"):
                e = i
                break
    return s, (n if e is None else e)


def _header(lines, s, e):
    """Clearance and bed from `; key = value` lines (before the body, or after the end G-code; anywhere without markers)."""
    if s == 0 and e == len(lines):
        outside = lines
    else:
        outside = lines[:s] + lines[e:]
    clear = []
    bed = []
    for ln in outside:
        if ln[:2] != "; " or " = " not in ln:
            continue
        k, _, v = ln[2:].partition(" = ")
        k = k.strip()
        v = v.strip()
        if k in ("extruder_clearance_max_radius", "extruder_clearance_radius"):
            try:
                clear.append(float(v))
            except ValueError:
                pass
        elif k == "printable_area":
            try:
                bed = [tuple(float(c) for c in p.split("x")) for p in v.split(",")]
            except ValueError:
                bed = []
    return (max(clear) if clear else DEFAULT_CLEARANCE), bed


class _Acc:
    __slots__ = ("pts", "maxz", "name")

    def __init__(self, name=None):
        self.pts = []
        self.maxz = 0.0
        self.name = name

    def add(self, pts, z):
        self.pts.extend(pts)
        if z is not None and z > self.maxz:
            self.maxz = z
        if len(self.pts) > 30000:
            self.pts = _hull(self.pts)


def _round_hull(h):
    return [[round(x, 4), round(y, 4)] for x, y in h]


def _note_fixed(fixed, ev, region, i, was_homed):
    k = ev[0]
    if k == "probe" or k == "sweep":
        kind, x, y = (ev[1], ev[2], ev[3]) if k == "probe" else ("M970", ev[1], ev[2])
        if x is None or y is None:
            fixed["unknown_positions"].append({"kind": kind, "line": i + 1})
            return
        lst = fixed["probes"] if k == "probe" else fixed["sweeps"]
        if not any(abs(p["x"] - x) < 1e-6 and abs(p["y"] - y) < 1e-6 and p["kind"] == kind for p in lst):
            lst.append({"x": x, "y": y, "kind": kind, "line": i + 1})
    elif k == "g29":
        rect = [ev[1], ev[2], ev[1] + ev[3], ev[2] + ev[4]]
        if not any(g["rect"] == rect for g in fixed["g29"]):
            fixed["g29"].append({"rect": rect, "line": i + 1, "moves_with_job": True})
    elif k == "move" and was_homed and ev[9]:
        x0, y0, z0, x1, y1, z1, ext = ev[1:8]
        if ext:
            if x0 is not None and y0 is not None and x1 is not None and y1 is not None and region == "start":
                fixed["extrusions"].append({"from": [x0, y0], "to": [x1, y1], "line": i + 1})
        else:
            z = None if z0 is None or z1 is None else min(z0, z1)
            if z is not None and z < LOW_Z:
                fixed["low_travels"].append({"from": None if x0 is None or y0 is None else [x0, y0],
                                             "to": None if x1 is None or y1 is None else [x1, y1], "z": z, "line": i + 1, "region": region})


def parse(text):
    """One pass over the G-code. Returns a dict, see the keys below.

    objects: [{id, name, hull, z}] (extruding moves); body_hull: every XY move of the body; first_layer_bbox, max_z
    (extruding moves), clearance, bed, and fixed: probes, sweeps, g29 (rectangles that move with the job),
    extrusions (purge line), low_travels, unknown_positions. Hulls are lists of [x, y].
    """
    lines = text.split("\n")
    s, e = _sections(lines)
    n = len(lines)
    clearance, bed = _header(lines, s, e)
    fixed = {"probes": [], "sweeps": [], "g29": [], "extrusions": [], "low_travels": [], "unknown_positions": []}
    sim = _Sim()
    step = sim.step
    for i in range(s):
        was = sim.homed
        ev = step(lines[i])
        if ev is not None:
            _note_fixed(fixed, ev, "start", i, was)

    body_pts = []
    objs = {}
    loose = _Acc()
    cur = None
    prev_ext = False
    maxz = 0.0
    firstz = None
    fl = [math.inf, math.inf, -math.inf, -math.inf]
    body_events = []
    for i in range(s, e):
        line = lines[i]
        if line[:1] == ";":
            if "printing object" in line:
                if line.startswith("; stop"):
                    cur = None
                elif line.startswith("; start printing object"):
                    try:
                        cur = int(line.rsplit(":", 1)[1])
                    except ValueError:
                        cur = None
                    objs.setdefault(cur, _Acc())
                elif line.startswith("; printing object "):
                    rest = line[18:]
                    k = rest.rfind(" id:")
                    try:
                        cur = int(rest[k + 4:].split()[0])
                    except (ValueError, IndexError):
                        cur = None
                    if cur is not None:
                        objs.setdefault(cur, _Acc(rest[:k]))
            continue
        ev = step(line)
        if ev is None:
            continue
        if ev[0] != "move":
            body_events.append((i, ev))
            continue
        if not ev[9] or ev[4] is None or ev[5] is None:
            continue
        x0, y0, z0, x1, y1, z1, ext, arc = ev[1:9]
        pts = arc if arc is not None else [(x1, y1)]
        body_pts.extend(pts)
        if len(body_pts) > 30000:
            body_pts = _hull(body_pts)
        if ext:
            acc = objs[cur] if cur is not None else loose
            if not prev_ext and x0 is not None and y0 is not None:
                acc.add([(x0, y0)] + pts, z1)
            else:
                acc.add(pts, z1)
            if z1 is not None:
                if z1 > maxz:
                    maxz = z1
                if firstz is None:
                    firstz = z1
                if z1 <= firstz + EPS:
                    for px, py in pts:
                        if px < fl[0]:
                            fl[0] = px
                        if px > fl[2]:
                            fl[2] = px
                        if py < fl[1]:
                            fl[1] = py
                        if py > fl[3]:
                            fl[3] = py
                    if not prev_ext and x0 is not None and y0 is not None:
                        fl[0] = min(fl[0], x0)
                        fl[2] = max(fl[2], x0)
                        fl[1] = min(fl[1], y0)
                        fl[3] = max(fl[3], y0)
        prev_ext = ext

    for i in range(e, n):
        was = sim.homed
        ev = step(lines[i])
        if ev is not None:
            _note_fixed(fixed, ev, "end", i, was)

    why = []
    if not any(p["kind"] == "G28 Z" for p in fixed["probes"]):
        why.append("no Z-home probe (G28 Z) found in the start G-code")
    if not fixed["g29"]:
        why.append("no bed leveling line (G29 A) found in the start G-code")
    objects = []
    for oid, acc in objs.items():
        if acc.pts:
            objects.append({"id": oid, "name": acc.name, "hull": _round_hull(_hull(acc.pts)), "z": acc.maxz})
    if not objects and loose.pts:
        objects.append({"id": 0, "name": None, "hull": _round_hull(_hull(loose.pts)), "z": loose.maxz})
    return {
        "objects": objects,
        "body_hull": _round_hull(_hull(body_pts)) if body_pts else [],
        "first_layer_bbox": [round(v, 4) for v in fl] if firstz is not None else None,
        "max_z": maxz,
        "clearance": clearance,
        "bed": [list(p) for p in bed],
        "fixed": fixed,
        "hazards_ok": not why,
        "hazards_reason": "; ".join(why),
        "body_macros": [{"line": i + 1, "name": ev[1] if ev[0] == "macro" else ev[0]} for i, ev in body_events],
    }


# ---------------------------------------------------------------- placement rules

def _hazard_points(layout):
    f = layout["fixed"]
    return [(p["x"], p["y"], p["kind"]) for p in f["probes"] + f["sweeps"]]


def _hazard_segments(layout):
    return [(tuple(x["from"]), tuple(x["to"])) for x in layout["fixed"]["extrusions"]]


def _fixed_conflicts(layout, leftovers, first_only=False):
    """Conflicts that do not depend on the shift: the start G-code's own probe, sweep and purge spots."""
    R = layout["clearance"]
    out = []
    for k, lo in enumerate(leftovers):
        h = _tuples(lo["hull"])
        for x, y, kind in _hazard_points(layout):
            d = _pt_poly(x, y, h)
            if d < R - EPS:
                out.append("%s at (%g, %g) is %.1f mm from leftover %d, needs %g" % (kind, x, y, d, k, R))
                if first_only:
                    return out
        for a, b in _hazard_segments(layout):
            d = _seg_poly(a, b, h)
            if d < R - EPS:
                out.append("purge line (%g, %g)-(%g, %g) is %.1f mm from leftover %d, needs %g" % (a + b + (d, k, R)))
                if first_only:
                    return out
    return out


def _bed_bbox(bed):
    return _bbox(bed)


def _bed_fits(hull, dx, dy, bed, bb):
    x0, y0, x1, y1 = _bbox(hull)
    if x0 + dx < bb[0] - EPS or y0 + dy < bb[1] - EPS or x1 + dx > bb[2] + EPS or y1 + dy > bb[3] + EPS:
        return False
    if len(bed) == 4 and all(abs(p[0] - bb[0]) < EPS or abs(p[0] - bb[2]) < EPS for p in bed) \
            and all(abs(p[1] - bb[1]) < EPS or abs(p[1] - bb[3]) < EPS for p in bed):
        return True
    for x, y in hull:
        px, py = x + dx, y + dy
        if not _in_poly(px, py, bed) and min(_pt_seg(px, py, a, b) for a, b in _edges(bed)) > EPS:
            return False
    return True


def _check(layout, dx, dy, leftovers, first_only=False):
    R = layout["clearance"]
    out = []
    if leftovers and not layout.get("hazards_ok"):
        return ["the start G-code spots are unknown: %s" % (layout.get("hazards_reason") or "not checked")]
    bed = _tuples(layout["bed"])
    hull = _tuples(layout["body_hull"])
    if not bed:
        return ["the bed outline is unknown"]
    if not hull:
        return ["the job has no moves"]
    if not _bed_fits(hull, dx, dy, bed, _bed_bbox(bed)):
        out.append("the job would leave the bed")
        if first_only:
            return out
    sh = _shifted(hull, dx, dy)
    rects = [_shifted(_rect(g["rect"]), dx, dy) for g in layout["fixed"]["g29"] if g.get("moves_with_job")]
    near = _Near([lo["hull"] for lo in leftovers], R)
    for k, (h, a, b, c, d) in enumerate(near.items):
        x0, y0, x1, y1 = _bbox(sh)
        if x1 >= a and x0 <= c and y1 >= b and y0 <= d:
            dist = _poly_dist(h, sh)
            if dist < R - EPS:
                out.append("leftover %d is %.1f mm from the job, needs %g" % (k, dist, R))
                if first_only:
                    return out
        for r in rects:
            x0, y0, x1, y1 = _bbox(r)
            if x1 >= a and x0 <= c and y1 >= b and y0 <= d:
                dist = _poly_dist(h, r)
                if dist < R - EPS:
                    out.append("leftover %d is %.1f mm from the bed leveling area, needs %g" % (k, dist, R))
                    if first_only:
                        return out
    out += _fixed_conflicts(layout, leftovers, first_only)
    return out


def conflicts(layout, dx, dy, leftovers):
    """Why the job shifted by (dx, dy) cannot print beside these leftovers. Empty list: allowed."""
    return _check(layout, dx, dy, leftovers)


def keepable(layout, dx, dy):
    """True when the shifted objects stay clear of the start G-code's probe, sweep and purge spots of a later job."""
    if not layout.get("hazards_ok"):
        return False
    R = layout["clearance"]
    pts = _hazard_points(layout)
    segs = _hazard_segments(layout)
    for o in layout["objects"]:
        h = _shifted(_tuples(o["hull"]), dx, dy)
        x0, y0, x1, y1 = _bbox(h)
        x0 -= R
        y0 -= R
        x1 += R
        y1 += R
        for x, y, _k in pts:
            if x0 <= x <= x1 and y0 <= y <= y1 and _pt_poly(x, y, h) < R - EPS:
                return False
        for a, b in segs:
            if max(a[0], b[0]) >= x0 and min(a[0], b[0]) <= x1 and max(a[1], b[1]) >= y0 and min(a[1], b[1]) <= y1 and _seg_poly(a, b, h) < R - EPS:
                return False
    return True


def _axis(lo, hi, step):
    if hi < lo - EPS:
        return []
    vals = {round(lo, 3), round(hi, 3)}
    k = 1
    while lo + k * step < hi - EPS:
        vals.add(round(lo + k * step, 3))
        k += 1
    if lo - EPS <= 0 <= hi + EPS:
        vals.add(0.0)
    return sorted(vals)


def place(layout, leftovers, prefer_keepable=True, step=5):
    """Offset (dx, dy) for which conflicts() is empty, or None.

    Order: keepable first, then (0, 0), then closest to a bed corner (more jobs fit), then the smallest shift.
    """
    bed = _tuples(layout["bed"])
    hull = _tuples(layout["body_hull"])
    if not bed or not hull or (leftovers and not layout.get("hazards_ok")):
        return None
    R = layout["clearance"]
    if _fixed_conflicts(layout, leftovers, True):
        return None  # no shift moves the start G-code's own spots
    bb = _bed_bbox(bed)
    hb = _bbox(hull)
    xs = _axis(bb[0] - hb[0], bb[2] - hb[2], step)
    ys = _axis(bb[1] - hb[1], bb[3] - hb[3], step)
    # Distance of the shifted job to a leftover = distance of the offset to the Minkowski difference.
    shapes = [hull] + [_rect(g["rect"]) for g in layout["fixed"]["g29"] if g.get("moves_with_job")]
    zones = []
    for lo in leftovers:
        lh = _tuples(lo["hull"])
        for sh in shapes:
            m = _hull([(lx - sx, ly - sy) for lx, ly in lh for sx, sy in sh])
            x0, y0, x1, y1 = _bbox(m)
            zones.append((m, x0 - R, y0 - R, x1 + R, y1 + R))
    allowed = []
    for dx in xs:
        for dy in ys:
            if not _bed_fits(hull, dx, dy, bed, bb):
                continue
            ok = True
            for m, a, b, c, d in zones:
                if a <= dx <= c and b <= dy <= d and _pt_poly(dx, dy, m) < R - EPS:
                    ok = False
                    break
            if ok:
                allowed.append((dx, dy))
    ranked = []
    for dx, dy in allowed:
        x0, y0, x1, y1 = hb[0] + dx, hb[1] + dy, hb[2] + dx, hb[3] + dy
        corner = min(math.hypot(x0 - bb[0], y0 - bb[1]), math.hypot(x1 - bb[2], y0 - bb[1]),
                     math.hypot(x0 - bb[0], y1 - bb[3]), math.hypot(x1 - bb[2], y1 - bb[3]))
        keep = 0 if not prefer_keepable or keepable(layout, dx, dy) else 1
        ranked.append((keep, 0 if dx == 0 and dy == 0 else 1, round(corner, 6), math.hypot(dx, dy), dx, dy))
    ranked.sort()
    for r in ranked:
        if not _check(layout, r[4], r[5], leftovers, True):
            return (r[4], r[5])
    return None


# ---------------------------------------------------------------- rewriting

def _shift_line(line, dx, dy):
    """Shifts the X and Y words of a line; I and J of arcs are relative and stay."""
    toks = line.split(" ")
    for k in range(1, len(toks)):
        w = toks[k]
        if not w:
            continue
        h = w[0]
        if h == ";":
            break
        if h == "X" and dx:
            toks[k] = "X" + _fmt(float(w[1:]) + dx)
        elif h == "Y" and dy:
            toks[k] = "Y" + _fmt(float(w[1:]) + dy)
    return " ".join(toks)


def _without_z(line):
    toks = line.split(" ")
    for k in range(len(toks)):
        w = toks[k]
        if w[:1] == ";":
            break
        if w[:1] == "Z" and len(w) > 1:
            toks[k] = None
    return " ".join(t for t in toks if t is not None)


def _lift(h, rel, feed):
    out = ["G90", "G1 Z%s F%d" % (_fmt(h), LIFT_FEED)]
    if feed is not None and feed != LIFT_FEED:
        out.append("G1 F%s" % _fmt(feed))
    if rel:
        out.append("G91")
    return out


def rewrite(text, dx=0.0, dy=0.0, leftovers=(), margin=2.0):
    """Returns (new_text, report). Shifts the body and the G29 line by (dx, dy) and lifts travels over the leftovers.

    Lifts: a travel below H = tallest leftover + margin that passes within the clearance of a leftover, or starts
    at an unknown position, is wrapped in a lift to H and a drop back. Wipe and trash macros (G150*, G28 X/Y) get a
    lift before them. Both only after the first `G28 Z`: before it the bed is lowered by the previous print's end
    G-code and by G380 Z30, so a low nozzle cannot hit anything yet.
    """
    lines = text.split("\n")
    s, e = _sections(lines)
    clearance, _bed = _header(lines, s, e)
    dx = round(float(dx), 3)
    dy = round(float(dy), 3)
    shift = dx != 0 or dy != 0
    lefts = [lo for lo in leftovers if lo.get("hull")]
    near = _Near([lo["hull"] for lo in lefts], clearance) if lefts else None
    H = max(float(lo["z"]) for lo in lefts) + margin if lefts else None
    sim = _Sim()
    out = []
    lifts = []
    problems = []
    shifted = 0
    extra = 0

    def problem(msg):
        if len(problems) < _MAX_PROBLEMS:
            problems.append(msg)
        elif len(problems) == _MAX_PROBLEMS:
            problems.append("more problems not listed")

    for i, line in enumerate(lines):
        new = line
        if shift:
            if s <= i < e:
                if line[:3] in _MOVES and not sim.rel:
                    new = _shift_line(line, dx, dy)
            elif i < s:
                ls = line.lstrip()
                if ls[:5] == "G29 A":
                    new = line[:len(line) - len(ls)] + _shift_line(ls, dx, dy)
            if new != line:
                shifted += 1
        was_homed = sim.homed
        f0 = sim.f
        rel0 = sim.rel
        z_before = sim.z
        ev = sim.step(new)
        if ev is None or near is None:
            out.append(new)
            continue
        k = ev[0]
        if k == "move":
            x0, y0, z0, x1, y1, z1, ext, arc, has_xy = ev[1:]
            if not has_xy or not was_homed:
                out.append(new)
                continue
            unknown = x0 is None or y0 is None or x1 is None or y1 is None
            d = None if unknown else near.path(x0, y0, x1, y1, arc)
            if ext:
                if d is not None:
                    problem("line %d: extruding move %.1f mm from a leftover, needs %g" % (i + 1, d, clearance))
                out.append(new)
                continue
            low = z0 is None or z1 is None or min(z0, z1) < H
            if low and (unknown or d is not None):
                f1 = sim.f
                out += _lift(H, rel0, f0)
                out.append(_without_z(new))
                out += ["G90"]
                if z1 is not None:
                    out.append("G1 Z%s F%d" % (_fmt(z1), LIFT_FEED))
                if rel0:
                    out.append("G91")
                if f1 is not None and f1 != LIFT_FEED:
                    out.append("G1 F%s" % _fmt(f1))
                if z1 is None:
                    sim.z = H
                    problem("line %d: Z after a wrapped move is unknown, left at the lift height" % (i + 1))
                lifts.append({"line": i + 1, "kind": "travel", "z": H})
                extra += 1
                continue
            out.append(new)
        elif k == "macro":
            if was_homed and (z_before is None or z_before < H):
                out += _lift(H, rel0, None)
                lifts.append({"line": i + 1, "kind": "macro", "cmd": ev[1], "z": H})
                if ev[1].startswith("G150"):
                    sim.z = H
            out.append(new)
        else:
            if k == "probe" and ev[2] is not None:
                d = near.point(ev[2], ev[3])
                if d is not None:
                    problem("line %d: %s at (%g, %g) is %.1f mm from a leftover, needs %g" % (i + 1, ev[1], ev[2], ev[3], d, clearance))
            elif k == "sweep" and ev[1] is not None:
                d = near.point(ev[1], ev[2])
                if d is not None:
                    problem("line %d: sweep at (%g, %g) is %.1f mm from a leftover, needs %g" % (i + 1, ev[1], ev[2], d, clearance))
            elif k == "g29":
                d = near.poly(_rect([ev[1], ev[2], ev[1] + ev[3], ev[2] + ev[4]]))
                if d is not None:
                    problem("line %d: bed leveling area is %.1f mm from a leftover, needs %g" % (i + 1, d, clearance))
            out.append(new)
    report = {"dx": dx, "dy": dy, "shifted_lines": shifted, "lift_z": H, "lifts": lifts, "problems": problems}
    return "\n".join(out), report


def verify(text, leftovers, clearance):
    """Independent check of a final G-code. Empty list: safe.

    After the first `G28 Z` every extruding move must keep the clearance from each leftover, and every other XY move
    must either keep it or run above the tallest leftover. Probes, the G29 area and sweeps are checked from the start.
    """
    lines = text.split("\n")
    lefts = [lo for lo in leftovers if lo.get("hull")]
    if not lefts:
        return []
    near = _Near([lo["hull"] for lo in lefts], clearance)
    top = max(float(lo["z"]) for lo in lefts)
    sim = _Sim()
    out = []

    def flag(msg):
        if len(out) < _MAX_PROBLEMS:
            out.append(msg)
        elif len(out) == _MAX_PROBLEMS:
            out.append("more problems not listed")

    for i, line in enumerate(lines):
        was_homed = sim.homed
        z_before = sim.z
        ev = sim.step(line)
        if ev is None:
            continue
        k = ev[0]
        n = i + 1
        if k == "probe":
            if ev[2] is None:
                flag("line %d: %s at an unknown position" % (n, ev[1]))
            else:
                d = near.point(ev[2], ev[3])
                if d is not None:
                    flag("line %d: %s at (%g, %g) is %.1f mm from a leftover" % (n, ev[1], ev[2], ev[3], d))
        elif k == "sweep":
            if ev[1] is None:
                flag("line %d: sweep at an unknown position" % n)
            else:
                d = near.point(ev[1], ev[2])
                if d is not None:
                    flag("line %d: sweep at (%g, %g) is %.1f mm from a leftover" % (n, ev[1], ev[2], d))
        elif k == "g29":
            d = near.poly(_rect([ev[1], ev[2], ev[1] + ev[3], ev[2] + ev[4]]))
            if d is not None:
                flag("line %d: bed leveling area is %.1f mm from a leftover" % (n, d))
        elif not was_homed:
            continue
        elif k == "macro":
            if z_before is None or z_before < top:
                flag("line %d: %s at Z %s, below the leftover height %g, from an unknown position" % (n, ev[1], z_before, top))
        elif ev[9]:
            x0, y0, z0, x1, y1, z1, ext, arc = ev[1:9]
            unknown = x0 is None or y0 is None or x1 is None or y1 is None
            if ext:
                d = None if unknown else near.path(x0, y0, x1, y1, arc)
                if d is not None:
                    flag("line %d: extruding move %.1f mm from a leftover" % (n, d))
            elif z0 is None or z1 is None or min(z0, z1) < top:
                if unknown:
                    flag("line %d: travel from an unknown position below Z %g" % (n, top))
                else:
                    d = near.path(x0, y0, x1, y1, arc)
                    if d is not None:
                        flag("line %d: travel %.1f mm from a leftover at Z %s, below %g" % (n, d, min(z0, z1) if z0 is not None and z1 is not None else None, top))
    return out


# ---------------------------------------------------------------- .gcode.3mf

def _shift_bbox_json(text, dx, dy):
    def sub(m):
        v = [float(c) for c in m.group(2).split(",")]
        if len(v) != 4:
            return m.group(0)
        v = [v[0] + dx, v[1] + dy, v[2] + dx, v[3] + dy]
        return m.group(1) + "[" + ",".join(repr(round(c, 6)) for c in v) + "]"
    return _BBOX_JSON.sub(sub, text)


def rewrite_3mf(src_path, dst_path, dx, dy, leftovers, margin=2.0, plate=None):
    """Copies a .gcode.3mf with the G-code of one plate (default: the lowest number) rewritten.

    The plate's md5 file and the bounding boxes in its json follow. Every other entry keeps its bytes and its place.
    Returns the rewrite report plus the plate number and md5.
    """
    dx = round(float(dx), 3)
    dy = round(float(dy), 3)
    with zipfile.ZipFile(src_path) as zi:
        infos = zi.infolist()
        nums = sorted(int(m.group(1)) for m in (_PLATE_GCODE.search(i.filename) for i in infos) if m)
        if not nums:
            raise ValueError("no plate G-code in %s" % src_path)
        num = plate if plate is not None else nums[0]
        base = "Metadata/plate_%d" % num
        if base + ".gcode" not in {i.filename for i in infos}:
            raise ValueError("plate %d is not in %s" % (num, src_path))
        text = zi.read(base + ".gcode").decode("utf-8", "surrogateescape")
        new, report = rewrite(text, dx, dy, leftovers, margin)
        data = new.encode("utf-8", "surrogateescape")
        md5 = hashlib.md5(data).hexdigest()
        with zipfile.ZipFile(dst_path, "w") as zo:
            for info in infos:
                raw = zi.read(info)
                name = info.filename
                if name == base + ".gcode":
                    raw = data
                elif name == base + ".gcode.md5":
                    old = raw.decode("ascii", "replace")
                    code = md5 if old.strip() != old.strip().upper() else md5.upper()
                    raw = (code + ("\n" if old.endswith("\n") else "")).encode("ascii")
                elif name == base + ".json" and (dx or dy):
                    raw = _shift_bbox_json(raw.decode("utf-8"), dx, dy).encode("utf-8")
                zinfo = copy(info)
                zinfo.flag_bits = 0
                zo.writestr(zinfo, raw, compress_type=info.compress_type)
    report["plate"] = num
    report["md5"] = md5
    return report
