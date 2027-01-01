//! Filament grams from a slice, cost arithmetic, spool matching, the price store and the open change requests.
use super::fail::{Fail, Res};
use super::files;
use super::store::{read_json, write_json};
use crate::py::{self, round2, str_or};
use crate::sync::Locked;
use serde_json::{Map, Value, json};
use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// Average printing watts, PLA column of the vendor wiki's "Supply voltage" page. H2S has no published figure:
/// 150 is our assumption between A1 (95) and H2D (197).
fn watts(model: &str) -> f64 {
    match model.to_uppercase().as_str() {
        "H2S" => 150.0,
        "P1P" => 110.0,
        "A1" => 95.0,
        "A1 MINI" => 80.0,
        _ => 105.0,
    }
}

/// `{"seconds", "filaments": [{"type", "colour", "grams"}], "grams"}` from Metadata/slice_info.config of a .gcode.3mf.
pub fn slice_usage(path: &Path) -> Res<Value> {
    let broken = || Fail::bad("that file is not a sliced .gcode.3mf");
    let data = files::member(&mut files::open(path)?, "Metadata/slice_info.config", files::CONFIG_MAX)?.ok_or_else(broken)?;
    let text = String::from_utf8(data).map_err(|_| broken())?;
    let doc = roxmltree::Document::parse(&text).map_err(|_| broken())?;
    let plate = doc.root_element().children().find(|n| n.has_tag_name("plate")).ok_or_else(broken)?;
    let number = |v: Option<&str>| match v {
        None | Some("") => Ok(0.0),
        Some(v) => v.trim().parse::<f64>().map_err(|_| broken()),
    };
    let prediction = plate.descendants().filter(|n| n.has_tag_name("metadata") && n.attribute("key") == Some("prediction")).last();
    let (mut filaments, mut grams) = (Vec::new(), 0.0);
    for f in plate.descendants().filter(|n| n.has_tag_name("filament")) {
        let colour: String = f.attribute("color").unwrap_or("").chars().filter(char::is_ascii_hexdigit).take(6).collect();
        let used = number(f.attribute("used_g"))?;
        grams += used;
        filaments.push(json!({"type": f.attribute("type").unwrap_or(""), "colour": colour.to_uppercase(), "grams": used}));
    }
    let seconds = number(prediction.and_then(|m| m.attribute("value")))? as i64;
    // Python's sum() of no filament is the integer 0.
    let grams = if filaments.is_empty() { json!(0) } else { json!(round2(grams)) };
    Ok(json!({"seconds": seconds, "filaments": filaments, "grams": grams}))
}

/// Filament (grams x price per kg / 1000, per filament) plus electricity (hours x watts / 1000 x kWh price).
pub fn job_cost(grams: &[f64], price_per_kg: &[f64], seconds: f64, model: &str, kwh_price: f64) -> f64 {
    let material: f64 = grams.iter().zip(price_per_kg).map(|(g, p)| g * p / 1000.0).sum();
    round2(material + seconds / 3600.0 * watts(model) / 1000.0 * kwh_price)
}

fn colour(value: &Value) -> String {
    str_or(value, "").to_lowercase().chars().filter(char::is_ascii_hexdigit).take(6).collect()
}

pub fn in_tray<'a>(spools: &'a [Value], serial: &str, unit: &Value, slot: &Value) -> Option<&'a Value> {
    spools.iter().find(|s| s["printer"] == serial && &s["unit"] == unit && &s["slot"] == slot)
}

/// The spool in the tray the slice was made for, else a loaded spool of that type and colour.
pub fn find<'a>(spools: &'a [Value], serial: &str, kind: &str, want: &Value, tray: Option<(&Value, &Value)>) -> Option<&'a Value> {
    let fits = |s: &&Value| py::text(&s["type"]).to_lowercase() == kind.to_lowercase();
    let same_colour = |s: &&Value| !py::truthy(Some(want)) || colour(&s["colour"]) == colour(want);
    tray.and_then(|(unit, slot)| in_tray(spools, serial, unit, slot))
        .filter(fits)
        .or_else(|| spools.iter().filter(|s| s["printer"] == serial).filter(fits).find(same_colour))
}

