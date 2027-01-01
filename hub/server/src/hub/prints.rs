//! The print history: the cloud's tasks with their Druckwerk job, their files, pictures and settings, and a print again.
use super::access::Role;
use super::app::App;
use super::fail::{Fail, Res};
use super::files::SUFFIX;
use super::jobs::{self, file_name, is_sliced_file};
use super::queue::is_dry;
use super::store::{log, wall};
use super::web::{self, Ask, ok};
use super::{history, slice_settings};
use crate::client;
use crate::http::{Reply, quote};
use crate::py::{self, str_or, text, truthy};
use crate::sync::Locked;
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

const COVER_MAX: u64 = 5 << 20;
/// Bytes of a sliced 3MF fetched from the cloud.
const FILE_MAX: u64 = 400 << 20;
const IMAGE_TYPES: [&str; 4] = ["image/png", "image/jpeg", "image/webp", "image/gif"];
/// Seconds before a failed cloud file is asked for again.
const MISS_TTL: f64 = 600.0;
/// Fetched cloud files kept: the newest ones, up to both limits.
const CLOUD_KEEP: usize = 20;
const CLOUD_MAX: u64 = 500 << 20;

/// What is known about the cloud's files of old prints, by task id.
#[derive(Default)]
pub struct CloudFiles {
    locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    misses: Mutex<HashMap<String, (f64, String)>>,
}

fn is_web(url: &str) -> bool {
    url.starts_with("http://") || url.starts_with("https://")
}

pub fn fetch_image(url: &str) -> Res<Reply> {
    let failed = |e: &str| Fail::new(502, format!("cover image: {e}"));
    if !is_web(url) {
        return Err(failed("not a web address"));
    }
    let answer = client::fetch(url, 15.0).map_err(|e| failed(&e))?;
    let ctype = answer.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("");
    let ctype = ctype.split(';').next().unwrap_or("").trim().to_lowercase();
    let mut data = Vec::new();
    answer.into_body().into_reader().take(COVER_MAX + 1).read_to_end(&mut data).map_err(|e| failed(&e.to_string()))?;
    if data.len() as u64 > COVER_MAX || !IMAGE_TYPES.contains(&ctype.as_str()) {
        return Err(failed("not an image or too large"));
    }
    Ok(Reply::bytes(200, data, ctype))
}

/// Download to `dest`; a failure leaves nothing.
pub fn fetch_file(url: &str, dest: &Path) -> Res<()> {
    let failed = |e: String| Fail::new(502, format!("cloud file: {e}"));
    if !is_web(url) {
        return Err(failed("not a web address".into()));
    }
    let dir = dest.parent().unwrap_or(Path::new("/"));
    std::fs::create_dir_all(dir)?;
    let mut part = tempfile::Builder::new().suffix(".part").tempfile_in(dir)?;
    let answer = client::fetch(url, 600.0).map_err(failed)?;
    let size = io::copy(&mut answer.into_body().into_reader().take(FILE_MAX + 1), &mut part).map_err(|e| failed(e.to_string()))?;
    if size > FILE_MAX {
        return Err(failed("too large".into()));
    }
    part.persist(dest).map_err(|e| failed(e.to_string()))?;
    Ok(())
}

/// "a b!c" as "a b_c": a name for a download.
fn safe_name(title: &str, also: &str) -> String {
    let mut out = String::new();
    for c in title.chars() {
        if c.is_ascii_alphanumeric() || also.contains(c) {
            out.push(c);
        } else if !out.ends_with('_') || also.contains('_') {
            out.push('_');
        }
    }
    out.trim_matches('_').to_string()
}

/// What Druckwerk still holds for a print: (path, name for the person).
#[derive(Default)]
struct Held {
    model: Option<(PathBuf, String)>,
    sliced: Option<(PathBuf, String)>,
}

impl App {
    /// The slicer's finished job of a print, while the slicer still has it.
    fn kept_slice(&self, item: &Value) -> Option<Value> {
        let job = self.slicer.job(item["job"]["slice_job"].as_str()?)?;
        Some(job).filter(|j| j["state"] == "done" && Path::new(&str_or(&j["result"], "")).is_file())
    }

