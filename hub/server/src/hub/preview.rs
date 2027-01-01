//! The plate picture of a sliced .gcode.3mf: the slicer's own, else one drawn from the G-code.
use super::fail::Res;
use super::files;
use super::store::log;
use regex::Regex;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::sync::LazyLock;

const SIZE: usize = 640;
const PAD: f64 = 24.0;

/// None when the file has no picture and no G-code to draw.
pub fn plate_png(path: &Path) -> Option<Vec<u8>> {
    read(path).unwrap_or_else(|e| {
        log(&format!("cannot read the plate preview from {}: {e}", path.display()));
        None
    })
}

fn read(path: &Path) -> Res<Option<Vec<u8>>> {
    let mut zip = files::open(path)?;
    let Some(n) = zip.file_names().filter_map(files::plate_number).min() else { return Ok(None) };
    for name in [format!("plate_{n}.png"), format!("plate_no_light_{n}.png"), format!("top_{n}.png")] {
        if let Some(png) = files::member(&mut zip, &format!("Metadata/{name}"), files::PNG_MAX)? {
            return Ok(Some(png));
        }
    }
    // Line by line: the member can be far bigger than the file.
    let Ok(gcode) = zip.by_name(&format!("Metadata/plate_{n}.gcode")) else { return Ok(None) };
    if gcode.size() > files::GCODE_MAX {
        return Ok(None);
    }
    let lines = BufReader::new(gcode).split(b'\n').map_while(Result::ok);
    Ok(draw(&segments(lines.map(|l| String::from_utf8_lossy(&l).into_owned()))))
}

struct Segment {
    from: (f64, f64),
    to: (f64, f64),
    layer: u32,
}

/// Extruding XY moves, arcs as chords.
fn segments(lines: impl Iterator<Item = String>) -> Vec<Segment> {
    static WORD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"([XYZEIJ])\s*(-?\d*\.?\d+)").unwrap());
    let (mut x, mut y, mut e, mut relative, mut layer) = (0.0, 0.0, 0.0, false, None);
    let mut out = Vec::new();
    for line in lines {
        if line.starts_with(';') {
            if line.starts_with("; CHANGE_LAYER") {
                layer = Some(layer.map_or(0, |l: u32| l + 1));
            }
            continue;
        }
        let code = line.split(';').next().unwrap_or("").trim().to_uppercase();
        let (command, words) = code.split_once(char::is_whitespace).unwrap_or((&code, ""));
        let word = |axis: &str| {
            let hits = WORD.captures_iter(words).filter(|c| &c[1] == axis);
            hits.last().and_then(|c| c[2].parse::<f64>().ok())
        };
        match command {
            "M82" => relative = false,
            "M83" => relative = true,
            "G92" => (x, y, e) = (word("X").unwrap_or(x), word("Y").unwrap_or(y), word("E").unwrap_or(e)),
            "G0" | "G1" | "G00" | "G01" | "G2" | "G3" | "G02" | "G03" => {
                let to = (word("X").unwrap_or(x), word("Y").unwrap_or(y));
                let fed = word("E").map_or(0.0, |v| {
                    let fed = if relative { v } else { v - e };
                    e += fed;
                    fed
                });
                if let Some(layer) = layer
                    && fed > 1e-9
                    && (to.0 - x).abs() + (to.1 - y).abs() > 1e-9
                {
                    out.push(Segment { from: (x, y), to, layer });
                }
                (x, y) = to;
            }
            _ => {}
        }
    }
    out
}

/// Top view of all extruded paths, with a colour for the layer height.
fn draw(segments: &[Segment]) -> Option<Vec<u8>> {
    let points = || segments.iter().flat_map(|s| [s.from, s.to]);
    let low = points().fold((f64::MAX, f64::MAX), |a, p| (a.0.min(p.0), a.1.min(p.1)));
    let high = points().fold((f64::MIN, f64::MIN), |a, p| (a.0.max(p.0), a.1.max(p.1)));
    let top = f64::from(segments.iter().map(|s| s.layer).max()?.max(1));
    let span = (high.0 - low.0).max(high.1 - low.1).max(1.0);
    let scale = (SIZE as f64 - 2.0 * PAD) / span;
    let corner = ((SIZE as f64 - (high.0 - low.0) * scale) / 2.0, (SIZE as f64 + (high.1 - low.1) * scale) / 2.0);
    let place = |p: (f64, f64)| (corner.0 + (p.0 - low.0) * scale, corner.1 - (p.1 - low.1) * scale); // G-code Y points up
    let half = (0.42 * scale).round().max(1.0) / 2.0;
    let mut pixels: Vec<u8> = [30, 30, 34].repeat(SIZE * SIZE);
    let mut order: Vec<&Segment> = segments.iter().collect();
    order.sort_by_key(|s| s.layer);
    for s in order {
        let t = f64::from(s.layer) / top;
        let colour = [(40.0 + 60.0 * t) as u8, (140.0 + 90.0 * t) as u8, (255.0 - 120.0 * t) as u8];
        line(&mut pixels, place(s.from), place(s.to), half, colour);
    }
    let mut out = Vec::new();
    let mut encoder = png::Encoder::new(&mut out, SIZE as u32, SIZE as u32);
    encoder.set_color(png::ColorType::Rgb);
    encoder.write_header().ok()?.write_image_data(&pixels).ok()?;
    Some(out)
}

/// Every pixel whose centre is within `half` of the line.
fn line(pixels: &mut [u8], a: (f64, f64), b: (f64, f64), half: f64, colour: [u8; 3]) {
    let range = |p: f64, q: f64| {
        let clamp = |v: f64| v.clamp(0.0, SIZE as f64 - 1.0) as usize;
        clamp((p.min(q) - half).floor())..=clamp((p.max(q) + half).ceil())
    };
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let length = dx * dx + dy * dy;
    for y in range(a.1, b.1) {
        for x in range(a.0, b.0) {
            let (px, py) = (x as f64 + 0.5 - a.0, y as f64 + 0.5 - a.1);
            let t = if length == 0.0 { 0.0 } else { ((px * dx + py * dy) / length).clamp(0.0, 1.0) };
            if (px - t * dx).hypot(py - t * dy) <= half.max(0.71) {
                pixels[(y * SIZE + x) * 3..][..3].copy_from_slice(&colour);
            }
        }
    }
}
