//! Lets a sliced print share the plate with parts of earlier prints, without reslicing.
//!
//! The G-code is shifted in X/Y to a free spot, and travels that come near an old part get a Z lift. The start G-code
//! stays at its fixed bed positions (homing, probing, purge line), so those spots are checked against the old parts too.
use super::fail::{Fail, Res};
use super::files;
use crate::py::g;
use md5::{Digest, Md5};
use regex::{Captures, Regex};
use serde_json::{Value, json};
use std::f64::consts::PI;
use std::io::{Cursor, Read, Write};
use std::path::Path;
use std::sync::LazyLock;

/// mm; the toolhead footprint radius when the header has none.
pub const DEFAULT_CLEARANCE: f64 = 81.0;
/// mm/min for lifts and drops; the Z axis is slow.
const LIFT_FEED: f64 = 1200.0;
/// mm above the tallest old part.
const MARGIN: f64 = 2.0;
/// mm between two offsets that `place` tries.
const STEP: f64 = 5.0;
/// mm; arcs are sampled so the polygon stays outside the true arc by at most this.
const ARC_TOLERANCE: f64 = 0.05;
const EPS: f64 = 1e-6;
const MAX_PROBLEMS: usize = 20;
/// Points kept before they are reduced to their hull.
const MAX_POINTS: usize = 30000;

static BBOX_JSON: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"("bbox(?:_all)?"\s*:\s*)\[([^\]]*)\]"#).unwrap());

pub type Point = (f64, f64);
type Rect = (f64, f64, f64, f64);

// -- geometry --

/// Convex hull, counter-clockwise, collinear points dropped (monotone chain).
pub fn hull(points: &[Point]) -> Vec<Point> {
    let mut pts = points.to_vec();
    pts.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.total_cmp(&b.1)));
    pts.dedup();
    if pts.len() < 3 {
        return pts;
    }
    fn half(points: impl Iterator<Item = Point>) -> Vec<Point> {
        let mut h: Vec<Point> = Vec::new();
        for p in points {
            while h.len() >= 2 && orient(h[h.len() - 2], h[h.len() - 1], p) <= 0.0 {
                h.pop();
            }
            h.push(p);
        }
        h.pop();
        h
    }
    let mut out = half(pts.iter().copied());
    out.extend(half(pts.iter().rev().copied()));
    out
}

fn bbox(poly: &[Point]) -> Rect {
    let start = (f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY);
    poly.iter().fold(start, |b, p| (b.0.min(p.0), b.1.min(p.1), b.2.max(p.0), b.3.max(p.1)))
}

fn grown(b: Rect, r: f64) -> Rect {
    (b.0 - r, b.1 - r, b.2 + r, b.3 + r)
}

fn overlap(a: Rect, b: Rect) -> bool {
    a.2 >= b.0 && a.0 <= b.2 && a.3 >= b.1 && a.1 <= b.3
}

fn edges(poly: &[Point]) -> impl Iterator<Item = (Point, Point)> + '_ {
    let n = poly.len();
    (0..if n == 2 { 1 } else { n }).map(move |i| (poly[i], poly[(i + 1) % n]))
}

fn point_segment(p: Point, a: Point, b: Point) -> f64 {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let length = dx * dx + dy * dy;
    let t = if length == 0.0 { 0.0 } else { (((p.0 - a.0) * dx + (p.1 - a.1) * dy) / length).clamp(0.0, 1.0) };
    (p.0 - a.0 - t * dx).hypot(p.1 - a.1 - t * dy)
}

fn orient(a: Point, b: Point, c: Point) -> f64 {
    (b.0 - a.0) * (c.1 - a.1) - (b.1 - a.1) * (c.0 - a.0)
}

fn segment_segment(a: Point, b: Point, c: Point, d: Point) -> f64 {
    let split = |o: f64, p: f64| (o > 0.0 && p < 0.0) || (o < 0.0 && p > 0.0);
    if split(orient(a, b, c), orient(a, b, d)) && split(orient(c, d, a), orient(c, d, b)) {
        return 0.0;
    }
    point_segment(a, c, d).min(point_segment(b, c, d)).min(point_segment(c, a, b)).min(point_segment(d, a, b))
}

/// Ray casting; points on the boundary may count either way.
fn inside(p: Point, poly: &[Point]) -> bool {
    let n = poly.len();
    let crossed = |i: usize| {
        let ((xi, yi), (xj, yj)) = (poly[i], poly[(i + n - 1) % n]);
        (yi > p.1) != (yj > p.1) && p.0 < (xj - xi) * (p.1 - yi) / (yj - yi) + xi
    };
    n >= 3 && (0..n).filter(|i| crossed(*i)).count() % 2 == 1
}

fn least(distances: impl Iterator<Item = f64>) -> f64 {
    distances.fold(f64::INFINITY, f64::min)
}

pub fn point_poly(p: Point, poly: &[Point]) -> f64 {
    if inside(p, poly) { 0.0 } else { least(edges(poly).map(|(a, b)| point_segment(p, a, b))) }
}

pub fn segment_poly(a: Point, b: Point, poly: &[Point]) -> f64 {
    if inside(a, poly) { 0.0 } else { least(edges(poly).map(|(c, d)| segment_segment(a, b, c, d))) }
}

/// Distance between two polygons, 0 when they touch or overlap.
pub fn poly_poly(a: &[Point], b: &[Point]) -> f64 {
    if inside(b[0], a) || inside(a[0], b) {
        return 0.0;
    }
    least(edges(a).map(|(p, q)| least(edges(b).map(|(r, s)| segment_segment(p, q, r, s)))))
}

