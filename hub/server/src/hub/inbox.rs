//! Plates inbox: a private GitHub repository that cloud agents push sliced plates to, polled into the print queue.
//!
//! Layout: plates/<id>/<name>.gcode.3mf, optionally with job.json and the model that the plate was sliced from. A plate that is
//! queued is removed from the repository. Nothing here starts a print. With peers (hub/SHARED_QUEUE.md) the repository is also the
//! mailbox to other installs: signed plates and requests come in, and the state of each shared printer goes out.
use super::access::{Caller, Role};
use super::app::App;
use super::fail::{Fail, Res};
use super::files::SUFFIX;
use super::github::Repo;
use super::queue::{is_busy, is_model_name, is_waiting};
use super::store::{log, read_json, wall, write_json};
use super::{gcode_guard, jobs, peers};
use crate::py::{self, str_or, text, truthy};
use crate::sync::{Event, Locked};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

const DEFAULT_REPO: &str = "marionebl/druckwerk-plates";
const EVERY: f64 = 60.0;
const MAX_BYTES: u64 = 100 << 20;
const MAX_META: u64 = 64 << 10;
const TAKEN_KEEP: usize = 500;
/// Seconds between two writes of a changed state.json.
const STATE_MIN_GAP: f64 = 60.0;
/// An unchanged state.json is written again after this, so its age shows that the host is alive.
const STATE_REFRESH: f64 = 15.0 * 60.0;
const KEEP_LISTED: usize = 20;
const KEEP_DONE: usize = 10;

/// Why a plate did not become a job.
enum Refusal {
    /// This file will never be accepted as it is; it stays in the repository and is not fetched again.
    Never(String),
    /// The next poll tries again.
    Now(Fail),
}

impl<E: Into<Fail>> From<E> for Refusal {
    fn from(e: E) -> Self {
        Refusal::Now(e.into())
    }
}

type Taken<T> = Result<T, Refusal>;

fn never<T>(why: impl Into<String>) -> Taken<T> {
    Err(Refusal::Never(why.into()))
}

/// A refusal by the file checks or the queue's rules is final; a failed write is not.
fn judged<T>(answer: Res<T>) -> Taken<T> {
    answer.map_err(|e| if e.status < 500 { Refusal::Never(e.text) } else { Refusal::Now(e) })
}

pub struct Options {
    pub repo: String,
    pub token: String,
}

/// The app's options, which Supervisor writes to <data>/options.json; a missing file means the defaults.
pub fn options(data: &Path) -> Options {
    let saved = std::fs::read(data.join("options.json")).ok().and_then(|d| serde_json::from_slice::<Value>(&d).ok()).unwrap_or_default();
    let of = |key: &str, default: &str| str_or(&saved[key], default).trim().to_string();
    Options { repo: of("plates_repo", DEFAULT_REPO), token: of("plates_token", "") }
}

struct Published {
    body: Vec<u8>,
    at: f64,
    sha: Value,
}

#[derive(Default)]
struct Memory {
    /// "<id>/<file>" of plates that became a job, so a failed delete cannot make a second one.
    taken: Vec<Value>,
    /// Ids of peer requests already applied.
    seen: Vec<Value>,
    /// Request results and refused peer plates, for state.json.
    results: Vec<Value>,
    refused: Vec<Value>,
    published: HashMap<String, Published>,
    /// (key, blob sha) of files that were refused: a changed file or a restart looks again.
    rejected: HashSet<(String, String)>,
    /// Folder -> its id when every file left in it was refused: skipped until the id changes.
    rejected_dirs: HashMap<String, String>,
    last_poll: Option<f64>,
    last_error: Option<String>,
}

pub struct Inbox {
    options: Options,
    dir: PathBuf,
    taken_path: PathBuf,
    seen_path: PathBuf,
    enabled: bool,
    memory: Mutex<Memory>,
}

/// The files of one job; with `variants`, the ids of a plate review's files.
struct Unit {
    files: Vec<Value>,
    variants: Option<Vec<String>>,
}

fn keep_last(list: &mut Vec<Value>, most: usize) {
    let extra = list.len().saturating_sub(most);
    list.drain(..extra);
}

fn is_safe(name: &str) -> bool {
    (1..=100).contains(&name.len()) && name.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
}

