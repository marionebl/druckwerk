//! The app: what the hub's parts share, the calls to the bridge and Home Assistant, events and the background tick.
use super::access::{Access, Caller, Grants, Role};
use super::autostart::AutoStart;
use super::fail::{Fail, Res};
use super::filament::{self, Prices, Requests};
use super::frames::Frames;
use super::ha::Ha;
use super::notify::Notifier;
use super::peers::Peers;
use super::plate_plan::{PRINTING, PlatePlan, Rules};
use super::queue::{Host, Queue, SendFail, is_busy, is_dry, is_waiting};
use super::registry::{Registry, entity};
use super::remotes::Remotes;
use super::sender::Sender;
use super::slicer::Slicer;
use super::store::{log, wall, write_json};
use super::watchdog::Watchdog;
use super::{gcode_guard, headless, inbox, integration, printer_state, progress, slice_settings};
use crate::client::{self, Answer};
use crate::externals::HA_VENDOR_DOMAIN;
use crate::http::quote;
use crate::py::{self, str_or, text, truthy};
use crate::sync::{Event, Locked};
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

/// Seconds the queue may still act on an old printer view; a start passes a shorter limit.
pub const STATUS_STALE_MAX: f64 = 600.0;
/// Seconds a printer view is shared by the ticker, watchdog, queue and page.
const STATUS_REUSE: f64 = 2.0;
/// Seconds between writes of a printer's last good view to the data dir.
const STATUS_CACHE_EVERY: f64 = 30.0;
/// Seconds a failed cached call is not tried again.
const FAIL_HOLD: f64 = 5.0;
/// Seconds the cloud flag must say offline, reading after reading, before the page does.
const CLOUD_OFFLINE_AFTER: f64 = 60.0;
/// A longer pause between two offline readings starts the count again.
const CLOUD_READING_GAP: f64 = 30.0;
/// Seconds an account's cloud filament library is reused.
const SPOOLS_TTL: f64 = 30.0;
/// Seconds a printer's cloud task list is reused.
const TASKS_TTL: f64 = 60.0;
const EVENTS: usize = 500;
/// Entity ids that the queue and the watchdog ask for; the bridge answers them, so they need not exist in Home Assistant.
const SENSORS: [&str; 4] = ["print_status", "current_stage", "print_progress", "active_tray"];

pub struct Settings {
    pub data: PathBuf,
    pub share: PathBuf,
    pub media: PathBuf,
    pub jobs: PathBuf,
    pub engine: PathBuf,
    pub ui: PathBuf,
    pub bridge_port: u16,
    /// The bridge that New print reads printers and trays from.
    pub sender: String,
    pub port: u16,
    pub supervisor: String,
    pub token: String,
    pub hostname: String,
    pub trusted_ips: Vec<String>,
    /// Seconds from the light to the camera frame.
    pub light_settle: f64,
    pub github: String,
    pub core: String,
    pub ws: String,
}

#[derive(Default)]
struct Slot {
    at: f64,
    value: Option<Arc<Value>>,
    failed: Option<(f64, Fail)>,
}

#[derive(Default)]
struct Views {
    /// Serial -> (time of the observation, view).
    last: HashMap<String, (f64, Arc<Value>)>,
    saved_at: HashMap<String, f64>,
    /// Serial -> (first, latest) reading time of an unbroken run of offline readings.
    offline: HashMap<String, (f64, f64)>,
}

#[derive(Default)]
pub struct Events {
    pub seq: i64,
    pub list: VecDeque<Value>,
}

#[derive(Default, PartialEq)]
struct Known {
    states: HashMap<String, String>,
    waiting: Vec<String>,
}

impl Known {
    fn of(state: &super::queue::State) -> Self {
        let all = state.jobs.iter().chain(&state.history);
        Known {
            states: all.map(|j| (text(&j["id"]), text(&j["state"]))).collect(),
            waiting: state.jobs.iter().filter(|j| is_waiting(j)).map(|j| text(&j["id"])).collect(),
        }
    }
}

pub struct App {
    pub set: Settings,
    pub ha: Ha,
    pub registry: Arc<Registry>,
    pub access: Access,
    pub prices: Prices,
    pub loads: Requests,
    pub nozzle_requests: Requests,
    pub peers: Peers,
    pub remotes: Remotes,
    pub plates: Arc<PlatePlan>,
    pub sender: Arc<Sender>,
    pub watchdog: Watchdog,
    pub notifier: Notifier,
    pub autostart: AutoStart,
    pub frames: Frames,
    pub slicer: Slicer,
    pub slices: headless::Slices,
    pub inbox: inbox::Inbox,
    pub previews: integration::Previews,
    pub feedback: Mutex<HashMap<String, Vec<f64>>>,
    pub cloud: super::prints::CloudFiles,
    pub events: Mutex<Events>,
    pub secret: String,
    queue: OnceLock<Queue>,
    cache: Mutex<HashMap<String, Arc<Mutex<Slot>>>>,
    views: Mutex<Views>,
    /// Account -> (time, spools).
    libraries: Mutex<HashMap<String, (f64, Arc<Value>)>>,
    known: Mutex<Known>,
    registered_at: Mutex<Option<f64>>,
    /// Share file -> (modified, plate it is sliced for).
    beds: Mutex<HashMap<PathBuf, (std::time::SystemTime, Option<String>)>>,
}

fn load_secret(data: &Path) -> std::io::Result<String> {
    let path = data.join("hub.json");
    if let Ok(raw) = std::fs::read(&path) {
        let saved: Value = serde_json::from_slice(&raw)?;
        return saved["secret"].as_str().map(String::from).ok_or_else(|| std::io::Error::other("hub.json has no secret"));
    }
    let secret = super::peers::new_secret();
    write_json(&path, &json!({"secret": secret}))?;
    Ok(secret)
}

fn slug(name: &str) -> String {
    let mut out = String::new();
    for c in name.to_lowercase().chars() {
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            out.push(c);
        } else if !out.ends_with('_') {
            out.push('_');
        }
    }
    out.trim_matches('_').to_string()
}

/// Model name of a printer in the bridge's list.
pub fn model_of(listed: &Value) -> String {
    text(&py::first(listed, &["dev_product_name", "dev_model_name"], json!("")))
}

/// Delete all but the newest `keep` files with this start and end; their names sort by time.
pub fn keep_newest(dir: &Path, start: &str, end: &str, keep: usize) {
    let names = std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.file_name().to_string_lossy().into_owned());
    let mut names: Vec<String> = names.filter(|n| n.starts_with(start) && n.ends_with(end)).collect();
    names.sort();
    names[..names.len().saturating_sub(keep)].iter().for_each(|n| remove(&dir.join(n)));
}

