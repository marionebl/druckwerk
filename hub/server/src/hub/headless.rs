//! Single-plate slicing for the integration's callers. Every result goes to plate review.
use super::access::Caller;
use super::app::App;
use super::fail::{Fail, Res};
use super::files;
use super::jobs;
use super::queue::token_hex;
use super::slicer::{self, BEDS, Facts, choose_filament, printer_cfg};
use super::store::log;
use crate::py::{self, str_or, text};
use crate::sync::{Locked, Proc};
use base64::{Engine, prelude::BASE64_STANDARD};
use regex::Regex;
use roxmltree::{Document, Node};
use serde_json::{Map, Value, json};
use std::collections::{HashMap, VecDeque};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;

const MAX_BYTES: u64 = 16 << 20;
const MAX_TRIANGLES: usize = 100_000;
const KEEP: usize = 32;
const OBJECT: [(&str, &str); 6] = [
    ("wall_loops", "[1-9]|1[0-2]"),
    ("top_shell_layers", "[1-9]|1[0-2]"),
    ("bottom_shell_layers", "[1-9]|1[0-2]"),
    ("enable_support", "0|1"),
    ("sparse_infill_density", "[0-9]{1,2}%|100%"),
    ("sparse_infill_pattern", "gyroid|rectilinear|grid|cubic"),
];
const PROCESS: [(&str, &str); 3] =
    [("brim_type", "outer_only|no_brim|auto_brim"), ("brim_width", "[0-9]|1[0-5]"), ("brim_object_gap", r"0(\.[0-9]{1,3})?|1")];

fn bad<T>(text: &str) -> Res<T> {
    Err(Fail::bad(text))
}

/// Only numeric print settings and known enums cross into the engine.
fn settings(values: &Map<String, Value>, rules: &[(&str, &str)]) -> Res<Map<String, Value>> {
    let mut out = Map::new();
    for (key, pattern) in rules {
        let Some(value) = values.get(*key) else { continue };
        let value = text(value);
        if !Regex::new(&format!("^(?:{pattern})$")).expect("a fixed pattern").is_match(&value) {
            return bad(&format!("Unsupported setting: {key}"));
        }
        out.insert(key.to_string(), json!(value));
    }
    Ok(out)
}

fn named<'a>(node: Node<'a, 'a>, name: &'static str) -> impl Iterator<Item = Node<'a, 'a>> {
    node.children().filter(move |n| n.is_element() && n.tag_name().name() == name)
}

fn number(value: Option<&str>) -> Res<f64> {
    value.and_then(|v| v.trim().parse().ok()).filter(|f: &f64| f.is_finite()).ok_or_else(|| Fail::bad("Invalid number in the model"))
}

fn xml(raw: &[u8]) -> Res<String> {
    let text = String::from_utf8(raw.to_vec()).map_err(|_| Fail::bad("The model is not UTF-8"))?;
    if text.contains("<!DOCTYPE") || text.contains("<!ENTITY") || text.contains('\0') {
        return bad("Unsupported XML declarations");
    }
    Ok(text.trim_start_matches('\u{feff}').to_string())
}

fn parse(text: &str) -> Res<Document<'_>> {
    Document::parse(text).map_err(|e| Fail::bad(e.to_string()))
}

fn read_member(zip: &mut files::Archive, name: &str, limit: u64) -> Res<Option<Vec<u8>>> {
    if zip.file_names().filter(|n| *n == name).count() > 1 {
        return bad("Oversized or duplicate 3MF entry");
    }
    files::member(zip, name, limit).map_err(|_| Fail::bad("Oversized or duplicate 3MF entry"))
}

type Box3 = [(f64, f64); 3];

/// The positions of a mesh on the bed.
fn positions(mesh: Node, transform: &[f64], budget: &mut usize) -> Res<Vec<f64>> {
    let all = |list: &'static str, item: &'static str| named(mesh, list).flat_map(move |l| named(l, item));
    let mut vertices = Vec::new();
    for v in all("vertices", "vertex") {
        let (x, y, z) = (number(v.attribute("x"))?, number(v.attribute("y"))?, number(v.attribute("z"))?);
        vertices.push([0, 1, 2].map(|i| x * transform[i] + y * transform[i + 3] + z * transform[i + 6] + transform[i + 9]));
    }
    let mut out: Vec<f64> = Vec::new();
    for t in all("triangles", "triangle") {
        *budget = budget.checked_sub(1).ok_or_else(|| Fail::bad("Plate exceeds 100000 triangles"))?;
        for key in ["v1", "v2", "v3"] {
            let index = t.attribute(key).and_then(|v| v.parse::<usize>().ok());
            out.extend(index.and_then(|i| vertices.get(i)).ok_or_else(|| Fail::bad("Invalid vertex index"))?);
        }
    }
    if out.is_empty() || !out.iter().all(|v| v.is_finite()) { bad("Empty or invalid mesh") } else { Ok(out) }
}