fn name_of(entry: &Value) -> String {
    str_or(&entry["name"], "")
}

fn size_of(entry: &Value) -> u64 {
    entry["size"].as_u64().unwrap_or(0)
}

fn too_large(entry: &Value) -> Taken<()> {
    let size = size_of(entry);
    if size <= MAX_BYTES { Ok(()) } else { never(format!("too large: {} MB, the limit is {} MB", size >> 20, MAX_BYTES >> 20)) }
}

/// "{file}: {why}" for a final refusal of one file of a review.
fn of_file<T>(entry: &Value, answer: Taken<T>) -> Taken<T> {
    answer.map_err(|e| match e {
        Refusal::Never(why) => Refusal::Never(format!("{}: {why}", name_of(entry))),
        now => now,
    })
}

/// The folder's entry of the source model. Several models need job.json "source"; without a choice none is taken, with a note.
fn source_of(files: &[Value], meta: &Value, id: &str, errors: &mut Vec<String>) -> Option<Value> {
    let want = &meta["source"];
    let fits = |f: &&Value| is_model_name(&name_of(f)) && is_safe(&name_of(f));
    let models: Vec<&Value> = files.iter().filter(fits).collect();
    let mut note = |why: String| errors.push(format!("plates/{id}: no source model taken: {why}"));
    let chosen: Vec<&&Value> = models.iter().filter(|f| want.is_null() || &f["name"] == want).collect();
    let [only] = chosen[..] else {
        if !want.is_null() {
            note("job.json source is not a model file in the folder".into());
        } else if models.len() > 1 {
            note("several models, name one in job.json source".into());
        }
        return None;
    };
    if size_of(only) > MAX_BYTES {
        note(format!("{} is over {} MB", name_of(only), MAX_BYTES >> 20));
        return None;
    }
    Some((*only).clone())
}

/// What becomes one job each, and a problem with job.json. "variants" {id: file name} puts several files into one review job;
/// "review": true alone makes a review of each file.
fn units(plates: &[Value], meta: &Value) -> (Vec<Unit>, Option<String>) {
    let single = |f: &Value, is_review: bool| Unit { files: vec![f.clone()], variants: is_review.then(|| vec!["plate".into()]) };
    let spec = &meta["variants"];
    if spec.is_null() {
        return (plates.iter().map(|f| single(f, meta["review"] == true)).collect(), None);
    }
    let Some(spec) = spec.as_object().filter(|s| !s.is_empty()) else {
        return (Vec::new(), Some("job.json variants must be an object of variant id to file name".into()));
    };
    let by_name = |name: &Value| plates.iter().find(|f| &f["name"] == name);
    let missing: Vec<String> = spec.values().filter(|n| by_name(n).is_none()).map(text).collect();
    if !missing.is_empty() {
        let why = format!("job.json variants name files that are not .gcode.3mf files in the folder: {}", missing.join(", "));
        return (Vec::new(), Some(why));
    }
    let files: Vec<Value> = spec.values().filter_map(by_name).cloned().collect();
    let rest: Vec<Unit> = plates.iter().filter(|f| !files.contains(f)).map(|f| single(f, false)).collect();
    let mut out = vec![Unit { files, variants: Some(spec.keys().cloned().collect()) }];
    out.extend(rest);
    (out, None)
}

fn body_of(target: &str, model: &str, meta: &Value) -> Value {
    let name: String = str_or(&meta["name"], "").chars().take(80).collect();
    json!({"target": target, "model": if target == "any" { model } else { "" }, "name": Some(name).filter(|n| !n.is_empty())})
}

fn peer_caller(peer: &Value) -> Caller {
    let name = text(&peer["name"]);
    Caller::new(&format!("peer:{}", text(&peer["peer"])), &name, &name, false)
}

/// The peer that a plate claims to be from; None when this host has no peers. A plate without a known peer is refused then.
fn peer_of(app: &App, meta: &Value) -> Taken<Option<Value>> {
    if app.peers.all().is_empty() {
        return Ok(None);
    }
    match meta["peer"].as_str().and_then(|p| app.peers.find(p)).filter(|_| meta["sig"].is_string()) {
        Some(peer) => Ok(Some(peer)),
        None => never("invalid signature: this host takes signed plates from its peers only"),
    }
}