pub fn remove(path: &Path) {
    _ = std::fs::remove_file(path);
}

fn is_ha_admin(user: &Value) -> bool {
    truthy(user.get("is_owner")) || user["group_ids"].as_array().is_some_and(|g| g.iter().any(|g| g == "system-admin"))
}

fn is_active(user: &Value) -> bool {
    user.get("is_active").is_none_or(|a| truthy(Some(a)))
}

impl App {
    pub fn start(set: Settings) -> std::io::Result<&'static App> {
        std::fs::create_dir_all(set.data.join("plates"))?;
        let data = set.data.as_path();
        let registry = Arc::new(Registry::new(data)?);
        let grants = Grants::new(registry.clone(), data)?;
        let sender = Arc::new(Sender::new(data)?);
        let (sent, owned) = (sender.clone(), registry.clone());
        let rules = Rules {
            clock: Box::new(wall),
            keep: Box::new(move |path| sent.is_last_sent(path)),
            beside: Box::new(move |serial| owned.find(serial).is_some_and(|p| truthy(p.get("beside_parts")))),
        };
        let app = App {
            ha: Ha::new(&set.core, &set.ws, &set.token),
            access: Access { registry: registry.clone(), grants },
            prices: Prices::new(data)?,
            loads: Requests::new(data, "load_requests.json")?,
            nozzle_requests: Requests::new(data, "nozzle_requests.json")?,
            peers: Peers::new(data)?,
            remotes: Remotes::new(data, registry.clone(), &set.github)?,
            plates: Arc::new(PlatePlan::new(data, &set.share, rules)?),
            sender,
            watchdog: Watchdog::default(),
            notifier: Notifier::new(data)?,
            autostart: AutoStart::default(),
            frames: Frames::new(data),
            slicer: Slicer::new(&set.jobs, &set.engine)?,
            slices: Default::default(),
            inbox: inbox::Inbox::new(data)?,
            previews: Default::default(),
            feedback: Default::default(),
            cloud: Default::default(),
            // It starts at the boot time, so it keeps growing across restarts: pollers hold the last one they saw.
            events: Mutex::new(Events { seq: wall() as i64, list: VecDeque::new() }),
            secret: load_secret(data)?,
            queue: OnceLock::new(),
            cache: Mutex::default(),
            views: Mutex::new(load_views(data)),
            libraries: Mutex::default(),
            known: Mutex::default(),
            registered_at: Mutex::default(),
            beds: Mutex::default(),
            registry,
            set,
        };
        let app: &'static App = Box::leak(Box::new(app));
        let queue = Queue::new(app.registry.clone(), Some(app.plates.clone()), &app.set.data, super::queue::START_TIMEOUT, app)?;
        *app.known.get() = Known::of(&queue.lock());
        _ = app.queue.set(queue);
        app.sweep_plates();
        Ok(app)
    }

    /// Where a print file may be named by absolute path.
    pub fn media_roots(&self) -> [PathBuf; 3] {
        [self.set.media.clone(), "/share".into(), self.set.share.clone()]
    }

    /// Uploads, snapshots and the camera frames of the checks.
    pub fn media_dir(&self) -> PathBuf {
        self.set.media.join("druckwerk")
    }

    pub fn supervisor(&self, path: &str, body: Option<&Value>) -> Res<Value> {
        let bearer = format!("Bearer {}", self.set.token);
        let headers = [("Authorization", bearer.as_str()), ("Content-Type", "application/json")];
        let (method, data) = (if body.is_some() { "POST" } else { "GET" }, body.map(|b| b.to_string()));
        let url = format!("{}{path}", self.set.supervisor);
        let answer = client::call(method, &url, &headers, data.as_deref().map(str::as_bytes), 15.0);
        let answer = answer.map_err(|e| Fail::new(502, format!("Supervisor is not reachable: {}", e.message)))?;
        if answer.status >= 300 {
            return Err(Fail::new(502, format!("Supervisor answered {}", answer.status)));
        }
        Ok(parsed(&answer.body))
    }

    /// The name of this container in Home Assistant's network.
    pub fn hostname(&self) -> Res<String> {
        if !self.set.hostname.is_empty() {
            return Ok(self.set.hostname.clone());
        }
        let info = self.cached("self", 3600.0, || self.supervisor("/addons/self/info", None))?;
        info["data"]["hostname"].as_str().map(String::from).ok_or_else(|| Fail::new(502, "Supervisor did not say the host name"))
    }

    /// The message that hands the integration the host, ports and secret.
    pub fn discovery(&self) -> Res<Value> {
        let config =
            json!({"host": self.hostname()?, "bridge_port": self.set.bridge_port, "hub_port": self.set.port, "secret": self.secret});
        Ok(json!({"service": "druckwerk", "config": config}))
    }

    pub fn queue(&self) -> &Queue {
        self.queue.get().expect("the queue is set at the start")
    }

    fn sweep_plates(&self) {
        let busy: Vec<String> = self.queue().jobs().iter().filter(|j| is_busy(j)).map(|j| text(&j["id"])).collect();
        self.plates.sweep(&busy);
    }

    // -- cache --
    /// (time of the call, `make()`'s result) for `ttl` seconds. On failure the last good value, else the error, which holds for
    /// FAIL_HOLD s. Callers of one key share a call; a slow key does not block the others.
    pub fn cached_at(&self, key: &str, ttl: f64, make: impl FnOnce() -> Res<Value>) -> Res<(f64, Arc<Value>)> {
        let slot = self.cache.get().entry(key.into()).or_default().clone();
        let mut slot = slot.get();
        let now = wall();
        let held = slot.failed.as_ref().filter(|f| now - f.0 < FAIL_HOLD).map(|f| f.1.clone());
        let error = match (&slot.value, held) {
            (Some(value), _) if now - slot.at < ttl => return Ok((slot.at, value.clone())),
            (_, Some(held)) => held,
            _ => match make() {
                Ok(value) => {
                    let value = Arc::new(value);
                    *slot = Slot { at: wall(), value: Some(value.clone()), failed: None };
                    return Ok((slot.at, value));
                }
                Err(e) => {
                    slot.failed = Some((wall(), e.clone()));
                    e
                }
            },
        };
        slot.value.clone().map(|v| (slot.at, v)).ok_or(error)
    }

    pub fn cached(&self, key: &str, ttl: f64, make: impl FnOnce() -> Res<Value>) -> Res<Arc<Value>> {
        self.cached_at(key, ttl, make).map(|(_, v)| v)
    }

    #[cfg(debug_assertions)]
    pub fn forget_cache(&self, key: &str) {
        if key.is_empty() {
            self.cache.get().clear();
            self.libraries.get().clear();
            self.views.get().last.clear();
        }
        self.cache.get().remove(key);
        if let Some(view) = key.strip_prefix("view:").and_then(|s| self.views.get().last.remove(s).map(|v| (s.to_string(), v))) {
            self.views.get().last.insert(view.0, (view.1.0 - 2.0 * STATUS_REUSE, view.1.1));
        }
    }

    // -- users --
    fn users(&self) -> Res<Arc<Value>> {
        self.cached("users", 30.0, || self.ha.command("config/auth/list", json!({})))
    }

    /// {"name", "is_admin"} of an active user; None when unknown, which means no admin rights.
    pub fn user(&self, id: &str) -> Option<Value> {
        let users = self.users().ok()?;
        let user = users.as_array()?.iter().find(|u| u["id"] == id).filter(|u| is_active(u))?;
        Some(json!({"name": str_or(&user["name"], ""), "is_admin": is_ha_admin(user)}))
    }

    /// (id, name) of the active user whose id or name is `who` (name: any case).
    pub fn find_user(&self, who: &str) -> Option<(String, String)> {
        let who = who.trim().to_lowercase();
        let users = self.users().ok()?;
        let named = |u: &&Value| text(&u["id"]).to_lowercase() == who || str_or(&u["name"], "").to_lowercase() == who;
        let mut real = users.as_array()?.iter().filter(|u| is_active(u) && !truthy(u.get("system_generated")));
        real.find(named).filter(|_| !who.is_empty()).map(|u| (text(&u["id"]), str_or(&u["name"], "")))
    }

    /// The people in Home Assistant, asked now.
    pub fn ha_users(&self) -> Res<Vec<Value>> {
        let users = self.ha.command("config/auth/list", json!({}))?;
        let real = users.as_array().into_iter().flatten().filter(|u| is_active(u) && !truthy(u.get("system_generated")));
        Ok(real.map(|u| json!({"id": u["id"], "name": str_or(&u["name"], ""), "is_admin": is_ha_admin(u)})).collect())
    }

    pub fn is_admin_caller(&self, c: &Caller) -> bool {
        self.access.is_global_admin(self, c)
    }

    pub fn role(&self, c: &Caller, serial: &str) -> Option<Role> {
        self.access.role(self, c, serial)
    }

    pub fn bound<'a>(&'a self, c: &'a Caller) -> super::access::Bound<'a> {
        self.access.bind(self.queue(), self, c)
    }

    // -- entity prefixes --
    fn suggested_prefix(&self, serial: &str) -> Option<String> {
        let load = || {
            let devices = self.ha.command("config/device_registry/list", json!({}))?;
            Ok(json!([devices, self.ha.command("config/entity_registry/list", json!({}))?]))
        };
        let found = self.cached("registries", 60.0, load).ok()?;
        let named = json!([HA_VENDOR_DOMAIN, serial]);
        let has = |d: &&Value| d["identifiers"].as_array().is_some_and(|i| i.contains(&named));
        let device = found[0].as_array()?.iter().find(has)?;
        let unique = format!("{serial}_print_status");
        let main = found[1].as_array()?.iter().find(|e| e["device_id"] == device["id"] && e["unique_id"] == unique.as_str());
        if let Some(id) = main.and_then(|e| e["entity_id"].as_str()).and_then(|id| id.split_once('.')) {
            return Some(id.1.strip_suffix("_print_status").unwrap_or(id.1).to_string());
        }
        Some(slug(&text(&py::first(device, &["name_by_user", "name"], json!(""))))).filter(|s| !s.is_empty())
    }

    /// The vendor integration's entity prefix when it has the printer, else one made from the name, unique per printer.
    pub fn default_prefix(&self, serial: &str, name: &str) -> String {
        if let Some(prefix) = self.suggested_prefix(serial) {
            return prefix;
        }
        let base = Some(slug(name)).filter(|s| !s.is_empty()).unwrap_or_else(|| slug(serial));
        let taken = self.registry.all().iter().any(|p| p["serial"] != serial && p["prefix"] == base.as_str());
        if taken { format!("{base}_{}", slug(serial)) } else { base }
    }

    // -- bridge --
    pub fn bridge_url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.set.bridge_port)
    }

    /// An error only when the bridge did not answer.
    pub fn bridge_raw(&self, method: &str, path: &str, body: Option<&Value>, timeout: f64) -> Res<Answer> {
        let data = body.map(|b| b.to_string());
        let headers = [("Content-Type", "application/json")];
        client::call(method, &self.bridge_url(path), &headers, data.as_deref().map(str::as_bytes), timeout).map_err(unreachable)
    }

    /// Status and JSON of a GET to `SLICER_SENDER_URL`.
    pub fn sender_json(&self, path: &str) -> Res<(u16, Value)> {
        let answer = client::call("GET", &format!("{}{path}", self.set.sender), &[], None, 10.0).map_err(unreachable)?;
        Ok((answer.status, parsed(&answer.body)))
    }

    pub fn bridge_json(&self, method: &str, path: &str, body: Option<&Value>, timeout: f64) -> Res<(u16, Value)> {
        let answer = self.bridge_raw(method, path, body, timeout)?;
        Ok((answer.status, parsed(&answer.body)))
    }

    pub fn bridge(&self, method: &str, path: &str, body: Option<&Value>, timeout: f64) -> Res<Value> {
        good(self.bridge_json(method, path, body, timeout)?)
    }

    /// A short command to a printer.
    pub fn command(&self, path: &str, body: Value) -> Res<Value> {
        self.bridge("POST", path, Some(&body), 60.0)
    }

    /// The camera's picture as JPEG.
    pub fn camera_still(&self, serial: &str, fresh: bool) -> Res<Vec<u8>> {
        let query = if fresh { "?fresh=1" } else { "" };
        let answer = self.bridge_raw("GET", &format!("/api/camera/{serial}/snapshot{query}"), None, 120.0)?;
        if answer.status != 200 || !answer.ctype.starts_with("image/jpeg") {
            return Err(Fail::new(502, format!("the camera gave no picture (HTTP {})", answer.status)));
        }
        Ok(answer.body)
    }

    /// The bridge's printers with their live state; empty when it cannot say.
    pub fn bridge_printers(&self) -> Vec<Value> {
        let list = self.bridge("GET", "/api/printers", None, 10.0).ok();
        list.and_then(|l| l.as_array().cloned()).unwrap_or_default()
    }

    /// `bridge_printers` with its reading time, shared for 5 s by the page, the integration and the online check.
    pub fn listed_printers(&self) -> (f64, Arc<Value>) {
        self.cached_at("printers", 5.0, || Ok(json!(self.bridge_printers()))).unwrap_or_default()
    }

    // -- printer status --
    fn save_views(&self, serial: &str) {
        let mut views = self.views.get();
        let now = wall();
        if now - views.saved_at.get(serial).unwrap_or(&0.0) < STATUS_CACHE_EVERY {
            return;
        }
        views.saved_at.insert(serial.into(), now);
        let out: Map<String, Value> = views.last.iter().map(|(s, (at, v))| (s.clone(), json!({"at": at, "view": **v}))).collect();
        if let Err(e) = write_json(&self.set.data.join("status_cache.json"), &out.into()) {
            log(&format!("cannot write status_cache.json: {e}"));
        }
    }

    /// (view, age in s) of the printer: fresh from the bridge, else the last good one, as one failed call is not offline.
    pub fn status_entry(&self, serial: &str, max_age: f64) -> (Option<Arc<Value>>, f64) {
        if let Some((at, view)) = self.views.get().last.get(serial).filter(|v| wall() - v.0 < f64::min(STATUS_REUSE, max_age)) {
            return (Some(view.clone()), wall() - at);
        }
        let answer = self.bridge_raw("GET", &format!("/api/status/{serial}"), None, 10.0).ok().filter(|a| a.status == 200);
        // The bridge may serve a cached status; the time of the observation counts, not of this call.
        let header = |a: &Answer| a.headers.get("x-status-age").and_then(|v| v.to_str().ok()).and_then(|v| v.parse::<f64>().ok());
        let served = answer.as_ref().and_then(header).unwrap_or(0.0).max(0.0);
        let print = answer.map(|a| parsed(&a.body)["print"].take()).unwrap_or_default();
        let fresh = printer_state::view(&print, wall()).map(Arc::new);
        let is_new = fresh.is_some();
        let entry = {
            let mut views = self.views.get();
            let seen = wall() - served;
            if let Some(view) = fresh.filter(|_| views.last.get(serial).is_none_or(|v| seen >= v.0)) {
                views.last.insert(serial.into(), (seen, view));
            }
            views.last.get(serial).cloned()
        };
        if is_new {
            self.save_views(serial);
        }
        entry.map_or((None, 0.0), |(at, view)| (Some(view), wall() - at))
    }

    /// What the printer reports now; None when the bridge cannot say or the last view is older than `max_age`.
    pub fn status(&self, serial: &str, max_age: f64) -> Option<Arc<Value>> {
        let (view, age) = self.status_entry(serial, max_age);
        view.filter(|_| age <= max_age)
    }

    pub fn status_now(&self, serial: &str) -> Value {
        self.status(serial, STATUS_STALE_MAX).map_or(Value::Null, |v| (*v).clone())
    }

    /// False only when the bridge's list has said offline, reading after reading; one reading or a gap counts as online.
    pub fn cloud_online(&self, serial: &str) -> bool {
        let (read, printers) = self.listed_printers();
        let flag = printers.as_array().and_then(|l| l.iter().find(|p| p["serial"] == serial)).map(|p| p["online"].clone());
        let mut views = self.views.get();
        if flag != Some(json!(false)) {
            views.offline.remove(serial);
            return true;
        }
        let (mut first, last) = views.offline.get(serial).copied().unwrap_or((read, read));
        if read - last > CLOUD_READING_GAP {
            first = read;
        }
        let last = read.max(last);
        views.offline.insert(serial.into(), (first, last));
        last - first < CLOUD_OFFLINE_AFTER
    }

    /// The queue's state lookup: a registered printer's own sensors come from the bridge, any other entity from Home Assistant.
    fn lookup(&self, id: &str, max_age: f64) -> Option<String> {
        let own = |p: &Value| SENSORS.iter().find(|s| entity(p, s) == id).map(|s| (text(&p["serial"]), *s));
        let Some((serial, sensor)) = self.registry.all().iter().find_map(own) else {
            return self.ha.states().ok()?.get(id)?["state"].as_str().map(String::from);
        };
        let view = self.status(&serial, max_age)?;
        let value = match sensor {
            "active_tray" => return Some(view["active_tray"]["name"].as_str().unwrap_or("none").into()),
            "print_status" => &view["status"],
            "current_stage" => &view["stage"],
            _ => &view["progress"],
        };
        Some(text(value)).filter(|_| !value.is_null())
    }

    /// The nozzle in the printer ({"diameter", "type"}), null when unknown.
    pub fn installed_nozzle(&self, serial: &str) -> Value {
        self.status_now(serial)["nozzle"].take()
    }

    /// Units with a dryer; None when the bridge cannot say.
    pub fn drying(&self, serial: &str, max_age: f64) -> Option<Arc<Value>> {
        self.cached(&format!("dry:{serial}"), max_age, || self.bridge("GET", &format!("/api/drying/{serial}"), None, 10.0)).ok()
    }

    /// AMS units with the library spool of each tray.
    pub fn ams(&self, serial: &str, status: &Value) -> Vec<Value> {
        let account = self.registry.find(serial).map(|p| str_or(&p["account"], "")).unwrap_or_default();
        let library = self.known_library(&account);
        let library = library.as_array().map_or(&[][..], Vec::as_slice);
        let mut units = status["ams"].as_array().cloned().unwrap_or_default();
        for unit in &mut units {
            let number = unit["unit"].clone();
            for tray in unit["trays"].as_array_mut().into_iter().flatten() {
                let spool = filament::in_tray(library, serial, &number, &tray["slot"]);
                tray.as_object_mut().and_then(|t| t.shift_remove("uid"));
                tray["spool_id"] = spool.map_or(Value::Null, |s| s["id"].clone());
            }
        }
        units
    }

    /// (steps, job id) of a print start under way; the id is null when nobody started it here.
    fn start_steps(&self, serial: &str, view: &Value, job: Option<&Value>) -> (Value, Value) {
        let sending = self.sender.sending(serial);
        let (mut upload, mut id) = (Value::Null, job.map_or(Value::Null, |j| j["id"].clone()));
        if let Some(file) = &sending {
            let answer = self.bridge_json("GET", &format!("/api/print-progress/{serial}"), None, 3.0).ok();
            upload = answer.filter(|a| a.0 == 200 && a.1.is_object()).map_or(Value::Null, |a| a.1);
            if id.is_null() {
                let state = self.queue().lock();
                let same = |j: &&Value| j["state"] == "queued" && j["file"] == file.as_str();
                id = state.jobs.iter().find(same).map_or(Value::Null, |j| j["id"].clone());
            }
        }
        match progress::steps(sending.is_some(), &upload, view) {
            Some(steps) => (steps, id),
            None => (Value::Null, Value::Null),
        }
    }

    pub fn printer_view(&self, p: &Value, role: Role) -> Value {
        let serial = text(&p["serial"]);
        let (view, age) = self.status_entry(&serial, STATUS_REUSE);
        let seen = view.is_some();
        let view = view.filter(|_| age <= STATUS_STALE_MAX && self.cloud_online(&serial));
        // null: no view was ever seen and nothing says offline (a fresh start); the page waits instead of calling it offline.
        let online = match &view {
            None if !seen && self.cloud_online(&serial) => Value::Null,
            view => json!(view.as_ref().is_some_and(|v| v["status"] != "offline")),
        };
        let has = view.is_some();
        let b = view.map_or(Value::Null, |v| (*v).clone());
        let jobs = self.queue().jobs();
        let under_way = |j: &&Value| j["printer"] == serial.as_str() && is_busy(j) && !is_dry(j);
        let job = jobs.iter().find(under_way);
        let (start, start_job) = self.start_steps(&serial, &b, job);
        let tray = &b["active_tray"];
        let status = str_or(&b["status"], "");
        let actions = super::printer_state::hms_actions(&status);
        let errors = b["hms"].as_array().into_iter().flatten().map(|e| {
            let mut e = e.clone();
            e["actions"] = json!(actions);
            e
        });
        let waiting = jobs.iter().filter(|j| is_waiting(j) && self.access.serials_of(j).contains(&serial)).count();
        let mut out = json!({"serial": serial, "name": p["name"], "model": p["model"], "role": role.name(), "online": online,
            "stale": has && age > 60.0, "status_age": if has { json!(age.round() as i64) } else { Value::Null },
            "status": if !status.is_empty() { json!(status) } else if online.is_null() { json!("connecting") } else { Value::Null }});
        for key in [
            "stage",
            "progress",
            "remaining_min",
            "end_time",
            "layer",
            "total_layers",
            "nozzle_temp",
            "nozzle_target",
            "bed_temp",
            "bed_target",
            "chamber_temp",
            "task_name",
        ] {
            out[key] = b[key].clone();
        }
        let named = truthy(b.get("task_name"));
        let rest = json!({
            "cover_url": if named { json!(format!("api/printers/{serial}/cover")) } else { Value::Null },
            "camera_url": format!("api/printers/{serial}/camera"), "account": p["account"],
            "camera_live": if integration::sends_jpeg(&p["model"]) { "mjpeg" } else { "mpegts" },
            "light": integration::light(&b),
            "active_tray": if tray.is_object() { json!({"unit": tray["unit"], "slot": tray["slot"]}) } else { Value::Null },
            "drying": self.drying(&serial, 5.0).filter(|d| truthy(Some(d))).map_or(json!([]), |d| (*d).clone()),
            "ams": self.ams(&serial, &b), "external": b["external"],
            "hms": errors.collect::<Vec<_>>(), "current_job": job, "skipped_objects": py::first(&b, &["skipped_objects"], json!([])),
            "start": start, "start_job": start_job, "nozzle": b["nozzle"], "nozzles": filament::nozzle_library(p, &b["nozzle"]),
            "plate": py::first(p, &["plate_type"], Value::Null), "plate_manual": p["plate_manual"], "queue_length": waiting,
        });
        out.as_object_mut().expect("an object").extend(rest.as_object().cloned().expect("an object"));
        out
    }

    // -- filament library of the printer cloud --
    /// An account's spools as last read, however old.
    fn known_library(&self, account: &str) -> Arc<Value> {
        self.libraries.get().get(account).map(|l| l.1.clone()).unwrap_or_default()
    }

    /// An account's spools, reused for SPOOLS_TTL. No stale copy on failure: the person must see that the cloud did not answer.
    pub fn library(&self, account: &str) -> Res<Arc<Value>> {
        if let Some((_, spools)) = self.libraries.get().get(account).filter(|l| wall() - l.0 < SPOOLS_TTL) {
            return Ok(spools.clone());
        }
        if account.is_empty() {
            return Ok(Arc::new(json!([])));
        }
        let answer = self.bridge("GET", &format!("/api/filament?account={}", quote(account)), None, 30.0);
        let spools = Arc::new(answer.map_err(|e| Fail::new(e.status, format!("Printer cloud filament library: {e}")))?);
        self.libraries.get().insert(account.into(), (wall(), spools.clone()));
        self.loads.settle_spools(spools.as_array().map_or(&[], Vec::as_slice))?;
        Ok(spools)
    }

    pub fn forget_library(&self, account: &str) {
        self.libraries.get().remove(account);
    }

    /// The spools of the printer's account; empty when the cloud does not answer, so a print still settles.
    pub fn printer_spools(&self, serial: &str) -> Vec<Value> {
        let account = self.registry.find(serial).map(|p| str_or(&p["account"], "")).unwrap_or_default();
        match self.library(&account) {
            Ok(spools) => spools.as_array().cloned().unwrap_or_default(),
            Err(e) => {
                log(&format!("filament library: {e}"));
                Vec::new()
            }
        }
    }

    /// Close requests whose job is gone or whose change happened. `fresh`: also ask the cloud for its library.
    pub fn settle_requests(&self, waiting: &HashSet<String>, fresh: bool) -> Res<()> {
        self.loads.drop_jobs(waiting)?;
        self.nozzle_requests.drop_jobs(waiting)?;
        let serials = |r: &Requests| r.all().iter().map(|r| text(&r["printer"])).collect::<HashSet<String>>();
        let now: HashMap<String, Value> =
            serials(&self.nozzle_requests).into_iter().map(|s| (s.clone(), self.installed_nozzle(&s))).collect();
        self.nozzle_requests.close_if(|r| {
            let installed = now.get(&text(&r["printer"])).unwrap_or(&Value::Null);
            filament::nozzle_fits(installed, &text(&r["diameter"]), &str_or(&r["type"], ""))
        })?;
        for serial in serials(&self.loads) {
            let account = self.registry.find(&serial).map(|p| str_or(&p["account"], "")).unwrap_or_default();
            if fresh {
                if let Err(e) = self.library(&account) {
                    log(&format!("load requests: {e}")); // the list itself needs no cloud
                }
            }
            self.loads.settle_spools(self.known_library(&account).as_array().map_or(&[], Vec::as_slice))?;
        }
        Ok(())
    }

    // -- events --
    pub fn emit(&self, kind: &str, serial: &str, job: Option<&Value>, extra: Value) {
        // The job carries its printer in any case: null until a printer took it.
        let job = job.map(|j| {
            let mut out = json!({"printer": null});
            out.as_object_mut().expect("an object").extend(j.as_object().cloned().unwrap_or_default());
            out
        });
        let event = {
            let mut events = self.events.get();
            events.seq += 1;
            let mut event = json!({"seq": events.seq, "type": kind, "serial": serial, "job": job});
            event.as_object_mut().expect("an object").extend(extra.as_object().cloned().unwrap_or_default());
            events.list.push_back(event.clone());
            if events.list.len() > EVENTS {
                events.list.pop_front();
            }
            event
        };
        self.notifier.put(event);
    }

    pub fn queue_changed(&self) {
        self.emit("queue_changed", "", None, json!({}));
    }

    /// Turn queue changes into events, and settle a finished job's spools and cost exactly once.
    pub fn sync(&self) -> Res<()> {
        let mut done = Vec::new();
        {
            let mut known = self.known.get();
            let mut state = self.queue().lock();
            let now = Known::of(&state);
            if now == *known {
                return Ok(());
            }
            for j in state.jobs.iter().chain(&state.history) {
                let before = known.states.get(&text(&j["id"])).map(String::as_str);
                let to = j["state"].as_str().unwrap_or("");
                if before == Some(to) {
                    continue;
                }
                let serial = serial_of(j);
                match to {
                    "pending_approval" => self.emit("approval_needed", &serial, Some(j), json!({})),
                    _ if is_dry(j) => {} // a drying has no print events, spools or cost
                    "starting" => self.emit("job_started", &serial, Some(j), json!({})),
                    "done" => done.push((serial, j.clone())),
                    "failed" if before.is_some_and(|b| ["sending", "starting", "printing"].contains(&b)) => {
                        self.emit("job_failed", &serial, Some(j), json!({}));
                    }
                    _ => {}
                }
            }
            self.queue().save(&mut state, self)?;
            if done.is_empty() {
                self.queue_changed();
            }
            *known = now;
        }
        // Settling calls the cloud, so it runs without a lock; the job already counts as done.
        for (serial, job) in &done {
            let settled = self.settle(job).unwrap_or_else(|e| {
                log(&format!("settle {}: {e}", text(&job["id"])));
                None
            });
            self.emit("job_done", serial, Some(settled.as_ref().unwrap_or(job)), json!({}));
        }
        if !done.is_empty() {
            self.queue_changed();
        }
        Ok(())
    }

    /// The prices of the spools that a list of filaments matches on a printer, with the spools.
    pub fn match_spools(&self, serial: &str, filaments: &Value, tray: Option<(&Value, &Value)>) -> Vec<(f64, Option<Value>)> {
        let library = self.printer_spools(serial);
        let list = filaments.as_array().map_or(&[][..], Vec::as_slice);
        let tray = tray.filter(|_| list.len() == 1);
        let price = |s: &Value| self.prices.of(&s["id"]).as_f64().unwrap_or(0.0);
        let of = |f: &Value| filament::find(&library, serial, &text(&f["type"]), &f["colour"], tray).cloned();
        list.iter().map(of).map(|s| (s.as_ref().map_or(0.0, price), s)).collect()
    }

    /// Filament plus electricity of a print on a printer.
    pub fn cost(&self, serial: &str, grams: &[f64], prices: &[f64], seconds: f64) -> f64 {
        let printer = self.registry.find(serial).unwrap_or_default();
        let kwh = printer["electricity_kwh_price"].as_f64().unwrap_or(0.0);
        filament::job_cost(grams, prices, seconds, &str_or(&printer["model"], ""), kwh)
    }

    /// Take the grams off the spools in use and price the job.
    pub fn settle(&self, job: &Value) -> Res<Option<Value>> {
        let serial = str_or(&job["printer"], "");
        let hint = job["slice_tray"].as_array().filter(|t| t.len() == 2).map(|t| (&t[0], &t[1]));
        let grams: Vec<f64> = job["filament_grams"].as_array().into_iter().flatten().filter_map(Value::as_f64).collect();
        let (mut left, mut prices, mut used) = (HashMap::<String, f64>::new(), Vec::new(), Vec::new());
        for ((price, spool), g) in self.match_spools(&serial, &job["filaments"], hint).into_iter().zip(&grams) {
            prices.push(price);
            let Some(spool) = spool.filter(|_| *g != 0.0) else { continue };
            let id = text(&spool["id"]);
            // A second filament on this spool starts from what the first one left.
            if let Some(before) = left.get(&id).copied().or(spool["grams_left"].as_f64()) {
                let after = (before - g).max(0.0);
                left.insert(id.clone(), after);
                self.update_cloud_spool(&text(&spool["account"]), &id, after);
            }
            used.push(json!({"spool_id": spool["id"], "grams": g}));
        }
        let cost = self.cost(&serial, &grams, &prices, job["print_seconds"].as_f64().unwrap_or(0.0));
        let settled = self.queue().update(self, &text(&job["id"]), json!({"spools_used": used, "cost": cost}))?;
        // The shared copy is only needed until the print is done; a retry is for failed jobs.
        remove(&self.set.share.join(text(&job["file"])));
        Ok(settled)
    }

    fn update_cloud_spool(&self, account: &str, id: &str, left: f64) {
        let path = format!("/api/filament/{id}?account={}", quote(account));
        if let Err(e) = self.bridge("PUT", &path, Some(&json!({"grams_left": left})), 30.0) {
            log(&format!("spool {id} not updated in the cloud: {e}"));
        }
        self.forget_library(account);
    }

    // -- background --
    /// Register every printer that the bridge lists, so an admin needs no setup step.
    fn auto_register(&self, listed: Option<&Value>) -> Res<()> {
        let asked;
        let listed = match listed {
            Some(l) => l,
            None => {
                asked = self.bridge("GET", "/api/printers", None, 20.0)?;
                &asked
            }
        };
        for d in listed.as_array().into_iter().flatten() {
            let serial = text(&d["serial"]);
            if self.registry.find(&serial).is_some() || self.registry.is_removed(&serial) {
                continue;
            }
            let name = str_or(&d["name"], &serial);
            let prefix = self.default_prefix(&serial, &name);
            let fields = json!({"name": name, "model": model_of(d), "account": d["account"], "prefix": prefix, "electricity_kwh_price": 0});
            self.registry.put(&serial, &fields)?;
            log(&format!("registered printer {serial} as {prefix}"));
            self.access.grants.migrate_owners()?; // an older "all printers" owner grant applies to the new printer
        }
        Ok(())
    }

    /// At most one try in `every` seconds: the bridge or Home Assistant may be down, and each try costs two calls.
    pub fn try_auto_register(&self, every: f64, listed: Option<&Value>) {
        {
            let mut at = self.registered_at.get();
            if at.is_some_and(|at| wall() - at < every) {
                return;
            }
            *at = Some(wall());
        }
        if let Err(e) = self.auto_register(listed) {
            log(&format!("auto register: {e}"));
        }
    }

    pub fn tick_all(&'static self) {
        self.watchdog.tick(self);
        self.try_auto_register(60.0, None);
        for p in self.registry.all() {
            let serial = text(&p["serial"]);
            if let Err(e) = self.queue().tick(self, &serial) {
                log(&format!("tick {serial}: {e}"));
            }
        }
        self.sync_logged();
        self.sweep_plates();
        self.watch_foreign_prints();
        self.autostart.tick(self);
        self.frames.tick(self);
    }

    pub fn sync_logged(&self) {
        if let Err(e) = self.sync() {
            log(&format!("sync: {e}"));
        }
    }

    /// A print that Druckwerk did not start leaves parts of unknown shape on the plate.
    fn watch_foreign_prints(&self) {
        for p in self.registry.all() {
            let serial = text(&p["serial"]);
            if self.queue().busy(&serial).is_some() || self.plates.plate(&serial)["state"] == "unknown" {
                continue;
            }
            if self.status_now(&serial)["status"].as_str().is_some_and(|s| PRINTING.contains(&s)) {
                let why = "a print that Druckwerk did not start ran on the printer";
                if let Err(e) = self.plates.set_state(&serial, "unknown", why, Vec::new()) {
                    log(&format!("plate watch: {e}"));
                }
            }
        }
    }

    pub fn run_ticker(&'static self, stop: &Event, every: f64) {
        self.try_auto_register(60.0, None); // at startup, before the first wait
        while !stop.wait(every) {
            if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.tick_all())).is_err() {
                log("the tick failed");
            }
        }
    }

    pub fn on_state(&self, id: &str, state: &str) {
        for p in self.registry.all().iter().filter(|p| entity(p, "current_stage") == id) {
            let serial = text(&p["serial"]);
            self.watchdog.on_stage(&serial, state);
            self.queue().observe(&serial, state);
        }
    }

    // -- files of a job --
    pub fn share_path(&self, name: &Value) -> PathBuf {
        let name = str_or(name, "");
        self.set.share.join(name.rsplit('/').next().unwrap_or(""))
    }

    pub fn plate_path(&self, id: &str) -> PathBuf {
        self.set.data.join("plates").join(format!("{id}.png"))
    }

    pub fn settings_path(&self, id: &str) -> PathBuf {
        self.set.data.join("settings").join(format!("{id}.json"))
    }

    /// Keep the parsed settings of a queued file: the slicer and the share forget the file, this is small.
    pub fn save_settings(&self, id: &str, path: &Path) -> Res<()> {
        if let Some(parsed) = slice_settings::read(path) {
            std::fs::create_dir_all(self.set.data.join("settings"))?;
            write_json(&self.settings_path(id), &parsed)?;
        }
        Ok(())
    }

    /// Store the slice's plate picture for a job; the API path of it, or null when there is none or it is over the limit.
    pub fn keep_plate(&self, path: &Path, id: &str) -> Res<Value> {
        use super::files;
        let Ok(Some(png)) = files::member(&mut files::open(path)?, "Metadata/plate_1.png", files::PNG_MAX) else { return Ok(Value::Null) };
        std::fs::write(self.plate_path(id), png)?;
        Ok(json!(format!("api/queue/{id}/plate.png")))
    }

    /// Facts of a sliced file that a job carries.
    pub fn slice_facts(&self, path: &Path, id: &str) -> Res<Value> {
        let used = filament::slice_usage(path)?;
        let grams: Vec<&Value> = used["filaments"].as_array().into_iter().flatten().map(|f| &f["grams"]).collect();
        let facts = json!({"nozzle": gcode_guard::file_nozzle(path), "grams": used["grams"], "filament_grams": grams,
                           "print_seconds": used["seconds"], "plate_png": self.keep_plate(path, id)?});
        self.save_settings(id, path)?;
        Ok(facts)
    }

    /// A person or the plate check says the plate is clear; refused while a print of ours is on it.
    pub fn plate_is_empty(&self, serial: &str, why: &str) -> Res<Value> {
        if self.queue().busy(serial).is_some_and(|j| !is_dry(&j)) {
            return Err(Fail::conflict("this printer has a print starting or running; the plate cannot be clear"));
        }
        self.plates.set_state(serial, "empty", why, Vec::new())
    }

    pub fn cloud_tasks(&self, serial: &str) -> Res<Arc<Value>> {
        let path = format!("/api/tasks?serial={serial}&limit=100");
        self.cached(&format!("tasks:{serial}"), TASKS_TTL, || self.bridge("GET", &path, None, 30.0))
    }

    /// How other installs name this one: the Home Assistant location name.
    pub fn host_label(&self) -> String {
        let config = self.cached("location", 3600.0, || self.ha.command("get_config", json!({}))).unwrap_or_default();
        let name: String = str_or(&config["location_name"], "").chars().take(40).collect();
        if name.is_empty() { "Druckwerk".into() } else { name }
    }
}

