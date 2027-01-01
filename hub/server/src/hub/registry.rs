//! Printer registry: printers keyed by serial, stored as JSON in the data dir (no serials in code).
use super::fail::{Fail, Res};
use super::store::{read_json, write_json};
use crate::py::{self, str_or};
use crate::sync::Locked;
use serde_json::{Map, Value, json};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// As the slicer names them.
pub const PLATES: [&str; 5] = ["Textured PEI Plate", "Cool Plate", "Engineering Plate", "High Temp Plate", "Supertack Plate"];
/// mm, the sizes the printers take.
pub const NOZZLE_SIZES: [&str; 4] = ["0.2", "0.4", "0.6", "0.8"];
/// owner is a Home Assistant user id or "".
const FIELDS: [&str; 10] =
    ["name", "model", "account", "prefix", "plate_type", "nozzles", "pause_entities", "electricity_kwh_price", "owner", "beside_parts"];

/// The library as a list of {"diameter", "type"} without repeats.
pub fn check_nozzles(nozzles: &Value) -> Res<Vec<Value>> {
    let refused = || Fail::bad(format!("nozzles must be a list of {{diameter: {}, type?: e.g. hardened_steel}}", NOZZLE_SIZES.join(" | ")));
    let mut out = Vec::new();
    if !py::truthy(Some(nozzles)) {
        return Ok(out);
    }
    for n in nozzles.as_array().ok_or_else(refused)? {
        let size = n["diameter"].as_str().filter(|d| NOZZLE_SIZES.contains(d)).ok_or_else(refused)?;
        let kind = if py::truthy(n.get("type")) { n["type"].as_str().ok_or_else(refused)? } else { "" };
        if kind.len() > 30 || !kind.bytes().all(|b| b.is_ascii_lowercase() || b == b'_') {
            return Err(refused());
        }
        let nozzle = json!({"diameter": size, "type": kind});
        if !out.contains(&nozzle) {
            out.push(nozzle);
        }
    }
    Ok(out)
}

struct State {
    printers: Map<String, Value>,
    /// Serials an admin removed: auto-registration skips them.
    removed: Vec<Value>,
}

pub struct Registry {
    path: PathBuf,
    removed_path: PathBuf,
    state: Mutex<State>,
}

impl Registry {
    pub fn new(data_dir: &Path) -> io::Result<Self> {
        std::fs::create_dir_all(data_dir)?;
        let (path, removed_path) = (data_dir.join("printers.json"), data_dir.join("removed_printers.json"));
        let mut printers = read_json(&path, json!({}))?.as_object().cloned().unwrap_or_default();
        let mut changed = false;
        for p in printers.values_mut().filter_map(Value::as_object_mut) {
            // The single nozzle of earlier versions becomes the library's first entry.
            let Some(old) = p.shift_remove("nozzle") else { continue };
            if !py::truthy(p.get("nozzles")) {
                let known = old.as_str().is_some_and(|n| NOZZLE_SIZES.contains(&n));
                p.insert("nozzles".into(), if known { json!([{"diameter": old, "type": ""}]) } else { json!([]) });
            }
            changed = true;
        }
        if changed {
            write_json(&path, &Value::Object(printers.clone()))?;
        }
        let removed = read_json(&removed_path, json!([]))?.as_array().cloned().unwrap_or_default();
        Ok(Registry { path, removed_path, state: Mutex::new(State { printers, removed }) })
    }

    fn save(&self, state: &State) -> Res<()> {
        Ok(write_json(&self.path, &Value::Object(state.printers.clone()))?)
    }

