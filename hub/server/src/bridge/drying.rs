//! AMS drying. Unit types, status words, ranges and payloads are those of the vendor slicer's drying control.
use super::accounts::owner;
use super::commands::print_command;
use super::{Fail, bad};
use crate::http::Reply;
use crate::py;
use serde_json::{Value, json};

/// Highest drying temperature per filament family in the vendor's presets, longer names first. Others have no extra limit.
const FAMILIES: [(&str, i64); 8] = [("PETG", 65), ("PLA", 55), ("PET", 65), ("ABS", 80), ("ASA", 80), ("TPU", 75), ("PC", 80), ("PA", 85)];

struct Unit {
    ams_id: i64,
    name: &'static str,
    temp: (i64, i64),
    view: Value,
}

fn hex(v: Option<&Value>) -> Option<u128> {
    u128::from_str_radix(py::text(v?).trim(), 16).ok()
}

/// Units with a dryer in a daemon status. In `info`, bits 0-3 are the unit type and bits 4-7 the drying status.
fn units(status: &Value) -> Vec<Unit> {
    let print = &status["print"];
    if hex(print.get("fun2")).is_some_and(|f| f >> 5 & 1 == 0) {
        return vec![]; // the printer does not support remote drying
    }
    let all = print["ams"]["ams"].as_array().map(Vec::as_slice).unwrap_or_default();
    all.iter().filter_map(unit).collect()
}

fn unit(u: &Value) -> Option<Unit> {
    let info = hex(u.get("info"))?;
    let ams_id = py::text(u.get("id")?).parse().ok().filter(|id| *id >= 0)?;
    let (name, lo, hi) = match info & 0xF {
        3 => ("AMS 2 Pro", 45, 65),
        4 => ("AMS HT", 45, 85),
        _ => return None,
    };
    let state = match info >> 4 & 0xF {
        1 => "checking",
        2 => "drying",
        3 => "cooling",
        4 => "stopping",
        5 | 6 => "error",
        7 => "testing",
        _ => "off",
    };
    let setting = &u["dry_setting"];
    let shown = |key: &str| {
        let set = setting[key].as_f64().is_some_and(|v| v > 0.0);
        if state != "off" || set { setting[key].clone() } else { Value::Null }
    };
    let view = json!({
        "ams_id": ams_id, "name": name, "status": state, "active": matches!(state, "checking" | "drying" | "error"),
        "left_min": u["dry_time"].as_i64().unwrap_or(0), "filament": py::first(setting, &["dry_filament"], json!("")),
        "temp": shown("dry_temperature"), "hours": shown("dry_duration"), "temp_min": lo, "temp_max": hi});
    Some(Unit { ams_id, name, temp: (lo, hi), view })
}

fn ams_id(body: &Value) -> Result<i64, Fail> {
    match body["ams_id"].as_i64() {
        Some(v @ (0..=3 | 128..=135)) => Ok(v),
        _ => bad("ams_id must be 0 to 3, or 128 to 135 for an AMS HT."),
    }
}

pub fn list(serial: &str) -> Reply {
    let Some(acc) = owner(serial) else { return Reply::error(404, "unknown printer") };
    match acc.get_json(&format!("/status/{serial}"), 20.0) {
        Some(status) => Reply::json(200, units(&status).into_iter().map(|u| u.view).collect()),
        None => Reply::error(503, "no status from the printer"),
    }
}

struct Wish<'a> {
    ams_id: i64,
    temp: i64,
    hours: i64,
    filament: &'a str,
    rotate: bool,
    cooling: i64,
}

fn wish(body: &Value) -> Result<Wish<'_>, Fail> {
    if !body.is_object() {
        return bad("Body must be a JSON object.");
    }
    let ams_id = ams_id(body)?;
    let (Some(temp), Some(hours)) = (body["temp"].as_i64(), body["hours"].as_i64()) else {
        return bad("temp and hours must be whole numbers.");
    };
    let Some(filament) = body.get("filament").map_or(Some(""), Value::as_str).filter(|f| f.chars().count() <= 40) else {
        return bad("filament must be text of at most 40 characters.");
    };
    let Some(rotate) = body.get("rotate_tray").map_or(Some(false), Value::as_bool) else {
        return bad("rotate_tray must be true or false.");
    };
    let Some(cooling) = body.get("cooling_temp").map_or(Some(50), Value::as_i64).filter(|c| (0..=100).contains(c)) else {
        return bad("cooling_temp must be 0 to 100.");
    };
    if !(1..=72).contains(&hours) {
        return bad("hours must be 1 to 72.");
    }
    Ok(Wish { ams_id, temp, hours, filament, rotate, cooling })
}

fn check(w: &Wish, unit: &Unit) -> Result<(), Fail> {
    let name = w.filament.to_uppercase().replace('-', " ");
    let family = FAMILIES.iter().find(|(f, _)| name.split(' ').next().is_some_and(|n| n.starts_with(f)));
    let (lo, top) = (unit.temp.0, family.map_or(unit.temp.1, |(_, max)| unit.temp.1.min(*max)));
    if (lo..=top).contains(&w.temp) {
        return Ok(());
    }
    let with = family.map(|_| format!(" with {}", w.filament)).unwrap_or_default();
    bad(format!("temp must be {lo} to {top} for {}{with}.", unit.name))
}

pub fn start(serial: &str, body: &Value) -> Result<Reply, Fail> {
    let Some(acc) = owner(serial) else { return Ok(Reply::error(404, "unknown printer")) };
    let w = wish(body)?;
    let Some(status) = acc.get_json(&format!("/status/{serial}"), 20.0) else {
        return Ok(Reply::error(503, "no status from the printer"));
    };
    let Some(unit) = units(&status).into_iter().find(|u| u.ams_id == w.ams_id) else {
        return bad(format!("This printer reports no dryer on AMS unit {}.", w.ams_id));
    };
    check(&w, &unit)?;
    print_command(serial, |_| {
        Ok(json!({"command": "ams_filament_drying", "sequence_id": "0", "ams_id": w.ams_id, "zone_id": 0, "mode": 1,
                  "filament": w.filament, "temp": w.temp, "duration": w.hours, "humidity": 0, "rotate_tray": w.rotate,
                  "cooling_temp": w.cooling, "close_power_conflict": false}))
    })
}

pub fn stop(serial: &str, body: &Value) -> Result<Reply, Fail> {
    print_command(serial, |_| {
        Ok(json!({"command": "ams_filament_drying", "sequence_id": "0", "ams_id": ams_id(body)?, "mode": 0, "filament": "",
                  "temp": 0, "duration": 0, "humidity": 0, "rotate_tray": false, "cooling_temp": 0, "close_power_conflict": false}))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_live_status_gives_the_units_that_the_hub_tests_use() {
        let status = serde_json::from_str(include_str!("../../../tests/fixtures/h2s_finished_status.json")).unwrap();
        let expected: Value = serde_json::from_str(include_str!("../../../tests/fixtures/h2s_finished_drying.json")).unwrap();
        assert_eq!(units(&status).into_iter().map(|u| u.view).collect::<Value>(), expected);
    }
}