/// The printer of a job: where it ran, else where it will; "" for any printer.
pub fn serial_of(job: &Value) -> String {
    let target = str_or(&job["target"], "");
    str_or(&job["printer"], if target == "any" { "" } else { &target })
}

fn unreachable(e: client::Upstream) -> Fail {
    Fail::new(502, format!("bridge is not reachable: {}", e.message))
}

/// The body of a 200 answer of the bridge; else its error text.
pub fn good((status, data): (u16, Value)) -> Res<Value> {
    if status == 200 {
        return Ok(data);
    }
    let text = match &data {
        Value::Object(o) => o.get("error").map_or_else(|| format!("bridge answered {status}"), text),
        other => text(other),
    };
    Err(Fail::new(if [400, 404, 409].contains(&status) { status } else { 502 }, text))
}

fn parsed(body: &[u8]) -> Value {
    if body.is_empty() {
        return Value::Null;
    }
    let raw = || String::from_utf8_lossy(body).chars().take(300).collect::<String>();
    serde_json::from_slice(body).unwrap_or_else(|_| json!({"error": raw()}))
}

/// Last good views with their real time, so after a restart the age stays true.
fn load_views(data: &Path) -> Views {
    let mut views = Views::default();
    let saved = std::fs::read(data.join("status_cache.json")).ok().and_then(|d| serde_json::from_slice::<Value>(&d).ok());
    for (serial, entry) in saved.as_ref().and_then(Value::as_object).into_iter().flatten() {
        let (Some(at), true) = (entry["at"].as_f64(), entry["view"].is_object()) else { continue };
        views.last.insert(serial.clone(), (at, Arc::new(entry["view"].clone())));
        views.saved_at.insert(serial.clone(), at);
    }
    views
}

