//! Last camera frame of each print: one still a minute while a printer prints, and one more when the print ends. A history
//! item shows the newest frame taken during its print or just after its end.
use super::app::App;
use super::history;
use super::plate_plan::PRINTING;
use super::store::{log, wall, write_json};
use crate::py::text;
use crate::sync::Locked;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// Seconds between stills; the bridge's open stream makes a still cheap.
const EVERY: f64 = 60.0;
/// A print seen again after this long (a restart) gets no end frame: the plate may be cleared by now.
const GAP: f64 = 600.0;
/// The cloud's end time and the end frame differ by a tick and the fetch.
const SLACK: f64 = 120.0;
/// Prints with a frame kept on disk.
const KEEP: usize = 300;
/// The bridge can lose a printer's status while it prints; its last view still counts this long.
const STALE: f64 = 1800.0;

pub struct Frames {
    dir: PathBuf,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// [{serial, task, first, last, file, final}], oldest first.
    index: Vec<Value>,
    busy: HashSet<String>,
    tried: HashMap<String, f64>,
}

impl State {
    fn open(&mut self, serial: &str) -> Option<&mut Value> {
        self.index.iter_mut().rev().find(|e| e["serial"] == serial && e["final"] == false)
    }
}

fn at(entry: &Value) -> f64 {
    entry["last"].as_f64().unwrap_or(0.0)
}

impl Frames {
    pub fn new(data: &Path) -> Self {
        let dir = data.join("frames");
        let saved = std::fs::read(dir.join("index.json")).ok().and_then(|d| serde_json::from_slice(&d).ok());
        Frames { dir, state: Mutex::new(State { index: saved.unwrap_or_default(), ..Default::default() }) }
    }

    pub fn path(&self, entry: &Value) -> PathBuf {
        self.dir.join(text(&entry["file"]))
    }

    fn save(&self, state: &State) -> io::Result<()> {
        std::fs::create_dir_all(&self.dir)?;
        write_json(&self.dir.join("index.json"), &json!(state.index))
    }

    pub fn tick(&'static self, app: &'static App) {
        for p in app.registry.all() {
            let serial = text(&p["serial"]);
            let (view, age) = app.status_entry(&serial, 2.0);
            let Some(view) = view.filter(|v| v["status"].is_string() && age <= STALE) else { continue };
            let printing = view["status"].as_str().is_some_and(|s| PRINTING.contains(&s));
            let (now, task) = (wall(), &view["task_name"]);
            let (open, due) = {
                let mut state = self.state.get();
                let other = |e: &Value| printing && task.is_string() && e["task"].is_string() && &e["task"] != task;
                let missed = state.open(&serial).filter(|e| now - at(e) > GAP || other(e)).map(|e| e["final"] = json!(true));
                if missed.is_some() {
                    _ = self.save(&state); // the end was missed; its last still stays
                }
                (state.open(&serial).is_some(), now - state.tried.get(&serial).unwrap_or(&f64::MIN) >= EVERY)
            };
            if (printing && due) || (!printing && open) {
                self.grab(app, serial, if printing { task.clone() } else { Value::Null }, !printing);
            }
        }
    }

    fn grab(&'static self, app: &'static App, serial: String, task: Value, last: bool) {
        {
            let mut state = self.state.get();
            if !state.busy.insert(serial.clone()) {
                return;
            }
            state.tried.insert(serial.clone(), wall());
        }
        super::store::background(move || {
            let jpeg = app.camera_still(&serial, false);
            let mut state = self.state.get();
            if let Err(e) = jpeg.as_ref().map_err(|e| e.text.clone()).and(Ok::<_, String>(())) {
                log(&format!("frames: {serial}: {e}")); // the last still stays
            }
            if let Err(e) = self.keep(&mut state, &serial, &task, last, jpeg.ok()) {
                log(&format!("frames: {serial}: {e}"));
            }
            state.busy.remove(&serial);
        });
    }

    fn keep(&self, state: &mut State, serial: &str, task: &Value, last: bool, jpeg: Option<Vec<u8>>) -> io::Result<()> {
        let now = wall();
        if state.open(serial).is_none() {
            if last || jpeg.is_none() {
                return Ok(());
            }
            let file = format!("{serial}-{}.jpg", (now * 1000.0) as i64);
            state.index.push(json!({"serial": serial, "task": task, "first": now, "last": now, "file": file, "final": false}));
        }
        let Some(entry) = state.open(serial) else { return Ok(()) };
        if let Some(jpeg) = jpeg {
            std::fs::create_dir_all(&self.dir)?;
            let path = self.dir.join(text(&entry["file"]));
            let part = path.with_extension("jpg.tmp");
            std::fs::write(&part, jpeg)?;
            std::fs::rename(part, path)?;
            entry["last"] = json!(now);
            if task.is_string() {
                entry["task"] = task.clone();
            }
        }
        entry["final"] = json!(last);
        let extra = state.index.len().saturating_sub(KEEP);
        for old in state.index.drain(..extra) {
            _ = std::fs::remove_file(self.path(&old));
        }
        self.save(state)
    }

    /// The newest frame taken from `start` to SLACK after `end` (none: it still runs). One of a print with one of `names`
    /// wins: a next print can start within the slack.
    pub fn find(&self, serial: &str, start: Option<f64>, end: Option<f64>, names: &HashSet<String>) -> Option<Value> {
        let low = start.or(end)?;
        let high = end.unwrap_or_else(wall) + SLACK;
        let state = self.state.get();
        let hits: Vec<&Value> = state.index.iter().filter(|e| e["serial"] == serial && (low..=high).contains(&at(e))).collect();
        let named: Vec<&Value> = hits.iter().copied().filter(|e| !history::names(&[&e["task"]]).is_disjoint(names)).collect();
        // The first of equally new frames, as the list is in time order.
        let hits = if named.is_empty() { hits } else { named };
        hits.into_iter().rev().max_by(|a, b| at(a).total_cmp(&at(b))).cloned()
    }
}
