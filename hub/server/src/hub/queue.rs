//! Multi-printer print queue. All I/O goes through `Host`, so tests can use fakes.
use super::fail::{Fail, Res};
use super::plate_plan::PlatePlan;
use super::registry::{Registry, entity};
use super::store::{log, read_json, write_json};
use crate::py::{self, str_or};
use crate::sync::Locked;
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

const HISTORY: usize = 200;
/// Print status values that allow a new job.
pub const STARTABLE: [&str; 3] = ["idle", "finish", "failed"];
pub const START_TIMEOUT: f64 = 600.0;
/// Seconds a print start may rely on a printer status.
pub const START_STATUS_AGE: f64 = 60.0;
/// The file may have reached the printer.
const SEND_LOST: &str = "send timed out; check the printer before you retry";
/// Print options that also take "auto".
const TRI: [&str; 3] = ["bed_leveling", "flow_cali", "nozzle_offset_cali"];
const BED_TYPES: [&str; 7] = ["auto", "cool_plate", "eng_plate", "hot_plate", "textured_plate", "supertack_plate", "3d_effect_plate"];
const NAME_MAX: usize = 80;
/// The models the slicer takes; a sliced .gcode.3mf is not one.
const MODEL_EXT: [&str; 5] = [".stl", ".3mf", ".obj", ".step", ".stp"];
const SUFFIX: &str = ".gcode.3mf";
const VARIANTS_MAX: usize = 3;
const COMMENT_MAX: usize = 2000;
const NOTE_MAX: usize = 2000;
/// Bridge calls for the silent level before the job prints at normal speed.
const QUIET_TRIES: i64 = 3;
/// Seconds after the start in which the AMS may not report drying yet.
const DRY_GRACE: f64 = 120.0;
/// Seconds past the set time before a job whose state is unknown counts as done.
const DRY_SLACK: f64 = 600.0;
/// Not yet sent to a printer.
const WAITING: [&str; 2] = ["queued", "pending_approval"];
/// "sending": reserved for a printer while the file goes out, with no lock held; "starting": sent, the printer has not begun.
const BUSY: [&str; 4] = ["sending", "starting", "printing", "drying"];

/// A refused or failed send. `unsure`: a timeout, so the file may be on the printer.
pub struct SendFail {
    pub text: String,
    pub unsure: bool,
}

/// What the queue asks of the app. A `String` error is the refusal text that the person sees.
pub trait Host: Send + Sync {
    fn clock(&self) -> f64;
    /// True for an active Home Assistant admin.
    fn is_admin(&self, user_id: &str) -> bool;
    fn state(&self, entity: &str) -> Option<String>;
    /// The same for a start: None when the status is too old.
    fn start_state(&self, entity: &str) -> Option<String>;
    fn call_service(&self, domain: &str, service: &str, data: &Value) -> Result<(), String>;
    fn send_print(&self, data: Value) -> Result<(), SendFail>;
    fn stop_print(&self, serial: &str) -> Result<(), String>;
    /// Sets the print speed level ("silent").
    fn set_speed(&self, serial: &str, level: &str) -> Result<(), String>;
    /// Loaded AMS trays as [{"type", "colour"}].
    fn trays(&self, serial: &str) -> Vec<Value>;
    /// The installed nozzle diameter in mm; an unknown one never blocks a start.
    fn nozzle(&self, serial: &str) -> Option<String>;
    /// The build plate a job is sliced for; an unknown one never blocks a start.
    fn bed(&self, job: &Value) -> Option<String>;
    /// Open change requests [{"wait": "0.6 mm nozzle", ...}] of a job; `waiting` holds the ids of all waiting jobs.
    fn requests(&self, job_id: &str, waiting: &HashSet<String>, fresh: bool) -> Vec<Value>;
    /// May veto a job at start time (the owner's grant lapsed).
    fn job_allowed(&self, job: &Value, serial: &str) -> bool;
    /// An error with status 400 is a wrong request, any other the bridge's refusal.
    fn dry_start(&self, serial: &str, dry: &Value) -> Res<()>;
    fn dry_stop(&self, serial: &str, ams_id: &Value) -> Result<(), String>;
    /// {"active", "left_min"}, or None when unknown.
    fn dry_state(&self, serial: &str, ams_id: &Value) -> Option<Value>;
    /// The job left the history, so its files can go.
    fn drop_job(&self, job: &Value);
    /// A variant file of a review job goes.
    fn drop_file(&self, name: &str);
    /// job["file"] changed: read the slice facts from it again.
    fn adopt(&self, job: &mut Value) -> Res<()>;
    fn has_file(&self, job: &Value) -> bool;
    /// Unix time the printer's current print ends, also one that Druckwerk did not start.
    fn busy_until(&self, serial: &str) -> Option<f64>;
    /// The camera's plate check (it stores a sure plate); None when there is no camera check. Takes up to a minute.
    fn detect_plate(&self, serial: &str) -> Option<Result<Value, String>>;
}

pub fn is_waiting(job: &Value) -> bool {
    job["state"].as_str().is_some_and(|s| WAITING.contains(&s))
}

pub fn is_busy(job: &Value) -> bool {
    job["state"].as_str().is_some_and(|s| BUSY.contains(&s))
}

pub fn is_dry(job: &Value) -> bool {
    job["kind"] == "dry"
}

/// Random hex digits, two per byte.
pub fn token_hex(bytes: usize) -> String {
    random(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

pub fn random(bytes: usize) -> Vec<u8> {
    use std::io::Read;
    let mut out = vec![0; bytes];
    std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut out)).expect("the system has a random source");
    out
}

/// Send-time print options with the defaults of the bridge before they existed.
fn defaults() -> Map<String, Value> {
    let all = json!({
        "timelapse": false, "bed_leveling": true, "use_ams": true, "flow_cali": true, "vibration_cali": true, "layer_inspect": false,
        "nozzle_offset_cali": false, "bed_type": "auto", "ext_change_assist": false, "quiet": false,
    });
    all.as_object().cloned().unwrap_or_default()
}

fn colour(value: &Value) -> String {
    str_or(value, "").to_lowercase().chars().filter(char::is_ascii_hexdigit).take(6).collect()
}

fn checked_name(name: &Value, default: &str) -> Res<String> {
    match name {
        Value::Null => Ok(default.into()),
        Value::String(s) if s.trim().is_empty() => Ok(default.into()),
        Value::String(s) if s.trim().chars().count() <= NAME_MAX => Ok(s.trim().into()),
        _ => Err(Fail::bad(format!("name must be text of at most {NAME_MAX} characters"))),
    }
}

pub fn is_model_name(name: &str) -> bool {
    let lower = name.to_lowercase();
    MODEL_EXT.iter().any(|e| lower.ends_with(e))
        && !lower.ends_with(SUFFIX)
        && !name.contains('/')
        && !name.starts_with('.')
        && !name.contains("..")
}

/// A .gcode.3mf name in the share.
pub fn is_share_name(file: &str) -> bool {
    file.ends_with(SUFFIX) && !file.contains('/') && !file.contains("..")
}