fn rect_poly(r: Rect) -> Vec<Point> {
    vec![(r.0, r.1), (r.2, r.1), (r.2, r.3), (r.0, r.3)]
}

pub fn shifted(poly: &[Point], by: Point) -> Vec<Point> {
    poly.iter().map(|p| (p.0 + by.0, p.1 + by.1)).collect()
}

/// Points along an arc, end point included. The polygon stays outside the true arc.
fn arc_points(from: Point, to: Point, i: f64, j: f64, clockwise: bool) -> Vec<Point> {
    let (cx, cy, r) = (from.0 + i, from.1 + j, i.hypot(j));
    if r < 1e-9 {
        return vec![to];
    }
    let start = (from.1 - cy).atan2(from.0 - cx);
    let sweep = if (to.0 - from.0).abs() < 1e-6 && (to.1 - from.1).abs() < 1e-6 {
        2.0 * PI
    } else {
        let end = (to.1 - cy).atan2(to.0 - cx);
        if clockwise { start - end } else { end - start }.rem_euclid(2.0 * PI)
    };
    let step = if r > ARC_TOLERANCE { 2.0 * (1.0 - ARC_TOLERANCE / r).acos() } else { PI };
    let n = (sweep / step).ceil().max(1.0);
    let (outer, sign) = (r + ARC_TOLERANCE, if clockwise { -1.0 } else { 1.0 });
    let mut points: Vec<Point> =
        (1..n as usize).map(|k| start + sign * sweep * k as f64 / n).map(|a| (cx + outer * a.cos(), cy + outer * a.sin())).collect();
    points.push(to);
    points
}

fn rounded(v: f64, digits: usize) -> f64 {
    format!("{v:.digits$}").parse().unwrap_or(v)
}

/// A G-code number: three decimals, no trailing zeros.
fn number(v: f64) -> String {
    let text = format!("{v:.3}");
    let text = text.trim_end_matches('0').trim_end_matches('.');
    if text == "-0" || text.is_empty() { "0".into() } else { text.into() }
}

// -- G-code state --

struct Move {
    from: (Option<f64>, Option<f64>, Option<f64>),
    to: (Option<f64>, Option<f64>, Option<f64>),
    extrudes: bool,
    arc: Option<Vec<Point>>,
    has_xy: bool,
}

impl Move {
    fn start(&self) -> Option<Point> {
        self.from.0.zip(self.from.1)
    }

    fn end(&self) -> Option<Point> {
        self.to.0.zip(self.to.1)
    }

    /// The lower of both ends; None when one is unknown.
    fn low(&self) -> Option<f64> {
        self.from.2.zip(self.to.2).map(|(a, b)| a.min(b))
    }

    /// True when it runs, or may run, below the height.
    fn below(&self, height: f64) -> bool {
        self.low().is_none_or(|z| z < height)
    }

    /// Every point of the path; None when an end is unknown.
    fn path(&self) -> Option<Vec<Point>> {
        let (start, end) = self.start().zip(self.end())?;
        let mut path = vec![start];
        path.extend(self.arc.clone().unwrap_or_else(|| vec![end]));
        Some(path)
    }
}

enum Step {
    Move(Move),
    Probe(String, Option<Point>),
    Sweep(Option<Point>),
    Level(Rect),
    Macro(String),
}

/// Follows position, Z, feed and modes line by line. Unknown values are None.
#[derive(Default)]
struct Sim {
    x: Option<f64>,
    y: Option<f64>,
    z: Option<f64>,
    feed: Option<f64>,
    relative: bool,
    absolute_e: bool,
    e: f64,
    homed: bool,
}

impl Sim {
    fn at(&self) -> Option<Point> {
        self.x.zip(self.y)
    }

    fn step(&mut self, line: &str) -> Option<Step> {
        let line = line.trim_start_matches([' ', '\t']);
        if !line.starts_with(['G', 'M']) {
            return None;
        }
        let mut words = line.split(';').next()?.split_whitespace();
        let command = words.next()?;
        match command {
            "G0" | "G1" | "G2" | "G3" => return self.go(command, words),
            "G90" => self.relative = false,
            "G91" => self.relative = true,
            "M83" => self.absolute_e = false,
            "M82" => self.absolute_e = true,
            "G92" => {
                for w in words {
                    match w.as_bytes()[0] {
                        b'E' => self.e = w[1..].parse().unwrap_or(0.0),
                        b'X' => self.x = None,
                        b'Y' => self.y = None,
                        b'Z' => self.z = None,
                        _ => {}
                    }
                }
            }
            "G28" => {
                let axes: Vec<u8> = words.map(|w| w.as_bytes()[0]).filter(|c| b"XYZ".contains(c)).collect();
                if axes == b"Z" {
                    self.z = Some(0.0);
                    self.homed = true;
                    return Some(Step::Probe("G28 Z".into(), self.at()));
                }
                (self.x, self.y) = (None, None);
                if axes.is_empty() || axes.contains(&b'Z') {
                    self.z = None;
                }
                return Some(Step::Macro("G28".into()));
            }
            "G29" => {
                let mut found = [None; 4];
                for w in words {
                    if let Some(k) = b"XYIJ".iter().position(|c| *c == w.as_bytes()[0]) {
                        found[k] = w[1..].parse::<f64>().ok();
                    }
                }
                let [Some(x), Some(y), Some(i), Some(j)] = found else { return None };
                return Some(Step::Level((x, y, x + i, y + j)));
            }
            "G380" => self.z = None, // lowers the bed
            _ if command.starts_with("G28.14") => {
                if words.any(|w| w.starts_with('D')) {
                    return None; // a reset of the stored value, no motion
                }
                self.z = Some(0.0); // the probe ends with the nozzle on the bed; the purge line is relative to it
                return Some(Step::Probe(command.into(), self.at()));
            }
            _ if command.starts_with("G150") => {
                (self.x, self.y) = (None, None); // wiper and trash can: the end position is not known, Z is kept
                return Some(Step::Macro(command.into()));
            }
            _ if command.starts_with("M970") => return Some(Step::Sweep(self.at())),
            _ => {}
        }
        None
    }

