//! Printer state from the bridge's MQTT status (the `print` object of GET /api/status/<serial>), in the shapes the app serves.
//! The field meanings follow the open-source ha-bambulab library (MIT, github.com/greghesp/ha-bambulab): only the mappings
//! the app needs, not its text tables.
use crate::py::{self, g, int, num, str_or};
use serde_json::{Map, Value, json};

const GCODE_STATES: [&str; 9] = ["failed", "finish", "idle", "init", "offline", "pause", "prepare", "running", "slicing"];
/// A finish time only means something in these states.
const ACTIVE_STATES: [&str; 3] = ["RUNNING", "PAUSE", "PREPARE"];
/// Printer stage ids 0 to 35 (the pre-print and pause stages); -1 and 255 mean idle. Other ids are reported as unknown.
const STAGES: [&str; 36] = [
    "printing",
    "auto_bed_leveling",
    "heatbed_preheating",
    "sweeping_xy_mech_mode",
    "changing_filament",
    "m400_pause",
    "paused_filament_runout",
    "heating_hotend",
    "calibrating_extrusion",
    "scanning_bed_surface",
    "inspecting_first_layer",
    "identifying_build_plate_type",
    "calibrating_micro_lidar",
    "homing_toolhead",
    "cleaning_nozzle_tip",
    "checking_extruder_temperature",
    "paused_user",
    "paused_front_cover_falling",
    "calibrating_micro_lidar",
    "calibrating_extrusion_flow",
    "paused_nozzle_temperature_malfunction",
    "paused_heat_bed_temperature_malfunction",
    "filament_unloading",
    "paused_skipped_step",
    "filament_loading",
    "calibrating_motor_noise",
    "paused_ams_lost",
    "paused_low_fan_speed_heat_break",
    "paused_chamber_temperature_control_error",
    "cooling_chamber",
    "paused_user_gcode",
    "motor_noise_showoff",
    "paused_nozzle_filament_covered_detected",
    "paused_cutter_error",
    "paused_first_layer_error",
    "paused_nozzle_clog",
];
/// "Inspecting the first layer".
const HMS_NOT_AN_ERROR: &str = "0C00_0300_0003_000B";
const HMS_WIKI: &str = "https://wiki.bambulab.com/en/hms/home";

fn dig<'a>(object: &'a Value, keys: &[&str]) -> &'a Value {
    keys.iter().fold(object, |at, key| &at[*key])
}