/// `options` with the given ones checked and set.
fn with_options(mut options: Map<String, Value>, new: &Value) -> Res<Map<String, Value>> {
    let known = defaults();
    for (k, v) in new.as_object().into_iter().flatten() {
        if !known.contains_key(k) {
            return Err(Fail::bad(format!("bad option: {k}")));
        }
        let ok = match k.as_str() {
            "bed_type" => v.as_str().is_some_and(|v| BED_TYPES.contains(&v)),
            k => v.is_boolean() || (TRI.contains(&k) && v == "auto"),
        };
        if !ok {
            return Err(Fail::bad(format!("bad option: {k} ({})", py::repr(v))));
        }
        options.insert(k.clone(), v.clone());
    }
    Ok(options)
}

fn checked_num(v: &Value, what: &str) -> Res<Value> {
    if v.is_number() { Ok(v.clone()) } else { Err(Fail::bad(format!("{what} must be a number"))) }
}

fn checked_text(v: &Value, what: &str, limit: usize, empty: bool) -> Res<String> {
    let text = v.as_str().filter(|s| s.chars().count() <= limit && (empty || !s.trim().is_empty()));
    let bound = if empty { "at most " } else { "1 to " };
    text.map(String::from).ok_or_else(|| Fail::bad(format!("{what} must be text of {bound}{limit} characters")))
}

fn capitalized(text: &str) -> String {
    let mut chars = text.chars();
    chars.next().map_or(String::new(), |c| c.to_uppercase().chain(chars.as_str().to_lowercase().chars()).collect())
}

/// The review part of a new job: 1 to 3 variants with distinct ids, files in the share, and the one shown first.
fn checked_review(spec: &Value) -> Res<Value> {
    let variants = spec["variants"].as_array().filter(|v| (1..=VARIANTS_MAX).contains(&v.len()));
    let variants = variants.ok_or_else(|| Fail::bad(format!("variants must be a list of 1 to {VARIANTS_MAX} entries")))?;
    let mut out: Vec<Value> = Vec::new();
    for v in variants {
        let fits = |id: &&str| {
            (1..=20).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
        };
        let id = v["id"].as_str().filter(fits);
        let id = id.ok_or_else(|| Fail::bad("each variant needs an id of 1 to 20 characters: a-z, 0-9, _ or -"))?;
        let file = v["file"].as_str().filter(|f| is_share_name(f));
        let file = file.ok_or_else(|| Fail::bad("a variant file must be a .gcode.3mf name in the share"))?;
        if out.iter().any(|o| o["id"] == id) {
            return Err(Fail::bad("variant ids must differ"));
        }
        let label = checked_text(&py::first(v, &["label"], json!(capitalized(id))), "label", 40, false)?;
        out.push(json!({
            "id": id, "label": label, "file": file, "seconds": v["seconds"], "grams": v["grams"], "layer_height": v["layer_height"],
        }));
    }
    let default = if spec["default"].is_null() { out[0]["id"].clone() } else { spec["default"].clone() };
    if !out.iter().any(|v| v["id"] == default) {
        return Err(Fail::bad("default must be the id of a variant"));
    }
    Ok(json!({"variants": out, "default": default, "variant": null, "comments": [], "decision": null}))
}

/// The fields of a comment from a request; the label is made by the UI.
fn checked_comment(b: &Value) -> Res<Map<String, Value>> {
    if !b.is_object() {
        return Err(Fail::bad("a comment must be an object"));
    }
    let layer = b["layer"].as_u64().ok_or_else(|| Fail::bad("layer must be a whole number from 0"))?;
    let rect = match &b["rect"] {
        Value::Null => Value::Null,
        Value::Array(r) if r.len() == 4 => Value::Array(r.iter().map(|n| checked_num(n, "rect")).collect::<Res<_>>()?),
        _ => return Err(Fail::bad("rect must be [x0, y0, x1, y1] or null")),
    };
    let optional = |k: &str| if b[k].is_null() { Ok(Value::Null) } else { checked_text(&b[k], k, 80, false).map(Value::from) };
    let out = json!({
        "text": checked_text(&b["text"], "text", COMMENT_MAX, false)?, "variant": b["variant"], "layer": layer,
        "z": checked_num(&b["z"], "z")?, "x": checked_num(&b["x"], "x")?, "y": checked_num(&b["y"], "y")?, "rect": rect,
        "object": optional("object")?, "feature": optional("feature")?,
        "label": checked_text(&py::first(b, &["label"], json!("")), "label", 200, true)?,
    });
    Ok(out.as_object().cloned().unwrap_or_default())
}

/// How long a job keeps its printer busy, 0 when unknown.
fn seconds(job: &Value) -> f64 {
    if is_dry(job) { job["dry"]["hours"].as_f64().unwrap_or(0.0) * 3600.0 } else { job["print_seconds"].as_f64().unwrap_or(0.0) }
}

/// Tray "0" is a real slot; only these words mean no filament.
fn tray_ok(tray: Option<&str>) -> bool {
    tray.is_some_and(|t| !["none", "unknown", "unavailable", ""].contains(&t.trim().to_lowercase().as_str()))
}

fn set(job: &mut Value, fields: Value) {
    if let (Some(job), Value::Object(fields)) = (job.as_object_mut(), fields) {
        job.extend(fields);
    }
}

fn unset(job: &mut Value, keys: &[&str]) {
    if let Some(job) = job.as_object_mut() {
        keys.iter().for_each(|k| _ = job.shift_remove(*k));
    }
}

fn of_target(job: &Value, serial: &str) -> bool {
    job["target"] == serial || job["printer"] == serial
}

#[derive(Default)]
pub struct State {
    pub jobs: Vec<Value>,
    pub history: Vec<Value>,
    /// changing_filament lasts about 1 s, shorter than a poll; `observe` latches it per serial.
    seen_change: HashMap<String, bool>,
}

impl State {
    fn at(&self, id: &str) -> Res<usize> {
        self.jobs.iter().position(|j| j["id"] == id).ok_or_else(|| Fail::missing("no such queued job"))
    }

    pub fn find(&self, id: &str) -> Res<&Value> {
        Ok(&self.jobs[self.at(id)?])
    }

    /// The waiting job, or an error that says what only waiting jobs can do.
    fn waiting(&mut self, id: &str, what: &str) -> Res<&mut Value> {
        let at = self.at(id)?;
        if is_waiting(&self.jobs[at]) { Ok(&mut self.jobs[at]) } else { Err(Fail::conflict(format!("only waiting jobs can {what}"))) }
    }

    pub fn busy(&self, serial: &str) -> Option<&Value> {
        self.jobs.iter().find(|j| is_busy(j) && j["printer"] == serial)
    }

    pub fn waiting_ids(&self) -> HashSet<String> {
        self.jobs.iter().filter(|j| is_waiting(j)).map(|j| py::text(&j["id"])).collect()
    }
}

/// A print job to add. The values come from a request, so they are checked by `add`.
#[derive(Default)]
pub struct NewJob {
    pub file: Value,
    pub source: Value,
    pub target: Value,
    pub model: Value,
    pub filaments: Value,
    pub options: Value,
    pub name: Value,
    pub review: Value,
    pub source_model: Value,
}

#[derive(Default)]
pub struct Owner {
    pub user_id: Option<String>,
    pub name: String,
    pub pending: bool,
}

