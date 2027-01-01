//! Printer commands. The payloads are those of the vendor slicer; the firmware ignores unsigned ones, hence these routes.
use super::accounts::{Account, owner};
use super::{Fail, bad};
use crate::http::Reply;
use serde_json::{Value, json};
use std::sync::Arc;

const SPEEDS: [(&str, &str); 4] = [("silent", "1"), ("standard", "2"), ("sport", "3"), ("ludicrous", "4")];

pub fn send(acc: &Account, serial: &str, payloads: &[Value]) -> Reply {
    for payload in payloads {
        match acc.send_command(serial, payload) {
            Err(_) => return Reply::error(503, "daemon not reachable"),
            Ok(a) if a.status != 200 => return Reply::bytes(a.status, a.body, a.ctype),
            Ok(_) => {}
        }
    }
    Reply::json(200, json!({"sent": payloads.len()}))
}

/// Runs `build` for a known printer and sends the "print" command it gives.
pub fn print_command(serial: &str, build: impl FnOnce(&Arc<Account>) -> Result<Value, Fail>) -> Result<Reply, Fail> {
    let Some(acc) = owner(serial) else { return Ok(Reply::error(404, "unknown printer")) };
    Ok(send(&acc, serial, &[json!({"print": build(&acc)?})]))
}

pub fn light(serial: &str, body: &Value) -> Result<Reply, Fail> {
    let Some(acc) = owner(serial) else { return Ok(Reply::error(404, "unknown printer")) };
    let Some(on) = body["on"].as_bool() else { return bad("Body must be {\"on\": true|false}.") };
    // chamber_light2 is the second light of the H2 series; other printers ignore it.
    let payloads = ["chamber_light", "chamber_light2"].map(|node| {
        json!({"system": {"command": "ledctrl", "led_node": node, "sequence_id": "0", "led_mode": if on { "on" } else { "off" },
                          "led_on_time": 500, "led_off_time": 500, "loop_times": 1, "interval_time": 1000}})
    });
    Ok(send(&acc, serial, &payloads))
}

pub fn rfid(serial: &str, body: &Value) -> Result<Reply, Fail> {
    print_command(serial, |acc| {
        let within = |key: &str, limit| body[key].as_i64().filter(|v| (0..limit).contains(v));
        let (Some(ams), Some(slot)) = (within("ams_id", 8), within("slot_id", 4)) else {
            return bad("Body must be {\"ams_id\": 0-7, \"slot_id\": 0-3}.");
        };
        let status = acc.get_json(&format!("/status/{serial}"), 20.0).unwrap_or_default();
        // Printers on the new protocol (H2 series) take ams_get_rfid, the others an M620 R<tray> gcode line.
        let new = ["cfg", "fun", "aux", "stat"].iter().all(|k| status["print"].get(k).is_some());
        Ok(if new {
            json!({"command": "ams_get_rfid", "sequence_id": "0", "ams_id": ams, "slot_id": slot, "mode": 0})
        } else {
            json!({"command": "gcode_line", "sequence_id": "0", "param": format!("M620 R{} \n", ams * 4 + slot)})
        })
    })
}

/// "pause" or "stop".
pub fn plain(serial: &str, command: &str) -> Result<Reply, Fail> {
    print_command(serial, |_| Ok(json!({"command": command, "sequence_id": "0", "param": ""})))
}

fn positive(v: &Value) -> Option<i64> {
    v.as_i64().filter(|v| *v > 0)
}

fn job_id(body: &Value) -> Option<&str> {
    body.get("job_id").map_or(Some(""), Value::as_str)
}

pub fn resume(serial: &str, body: &Value) -> Result<Reply, Fail> {
    print_command(serial, |_| {
        if body["err"].is_null() {
            return Ok(json!({"command": "resume", "sequence_id": "0", "param": ""}));
        }
        // After an error pause the printer also clears the error when it gets the error code.
        match (positive(&body["err"]), job_id(body)) {
            (Some(err), Some(job)) => {
                Ok(json!({"command": "resume", "sequence_id": "0", "err": err.to_string(), "param": "reserve", "job_id": job}))
            }
            _ => bad("Body must be {} or {\"err\": <print_error>, \"job_id\": \"...\"}."),
        }
    })
}

pub fn hms(serial: &str, body: &Value) -> Result<Reply, Fail> {
    print_command(serial, |_| match (body["action"].as_str(), positive(&body["err"]), job_id(body)) {
        (Some(action @ ("ignore" | "stop")), Some(err), Some(job)) => {
            Ok(json!({"command": action, "sequence_id": "0", "err": err.to_string(), "param": "reserve", "job_id": job}))
        }
        (Some("dismiss"), Some(err), Some(_)) => {
            Ok(json!({"command": "idle_ignore", "sequence_id": "0", "err": err.to_string(), "type": 0}))
        }
        _ => bad("Body must be {\"action\": \"ignore|stop|dismiss\", \"err\": <hms error>, \"job_id\": \"...\"}."),
    })
}

pub fn skip(serial: &str, body: &Value) -> Result<Reply, Fail> {
    print_command(serial, |_| match body["objects"].as_array() {
        Some(ids) if (1..=64).contains(&ids.len()) && ids.iter().all(|i| positive(i).is_some()) => {
            Ok(json!({"command": "skip_objects", "sequence_id": "0", "obj_list": ids}))
        }
        _ => bad("Body must be {\"objects\": [<identify_id>, ...]}, 1 to 64 positive integers."),
    })
}

pub fn speed(serial: &str, body: &Value) -> Result<Reply, Fail> {
    print_command(serial, |_| match SPEEDS.iter().find(|(level, _)| body["level"] == *level) {
        Some((_, param)) => Ok(json!({"command": "print_speed", "sequence_id": "0", "param": param})),
        None => bad("Body must be {\"level\": \"silent|standard|sport|ludicrous\"}."),
    })
}
