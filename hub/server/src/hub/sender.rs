//! Send a print file to a printer through the bridge, and remember the result per printer.
use super::app::{App, model_of};
use super::fail::{Fail, Res};
use super::queue::SendFail;
use super::store::{read_json, wall, write_json};
use super::{files, gcode_guard};
use crate::py::{self, str_or, text, truthy};
use crate::sync::Locked;
use base64::{Engine, prelude::BASE64_STANDARD};
use chrono::{DateTime, SecondsFormat};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

const BUSY: [&str; 3] = ["RUNNING", "PAUSE", "PREPARE"];
/// Seconds; a large file plus the bridge's own work. The bridge gives up on the daemon after 280 s.
const SEND_TIMEOUT: f64 = 300.0;
const ADVANCED: [&str; 6] = ["flow_cali", "vibration_cali", "layer_inspect", "nozzle_offset_cali", "bed_type", "ext_change_assist"];

pub struct Sender {
    path: PathBuf,
    results: Mutex<Map<String, Value>>,
    /// Serial -> file name while the bridge call runs, for the progress steps.
    sending: Mutex<HashMap<String, String>>,
    /// Serial -> held from the busy check to the bridge's answer: one send per printer.
    printers: Mutex<HashMap<String, Arc<Mutex<()>>>>,
}

/// A refusal with its HTTP status. `unsure`: the file may have reached the printer, so it must not be sent again.
pub struct Refused {
    pub fail: Fail,
    pub unsure: bool,
}

impl From<Fail> for Refused {
    fn from(fail: Fail) -> Self {
        Refused { fail, unsure: false }
    }
}

impl From<Refused> for SendFail {
    fn from(e: Refused) -> Self {
        SendFail { text: e.fail.text, unsure: e.unsure }
    }
}

fn error_text(status: u16, body: &Value) -> String {
    let named = py::first(body, &["error", "message", "detail"], Value::Null);
    if named.is_null() { format!("Add-on answered HTTP {status}: {}", py::repr(body)) } else { text(&named) }
}

/// The action's "on" and "off"; the bridge takes true and false.
fn switch(value: &Value) -> Value {
    match value.as_str() {
        Some("on") => json!(true),
        Some("off") => json!(false),
        _ => value.clone(),
    }
}

impl Sender {
    pub fn new(data: &Path) -> io::Result<Self> {
        let path = data.join("sender.json");
        let results = read_json(&path, json!({}))?.as_object().cloned().unwrap_or_default();
        Ok(Sender { path, results: Mutex::new(results), sending: Mutex::default(), printers: Mutex::default() })
    }

    /// What the cloud sender sensor shows for a printer.
    pub fn result(&self, serial: &str) -> Value {
        let mut out = json!({"result": "idle", "last_file": null, "last_path": null, "last_time": null, "last_error": null});
        for (k, v) in self.results.get().get(serial).and_then(Value::as_object).into_iter().flatten() {
            out[k] = v.clone();
        }
        out
    }

    pub fn sending(&self, serial: &str) -> Option<String> {
        self.sending.get().get(serial).cloned()
    }

    #[cfg(debug_assertions)]
    pub fn test_set(&self, serial: &str, result: Option<Value>, sending: Option<String>) {
        if let Some(result) = result {
            self.results.get().insert(serial.into(), result);
        }
        match sending {
            Some(file) => _ = self.sending.get().insert(serial.into(), file),
            None => _ = self.sending.get().remove(serial),
        }
    }

    /// The last sent file of a printer stays on disk: the integration's picture reads it.
    pub fn is_last_sent(&self, path: &Path) -> bool {
        let sent: Vec<PathBuf> = self.results.get().values().filter_map(|r| r["last_path"].as_str().map(PathBuf::from)).collect();
        let path = files::realpath(path);
        sent.iter().any(|s| files::realpath(s) == path)
    }