impl Host for App {
    fn clock(&self) -> f64 {
        wall()
    }

    fn is_admin(&self, user_id: &str) -> bool {
        self.user(user_id).is_some_and(|u| u["is_admin"] == true)
    }

    fn state(&self, entity: &str) -> Option<String> {
        // A grant's condition is any entity: the shared list answers it, and one that cannot be read does not grant.
        self.lookup(entity, STATUS_STALE_MAX)
    }

    fn start_state(&self, entity: &str) -> Option<String> {
        self.lookup(entity, super::queue::START_STATUS_AGE)
    }

    fn call_service(&self, domain: &str, service: &str, data: &Value) -> Result<(), String> {
        self.ha.call_service(domain, service, data, false).map(|_| ()).map_err(|e| e.text)
    }

    fn send_print(&self, mut data: Value) -> Result<(), SendFail> {
        // A file name is a file in the share; an absolute path stays as it is.
        data["file"] = json!(self.set.share.join(text(&data["file"])));
        self.sender.print_file(self, &data)?;
        Ok(())
    }

    fn stop_print(&self, serial: &str) -> Result<(), String> {
        self.command(&format!("/api/stop/{serial}"), json!({})).map(|_| ()).map_err(|e| e.text)
    }

    fn set_speed(&self, serial: &str, level: &str) -> Result<(), String> {
        self.command(&format!("/api/speed/{serial}"), json!({"level": level})).map(|_| ()).map_err(|e| e.text)
    }

