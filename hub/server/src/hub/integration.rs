//! What the integration's entities show, per printer (contract: hub/API.md), and the integration's own routes.
use super::access::Role;
use super::app::{App, model_of};
use super::fail::{Fail, Res};
use super::queue::{is_dry, is_waiting};
use super::web::{Ask, ok};
use super::{actions, files, preview};
use crate::http::{Reply, unquote};
use crate::py::{self, str_or, text, truthy};
use crate::sync::Locked;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

type Picture = (Option<String>, Option<Arc<Vec<u8>>>);

/// Serial -> (key of the file, picture): drawn once per file version.
#[derive(Default)]
pub struct Previews(Mutex<HashMap<String, Picture>>);

/// These printers send JPEG frames, which WebRTC cannot carry.
pub fn sends_jpeg(model: &Value) -> bool {
    let model = str_or(model, "");
    model.starts_with("P1") || model.starts_with("A1")
}

pub fn light(status: &Value) -> Value {
    match status["lights"]["chamber_light"].as_str() {
        Some("on") => json!(true),
        Some("off") => json!(false),
        _ => Value::Null,
    }
}

fn base(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// The file of a print job, or the settings of a drying job.
fn what(job: &Value) -> String {
    let d = &job["dry"];
    if !is_dry(job) || !d.is_object() {
        return format!("File: {}", text(&job["file"]));
    }
    let id = d["ams_id"].as_i64().unwrap_or(0);
    let unit = if id < 128 { format!("AMS {}", id + 1) } else { "AMS HT".into() };
    format!("Dry {unit}, {}, {} C, {} h", str_or(&d["filament"], "any filament"), d["temp"], d["hours"])
}

impl App {
    pub fn file_list(&self) -> Arc<Value> {
        self.cached("files", 5.0, || Ok(json!(files::scan(&self.media_dir())))).unwrap_or_default()
    }

    /// The file of the job that the printer reports (its task name); the last sent file when it reports none.
    fn wanted_file(&self, last: Option<PathBuf>, task: &Value) -> Option<PathBuf> {
        let Some(task) = task.as_str().filter(|t| !["", "unknown", "unavailable"].contains(t)) else { return last };
        let named = |path: &str| base(path).strip_suffix(files::SUFFIX).unwrap_or(base(path)) == task;
        if last.as_ref().is_some_and(|l| named(&l.to_string_lossy())) {
            return last;
        }
        // Prefer the top-level copy when the name exists in several folders.
        let list = self.file_list();
        let hits = list.as_array().into_iter().flatten().filter_map(Value::as_str).filter(|f| named(f));
        hits.min_by_key(|f| f.matches('/').count()).map(|f| self.media_dir().join(f))
    }

    fn preview(&self, serial: &str, path: Option<&Path>) -> Picture {
        use std::os::unix::fs::MetadataExt;
        let stat = path.and_then(|p| Some((p, p.metadata().ok()?)));
        let key = stat.map(|(p, m)| format!("{}:{}", p.display(), i128::from(m.mtime()) * 1_000_000_000 + i128::from(m.mtime_nsec())));
        let have = self.previews.0.get().get(serial).filter(|h| h.0 == key).cloned();
        let png = have.unwrap_or_else(|| {
            let made = (key.clone(), key.as_ref().and(path).and_then(preview::plate_png).map(Arc::new));
            self.previews.0.get().insert(serial.into(), made.clone());
            made
        });
        let token = key.filter(|_| png.1.is_some()).map(|k| format!("{:x}", Sha256::digest(k))[..12].to_string());
        (token, png.1)
    }

    fn current_file(&self, serial: &str) -> Option<PathBuf> {
        let last = self.sender.result(serial)["last_path"].as_str().map(PathBuf::from);
        self.wanted_file(last, &self.status_now(serial)["task_name"])
    }

    /// The plate picture of the file that the printer works on.
    pub fn cover_png(&self, serial: &str) -> Option<Arc<Vec<u8>>> {
        self.preview(serial, self.current_file(serial).as_deref()).1
    }

    fn queue_items(&self, serial: &str) -> Vec<Value> {
        let jobs = self.queue().jobs();
        let here = jobs.iter().filter(|j| is_waiting(j) && (j["target"] == serial || j["printer"] == serial));
        let item = |j: &Value| {
            let approval = if j["state"] == "pending_approval" { " (needs approval)" } else { "" };
            let description = format!("{}\nOwner: {}{approval}", what(j), str_or(&j["owner_name"], "unknown"));
            json!({"uid": j["id"], "summary": text(&py::first(j, &["name"], j["file"].clone())), "description": description})
        };
        here.map(item).collect()
    }

    fn integration_state(&self) -> Value {
        let mut out = Map::new();
        let (_, listed) = self.listed_printers();
        for p in listed.as_array().into_iter().flatten().filter(|p| truthy(p.get("serial"))) {
            let serial = text(&p["serial"]);
            let r = self.sender.result(&serial);
            let path = self.current_file(&serial);
            let (token, _) = self.preview(&serial, path.as_deref());
            let online = is_online(p);
            let model = model_of(p);
            out.insert(
                serial.clone(),
                json!({
                    "name": str_or(&p["name"], &serial), "model": Some(model).filter(|m| !m.is_empty()),
                    "entities": {
                        "print_file": {"options": *self.file_list()},
                        "cloud_sender": {"state": r["result"], "attributes": {"account_email": p["email"], "last_file": r["last_file"],
                                         "last_time": r["last_time"], "last_error": r["last_error"]}},
                        "cloud_camera": {"online": online, "stream": online.then(|| format!("/api/camera/{serial}/live")),
                                         "transcode": sends_jpeg(&p["dev_product_name"]),
                                         "snapshot": format!("/api/integration/printers/{serial}/snapshot")},
                        "current_print": {"token": token, "file_path": path, "has_preview": token.is_some()},
                        "chamber_light": {"on": light(&self.status_now(&serial))},
                        "queue": {"items": self.queue_items(&serial)},
                    },
                }),
            );
        }
        json!({"manifest_revision": actions::revision(), "printers": out})
    }
}

fn is_online(listed: &Value) -> bool {
    truthy(listed["live"].get("cached"))
}

impl Ask<'_> {
    pub fn integration_get(&mut self, path: &[&str]) -> Res<Reply> {
        self.need_internal()?;
        match path {
            ["manifest"] => ok(actions::MANIFEST.clone()),
            ["state"] => ok(self.app.integration_state()),
            ["printers", serial, "image"] => match self.app.cover_png(serial) {
                Some(png) => Ok(Reply::bytes(200, png.to_vec(), "image/png")),
                None => Err(Fail::missing("no preview")),
            },
            // A placeholder while the printer is offline, as a fetch could only fail then.
            ["printers", serial, "snapshot"] => {
                let printers = self.app.bridge_printers();
                let printer = printers.iter().find(|p| p["serial"] == *serial).ok_or_else(|| Fail::missing("unknown printer"))?;
                if !is_online(printer) {
                    return Ok(Reply::bytes(200, include_bytes!("offline.jpg"), "image/jpeg"));
                }
                self.proxy(&format!("/api/camera/{serial}/snapshot"), "")
            }
            _ => Err(Fail::missing("not found")),
        }
    }

    pub fn integration_options(&mut self) -> Res<Reply> {
        self.need_internal()?;
        let body = self.json()?;
        ok(self.app.notifier.set_options(&body)?)
    }

    /// The act-as user must be an admin of the printer, as in the web UI.
    pub fn integration_post(&mut self, serial: &str, what: &str) -> Res<Reply> {
        self.need_internal()?;
        let rule = if what == "light" { "switch its light" } else { "re-read its AMS slots" };
        if self.act_as && self.app.role(&self.c, serial) != Some(Role::Admin) {
            return Err(Fail::rule(&format!("only an admin of the printer can {rule}")));
        }
        let body = self.json()?;
        if what == "light" {
            return ok(self.app.command(&format!("/api/light/{serial}"), json!({"on": on_of(&body)?}))?);
        }
        let slot = json!({"ams_id": body.get("ams_id").unwrap_or(&json!(0)), "slot_id": body["slot_id"]});
        ok(self.app.command(&format!("/api/rfid/{serial}"), slot)?)
    }

    pub fn files(&mut self) -> Res<Reply> {
        self.need_internal()?;
        ok(json!({"files": *self.app.file_list()}))
    }

    pub fn upload(&mut self, name: &str) -> Res<Reply> {
        self.need_internal()?;
        let overwrite = self.h.query("overwrite") == "1";
        let length = self.h.content_length().map_err(Fail::bad)?;
        ok(files::store(&self.app.media_dir(), &unquote(name), self.h, length, overwrite)?)
    }

    pub fn action(&mut self, name: &str, is_tool: bool) -> Res<Reply> {
        self.need_internal()?;
        let limit = if ["slice", "druckwerk_slice"].contains(&name) { 512 << 10 } else { super::web::BODY_MAX };
        let data = self.json_up_to(limit)?;
        ok(json!({"result": actions::run(self, name, &data, is_tool)?}))
    }
}

pub fn on_of(body: &Value) -> Res<bool> {
    body["on"].as_bool().ok_or_else(|| Fail::bad("Body must be {\"on\": true|false}."))
}
