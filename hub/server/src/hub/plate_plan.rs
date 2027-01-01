//! Plans where each queued print sits on its printer's plate, so a job can print beside parts of earlier jobs.
//!
//! Per printer it keeps what is on the plate (empty, parts, unknown) and, per queued file, its measured layout. `plan` walks
//! the queue in order: a job that fits beside the parts gets a shift, one that does not needs the plate cleared first.
//! The result is computed on demand, so any queue change re-plans by itself.
use super::fail::{Fail, Res};
use super::plate_layout::{self, DEFAULT_CLEARANCE, Layout, Part, Point, shifted};
use super::queue::{is_dry, is_waiting};
use super::store::{log, read_json, write_json};
use crate::py::{self, str_or};
use crate::sync::Locked;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::UNIX_EPOCH;

const MEASURING: &str = "Druckwerk is still measuring the job's footprint; try again in a moment";
const SUFFIX: &str = ".gcode.3mf";
/// Layouts kept on disk.
const LAYOUT_KEEP: usize = 60;
/// Printer status values of a print under way.
pub const PRINTING: [&str; 3] = ["running", "pause", "prepare"];

#[derive(Clone)]
pub enum Measured {
    Ready(Arc<Layout>),
    Measuring,
    /// The file cannot be measured.
    Failed,
}

struct Task {
    file: String,
    sig: String,
    path: PathBuf,
    saved: PathBuf,
}

#[derive(Default)]
struct Layouts {
    /// File name -> (signature, layout); no layout: the file cannot be measured.
    known: HashMap<String, (String, Option<Arc<Layout>>)>,
    pending: HashSet<String>,
}

/// What the planner asks of the app.
pub struct Rules {
    pub clock: Box<dyn Fn() -> f64 + Send + Sync>,
    /// True while a file must stay on disk: the printer's last sent file feeds the cover picture.
    pub keep: Box<dyn Fn(&Path) -> bool + Send + Sync>,
    /// True when the printer may print beside old parts; if not, every job wants an empty plate.
    pub beside: Box<dyn Fn(&str) -> bool + Send + Sync>,
}

pub struct PlatePlan {
    share: PathBuf,
    path: PathBuf,
    cache_dir: PathBuf,
    rules: Rules,
    plates: Mutex<Map<String, Value>>,
    layouts: Arc<Mutex<Layouts>>,
    todo: Mutex<Sender<Task>>,
    /// Serial -> (what the plan was made from, plan).
    memo: Mutex<HashMap<String, (String, HashMap<String, Value>)>>,
}

impl PlatePlan {
    pub fn new(data_dir: &Path, share: &Path, rules: Rules) -> io::Result<Self> {
        let (path, cache_dir) = (data_dir.join("plates_state.json"), data_dir.join("layouts"));
        std::fs::create_dir_all(&cache_dir)?;
        let plates = read_json(&path, json!({}))?.as_object().cloned().unwrap_or_default();
        let (layouts, (todo, tasks)) = (Arc::<Mutex<Layouts>>::default(), channel());
        let (shared, dir) = (layouts.clone(), cache_dir.clone());
        std::thread::Builder::new().name("druckwerk-layout".into()).spawn(move || measure_all(&tasks, &shared, &dir))?;
        Ok(PlatePlan {
            share: share.into(),
            path,
            cache_dir,
            rules,
            plates: Mutex::new(plates),
            layouts,
            todo: Mutex::new(todo),
            memo: Mutex::default(),
        })
    }

    // -- plate state --
    pub fn plate(&self, serial: &str) -> Value {
        let unknown = || json!({"state": "unknown", "parts": [], "since": 0, "why": "nothing is known about this plate yet"});
        self.plates.get().get(serial).cloned().unwrap_or_else(unknown)
    }