    fn trays(&self, serial: &str) -> Vec<Value> {
        let status = self.status_now(serial);
        let trays = status["ams"].as_array().into_iter().flatten().flat_map(|u| u["trays"].as_array().into_iter().flatten());
        let loaded = trays.filter(|t| truthy(t.get("type")));
        loaded.map(|t| json!({"type": t["type"], "colour": format!("#{}", text(&t["colour"]))})).collect()
    }

    fn nozzle(&self, serial: &str) -> Option<String> {
        self.installed_nozzle(serial)["diameter"].as_str().map(String::from)
    }

    fn bed(&self, job: &Value) -> Option<String> {
        if is_dry(job) {
            return None;
        }
        if let Some(named) = super::autostart::bed_name(&str_or(&job["options"]["bed_type"], "")) {
            return Some(named.into());
        }
        let path = self.share_path(&job["file"]);
        let modified = path.metadata().ok()?.modified().ok()?;
        let mut beds = self.beds.get(); // a file read per snapshot would be slow
        if beds.get(&path).is_none_or(|b| b.0 != modified) {
            let bed = slice_settings::bed_type(&path).as_ref().and_then(Value::as_str).filter(|b| !b.is_empty()).map(String::from);
            beds.insert(path.clone(), (modified, bed));
        }
        beds[&path].1.clone()
    }