    fn go<'a>(&mut self, command: &str, words: impl Iterator<Item = &'a str>) -> Option<Step> {
        let mut found = [None; 7];
        for w in words {
            if let Some(k) = b"XYZEFIJ".iter().position(|c| *c == w.as_bytes()[0]) {
                found[k] = Some(w[1..].parse::<f64>().ok()?);
            }
        }
        let [x, y, z, e, f, i, j] = found;
        let from = (self.x, self.y, self.z);
        let relative = self.relative;
        let next = |old: Option<f64>, new: Option<f64>| match new {
            None => old,
            Some(n) if relative => old.map(|o| o + n),
            new => new,
        };
        let to = (next(from.0, x), next(from.1, y), next(from.2, z));
        let extrudes = match e {
            Some(e) if self.absolute_e => e > std::mem::replace(&mut self.e, e) + 1e-9,
            Some(e) => e > 0.0,
            None => false,
        };
        self.feed = f.or(self.feed);
        (self.x, self.y, self.z) = to;
        let mut step = Move { from, to, extrudes, arc: None, has_xy: x.is_some() || y.is_some() };
        if command == "G2" || command == "G3" {
            step.has_xy = true;
            step.arc = Some(match (step.start(), step.end()) {
                (Some(a), Some(b)) => arc_points(a, b, i.unwrap_or(0.0), j.unwrap_or(0.0), command == "G2"),
                (None, Some(b)) => vec![b],
                _ => Vec::new(),
            });
        }
        Some(Step::Move(step))
    }
}

/// Distance of points, paths and polygons to the hulls of old parts; None when all are at least `r` away.
struct Near {
    r: f64,
    items: Vec<(Vec<Point>, Rect)>,
}

impl Near {
    fn new(leftovers: &[Part], r: f64) -> Self {
        Near { r, items: leftovers.iter().map(|l| (l.hull.clone(), grown(bbox(&l.hull), r))).collect() }
    }

    fn best(&self, around: Rect, distance: impl Fn(&[Point]) -> f64) -> Option<f64> {
        let near = self.items.iter().filter(|(_, zone)| overlap(around, *zone)).map(|(hull, _)| distance(hull));
        Some(least(near)).filter(|d| *d < self.r - EPS)
    }

    fn point(&self, p: Point) -> Option<f64> {
        self.best((p.0, p.1, p.0, p.1), |hull| point_poly(p, hull))
    }

    fn path(&self, path: &[Point]) -> Option<f64> {
        let pairs = path.windows(2).filter_map(|w| self.best(bbox(w), |hull| segment_poly(w[0], w[1], hull)));
        pairs.reduce(f64::min)
    }

    fn poly(&self, poly: &[Point]) -> Option<f64> {
        self.best(bbox(poly), |hull| poly_poly(hull, poly))
    }
}

// -- reading --

/// An object on the plate: its convex footprint and its height.
#[derive(Clone)]
pub struct Part {
    pub hull: Vec<Point>,
    pub z: f64,
}

impl Part {
    pub fn read(v: &Value) -> Self {
        Part { hull: points(&v["hull"]), z: v["z"].as_f64().unwrap_or(0.0) }
    }
}

pub fn points(v: &Value) -> Vec<Point> {
    let pair = |p: &Value| Some((p[0].as_f64()?, p[1].as_f64()?));
    v.as_array().into_iter().flatten().filter_map(pair).collect()
}

fn pairs(points: &[Point]) -> Value {
    points.iter().map(|p| json!([p.0, p.1])).collect()
}

/// What a file puts on the plate, and the spots its start G-code touches.
pub struct Layout {
    pub objects: Vec<Part>,
    /// Every XY move of the body.
    pub body: Vec<Point>,
    pub clearance: f64,
    pub bed: Vec<Point>,
    probes: Vec<(Point, String)>,
    sweeps: Vec<Point>,
    /// Bed leveling areas; they move with the job.
    level: Vec<Rect>,
    /// The purge line.
    purge: Vec<(Point, Point)>,
    /// Why the start G-code's spots are not known; empty when they are.
    pub unknown: String,
}

impl Layout {
    /// The shape of the files that earlier versions stored.
    pub fn to_json(&self) -> Value {
        let spot = |p: &Point, kind: &str| json!({"x": p.0, "y": p.1, "kind": kind});
        json!({
            "objects": self.objects.iter().map(|o| json!({"hull": pairs(&o.hull), "z": o.z})).collect::<Vec<_>>(),
            "body_hull": pairs(&self.body), "clearance": self.clearance, "bed": pairs(&self.bed),
            "fixed": {
                "probes": self.probes.iter().map(|(p, kind)| spot(p, kind)).collect::<Vec<_>>(),
                "sweeps": self.sweeps.iter().map(|p| spot(p, "M970")).collect::<Vec<_>>(),
                "g29": self.level.iter().map(|r| json!({"rect": [r.0, r.1, r.2, r.3], "moves_with_job": true})).collect::<Vec<_>>(),
                "extrusions": self.purge.iter().map(|(a, b)| json!({"from": [a.0, a.1], "to": [b.0, b.1]})).collect::<Vec<_>>(),
            },
            "hazards_ok": self.unknown.is_empty(), "hazards_reason": self.unknown,
        })
    }

