//! Shared printers of other installs, the peer side of hub/SHARED_QUEUE.md.
//!
//! A remote is a host's plates repository plus this install's pairing. Every 60 s the poller reads the host's state.json of
//! each shared printer. A plate that is sent, and a cancel or move that is asked for, is a signed write into that repository.
use super::fail::{Fail, Res};
use super::github::Repo;
use super::peers::{decode_code, plate_message, request_message, sign};
use super::queue::token_hex;
use super::registry::Registry;
use super::store::{log, read_json, wall, write_json};
use super::web::is_serial;
use crate::py::{self, str_or, text};
use crate::sync::{Event, Locked};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

const EVERY: f64 = 60.0;
/// A sent plate or request is dropped after this, seen or not.
const DAY: f64 = 24.0 * 3600.0;
pub const MAX_BYTES: u64 = 100 << 20;

#[derive(Default)]
struct State {
    items: Vec<Value>,
    sent: Vec<Value>,
    asked: Vec<Value>,
    /// Repository -> serial -> {"state", "read_at"}: the last good read, kept while GitHub does not answer.
    seen: HashMap<String, Map<String, Value>>,
    errors: HashMap<String, String>,
    polled: HashMap<String, f64>,
}

pub struct Remotes {
    path: PathBuf,
    sent_path: PathBuf,
    api: String,
    registry: Arc<Registry>,
    state: Mutex<State>,
}

/// GitHub's refusal as the app's answer: its own status would mislead the page.
fn upstream(e: Fail) -> Fail {
    Fail::new(502, e.text)
}

fn pick(of: &Value, keys: &[&str]) -> Value {
    keys.iter().map(|k| (k.to_string(), of[*k].clone())).collect::<Map<_, _>>().into()
}

/// The host's answer shows the plate: rejected by its folder, or as a job of this peer with its name that is new since.
fn answered(sent: &Value, host: &Value, peer: &Value, claimed: &mut HashSet<String>) -> bool {
    let list = |key: &str| host[key].as_array().into_iter().flatten();
    if list("rejected").any(|r| r["folder"] == sent["folder"]) {
        return true;
    }
    let known = |id: &Value| sent["known"].as_array().is_some_and(|k| k.contains(id));
    let mut jobs = list("queue").chain(list("done")).filter(|j| &j["peer"] == peer && j["name"] == sent["name"] && !known(&j["id"]));
    jobs.any(|j| claimed.insert(text(&j["id"])))
}

impl State {
    fn host(&self, repo: &Value, serial: &Value) -> Value {
        self.seen.get(&text(repo)).and_then(|s| s.get(&text(serial))).map_or(Value::Null, |e| e["state"].clone())
    }

    fn peer(&self, repo: &Value) -> Value {
        self.items.iter().find(|r| &r["repo"] == repo).map_or(Value::Null, |r| r["peer"].clone())
    }

    /// For the page: without the token and the secret.
    fn view(&self, r: &Value) -> Value {
        let repo = text(&r["repo"]);
        let mut out = pick(r, &["repo", "host", "peer", "added_at"]);
        out["last_poll"] = json!(self.polled.get(&repo));
        out["last_error"] = json!(self.errors.get(&repo));
        out["printers"] = json!(self.seen.get(&repo).map_or(0, Map::len));
        out
    }
}

fn repo_of<'a>(api: &'a str, remote: &'a Value) -> Repo<'a> {
    Repo { api, name: remote["repo"].as_str().unwrap_or(""), token: remote["token"].as_str().unwrap_or("") }
}

impl Remotes {
    pub fn new(data: &Path, registry: Arc<Registry>, api: &str) -> io::Result<Self> {
        let (path, sent_path) = (data.join("remotes.json"), data.join("remote_sent.json"));
        let list = |v: &Value| v.as_array().cloned().unwrap_or_default();
        let kept = read_json(&sent_path, json!({}))?;
        let items = list(&read_json(&path, json!([]))?);
        let state = State { items, sent: list(&kept["sent"]), asked: list(&kept["asked"]), ..Default::default() };
        Ok(Remotes { path, sent_path, api: api.trim_end_matches('/').into(), registry, state: Mutex::new(state) })
    }

    fn save_sent(&self, state: &State) -> Res<()> {
        Ok(write_json(&self.sent_path, &json!({"sent": state.sent, "asked": state.asked}))?)
    }

    pub fn add(&self, code: &Value, token: &Value) -> Res<Value> {
        let mut remote = decode_code(code)?;
        let token = str_or(token, "").trim().to_string();
        if token.is_empty() {
            return Err(Fail::bad("a GitHub token is required"));
        }
        let repo = text(&remote["repo"]);
        if self.state.get().items.iter().any(|r| r["repo"] == repo.as_str()) {
            return Err(Fail::bad("this repo is already connected"));
        }
        remote["token"] = json!(token);
        remote["added_at"] = json!(wall() as i64);
        let info = repo_of(&self.api, &remote).call("GET", "", None);
        let info = info.map_err(|e| Fail::bad(format!("the token cannot read {repo}: {e}")))?;
        if info["permissions"]["push"] == false {
            return Err(Fail::bad(format!("the token needs contents write access to {repo}")));
        }
        {
            let mut state = self.state.get();
            state.items.push(remote.clone());
            write_json(&self.path, &json!(state.items))?;
        }
        self.poll_one(&remote);
        Ok(self.state.get().view(&remote))
    }