    fn prune_cloud(&self, keep: &Path) -> io::Result<()> {
        let mut found = Vec::new();
        for entry in std::fs::read_dir(self.set.data.join("cloud"))?.flatten() {
            if let Some(stat) = entry.metadata().ok().filter(|_| file_name(&entry.path()).ends_with(SUFFIX)) {
                found.push((stat.modified()?, stat.len(), entry.path()));
            }
        }
        found.sort_by(|a, b| b.cmp(a));
        let mut total = 0;
        for (i, (_, size, path)) in found.iter().enumerate() {
            total += size;
            if path != keep && (i >= CLOUD_KEEP || total > CLOUD_MAX) {
                super::app::remove(path);
            }
        }
        Ok(())
    }

    /// The print's sliced file from the printer cloud, fetched once. The error says why there is none.
    pub fn cloud_file(&self, item: &Value) -> Res<PathBuf> {
        let id = text(&item["id"]);
        if item["source"] == "job" || id.is_empty() || id.len() > 19 || !id.bytes().all(|b| b.is_ascii_digit()) {
            return Err(Fail::bad("This print has no printer cloud task."));
        }
        let lock = self.cloud.locks.get().entry(id.clone()).or_default().clone();
        let _one = lock.get(); // a second request waits for the first download
        let dest = self.set.data.join("cloud").join(format!("{id}{SUFFIX}"));
        if dest.is_file() {
            // The files used last are the ones that stay.
            _ = std::fs::File::open(&dest).and_then(|f| f.set_modified(SystemTime::now()));
        } else {
            if let Some((_, why)) = self.cloud.misses.get().get(&id).filter(|m| wall() - m.0 < MISS_TTL) {
                return Err(Fail::bad(why.clone()));
            }
            if let Err(e) = self.fetch_task(item, &dest) {
                self.cloud.misses.get().insert(id, (wall(), e.text.clone()));
                return Err(e);
            }
        }
        self.prune_cloud(&dest)?;
        Ok(dest)
    }

    fn fetch_task(&self, item: &Value, dest: &Path) -> Res<()> {
        if !truthy(item.get("model_id")) || !truthy(item.get("profile_id")) {
            return Err(Fail::bad("The printer cloud record of this print has no file reference (modelId, profileId)."));
        }
        let part = |key: &str| quote(&text(&item[key]));
        let path = format!("/api/tasks/file?serial={}&model_id={}&profile_id={}", part("serial"), part("model_id"), part("profile_id"));
        let got = self.bridge("GET", &path, None, 30.0).and_then(|got| fetch_file(got["url"].as_str().unwrap_or(""), dest));
        got.map_err(|e| Fail::bad(format!("The printer cloud did not give the file ({e}).")))?;
        if slice_settings::read(dest).is_none() {
            super::app::remove(dest);
            return Err(Fail::bad("The printer cloud file has no slicing settings."));
        }
        Ok(())
    }

    fn held_files(&self, item: &Value) -> Held {
        let job = &item["job"];
        let mut out = Held::default();
        if let Some(path) = jobs::source_path(self, job) {
            // The name that the person knows: the stored one without its unique suffix.
            let name = text(&job["source_model"]);
            let (stem, kind) = name.rsplit_once('.').unwrap_or((&name, ""));
            let unique = stem.rsplit_once('_').filter(|(_, u)| u.len() == 6 && u.bytes().all(|b| b.is_ascii_hexdigit()));
            out.model = Some((path, format!("{}.{kind}", unique.map_or(stem, |u| u.0))));
        } else if let Some(slice) = job["slice_job"].as_str().and_then(|id| self.slicer.job(id)) {
            let path = PathBuf::from(str_or(&slice["model"], ""));
            let name = str_or(&slice["filename"], &file_name(&path));
            out.model = Some((path, file_name(Path::new(&name)))).filter(|m| m.0.is_file());
        }
        let shared = || Some(self.share_path(&job["file"])).filter(|p| truthy(job.get("file")) && p.is_file());
        let kept = self.kept_slice(item).map(|s| PathBuf::from(text(&s["result"])));
        if let Some(path) = kept.or_else(shared).or_else(|| self.cloud_file(item).ok()) {
            let title = text(&py::first(item, &["title"], py::first(job, &["name"], json!("print"))));
            let name: String = safe_name(&title, "._ -").chars().take(60).collect();
            out.sliced = Some((path, name + SUFFIX));
        }
        out
    }