    /// `state` is empty, parts or unknown.
    pub fn set_state(&self, serial: &str, state: &str, why: &str, parts: Vec<Value>) -> Res<Value> {
        let parts = if state == "parts" { parts } else { Vec::new() };
        let entry = json!({"state": state, "parts": parts, "since": (self.rules.clock)(), "why": why});
        let mut plates = self.plates.get();
        plates.insert(serial.into(), entry.clone());
        write_json(&self.path, &Value::Object(plates.clone()))?;
        Ok(entry)
    }

    /// From now on each new file stays "measuring".
    #[cfg(debug_assertions)]
    pub fn test_stop_measuring(&self) {
        *self.todo.get() = channel().0;
    }

    // -- layouts --
    /// The first call for a file queues the measuring.
    pub fn layout_of(&self, file: &str) -> Measured {
        let path = self.share.join(base_name(file));
        let Ok(meta) = path.metadata() else { return Measured::Failed };
        let changed = meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_millis());
        let sig = format!("{}|{}|{changed}", base_name(file), meta.len());
        let found = |layout: &Option<Arc<Layout>>| layout.clone().map_or(Measured::Failed, Measured::Ready);
        let mut layouts = self.layouts.get();
        if let Some((known, layout)) = layouts.known.get(file)
            && *known == sig
        {
            return found(layout);
        }
        let saved = self.cache_dir.join(format!("{:x}.json", Sha256::digest(&sig)));
        if let Ok(data) = read_json(&saved, Value::Null)
            && data["sig"] == sig.as_str()
        {
            let layout = Layout::read(&data["layout"]).map(Arc::new);
            layouts.known.insert(file.into(), (sig, layout.clone()));
            return found(&layout);
        }
        if layouts.pending.insert(sig.clone()) {
            _ = self.todo.get().send(Task { file: file.into(), sig, path, saved });
        }
        Measured::Measuring
    }

    // -- planning --
    /// {job id: placement} for the queued print jobs of one printer, in queue order. `busy` is the print job that runs on the
    /// plate (its objects are on it when it ends). A job that needs approval is shown against the parts so far but adds
    /// none: it cannot start yet.
    fn plan(&self, plate: &Value, busy: Option<&Value>, jobs: &[Value], beside: bool) -> HashMap<String, Value> {
        let list = |v: &Value| v.as_array().cloned().unwrap_or_default();
        let mut parts = if plate["state"] == "parts" { list(&plate["parts"]) } else { Vec::new() };
        let mut blind = plate["state"] == "unknown"; // parts of unknown shape may be on the plate
        if let Some(busy) = busy {
            let objects = &busy["placement"]["objects"];
            blind = blind || objects.is_null();
            parts.extend(list(objects));
        }
        let (mut out, mut measuring) = (HashMap::new(), false);
        let jobs: Vec<&Value> = jobs.iter().filter(|j| !is_dry(j)).collect();
        for (i, job) in jobs.iter().enumerate() {
            let id = py::text(&job["id"]);
            let counts = job["state"] != "pending_approval";
            // A corner spot that leaves room is worth a shifted file only when a job follows; a lone job prints as sliced.
            let later = beside && jobs[i + 1..].iter().any(|j| j["state"] != "pending_approval");
            let layout = match self.layout_of(&py::text(&job["file"])) {
                Measured::Ready(layout) if !measuring => layout,
                Measured::Failed if !measuring => {
                    // Nothing is known about its shape: it only prints on an empty plate, and leaves parts of unknown shape.
                    let status = if parts.is_empty() && !blind { "ready" } else { "clear_first" };
                    let mut entry = placement(status, (0.0, 0.0), &[], None);
                    entry["objects"] = Value::Null;
                    out.insert(id, entry);
                    if counts {
                        (parts, blind) = (Vec::new(), true);
                    }
                    continue;
                }
                _ => {
                    measuring = measuring || counts;
                    out.insert(id, placement("measuring", (0.0, 0.0), &[], None));
                    continue;
                }
            };
            let shapes: Vec<Part> = parts.iter().map(Part::read).collect();
            let fits = if blind || (!parts.is_empty() && !beside) { None } else { layout.place(&shapes, later) };
            let (status, here, by) = match fits {
                Some(by) => ("ready", parts.clone(), by),
                None => ("clear_first", Vec::new(), layout.place(&[], later).unwrap_or((0.0, 0.0))),
            };
            let objects: Vec<Value> = layout
                .objects
                .iter()
                .map(|o| json!({"job_id": job["id"], "name": job["name"], "hull": outline(&o.hull, by), "z": o.z}))
                .collect();
            let mut entry = placement(status, by, &here, Some(&layout));
            entry["objects"] = json!(objects);
            out.insert(id, entry);
            if counts {
                (parts, blind) = ([here, objects].concat(), false);
            }
        }
        out
    }

    /// `plan` for one printer, reused while nothing it reads has changed.
    fn plan_serial(&self, serial: &str, jobs: &[Value], busy: Option<&Value>) -> HashMap<String, Value> {
        let (plate, beside) = (self.plate(serial), (self.rules.beside)(serial));
        let state = |j: &Value| match self.layout_of(&py::text(&j["file"])) {
            Measured::Ready(_) => "ready",
            Measured::Measuring => "measuring",
            Measured::Failed => "failed",
        };
        let prints = jobs.iter().filter(|j| !is_dry(j));
        let seen: Vec<Value> = prints.map(|j| json!([j["id"], j["file"], j["state"], j["name"], state(j)])).collect();
        let busy_part = busy.map(|b| json!([b["id"], b["placement"]]));
        let key = json!([beside, plate, busy_part, seen]).to_string();
        if let Some((known, plan)) = self.memo.get().get(serial)
            && *known == key
        {
            return plan.clone();
        }
        let plan = self.plan(&plate, busy, jobs, beside);
        self.memo.get().insert(serial.into(), (key, plan.clone()));
        plan
    }

    /// {job id: placement} for every waiting print job of a queue; the objects stay internal.
    pub fn placements(&self, jobs: &[Value], printers: &[Value]) -> HashMap<String, Value> {
        let mut out = HashMap::new();
        for p in printers {
            let serial = py::text(&p["serial"]);
            let runs = |j: &&Value| ["sending", "starting", "printing"].iter().any(|s| j["state"] == *s);
            let busy = jobs.iter().find(|j| runs(j) && j["printer"] == serial.as_str() && !is_dry(j));
            let mine: Vec<Value> = jobs.iter().filter(|j| is_waiting(j) && j["target"] == serial.as_str()).cloned().collect();
            if !mine.is_empty() {
                out.extend(self.plan_serial(&serial, &mine, busy));
            }
        }
        for j in jobs.iter().filter(|j| is_waiting(j) && j["target"] == "any" && !is_dry(j)) {
            // Which printer takes an "any" job is not known yet: it is ready on an empty plate, at the sliced position.
            let model = str_or(&j["model"], "").to_lowercase();
            let same = printers.iter().filter(|p| py::text(&p["model"]).to_lowercase() == model);
            let empty = same.into_iter().any(|p| self.plate(&py::text(&p["serial"]))["state"] == "empty");
            let ready = if empty { "ready" } else { "clear_first" };
            let entry = match self.layout_of(&py::text(&j["file"])) {
                Measured::Measuring => placement("measuring", (0.0, 0.0), &[], None),
                Measured::Failed => placement(ready, (0.0, 0.0), &[], None),
                Measured::Ready(layout) => placement(ready, (0.0, 0.0), &[], Some(&layout)),
            };
            out.insert(py::text(&j["id"]), entry);
        }
        out.values_mut().filter_map(Value::as_object_mut).for_each(|p| _ = p.shift_remove("objects"));
        out
    }

    /// The placement the job would get now, without clearing anything. `following`: the printer's waiting jobs behind it;
    /// they decide whether a corner spot is worth taking.
    pub fn preview(&self, serial: &str, job: &Value, following: &[Value]) -> Value {
        let jobs = [std::slice::from_ref(job), following].concat();
        let mut plan = self.plan(&self.plate(serial), None, &jobs, (self.rules.beside)(serial));
        plan.remove(&py::text(&job["id"])).unwrap_or(Value::Null)
    }

    // -- start --
    /// The placement a job is sent with. A job that needs the plate cleared gets it cleared here: the person (or the plate
    /// check) said it is clear. While the layout is unknown a job may start only on a plate without parts.
    pub fn start_plan(&self, serial: &str, job: &Value, following: &[Value]) -> Res<Value> {
        let plate = self.plate(serial);
        let mut entry = self.preview(serial, job, following);
        if entry["status"] == "measuring" {
            if plate["state"] == "parts" && (self.rules.beside)(serial) {
                return Err(Fail::conflict(MEASURING));
            }
            entry = placement("ready", (0.0, 0.0), &[], None);
            entry["objects"] = Value::Null;
        }
        if entry["status"] == "clear_first" {
            if plate["state"] != "empty" {
                let why = format!("the plate was cleared before {}", py::text(&job["name"]));
                self.set_state(serial, "empty", &why, Vec::new())?;
            }
            entry["status"] = json!("ready");
        }
        Ok(entry)
    }

    /// True when `start_plan` would refuse: parts are on the plate and the job's footprint is not measured yet.
    pub fn waits_for_layout(&self, serial: &str, job: &Value) -> bool {
        self.plate(serial)["state"] == "parts"
            && (self.rules.beside)(serial)
            && matches!(self.layout_of(&py::text(&job["file"])), Measured::Measuring)
    }

    /// The waiting print jobs of one printer after `job` in queue order.
    pub fn behind(job: &Value, jobs: &[Value], serial: &str) -> Vec<Value> {
        let rest = jobs.iter().skip_while(|j| j["id"] != job["id"]).skip(1);
        rest.filter(|j| is_waiting(j) && j["target"] == serial && !is_dry(j)).cloned().collect()
    }

    /// Write the shifted copy of a job's file into the share and return its name, or None when none is needed. `verify` reads
    /// the result again, so a flaw in the rewrite stops the start.
    pub fn shifted_file(&self, job: &Value) -> Res<Option<String>> {
        let p = &job["placement"];
        let by: Point = (p["dx"].as_f64().unwrap_or(0.0), p["dy"].as_f64().unwrap_or(0.0));
        let leftovers: Vec<Part> = p["leftovers"].as_array().into_iter().flatten().map(Part::read).collect();
        if by == (0.0, 0.0) && leftovers.is_empty() {
            return Ok(None);
        }
        let (file, shown) = (py::text(&job["file"]), py::text(&job["name"]));
        let name = shifted_name(job);
        let to = self.share.join(&name);
        let clearance = p["clearance"].as_f64().unwrap_or(DEFAULT_CLEARANCE);
        let problems = plate_layout::rewrite_3mf(&self.share.join(base_name(&file)), &to, by, &leftovers)
            .and_then(|()| Ok(plate_layout::verify(&plate_layout::gcode_of(&to)?, &leftovers, clearance)));
        let why = match problems {
            Ok(problems) if problems.is_empty() => return Ok(Some(name)),
            Ok(problems) => {
                let shortened: Vec<String> = problems.into_iter().take(3).collect();
                format!("Druckwerk cannot print {shown} beside the parts on the plate: {}", shortened.join("; "))
            }
            Err(e) => format!("Druckwerk could not shift {shown}: {e}"),
        };
        self.remove(&to);
        Err(Fail::conflict(why))
    }

    fn remove(&self, path: &Path) {
        if !(self.rules.keep)(path) {
            _ = std::fs::remove_file(path);
        }
    }

    // -- after a job --
    /// A print job left the queue: drop its shifted copy and say what is on the plate now.
    pub fn finished(&self, job: &Value, before: &str) -> Res<()> {
        if py::truthy(job.get("file")) {
            self.remove(&self.share.join(shifted_name(job)));
        }
        let (serial, name) = (str_or(&job["printer"], ""), py::text(&job["name"]));
        if serial.is_empty() {
            return Ok(());
        }
        if job["state"] == "done" {
            let plate = self.plate(&serial);
            if plate["state"] == "unknown" {
                return Ok(());
            }
            match job["placement"]["objects"].as_array() {
                None => self.set_state(&serial, "unknown", &format!("the footprint of {name} was not measured"), Vec::new())?,
                Some(objects) if objects.is_empty() => return Ok(()),
                Some(objects) => {
                    let parts = plate["parts"].as_array().into_iter().flatten().chain(objects).cloned().collect();
                    self.set_state(&serial, "parts", &format!("{name} finished"), parts)?
                }
            };
        } else if ["sending", "starting", "printing"].contains(&before) {
            self.set_state(&serial, "unknown", &format!("the print of {name} stopped; parts may be left"), Vec::new())?;
        }
        Ok(())
    }

    /// Remove shifted copies of jobs that are not under way (a restart can leave one).
    pub fn sweep(&self, active_ids: &[String]) {
        for entry in std::fs::read_dir(&self.share).into_iter().flatten().flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let active = active_ids.iter().any(|id| name.contains(&format!(".dw-{id}{SUFFIX}")));
            if name.contains(".dw-") && name.ends_with(SUFFIX) && !active {
                self.remove(&entry.path());
            }
        }
    }
}