    /// `key`: the repository or the position in the list.
    pub fn remove(&self, key: &str) -> Res<()> {
        let mut state = self.state.get();
        let at = state.items.iter().position(|r| r["repo"] == key).or_else(|| key.parse().ok().filter(|i| *i < state.items.len()));
        let gone = state.items.remove(at.ok_or_else(|| Fail::missing("no such remote"))?);
        write_json(&self.path, &json!(state.items))?;
        let repo = text(&gone["repo"]);
        state.seen.remove(&repo);
        state.errors.remove(&repo);
        state.sent.retain(|s| s["repo"] != gone["repo"]);
        state.asked.retain(|a| a["repo"] != gone["repo"]);
        self.save_sent(&state)
    }

    pub fn views(&self) -> Vec<Value> {
        let state = self.state.get();
        state.items.iter().map(|r| state.view(r)).collect()
    }

    // -- reading --
    pub fn run(&self, stop: &Event) {
        loop {
            self.poll();
            if stop.wait(EVERY) {
                return;
            }
        }
    }

    pub fn poll(&self) {
        let items = self.state.get().items.clone();
        items.iter().for_each(|r| self.poll_one(r));
    }

    fn poll_one(&self, remote: &Value) {
        let repo = text(&remote["repo"]);
        match self.read(remote) {
            Ok(seen) => {
                let mut state = self.state.get();
                state.seen.insert(repo.clone(), seen);
                state.errors.remove(&repo);
                state.polled.insert(repo, wall());
            }
            Err(e) => {
                log(&format!("remote {repo}: {e}"));
                self.state.get().errors.insert(repo, e.text);
            }
        }
        self.settle();
    }

    fn read(&self, remote: &Value) -> Res<Map<String, Value>> {
        let (github, repo) = (repo_of(&self.api, remote), text(&remote["repo"]));
        let old = self.state.get().seen.get(&repo).cloned().unwrap_or_default();
        let mut seen = Map::new();
        for entry in github.list("printers")? {
            let serial = str_or(&entry["name"], "");
            if entry["type"] != "dir" || !is_serial(&serial) {
                continue;
            }
            let read = github.file(&format!("printers/{serial}/state.json")).and_then(|raw| {
                let Some(raw) = raw else { return Ok(None) };
                let state: Value = serde_json::from_slice(&raw).map_err(|e| Fail::bad(e.to_string()))?;
                let fine = state["v"] == 1 && state["serial"] == serial.as_str();
                if fine { Ok(Some(state)) } else { Err(Fail::bad("not a version 1 state.json of this printer")) }
            });
            let read = read.unwrap_or_else(|e| {
                log(&format!("remote {repo} {serial}: {e}"));
                None
            });
            if let Some(entry) = read.map(|s| json!({"state": s, "read_at": wall()})).or_else(|| old.get(&serial).cloned()) {
                seen.insert(serial, entry);
            }
        }
        Ok(seen)
    }

    /// Drop sent plates and requests that the host's state.json answers, and those older than a day.
    fn settle(&self) {
        let (now, mut claimed) = (wall(), HashSet::new());
        let mut state = self.state.get();
        let young = |v: &Value, key: &str| now - v[key].as_f64().unwrap_or(0.0) < DAY;
        let waits =
            |s: &&Value| young(s, "sent_at") && !answered(s, &state.host(&s["repo"], &s["serial"]), &state.peer(&s["repo"]), &mut claimed);
        let sent: Vec<Value> = state.sent.iter().filter(waits).cloned().collect();
        let open = |a: &&Value| {
            let host = state.host(&a["repo"], &a["serial"]);
            young(a, "created_at") && !host["requests"].as_array().into_iter().flatten().any(|x| x["id"] == a["id"])
        };
        let asked: Vec<Value> = state.asked.iter().filter(open).cloned().collect();
        if sent.len() != state.sent.len() || asked.len() != state.asked.len() {
            (state.sent, state.asked) = (sent, asked);
            if let Err(e) = self.save_sent(&state) {
                log(&format!("remotes: {e}"));
            }
        }
    }

