//! Auto-start: the first queued job of a printer starts by itself when it has auto_start on and the printer is free.
//!
//! It waits while a condition is unmet and says why on the job (auto_wait). Before a print it takes a fresh camera frame and
//! asks a vision model (a Home Assistant AI task) if the plate is empty and which build plate it is. Any answer but "empty"
//! holds the job (auto_hold), asks the admins once and checks the plate again every 5 minutes.
use super::app::App;
use super::fail::{Fail, Res};
use super::filament;
use super::plate_plan::PlatePlan;
use super::queue::{STARTABLE, Start, colours_fit, is_dry};
use super::registry::entity;
use super::store::{log, wall};
use crate::py::{self, str_or, text, truthy};
use crate::sync::{Locked, sleep};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::{LazyLock, Mutex};

/// Plate check frames kept per printer.
const IMAGE_KEEP: usize = 20;
/// Seconds between tray reads per printer; a read moves the AMS.
const REREAD_EVERY: f64 = 600.0;
/// Seconds between plate checks while the plate is taken or the model is not sure.
const RECHECK_EVERY: f64 = 300.0;

static VISION: LazyLock<Value> = LazyLock::new(|| serde_json::from_str(include_str!("vision.json")).expect("vision.json is valid"));

fn note(message: &str) {
    log(&format!("auto-start: {message}"));
}

/// The build plate of a print option.
pub fn bed_name(option: &str) -> Option<&'static str> {
    Some(match option {
        "cool_plate" => "Cool Plate",
        "eng_plate" => "Engineering Plate",
        "hot_plate" => "High Temp Plate",
        "textured_plate" => "Textured PEI Plate",
        "supertack_plate" => "Supertack Plate",
        _ => return None,
    })
}

/// The build plate of the model's answer.
fn seen_plate(answer: &Value) -> Option<&'static str> {
    bed_name(match answer.as_str()? {
        "textured_pei" => "textured_plate",
        "high_temp" => "hot_plate",
        "cool_plate" => "cool_plate",
        "engineering" => "eng_plate",
        "supertack" => "supertack_plate",
        _ => return None,
    })
}

#[derive(Default)]
pub struct AutoStart {
    /// Serials with a check under way; a check takes up to two minutes.
    running: Mutex<HashSet<String>>,
    reread_at: Mutex<HashMap<String, f64>>,
}

/// The first job of a printer when it may start by itself now.
fn candidate(app: &App, serial: &str) -> Option<Value> {
    if app.queue().busy(serial).is_some() {
        return None;
    }
    let job = app.queue().next_for(app, serial, false).filter(|j| truthy(j.get("auto_start")))?;
    let due = job["auto_recheck_at"].as_f64().is_some_and(|at| wall() >= at);
    Some(job).filter(|j| due || !truthy(j.get("auto_hold")))
}

impl AutoStart {
    /// Start a check thread for each printer whose first job may start by itself.
    pub fn tick(&'static self, app: &'static App) {
        for p in app.registry.all() {
            let serial = text(&p["serial"]);
            if self.running.get().contains(&serial) {
                continue;
            }
            let Some(job) = candidate(app, &serial) else { continue };
            self.running.get().insert(serial.clone());
            super::store::background(move || {
                let attempt = || self.attempt(app, &serial, &text(&job["id"]));
                match std::panic::catch_unwind(std::panic::AssertUnwindSafe(attempt)) {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => note(&format!("{serial}: {e}")),
                    Err(_) => note(&format!("{serial}: the check failed")),
                }
                self.running.get().remove(&serial);
            });
        }
    }

    #[cfg(debug_assertions)]
    pub fn is_idle(&self) -> bool {
        self.running.get().is_empty()
    }