fn bounds(machine: &Value) -> Res<Box3> {
    let wrong = || Fail::new(500, "the printer preset has no printable area");
    let (mut out, area) = ([(f64::MAX, f64::MIN); 3], machine["printable_area"].as_array().ok_or_else(wrong)?);
    for point in area {
        let point = text(point);
        let (x, y) = point.split_once('x').ok_or_else(wrong)?;
        for (i, v) in [x, y].into_iter().enumerate() {
            let v: f64 = v.parse().map_err(|_| wrong())?;
            out[i] = (out[i].0.min(v), out[i].1.max(v));
        }
    }
    out[2] = (0.0, py::num(&machine["printable_height"]).ok_or_else(wrong)?);
    Ok(out)
}

/// (objects, process overrides) of a core 3MF with one build of direct meshes.
pub fn plate(source: &Path, machine: &Value) -> Res<(Vec<Value>, Map<String, Value>)> {
    let mut zip = files::open(source)?;
    let model = xml(&read_member(&mut zip, "3D/3dmodel.model", MAX_BYTES)?.ok_or_else(|| Fail::bad("The 3MF has no model"))?)?;
    let doc = parse(&model)?;
    let root = doc.root_element();
    if root.attribute("unit").unwrap_or("millimeter") != "millimeter" || named(root, "build").count() != 1 {
        return bad("Expected one millimetre build");
    }
    if zip.file_names().any(|n| n.to_lowercase().ends_with(".gcode")) {
        return bad("Expected an unsliced model");
    }
    let (mut configs, mut process) = (HashMap::new(), Map::new());
    if let Some(raw) = read_member(&mut zip, "Metadata/model_settings.config", MAX_BYTES)? {
        let raw = xml(&raw)?;
        let config = parse(&raw)?;
        if named(config.root_element(), "plate").count() > 1 {
            return bad("Only one plate is supported");
        }
        for object in named(config.root_element(), "object") {
            let pair = |m: Node| Some((m.attribute("key")?.to_string(), json!(m.attribute("value"))));
            let values = named(object, "metadata").filter_map(pair).collect();
            configs.insert(object.attribute("id").unwrap_or("").to_string(), settings(&values, &OBJECT)?);
        }
    }
    if let Some(raw) = read_member(&mut zip, "Metadata/project_settings.config", files::CONFIG_MAX)? {
        let values: Value = serde_json::from_slice(&raw).map_err(|e| Fail::bad(e.to_string()))?;
        process = settings(values.as_object().unwrap_or(&Map::new()), &PROCESS)?;
    }
    let (bed, mut budget) = (bounds(machine)?, MAX_TRIANGLES);
    let meshes = named(root, "resources").flat_map(|r| named(r, "object"));
    let meshes: HashMap<&str, Node> = meshes.filter_map(|o| Some((o.attribute("id")?, o))).collect();
    let (mut objects, mut boxes) = (Vec::new(), Vec::<Box3>::new());
    for item in named(root, "build").flat_map(|b| named(b, "item")) {
        if !["1", "true"].contains(&item.attribute("printable").unwrap_or("1")) || objects.len() >= 32 {
            return bad("Expected 1 to 32 printable items");
        }
        let id = item.attribute("objectid").unwrap_or("");
        let object = meshes.get(id).ok_or_else(|| Fail::bad("The build names an unknown object"))?;
        let mesh = named(*object, "mesh").next().filter(|_| object.attribute("type").unwrap_or("model") == "model");
        let mesh = mesh.ok_or_else(|| Fail::bad("Only direct 3MF model meshes are supported"))?;
        let transform = item.attribute("transform").unwrap_or("1 0 0 0 1 0 0 0 1 0 0 0").split_whitespace();
        let transform: Vec<f64> = transform.filter_map(|t| t.parse().ok()).filter(|t: &f64| t.is_finite()).collect();
        if transform.len() != 12 {
            return bad("Invalid transform");
        }
        let positions = positions(mesh, &transform, &mut budget)?;
        let mut extent: Box3 = [(f64::MAX, f64::MIN); 3];
        for (i, v) in positions.iter().enumerate() {
            let axis = &mut extent[i % 3];
            *axis = (axis.0.min(*v), axis.1.max(*v));
        }
        if extent[2].0.abs() > 0.001 || extent.iter().zip(&bed).any(|(e, b)| e.0 < b.0 - 0.001 || e.1 > b.1 + 0.001) {
            return bad("Place every object flat on the printer bed");
        }
        if boxes.iter().any(|other| (0..2).all(|i| extent[i].0 < other[i].1 && extent[i].1 > other[i].0)) {
            return bad("Separate the object bounding boxes");
        }
        boxes.push(extent);
        let config = configs.get(id).cloned().unwrap_or_default();
        objects.push(json!({"name": format!("Part {}", boxes.len()), "mesh": {"positions": positions}, "config": config}));
    }
    if objects.is_empty() { bad("Empty build") } else { Ok((objects, process)) }
}

