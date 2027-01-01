//! The browser slicer's server side: it serves the engine and presets, keeps the uploaded models and packs the G-code that
//! the browser made into a .gcode.3mf.
use super::fail::{Fail, Res};
use super::files::{self, SUFFIX};
use super::queue::token_hex;
use super::store::{log, wall, write_json};
use crate::http::{Conn, Reply};
use crate::py::{self, str_or, text, truthy};
use crate::sync::Locked;
use md5::{Digest, Md5};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

const MAX_MODEL: u64 = 100 << 20;
/// A proxy in front of the app can refuse bodies of about 1 MB, so the browser sends a file in parts.
const MAX_PART: u64 = 1 << 20;
const KEEP_JOBS: usize = 10;
pub const BEDS: [&str; 5] = ["Cool Plate", "Engineering Plate", "High Temp Plate", "Textured PEI Plate", "Supertack Plate"];

/// Preset names per printer model; hub/externals.py holds the same table for the engine build.
pub static PRINTERS: LazyLock<Value> =
    LazyLock::new(|| serde_json::from_str(include_str!("printers.json")).expect("printers.json is valid"));

/// Presets of a model for a nozzle diameter ("0.4" is the model's own entry); None when there are none.
pub fn printer_cfg(model: &str, nozzle: &str) -> Option<Value> {
    let mut cfg = PRINTERS.get(model)?.clone();
    if !matches!(nozzle, "" | "0.4") {
        for (k, v) in cfg["nozzles"].get(nozzle)?.as_object()?.clone() {
            cfg[k] = v;
        }
    }
    Some(cfg)
}

pub struct Slicer {
    dir: PathBuf,
    engine: PathBuf,
    jobs: Mutex<HashMap<String, Value>>,
}

/// The job as the browser sees it: without the paths.
pub fn public(job: &Value) -> Value {
    let mut out = job.clone();
    if let Some(o) = out.as_object_mut() {
        o.shift_remove("model");
        o.shift_remove("result");
    }
    out
}

fn stem(name: &str) -> &str {
    name.rsplit_once('.').filter(|(s, _)| !s.is_empty()).map_or(name, |(s, _)| s)
}

fn base_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

pub fn clean(name: &str, also: &str) -> String {
    name.chars().map(|c| if c.is_ascii_alphanumeric() || also.contains(c) { c } else { '_' }).collect()
}

pub fn print_name(job: &Value) -> String {
    let filename = text(&job["filename"]);
    let name: String = clean(stem(&filename), "._ -").chars().take(60).collect();
    let name = if name.is_empty() { "model" } else { &name };
    format!("{name}_{}_{}{SUFFIX}", text(&job["quality"]), text(&job["printer"]["model"]).to_lowercase())
}

/// What an upload request sends.
enum Part {
    Whole(u64),
    Piece { offset: u64, total: u64, length: u64 },
}

fn part_of(h: &Conn) -> Res<Part> {
    let length = h.content_length().map_err(Fail::bad)?;
    let total = h.query("total");
    if total.is_empty() {
        return Ok(Part::Whole(length));
    }
    let offset = h.query("offset");
    let offset = if offset.is_empty() { Some(0) } else { offset.parse::<u64>().ok() };
    match (offset, total.parse::<u64>()) {
        (Some(offset), Ok(total))
            if (1..=MAX_MODEL).contains(&total) && offset < total && (1..=MAX_PART.min(total - offset)).contains(&length) =>
        {
            Ok(Part::Piece { offset, total, length })
        }
        _ => {
            let status = if length > MAX_PART { 413 } else { 400 };
            Err(Fail::new(status, format!("Send the file in parts of at most {MAX_PART} bytes with a valid offset and total.")))
        }
    }
}

/// The browser asks where to go on.
fn wrong_offset(h: &mut Conn, size: u64) -> Reply {
    h.drain(8 << 20);
    Reply::json(409, json!({"error": format!("Expected offset {size}."), "received": size}))
}