fn list(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

/// A packed temperature: low word the current value, high word the target.
fn word(value: &Value) -> Option<(i64, i64)> {
    int(value).map(|n| (n & 0xFFFF, n >> 16 & 0xFFFF))
}

fn rounded(value: &Value) -> Value {
    num(value).map_or(Value::Null, |n| json!(n.round_ties_even() as i64))
}

fn whole(value: &Value) -> Value {
    num(value).map_or(Value::Null, |n| json!(n as i64))
}

fn colour(value: &Value) -> String {
    str_or(value, "").chars().filter(char::is_ascii_hexdigit).take(6).collect::<String>().to_uppercase()
}

/// A tray `state` says a spool sits in the slot and nothing moves. Bit 0 is the spool, bit 3 means steady; up to 3 is the older scheme.
fn spool_in(state: i64) -> bool {
    state & 1 != 0 && if state <= 3 { state == 3 } else { state & 8 != 0 }
}

/// One tray (or external spool) entry; its type is "" when empty.
fn tray(t: &Value) -> Value {
    let kind = str_or(&t["tray_type"], "");
    let loaded = match int(&t["state"]) {
        Some(state) => spool_in(state),
        None => py::truthy(t.get("tray_info_idx")) || !kind.is_empty(),
    };
    let remain = num(&t["remain"]).map(|n| n as i64).filter(|n| loaded && *n >= 0);
    let uid = ["tag_uid", "tray_uuid"].iter().map(|k| str_or(&t[*k], "")).find(|s| s.chars().any(|c| c != '0')).unwrap_or_default();
    let name = Some(str_or(&t["tray_sub_brands"], &kind)).filter(|s| !s.is_empty()).unwrap_or("?".into());
    json!({
        "slot": int(&t["id"]), "type": if loaded { kind.as_str() } else { "" },
        "colour": if loaded { colour(&t["tray_color"]) } else { String::new() },
        "name": if loaded { name.as_str() } else { "" }, "remain_pct": remain, "uid": uid,
    })
}

fn ams_units(p: &Value) -> Vec<Value> {
    let mut out: Vec<(i64, Value)> = Vec::new();
    for u in list(dig(p, &["ams", "ams"])) {
        // AMS and AMS HT; rack units have no slot numbering we use.
        let Some(unit) = int(&u["id"]).filter(|n| (0..4).contains(n) || (128..136).contains(n)) else { continue };
        // The printer counts 5 (dry) to 1 (wet); the app shows 1 (dry) to 5 (wet).
        let humidity = int(&u["humidity"]).filter(|h| (1..=5).contains(h)).map(|h| 6 - h);
        let mut trays: Vec<Value> = list(&u["tray"]).iter().filter(|t| int(&t["id"]).is_some()).map(tray).collect();
        trays.sort_by_key(|t| t["slot"].as_i64());
        out.push((unit, json!({"unit": unit, "humidity_index": humidity, "temp": num(&u["temp"]), "trays": trays})));
    }
    out.sort_by_key(|(unit, _)| *unit);
    out.into_iter().map(|(_, unit)| unit).collect()
}

/// The spool on an external holder, if one is loaded.
fn external(p: &Value) -> Value {
    for id in ["255", "254"] {
        let Some(slot) = list(&p["vir_slot"]).iter().rev().find(|s| py::text(&s["id"]) == id) else { continue };
        let t = tray(slot);
        if t["type"] != "" {
            return json!({"type": t["type"], "name": t["name"], "colour": t["colour"]});
        }
    }
    Value::Null
}

fn active_extruder(p: &Value) -> i64 {
    int(dig(p, &["device", "extruder", "state"])).map_or(0, |state| state >> 4 & 0xF)
}

fn extruder(p: &Value) -> &Value {
    let active = active_extruder(p);
    list(dig(p, &["device", "extruder", "info"])).iter().find(|e| int(&e["id"]) == Some(active)).unwrap_or(&Value::Null)
}

/// (current, target) of the active nozzle.
fn nozzle(p: &Value) -> (Value, Value) {
    match word(&extruder(p)["temp"]) {
        Some((current, target)) => (json!(current), json!(target)),
        None => (rounded(&p["nozzle_temper"]), rounded(&p["nozzle_target_temper"])),
    }
}

/// "HS01" (H2 series) and "hardened_steel" (older) as words: the 2nd letter is the flow, the digits are the material.
fn nozzle_type(v: &str) -> String {
    let b = v.as_bytes();
    if !(b.len() == 4 && b[..2].iter().all(u8::is_ascii_uppercase) && b[2..].iter().all(u8::is_ascii_digit)) {
        let words = v.split('_').all(|w| !w.is_empty() && w.bytes().all(|c| c.is_ascii_lowercase()));
        return if words { v.into() } else { String::new() };
    }
    if b[1] == b'U' {
        return "tpu_high_flow".into();
    }
    let material = match &v[2..] {
        "00" => "stainless_steel",
        "01" => "hardened_steel",
        "05" => "tungsten_carbide",
        _ => return String::new(),
    };
    format!("{}{material}", if matches!(b[1], b'H' | b'E') { "high_flow_" } else { "" })
}

/// `{"diameter": "0.4", "type": "hardened_steel"}` of the active nozzle, or null when the printer does not say its size.
pub fn installed_nozzle(p: &Value) -> Value {
    let info = list(dig(p, &["device", "nozzle", "info"]));
    let active = active_extruder(p);
    let entry = info.iter().find(|e| e.is_object() && e.get("id").map_or(Some(0), int) == Some(active));
    if entry.is_none() && !info.is_empty() {
        return Value::Null; // two nozzles, and the printer is switching between them
    }
    let entry = entry.unwrap_or(&Value::Null);
    let size = [&entry["diameter"], &p["nozzle_diameter"]].into_iter().filter_map(num).find(|n| *n != 0.0);
    let Some(size) = size else { return Value::Null };
    let kind = str_or(&entry["type"], &str_or(&p["nozzle_type"], ""));
    json!({"diameter": g(size), "type": nozzle_type(&kind)})
}

fn bed(p: &Value) -> (Value, Value) {
    match word(dig(p, &["device", "bed", "info", "temp"])) {
        Some((current, target)) => (json!(current), json!(target)),
        None => (rounded(&p["bed_temper"]), num(&p["bed_target_temper"]).map_or(Value::Null, |n| json!(n.floor() as i64))),
    }
}

fn chamber(p: &Value) -> Value {
    match word(dig(p, &["device", "ctc", "info", "temp"])) {
        Some((current, _)) => json!(current),
        None => rounded(&p["chamber_temper"]),
    }
}

/// (unit, slot) from the extruder's `snow` (unit << 8 | slot), else from the legacy tray_now.
fn loaded_slot(p: &Value) -> (i64, i64) {
    if let Some(v) = int(&extruder(p)["snow"]) {
        return if v == 0xFF { (255, 255) } else { (v >> 8, v & 0xFF) };
    }
    match int(dig(p, &["ams", "tray_now"])) {
        None | Some(255) => (255, 255),
        Some(254) => (255, 0), // the external spool
        Some(now) if now >= 128 => (now, 0),
        Some(now) => (now >> 2, now & 3),
    }
}

/// `{unit, slot, name}` of the loaded filament, null for none. An external spool is unit 255.
fn active_tray(p: &Value, units: &[Value], ext: &Value) -> Value {
    let (unit, slot) = loaded_slot(p);
    if slot == 255 {
        return Value::Null;
    }
    if unit == 254 || unit == 255 {
        return if ext.is_null() { Value::Null } else { json!({"unit": 255, "slot": slot, "name": ext["name"]}) };
    }
    let found = units.iter().filter(|u| u["unit"] == unit).flat_map(|u| list(&u["trays"])).find(|t| t["slot"] == slot);
    match found {
        Some(t) if t["type"] != "" => json!({"unit": unit, "slot": slot, "name": t["name"]}),
        _ => Value::Null,
    }
}

fn hms(p: &Value) -> Vec<Value> {
    let mut out = Vec::new();
    for e in list(&p["hms"]) {
        let (Some(attr), Some(code)) = (int(&e["attr"]).filter(|n| *n > 0), int(&e["code"]).filter(|n| *n > 0)) else { continue };
        let text = format!("{:04X}_{:04X}_{:04X}_{:04X}", attr >> 16, attr & 0xFFFF, code >> 16, code & 0xFFFF);
        if text == HMS_NOT_AN_ERROR {
            continue;
        }
        let severity = match code >> 16 {
            1 => "fatal",
            2 => "serious",
            3 => "common",
            _ => "info",
        };
        // err is the number the printer takes for an action on this error.
        let err = (attr as u64) << 32 | code as u64;
        out.push(json!({"code": format!("HMS_{text}"), "severity": severity, "text": "", "url": HMS_WIKI, "err": err}));
    }
    out
}

/// What a person can do about an HMS error in this printer state.
pub fn hms_actions(status: &str) -> &'static [&'static str] {
    match status {
        "pause" => &["resume", "ignore", "stop"],
        "running" | "prepare" => &["dismiss", "stop"],
        _ => &["dismiss"],
    }
}