/// Price per kg by cloud spool id; the cloud's filament library has no price field.
pub struct Prices {
    path: PathBuf,
    items: Mutex<Map<String, Value>>,
}

impl Prices {
    pub fn new(data_dir: &Path) -> io::Result<Self> {
        let path = data_dir.join("spool_prices.json");
        let items = read_json(&path, json!({}))?.as_object().cloned().unwrap_or_default();
        Ok(Prices { path, items: Mutex::new(items) })
    }

    pub fn of(&self, spool: &Value) -> Value {
        self.items.get().get(&py::text(spool)).cloned().unwrap_or(Value::Null)
    }

    /// A null price removes the entry.
    pub fn set(&self, spool: &Value, price: Value) -> io::Result<()> {
        let mut items = self.items.get();
        match price {
            Value::Null => _ = items.shift_remove(&py::text(spool)),
            price => _ = items.insert(py::text(spool), price),
        }
        write_json(&self.path, &Value::Object(items.clone()))
    }
}

/// Open requests to load a spool or to change a nozzle; one per job (older ones have no job and block nothing).
pub struct Requests {
    path: PathBuf,
    items: Mutex<Vec<Value>>,
}

impl Requests {
    pub fn new(data_dir: &Path, name: &str) -> io::Result<Self> {
        let path = data_dir.join(name);
        let items = read_json(&path, json!([]))?.as_array().cloned().unwrap_or_default();
        Ok(Requests { path, items: Mutex::new(items) })
    }

    pub fn all(&self) -> Vec<Value> {
        self.items.get().clone()
    }

    /// (request, created); the job's open request is returned as it is.
    pub fn add(&self, request: Value) -> io::Result<(Value, bool)> {
        let mut items = self.items.get();
        if let Some(old) = items.iter().find(|r| r["job_id"] == request["job_id"]) {
            return Ok((old.clone(), false));
        }
        items.push(request.clone());
        write_json(&self.path, &json!(*items))?;
        Ok((request, true))
    }

    pub fn close_if(&self, over: impl Fn(&Value) -> bool) -> io::Result<()> {
        let mut items = self.items.get();
        let before = items.len();
        items.retain(|r| !over(r));
        if items.len() == before { Ok(()) } else { write_json(&self.path, &json!(*items)) }
    }

    pub fn remove(&self, id: &Value) -> io::Result<()> {
        self.close_if(|r| &r["id"] == id)
    }

    /// Close the requests of jobs that are no longer waiting.
    pub fn drop_jobs(&self, waiting: &HashSet<String>) -> io::Result<()> {
        self.close_if(|r| py::truthy(r.get("job_id")) && !waiting.contains(&py::text(&r["job_id"])))
    }

    /// Close the requests whose spool the cloud library shows in the requested printer.
    pub fn settle_spools(&self, spools: &[Value]) -> io::Result<()> {
        self.close_if(|r| {
            spools.iter().any(|s| s["id"] == r["spool_id"] && s["printer"] == r["printer"] && py::truthy(s.get("in_printer")))
        })
    }
}

/// The owner's nozzles, with the installed one added when it is not among them.
pub fn nozzle_library(printer: &Value, now: &Value) -> Vec<Value> {
    let mut out = printer["nozzles"].as_array().cloned().unwrap_or_default();
    if now.is_object() && !out.iter().any(|n| n["diameter"] == now["diameter"] && n["type"] == now["type"]) {
        out.push(now.clone());
    }
    out
}

pub fn nozzle_fits(now: &Value, diameter: &str, kind: &str) -> bool {
    now["diameter"] == diameter && (kind.is_empty() || now["type"] == kind)
}