    pub fn read(v: &Value) -> Option<Self> {
        let list = |key: &str| v["fixed"][key].as_array().map(Vec::as_slice).unwrap_or_default();
        let spot = |p: &Value| Some((p["x"].as_f64()?, p["y"].as_f64()?));
        let pair = |p: &Value| Some((p[0].as_f64()?, p[1].as_f64()?));
        let rect = |r: &Value| Some((r[0].as_f64()?, r[1].as_f64()?, r[2].as_f64()?, r[3].as_f64()?));
        let reason = v["hazards_reason"].as_str().filter(|r| !r.is_empty()).unwrap_or("not checked");
        Some(Layout {
            objects: v["objects"].as_array()?.iter().map(Part::read).collect(),
            body: points(&v["body_hull"]),
            clearance: v["clearance"].as_f64()?,
            bed: points(&v["bed"]),
            probes: list("probes").iter().filter_map(|p| Some((spot(p)?, p["kind"].as_str()?.into()))).collect(),
            sweeps: list("sweeps").iter().filter_map(spot).collect(),
            level: list("g29").iter().filter(|a| a["moves_with_job"] == true).filter_map(|a| rect(&a["rect"])).collect(),
            purge: list("extrusions").iter().filter_map(|p| pair(&p["from"]).zip(pair(&p["to"]))).collect(),
            unknown: if v["hazards_ok"] == true { String::new() } else { reason.into() },
        })
    }

    fn note(&mut self, step: Step, start: bool, was_homed: bool) {
        let same = |a: &Point, b: &Point| (a.0 - b.0).abs() < 1e-6 && (a.1 - b.1).abs() < 1e-6;
        match step {
            Step::Probe(kind, Some(at)) if !self.probes.iter().any(|(p, k)| same(p, &at) && *k == kind) => self.probes.push((at, kind)),
            Step::Sweep(Some(at)) if !self.sweeps.iter().any(|p| same(p, &at)) => self.sweeps.push(at),
            Step::Level(rect) if !self.level.contains(&rect) => self.level.push(rect),
            Step::Move(m) if was_homed && start && m.has_xy && m.extrudes => self.purge.extend(m.start().zip(m.end())),
            _ => {}
        }
    }
}

/// Index range of the print body between the start and end G-code. Browser-sliced files have no slicer markers: their
/// body starts at the filament start comment (or the first layer change) and ends at the filament end comment.
pub fn sections(lines: &[&str]) -> (usize, usize) {
    let first = |marks: &[&str]| lines.iter().position(|l| marks.iter().any(|m| l.starts_with(m)));
    let start = first(&["; MACHINE_START_GCODE_END"]).map(|i| i + 1);
    let start = start.or_else(|| first(&["; filament start gcode", "; CHANGE_LAYER", ";LAYER_CHANGE"])).unwrap_or(0);
    let last = |mark: &str| lines[start..].iter().rposition(|l| l.starts_with(mark)).map(|i| start + i);
    (start, last("; MACHINE_END_GCODE_START").or_else(|| last("; filament end gcode")).unwrap_or(lines.len()))
}

/// Clearance and bed from `; key = value` lines before the body or after the end G-code; anywhere without markers.
fn header(lines: &[&str], (start, end): (usize, usize)) -> (f64, Vec<Point>) {
    let outside = if start == 0 && end == lines.len() { [lines, &[]] } else { [&lines[..start], &lines[end..]] };
    let (mut clearance, mut bed) = (None::<f64>, Vec::new());
    for (key, value) in outside.into_iter().flatten().filter_map(|l| l.strip_prefix("; ")?.split_once(" = ")) {
        match key.trim() {
            "extruder_clearance_max_radius" | "extruder_clearance_radius" => {
                if let Ok(v) = value.trim().parse::<f64>() {
                    clearance = Some(clearance.map_or(v, |c| c.max(v)));
                }
            }
            "printable_area" => {
                let corner = |p: &str| p.split_once('x').and_then(|(x, y)| Some((x.trim().parse().ok()?, y.trim().parse().ok()?)));
                bed = value.trim().split(',').map(corner).collect::<Option<Vec<Point>>>().unwrap_or_default();
            }
            _ => {}
        }
    }
    (clearance.unwrap_or(DEFAULT_CLEARANCE), bed)
}

/// The points and the height of one object while the body is read.
#[derive(Default)]
struct Outline {
    points: Vec<Point>,
    z: f64,
}

impl Outline {
    fn add(&mut self, points: &[Point], z: Option<f64>) {
        self.points.extend(points);
        self.z = self.z.max(z.unwrap_or(0.0));
        reduce(&mut self.points);
    }

    fn part(&self) -> Option<Part> {
        if self.points.is_empty() { None } else { Some(Part { hull: outline(&self.points), z: self.z }) }
    }
}

fn reduce(points: &mut Vec<Point>) {
    if points.len() > MAX_POINTS {
        *points = hull(points);
    }
}

fn outline(points: &[Point]) -> Vec<Point> {
    hull(points).iter().map(|p| (rounded(p.0, 4), rounded(p.1, 4))).collect()
}