    pub fn attempt(&self, app: &App, serial: &str, id: &str) -> Res<()> {
        let q = app.queue();
        let Some(job) = q.jobs().into_iter().find(|j| j["id"] == id && j["state"] == "queued") else { return Ok(()) };
        if !self.ready(app, serial, &job)? {
            return Ok(());
        }
        let mut check = Value::Null;
        if !is_dry(&job) {
            let ahead = PlatePlan::behind(&job, &q.jobs(), serial);
            let place = app.plates.preview(serial, &job, &ahead);
            let parts = place["leftovers"].as_array().filter(|_| place["status"] == "ready").cloned().unwrap_or_default();
            let bed = place["bed"].as_array().cloned().unwrap_or_default();
            check = plate_check(app, serial, &parts, &bed);
            apply_plate(app, serial, &check);
            if check["result"] != "empty" {
                let why = format!("Plate check: {}: {}", text(&check["result"]).replace('_', " "), text(&check["reason"]));
                hold(app, serial, &job, &why, check, Some(wall() + RECHECK_EVERY));
                return Ok(());
            }
            if parts.is_empty() || check["bare"] == true {
                // An empty plate is empty, whatever was planned.
                if app.plate_is_empty(serial, "the plate check found it empty").is_err() {
                    return Ok(());
                }
                if !parts.is_empty() && app.plates.preview(serial, &job, &ahead)["status"] == "clear_first" {
                    return Ok(());
                }
            }
            // The check takes up to two minutes; the printer may have changed meanwhile.
            if !self.ready(app, serial, &job)? {
                return Ok(());
            }
        }
        // `looked`: the check above is the one for this print.
        let how = Start { plate_clear: true, job_id: Some(id), confirmed: true, looked: true, ..Default::default() };
        if let Err(e) = q.start(app, serial, &how) {
            // A refusal must not repeat every tick, unless a person started or removed the job meanwhile.
            if q.jobs().iter().any(|j| j["id"] == id && j["state"] == "queued") {
                hold(app, serial, &job, &format!("Start failed: {e}"), check, None);
            }
            return Ok(());
        }
        let mut fields = json!({"auto_hold": null, "auto_recheck_at": null});
        if !check.is_null() {
            fields["plate_check"] = check.clone();
        }
        q.update(app, id, fields)?;
        note(&format!("{serial}: started {id} ({})", str_or(&check["reason"], "drying")));
        app.sync()
    }

    /// Says on the job why it waits; true when nothing holds it back.
    fn ready(&self, app: &App, serial: &str, job: &Value) -> Res<bool> {
        let why = json!(self.unmet(app, serial, job));
        let id = text(&job["id"]);
        let now = app.queue().jobs().into_iter().find(|j| j["id"] == id.as_str());
        if now.is_some_and(|j| j["auto_wait"] != why) {
            app.queue().update(app, &id, json!({"auto_wait": why}))?;
        }
        Ok(why.is_null())
    }

    /// Why the job cannot start now. These clear by themselves or by a person, so they only wait.
    fn unmet(&self, app: &App, serial: &str, job: &Value) -> Option<String> {
        use super::queue::Host;
        let printer = app.registry.find(serial)?;
        let status = app.start_state(&entity(&printer, "print_status"));
        if !status.as_deref().is_some_and(|s| STARTABLE.contains(&s)) {
            return Some(format!("the printer is not ready (status: {})", status.as_deref().unwrap_or("unknown")));
        }
        let Some(units) = app.drying(serial, 0.0) else { return Some("the AMS drying state is unknown".into()) };
        if units.as_array().into_iter().flatten().any(|u| truthy(u.get("active"))) {
            return Some("the AMS is drying".into());
        }
        if is_dry(job) {
            return None;
        }
        let mut need = job["filaments"].clone();
        if !truthy(Some(&need)) {
            // A file that says nothing does not block.
            need = filament::slice_usage(&app.share_path(&job["file"])).map_or(json!([]), |mut u| u["filaments"].take());
        }
        if truthy(Some(&need)) && !colours_fit(&need, &app.trays(serial)) {
            let read = if self.reread(app, serial) { " (re-reading the empty AMS slots)" } else { "" };
            return Some(format!("the loaded filament does not match the job{read}"));
        }
        let (need, have) = (str_or(&job["nozzle"], ""), app.nozzle(serial).unwrap_or_default());
        if !need.is_empty() && !have.is_empty() && need.parse::<f64>().ok() != have.parse::<f64>().ok() {
            return Some(format!("the job needs a {need} mm nozzle; the printer has {have} mm"));
        }
        if app.plates.waits_for_layout(serial, job) {
            return Some("Druckwerk is still measuring the job's footprint".into());
        }
        let plate = str_or(&printer["plate_type"], "");
        match app.bed(job) {
            Some(_) if plate.is_empty() => Some("the build plate of the printer is not set".into()),
            Some(want) if want != plate => Some(format!("the job is sliced for the {want}; the printer has the {plate}")),
            _ => None,
        }
    }