/// Checks the bytes just downloaded, not what GitHub lists.
fn check_signature(peer: &Value, path: &Path, entry: &Value, folder: &str, meta: &Value) -> Taken<()> {
    let mut digest = Sha256::new();
    io::copy(&mut File::open(path)?, &mut digest)?;
    let (sha, field) = (format!("{:x}", digest.finalize()), |key: &str| str_or(&meta[key], ""));
    let signed = peers::plate_message(&text(&peer["peer"]), folder, &name_of(entry), &sha, &field("printer"), &field("name"));
    let Ok(signed) = signed else { return never("invalid signature") };
    if peers::verify(&text(&peer["secret"]), &signed, &field("sig")) {
        return Ok(());
    }
    never("invalid signature: it does not match the file and job.json")
}

fn signed_request(app: &App, b: &Value, id: &str) -> Option<Value> {
    let peer = app.peers.find(b["peer"].as_str()?)?;
    let (action, job, sig) = (b["action"].as_str()?, b["job_id"].as_str()?, b["sig"].as_str()?);
    let at = b["created_at"].as_i64().filter(|_| b["id"] == id)?;
    let signed = peers::request_message(&text(&peer["peer"]), id, action, job, &b["position"], at).ok()?;
    peers::verify(&text(&peer["secret"]), &signed, sig).then_some(peer)
}

/// (target, model): the printer of job.json (a local or a shared one), else its model, else the model in the G-code header.
fn target_of(app: &App, path: &Path, meta: &Value) -> Taken<(String, String)> {
    let serial = str_or(&meta["printer"], "");
    if !serial.is_empty() {
        if let Some(p) = app.registry.find(&serial) {
            return Ok((serial, text(&p["model"])));
        }
        if app.remotes.find(&json!(serial)).is_some() {
            let model = app.remotes.model(&json!(serial));
            return Ok((serial, model));
        }
        return never("unknown printer in job.json");
    }
    let want = Some(str_or(&meta["model"], "")).filter(|m| !m.is_empty()).or_else(|| gcode_guard::file_model(path)).unwrap_or_default();
    let models = app.registry.all().into_iter().map(|p| text(&p["model"]));
    match models.into_iter().find(|m| !want.is_empty() && gcode_guard::same_model(m, &want)) {
        Some(model) => Ok(("any".into(), model)),
        None => never(format!("no registered printer of model '{want}'")),
    }
}

/// Who the job belongs to, first match: the owner in job.json, the owner of the printer, then nobody (admin).
fn callers(app: &App, target: &str, model: &str, meta: &Value) -> Vec<Caller> {
    let named = app.find_user(&str_or(&meta["owner"], ""));
    let mut out: Vec<Caller> = named.into_iter().map(|(id, name)| Caller::new(&id, &name, "", false)).collect();
    let here = |p: &Value| if target == "any" { gcode_guard::same_model(&text(&p["model"]), model) } else { p["serial"] == target };
    if let Some(p) = app.registry.all().iter().find(|p| truthy(p.get("owner")) && here(p)) {
        let owner = text(&p["owner"]);
        let name = app.user(&owner).map_or(String::new(), |u| text(&u["name"]));
        out.push(Caller::new(&owner, &name, "", false));
    }
    out.push(Caller::new("", "", "Plates inbox", true));
    out
}

/// `add` for the first owner who may add jobs for the printer. A peer's job never falls back to another owner, or its grant rules
/// (approval, end date, condition) would not apply.
fn enqueue(app: &App, peer: Option<&Value>, target: (&str, &str), meta: &Value, add: impl Fn(&Caller) -> Res<Value>) -> Taken<()> {
    let owners = peer.map_or_else(|| callers(app, target.0, target.1, meta), |p| vec![peer_caller(p)]);
    for caller in &owners {
        match add(caller) {
            Err(e) if e.status == 403 && peer.is_none() => {}
            answer => return judged(answer).map(|_| ()),
        }
    }
    never("no owner may add jobs for this printer")
}