    /// The newest camera frame of a print.
    fn item_frame(&self, item: &Value) -> Option<Value> {
        let start = item["started_at"].as_f64().filter(|t| *t != 0.0);
        let over = ["finished", "failed", "cancelled", "stopped"].iter().any(|s| item["status"] == *s);
        // The cloud's end time can be before start plus print time; the later one counts.
        let counted = start.zip(item["seconds"].as_f64().filter(|s| *s != 0.0)).map(|(at, s)| at + s);
        let ended = item["ended_at"].as_f64().filter(|t| *t != 0.0);
        let end = if over { ended.into_iter().chain(counted).reduce(f64::max).or(start) } else { None };
        let job = &item["job"];
        let names = history::names(&[&item["title"], &item["design_title"], &job["name"], &job["file"], &job["source"]]);
        self.frames.find(&text(&item["serial"]), start, end, &names)
    }

    /// Display name of the printer's owner.
    fn printer_owner(&self, serial: &str) -> Value {
        let id = self.registry.find(serial).map(|p| str_or(&p["owner"], "")).filter(|o| !o.is_empty());
        id.map_or(Value::Null, |id| json!(self.user(&id).map(|u| text(&u["name"])).filter(|n| !n.is_empty()).unwrap_or(id)))
    }
}

impl Ask<'_> {
    /// (items, serials without an answer): cloud tasks with their job, plus finished jobs that no task explains.
    fn prints_of(&self, who: &str, printer: &str) -> (Vec<Value>, Vec<String>) {
        let app = self.app;
        let is_asked = |serial: &str| printer.is_empty() || printer == serial;
        let mut shown = HashMap::new();
        let (mut tasks, mut unavailable) = (Vec::new(), Vec::new());
        for p in app.registry.all() {
            let serial = text(&p["serial"]);
            let Some(role) = app.role(&self.c, &serial).filter(|_| is_asked(&serial)) else { continue };
            match app.cloud_tasks(&serial) {
                Ok(list) => tasks.extend(list.as_array().cloned().unwrap_or_default()),
                Err(e) => {
                    log(&format!("history {serial}: {e}"));
                    unavailable.push(serial.clone());
                }
            }
            shown.insert(serial, (p, role));
        }
        let (jobs, past) = (app.queue().jobs(), app.queue().history());
        let started: Vec<Value> = jobs.into_iter().chain(past).filter(history::reached_printer).collect();
        let owned = history::attribute(&tasks, &started);
        let merged: HashSet<&Value> = owned.values().map(|j| &j["id"]).collect();
        let mut out = Vec::new();
        for t in &tasks {
            if let Some((p, role)) = shown.get(&text(&t["serial"])) {
                out.push((history::item(t, owned.get(&text(&t["id"])), p), Some(*role)));
            }
        }
        let snapshot = app.bound(&self.c).snapshot();
        for j in snapshot["history"].as_array().into_iter().flatten() {
            let is_final = j["state"].as_str().is_some_and(|s| history::FINAL.contains(&s));
            if merged.contains(&j["id"]) || !is_final || is_dry(j) || !is_asked(&super::app::serial_of(j)) {
                continue;
            }
            let serials = app.access.serials_of(j);
            let p = if let [one] = &serials[..] { app.registry.find(one) } else { None };
            out.push((history::job_item(j, p.as_ref()), app.access.best(app, &self.c, &serials)));
        }
        let mut owners = HashMap::<String, Value>::new();
        let mut items = Vec::new();
        for (mut item, role) in out {
            let user = str_or(&item["user_id"], "");
            // The filter is for admins; everyone else sees their own prints only.
            let fits = if role == Some(Role::Admin) {
                who.is_empty() || who == if user.is_empty() { "unknown" } else { &user }
            } else {
                item["user_id"] == self.c.user_id.as_str()
            };
            if !fits {
                continue;
            }
            if user.is_empty() {
                // Nobody started it here: the printer's owner is the closest answer.
                let serial = text(&item["serial"]);
                item["printer_owner"] = owners.entry(serial).or_insert_with_key(|s| app.printer_owner(s)).clone();
            }
            items.push(item);
        }
        let when = |i: &Value| i["when"].as_f64().unwrap_or(0.0);
        items.sort_by(|a, b| when(b).total_cmp(&when(a)));
        (items, unavailable)
    }

    /// One print as the caller may see it.
    fn print(&self, id: &str) -> Res<Value> {
        let items = self.prints_of("", "").0.into_iter().take(500);
        items.into_iter().find(|i| text(&i["id"]) == id).ok_or_else(|| Fail::missing("unknown history item"))
    }

    pub fn prints(&self) -> Res<Reply> {
        let limit = self.h.query("limit");
        let limit = if limit.is_empty() { Some(100) } else { limit.trim().parse::<f64>().ok().map(|n| n as i64) };
        let limit = limit.filter(|n| (1..=500).contains(n)).ok_or_else(|| Fail::bad("limit must be a number from 1 to 500"))?;
        let (mut items, unavailable) = self.prints_of(&self.h.query("user"), &self.h.query("printer"));
        items.truncate(limit as usize);
        for item in &mut items {
            let id = text(&item["id"]);
            // The cloud's picture would be cross-origin under the isolation headers, so the app serves it.
            if truthy(item.get("cover_url")) {
                item["cover_url"] = json!(format!("api/history/{id}/cover"));
            }
            if let Some(frame) = self.app.item_frame(item) {
                // The version changes the URL while a print still runs, so the browser may keep the picture.
                let version = frame["last"].as_f64().unwrap_or(0.0) as i64;
                item["frame_url"] = json!(format!("api/history/{id}/frame?v={version}"));
            }
        }
        ok(json!({"items": items, "unavailable": unavailable}))
    }

    pub fn print_frame(&self, id: &str) -> Res<Reply> {
        let path = self.app.item_frame(&self.print(id)?).map(|f| self.app.frames.path(&f)).filter(|p| p.is_file());
        let path = path.ok_or_else(|| Fail::missing("no camera frame for this print"))?;
        web::send_file(self.h, &path, "image/jpeg", "private, max-age=86400")
    }

    pub fn print_cover(&self, id: &str) -> Res<Reply> {
        let item = self.print(id)?;
        let url = Some(str_or(&item["cover_url"], "")).filter(|u| !u.is_empty());
        fetch_image(&url.ok_or_else(|| Fail::missing("no cover image for this print"))?)
    }

    /// The picture of the current print: the plate of the sent file, else the cloud's cover of the newest task of that name.
    pub fn cover(&self, serial: &str) -> Res<Reply> {
        self.printer(serial)?;
        if let Some(png) = self.app.cover_png(serial) {
            return Ok(Reply::bytes(200, png.to_vec(), "image/png"));
        }
        let task = &self.app.status_now(serial)["task_name"];
        let wanted = history::names(&[task]);
        let tasks = self.app.cloud_tasks(serial).unwrap_or_default();
        let named = |t: &&Value| truthy(t.get("cover_url")) && !history::names(&[&t["title"], &t["design_title"]]).is_disjoint(&wanted);
        let at = |t: &Value| t["started_at"].as_f64().unwrap_or(0.0);
        let newest = tasks.as_array().into_iter().flatten().filter(named).max_by(|a, b| at(a).total_cmp(&at(b)));
        fetch_image(&text(&newest.ok_or_else(|| Fail::missing("no cover image for this print"))?["cover_url"]))
    }

    /// The source model, else the sliced file; ?kind=sliced asks for the sliced one.
    pub fn print_file(&self, id: &str) -> Res<Reply> {
        let held = self.app.held_files(&self.print(id)?);
        let model = held.model.filter(|_| self.h.query("kind") != "sliced");
        let (path, _) = model.or(held.sliced).ok_or_else(|| Fail::missing("no stored file for this print"))?;
        web::send_file(self.h, &path, "application/octet-stream", "no-store")
    }

    pub fn print_gcode(&self, id: &str) -> Res<Reply> {
        let sliced = self.app.held_files(&self.print(id)?).sliced;
        self.send_gcode(sliced.as_ref().map(|s| s.0.as_path()))
    }

    /// The objects on the plate as [{id, name}]: the ids that the printer takes to skip an object.
    pub fn print_objects(&self, id: &str) -> Res<Reply> {
        let none = || Fail::missing("no file for this print");
        let sliced = self.app.held_files(&self.print(id)?).sliced.ok_or_else(none)?;
        ok(json!({"objects": slice_settings::objects(&sliced.0).map_err(|_| none())?}))
    }

    pub fn print_settings(&self, id: &str) -> Res<Reply> {
        let (app, item) = (self.app, self.print(id)?);
        let keep = [
            "title",
            "design_title",
            "status_code",
            "plate",
            "seconds",
            "grams",
            "started_at",
            "ended_at",
            "model_id",
            "profile_id",
            "design_id",
        ];
        let has = |k: &&&str| !item[**k].is_null() && item[**k] != "";
        let task: Map<String, Value> = keep.iter().filter(has).map(|k| (k.to_string(), item[*k].clone())).collect();
        let mut out = json!({"available": false, "source": null, "reason": "", "can_reprint": false, "task": task, "groups": [],
                             "all": [], "plate": {}, "slicer": null});
        let job_id = item["job"]["id"].as_str();
        // A damaged file counts as not saved: the next source answers.
        let saved = |id: &str| std::fs::read(app.settings_path(id)).ok().and_then(|d| serde_json::from_slice::<Value>(&d).ok());
        let mut path = None;
        let found = if let Some(slice) = app.kept_slice(&item) {
            let result = PathBuf::from(text(&slice["result"]));
            if let Some(id) = job_id {
                app.save_settings(id, &result)?;
            }
            let parsed = slice_settings::read(&result);
            path = Some(result);
            parsed.map(|p| (p, "slice"))
        } else if let Some(parsed) = job_id.and_then(saved) {
            Some((parsed, "saved"))
        } else {
            match app.cloud_file(&item) {
                Ok(file) => {
                    let parsed = slice_settings::read(&file);
                    path = Some(file);
                    parsed.map(|p| (p, "cloud"))
                }
                Err(e) => {
                    out["reason"] = json!(e.text);
                    None
                }
            }
        };
        if let Some((parsed, source)) = found {
            out.as_object_mut().expect("an object").extend(parsed.as_object().cloned().unwrap_or_default());
            out["available"] = json!(true);
            out["source"] = json!(source);
            out["can_reprint"] = json!(path.is_some_and(|p| is_sliced_file(&p)));
        }
        let held = app.held_files(&item);
        out["preview"] = json!(held.sliced.as_ref().is_some_and(|s| is_sliced_file(&s.0)));
        let kind = if held.model.is_some() { "model" } else { "sliced" };
        out["download"] = held.model.or(held.sliced).map_or(Value::Null, |(_, name)| json!({"kind": kind, "name": name}));
        ok(out)
    }

    /// The same file as a new job: the print's target and options unless the body names others.
    pub fn print_again(&mut self, id: &str) -> Res<Reply> {
        let item = self.print(id)?;
        let b = self.json()?;
        let (app, job) = (self.app, &item["job"]);
        let pick = |key: &str| py::first(&b, &[key], job[key].clone());
        let mut body = json!({"target": py::first(&b, &["target"], py::first(job, &["printer", "target"], item["serial"].clone())),
                              "options": pick("options"), "name": py::first(&b, &["name"], py::first(job, &["name"], item["title"].clone()))});
        if pick("target") == "any" {
            body["model"] = pick("model");
        }
        let source = jobs::source_path(app, job);
        if let Some(slice) = app.kept_slice(&item) {
            self.own_slice(&text(&slice["id"]))?;
            return ok(jobs::queue_slice(app, &self.c, &slice, &body, source.as_deref())?);
        }
        let none = |e: Fail| Fail::conflict(format!("No stored file for this print: {e} Slice the model again."));
        let path = app.cloud_file(&item).map_err(none)?;
        if !is_sliced_file(&path) {
            return Err(Fail::conflict("The cloud file is not sliced. Slice the model again."));
        }
        let stem: String = safe_name(&str_or(&item["title"], ""), "-").chars().take(40).collect();
        let shown = format!("{}{SUFFIX}", if stem.is_empty() { "print" } else { &stem });
        ok(jobs::queue_sliced(app, &self.c, &path, &body, Some(&shown), source.as_deref())?)
    }

    /// The settled prints that used one spool.
    pub fn spool_prints(&self, spool: &str) -> Res<Reply> {
        let mut items = Vec::new();
        for mut item in self.prints_of("", "").0.into_iter().take(500) {
            let used = item["job"]["spools_used"].as_array().into_iter().flatten().filter(|u| text(&u["spool_id"]) == spool);
            let grams: Vec<f64> = used.map(|u| u["grams"].as_f64().unwrap_or(0.0)).collect();
            if !grams.is_empty() {
                item["spool_grams"] = json!(grams.iter().sum::<f64>());
                items.push(item);
            }
        }
        ok(json!({"items": items}))
    }
}