fn size_of(path: &Path) -> u64 {
    path.metadata().map_or(0, |m| m.len())
}

impl Slicer {
    pub fn new(dir: &Path, engine: &Path) -> io::Result<Self> {
        std::fs::create_dir_all(dir)?;
        let mut jobs = HashMap::new();
        for entry in std::fs::read_dir(dir)?.flatten() {
            let read = std::fs::read(entry.path().join("job.json")).ok();
            let Some(mut job) = read.and_then(|d| serde_json::from_slice::<Value>(&d).ok()).filter(Value::is_object) else { continue };
            if job["state"] == "queued" || job["state"] == "slicing" {
                job["state"] = json!("failed");
                job["error"] = json!("This job was left by an older version. Slice again in the browser.");
            }
            jobs.insert(entry.file_name().to_string_lossy().into_owned(), job);
        }
        Ok(Slicer { dir: dir.into(), engine: engine.into(), jobs: Mutex::new(jobs) })
    }

    pub fn job(&self, id: &str) -> Option<Value> {
        self.jobs.get().get(id).cloned()
    }

    #[cfg(debug_assertions)]
    pub fn forget(&self, id: &str) {
        self.jobs.get().remove(id);
    }

    pub fn save(&self, job: &Value) -> Res<()> {
        let id = text(&job["id"]);
        let path = self.dir.join(&id).join("job.json");
        write_json(&path, job)?;
        std::fs::set_permissions(&path, PermissionsExt::from_mode(0o644))?;
        self.jobs.get().insert(id, job.clone());
        Ok(())
    }

    fn prune(&self) {
        let mut jobs = self.jobs.get();
        let mut ages: Vec<(f64, String)> = jobs.iter().map(|(id, j)| (py::num(&j["created"]).unwrap_or(0.0), id.clone())).collect();
        ages.sort_by(|a, b| a.0.total_cmp(&b.0));
        for (_, id) in &ages[..ages.len().saturating_sub(KEEP_JOBS)] {
            jobs.remove(id);
            _ = std::fs::remove_dir_all(self.dir.join(id));
        }
    }

    // -- engine and presets --
    pub fn engine_file(&self, h: &Conn, name: &str) -> Res<Reply> {
        let root = files::realpath(&self.engine);
        let path = files::realpath(&root.join(name.trim_start_matches('/')));
        if name.starts_with('/') || !path.starts_with(&root) || !path.is_file() {
            return Err(Fail::missing("not found"));
        }
        let ctype = match path.extension().and_then(|e| e.to_str()) {
            Some("wasm") => "application/wasm",
            Some("mjs" | "js") => "text/javascript",
            Some("json") => "application/json",
            Some("md" | "txt") => "text/plain; charset=utf-8",
            _ => "application/octet-stream",
        };
        // Runtime folders are named after the engine release; version.json and presets change with the app.
        let fixed = name.contains('/') && !name.starts_with("presets/");
        super::web::send_file(h, &path, ctype, if fixed { "public, max-age=31536000, immutable" } else { "no-cache" })
    }

    pub fn presets(&self, model: &str, nozzle: &str) -> Res<Value> {
        let suffix = if matches!(nozzle, "" | "0.4") { String::new() } else { format!("-{nozzle}") };
        let path = self.engine.join("presets").join(format!("{model}{suffix}.json"));
        let data = std::fs::read(&path).map_err(|e| Fail::new(502, format!("{}: {e}", path.display())))?;
        serde_json::from_slice(&data).map_err(|e| Fail::new(502, e.to_string()))
    }