/// Printers that a peer has a grant on; a grant for all printers covers every printer.
fn shared_serials(app: &App) -> Vec<String> {
    let ids: HashSet<String> = app.peers.all().iter().map(|p| format!("peer:{}", text(&p["peer"]))).collect();
    let grants = app.access.grants.all();
    let granted: HashSet<String> = grants.iter().filter(|g| ids.contains(&text(&g["user_id"]))).map(|g| text(&g["printer"])).collect();
    let all: BTreeSet<String> = app.registry.all().iter().map(|p| text(&p["serial"])).collect();
    all.into_iter().filter(|s| granted.contains("*") || granted.contains(s)).collect()
}

fn owner_peer(job: &Value) -> Option<&str> {
    job["owner_user_id"].as_str()?.strip_prefix("peer:")
}

impl Inbox {
    pub fn new(data: &Path) -> io::Result<Self> {
        let options = options(data);
        let (taken_path, seen_path) = (data.join("plates_taken.json"), data.join("peer_requests.json"));
        // A damaged list is only a memo of old files.
        let list = |p: &Path| read_json(p, json!([])).ok().and_then(|v| v.as_array().cloned()).unwrap_or_default();
        let memory = Memory { taken: list(&taken_path), seen: list(&seen_path), ..Default::default() };
        let enabled = !options.token.is_empty() && peers::is_repo(&options.repo);
        Ok(Inbox { options, dir: data.join("plates-inbox"), taken_path, seen_path, enabled, memory: Mutex::new(memory) })
    }

    /// For the setup page; never the token.
    pub fn status(&self) -> Value {
        let m = self.memory.get();
        json!({"enabled": self.enabled, "repo": if self.enabled { &self.options.repo } else { "" }, "last_poll": m.last_poll,
               "last_error": m.last_error, "taken": m.taken.len()})
    }

    pub fn run(&self, app: &App, stop: &Event) {
        if !self.enabled {
            return log("plates inbox is off (no plates_token)");
        }
        log(&format!("plates inbox polls {} every {EVERY} s", self.options.repo));
        loop {
            self.poll(app);
            if stop.wait(EVERY) {
                return;
            }
        }
    }

    fn github<'a>(&'a self, app: &'a App) -> Repo<'a> {
        Repo { api: app.set.github.trim_end_matches('/'), name: &self.options.repo, token: &self.options.token }
    }

    fn fetch(&self, app: &App, entry: &Value, dest: &Path) -> Taken<()> {
        let mut from = self.github(app).blob(&entry["sha"])?.take(MAX_BYTES + 1);
        let size = io::copy(&mut from, &mut File::create(dest)?)?;
        if size > MAX_BYTES { never(format!("too large: over {} MB", MAX_BYTES >> 20)) } else { Ok(()) }
    }

    /// A small JSON object. A broken job.json does not block its plate: the defaults apply. GitHub's failure ends the folder.
    fn object(&self, app: &App, entry: Option<&Value>) -> Res<Value> {
        let Some(entry) = entry.filter(|e| size_of(e) <= MAX_META) else { return Ok(json!({})) };
        let mut raw = Vec::new();
        self.github(app).blob(&entry["sha"])?.take(MAX_BYTES).read_to_end(&mut raw)?;
        Ok(serde_json::from_slice(&raw).ok().filter(Value::is_object).unwrap_or_else(|| json!({})))
    }

    /// One pass over plates/. Returns the number of jobs added.
    pub fn poll(&self, app: &App) -> usize {
        if !self.enabled {
            return 0;
        }
        let now = wall();
        self.memory.get().last_poll = Some(now);
        let (mut added, mut errors) = (0, Vec::new());
        match self.github(app).list("plates") {
            Ok(folders) => {
                for d in folders.iter().filter(|d| d["type"] == "dir" && is_safe(&name_of(d))) {
                    let (name, sha) = (name_of(d), str_or(&d["sha"], ""));
                    if !sha.is_empty() && self.memory.get().rejected_dirs.get(&name) == Some(&sha) {
                        continue;
                    }
                    match self.folder(app, &name, &sha, &mut errors) {
                        Ok(n) => added += n,
                        Err(e) => errors.push(format!("plates/{name}: {e}")),
                    }
                }
            }
            Err(e) => errors.push(e.text),
        }
        if !app.peers.all().is_empty() {
            self.peers(app, now, &mut errors);
        }
        self.memory.get().last_error = errors.first().cloned();
        errors.iter().for_each(|e| log(&format!("plates inbox: {e}")));
        added
    }