    fn record(&self, serial: &str, file: &str, error: Option<&str>, path: Option<&Path>) -> Res<()> {
        let mut results = self.results.get();
        let entry = results.entry(serial).or_insert_with(|| json!({}));
        let at = DateTime::from_timestamp_micros((wall() * 1e6) as i64).unwrap_or_default();
        entry["result"] = json!(if error.is_some() { "error" } else { "sent" });
        entry["last_error"] = json!(error);
        entry["last_file"] = json!(file);
        entry["last_time"] = json!(at.to_rfc3339_opts(SecondsFormat::AutoSi, false));
        if let Some(path) = path {
            entry["last_path"] = json!(path);
        }
        Ok(write_json(&self.path, &Value::Object(results.clone()))?)
    }

    /// `data`: the fields of the print_file action. Returns the bridge's answer.
    pub fn print_file(&self, app: &App, data: &Value) -> Result<Value, Refused> {
        let serial = text(&py::first(data, &["serial", "device_id"], json!("")));
        if serial.is_empty() {
            return Err(Fail::bad("must contain at least one of device_id, serial.").into());
        }
        let lock = self.printers.get().entry(serial.clone()).or_default().clone();
        // An action and a queue start must not both reach one printer.
        let _one = match lock.try_lock() {
            Ok(guard) => guard,
            Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
            Err(_) => return Err(Fail::conflict(format!("Printer {serial} is already sending a file")).into()),
        };
        self.send(app, &serial, data)
    }

    fn send(&self, app: &App, serial: &str, data: &Value) -> Result<Value, Refused> {
        let roots = [app.set.media.clone(), PathBuf::from("/share"), app.set.share.clone()];
        let path = files::resolve(&text(&data["file"]), &app.media_dir(), &roots)?;
        let file = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let size = path.metadata().map_err(Fail::from)?.len();
        if size > files::MAX_UPLOAD {
            // The bridge would refuse the body; say it here, before the file is read.
            let limit = files::MAX_UPLOAD >> 20;
            return Err(Fail::new(413, format!("{file} is too large to send: {} MB, the limit is {limit} MB.", size >> 20)).into());
        }
        let printer = app.bridge_printers().into_iter().find(|p| p["serial"] == serial).unwrap_or_default();
        let status = str_or(&printer["print_status"], "").to_uppercase();
        if BUSY.contains(&status.as_str()) && !truthy(data.get("force")) {
            return Err(Fail::conflict(format!("Printer {serial} is {status}; refusing to send a new print")).into());
        }
        // force overrides only the busy check: a file that cannot load filament prints air.
        let or_true = |key: &str| data.get(key).cloned().unwrap_or(json!(true));
        let use_ams = or_true("use_ams");
        let problems = gcode_guard::check(&path, &model_of(&printer), truthy(Some(&use_ams)));
        if !problems.is_empty() {
            let text = format!("Refusing to send {file}: {}", problems.join(" "));
            self.record(serial, &file, Some(&text), None)?;
            return Err(Fail::conflict(text).into());
        }
        let content = std::fs::read(&path).map_err(Fail::from)?;
        let mut body = json!({"serial": serial, "filename": file, "file_b64": BASE64_STANDARD.encode(content),
                              "timelapse": data.get("timelapse").unwrap_or(&json!(false)), "use_ams": use_ams,
                              "bed_leveling": switch(&or_true("bed_leveling"))});
        for key in ADVANCED {
            if let Some(value) = data.get(key) {
                body[key] = switch(value);
            }
        }
        self.sending.get().insert(serial.into(), file.clone());
        let answer = app.bridge_json("POST", "/api/print", Some(&body), SEND_TIMEOUT);
        self.sending.get().remove(serial);
        let (status, answer) = match answer {
            Ok(answer) => answer,
            Err(e) => {
                let text = format!("Add-on not reachable: {}", e.text.trim_start_matches("bridge is not reachable: "));
                self.record(serial, &file, Some(&text), None)?;
                return Err(Refused { fail: Fail::new(502, text), unsure: true });
            }
        };
        if status == 200 && (answer["result"] == "sent" || answer["result"] == "success") {
            self.record(serial, &file, None, Some(&path))?;
            if truthy(body.get("use_ams")) {
                app.watchdog.started(serial, &file);
            }
            return Ok(answer);
        }
        let text = error_text(status, &answer);
        self.record(serial, &file, Some(&text), None)?;
        Err(Refused { fail: Fail::new(502, text), unsure: status == 504 })
    }
}
