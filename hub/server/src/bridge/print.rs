//! Print start: checks the request, sends the file to the daemon and settles what happened when the call was cut.
use super::accounts::{Account, owner};
use super::config::cfg;
use super::{Fail, bad, log};
use crate::client::{Answer, Upstream, call};
use crate::http::{JSON, Reply};
use crate::py;
use crate::sync::{Locked, now};
use base64::Engine;
use base64::engine::{GeneralPurpose, GeneralPurposeConfig};
use serde_json::{Map, Value, json};
use std::sync::Arc;

/// The hub takes uploads up to this size (src/hub/files.rs MAX_UPLOAD); the body carries them as base64.
const UPLOAD_MAX: u64 = 64 * 1024 * 1024;
pub const MAX_BODY: u64 = UPLOAD_MAX * 4 / 3 + 4096;
const BASE64: GeneralPurpose =
    GeneralPurpose::new(&base64::alphabet::STANDARD, GeneralPurposeConfig::new().with_decode_allow_trailing_bits(true));

/// gcode_state of a printer that has the job, and of one that has not.
const TAKEN: [&str; 4] = ["PREPARE", "SLICING", "RUNNING", "PAUSE"];
const IDLE: [&str; 3] = ["IDLE", "FINISH", "FAILED"];
const BED_TYPES: [&str; 7] = ["auto", "cool_plate", "eng_plate", "hot_plate", "textured_plate", "supertack_plate", "3d_effect_plate"];

/// Options of the vendor slicer's print dialog that take true, false or "auto".
enum Tri {
    On,
    Off,
    Auto,
}

fn tri(body: &Value, key: &str, default: Tri) -> Result<Tri, Fail> {
    match body.get(key) {
        None => Ok(default),
        Some(Value::Bool(true)) => Ok(Tri::On),
        Some(Value::Bool(false)) => Ok(Tri::Off),
        Some(Value::String(s)) if s == "auto" => Ok(Tri::Auto),
        Some(_) => bad(format!("{key} must be true, false or \"auto\".")),
    }
}

fn flag(body: &Value, key: &str, default: bool) -> Result<bool, Fail> {
    match body.get(key) {
        None => Ok(default),
        Some(v) => v.as_bool().map_or_else(|| bad(format!("{key} must be true or false.")), Ok),
    }
}

/// The daemon gets the slicer's pair: the bool is true only for "on", and the integer (0 off, 1 on, 2 auto) goes in auto_*.
/// Extra keys are left out at their default, so an older daemon gets the payload it always got.
fn options(body: &Value) -> Result<Map<String, Value>, Fail> {
    let mut p = Map::new();
    for (key, auto_key) in [("bed_leveling", "auto_bed_leveling"), ("flow_cali", "auto_flow_cali")] {
        let v = tri(body, key, Tri::On)?;
        p.insert(key.into(), matches!(v, Tri::On).into());
        if matches!(v, Tri::Auto) {
            p.insert(auto_key.into(), 2.into());
        }
    }
    for (key, default) in [("vibration_cali", true), ("timelapse", false), ("use_ams", true)] {
        p.insert(key.into(), flag(body, key, default)?.into());
    }
    match tri(body, "nozzle_offset_cali", Tri::Off)? {
        Tri::Off => None,
        Tri::On => p.insert("auto_offset_cali".into(), 1.into()),
        Tri::Auto => p.insert("auto_offset_cali".into(), 2.into()),
    };
    if flag(body, "layer_inspect", false)? {
        p.insert("layer_inspect".into(), true.into());
    }
    match body.get("bed_type").map_or(Some("auto"), Value::as_str).filter(|b| BED_TYPES.contains(b)) {
        None => return bad(format!("bed_type must be one of: {}.", BED_TYPES.join(", "))),
        Some("auto") => {}
        Some(bed) => {
            p.insert("bed_type".into(), bed.into());
        }
    }
    if flag(body, "ext_change_assist", false)? {
        p.insert("ext_change_assist".into(), true.into());
    }
    Ok(p)
}

/// The form body and its content type.
fn multipart(filename: &str, file: &[u8], params: &str) -> (Vec<u8>, String) {
    let boundary = format!("druckwerk-{:032x}", u128::from_be_bytes(random()));
    let name = filename.replace(['"', '\r', '\n'], "_"); // the name must not end its header
    let mut out = Vec::with_capacity(file.len() + params.len() + 1024);
    out.extend(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{name}\"\r\nContent-Type: application/octet-stream\r\n\r\n").bytes());
    out.extend(file);
    out.extend(format!("\r\n--{boundary}\r\nContent-Disposition: form-data; name=\"params\"\r\nContent-Type: application/json\r\n\r\n{params}\r\n--{boundary}--\r\n").bytes());
    (out, format!("multipart/form-data; boundary={boundary}"))
}