    /// The filament preset (its name) that the browser slices a tray with.
    pub fn filament(&self, h: &Conn, printers: &[Value]) -> Res<Value> {
        let unknown = || Fail::bad("Pick a printer and a loaded AMS tray or a library spool.");
        let printer = printers.iter().find(|p| p["serial"] == h.query("serial").as_str()).ok_or_else(unknown)?;
        let tray = tray_of(printer, h).ok_or_else(unknown)?;
        let (model, nozzle) = (text(&printer["model"]), nozzle_of(h));
        if printer_cfg(&model, &nozzle).is_none() {
            return Err(Fail::bad(format!("No profiles for a {nozzle} mm nozzle on this printer.")));
        }
        let presets = self.presets(&model, &nozzle)?;
        let found = choose_filament(presets["filaments"].as_array().map_or(&[], Vec::as_slice), &tray);
        let missing = || Fail::bad(format!("No filament preset for {} ({}).", text(&tray["name"]), text(&tray["type"])));
        let found = found.ok_or_else(missing)?;
        // A preset that wants a hardened nozzle (hardness above the plain steel value) is refused for a stainless one.
        let hardness = found["config"]["required_nozzle_HRC"].as_array().into_iter().flatten().filter_map(py::int).max();
        if h.query("nozzle_type") == "stainless_steel" && hardness.unwrap_or(0) > 3 {
            let name = text(&found["name"]);
            return Err(Fail::bad(format!("{} needs a hardened steel nozzle.", name.split(" @").next().unwrap_or(&name))));
        }
        Ok(json!({"filament": found["name"]}))
    }

    // -- jobs --
    /// A new job from an uploaded model, or from its first part.
    pub fn upload(&self, h: &mut Conn, owner: &str) -> Res<Value> {
        let name = h.query("name");
        let name = base_name(&name).to_string();
        let kind = name.rsplit_once('.').map(|(_, e)| e.to_lowercase()).unwrap_or_default();
        if !["stl", "3mf", "obj", "step", "stp"].contains(&kind.as_str()) {
            return Err(Fail::bad("Upload an .stl, .3mf, .obj or .step file."));
        }
        let (length, total, parts) = match part_of(h)? {
            Part::Whole(length) => (length, length, false),
            Part::Piece { offset: 0, total, length } => (length, total, true),
            Part::Piece { .. } => return Err(Fail::bad("The first part starts at offset 0.")),
        };
        if !(1..=MAX_MODEL).contains(&length) {
            return Err(Fail::new(413, "The file must be 1 byte to 100 MB."));
        }
        let id = token_hex(6);
        let dir = self.dir.join(&id);
        std::fs::create_dir_all(&dir)?;
        let model = dir.join(clean(&name, "._-"));
        io::copy(&mut h.take(length), &mut File::create(&model)?)?;
        let done = length == total;
        let mut job = json!({"id": id, "filename": name, "model": model, "state": if done { "uploaded" } else { "uploading" },
                             "created": wall()});
        if !done {
            job["total"] = json!(total);
        }
        job["owner_user_id"] = json!(owner);
        self.save(&job)?;
        self.prune();
        let mut out = public(&job);
        if parts {
            out["received"] = json!(length);
        }
        Ok(out)
    }

    /// The next part of a model that `upload` started.
    pub fn upload_part(&self, h: &mut Conn, mut job: Value) -> Res<Reply> {
        let Part::Piece { offset, total, length } = part_of(h)? else {
            return Err(Fail::bad("This job is not waiting for more parts of the model."));
        };
        if job["state"] != "uploading" || job["total"] != total {
            return Err(Fail::bad("This job is not waiting for more parts of the model."));
        }
        let path = PathBuf::from(text(&job["model"]));
        let size = size_of(&path);
        if offset != size {
            return Ok(wrong_offset(h, size));
        }
        io::copy(&mut h.take(length), &mut OpenOptions::new().append(true).open(&path)?)?;
        let size = size_of(&path);
        if size == total {
            job["state"] = json!("uploaded");
            job.as_object_mut().and_then(|o| o.shift_remove("total"));
        }
        self.save(&job)?;
        let mut out = public(&job);
        out["received"] = json!(size);
        Ok(Reply::json(200, out))
    }