#[derive(Default)]
pub struct Start<'a> {
    pub plate_clear: bool,
    pub job_id: Option<&'a str>,
    pub confirmed: bool,
    /// The plate that the person says is in the printer.
    pub plate: Value,
    /// Auto-start looked at the plate itself, just before.
    pub looked: bool,
}

pub struct Queue {
    pub registry: Arc<Registry>,
    pub planner: Option<Arc<PlatePlan>>,
    path: PathBuf,
    start_timeout: f64,
    state: Mutex<State>,
}

/// Each wanted filament needs its own tray of the same type and colour.
pub fn colours_fit(filaments: &Value, trays: &[Value]) -> bool {
    let mut free: Vec<&Value> = trays.iter().collect();
    filaments.as_array().into_iter().flatten().all(|want| {
        let hit = free.iter().position(|t| {
            str_or(&t["type"], "").to_lowercase() == str_or(&want["type"], "").to_lowercase()
                && (!py::truthy(want.get("colour")) || colour(&t["colour"]) == colour(&want["colour"]))
        });
        hit.map(|at| free.remove(at)).is_some()
    })
}

impl Queue {
    pub fn new(
        registry: Arc<Registry>,
        planner: Option<Arc<PlatePlan>>,
        data_dir: &Path,
        start_timeout: f64,
        h: &dyn Host,
    ) -> io::Result<Self> {
        std::fs::create_dir_all(data_dir)?;
        let path = data_dir.join("queue.json");
        let saved = read_json(&path, json!({}))?;
        let list = |key: &str| saved[key].as_array().cloned().unwrap_or_default();
        let mut state = State { jobs: list("jobs"), history: list("history"), ..Default::default() };
        for job in state.jobs.iter_mut().chain(&mut state.history).filter_map(Value::as_object_mut) {
            // Jobs saved before kinds and names existed.
            let file = job.get("file").cloned().unwrap_or(json!(""));
            let name = file.as_str().and_then(|f| f.strip_suffix(SUFFIX)).map_or(file.clone(), |f| json!(f));
            job.entry("kind").or_insert(json!("print"));
            job.entry("name").or_insert(name);
        }
        let queue = Queue { registry, planner, path, start_timeout, state: Mutex::new(state) };
        let mut state = queue.state.get();
        // The hub stopped during a send: the print may or may not have begun.
        for id in state.jobs.iter().filter(|j| j["state"] == "sending").map(|j| py::text(&j["id"])).collect::<Vec<_>>() {
            let why = "the app restarted while the file was sent; check the printer before a retry";
            _ = queue.finish(&mut state, h, &id, "failed", Some(why));
        }
        drop(state);
        Ok(queue)
    }

