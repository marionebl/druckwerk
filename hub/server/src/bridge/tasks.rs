//! The printer cloud's task history, and the file behind a task.
use super::accounts::owner;
use super::{Fail, bad, cloud, routes};
use crate::client::Upstream;
use crate::externals::CLOUD_NAME;
use crate::http::{Conn, Reply};
use crate::py::{first, number, text, truthy};
use chrono::{DateTime, Local, NaiveDateTime};
use serde_json::{Value, json};

/// Words are the printer's own state names. Numbers were seen live: 2 ran to the end, 3 ended early, 4 while printing.
/// An unknown value passes through.
fn status_word(raw: &Value) -> String {
    let word = text(raw);
    match word.trim().to_lowercase().as_str() {
        "finish" | "finished" | "success" | "2" => "finished".into(),
        "failed" | "fail" => "failed".into(),
        "cancel" | "cancelled" | "canceled" => "cancelled".into(),
        "running" | "printing" | "4" => "running".into(),
        "3" => "stopped".into(),
        _ => word,
    }
}

/// Seconds since 1970 from the cloud's ISO time or a number.
fn epoch(value: &Value) -> Option<i64> {
    match value {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Value::String(s) => {
            let zoned = DateTime::parse_from_rfc3339(s).or_else(|_| DateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S%.f%#z"));
            let naive =
                || NaiveDateTime::parse_from_str(&s.replace(' ', "T"), "%Y-%m-%dT%H:%M:%S%.f").ok()?.and_local_timezone(Local).earliest();
            zoned.map(|t| t.timestamp()).ok().or_else(|| naive().map(|t| t.timestamp()))
        }
        _ => None,
    }
}

fn normalize(t: &Value, serial: &str) -> Value {
    let raw = &t["status"];
    let status = if raw.is_null() { "unknown".to_string() } else { status_word(raw) };
    // A running task carries an end time that is not its end.
    let ended = if status == "running" { None } else { epoch(&t["endTime"]) };
    let mut out = json!({
        "id": t["id"], "serial": serial, "title": first(t, &["title", "designTitle"], json!("")), "status": status,
        "status_code": raw, "started_at": epoch(&t["startTime"]), "ended_at": ended, "seconds": number(t.get("costTime")),
        "grams": number(t.get("weight")), "cover_url": first(t, &["cover"], json!("")), "plate": t["plateIndex"],
        "design_title": first(t, &["designTitle"], json!(""))});
    // These ids name the task's file in the cloud.
    for (key, cloud_key) in [("model_id", "modelId"), ("profile_id", "profileId"), ("design_id", "designId")] {
        if t.get(cloud_key).is_some_and(|v| !v.is_null() && v != "") {
            out[key] = t[cloud_key].clone();
        }
    }
    out
}

/// Asks the cloud with the token of the account that owns the printer.
fn ask(serial: &str, path: &str) -> Result<Option<Value>, Fail> {
    let Some(acc) = owner(serial) else { return Ok(None) };
    let token = acc.token().ok_or_else(|| Upstream::new("No cloud login for this printer's account"))?;
    Ok(Some(cloud::ask("GET", path, None, Some(&token))?))
}

pub fn list(h: &Conn) -> Result<Reply, Fail> {
    let (serial, limit) = (h.query("serial"), h.query("limit"));
    if !routes::is_serial(&serial) {
        return bad("serial is required");
    }
    let limit = if limit.is_empty() { Some(50) } else { limit.parse().ok() };
    let Some(limit) = limit.filter(|n| (1..=100).contains(n)) else { return bad("limit must be a number from 1 to 100") };
    let Some(data) = ask(&serial, &format!("/v1/user-service/my/tasks?deviceId={serial}&limit={limit}"))? else {
        return Ok(Reply::error(404, "unknown printer"));
    };
    let hits = data["hits"].as_array().ok_or_else(|| Upstream::new(format!("{CLOUD_NAME} cloud sent no task list")))?;
    Ok(Reply::json(200, hits.iter().filter(|t| t.is_object()).map(|t| normalize(t, &serial)).collect()))
}

/// The download URL of the sliced 3MF behind a task; the caller fetches the file.
pub fn file(h: &Conn) -> Result<Reply, Fail> {
    let (serial, model, profile) = (h.query("serial"), h.query("model_id"), h.query("profile_id"));
    if !routes::is_serial(&serial) || !routes::is_serial(&model) || routes::id19(&profile).is_none() {
        return bad("serial, model_id and profile_id are required");
    }
    let Some(data) = ask(&serial, &format!("/v1/iot-service/api/user/profile/{profile}?model_id={model}"))? else {
        return Ok(Reply::error(404, "unknown printer"));
    };
    let url = if truthy(data.get("url")) { &data["url"] } else { &data["profile_print_3mf"][0]["url"] };
    match url.as_str().filter(|u| u.starts_with("https://")) {
        Some(url) => Ok(Reply::json(200, json!({"url": url}))),
        None => Err(Upstream::new(format!("{CLOUD_NAME} cloud sent no file URL")).into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn epoch_reads_iso_times_and_numbers() {
        for (v, seconds) in [
            (json!("2026-11-27T10:00:00Z"), Some(1795773600)),
            (json!("2026-11-27T10:00:00.250+00:00"), Some(1795773600)),
            (json!("2026-11-27T12:00:00+0200"), Some(1795773600)),
            (json!(1795773600), Some(1795773600)),
            (json!("soon"), None),
            (json!(true), None),
            (Value::Null, None),
        ] {
            assert_eq!(epoch(&v), seconds, "{v}");
        }
    }
}
