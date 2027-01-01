//! The settings a sliced .gcode.3mf was made with: Metadata/project_settings.config (JSON) and slice_info.config (XML).
//! Values of per-filament keys are taken for the filaments that the plate uses; other list values (one entry per nozzle
//! variant) are shown once when all entries are equal.
use super::fail::Res;
use super::files::{self, Archive, CONFIG_MAX};
use crate::py;
use regex::Regex;
use serde_json::{Map, Value, json};
use std::path::Path;
use std::sync::LazyLock;

type Rows = &'static [(&'static str, &'static str, &'static str)];

/// (key, label, unit) by group: the curated view. The full list is "all".
const GROUPS: [(&str, Rows); 7] = [
    (
        "Quality",
        &[
            ("layer_height", "Layer height", "mm"),
            ("initial_layer_print_height", "First layer height", "mm"),
            ("line_width", "Line width", "mm"),
            ("initial_layer_line_width", "First layer line width", "mm"),
            ("outer_wall_line_width", "Outer wall line width", "mm"),
            ("inner_wall_line_width", "Inner wall line width", "mm"),
            ("top_surface_line_width", "Top surface line width", "mm"),
            ("sparse_infill_line_width", "Infill line width", "mm"),
            ("seam_position", "Seam position", ""),
            ("ironing_type", "Ironing", ""),
            ("wall_generator", "Wall generator", ""),
        ],
    ),
    (
        "Strength",
        &[
            ("wall_loops", "Wall loops", ""),
            ("top_shell_layers", "Top shell layers", ""),
            ("bottom_shell_layers", "Bottom shell layers", ""),
            ("top_shell_thickness", "Top shell thickness", "mm"),
            ("bottom_shell_thickness", "Bottom shell thickness", "mm"),
            ("sparse_infill_density", "Infill density", ""),
            ("sparse_infill_pattern", "Infill pattern", ""),
            ("top_surface_pattern", "Top surface pattern", ""),
        ],
    ),
    (
        "Support and adhesion",
        &[
            ("enable_support", "Support", ""),
            ("support_type", "Support type", ""),
            ("support_style", "Support style", ""),
            ("support_threshold_angle", "Support threshold angle", "°"),
            ("support_on_build_plate_only", "Support on build plate only", ""),
            ("brim_type", "Brim", ""),
            ("skirt_loops", "Skirt loops", ""),
            ("raft_layers", "Raft layers", ""),
            ("enable_prime_tower", "Prime tower", ""),
        ],
    ),
    (
        "Speed",
        &[
            ("initial_layer_speed", "First layer", "mm/s"),
            ("outer_wall_speed", "Outer wall", "mm/s"),
            ("inner_wall_speed", "Inner wall", "mm/s"),
            ("sparse_infill_speed", "Infill", "mm/s"),
            ("top_surface_speed", "Top surface", "mm/s"),
            ("bridge_speed", "Bridge", "mm/s"),
            ("support_speed", "Support", "mm/s"),
            ("travel_speed", "Travel", "mm/s"),
            ("default_acceleration", "Acceleration", "mm/s²"),
        ],
    ),
    (
        "Filament",
        &[
            ("filament_settings_id", "Preset", ""),
            ("filament_type", "Type", ""),
            ("filament_vendor", "Brand", ""),
            ("nozzle_temperature", "Nozzle temperature", "°C"),
            ("nozzle_temperature_initial_layer", "First layer nozzle temperature", "°C"),
            ("filament_flow_ratio", "Flow ratio", ""),
            ("filament_max_volumetric_speed", "Max volumetric speed", "mm³/s"),
            ("pressure_advance", "Pressure advance", ""),
        ],
    ),
    (
        "Plate and bed",
        &[
            ("curr_bed_type", "Build plate", ""),
            ("@bed_temp", "Bed temperature", "°C"),
            ("@bed_temp_initial", "First layer bed temperature", "°C"),
        ],
    ),
    (
        "Printer",
        &[
            ("printer_model", "Printer model", ""),
            ("printer_settings_id", "Printer preset", ""),
            ("nozzle_diameter", "Nozzle diameter", "mm"),
            ("printer_variant", "Nozzle variant", ""),
            ("print_settings_id", "Process preset", ""),
            ("print_sequence", "Print sequence", ""),
        ],
    ),
];
const PER_FILAMENT: [&str; 8] = [
    "filament_flow_ratio",
    "filament_max_volumetric_speed",
    "filament_settings_id",
    "filament_type",
    "filament_vendor",
    "nozzle_temperature",
    "nozzle_temperature_initial_layer",
    "pressure_advance",
];
const BOOLEAN: [&str; 3] = ["enable_support", "support_on_build_plate_only", "enable_prime_tower"];
static HIDDEN: LazyLock<Regex> = LazyLock::new(|| Regex::new("(?i)password|token|secret|serial|email|access_code|user").unwrap());
const LONG: usize = 300;