fn random<const N: usize>() -> [u8; N] {
    let mut bytes = [0; N];
    let source = std::fs::File::open("/dev/urandom").and_then(|mut f| std::io::Read::read_exact(&mut f, &mut bytes));
    source.expect("/dev/urandom must be readable");
    bytes
}

/// POST /print within the print timeout. When the plugin's MQTT connection dies during the call, the monitor restarts the
/// daemon, which cuts the call. Then the file goes out once more, but only after a fresh status shows that the printer
/// did not take the job. Any doubt is an error: the print may have started.
fn start(acc: &Account, serial: &str, filename: &str, data: &[u8], ctype: &str) -> Result<Answer, Upstream> {
    let end = now() + cfg().print_timeout;
    let fresh_by = || end.min(now() + cfg().fresh_wait);
    if acc.restart_if_mqtt_closed() && !acc.wait_fresh(None, serial, fresh_by()) {
        log(&format!("[{}] daemon not answering /status after the restart, trying the print start anyway", acc.id));
    }
    let send = || acc.in_flight(true, || call("POST", &acc.url("/print"), &[("Content-Type", ctype)], Some(data), (end - now()).max(1.0)));
    acc.daemon.take_cut();
    let old = acc.daemon.proc();
    match send() {
        Err(e) if !e.refused && acc.daemon.take_cut() => {}
        done => return done,
    }
    log(&format!("[{}] print start cut by the daemon restart, asking the printer", acc.id));
    let report = if acc.wait_fresh(old.as_ref(), serial, fresh_by()) { acc.report(serial) } else { None };
    let report = report.ok_or_else(|| Upstream::new("no fresh printer status"))?;
    // Only gcode_state counts: a finished earlier print of the same file has the same subtask_name.
    let state = report["gcode_state"].as_str().unwrap_or("none");
    if TAKEN.contains(&state) {
        log(&format!("[{}] the printer has the job ({state}), not sending it again", acc.id));
        let note = "the first send was cut, the printer had taken the job";
        let body = py::dumps(&json!({"result": "sent", "device_id": serial, "file": filename, "note": note}));
        return Ok(Answer { status: 200, ctype: JSON.into(), headers: Default::default(), body });
    }
    if !IDLE.contains(&state) || end - now() < 1.0 {
        return Err(Upstream::new(format!("printer state unclear: {state}")));
    }
    log(&format!("[{}] the printer did not take the job ({state}), sending it once more", acc.id));
    acc.set_upload(serial);
    send()
}

/// Clears the upload state on every way out.
struct Uploading(Arc<Account>);

impl Drop for Uploading {
    fn drop(&mut self) {
        *self.0.upload.get() = None;
    }
}

pub fn post(body: Value) -> Result<Reply, Fail> {
    if !body.is_object() {
        return bad("Body must be a JSON object.");
    }
    let (Some(serial), Some(filename)) =
        (body["serial"].as_str().filter(|s| super::routes::is_serial(s)), body["filename"].as_str().filter(|f| !f.is_empty()))
    else {
        return bad("serial and filename are required.");
    };
    let file = match body.get("file_b64") {
        Some(Value::String(text)) => BASE64.decode(text).ok(),
        other => (!py::truthy(other)).then(Vec::new),
    };
    let Some(file) = file else { return bad("file_b64 is not valid base64.") };
    if file.is_empty() {
        return bad("file_b64 is empty.");
    }
    let Some(acc) = owner(serial) else { return Ok(Reply::error(404, "unknown printer")) };
    let filename = filename.rsplit('/').next().unwrap_or_default();
    let project = filename.strip_suffix(".3mf").map_or(filename, |n| n.strip_suffix(".gcode").unwrap_or(n));
    let mut params = json!({"device_id": serial, "filename": filename, "project_name": project});
    params.as_object_mut().expect("is an object").extend(options(&body)?);
    let (data, ctype) = multipart(filename, &file, &params.to_string());
    let (serial, filename) = (serial.to_string(), filename.to_string());
    drop((file, body)); // up to 150 MB that the long call does not need
    acc.set_upload(&serial);
    let _uploading = Uploading(acc.clone());
    Ok(match start(&acc, &serial, &filename, &data, &ctype) {
        Ok(a) => Reply::bytes(a.status, a.body, a.ctype),
        Err(e) if e.refused => Reply::error(503, "daemon not reachable"),
        // The file may have reached the printer, so the caller must not send it again.
        Err(_) => Reply::error(504, "daemon did not answer in time; the print may have started"),
    })
}

pub fn progress(serial: &str) -> Value {
    let upload = owner(serial).and_then(|acc| acc.upload.get().clone());
    match upload.filter(|u| u.serial == serial) {
        Some(u) => json!({"stage": u.stage, "percent": u.percent}),
        None => json!({}),
    }
}