fn stage(p: &Value) -> Option<&'static str> {
    let id = int(&p["stg_cur"]);
    // After a cancelled print the printer keeps reporting its last stage.
    let stale = p["gcode_state"] == "FAILED" || (p["print_type"] == "idle" && id == Some(0));
    match id {
        Some(id) if !stale && id != -1 && id != 255 => usize::try_from(id).ok().and_then(|i| STAGES.get(i).copied()),
        _ => Some("idle"),
    }
}

fn end_time(p: &Value, now: f64) -> Option<String> {
    let left = num(&p["mc_remaining_time"])? as i64;
    if !p["gcode_state"].as_str().is_some_and(|s| ACTIVE_STATES.contains(&s)) {
        return None;
    }
    let at = (now + (left * 60) as f64).floor() as i64;
    Some(chrono::DateTime::from_timestamp(at - at.rem_euclid(60), 0)?.format("%Y-%m-%dT%H:%M:%S+00:00").to_string())
}

/// Everything the app shows of one printer, from one `print` object. None when it is empty: the bridge could not say.
pub fn view(p: &Value, now: f64) -> Option<Value> {
    if !py::truthy(Some(p)) {
        return None;
    }
    let (units, ext) = (ams_units(p), external(p));
    let state = str_or(&p["gcode_state"], "").to_lowercase();
    let (nozzle, bed) = (nozzle(p), bed(p));
    let text = |key: &str| Some(str_or(&p[key], "")).filter(|s| !s.is_empty());
    let mut skipped: Vec<i64> = list(&p["s_obj"]).iter().filter_map(Value::as_i64).collect();
    skipped.sort();
    let lights: Map<String, Value> =
        list(&p["lights_report"]).iter().filter(|x| x.is_object()).map(|x| (py::text(&x["node"]), x["mode"].clone())).collect();
    Some(json!({
        "status": Some(&state).filter(|s| GCODE_STATES.contains(&s.as_str())), "stage": stage(p),
        "progress": num(&p["mc_percent"]), "remaining_min": whole(&p["mc_remaining_time"]), "end_time": end_time(p, now),
        "prepare_percent": whole(&p["gcode_file_prepare_percent"]), // the printer's download of the plate
        "layer": whole(&p["layer_num"]), "total_layers": whole(&p["total_layer_num"]),
        "nozzle_temp": nozzle.0, "nozzle_target": nozzle.1, "bed_temp": bed.0, "bed_target": bed.1, "chamber_temp": chamber(p),
        "nozzle": installed_nozzle(p),
        "task_name": text("subtask_name"),
        "active_tray": active_tray(p, &units, &ext), "ams": units, "external": ext, "hms": hms(p),
        "skipped_objects": skipped,
        "print_error": int(&p["print_error"]).filter(|n| *n != 0), "job_id": text("job_id"), // for a resume
        "lights": lights,
    }))
}