    /// The whole G-code, or the answer to one part of it.
    fn gcode_body(&self, h: &mut Conn, id: &str) -> Res<Result<Vec<u8>, Reply>> {
        let (offset, total, length) = match part_of(h)? {
            Part::Piece { offset, total, length } => (offset, total, length),
            Part::Whole(length) => {
                if !(1..=MAX_MODEL).contains(&length) {
                    return Err(Fail::new(413, "The G-code must be 1 byte to 100 MB."));
                }
                let gcode = h.body(length).unwrap_or_default();
                let whole = gcode.len() as u64 == length;
                return if whole { Ok(Ok(gcode)) } else { Err(Fail::bad("The G-code upload was cut short.")) };
            }
        };
        let path = self.dir.join(id).join("gcode.part");
        let size = if offset == 0 { 0 } else { size_of(&path) };
        if offset != size {
            return Ok(Err(wrong_offset(h, size)));
        }
        let mut file = if offset == 0 { File::create(&path)? } else { OpenOptions::new().append(true).open(&path)? };
        io::copy(&mut h.take(length), &mut file)?;
        let size = size_of(&path);
        if size != total {
            return Ok(Err(Reply::json(200, json!({"received": size, "total": total}))));
        }
        let gcode = std::fs::read(&path)?;
        std::fs::remove_file(&path)?;
        Ok(Ok(gcode))
    }

    /// G-code that the browser sliced: packed as a .gcode.3mf and kept as the job's result.
    pub fn take_gcode(&self, h: &mut Conn, mut job: Value, printers: &dyn Fn() -> Res<Vec<Value>>) -> Res<Reply> {
        let id = text(&job["id"]);
        let gcode = match self.gcode_body(h, &id)? {
            Ok(gcode) => gcode,
            Err(reply) => return Ok(reply),
        };
        let printer = printers()?.into_iter().find(|p| p["serial"] == h.query("serial").as_str());
        let printer = printer.ok_or_else(|| Fail::bad("Unknown printer."))?;
        let (model, nozzle) = (text(&printer["model"]), nozzle_of(h));
        let cfg = printer_cfg(&model, &nozzle);
        let cfg = cfg.ok_or_else(|| Fail::bad(format!("No profiles for a {nozzle} mm nozzle on this printer.")))?;
        let (quality, bed) = (h.query("quality"), h.query("bed"));
        let bed = if bed.is_empty() { text(&printer["bed"]) } else { bed };
        if cfg["quality"].get(&quality).is_none() || !BEDS.contains(&bed.as_str()) {
            return Err(Fail::bad("Unknown quality or plate."));
        }
        let tray = tray_of(&printer, h).ok_or_else(|| Fail::bad("Pick a loaded AMS tray or a spool from the library."))?;
        let wrong = || Fail::bad("Unknown filament preset or missing print statistics.");
        let presets = self.presets(&model, &nozzle).map_err(|_| wrong())?;
        let named = h.query("filament");
        let filament = presets["filaments"].as_array().into_iter().flatten().find(|f| f["name"] == named.as_str()).ok_or_else(wrong)?;
        let number = |key: &str| h.query(key).trim().parse::<f64>().ok().filter(|n| n.is_finite());
        let (seconds, grams) = (number("seconds").ok_or_else(wrong)? as i64, number("grams").ok_or_else(wrong)?);
        let metres = if h.query("metres").is_empty() { 0.0 } else { number("metres").ok_or_else(wrong)? };

        let out = self.dir.join(&id).join("out");
        _ = std::fs::remove_dir_all(&out);
        std::fs::create_dir_all(&out)?;
        let model_path = text(&job["model"]);
        let result = out.join(format!("{}{SUFFIX}", stem(base_name(&model_path))));
        let facts = Facts { bed: &bed, model_id: &text(&cfg["model_id"]), nozzle: &nozzle, seconds, grams, metres };
        pack(&result, &gcode, &presets["machine"], &presets["process"][&quality], filament, &tray, &text(&job["filename"]), &facts)?;
        let or = |key: &str| Some(h.query(key)).filter(|v| !v.is_empty()).unwrap_or("?".into());
        let fields = json!({
            "state": "done", "result": result, "info": slice_info(&result)?, "quality": quality, "nozzle": nozzle, "error": null, "sent": null,
            "printer": {"serial": printer["serial"], "name": printer["name"], "model": printer["model"]},
            "settings": {"printer": cfg["preset"], "process": cfg["quality"][&quality], "filament": filament["name"], "bed": bed,
                         "tray": tray},
            "log": format!("Sliced in the browser ({} engine, {} s).", or("engine"), or("slice_s")), "finished": wall(),
        });
        for (k, v) in fields.as_object().cloned().unwrap_or_default() {
            job[k] = v;
        }
        self.save(&job)?;
        Ok(Reply::json(200, public(&job)))
    }