/// The object number of a marker comment: Some(None) after an object, None for another comment.
fn object_mark(line: &str) -> Option<Option<i64>> {
    if line.starts_with("; stop") && line.contains("printing object") {
        return Some(None);
    }
    if line.starts_with("; start printing object") {
        return Some(line.rsplit_once(':').and_then(|(_, id)| id.trim().parse().ok()));
    }
    let rest = line.strip_prefix("; printing object ")?;
    Some(rest.rsplit_once(" id:").and_then(|(_, id)| id.split_whitespace().next()?.parse().ok()))
}

/// One pass over the G-code.
pub fn parse(text: &str) -> Layout {
    let lines: Vec<&str> = text.split('\n').collect();
    let (start, end) = sections(&lines);
    let (clearance, bed) = header(&lines, (start, end));
    let mut out = Layout {
        objects: Vec::new(),
        body: Vec::new(),
        clearance,
        bed,
        probes: Vec::new(),
        sweeps: Vec::new(),
        level: Vec::new(),
        purge: Vec::new(),
        unknown: String::new(),
    };
    let mut sim = Sim::default();
    let fixed = |sim: &mut Sim, out: &mut Layout, lines: &[&str], start: bool| {
        for line in lines {
            let was_homed = sim.homed;
            if let Some(step) = sim.step(line) {
                out.note(step, start, was_homed);
            }
        }
    };
    fixed(&mut sim, &mut out, &lines[..start], true);

    let mut body: Vec<Point> = Vec::new();
    let mut objects: Vec<(i64, Outline)> = Vec::new();
    let (mut loose, mut current, mut extruded) = (Outline::default(), None, false);
    for line in &lines[start..end] {
        if line.starts_with(';') {
            if let Some(id) = object_mark(line) {
                current = id.map(|id| {
                    objects.iter().position(|(known, _)| *known == id).unwrap_or_else(|| {
                        objects.push((id, Outline::default()));
                        objects.len() - 1
                    })
                });
            }
            continue;
        }
        let Some(Step::Move(m)) = sim.step(line) else { continue };
        let Some(to) = m.end().filter(|_| m.has_xy) else { continue };
        let path = m.arc.clone().unwrap_or_else(|| vec![to]);
        body.extend(&path);
        reduce(&mut body);
        if m.extrudes {
            let outline = current.map_or(&mut loose, |i: usize| &mut objects[i].1);
            if let Some(from) = m.start().filter(|_| !extruded) {
                outline.points.push(from);
            }
            outline.add(&path, m.to.2);
        }
        extruded = m.extrudes;
    }
    fixed(&mut sim, &mut out, &lines[end..], false);

    let mut why = Vec::new();
    if !out.probes.iter().any(|(_, kind)| kind == "G28 Z") {
        why.push("no Z-home probe (G28 Z) found in the start G-code");
    }
    if out.level.is_empty() {
        why.push("no bed leveling line (G29 A) found in the start G-code");
    }
    out.unknown = why.join("; ");
    out.objects = objects.iter().filter_map(|(_, o)| o.part()).collect();
    if out.objects.is_empty() {
        out.objects.extend(loose.part());
    }
    out.body = outline(&body);
    out
}

// -- placement rules --

impl Layout {
    /// Conflicts that do not depend on the shift: the start G-code's own probe, sweep and purge spots.
    fn fixed_conflicts(&self, leftovers: &[Part]) -> Vec<String> {
        let r = self.clearance;
        let mut out = Vec::new();
        for (k, l) in leftovers.iter().enumerate() {
            for (p, kind) in self.probes.iter().map(|(p, kind)| (p, kind.as_str())).chain(self.sweeps.iter().map(|p| (p, "M970"))) {
                let d = point_poly(*p, &l.hull);
                if d < r - EPS {
                    out.push(format!("{kind} at ({}, {}) is {d:.1} mm from leftover {k}, needs {}", g(p.0), g(p.1), g(r)));
                }
            }
            for (a, b) in &self.purge {
                let d = segment_poly(*a, *b, &l.hull);
                if d < r - EPS {
                    let line = format!("purge line ({}, {})-({}, {})", g(a.0), g(a.1), g(b.0), g(b.1));
                    out.push(format!("{line} is {d:.1} mm from leftover {k}, needs {}", g(r)));
                }
            }
        }
        out
    }

    fn on_bed(&self, by: Point) -> bool {
        let (body, bed) = (bbox(&self.body), bbox(&self.bed));
        if body.0 + by.0 < bed.0 - EPS || body.1 + by.1 < bed.1 - EPS || body.2 + by.0 > bed.2 + EPS || body.3 + by.1 > bed.3 + EPS {
            return false;
        }
        let either = |v: f64, a: f64, b: f64| (v - a).abs() < EPS || (v - b).abs() < EPS;
        if self.bed.len() == 4 && self.bed.iter().all(|p| either(p.0, bed.0, bed.2) && either(p.1, bed.1, bed.3)) {
            return true; // a plain rectangle
        }
        shifted(&self.body, by).into_iter().all(|p| point_poly(p, &self.bed) <= EPS)
    }