/// The key family of a build plate's temperatures.
fn bed_family(plate: &Value) -> Option<&'static str> {
    Some(match plate.as_str()? {
        "Cool Plate" | "Textured Cool Plate" => "cool_plate",
        "Engineering Plate" => "eng_plate",
        "High Temp Plate" => "hot_plate",
        "Textured PEI Plate" => "textured_plate",
        "Supertack Plate" => "supertack_plate",
        _ => return None,
    })
}

fn text(value: &Value) -> String {
    match value {
        Value::Bool(on) => if *on { "On" } else { "Off" }.into(),
        Value::Null => "None".into(),
        other => py::text(other),
    }
}

/// A list value as one text: the chosen entries, or equal entries once.
fn joined(value: &Value, keep: Option<&[usize]>) -> String {
    let Some(list) = value.as_array() else { return text(value) };
    let all: Vec<String> = list.iter().map(text).collect();
    if let Some(keep) = keep {
        let chosen: Vec<String> = all.iter().enumerate().filter(|(i, _)| keep.contains(i)).map(|(_, t)| t.clone()).collect();
        return if chosen.is_empty() { all } else { chosen }.join(" / ");
    }
    let mut unique: Vec<String> = Vec::new();
    for t in all {
        if !unique.contains(&t) {
            unique.push(t);
        }
    }
    unique.join(" / ")
}

/// slice_info.config, or None when it is absent or broken.
fn slice_info(zip: &mut Archive) -> Res<Option<String>> {
    let data = files::member(zip, "Metadata/slice_info.config", CONFIG_MAX)?;
    Ok(data.and_then(|d| String::from_utf8(d).ok()).filter(|t| roxmltree::Document::parse(t).is_ok()))
}

fn digits(value: Option<&str>) -> Option<usize> {
    value.filter(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()))?.parse().ok()
}

/// (plate facts, used filament slots, slicer version) from slice_info.config.
fn info(zip: &mut Archive) -> Res<(Map<String, Value>, Vec<usize>, Value)> {
    let Some(xml) = slice_info(zip)? else { return Ok(Default::default()) };
    let Ok(doc) = roxmltree::Document::parse(&xml) else { return Ok(Default::default()) };
    let under = |parent: &'static str, tag: &'static str| {
        let parents = doc.root_element().children().filter(move |n| n.has_tag_name(parent));
        parents.flat_map(move |n| n.children().filter(move |c| c.has_tag_name(tag)))
    };
    let mut plate: Map<String, Value> =
        under("plate", "metadata").map(|m| (m.attribute("key").unwrap_or("null").into(), json!(m.attribute("value")))).collect();
    let slots = under("plate", "filament").filter_map(|f| digits(f.attribute("id")).map(|id| id.wrapping_sub(1))).collect();
    plate.insert("objects".into(), json!(under("plate", "object").count()));
    let version = under("header", "header_item").find(|i| i.attribute("key") == Some("X-BBL-Client-Version"));
    Ok((plate, slots, json!(version.and_then(|i| i.attribute("value")))))
}