    /// The plate picture or the G-code of a finished slice.
    pub fn slice_file(&self, job: &Value, name: &str) -> Res<Reply> {
        if job["state"] != "done" {
            return Err(Fail::missing("no slice"));
        }
        let (member, ctype) = if name == "plate.png" {
            ("Metadata/plate_1.png", "image/png")
        } else {
            ("Metadata/plate_1.gcode", "text/plain; charset=utf-8")
        };
        let mut zip = files::open(Path::new(&text(&job["result"])))?;
        let data = files::member(&mut zip, member, u64::MAX)?.ok_or_else(|| Fail::missing("not in the slice"))?;
        Ok(Reply::bytes(200, data, ctype))
    }

    /// Note on the job what happened to its print, and drop the share copy that no one needs any more.
    pub fn sent(&self, mut job: Value, dest: &Path, status: u16, answer: &Value) -> Res<()> {
        // The printer's picture reads the sent copy while it prints, so it stays until this slice is sent again.
        let old = job["sent"]["file"].as_str().map(PathBuf::from);
        if status != 200 {
            _ = std::fs::remove_file(dest);
        } else if let Some(old) = old.filter(|o| o != dest) {
            _ = std::fs::remove_file(old);
        }
        job["sent"] = json!({"at": wall(), "file": dest, "status": status, "answer": answer});
        self.save(&job)?;
        let name = dest.file_name().unwrap_or_default().to_string_lossy();
        log(&format!("print {name} -> {}: {status}", text(&job["printer"]["serial"])));
        Ok(())
    }
}

fn nozzle_of(h: &Conn) -> String {
    Some(h.query("nozzle")).filter(|n| !n.is_empty()).unwrap_or("0.4".into())
}

/// A loaded AMS tray (tray=ams:id), else a library spool named by type, brand, name and colour (not loaded: no ams and id).
fn tray_of(printer: &Value, h: &Conn) -> Option<Value> {
    let want = h.query("tray");
    if !want.is_empty() {
        let hit = |t: &&Value| format!("{}:{}", text(&t["ams"]), text(&t["id"])) == want;
        return printer["trays"].as_array()?.iter().find(hit).cloned();
    }
    let trimmed = |key: &str| h.query(key).trim().to_string();
    let kind = trimmed("type");
    if kind.is_empty() {
        return None;
    }
    let colour: String = h.query("colour").chars().filter(char::is_ascii_hexdigit).take(6).collect();
    let colour = if colour.len() == 6 { colour } else { "C8C8C8".into() };
    let (name, spool) = (trimmed("name"), h.query("spool"));
    Some(json!({"ams": null, "id": null, "type": kind, "idx": "", "brand": trimmed("brand"),
                "name": if name.is_empty() { &kind } else { &name }, "colour": format!("#{colour}"),
                "spool_id": Some(spool).filter(|s| !s.is_empty())}))
}