    /// Ask the AMS to read the slots that report no spool: after a drying they can stay empty until read again.
    fn reread(&self, app: &App, serial: &str) -> bool {
        let now = wall();
        if self.reread_at.get().get(serial).is_some_and(|at| now - at < REREAD_EVERY) {
            return false;
        }
        self.reread_at.get().insert(serial.into(), now);
        let status = app.status_now(serial);
        let mut asked = 0;
        for unit in status["ams"].as_array().into_iter().flatten().filter(|u| u["unit"].as_i64().is_some_and(|n| n < 8)) {
            for tray in unit["trays"].as_array().into_iter().flatten().filter(|t| !truthy(t.get("type")) && !t["slot"].is_null()) {
                asked += 1;
                let slot = json!({"ams_id": unit["unit"], "slot_id": tray["slot"]});
                if let Err(e) = app.command(&format!("/api/rfid/{serial}"), slot) {
                    note(&format!("{serial}: re-read AMS {} slot {}: {e}", unit["unit"], tray["slot"])); // the next check tries again
                }
            }
        }
        if asked > 0 {
            note(&format!("{serial}: re-read {asked} empty AMS slots"));
        }
        asked > 0
    }
}

fn hold(app: &App, serial: &str, job: &Value, why: &str, check: Value, recheck_at: Option<f64>) {
    let id = text(&job["id"]);
    note(&format!("{serial}: holding {id}: {why}"));
    let check = Some(check).filter(|c| !c.is_null());
    if let Err(e) = app.queue().hold_auto_start(app, &id, why, check, recheck_at) {
        note(&format!("hold {id}: {e}")); // the job may be gone; the notice still goes out
    }
    // A later check that finds the plate still taken does not notify again.
    if !truthy(job.get("auto_hold")) {
        app.emit("auto_start_held", serial, Some(job), json!({"reason": why, "recheck": recheck_at.is_some()}));
    }
    app.sync_logged();
}

// -- camera checks --
fn ai_task(app: &App) -> Res<Option<String>> {
    Ok(app.ha.states()?.keys().filter(|e| e.starts_with("ai_task.")).min().cloned())
}

/// A fresh camera frame in the media folder, as a media source id. The newest IMAGE_KEEP per prefix stay.
fn save_frame(app: &App, serial: &str, prefix: &str, at: f64) -> Res<String> {
    let jpeg = app.camera_still(serial, true)?;
    let (dir, start) = (app.media_dir(), format!("{prefix}-{serial}-"));
    let name = format!("{start}{}.jpg", at as i64);
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join(&name), jpeg)?;
    super::app::keep_newest(&dir, &start, ".jpg", IMAGE_KEEP);
    Ok(media_id(&name))
}

pub fn media_id(name: &str) -> String {
    format!("media-source://media_source/local/druckwerk/{name}")
}

fn ask(app: &App, entity: &str, task: &str, image: &str, instructions: String, structure: &Value) -> Res<Value> {
    let request = json!({"entity_id": entity, "task_name": task, "instructions": instructions, "structure": structure,
                         "attachments": [{"media_content_id": image, "media_content_type": "image/jpeg"}]});
    Ok(app.ha.call_service("ai_task", "generate_data", &request, true)?["service_response"]["data"].take())
}