/// (G-code, {stats, warnings}) from the bundled engine, in its own process.
fn run_engine(engine: &Path, folder: &Path, request: &Value) -> Res<(Vec<u8>, Value)> {
    let failed = |e: String| Fail::new(500, e);
    let script = folder.join("headless.mjs");
    std::fs::write(&script, include_str!("headless.mjs"))?;
    let mut command = Command::new("node");
    command.arg("--max-old-space-size=512").arg(&script).arg(files::realpath(engine)).current_dir(folder);
    command.env_clear().env("PATH", "/bin:/usr/bin:/usr/local/bin").stdin(Stdio::piped()).stdout(Stdio::null());
    let mut child = command.spawn().map_err(|e| failed(format!("node: {e}")))?;
    let mut input = child.stdin.take().expect("the input is piped");
    let engine = Proc::new(child);
    let sent = input.write_all(request.to_string().as_bytes());
    drop(input);
    let Some(status) = engine.wait(300.0)? else {
        engine.reap();
        return bad("Slice exceeded five minutes");
    };
    if !status.success() || sent.is_err() {
        return Err(failed(format!("the engine ended with {status}")));
    }
    let result = serde_json::from_slice(&std::fs::read(folder.join("stats.json"))?).map_err(|e| failed(e.to_string()))?;
    Ok((std::fs::read(folder.join("plate.gcode"))?, result))
}

fn render(app: &App, folder: &Path, source: &Path, model: &str, fields: &Value) -> Res<(PathBuf, Value)> {
    let (quality, bed) = (text(&fields["quality"]), text(&fields["bed"]));
    let cfg = printer_cfg(model, "0.4").filter(|c| c["quality"].get(&quality).is_some() && BEDS.contains(&bed.as_str()));
    let cfg = cfg.ok_or_else(|| Fail::bad("Unsupported printer, quality or plate"))?;
    let presets = app.slicer.presets(model, "0.4")?;
    let tray = json!({"ams": null, "idx": "", "type": fields["material"], "name": "", "brand": "", "colour": "#C8C8C8"});
    let filament = choose_filament(presets["filaments"].as_array().map_or(&[], Vec::as_slice), &tray);
    let filament = filament.ok_or_else(|| Fail::bad("No matching generic filament preset"))?;
    let mut machine = presets["machine"].clone();
    machine["curr_bed_type"] = json!(bed);
    let (objects, overrides) = plate(source, &machine)?;
    let mut process = presets["process"][&quality].clone();
    process["curr_bed_type"] = json!(bed);
    for (k, v) in &overrides {
        process[k] = v.clone();
    }
    let request = json!({"configs": {"machine": machine, "process": process, "filaments": [filament["config"]]}, "objects": objects,
                         "output": {"toolpaths": false}});
    let (gcode, result) = run_engine(&app.set.engine, folder, &request)?;
    let stat = |key: &str| py::num(&result["stats"][key]).filter(|v| v.is_finite() && *v > 0.0);
    let (Some(seconds), Some(grams), Some(mm), false) = (stat("printTimeSeconds"), stat("filamentG"), stat("filamentMm"), gcode.is_empty())
    else {
        return bad("No printable toolpath");
    };
    let name = source.file_name().unwrap_or_default().to_string_lossy().into_owned();
    let dest = folder.join(format!("{}{}", source.file_stem().unwrap_or_default().to_string_lossy(), files::SUFFIX));
    let model_id = text(&cfg["model_id"]);
    let facts = Facts { bed: &bed, model_id: &model_id, nozzle: "0.4", seconds: seconds as i64, grams, metres: mm / 1000.0 };
    slicer::pack(&dest, &gcode, &machine, &process, filament, &tray, &name, &facts)?;
    let configs: Vec<&Value> = objects.iter().map(|o| &o["config"]).collect();
    let details = json!({"seconds": seconds as i64, "grams": grams, "warnings": result["warnings"], "filament": filament["name"],
                         "process": process["name"], "bed": bed, "objects": configs, "overrides": overrides});
    Ok((dest, details))
}