/// The tray's filament id, else a preset named like brand and name (library spools), else Generic of its type; fewest
/// printers first. Only the first word of the brand counts: preset names have no more of it.
pub fn choose_filament<'a>(filaments: &'a [Value], tray: &Value) -> Option<&'a Value> {
    let brand = str_or(&tray["brand"], "");
    let wanted = format!("{} {}", brand.split_whitespace().next().unwrap_or(""), str_or(&tray["name"], "")).to_lowercase();
    let words: Vec<&str> = if tray["ams"].is_null() { wanted.split_whitespace().collect() } else { Vec::new() };
    let rank = |f: &Value| {
        let (name, same) = (text(&f["name"]), f["type"] == tray["type"]);
        let lower = name.to_lowercase();
        let short = lower.split(" @").next().unwrap_or("");
        match () {
            () if truthy(tray.get("idx")) && f["id"] == tray["idx"] => 0,
            () if same && !words.is_empty() && words.iter().all(|w| short.contains(w)) => 1,
            () if same && name.starts_with("Generic ") => 2,
            () => 9,
        }
    };
    let fits = filaments.iter().map(|f| (rank(f), py::int(&f["n"]), text(&f["name"]), f)).filter(|f| f.0 < 9);
    fits.min_by(|a, b| (a.0, a.1, &a.2).cmp(&(b.0, b.1, &b.2))).map(|f| f.3)
}

/// The loaded slots in the bridge's answer to GET /api/ams/<serial>.
pub fn trays(ams: &Value) -> Vec<Value> {
    let mut out = Vec::new();
    for unit in ams["ams"]["ams"].as_array().into_iter().flatten() {
        for t in unit["tray"].as_array().into_iter().flatten().filter(|t| truthy(t.get("tray_type"))) {
            let colour: String = str_or(&t["tray_color"], "C8C8C8FF").chars().take(6).collect();
            out.push(json!({"ams": unit.get("id").map_or("0".into(), text), "id": text(&t["id"]), "type": t["tray_type"],
                            "idx": str_or(&t["tray_info_idx"], ""),
                            "name": py::first(t, &["tray_sub_brands"], t["tray_type"].clone()), "colour": format!("#{colour}")}));
        }
    }
    out
}

/// Print time, grams and filaments of a packed slice, for the slice page.
fn slice_info(path: &Path) -> Res<Value> {
    let mut zip = files::open(path)?;
    let has_png = zip.file_names().any(|n| n == "Metadata/plate_1.png");
    let raw = files::member(&mut zip, "Metadata/slice_info.config", files::CONFIG_MAX)?.unwrap_or_default();
    let raw = String::from_utf8_lossy(&raw).into_owned();
    let doc = roxmltree::Document::parse(&raw).map_err(|e| Fail::bad(e.to_string()))?;
    let plate = doc.descendants().find(|n| n.has_tag_name("plate")).ok_or_else(|| Fail::bad("the slice has no plate"))?;
    let all = |tag: &'static str| plate.descendants().filter(move |n| n.has_tag_name(tag));
    let meta = |key: &str| {
        let hit = all("metadata").find(|m| m.attribute("key") == Some(key));
        hit.and_then(|m| m.attribute("value")).and_then(|v| v.parse::<f64>().ok()).unwrap_or(0.0)
    };
    let filament = |f: roxmltree::Node| -> Value {
        ["id", "type", "color", "used_g", "used_m"].iter().map(|k| (k.to_string(), json!(f.attribute(*k)))).collect::<Map<_, _>>().into()
    };
    Ok(
        json!({"seconds": meta("prediction") as i64, "grams": meta("weight"), "filaments": all("filament").map(filament).collect::<Vec<_>>(),
              "warnings": all("warning").map(|w| w.attribute("msg")).collect::<Vec<_>>(), "has_png": has_png,
              "objects": all("object").map(|o| o.attribute("name")).collect::<Vec<_>>()}),
    )
}

pub struct Facts<'a> {
    pub bed: &'a str,
    pub model_id: &'a str,
    pub nozzle: &'a str,
    pub seconds: i64,
    pub grams: f64,
    pub metres: f64,
}