    fn folder(&self, app: &App, id: &str, tree: &str, errors: &mut Vec<String>) -> Res<usize> {
        let mut files = self.github(app).list(&format!("plates/{id}"))?;
        files.retain(|f| f["type"] == "file");
        let is_plate = |f: &&Value| name_of(f).ends_with(SUFFIX) && is_safe(&name_of(f));
        let plates: Vec<Value> = files.iter().filter(is_plate).cloned().collect();
        if plates.is_empty() {
            return Ok(0); // an upload still in progress, or only job.json
        }
        let meta = self.object(app, files.iter().find(|f| f["name"] == "job.json"))?;
        let source = source_of(&files, &meta, id, errors);
        let (units, problem) = units(&plates, &meta);
        let (mut added, mut keep) = (0, problem.is_some());
        errors.extend(problem.map(|p| format!("plates/{id}: {p}")));
        for unit in units {
            let keys: Vec<String> = unit.files.iter().map(|f| format!("{id}/{}", name_of(f))).collect();
            let memos: Vec<(String, String)> = keys.iter().cloned().zip(unit.files.iter().map(|f| text(&f["sha"]))).collect();
            {
                let m = self.memory.get();
                if keys.iter().all(|k| m.taken.iter().any(|t| t == k)) {
                    continue;
                }
                if memos.iter().any(|k| m.rejected.contains(k)) {
                    keep = true;
                    continue;
                }
            }
            match self.add(app, &unit, &meta, id, source.as_ref()) {
                Ok(()) => {}
                Err(Refusal::Now(e)) => return Err(e),
                Err(Refusal::Never(why)) => {
                    self.memory.get().rejected.extend(memos);
                    self.note_refused(app, id, &name_of(&unit.files[0]), &meta, &why);
                    errors.push(format!("{}: {why}", keys[0]));
                    keep = true;
                    continue;
                }
            }
            let mut m = self.memory.get();
            m.taken.extend(keys.iter().map(|k| json!(k)));
            keep_last(&mut m.taken, TAKEN_KEEP);
            write_json(&self.taken_path, &json!(m.taken))?;
            added += 1;
            log(&format!("plates inbox: queued {}", keys.join(", ")));
        }
        if keep {
            if !tree.is_empty() {
                self.memory.get().rejected_dirs.insert(id.into(), tree.into());
            }
            return Ok(added);
        }
        for f in &files {
            // The folder disappears with its last file.
            if let Err(e) = self.github(app).delete(f) {
                errors.push(format!("{id}: {e} (taken, deleted at the next poll)"));
                break;
            }
        }
        Ok(added)
    }

    fn note_refused(&self, app: &App, folder: &str, file: &str, meta: &Value, why: &str) {
        let Some(peer) = meta["peer"].as_str().filter(|p| app.peers.find(p).is_some()) else { return };
        let mut m = self.memory.get();
        if !m.refused.iter().any(|r| r["folder"] == folder && r["file"] == file && r["error"] == why) {
            let at = wall() as i64;
            m.refused.push(json!({"folder": folder, "file": file, "peer": peer, "error": why, "at": at, "printer": meta["printer"]}));
            keep_last(&mut m.refused, KEEP_LISTED);
        }
    }