    pub fn printers(&self) -> Vec<Value> {
        self.settle();
        let state = self.state.get();
        let mut out = Vec::new();
        for r in &state.items {
            for (serial, entry) in state.seen.get(&text(&r["repo"])).into_iter().flatten() {
                if self.registry.find(serial).is_some() {
                    continue;
                }
                let mine = |list: &[Value], keys: &[&str]| {
                    let of = list.iter().filter(|x| x["repo"] == r["repo"] && x["serial"] == serial.as_str());
                    of.map(|x| pick(x, keys)).collect::<Vec<_>>()
                };
                out.push(json!({
                    "host": r["host"], "repo": r["repo"], "peer": r["peer"], "serial": serial, "state": entry["state"],
                    "read_at": entry["read_at"], "error": state.errors.get(&text(&r["repo"])),
                    "sent": mine(&state.sent, &["folder", "name", "sent_at"]),
                    "requests": mine(&state.asked, &["id", "action", "job_id", "position", "created_at"]),
                }));
            }
        }
        out
    }

    /// The remote that has a shared printer with this serial; none for a printer of this install.
    pub fn find(&self, serial: &Value) -> Option<Value> {
        let serial = serial.as_str().filter(|s| self.registry.find(s).is_none())?;
        let state = self.state.get();
        state.items.iter().find(|r| state.seen.get(&text(&r["repo"])).is_some_and(|s| s.contains_key(serial))).cloned()
    }

    pub fn model(&self, serial: &Value) -> String {
        self.find(serial).map(|r| str_or(&self.state.get().host(&r["repo"], serial)["model"], "")).unwrap_or_default()
    }

    // -- writing --
    /// Push a sliced file to the host as a signed plate: the plate and its job.json in one commit.
    pub fn send(&self, path: &Path, serial: &Value, name: &Value) -> Res<Value> {
        let remote = self.find(serial).ok_or_else(|| Fail::bad("unknown shared printer"))?;
        if path.metadata()?.len() > MAX_BYTES {
            return Err(Fail::bad(format!("too large: the limit is {} MB", MAX_BYTES >> 20)));
        }
        let data = std::fs::read(path)?;
        let name: String = str_or(name, "").split_whitespace().collect::<Vec<_>>().join(" ").chars().take(80).collect();
        let name = if name.is_empty() { "print".to_string() } else { name };
        let words: Vec<&str> = name.split(|c: char| !(c.is_ascii_alphanumeric() || "_-".contains(c))).filter(|w| !w.is_empty()).collect();
        let stem: String = words.join("_").trim_matches('_').chars().take(60).collect();
        let file = format!("{}.gcode.3mf", if stem.is_empty() { "print" } else { &stem });
        let (folder, peer, serial_text) = (token_hex(6), text(&remote["peer"]), text(serial));
        let digest = format!("{:x}", Sha256::digest(&data));
        let signed = plate_message(&peer, &folder, &file, &digest, &serial_text, &name)?;
        let meta = json!({"printer": serial, "name": name, "peer": peer, "sig": sign(&text(&remote["secret"]), &signed)});
        let host = self.state.get().host(&remote["repo"], serial);
        let jobs = ["queue", "done"].iter().flat_map(|k| host[*k].as_array().into_iter().flatten());
        let known: Vec<Value> = jobs.filter(|j| j["name"] == name.as_str()).map(|j| j["id"].clone()).collect();
        let files = [(format!("plates/{folder}/{file}"), data), (format!("plates/{folder}/job.json"), py::dumps(&meta))];
        repo_of(&self.api, &remote).commit(&files, &format!("Druckwerk plate {folder}")).map_err(upstream)?;
        let mut state = self.state.get();
        state
            .sent
            .push(json!({"folder": folder, "repo": remote["repo"], "serial": serial, "name": name, "known": known, "sent_at": wall()}));
        let extra = state.sent.len().saturating_sub(50);
        state.sent.drain(..extra);
        self.save_sent(&state)?;
        Ok(json!({"remote": true, "folder": folder, "printer": serial, "host": remote["host"], "name": name}))
    }

    /// Write a signed cancel or move request; the host deletes it after it applied it.
    pub fn request(&self, serial: &str, action: &str, job: &str, position: &Value) -> Res<Value> {
        let remote = self.find(&json!(serial)).ok_or_else(|| Fail::bad("unknown shared printer"))?;
        let position = if action == "move" { position.clone() } else { Value::Null };
        if action == "move" && position.as_u64().is_none() {
            return Err(Fail::bad("position must be a whole number from 0"));
        }
        let (id, at) = (token_hex(6), wall() as i64);
        let signed = request_message(&text(&remote["peer"]), &id, action, job, &position, at)?;
        let body = json!({"id": id, "peer": remote["peer"], "action": action, "job_id": job, "position": position, "created_at": at,
                          "sig": sign(&text(&remote["secret"]), &signed)});
        let path = format!("printers/{serial}/requests/{id}.json");
        repo_of(&self.api, &remote).put(&path, &format!("Druckwerk request {id}"), &py::dumps(&body), &Value::Null).map_err(upstream)?;
        let mut state = self.state.get();
        state.asked.push(json!({"id": id, "repo": remote["repo"], "serial": serial, "action": action, "job_id": job, "position": position,
                                "created_at": at}));
        let extra = state.asked.len().saturating_sub(50);
        state.asked.drain(..extra);
        self.save_sent(&state)?;
        Ok(json!({"id": id}))
    }
}