    /// Why the job shifted by `by` cannot print beside these old parts. Empty: allowed.
    pub fn conflicts(&self, by: Point, leftovers: &[Part]) -> Vec<String> {
        if !leftovers.is_empty() && !self.unknown.is_empty() {
            return vec![format!("the start G-code spots are unknown: {}", self.unknown)];
        }
        if self.bed.is_empty() {
            return vec!["the bed outline is unknown".into()];
        }
        if self.body.is_empty() {
            return vec!["the job has no moves".into()];
        }
        let mut out = Vec::new();
        if !self.on_bed(by) {
            out.push("the job would leave the bed".into());
        }
        let job = shifted(&self.body, by);
        let level: Vec<Vec<Point>> = self.level.iter().map(|r| shifted(&rect_poly(*r), by)).collect();
        for (k, l) in leftovers.iter().enumerate() {
            let near = Near::new(std::slice::from_ref(l), self.clearance);
            let shapes = std::iter::once((&job, "the job")).chain(level.iter().map(|r| (r, "the bed leveling area")));
            for (shape, what) in shapes {
                if let Some(d) = near.poly(shape) {
                    out.push(format!("leftover {k} is {d:.1} mm from {what}, needs {}", g(self.clearance)));
                }
            }
        }
        out.extend(self.fixed_conflicts(leftovers));
        out
    }

    /// True when the shifted objects stay clear of the start G-code's probe, sweep and purge spots of a later job.
    pub fn keepable(&self, by: Point) -> bool {
        let clear = |o: &Part| {
            let hull = shifted(&o.hull, by);
            let zone = grown(bbox(&hull), self.clearance);
            let far = |around: Rect, d: &dyn Fn() -> f64| !overlap(around, zone) || d() >= self.clearance - EPS;
            self.probes.iter().map(|(p, _)| p).chain(&self.sweeps).all(|p| far((p.0, p.1, p.0, p.1), &|| point_poly(*p, &hull)))
                && self.purge.iter().all(|(a, b)| far(bbox(&[*a, *b]), &|| segment_poly(*a, *b, &hull)))
        };
        self.unknown.is_empty() && self.objects.iter().all(clear)
    }

    /// The offset for which `conflicts` is empty, or None. Order: keepable first, then no shift, then closest to a bed
    /// corner (more jobs fit), then the smallest shift.
    pub fn place(&self, leftovers: &[Part], prefer_keepable: bool) -> Option<Point> {
        if self.bed.is_empty() || self.body.is_empty() || (!leftovers.is_empty() && !self.unknown.is_empty()) {
            return None;
        }
        if !self.fixed_conflicts(leftovers).is_empty() {
            return None; // no shift moves the start G-code's own spots
        }
        let (bed, body) = (bbox(&self.bed), bbox(&self.body));
        // Distance of the shifted job to an old part = distance of the offset to the Minkowski difference.
        let shapes: Vec<Vec<Point>> = std::iter::once(self.body.clone()).chain(self.level.iter().map(|r| rect_poly(*r))).collect();
        let mut zones = Vec::new();
        for l in leftovers {
            for shape in &shapes {
                let all: Vec<Point> = l.hull.iter().flat_map(|p| shape.iter().map(move |s| (p.0 - s.0, p.1 - s.1))).collect();
                zones.push(Part { hull: hull(&all), z: 0.0 });
            }
        }
        let near = Near::new(&zones, self.clearance);
        let mut ranked = Vec::new();
        for dx in offsets(bed.0 - body.0, bed.2 - body.2) {
            for dy in offsets(bed.1 - body.1, bed.3 - body.3) {
                let by = (dx, dy);
                if !self.on_bed(by) || near.point(by).is_some() {
                    continue;
                }
                let (left, low) = (body.0 + dx - bed.0, body.1 + dy - bed.1);
                let (right, high) = (body.2 + dx - bed.2, body.3 + dy - bed.3);
                let corner = left.hypot(low).min(right.hypot(low)).min(left.hypot(high)).min(right.hypot(high));
                let keep = !prefer_keepable || self.keepable(by);
                ranked.push((!keep, by != (0.0, 0.0), [rounded(corner, 6), dx.hypot(dy), dx, dy]));
            }
        }
        ranked.sort_by(|a, b| (a.0, a.1).cmp(&(b.0, b.1)).then_with(|| a.2.partial_cmp(&b.2).unwrap_or(std::cmp::Ordering::Equal)));
        ranked.into_iter().map(|(_, _, r)| (r[2], r[3])).find(|by| self.conflicts(*by, leftovers).is_empty())
    }
}

/// The offsets to try on one axis: both ends, every step between them, and no shift.
fn offsets(low: f64, high: f64) -> Vec<f64> {
    if high < low - EPS {
        return Vec::new();
    }
    let mut out = vec![rounded(low, 3), rounded(high, 3)];
    out.extend((1..).map(|k| low + k as f64 * STEP).take_while(|v| *v < high - EPS).map(|v| rounded(v, 3)));
    if low - EPS <= 0.0 && high + EPS >= 0.0 {
        out.push(0.0);
    }
    out.iter_mut().for_each(|v| *v += 0.0); // -0.0 and 0.0 are the same offset
    out.sort_by(f64::total_cmp);
    out.dedup();
    out
}

// -- rewriting --

/// Shift the X and Y words of a line; I and J of arcs are relative and stay.
fn shift_line(line: &str, by: Point) -> Result<String, String> {
    let mut comment = false;
    let word = |(k, w): (usize, &str)| {
        comment = comment || (k > 0 && w.starts_with(';'));
        let (axis, d) = match w.as_bytes().first() {
            Some(b'X') if by.0 != 0.0 => ("X", by.0),
            Some(b'Y') if by.1 != 0.0 => ("Y", by.1),
            _ => return Ok(w.to_string()),
        };
        if k == 0 || comment {
            return Ok(w.to_string());
        }
        let v: f64 = w[1..].trim().parse().map_err(|_| format!("could not convert string to float: '{}'", &w[1..]))?;
        Ok(format!("{axis}{}", number(v + d)))
    };
    Ok(line.split(' ').enumerate().map(word).collect::<Result<Vec<_>, String>>()?.join(" "))
}