fn base_name(file: &str) -> &str {
    file.rsplit('/').next().unwrap_or(file)
}

fn shifted_name(job: &Value) -> String {
    let file = py::text(&job["file"]);
    let file = base_name(&file);
    format!("{}.dw-{}{SUFFIX}", file.strip_suffix(SUFFIX).unwrap_or(file), py::text(&job["id"]))
}

fn outline(hull: &[Point], by: Point) -> Vec<[f64; 2]> {
    let round = |v: f64| format!("{v:.3}").parse().unwrap_or(v);
    shifted(hull, by).into_iter().map(|p| [round(p.0), round(p.1)]).collect()
}

fn placement(status: &str, by: Point, leftovers: &[Value], layout: Option<&Layout>) -> Value {
    json!({
        "status": status, "dx": by.0, "dy": by.1, "leftovers": leftovers,
        "clearance": layout.map_or(DEFAULT_CLEARANCE, |l| l.clearance),
        "bed": layout.map(|l| l.bed.iter().map(|p| [p.0, p.1]).collect::<Vec<_>>()).unwrap_or_default(),
    })
}

/// One thread for all files: a parse takes seconds on a small board and holds a big G-code text.
fn measure_all(tasks: &Receiver<Task>, layouts: &Mutex<Layouts>, cache_dir: &Path) {
    for task in tasks {
        let layout = match plate_layout::gcode_of(&task.path) {
            Ok(text) => Some(plate_layout::parse(&text)).filter(|l| !l.objects.is_empty() && !l.body.is_empty()),
            Err(e) => {
                log(&format!("plate layout of {}: {e}", task.file)); // it is planned as a full plate
                None
            }
        };
        let data = json!({"sig": task.sig, "layout": layout.as_ref().map(Layout::to_json)});
        let mut layouts = layouts.get();
        layouts.pending.remove(&task.sig);
        layouts.known.insert(task.file, (task.sig, layout.map(Arc::new)));
        if write_json(&task.saved, &data).is_ok() {
            prune(cache_dir);
        }
    }
}

fn prune(cache_dir: &Path) {
    let files = std::fs::read_dir(cache_dir).into_iter().flatten().flatten();
    let json = files.filter(|e| e.path().extension().is_some_and(|x| x == "json"));
    let mut found: Vec<_> = json.filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path()))).collect();
    found.sort();
    for (_, path) in &found[..found.len().saturating_sub(LAYOUT_KEEP)] {
        _ = std::fs::remove_file(path);
    }
}