    /// Fetch and check the files of one job, then queue it.
    fn add(&self, app: &App, unit: &Unit, meta: &Value, folder: &str, source: Option<&Value>) -> Taken<()> {
        let peer = peer_of(app, meta)?;
        if peer.is_some() && unit.variants.is_some() {
            return never("a signed plate cannot have variants: plate review is not available for shared printers");
        }
        std::fs::create_dir_all(&self.dir)?;
        let work = tempfile::tempdir_in(&self.dir)?;
        let named = |entry: &Value, answer: Taken<()>| if unit.variants.is_some() { of_file(entry, answer) } else { answer };
        let path_of = |entry: &Value| work.path().join(name_of(entry));
        for entry in &unit.files {
            named(entry, too_large(entry))?;
            self.fetch(app, entry, &path_of(entry))?;
            if let Some(peer) = &peer {
                check_signature(peer, &path_of(entry), entry, folder, meta)?;
            }
            named(entry, judged(jobs::check_sliced(&path_of(entry))))?;
        }
        let first = path_of(&unit.files[0]);
        let (target, model) = target_of(app, &first, meta)?;
        for entry in &unit.files {
            let problems = gcode_guard::check(&path_of(entry), &model, true); // the guard that also runs at the print start
            if !problems.is_empty() {
                named(entry, never(problems.join(" ")))?;
            }
        }
        // A signature does not cover the model.
        let source = match source.filter(|_| peer.is_none()) {
            Some(entry) => {
                let path = work.path().join("source").join(name_of(entry));
                std::fs::create_dir(work.path().join("source"))?;
                self.fetch(app, entry, &path)?;
                Some(path)
            }
            None => None,
        };
        let mut body = body_of(&target, &model, meta);
        if let Some(ids) = &unit.variants {
            let variants = ids.iter().zip(&unit.files).map(|(id, f)| json!({"id": id, "file": path_of(f)}));
            body["variants"] = variants.collect::<Vec<_>>().into();
            body["default"] = json!(meta["default"].as_str());
        }
        enqueue(app, peer.as_ref(), (&target, &model), meta, |caller| {
            if unit.variants.is_some() {
                jobs::queue_review(app, caller, &body, true, source.as_deref())
            } else {
                jobs::queue_sliced(app, caller, &first, &body, None, source.as_deref())
            }
        })
    }

    // -- shared queue: requests and state.json --
    fn peers(&self, app: &App, now: f64, errors: &mut Vec<String>) {
        let serials = shared_serials(app);
        for serial in &serials {
            if let Err(e) = self.requests(app, serial, now, errors) {
                errors.push(format!("printers/{serial}/requests: {e}"));
            }
        }
        if serials.is_empty() {
            return;
        }
        let (host, starts) = (app.host_label(), app.queue().expected_starts(app));
        for serial in &serials {
            if let Err(e) = self.publish(app, serial, &serials, &host, &starts, now) {
                errors.push(format!("printers/{serial}/state.json: {e}"));
            }
        }
    }

    fn requests(&self, app: &App, serial: &str, now: f64, errors: &mut Vec<String>) -> Res<()> {
        for f in self.github(app).list(&format!("printers/{serial}/requests"))? {
            let name = name_of(&f);
            let is_id = |s: &&str| s.len() == 12 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
            let Some(id) = name.strip_suffix(".json").filter(is_id).filter(|_| f["type"] == "file") else { continue };
            if !self.memory.get().seen.iter().any(|s| s == id) {
                let body = self.object(app, Some(&f))?;
                if let Some(peer) = signed_request(app, &body, id) {
                    self.apply(app, serial, &peer, &body, now);
                    let mut m = self.memory.get();
                    m.seen.push(json!(id));
                    keep_last(&mut m.seen, TAKEN_KEEP);
                    write_json(&self.seen_path, &json!(m.seen))?;
                } else {
                    errors.push(format!("printers/{serial}/requests/{name}: ignored, not a signed request of a peer"));
                }
            }
            if let Err(e) = self.github(app).delete(&f) {
                errors.push(format!("{name}: {e} (applied, deleted at the next poll)"));
            }
        }
        Ok(())
    }

    /// The queue's own rules decide: a peer may cancel or move only its own jobs.
    fn apply(&self, app: &App, serial: &str, peer: &Value, b: &Value, now: f64) {
        let caller = peer_caller(peer);
        let (api, job) = (app.bound(&caller), text(&b["job_id"]));
        let done = match b["action"].as_str() {
            Some("cancel") => api.cancel(&job, false),
            Some("move") => match b["position"].as_i64().filter(|p| *p >= 0) {
                Some(position) => api.reorder(&job, position, Some(serial)),
                None => Err(Fail::bad("position must be a whole number from 0")),
            },
            _ => Err(Fail::bad("action must be cancel or move")),
        };
        let error = done.err().map(|e| e.text);
        let mut m = self.memory.get();
        m.results
            .push(json!({"id": b["id"], "peer": peer["peer"], "ok": error.is_none(), "error": error, "at": now as i64, "serial": serial}));
        keep_last(&mut m.results, KEEP_LISTED);
    }