    pub fn lock(&self) -> MutexGuard<'_, State> {
        self.state.get()
    }

    pub fn jobs(&self) -> Vec<Value> {
        self.state.get().jobs.clone()
    }

    pub fn history(&self) -> Vec<Value> {
        self.state.get().history.clone()
    }

    pub fn save(&self, state: &mut State, h: &dyn Host) -> Res<()> {
        let extra = state.history.len().saturating_sub(HISTORY);
        state.history.drain(..extra).for_each(|job| h.drop_job(&job));
        Ok(write_json(&self.path, &json!({"jobs": state.jobs, "history": state.history}))?)
    }

    /// A job in the queue or in the history.
    pub fn find_any(&self, id: &str) -> Res<Value> {
        let state = self.state.get();
        state.jobs.iter().chain(&state.history).find(|j| j["id"] == id).cloned().ok_or_else(|| Fail::missing("no such job"))
    }

    /// Change a job of the queue or the history in place and save, for the app's own fields. None when it is gone.
    pub fn update(&self, h: &dyn Host, id: &str, fields: Value) -> Res<Option<Value>> {
        let mut state = self.state.get();
        let State { jobs, history, .. } = &mut *state;
        let Some(job) = jobs.iter_mut().chain(history).find(|j| j["id"] == id) else { return Ok(None) };
        set(job, fields);
        let job = job.clone();
        self.save(&mut state, h)?;
        Ok(Some(job))
    }

    /// Take out a job whose creation failed halfway, without a trace in the history.
    pub fn forget(&self, h: &dyn Host, id: &str) -> Res<()> {
        let mut state = self.state.get();
        state.jobs.retain(|j| j["id"] != id);
        self.save(&mut state, h)
    }

    /// Move a job to the history. Its files stay until it leaves the history: a cancelled job can be retried.
    fn finish(&self, state: &mut State, h: &dyn Host, id: &str, to: &str, error: Option<&str>) -> Res<Value> {
        let mut job = state.jobs.remove(state.at(id)?);
        let before = py::text(&job["state"]);
        set(&mut job, json!({"state": to, "error": error, "finished_at": h.clock()}));
        state.history.push(job.clone());
        if let Some(planner) = self.planner.as_ref().filter(|_| !is_dry(&job))
            && let Err(e) = planner.finished(&job, &before)
        {
            log(&format!("plate state after {id}: {e}"));
        }
        Ok(job)
    }

    fn finish_and_save(&self, state: &mut State, h: &dyn Host, id: &str, to: &str, error: Option<&str>) -> Res<Value> {
        let job = self.finish(state, h, id, to, error)?;
        self.save(state, h)?;
        Ok(job)
    }

    #[cfg(debug_assertions)]
    pub fn test_finish(&self, h: &dyn Host, id: &str, to: &str, error: Option<&str>) -> Res<Value> {
        self.finish(&mut self.state.get(), h, id, to, error)
    }

    fn insert(&self, h: &dyn Host, job: Value) -> Res<Value> {
        let mut state = self.state.get();
        state.jobs.push(job.clone());
        self.save(&mut state, h)?;
        Ok(job)
    }

    // -- jobs --
    pub fn add(&self, h: &dyn Host, new: NewJob, owner: Owner) -> Res<Value> {
        if !new.source_model.is_null() && !new.source_model.as_str().is_some_and(is_model_name) {
            return Err(Fail::bad("source_model must be the name of a .stl, .3mf, .obj, .step or .stp file"));
        }
        let file = new.file.as_str().filter(|f| is_share_name(f));
        let file = file.ok_or_else(|| Fail::bad("file must be a .gcode.3mf name in the share"))?;
        self.check_target(&new.target, &new.model)?;
        let options = with_options(defaults(), &new.options)?;
        let name = checked_name(&new.name, file.strip_suffix(SUFFIX).unwrap_or(file))?;
        let review = if py::truthy(Some(&new.review)) { Some(checked_review(&new.review)?) } else { None };
        let mut filaments = Vec::new();
        for f in new.filaments.as_array().into_iter().flatten() {
            if !py::truthy(f.get("type")) {
                return Err(Fail::bad("each filament needs a type"));
            }
            filaments.push(json!({"type": py::text(&f["type"]), "colour": py::first(f, &["colour"], json!(""))}));
        }
        let mut job = json!({
            "id": token_hex(6), "kind": "print", "name": name, "file": file, "source": if py::truthy(Some(&new.source)) { new.source } else { json!(file) },
            "target": new.target, "model": if new.target == "any" { new.model } else { json!("") },
            "filaments": filaments, "options": options, "error": null,
            "state": if owner.pending || review.is_some() { "pending_approval" } else { "queued" },
            "owner_user_id": owner.user_id, "owner_name": owner.name, "created_at": h.clock(),
        });
        if let Some(review) = review {
            job["review"] = review;
        }
        if !new.source_model.is_null() && new.source_model != "" {
            job["source_model"] = new.source_model; // the key "source" is taken: the shown name of the sliced file
        }
        self.insert(h, job)
    }

    /// A job that dries one AMS unit; it is queued, approved and started like a print job.
    pub fn add_dry(&self, h: &dyn Host, target: &str, dry: &Value, name: &Value, owner: Owner) -> Res<Value> {
        if self.registry.find(target).is_none() {
            return Err(Fail::bad("unknown printer"));
        }
        let ams_id = dry["ams_id"].as_i64().filter(|n| (0..=3).contains(n) || (128..=135).contains(n));
        let ams_id = ams_id.ok_or_else(|| Fail::bad("ams_id must be 0 to 3, or 128 to 135 for an AMS HT"))?;
        // The dryers of AMS 2 Pro take 45 to 65 and those of AMS HT 45 to 85; the bridge checks the exact unit.
        for (label, low, high) in [("temp", 45, 85), ("hours", 1, 72)] {
            if !dry[label].as_i64().is_some_and(|v| (low..=high).contains(&v)) {
                return Err(Fail::bad(format!("{label} must be a whole number from {low} to {high}")));
            }
        }
        let filament = dry["filament"].as_str().filter(|f| f.chars().count() <= 40);
        let filament = filament.ok_or_else(|| Fail::bad("filament must be text of at most 40 characters"))?;
        let unit = if ams_id < 128 { format!("AMS {}", ams_id + 1) } else { "AMS HT".into() };
        let label = if filament.is_empty() { format!("Dry {unit}") } else { format!("Dry {unit} ({filament})") };
        self.insert(
            h,
            json!({
                "id": token_hex(6), "kind": "dry", "name": checked_name(name, &label)?, "file": "", "source": label,
                "target": target, "model": "", "filaments": [], "options": {}, "error": null,
                "dry": {"ams_id": ams_id, "temp": dry["temp"], "hours": dry["hours"], "filament": filament},
                "state": if owner.pending { "pending_approval" } else { "queued" },
                "owner_user_id": owner.user_id, "owner_name": owner.name, "created_at": h.clock(),
            }),
        )
    }

    fn check_target(&self, target: &Value, model: &Value) -> Res<()> {
        if target == "any" {
            return if str_or(model, "").trim().is_empty() { Err(Fail::bad("model is required for target any")) } else { Ok(()) };
        }
        let known = target.as_str().is_some_and(|t| self.registry.find(t).is_some());
        if known { Ok(()) } else { Err(Fail::bad("unknown printer")) }
    }

    /// `position` is 0-based among the waiting jobs, or among the owner's when `owner` is given. The jobs are permuted
    /// within the slots they already hold, so nobody else moves. `scope` (a serial) narrows the pool to that printer.
    pub fn reorder(&self, h: &dyn Host, id: &str, position: i64, owner: Option<&str>, scope: Option<&str>) -> Res<Value> {
        let mut state = self.state.get();
        state.waiting(id, "be reordered")?;
        let in_pool = |j: &Value| is_waiting(j) && owner.is_none_or(|o| j["owner_user_id"] == o) && scope.is_none_or(|s| of_target(j, s));
        let slots: Vec<usize> = (0..state.jobs.len()).filter(|i| in_pool(&state.jobs[*i])).collect();
        let mut pool: Vec<Value> = slots.iter().map(|i| state.jobs[*i].clone()).collect();
        let at = pool.iter().position(|j| j["id"] == id).ok_or_else(|| Fail::conflict("job is not in this reorder scope"))?;
        let job = pool.remove(at);
        pool.insert(position.clamp(0, pool.len() as i64) as usize, job.clone());
        for (slot, job) in slots.into_iter().zip(pool) {
            state.jobs[slot] = job;
        }
        self.save(&mut state, h)?;
        Ok(job)
    }

    /// An empty `model` keeps the job's model.
    pub fn move_to(&self, h: &dyn Host, id: &str, target: &Value, model: &Value) -> Res<Value> {
        let mut state = self.state.get();
        let job = state.waiting(id, "be moved")?;
        if is_dry(job) {
            return Err(Fail::bad("a drying job belongs to one printer"));
        }
        let model = if py::truthy(Some(model)) { model.clone() } else { job["model"].clone() };
        self.check_target(target, &model)?;
        set(job, json!({"target": target, "model": if target == "any" { model } else { json!("") }}));
        let job = job.clone();
        self.save(&mut state, h)?;
        Ok(job)
    }

    /// Change the name or print options of a job that has not started.
    pub fn edit(&self, h: &dyn Host, id: &str, name: &Value, options: &Value) -> Res<Value> {
        let mut state = self.state.get();
        let job = state.waiting(id, "be edited")?;
        if is_dry(job) {
            return Err(Fail::bad("a drying job has no name or options to edit"));
        }
        if name.is_null() && options.is_null() {
            return Err(Fail::bad("send a name or options"));
        }
        let name = checked_name(name, &py::text(&job["name"]))?;
        if !options.is_null() && !options.is_object() {
            return Err(Fail::bad("options must be an object"));
        }
        let options = with_options(job["options"].as_object().cloned().unwrap_or_default(), options)?;
        set(job, json!({"name": name, "options": options}));
        let job = job.clone();
        self.save(&mut state, h)?;
        Ok(job)
    }

    /// Turn auto-start on or off for a waiting job; on also clears a hold from an earlier try.
    pub fn set_auto_start(&self, h: &dyn Host, id: &str, on: &Value) -> Res<Value> {
        let on = on.as_bool().ok_or_else(|| Fail::bad("on must be true or false"))?;
        let mut state = self.state.get();
        let job = state.waiting(id, "start by themselves")?;
        set(job, if on { json!({"auto_start": on, "auto_hold": null, "auto_recheck_at": null}) } else { json!({"auto_start": on}) });
        let job = job.clone();
        self.save(&mut state, h)?;
        Ok(job)
    }

    /// Auto-start stopped for this job; `check` is the plate check that stopped it. `recheck_at`: when auto-start looks at
    /// the plate again by itself; None waits for a person.
    pub fn hold_auto_start(&self, h: &dyn Host, id: &str, why: &str, check: Option<Value>, recheck_at: Option<f64>) -> Res<Value> {
        let mut fields = json!({"auto_hold": why, "auto_recheck_at": recheck_at});
        if let Some(check) = check {
            fields["plate_check"] = check;
        }
        self.update(h, id, fields)?.ok_or_else(|| Fail::missing("no such queued job"))
    }

    /// The variant files of a review job that are not going to print: all of them, or all but `keep`.
    fn drop_variants(&self, h: &dyn Host, job: &Value, keep: &Value) {
        for v in job["review"]["variants"].as_array().into_iter().flatten().filter(|v| &v["id"] != keep) {
            h.drop_file(&py::text(&v["file"]));
        }
    }

    /// `force` (the access layer allows it to admins only) removes a printing job the printer never reports as ended.
    pub fn cancel(&self, h: &dyn Host, id: &str, force: bool) -> Res<Value> {
        let mut state = self.state.get();
        let job = state.find(id)?.clone();
        match job["state"].as_str().unwrap_or("") {
            "drying" => Err(Fail::conflict("this job is drying; stop it first")),
            "printing" if force => self.finish_and_save(&mut state, h, id, "failed", Some("removed by admin")),
            "sending" => {
                // The upload cannot be cut off here; `start` ends the job when the send returns.
                let at = state.at(id)?;
                state.jobs[at]["cancel_requested"] = json!(true);
                self.save(&mut state, h)?;
                Ok(state.jobs[at].clone())
            }
            "starting" | "printing" => self.stop(&mut state, h, &job),
            _ if !is_waiting(&job) => Err(Fail::conflict("this job has ended")),
            _ => {
                if job["review"]["variant"].is_null() {
                    self.drop_variants(h, &job, &Value::Null); // nothing was chosen: no variant file will ever print
                }
                self.finish_and_save(&mut state, h, id, "cancelled", None)
            }
        }
    }

    /// Stop the print on the printer, then end the job; if the bridge cannot stop it, the job stays.
    fn stop(&self, state: &mut State, h: &dyn Host, job: &Value) -> Res<Value> {
        h.stop_print(&py::text(&job["printer"])).map_err(|e| Fail::conflict(format!("could not stop the print on the printer: {e}")))?;
        self.finish_and_save(state, h, &py::text(&job["id"]), "cancelled", Some("stopped on the printer"))
    }

    pub fn retry(&self, h: &dyn Host, id: &str) -> Res<Value> {
        let mut state = self.state.get();
        let at = state.history.iter().position(|j| j["id"] == id).ok_or_else(|| Fail::missing("no such finished job"))?;
        if state.history[at]["state"] != "failed" && state.history[at]["state"] != "cancelled" {
            return Err(Fail::conflict("only failed or cancelled jobs can be retried"));
        }
        if !h.has_file(&state.history[at]) {
            return Err(Fail::conflict("the file of this job is gone (a cancelled job's file is removed); add the file again"));
        }
        let mut job = state.history.remove(at);
        unset(&mut job, &["finished_at", "started_at", "placement"]);
        set(&mut job, json!({"state": "queued", "error": null, "printer": null}));
        state.jobs.push(job.clone());
        self.save(&mut state, h)?;
        Ok(job)
    }

    fn pending(&self, state: &State, id: &str) -> Res<Value> {
        let job = state.find(id)?;
        if job["state"] == "pending_approval" { Ok(job.clone()) } else { Err(Fail::conflict("job is not waiting for approval")) }
    }

    /// A review job takes the chosen variant (the default when none is named): its file becomes the job's file.
    pub fn approve(&self, h: &dyn Host, id: &str, variant: Option<&str>, by: &str) -> Res<Value> {
        let mut state = self.state.get();
        let mut job = self.pending(&state, id)?;
        if py::truthy(job.get("review")) {
            let variants = job["review"]["variants"].as_array().cloned().unwrap_or_default();
            let wanted = variant.filter(|v| !v.is_empty()).map_or(job["review"]["default"].clone(), |v| json!(v));
            let chosen = variants.iter().find(|v| v["id"] == wanted).ok_or_else(|| {
                let ids: Vec<String> = variants.iter().map(|v| py::text(&v["id"])).collect();
                Fail::bad(format!("variant must be one of: {}", ids.join(", ")))
            })?;
            job["file"] = chosen["file"].clone();
            // When the file is unreadable, the job keeps waiting on its old file.
            h.adopt(&mut job).map_err(|e| Fail::conflict(format!("cannot read {}: {e}", py::text(&chosen["file"]))))?;
            job["review"]["variant"] = wanted.clone();
            job["review"]["decision"] = json!({"state": "approved", "variant": wanted, "note": "", "by": by, "at": h.clock()});
            self.drop_variants(h, &job, &wanted);
        } else if variant.is_some() {
            return Err(Fail::bad("this job has no variants"));
        }
        job["state"] = json!("queued");
        let at = state.at(id)?;
        state.jobs[at] = job.clone();
        self.save(&mut state, h)?;
        Ok(job)
    }

    /// For a review job this is a request for changes: its decision keeps the note, and the comments stay readable in the history.
    pub fn reject(&self, h: &dyn Host, id: &str, note: &Value, by: &str) -> Res<Value> {
        let note = if note.is_null() { String::new() } else { checked_text(note, "note", NOTE_MAX, true)?.trim().to_string() };
        let mut state = self.state.get();
        let job = self.pending(&state, id)?;
        let review = py::truthy(job.get("review"));
        if review {
            self.drop_variants(h, &job, &Value::Null);
            let at = state.at(id)?;
            state.jobs[at]["review"]["decision"] =
                json!({"state": "changes_requested", "variant": null, "note": note, "by": by, "at": h.clock()});
        }
        let what = if review { "changes requested" } else { "rejected" };
        let why = if note.is_empty() { what.into() } else { format!("{what}: {note}") };
        self.finish_and_save(&mut state, h, id, "cancelled", Some(&why))
    }

    fn review<'a>(&self, state: &'a mut State, id: &str) -> Res<&'a mut Value> {
        let at = state.at(id)?;
        let job = &mut state.jobs[at];
        if !py::truthy(job.get("review")) {
            return Err(Fail::conflict("this job has no review"));
        }
        if job["state"] != "pending_approval" {
            return Err(Fail::conflict("comments are open only while the job is waiting for approval"));
        }
        Ok(&mut job["review"])
    }

    pub fn add_comment(&self, h: &dyn Host, id: &str, fields: &Value, author: &str, user_id: &str) -> Res<Value> {
        let mut state = self.state.get();
        let review = self.review(&mut state, id)?;
        let fields = checked_comment(fields)?;
        if !review["variants"].as_array().into_iter().flatten().any(|v| v["id"] == fields["variant"]) {
            return Err(Fail::bad("variant must be one of this job's variants"));
        }
        let mut comment = json!({
            "id": token_hex(4), "at": h.clock() as i64, "author": if author.is_empty() { "Someone" } else { author },
            "user_id": if user_id.is_empty() { None } else { Some(user_id) },
        });
        set(&mut comment, fields.into());
        review["comments"].as_array_mut().into_iter().for_each(|c| c.push(comment.clone()));
        self.save(&mut state, h)?;
        Ok(comment)
    }

    pub fn delete_comment(&self, h: &dyn Host, id: &str, comment_id: &str) -> Res<Value> {
        let mut state = self.state.get();
        let review = self.review(&mut state, id)?;
        let comments = review["comments"].as_array_mut();
        let found = comments.and_then(|c| c.iter().position(|x| x["id"] == comment_id).map(|at| c.remove(at)));
        found.ok_or_else(|| Fail::missing("no such comment"))?;
        self.save(&mut state, h)?;
        Ok(json!({"removed": comment_id}))
    }

    /// Send a waiting job to the end of the queue.
    pub fn skip(&self, h: &dyn Host, id: &str) -> Res<Value> {
        let mut state = self.state.get();
        state.waiting(id, "be skipped")?;
        let at = state.at(id)?;
        let job = state.jobs.remove(at);
        state.jobs.push(job.clone());
        self.save(&mut state, h)?;
        Ok(job)
    }

    // -- matching --
    fn fits(h: &dyn Host, job: &Value, serial: &str, printer: &Value) -> bool {
        job["target"] == serial
            || (job["target"] == "any"
                && py::text(&job["model"]).to_lowercase() == py::text(&printer["model"]).to_lowercase()
                && colours_fit(&job["filaments"], &h.trays(serial)))
    }

    /// Why a waiting job cannot start yet: an open request for a nozzle or spool change.
    fn blocked(h: &dyn Host, job: &Value, waiting: &HashSet<String>, fresh: bool) -> Option<String> {
        let requests = h.requests(&py::text(&job["id"]), waiting, fresh);
        let waits: Vec<String> = requests.iter().map(|r| py::text(&r["wait"])).collect();
        if waits.is_empty() { None } else { Some(format!("This job is waiting for {}.", waits.join(" and "))) }
    }

    pub fn blocked_now(&self, h: &dyn Host, job: &Value, fresh: bool) -> Option<String> {
        let waiting = self.state.get().waiting_ids();
        Self::blocked(h, job, &waiting, fresh)
    }

    fn next_in(&self, state: &State, h: &dyn Host, serial: &str, fresh: bool) -> Option<Value> {
        let printer = self.registry.find(serial)?;
        let waiting = state.waiting_ids();
        // pending_approval is skipped here: only an admin's approval makes a job startable.
        let ready = |j: &&Value| {
            j["state"] == "queued"
                && Self::fits(h, j, serial, &printer)
                && h.job_allowed(j, serial)
                && Self::blocked(h, j, &waiting, fresh).is_none()
        };
        state.jobs.iter().find(ready).cloned()
    }

    pub fn next_for(&self, h: &dyn Host, serial: &str, fresh: bool) -> Option<Value> {
        self.next_in(&self.state.get(), h, serial, fresh)
    }

    pub fn busy(&self, serial: &str) -> Option<Value> {
        self.state.get().busy(serial).cloned()
    }

    // -- start --
    /// A person starts a job (a print after confirming the plate is clear, a drying after confirming the start), or auto-start
    /// does after its plate check. The lock covers the choice and the reservation only; the send itself runs without it.
    pub fn start(&self, h: &dyn Host, serial: &str, how: &Start) -> Res<Value> {
        let unknown = || Fail::missing("unknown printer");
        let printer = self.registry.find(serial).ok_or_else(unknown)?;
        let status = h.start_state(&entity(&printer, "print_status")).ok_or_else(|| {
            let text = format!("the status of the printer is older than {START_STATUS_AGE} s or unknown; try again in a moment");
            Fail::conflict(text)
        })?;
        if !how.looked && !py::truthy(Some(&how.plate)) && printer["plate_manual"] != true {
            self.detect(h, serial, how.job_id, &status)?;
        }
        let printer = self.registry.find(serial).ok_or_else(unknown)?;
        let job = self.reserve(h, serial, &printer, &status, how)?;
        let id = py::text(&job["id"]);
        let sent = if is_dry(&job) { self.send_dry(h, serial, &job) } else { self.send(h, &printer, serial, &job) };
        let sent = match sent {
            Ok(sent) => sent,
            Err(e) => {
                self.unreserve(h, &id, &e.text)?; // a bad request: nothing was sent
                return Err(e);
            }
        };
        let mut state = self.state.get();
        if py::truthy(state.find(&id)?.get("cancel_requested")) {
            let refused = sent.as_ref().is_err_and(|e| !e.unsure);
            return self.cancel_sent(&mut state, h, &id, refused);
        }
        match sent {
            Ok(()) => {
                let at = state.at(&id)?;
                let next = if is_dry(&job) { "drying" } else { "starting" };
                set(&mut state.jobs[at], json!({"state": next, "error": null, "started_at": h.clock()}));
                self.save(&mut state, h)?;
                Ok(state.jobs[at].clone())
            }
            Err(e) if e.unsure => {
                // The file may be on the printer, and a second send could print twice.
                self.finish_and_save(&mut state, h, &id, "failed", Some(SEND_LOST))?;
                Err(Fail::conflict(SEND_LOST))
            }
            Err(e) => {
                drop(state);
                self.unreserve(h, &id, &e.text)?; // it stays first in the queue
                Err(Fail::conflict(e.text))
            }
        }
    }

    /// Choose the job, check it against the printer and mark it as sending.
    fn reserve(&self, h: &dyn Host, serial: &str, printer: &Value, status: &str, how: &Start) -> Res<Value> {
        let mut state = self.state.get();
        if state.busy(serial).is_some() {
            return Err(Fail::conflict("this printer already has a job starting, printing or drying"));
        }
        if !STARTABLE.contains(&status) {
            return Err(Fail::conflict(format!("printer is not ready (status: {status})")));
        }
        let waiting = state.waiting_ids();
        let job = if let Some(id) = how.job_id.filter(|id| !id.is_empty()) {
            // An explicit pick by an admin skips the queue order and the owner's grant check.
            let job = state.find(id)?;
            if job["state"] != "queued" || !Self::fits(h, job, serial, printer) {
                return Err(Fail::conflict("that job is not queued or does not fit this printer"));
            }
            job.clone()
        } else {
            self.next_in(&state, h, serial, true).ok_or_else(|| {
                // Say why when the only fitting jobs wait for a change.
                let fitting = state.jobs.iter().filter(|j| j["state"] == "queued" && Self::fits(h, j, serial, printer));
                let why = fitting.filter_map(|j| Self::blocked(h, j, &waiting, true)).next();
                Fail::conflict(why.unwrap_or("no queued job fits this printer".into()))
            })?
        };
        if let Some(why) = Self::blocked(h, &job, &waiting, true) {
            return Err(Fail::conflict(why));
        }
        let dry = is_dry(&job);
        if dry && !how.confirmed {
            return Err(Fail::conflict("confirm the start of the drying"));
        }
        if !dry {
            Self::check_nozzle(h, &job, serial)?;
            self.check_plate(h, &job, serial, &how.plate)?;
            if !how.plate_clear {
                return Err(Fail::conflict("confirm that the plate is clear"));
            }
        }
        let at = state.at(&py::text(&job["id"]))?;
        if let Some(planner) = self.planner.as_ref().filter(|_| !dry) {
            // Frozen here, because the plate state changes with this job.
            let placement = planner.start_plan(serial, &job, &PlatePlan::behind(&job, &state.jobs, serial))?;
            state.jobs[at]["placement"] = placement;
        }
        set(&mut state.jobs[at], json!({"state": "sending", "printer": serial, "started_at": h.clock()}));
        state.seen_change.insert(serial.into(), false);
        self.save(&mut state, h)?;
        Ok(state.jobs[at].clone())
    }

    /// Ask the camera for the build plate before a print starts. An answer that is not sure keeps the stored plate; with
    /// none stored the start is refused.
    fn detect(&self, h: &dyn Host, serial: &str, job_id: Option<&str>, status: &str) -> Res<()> {
        let want = {
            let state = self.state.get();
            if state.busy(serial).is_some() || !STARTABLE.contains(&status) {
                return Ok(()); // the start refuses with its own reason; no minute of camera work for that
            }
            let job = match job_id.filter(|id| !id.is_empty()) {
                Some(id) => Some(state.find(id)?.clone()),
                None => self.next_in(&state, h, serial, true),
            };
            let Some(job) = job.filter(|j| j["state"] == "queued" && !is_dry(j)) else { return Ok(()) };
            h.bed(&job)
        };
        // A camera or model error must not stop a print that the printer can still check.
        let (sure, reason) = match h.detect_plate(serial) {
            None => return Ok(()),
            Some(Ok(check)) => (
                check["plate_confidence"] == "high" && py::truthy(check.get("plate_type")),
                py::text(&py::first(&check, &["plate_reason", "reason"], json!("None"))),
            ),
            Some(Err(e)) => (false, e),
        };
        let have = self.registry.find(serial).map(|p| str_or(&p["plate_type"], "")).unwrap_or_default();
        let shown = if have.is_empty() { "no plate" } else { &have };
        let result = if sure { format!("sure of the {have}") } else { format!("not sure ({reason}), keeping {shown}") };
        log(&format!("{serial}: plate detection before the start: {result}"));
        if want.is_some() && have.is_empty() {
            return Err(Fail::conflict(format!("The camera could not tell the build plate ({reason}). Choose the plate to override.")));
        }
        Ok(())
    }

    /// A cancel came while the file was sent. A file that may have reached the printer gets a stop.
    fn cancel_sent(&self, state: &mut State, h: &dyn Host, id: &str, refused: bool) -> Res<Value> {
        let at = state.at(id)?;
        unset(&mut state.jobs[at], &["cancel_requested"]);
        if refused {
            self.finish_and_save(state, h, id, "cancelled", Some("cancelled during the upload"))?;
        } else {
            set(&mut state.jobs[at], json!({"state": "starting", "error": null, "started_at": h.clock()}));
            let job = state.jobs[at].clone();
            if let Err(e) = self.stop(state, h, &job) {
                // The job stays starting, so a person sees why and can cancel again.
                state.jobs[at]["error"] = json!(e.text);
                self.save(state, h)?;
                return Err(e);
            }
        }
        Err(Fail::conflict("the job was cancelled while the file was sent"))
    }

    fn unreserve(&self, h: &dyn Host, id: &str, error: &str) -> Res<()> {
        let mut state = self.state.get();
        let at = state.at(id)?;
        set(&mut state.jobs[at], json!({"state": "queued", "error": error}));
        unset(&mut state.jobs[at], &["printer", "started_at", "placement"]);
        self.save(&mut state, h)
    }

    fn check_plate(&self, h: &dyn Host, job: &Value, serial: &str, plate: &Value) -> Res<()> {
        if py::truthy(Some(plate)) {
            self.registry.set_plate(serial, plate, true)?;
        }
        let Some(want) = h.bed(job) else { return Ok(()) };
        let have = self.registry.find(serial).map(|p| str_or(&p["plate_type"], "")).unwrap_or_default();
        if have.is_empty() {
            return Err(Fail::conflict(format!("Set the build plate of this printer first: this job is sliced for the {want}.")));
        }
        if want != have {
            return Err(Fail::conflict(format!("This job is sliced for the {want}; the printer has the {have}.")));
        }
        Ok(())
    }

    fn check_nozzle(h: &dyn Host, job: &Value, serial: &str) -> Res<()> {
        let need = str_or(&job["nozzle"], "");
        let Some(have) = h.nozzle(serial).filter(|n| !n.is_empty() && !need.is_empty()) else { return Ok(()) };
        if need.parse::<f64>().ok() != have.parse::<f64>().ok() {
            return Err(Fail::conflict(format!("This job needs a {need} mm nozzle; the printer has {have} mm.")));
        }
        Ok(())
    }

    fn send_dry(&self, h: &dyn Host, serial: &str, job: &Value) -> Res<Result<(), SendFail>> {
        match h.dry_start(serial, &job["dry"]) {
            Err(e) if e.status == 400 => Err(e), // the bridge refused the values: a bad request, not a busy printer
            Err(e) => Ok(Err(SendFail { text: e.text, unsure: false })),
            Ok(()) => Ok(Ok(())),
        }
    }

    /// Stop the AMS and end the job; if the bridge cannot stop it, the job stays so nobody starts a print on a hot AMS.
    pub fn stop_dry(&self, h: &dyn Host, id: &str) -> Res<Value> {
        let mut state = self.state.get();
        let job = state.find(id)?.clone();
        if !is_dry(&job) || job["state"] != "drying" {
            return Err(Fail::conflict("this job is not drying"));
        }
        h.dry_stop(&py::text(&job["printer"]), &job["dry"]["ams_id"]).map_err(Fail::conflict)?;
        self.finish_and_save(&mut state, h, id, "cancelled", Some("stopped"))
    }

    /// The outer error is a bad request, the inner one a failed send. Paused entities come back either way.
    fn send(&self, h: &dyn Host, printer: &Value, serial: &str, job: &Value) -> Res<Result<(), SendFail>> {
        // The shifted copy is written without the lock: a rewrite takes seconds.
        let shifted = match &self.planner {
            Some(planner) => planner.shifted_file(job)?,
            None => None,
        };
        let entities = printer["pause_entities"].as_array().into_iter().flatten().filter_map(Value::as_str);
        let paused: Vec<&str> = entities.filter(|e| h.state(e).as_deref() == Some("on")).collect();
        let switch = |entity: &str, service: &str| h.call_service("homeassistant", service, &json!({"entity_id": entity}));
        let refused = paused.iter().find_map(|e| switch(e, "turn_off").err());
        let mut sent = match refused {
            Some(text) => Err(SendFail { text, unsure: false }),
            None => h.send_print(Self::print_data(serial, job, shifted)),
        };
        let mut stuck = Vec::new();
        for e in paused {
            if let Err(why) = switch(e, "turn_on") {
                log(&format!("could not switch {e} on again: {why}"));
                stuck.push(e);
            }
        }
        // After a sent file the job runs on; only a refusal gets the hint.
        if let (Err(fail), false) = (&mut sent, stuck.is_empty()) {
            fail.text += &format!(" (still off: {})", stuck.join(", "));
        }
        Ok(sent)
    }

    fn print_data(serial: &str, job: &Value, shifted: Option<String>) -> Value {
        let o = &job["options"];
        // force: the bridge status can be hours old; the fresh sensor was checked before.
        let mut data = json!({
            "serial": serial, "file": shifted.map_or(job["file"].clone(), Value::from), "timelapse": o["timelapse"],
            "bed_leveling": o["bed_leveling"], "use_ams": o["use_ams"], "force": true,
        });
        // Advanced options go along only when they differ from the default, as old jobs and callers expect.
        for (k, default) in defaults() {
            if data.get(&k).is_none() && k != "quiet" && o.get(&k).is_some_and(|v| *v != default) {
                data[&k] = o[&k].clone();
            }
        }
        data
    }

    // -- progress --
    /// Feed stage changes from state events so a short changing_filament is not missed.
    pub fn observe(&self, serial: &str, stage: &str) {
        let mut state = self.state.get();
        if stage == "changing_filament" && state.busy(serial).is_some_and(|j| j["state"] == "sending" || j["state"] == "starting") {
            state.seen_change.insert(serial.into(), true);
        }
    }

    /// Read Home Assistant and the bridge first, then apply under the lock: a slow answer must not block the queue.
    pub fn tick(&self, h: &dyn Host, serial: &str) -> Res<Option<Value>> {
        let Some(seen) = self.busy(serial) else { return Ok(None) };
        if seen["state"] == "sending" {
            return Ok(Some(seen));
        }
        let Some(printer) = self.registry.find(serial) else { return Err(Fail::missing("unknown printer")) };
        let read = |sensor: &str| h.state(&entity(&printer, sensor));
        let drying = seen["state"] == "drying";
        let (mut dry, mut status, mut stage, mut tray, mut progress) = (None, None, None, None, None);
        if drying {
            dry = h.dry_state(serial, &seen["dry"]["ams_id"]);
        } else {
            (status, stage, tray) = (read("print_status"), read("current_stage"), read("active_tray"));
            if seen["state"] == "starting" && tray_ok(tray.as_deref()) && stage.as_deref() == Some("printing") {
                progress = read("print_progress");
            }
        }
        let mut state = self.state.get();
        let Some(job) = state.busy(serial).cloned() else { return Ok(None) };
        if job["id"] != seen["id"] || job["state"] != seen["state"] {
            return Ok(Some(job)); // it changed while we read
        }
        let id = py::text(&job["id"]);
        let age = h.clock() - job["started_at"].as_f64().unwrap_or(0.0);
        let end = match job["state"].as_str() {
            Some("drying") => {
                let over = match &dry {
                    None => age > seconds(&job) + DRY_SLACK,
                    Some(d) => age > DRY_GRACE && !py::truthy(d.get("active")),
                };
                over.then_some(("done", None))
            }
            Some("starting") => {
                if stage.as_deref() == Some("changing_filament") {
                    state.seen_change.insert(serial.into(), true);
                }
                let changed = state.seen_change.get(serial).copied().unwrap_or(false);
                let moving = || stage.as_deref() == Some("printing") && progress.and_then(|p| p.trim().parse().ok()).unwrap_or(0.0) > 0.0;
                // "running" alone proves nothing: a print once ran an hour with stage idle and no tray.
                if tray_ok(tray.as_deref()) && (changed || moving()) {
                    let at = state.at(&id)?;
                    state.jobs[at]["state"] = json!("printing");
                    self.save(&mut state, h)?;
                    None
                } else if age > self.start_timeout {
                    let shown = |v: &Option<String>| v.clone().unwrap_or("None".into());
                    let what = format!("status {}, stage {}, tray {}", shown(&status), shown(&stage), shown(&tray));
                    Some(("failed", Some(format!("did not start within {} s ({what})", self.start_timeout))))
                } else {
                    None
                }
            }
            _ => match status.as_deref() {
                Some("finish") => Some(("done", None)),
                Some("failed") => Some(("failed", Some("printer reported a failed print".into()))),
                Some("idle") => Some(("failed", Some("printer went idle before finishing".into()))),
                _ => None,
            },
        };
        let job = match end {
            Some((to, error)) => self.finish_and_save(&mut state, h, &id, to, error.as_deref())?,
            None => state.find(&id)?.clone(),
        };
        drop(state);
        let quiet = job["state"] == "printing"
            && stage.as_deref() == Some("printing")
            && job["options"]["quiet"] == true
            && !py::truthy(job.get("quiet_sent"))
            && job["quiet_tries"].as_i64().unwrap_or(0) < QUIET_TRIES;
        if quiet { self.send_quiet(h, &id, serial) } else { Ok(Some(job)) }
    }

    /// Without the lock: the bridge call is slow. The start G-code resets the speed level, so only a running print gets it.
    fn send_quiet(&self, h: &dyn Host, id: &str, serial: &str) -> Res<Option<Value>> {
        let result = h.set_speed(serial, "silent");
        let mut state = self.state.get();
        let Ok(at) = state.at(id) else { return Ok(None) };
        let job = &mut state.jobs[at];
        if let Err(e) = result {
            let tries = job["quiet_tries"].as_i64().unwrap_or(0) + 1;
            job["quiet_tries"] = json!(tries);
            log(&format!("quiet mode: could not set the silent speed on {serial}: {e}"));
            if tries >= QUIET_TRIES {
                log(&format!("quiet mode: giving up on job {id} after {QUIET_TRIES} tries; it prints at the normal speed"));
            }
        } else {
            job["quiet_sent"] = json!(true);
        }
        let job = job.clone();
        self.save(&mut state, h)?;
        Ok(Some(job))
    }

    /// {job id: unix time} for the queued jobs of each printer: one after another from the end of the current job.
    /// A job of unknown length ends the estimate for the jobs behind it; jobs for any printer get none.
    pub fn expected_starts(&self, h: &dyn Host) -> HashMap<String, f64> {
        let serials: Vec<String> = self.registry.all().iter().map(|p| py::text(&p["serial"])).collect();
        let ends: Vec<Option<f64>> = serials.iter().map(|s| h.busy_until(s)).collect();
        let (state, now) = (self.state.get(), h.clock());
        let mut out = HashMap::new();
        for (serial, end) in serials.iter().zip(ends) {
            let mut at = now.max(end.unwrap_or(now));
            if let Some(busy) = state.busy(serial)
                && let Some(started) = busy["started_at"].as_f64()
            {
                at = at.max(started + seconds(busy));
            }
            for job in state.jobs.iter().filter(|j| j["state"] == "queued" && j["target"] == serial.as_str()) {
                out.insert(py::text(&job["id"]), at);
                if seconds(job) == 0.0 {
                    break;
                }
                at += seconds(job);
            }
        }
        out
    }

    pub fn snapshot(&self, h: &dyn Host) -> Value {
        let (starts, printers) = (self.expected_starts(h), self.registry.all());
        let (jobs, history, waiting) = {
            let state = self.state.get();
            (state.jobs.clone(), state.history.iter().rev().take(HISTORY).cloned().collect::<Vec<_>>(), state.waiting_ids())
        };
        // Without the lock: planning measures files and searches free spots.
        let placed = self.planner.as_ref().map(|p| p.placements(&jobs, &printers)).unwrap_or_default();
        // The blocked state travels with the job, so the view needs no second request.
        let shown = |mut job: Value| {
            if is_waiting(&job) {
                let id = py::text(&job["id"]);
                let more = json!({"requests": h.requests(&id, &waiting, false), "expected_start": starts.get(&id), "bed": h.bed(&job)});
                set(&mut job, more);
                if let Some(placement) = placed.get(&id) {
                    job["placement"] = placement.clone();
                }
            }
            job
        };
        let jobs: Vec<Value> = jobs.into_iter().map(shown).collect();
        let mut out = json!({"jobs": jobs, "history": history, "printers": printers});
        if let Some(planner) = &self.planner {
            out["plates"] =
                printers.iter().map(|p| py::text(&p["serial"])).map(|s| (s.clone(), planner.plate(&s))).collect::<Map<_, _>>().into();
        }
        out
    }
}