fn without_z(line: &str) -> String {
    let mut comment = false;
    let keep = |w: &&str| {
        comment = comment || w.starts_with(';');
        comment || !(w.starts_with('Z') && w.len() > 1)
    };
    line.split(' ').filter(keep).collect::<Vec<_>>().join(" ")
}

fn height(z: f64) -> String {
    format!("G1 Z{} F{LIFT_FEED}", number(z))
}

fn feed(f: Option<f64>) -> Option<String> {
    f.filter(|f| *f != LIFT_FEED).map(|f| format!("G1 F{}", number(f)))
}

fn lift(out: &mut Vec<String>, z: f64, relative: bool, f: Option<f64>) {
    out.extend(["G90".into(), height(z)]);
    out.extend(feed(f));
    if relative {
        out.push("G91".into());
    }
}

fn top_of(leftovers: &[Part]) -> f64 {
    leftovers.iter().map(|l| l.z).fold(f64::NEG_INFINITY, f64::max)
}

/// Shift the body and the G29 line, and lift travels over the old parts. `verify` finds what a rewrite cannot solve.
///
/// A travel below the lift height that passes within the clearance of an old part, or starts at an unknown position, is
/// wrapped in a lift and a drop back. Wipe and trash macros (G150*, G28 X/Y) get a lift before them. Both only after the
/// first `G28 Z`: before it the bed is lowered by the end G-code of the previous print and by G380 Z30.
pub fn rewrite(text: &str, by: Point, leftovers: &[Part]) -> Result<String, String> {
    let lines: Vec<&str> = text.split('\n').collect();
    let (start, end) = sections(&lines);
    let (clearance, _) = header(&lines, (start, end));
    let by = (rounded(by.0, 3), rounded(by.1, 3));
    let parts: Vec<Part> = leftovers.iter().filter(|l| !l.hull.is_empty()).cloned().collect();
    let (near, top) = (Near::new(&parts, clearance), top_of(&parts) + MARGIN);
    let (mut sim, mut out) = (Sim::default(), Vec::with_capacity(lines.len()));
    for (i, line) in lines.iter().enumerate() {
        let mut new = line.to_string();
        if by != (0.0, 0.0) {
            let trimmed = line.trim_start();
            if (start..end).contains(&i) && ["G1 ", "G0 ", "G2 ", "G3 "].iter().any(|m| line.starts_with(m)) && !sim.relative {
                new = shift_line(line, by)?;
            } else if i < start && trimmed.starts_with("G29 A") {
                new = format!("{}{}", &line[..line.len() - trimmed.len()], shift_line(trimmed, by)?);
            }
        }
        let (was_homed, feed_before, relative, z_before) = (sim.homed, sim.feed, sim.relative, sim.z);
        let step = sim.step(&new);
        if parts.is_empty() || !was_homed {
            out.push(new);
            continue;
        }
        match step {
            Some(Step::Move(m)) if m.has_xy && !m.extrudes && m.below(top) && m.path().is_none_or(|p| near.path(&p).is_some()) => {
                lift(&mut out, top, relative, feed_before);
                out.push(without_z(&new));
                out.push("G90".into());
                match m.to.2 {
                    Some(z) => out.push(height(z)),
                    None => sim.z = Some(top),
                }
                if relative {
                    out.push("G91".into());
                }
                out.extend(feed(sim.feed));
            }
            Some(Step::Macro(name)) => {
                if z_before.is_none_or(|z| z < top) {
                    lift(&mut out, top, relative, None);
                    if name.starts_with("G150") {
                        sim.z = Some(top);
                    }
                }
                out.push(new);
            }
            _ => out.push(new),
        }
    }
    Ok(out.join("\n"))
}

/// Independent check of a final G-code. Empty: safe.
///
/// After the first `G28 Z` every extruding move must keep the clearance from each old part, and every other XY move must
/// either keep it or run above the tallest one. Probes, the G29 area and sweeps are checked from the start.
pub fn verify(text: &str, leftovers: &[Part], clearance: f64) -> Vec<String> {
    let parts: Vec<Part> = leftovers.iter().filter(|l| !l.hull.is_empty()).cloned().collect();
    if parts.is_empty() {
        return Vec::new();
    }
    let (near, top) = (Near::new(&parts, clearance), top_of(&parts));
    let (mut sim, mut out) = (Sim::default(), Vec::new());
    for (i, line) in text.split('\n').enumerate() {
        let (was_homed, z_before) = (sim.homed, sim.z);
        let Some(step) = sim.step(line) else { continue };
        let shown = |z: Option<f64>| z.map_or("None".into(), |z| format!("{z:?}"));
        let spot = |what: &str, at: Option<Point>| match at {
            None => Some(format!("{what} at an unknown position")),
            Some(p) => near.point(p).map(|d| format!("{what} at ({}, {}) is {d:.1} mm from a leftover", g(p.0), g(p.1))),
        };
        let problem = match step {
            Step::Probe(kind, at) => spot(&kind, at),
            Step::Sweep(at) => spot("sweep", at),
            Step::Level(rect) => near.poly(&rect_poly(rect)).map(|d| format!("bed leveling area is {d:.1} mm from a leftover")),
            _ if !was_homed => None,
            Step::Macro(name) if z_before.is_none_or(|z| z < top) => {
                Some(format!("{name} at Z {}, below the leftover height {}, from an unknown position", shown(z_before), g(top)))
            }
            Step::Move(m) if m.has_xy && m.extrudes => {
                m.path().and_then(|p| near.path(&p)).map(|d| format!("extruding move {d:.1} mm from a leftover"))
            }
            Step::Move(m) if m.has_xy && m.below(top) => match m.path() {
                None => Some(format!("travel from an unknown position below Z {}", g(top))),
                Some(p) => near.path(&p).map(|d| format!("travel {d:.1} mm from a leftover at Z {}, below {}", shown(m.low()), g(top))),
            },
            _ => None,
        };
        if let Some(text) = problem {
            if out.len() == MAX_PROBLEMS {
                out.push("more problems not listed".into());
                break;
            }
            out.push(format!("line {}: {text}", i + 1));
        }
    }
    out
}