    fn requests(&self, job_id: &str, waiting: &HashSet<String>, fresh: bool) -> Vec<Value> {
        let mine = |r: &Requests| r.all().into_iter().filter(|r| r["job_id"] == job_id).collect::<Vec<_>>();
        if mine(&self.loads).is_empty() && mine(&self.nozzle_requests).is_empty() {
            return Vec::new();
        }
        if let Err(e) = self.settle_requests(waiting, fresh) {
            log(&format!("requests: {e}"));
        }
        let view = |kind: &str, wait: String, r: &Value| {
            let mut out = json!({"kind": kind, "wait": wait});
            for key in ["id", "printer", "user_id", "user_name", "note", "created_at"] {
                out[key] = r[key].clone();
            }
            out
        };
        let loads = mine(&self.loads);
        let mut out: Vec<Value> = loads.iter().map(|r| view("load", format!("{} to be loaded", text(&r["spool_label"])), r)).collect();
        for r in mine(&self.nozzle_requests) {
            out.push(view("nozzle", format!("{} mm {}nozzle", text(&r["diameter"]), kind_word(&r["type"])), &r));
        }
        out
    }

    fn job_allowed(&self, job: &Value, serial: &str) -> bool {
        self.access.job_allowed(self, job, serial)
    }

    fn dry_start(&self, serial: &str, dry: &Value) -> Res<()> {
        self.bridge("POST", &format!("/api/ams/{serial}/drying"), Some(dry), 30.0).map(|_| ())
    }