/// [{id, name}] of the first plate (the plate the preview shows); empty when it lists none.
/// The id is the number the printer takes to skip an object.
pub fn objects(path: &Path) -> Res<Vec<Value>> {
    let Some(xml) = slice_info(&mut files::open(path)?)? else { return Ok(Vec::new()) };
    let Ok(doc) = roxmltree::Document::parse(&xml) else { return Ok(Vec::new()) };
    let plate = doc.root_element().children().find(|n| n.has_tag_name("plate"));
    let objects = plate.iter().flat_map(|p| p.children()).filter(|n| n.has_tag_name("object"));
    Ok(objects
        .filter_map(|o| {
            let id = digits(o.attribute("identify_id")).filter(|id| *id > 0)?;
            let name = o.attribute("name").unwrap_or("").trim();
            Some(json!({"id": id, "name": if name.is_empty() { format!("Object {}", o.attribute("identify_id")?) } else { name.into() }}))
        })
        .collect())
}

fn value(s: &Value, key: &str, slots: &[usize]) -> Option<String> {
    if let Some(which) = key.strip_prefix("@bed_temp") {
        let suffix = if which.is_empty() { "_temp" } else { "_temp_initial_layer" };
        let v = &s[format!("{}{suffix}", bed_family(&s["curr_bed_type"])?)];
        return if v.is_null() { None } else { Some(joined(v, None)) };
    }
    let v = &s[key];
    if v.is_null() || v == "" {
        return None;
    }
    if BOOLEAN.contains(&key) {
        return Some(if v == true || (!v.is_boolean() && py::text(v) == "1") { "On" } else { "Off" }.into());
    }
    Some(joined(v, Some(slots).filter(|s| !s.is_empty() && PER_FILAMENT.contains(&key))))
}

fn settings(zip: &mut Archive) -> Option<Value> {
    let data = files::member(zip, "Metadata/project_settings.config", CONFIG_MAX).ok()??;
    serde_json::from_slice(&data).ok().filter(Value::is_object)
}

/// The layer height in mm the file was sliced with.
pub fn layer_height(path: &Path) -> Option<f64> {
    let s = settings(&mut files::open(path).ok()?)?;
    let v = &s["layer_height"];
    py::num(if v.is_array() { &v[0] } else { v })
}

/// The name of the build plate the file is sliced for.
pub fn bed_type(path: &Path) -> Option<Value> {
    Some(settings(&mut files::open(path).ok()?)?["curr_bed_type"].clone())
}

/// {slicer, groups: [{title, rows: [{key, label, value, unit}]}], all: [[key, text]], plate}, or None without settings.
pub fn read(path: &Path) -> Option<Value> {
    let mut zip = files::open(path).ok()?;
    let s = settings(&mut zip)?;
    let (plate, slots, slicer) = info(&mut zip).ok()?;
    let mut groups = Vec::new();
    for (title, rows) in GROUPS {
        let row = |(key, label, unit): &(&str, &str, &str)| {
            Some(json!({"key": key, "label": label, "value": value(&s, key, &slots)?, "unit": unit}))
        };
        let rows: Vec<Value> = rows.iter().filter_map(row).collect();
        if !rows.is_empty() {
            groups.push(json!({"title": title, "rows": rows}));
        }
    }
    let mut every: Vec<(&String, String)> =
        s.as_object()?.iter().filter(|(k, _)| !HIDDEN.is_match(k)).map(|(k, v)| (k, joined(v, None))).collect();
    every.sort_by_key(|(k, _)| *k);
    for (_, text) in &mut every {
        if let Some((cut, _)) = text.char_indices().nth(LONG) {
            text.truncate(cut);
            text.push('…');
        }
    }
    let slicer = if py::truthy(Some(&slicer)) { slicer } else { s["version"].clone() };
    Some(json!({"slicer": slicer, "groups": groups, "all": every, "plate": plate}))
}