const CONTENT_TYPES: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
 <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
 <Default Extension="model" ContentType="application/vnd.ms-package.3dmanufacturing-3dmodel+xml"/>
 <Default Extension="gcode" ContentType="text/x.gcode"/>
</Types>"#;
const RELS: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
 <Relationship Target="/3D/3dmodel.model" Id="rel-1" Type="http://schemas.microsoft.com/3dmanufacturing/2013/01/3dmodel"/>
</Relationships>"#;
const MODEL: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<model unit="millimeter" xml:lang="en-US" xmlns="http://schemas.microsoft.com/3dmanufacturing/core/2015/02">
 <resources/><build/>
</model>"#;

fn attribute(value: &str) -> String {
    let mut out = String::from("\"");
    for c in value.chars() {
        match c {
            '&' => out += "&amp;",
            '<' => out += "&lt;",
            '>' => out += "&gt;",
            '"' => out += "&quot;",
            '\n' | '\r' | '\t' => out += &format!("&#{};", u32::from(c)),
            c => out.push(c),
        }
    }
    out + "\""
}

/// The G-code with its md5, slice_info.config and the flattened presets: the shape that the app and the vendor's sender
/// read. The vendor slicer's thumbnails and 3D model are not made.
#[allow(clippy::too_many_arguments)]
pub fn pack(
    dest: &Path,
    gcode: &[u8],
    machine: &Value,
    process: &Value,
    filament: &Value,
    tray: &Value,
    object: &str,
    facts: &Facts,
) -> Res<()> {
    let mut settings = machine.as_object().cloned().unwrap_or_default();
    settings.extend(process.as_object().cloned().unwrap_or_default());
    for (key, value) in [
        ("curr_bed_type", json!(facts.bed)),
        ("printer_settings_id", machine["name"].clone()),
        ("print_settings_id", process["name"].clone()),
        ("filament_settings_id", json!([filament["name"]])),
        ("filament_colour", json!([tray["colour"]])),
        ("flattened_presets", json!({"machine": machine, "process": process, "filaments": [filament["config"]]})),
    ] {
        settings.insert(key.into(), value);
    }
    let Facts { seconds, grams, metres, .. } = facts;
    let info = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<config>
 <plate>
  <metadata key="index" value="1"/>
  <metadata key="printer_model_id" value={}/>
  <metadata key="nozzle_diameters" value={}/>
  <metadata key="prediction" value="{seconds}"/>
  <metadata key="weight" value="{grams:.2}"/>
  <object identify_id="1" name={} skipped="false"/>
  <filament id="1" type={} color={} used_m="{metres:.2}" used_g="{grams:.2}"/>
 </plate>
</config>
"#,
        attribute(facts.model_id),
        attribute(facts.nozzle),
        attribute(object),
        attribute(&text(&filament["type"])),
        attribute(&text(&tray["colour"])),
    );
    let md5: String = Md5::digest(gcode).iter().map(|b| format!("{b:02x}")).collect();
    let settings = py::pretty(&Value::Object(settings));
    let members: [(&str, &[u8]); 7] = [
        ("[Content_Types].xml", CONTENT_TYPES.as_bytes()),
        ("_rels/.rels", RELS.as_bytes()),
        ("3D/3dmodel.model", MODEL.as_bytes()),
        ("Metadata/plate_1.gcode", gcode),
        ("Metadata/plate_1.gcode.md5", md5.as_bytes()),
        ("Metadata/slice_info.config", info.as_bytes()),
        ("Metadata/project_settings.config", &settings),
    ];
    let mut zip = zip::ZipWriter::new(File::create(dest)?);
    for (name, data) in members {
        let options = zip::write::SimpleFileOptions::default();
        zip.start_file(name, options).map_err(|e| Fail::new(500, e.to_string()))?;
        zip.write_all(data)?;
    }
    zip.finish().map_err(|e| Fail::new(500, e.to_string()))?;
    Ok(())
}