    fn dry_stop(&self, serial: &str, ams_id: &Value) -> Result<(), String> {
        let path = format!("/api/ams/{serial}/drying/stop");
        self.bridge("POST", &path, Some(&json!({"ams_id": ams_id})), 30.0).map(|_| ()).map_err(|e| e.text)
    }

    fn dry_state(&self, serial: &str, ams_id: &Value) -> Option<Value> {
        let units = self.drying(serial, 0.0)?;
        let unit = units.as_array()?.iter().find(|u| &u["ams_id"] == ams_id)?;
        Some(json!({"active": unit["active"], "left_min": unit["left_min"]}))
    }

    /// Remove the job's share copy, source model, plate picture and saved settings.
    fn drop_job(&self, job: &Value) {
        if is_dry(job) || !truthy(job.get("file")) {
            return;
        }
        self.drop_file(&text(&job["file"]));
        if truthy(job.get("source_model")) {
            remove(&self.share_path(&job["source_model"]));
        }
        let id = text(&job["id"]);
        remove(&self.plate_path(&id));
        remove(&self.settings_path(&id));
    }

    /// The printer's last sent file stays: the integration's picture reads it.
    fn drop_file(&self, name: &str) {
        let path = self.share_path(&json!(name));
        if !self.sender.is_last_sent(&path) {
            remove(&path);
        }
    }

    fn adopt(&self, job: &mut Value) -> Res<()> {
        let facts = self.slice_facts(&self.share_path(&job["file"]), &text(&job["id"]))?;
        job.as_object_mut().expect("a job is an object").extend(facts.as_object().cloned().unwrap_or_default());
        Ok(())
    }

    fn has_file(&self, job: &Value) -> bool {
        self.share_path(&job["file"]).is_file()
    }

    fn busy_until(&self, serial: &str) -> Option<f64> {
        let view = self.status(serial, STATUS_STALE_MAX)?;
        let printing = view["status"].as_str().is_some_and(|s| PRINTING.contains(&s));
        view["remaining_min"].as_f64().filter(|_| printing).map(|m| wall() + m * 60.0)
    }

    fn detect_plate(&self, serial: &str) -> Option<Result<Value, String>> {
        let check = super::autostart::plate_check(self, serial, &[], &[]);
        super::autostart::apply_plate(self, serial, &check);
        Some(Ok(check))
    }
}

/// "hardened_steel" as "hardened steel ", nothing for an unknown type.
pub fn kind_word(kind: &Value) -> String {
    Some(str_or(kind, "")).filter(|k| !k.is_empty()).map_or(String::new(), |k| k.replace('_', " ") + " ")
}