struct Entry {
    id: String,
    owner: String,
    result: Value,
}

/// One worker and the last results in memory. The queue owns the finished plates.
#[derive(Default)]
pub struct Slices(Mutex<VecDeque<Entry>>);

impl Slices {
    pub fn status(&self, user: &str, id: &str) -> Res<Value> {
        let entries = self.0.get();
        entries.iter().find(|e| e.id == id && e.owner == user).map(|e| e.result.clone()).ok_or_else(|| Fail::bad("Unknown slice"))
    }

    pub fn start(&self, app: &'static App, caller: &Caller, fields: &Value) -> Res<Value> {
        let file = str_or(&fields["file"], "");
        let info = app.registry.find(&text(&fields["printer"])).filter(|p| printer_cfg(&text(&p["model"]), "0.4").is_some());
        let info = info.ok_or_else(|| Fail::bad("Select a local printer with a 0.4 mm preset"))?;
        let name = Regex::new(r"(?i)^[\w -][\w .-]{0,88}\.3mf$").expect("a fixed pattern");
        if !name.is_match(&file) || file.to_lowercase().ends_with(files::SUFFIX) || file.contains("..") {
            return bad("Expected an unsliced .3mf file name");
        }
        let path = match &fields["model_base64"] {
            Value::Null => {
                let path = jobs::resolve_source(app, &fields["file"])?.ok_or_else(|| Fail::bad("Expected a model file"))?;
                let stat = path.symlink_metadata()?;
                if stat.is_symlink() || stat.len() > MAX_BYTES {
                    return bad("Expected a regular model up to 16 MiB");
                }
                Some(path)
            }
            _ => None,
        };
        let id = token_hex(8);
        let initial = json!({"slice_id": id, "state": "slicing"});
        {
            let mut entries = self.0.get();
            if entries.iter().any(|e| e.result["state"] == "slicing") {
                return bad("A plate is already slicing");
            }
            entries.push_back(Entry { id: id.clone(), owner: caller.user_id.clone(), result: initial.clone() });
            if entries.len() > KEEP {
                entries.pop_front();
            }
        }
        let (caller, fields) = (caller.clone(), fields.clone());
        super::store::background(move || {
            let work = || slice(app, &caller, &info, &fields, path.as_deref());
            let done =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(work)).unwrap_or_else(|_| Err(Fail::new(500, "internal error")));
            let mut result = done.unwrap_or_else(|e| {
                let text: String = e.text.chars().take(300).collect();
                json!({"state": "failed", "error": if e.status == 500 { format!("Slice failed: {text}") } else { text }})
            });
            result["slice_id"] = json!(id);
            if let Some(entry) = app.slices.0.get().iter_mut().find(|e| e.id == id) {
                entry.result = result;
            }
        });
        Ok(initial)
    }
}

fn slice(app: &App, caller: &Caller, printer: &Value, fields: &Value, path: Option<&Path>) -> Res<Value> {
    let tmp = tempfile::tempdir()?;
    let source = tmp.path().join(text(&fields["file"]));
    let mut data = Vec::new();
    match path {
        Some(path) => _ = std::fs::File::open(path)?.take(MAX_BYTES + 1).read_to_end(&mut data)?,
        None => data = BASE64_STANDARD.decode(text(&fields["model_base64"])).map_err(|e| Fail::bad(e.to_string()))?,
    }
    if data.is_empty() || data.len() as u64 > MAX_BYTES {
        return bad("Invalid source size");
    }
    std::fs::write(&source, data)?;
    let model = text(&printer["model"]);
    let (dest, mut out) = render(app, tmp.path(), &source, &model, fields)?;
    let name: String = source.file_stem().unwrap_or_default().to_string_lossy().chars().take(80).collect();
    let body = json!({"target": printer["serial"], "model": model, "file": dest, "name": name});
    let job = jobs::queue_review(app, caller, &body, true, Some(&source))?;
    let slug = app.hostname()?.replace('-', "_");
    let id = text(&job["id"]);
    log(&format!("sliced {name} for review as {id}"));
    out["state"] = json!("review");
    out["job_id"] = json!(id);
    out["review_path"] = json!(format!("/app/{slug}/queue/{id}"));
    Ok(out)
}