    pub fn put(&self, serial: &str, fields: &Value) -> Res<Value> {
        let serial = serial.trim();
        if serial.is_empty() {
            return Err(Fail::bad("serial is required"));
        }
        for key in ["name", "model", "prefix"] {
            if str_or(&fields[key], "").trim().is_empty() {
                return Err(Fail::bad(format!("{key} is required")));
            }
        }
        let pause = py::first(fields, &["pause_entities"], json!([]));
        if !pause.as_array().is_some_and(|l| l.iter().all(|e| e.as_str().is_some_and(|e| e.contains('.')))) {
            return Err(Fail::bad("pause_entities must be a list of entity ids"));
        }
        let mut entry: Map<String, Value> = FIELDS.iter().map(|k| (k.to_string(), py::first(fields, &[k], json!("")))).collect();
        entry["pause_entities"] = pause;
        entry["nozzles"] = json!(check_nozzles(&fields["nozzles"])?);
        entry["beside_parts"] = json!(fields["beside_parts"] == true);
        let mut state = self.state.get();
        // A config save must not end the override; a changed plate starts one.
        let old = state.printers.get(serial).unwrap_or(&Value::Null);
        let manual = old["plate_manual"] == true || entry["plate_type"] != old["plate_type"];
        entry.insert("plate_manual".into(), json!(py::truthy(entry.get("plate_type")) && manual));
        state.printers.insert(serial.into(), Value::Object(entry.clone()));
        self.save(&state)?;
        if state.removed.iter().any(|s| s == serial) {
            state.removed.retain(|s| s != serial);
            write_json(&self.removed_path, &json!(state.removed))?;
        }
        entry.insert("serial".into(), json!(serial));
        Ok(entry.into())
    }

    fn change(&self, serial: &str, edit: impl FnOnce(&mut Value)) -> Res<()> {
        let mut state = self.state.get();
        edit(state.printers.get_mut(serial).ok_or_else(|| Fail::bad("unknown printer"))?);
        self.save(&state)
    }

    /// The build plate in the printer. A plate a person set (manual) overrides the camera; null ends the override and
    /// keeps the last plate until the camera sees one.
    pub fn set_plate(&self, serial: &str, plate: &Value, manual: bool) -> Res<()> {
        if !plate.is_null() && !plate.as_str().is_some_and(|p| PLATES.contains(&p)) {
            return Err(Fail::bad(format!("plate must be one of: {}", PLATES.join(", "))));
        }
        self.change(serial, |p| {
            if !plate.is_null() {
                p["plate_type"] = plate.clone();
            }
            p["plate_manual"] = json!(manual && !plate.is_null());
        })
    }

    /// The owner administers this printer. Ownership belongs to the printer, not to a grant.
    pub fn set_owner(&self, serial: &str, user_id: &str) -> Res<()> {
        self.change(serial, |p| p["owner"] = json!(user_id))
    }

    pub fn remove(&self, serial: &str) -> Res<()> {
        let mut state = self.state.get();
        state.printers.shift_remove(serial);
        self.save(&state)
    }

    pub fn mark_removed(&self, serial: &str) -> Res<()> {
        let mut state = self.state.get();
        if !state.removed.iter().any(|s| s == serial) {
            state.removed.push(json!(serial));
            write_json(&self.removed_path, &json!(state.removed))?;
        }
        Ok(())
    }

    pub fn is_removed(&self, serial: &str) -> bool {
        self.state.get().removed.iter().any(|s| s == serial)
    }

    #[cfg(debug_assertions)]
    pub fn test_set(&self, serial: &str, fields: Value) {
        self.state.get().printers.insert(serial.into(), fields);
    }

    pub fn find(&self, serial: &str) -> Option<Value> {
        self.state.get().printers.get(serial).map(|p| view(serial, p))
    }

    pub fn all(&self) -> Vec<Value> {
        self.state.get().printers.iter().map(|(serial, p)| view(serial, p)).collect()
    }
}

fn view(serial: &str, entry: &Value) -> Value {
    let mut out = entry.clone();
    out["serial"] = json!(serial);
    // Missing in a file written before the override existed: that means the camera decides.
    out["plate_manual"] = json!(entry["plate_manual"] == true);
    out
}

/// The sensor ids of a printer, from its entity prefix.
pub fn entity(printer: &Value, sensor: &str) -> String {
    format!("sensor.{}_{sensor}", str_or(&printer["prefix"], ""))
}