    fn state(&self, app: &App, serial: &str, serials: &[String], host: &str, starts: &HashMap<String, f64>) -> Value {
        let p = app.registry.find(serial).unwrap_or_default();
        let v = app.printer_view(&p, Role::User);
        let here = |j: &Value| app.access.serials_of(j).iter().any(|s| s == serial);
        let mut mine = app.queue().jobs();
        mine.retain(|j| (is_waiting(j) || is_busy(j)) && here(j));
        let waiting: Vec<&Value> = mine.iter().filter(|j| is_waiting(j)).map(|j| &j["id"]).collect();
        let job = |j: &Value| {
            // The expected start is rounded to 5 minutes: it moves with the clock, and each change writes the file.
            let start = starts.get(&text(&j["id"])).map(|s| 300 * (s / 300.0).round_ties_even() as i64);
            json!({"id": j["id"], "name": j["name"], "state": j["state"], "owner_name": j["owner_name"], "peer": owner_peer(j),
                   "position": waiting.iter().position(|id| **id == j["id"]), "expected_start": start, "error": j["error"],
                   "grams": j["grams"], "print_seconds": j["print_seconds"]})
        };
        let past = app.queue().history();
        let done = past.iter().rev().filter(|j| owner_peer(j).is_some() && here(j)).take(KEEP_DONE).map(|j| {
            json!({"id": j["id"], "name": j["name"], "state": j["state"], "peer": owner_peer(j),
                   "finished_at": j["finished_at"].as_f64().map(|t| t as i64), "error": j["error"]})
        });
        let pick =
            |r: &Value, keys: &[&str]| -> Value { keys.iter().map(|k| (k.to_string(), r[*k].clone())).collect::<Map<_, _>>().into() };
        let m = self.memory.get();
        let results: Vec<Value> =
            m.results.iter().filter(|r| r["serial"] == serial).map(|r| pick(r, &["id", "peer", "ok", "error", "at"])).collect();
        let for_here = |r: &&Value| {
            let printer = str_or(&r["printer"], "");
            printer.is_empty() || printer == serial || !serials.contains(&printer)
        };
        let refused: Vec<Value> = m.refused.iter().filter(for_here).map(|r| pick(r, &["folder", "file", "peer", "error", "at"])).collect();
        json!({"v": 1, "host": host, "serial": serial, "name": p["name"], "model": p["model"], "nozzle": v["nozzle"]["diameter"],
               "plate_type": str_or(&p["plate_type"], ""), "online": v["online"] == true, "status": v["status"],
               "progress": v["progress"].as_f64().map(|p| 5 * (p / 5.0 + 0.5) as i64), "remaining_min": v["remaining_min"],
               "queue": mine.iter().map(job).collect::<Vec<_>>(), "done": done.collect::<Vec<_>>(), "requests": results, "rejected": refused})
    }

    /// Write a shared printer's state.json: a change at most once a minute, no change every 15 minutes.
    fn publish(&self, app: &App, serial: &str, serials: &[String], host: &str, starts: &HashMap<String, f64>, now: f64) -> Res<()> {
        let mut state = self.state(app, serial, serials, host, starts);
        let body = py::dumps(&state);
        let known = {
            let m = self.memory.get();
            let last = m.published.get(serial);
            if last.is_some_and(|l| now - l.at < if l.body == body { STATE_REFRESH } else { STATE_MIN_GAP }) {
                return Ok(());
            }
            last.map(|l| l.sha.clone())
        };
        let (github, path) = (self.github(app), format!("printers/{serial}/state.json"));
        state["updated_at"] = json!(now as i64);
        let data = state.to_string();
        let current = || Ok::<_, Fail>(github.contents(&path)?["sha"].take());
        let put = |sha: &Value| github.put(&path, "Druckwerk state", data.as_bytes(), sha);
        // A refusal can mean that the file changed on GitHub: its current id then.
        let sha = known.map_or_else(current, Ok).and_then(|sha| put(&sha)).or_else(|_| put(&current()?))?;
        self.memory.get().published.insert(serial.into(), Published { body, at: now, sha });
        Ok(())
    }
}
