//! Refuses sliced files that would make a printer print without filament.
//!
//! It reads only the executed G-code and the `; printer_model` header. Every real start G-code of these printers has the
//! `M1002 gcode_claim_action` stage markers and the AMS load `M620 S<k>A`, `T<k>`, `M621 S<k>A`.
use super::files;
use crate::externals::GCODE_MODEL_PREFIX;
use crate::py::g;
use regex::Regex;
use std::collections::HashSet;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::sync::LazyLock;

/// The printer's slot number for "no AMS".
const EXTERNAL_SPOOL: u32 = 255;
const START: &str = "; EXECUTABLE_BLOCK_START";

macro_rules! regexes {
    ($($name:ident = $text:expr;)*) => { $(static $name: LazyLock<Regex> = LazyLock::new(|| Regex::new($text).unwrap());)* };
}

regexes! {
    MODEL = r"^;\s*printer_model\s*=\s*(.*?)\s*$";
    NOZZLE = r"^;\s*nozzle_diameter\s*=\s*([\d.]+)";
    EXTRUDE = r"\bE(-?\d*\.?\d+)";
    HEAT = r"\bS(-?\d*\.?\d+)";
    LOAD = r"^M620\s+S(\d+)A\b";
    LOADED = r"^M621\s+S(\d+)A\b";
    TOOL = r"^T(\d+)\b";
    MOVE = r"^G[0-3]\b";
}

/// The vendor-prefixed model ('<vendor> H2S') and 'H2S' both become 'h2s'.
fn plain(model: &str) -> String {
    let m: String = model.to_lowercase().chars().filter(char::is_ascii_alphanumeric).collect();
    m.strip_prefix(GCODE_MODEL_PREFIX).unwrap_or(&m).to_string()
}

pub fn same_model(a: &str, b: &str) -> bool {
    plain(a) == plain(b)
}

/// Runs `read` on the G-code lines of the first plate; None without one.
fn with_plate<T>(path: &Path, read: impl FnOnce(&mut dyn Iterator<Item = String>) -> T) -> Result<Option<T>, String> {
    let mut zip = files::open(path).map_err(|e| e.text)?;
    let first = zip.file_names().filter_map(|n| Some((files::plate_number(n)?, n.to_string()))).min();
    let Some((_, name)) = first else { return Ok(None) };
    let file = zip.by_name(&name).map_err(|e| e.to_string())?;
    let lines = BufReader::with_capacity(1 << 16, file).split(b'\n').map_while(Result::ok);
    Ok(Some(read(&mut lines.map(|l| String::from_utf8_lossy(&l).into_owned()))))
}

fn header(path: &Path, want: &Regex) -> Option<String> {
    with_plate(path, |lines| {
        let found = lines.take_while(|l| !l.starts_with(START)).find_map(|l| want.captures(&l).map(|c| c[1].to_string()));
        found
    })
    .ok()
    .flatten()
    .flatten()
}

/// The nozzle a file is sliced for as "0.4" (the first extruder's when there are two).
pub fn file_nozzle(path: &Path) -> Option<String> {
    header(path, &NOZZLE)?.parse().ok().map(g)
}

pub fn file_model(path: &Path) -> Option<String> {
    header(path, &MODEL)
}

/// Problems of the first plate; empty means safe. `use_ams` false (external spool) skips only the check of the AMS load.
pub fn check(path: &Path, printer_model: &str, use_ams: bool) -> Vec<String> {
    match with_plate(path, |lines| check_lines(lines, printer_model, use_ams)) {
        Ok(Some(problems)) => problems,
        Ok(None) => vec!["The 3MF has no sliced plate (Metadata/plate_N.gcode).".into()],
        Err(e) => vec![format!("Cannot read the file as a 3MF: {e}")],
    }
}

#[derive(Default)]
struct Seen {
    model: Option<String>,
    claims: bool,
    loaded: bool,
    heated: bool,
    extruded: bool,
}

fn check_lines(mut lines: impl Iterator<Item = String>, printer_model: &str, use_ams: bool) -> Vec<String> {
    let mut seen = Seen::default();
    let mut executing = false;
    for line in lines.by_ref() {
        if seen.model.is_none() {
            seen.model = MODEL.captures(&line).map(|c| c[1].to_string());
        }
        if line.starts_with(START) {
            executing = true;
            break;
        }
    }
    let (mut absolute, mut last, mut nozzle) = (true, 0.0, 0.0);
    let (mut open, mut tooled) = (HashSet::new(), HashSet::new());
    let value = |want: &Regex, code: &str| want.captures(code).and_then(|c| c[1].parse::<f64>().ok());
    let slot = |want: &Regex, code: &str| want.captures(code).and_then(|c| c[1].parse::<u32>().ok());
    for line in lines {
        let code = line.split(';').next().unwrap_or("").trim();
        if code.starts_with("M1002") && code.contains("gcode_claim_action") {
            seen.claims = true;
        } else if code.starts_with("M82") || code.starts_with("M83") {
            absolute = code.starts_with("M82");
        } else if code.starts_with("G92") {
            last = value(&EXTRUDE, code).unwrap_or(last);
        } else if code.starts_with("M104") || code.starts_with("M109") {
            nozzle = value(&HEAT, code).unwrap_or(nozzle);
        } else if let Some(k) = slot(&LOAD, code) {
            open.insert(k);
        } else if let Some(k) = slot(&TOOL, code) {
            if open.contains(&k) {
                tooled.insert(k);
            }
        } else if let Some(k) = slot(&LOADED, code) {
            seen.loaded = seen.loaded || (tooled.contains(&k) && k < EXTERNAL_SPOOL);
        } else if MOVE.is_match(code)
            && let Some(e) = value(&EXTRUDE, code)
        {
            let before = if absolute { last } else { 0.0 };
            if absolute {
                last = e;
            }
            if e > before {
                (seen.extruded, seen.heated) = (true, nozzle > 0.0);
                break;
            }
        }
    }
    let mut problems = Vec::new();
    match &seen.model {
        None => problems.push("The G-code header has no printer_model line.".into()),
        Some(_) if printer_model.is_empty() => {
            problems.push("The target printer model is unknown, cannot compare it with the file.".into());
        }
        Some(model) if !same_model(model, printer_model) => {
            problems.push(format!("File is sliced for '{model}' but the target printer is '{printer_model}'."));
        }
        Some(_) => {}
    }
    if !executing {
        problems.push("The G-code has no EXECUTABLE_BLOCK_START marker.".into());
        return problems;
    }
    if !seen.extruded {
        problems.push("The G-code has no extruding move.".into());
        return problems;
    }
    if use_ams && !seen.loaded {
        problems.push("No AMS filament load (M620 S<n>A, T<n>, M621 S<n>A with n < 255) before the first extrusion.".into());
    }
    if !seen.claims {
        problems.push("The start G-code has no 'M1002 gcode_claim_action' stage markers, so it is not a supported start G-code.".into());
    }
    if !seen.heated {
        problems.push("The nozzle is not heated (M104/M109 with S > 0) before the first extrusion.".into());
    }
    problems
}