fn reason(value: &Value) -> String {
    str_or(value, "no reason given").chars().take(300).collect()
}

/// {result: empty|not_empty|unsure|error, reason, at, image, plate_type, plate_confidence, plate_reason, bare}. `parts` (with
/// the bed outline) stay on the plate on purpose; "empty" then means that nothing else is there.
pub fn plate_check(app: &App, serial: &str, parts: &[Value], bed: &[Value]) -> Value {
    let at = wall();
    // A dark chamber gives "unsure"; the light is on during a print anyway. Without it the model still judges the frame.
    match app.command(&format!("/api/light/{serial}"), json!({"on": true})) {
        Ok(_) => sleep(app.set.light_settle),
        Err(e) => note(&format!("{serial}: light: {e}")),
    }
    look(app, serial, parts, bed, at).unwrap_or_else(|e| json!({"result": "error", "reason": e.text, "at": at, "image": null}))
}

fn look(app: &App, serial: &str, parts: &[Value], bed: &[Value], at: f64) -> Res<Value> {
    let image = save_frame(app, serial, "autostart", at)?;
    let Some(entity) = ai_task(app)? else {
        return Ok(json!({"result": "error", "reason": "Home Assistant has no AI task entity", "at": at, "image": image}));
    };
    let mut structure = VISION["structure"].clone();
    let mut prompt = text(&VISION["prompt"]);
    if !parts.is_empty() {
        structure["bare"] = VISION["bare"].clone();
        prompt += &leftover_prompt(parts, bed);
    }
    let data = ask(app, &entity, "Druckwerk plate check", &image, prompt, &structure)?;
    let one_of = |key: &str, known: &[&'static str], other: &'static str| known.iter().find(|k| data[key] == **k).copied().unwrap_or(other);
    Ok(json!({"result": one_of("plate", &["empty", "not_empty"], "unsure"), "reason": reason(&data["reason"]), "at": at, "image": image,
              "plate_type": seen_plate(&data["plate_type"]), "plate_confidence": one_of("plate_confidence", &["high", "medium"], "low"),
              "plate_reason": reason(&data["plate_reason"]), "bare": data["bare"] == "yes"}))
}

/// Store the detected plate when the model is sure (true then). A plate that a person set stays as it is.
pub fn apply_plate(app: &App, serial: &str, check: &Value) -> bool {
    let printer = app.registry.find(serial).unwrap_or_default();
    let plate = &check["plate_type"];
    if !truthy(Some(plate)) || check["plate_confidence"] != "high" || printer["plate_manual"] == true {
        return false;
    }
    if &printer["plate_type"] != plate {
        if let Err(e) = app.registry.set_plate(serial, plate, false) {
            note(&format!("{serial}: {e}"));
            return false;
        }
        note(&format!("{serial}: the camera shows the {} ({})", text(plate), text(&check["plate_reason"])));
    }
    true
}

/// The corner and size of a set of points: (x, y, width, depth).
fn extent<'a>(points: impl Iterator<Item = &'a Value>) -> (f64, f64, f64, f64) {
    let (mut low, mut high) = ((f64::MAX, f64::MAX), (f64::MIN, f64::MIN));
    for p in points {
        let (x, y) = (p[0].as_f64().unwrap_or(0.0), p[1].as_f64().unwrap_or(0.0));
        low = (low.0.min(x), low.1.min(y));
        high = (high.0.max(x), high.1.max(y));
    }
    (low.0, low.1, high.0 - low.0, high.1 - low.1)
}

/// A place on the plate in words, seen from the printer front: "at the back right", "in the middle".
fn place(cx: f64, cy: f64, w: f64, d: f64) -> String {
    let third = |at: f64, size: f64, names: [&'static str; 2]| {
        if at < size / 3.0 {
            names[0]
        } else if at > 2.0 * size / 3.0 {
            names[1]
        } else {
            ""
        }
    };
    let words: Vec<&str> =
        [third(cy, d, ["front", "back"]), third(cx, w, ["left", "right"])].into_iter().filter(|t| !t.is_empty()).collect();
    if words.is_empty() { "in the middle".into() } else { format!("at the {}", words.join(" ")) }
}