// -- .gcode.3mf --

/// The name of the lowest plate's G-code in the file, without its extension.
fn plate_base(zip: &files::Archive) -> Res<String> {
    let number = zip.file_names().filter_map(files::plate_number).min();
    number.map(|n| format!("Metadata/plate_{n}")).ok_or_else(|| Fail::bad("no plate G-code in the file"))
}

/// The G-code text of the lowest plate. Its only bytes outside ASCII are in comments, so a lossy text is enough to measure it.
pub fn gcode_of(path: &Path) -> Res<String> {
    let mut zip = files::open(path)?;
    let name = format!("{}.gcode", plate_base(&zip)?);
    let mut data = Vec::new();
    let read = zip.by_name(&name).map_err(|e| e.to_string()).and_then(|mut f| f.read_to_end(&mut data).map_err(|e| e.to_string()));
    read.map_err(Fail::bad)?;
    Ok(into_text(data))
}

/// Bytes that are not UTF-8 (an old slicer's object name) become characters from here on, so they survive a rewrite.
const RAW: u32 = 0x10_FF00;

fn into_text(data: Vec<u8>) -> String {
    let keep = |data: &[u8]| {
        let mut text = String::with_capacity(data.len());
        for chunk in data.utf8_chunks() {
            text.push_str(chunk.valid());
            text.extend(chunk.invalid().iter().filter_map(|b| char::from_u32(RAW + u32::from(*b))));
        }
        text
    };
    String::from_utf8(data).unwrap_or_else(|e| keep(e.as_bytes()))
}

fn into_bytes(text: String) -> Vec<u8> {
    let raw = |c: char| u32::from(c).checked_sub(RAW).and_then(|b| u8::try_from(b).ok());
    if !text.chars().any(|c| raw(c).is_some()) {
        return text.into_bytes();
    }
    let mut data = Vec::with_capacity(text.len());
    for c in text.chars() {
        match raw(c) {
            Some(b) => data.push(b),
            None => data.extend(c.encode_utf8(&mut [0; 4]).bytes()),
        }
    }
    data
}

fn shift_bbox(text: &str, by: Point) -> String {
    let shift = |c: &Captures| {
        let v: Option<Vec<f64>> = c[2].split(',').map(|n| n.trim().parse().ok()).collect();
        let Some(v) = v.filter(|v| v.len() == 4) else { return c[0].to_string() };
        let moved = [v[0] + by.0, v[1] + by.1, v[2] + by.0, v[3] + by.1].map(|n| format!("{:?}", rounded(n, 6)));
        format!("{}[{}]", &c[1], moved.join(","))
    };
    BBOX_JSON.replace_all(text, shift).into_owned()
}

/// Copy a .gcode.3mf with the G-code of its lowest plate rewritten. The plate's md5 file and the bounding boxes in its json
/// follow; every other entry keeps its bytes and its place.
pub fn rewrite_3mf(from: &Path, to: &Path, by: Point, leftovers: &[Part]) -> Res<()> {
    let by = (rounded(by.0, 3), rounded(by.1, 3));
    let broken = |e: &dyn std::fmt::Display| Fail::bad(e.to_string());
    let mut source = files::open(from)?;
    let base = plate_base(&source)?;
    let gcode = into_bytes(rewrite(&gcode_of(from)?, by, leftovers).map_err(Fail::bad)?);
    let md5: String = Md5::digest(&gcode).iter().map(|b| format!("{b:02x}")).collect();
    let mut out = zip::ZipWriter::new(std::fs::File::create(to)?);
    for i in 0..source.len() {
        let mut entry = source.by_index(i).map_err(|e| broken(&e))?;
        let name = entry.name().to_string();
        let changed = match name.strip_prefix(base.as_str()) {
            Some(".gcode") => Some(gcode.clone()),
            Some(".gcode.md5") => {
                let mut old = Vec::new();
                entry.read_to_end(&mut old)?;
                let upper = old.trim_ascii() == old.trim_ascii().to_ascii_uppercase();
                let code = if upper { md5.to_uppercase() } else { md5.clone() };
                Some(format!("{code}{}", if old.ends_with(b"\n") { "\n" } else { "" }).into_bytes())
            }
            Some(".json") if by != (0.0, 0.0) => {
                let mut old = Vec::new();
                entry.read_to_end(&mut old)?;
                Some(into_bytes(shift_bbox(&into_text(old), by)))
            }
            _ => None,
        };
        let Some(data) = changed else {
            out.raw_copy_file(entry).map_err(|e| broken(&e))?;
            continue;
        };
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(entry.compression())
            .last_modified_time(entry.last_modified().unwrap_or_default());
        out.start_file(name, options).map_err(|e| broken(&e))?;
        std::io::copy(&mut Cursor::new(data), &mut out)?;
    }
    out.finish().map_err(|e| broken(&e))?.flush()?;
    Ok(())
}