fn spot(bed: (f64, f64, f64, f64), part: (f64, f64, f64, f64), z: f64) -> String {
    let (cx, cy) = (part.0 + part.2 / 2.0 - bed.0, part.1 + part.3 / 2.0 - bed.1);
    format!(
        "{}, centre {} mm from the left edge and {} mm from the front edge, {} mm wide, {} mm deep, {} mm tall",
        place(cx, cy, bed.2, bed.3),
        cx as i64,
        cy as i64,
        part.2 as i64,
        part.3 as i64,
        z as i64
    )
}

/// The parts that stay on purpose, one entry per earlier print, as its objects stand close together.
fn leftover_prompt(parts: &[Value], bed: &[Value]) -> String {
    let bed = extent(bed.iter());
    let mut jobs: Vec<(&Value, Vec<&Value>)> = Vec::new();
    for part in parts {
        match jobs.iter_mut().find(|j| j.0 == &part["job_id"]) {
            Some(job) => job.1.push(part),
            None => jobs.push((&part["job_id"], vec![part])),
        }
    }
    let line = |(k, (_, group)): (usize, &(&Value, Vec<&Value>))| {
        let hull = extent(group.iter().flat_map(|p| p["hull"].as_array().into_iter().flatten()));
        let z = group.iter().filter_map(|p| p["z"].as_f64()).fold(0.0, f64::max);
        format!("{}. {}: {}", k + 1, text(&group[0]["name"]), spot(bed, hull, z))
    };
    let lines: Vec<String> = jobs.iter().enumerate().map(line).collect();
    format!(
        " Parts of earlier prints stay on the plate on purpose; do not count them as objects. The plate is {} mm wide (x) and {} mm \
         deep (y); x = 0 is the left edge and y = 0 the front edge, seen from the printer front. The parts: {}. Answer empty when \
         nothing else of print size is on the plate. Set bare to yes only when the plate is completely free, these parts included.",
        bed.2 as i64,
        bed.3 as i64,
        lines.join("; ")
    )
}

/// {ids, reason, image}: the objects (id, name, box [x0, y0, x1, y1] in bed mm, z) that a camera frame shows failing.
pub fn failed_objects(app: &App, serial: &str, objects: &[Value], bed: &[Value]) -> Res<Value> {
    let image = save_frame(app, serial, "skipcheck", wall())?;
    let entity = ai_task(app)?.ok_or_else(|| Fail::new(502, "Home Assistant has no AI task entity"))?;
    let bed = extent(bed.iter());
    let line = |o: &Value| {
        let n = |i: usize| o["box"][i].as_f64().unwrap_or(0.0);
        let part = (n(0), n(1), n(2) - n(0), n(3) - n(1));
        format!("{}: {}, {}", o["id"], text(&o["name"]), spot(bed, part, o["z"].as_f64().unwrap_or(0.0)))
    };
    let lines: Vec<String> = objects.iter().map(line).collect();
    let prompt = text(&VISION["failed_prompt"]).replace("{w}", &(bed.2 as i64).to_string()).replace("{d}", &(bed.3 as i64).to_string());
    let prompt = prompt.replace("{objects}", &lines.join("; "));
    let data = ask(app, &entity, "Druckwerk failed objects", &image, prompt, &VISION["failed_structure"])?;
    let named = str_or(&data["failed"], "");
    let named: HashSet<i64> = named.split(|c: char| !c.is_ascii_digit()).filter_map(|t| t.parse().ok()).collect();
    let mut ids: Vec<i64> = objects.iter().filter_map(|o| py::int(&o["id"])).filter(|id| named.contains(id)).collect();
    ids.sort_unstable();
    ids.dedup();
    Ok(json!({"ids": ids, "reason": reason(&data["reason"]), "image": image}))
}
