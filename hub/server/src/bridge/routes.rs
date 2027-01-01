//! The bridge's HTTP routes. Only loopback may use them, except the health and the live camera: go2rtc cannot send a
//! header, and the integration's setup step reads the health.
use super::accounts::{self, owner};
use super::{Fail, bad, camera, commands, drying, filament, live, plugin, print, status, tasks};
use crate::client::call;
use crate::http::{Conn, Reply};
use serde_json::{Value, json};
use std::net::IpAddr;

const MAX_SMALL_BODY: u64 = 8192;

pub fn is_serial(text: &str) -> bool {
    (1..=64).contains(&text.len()) && text.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// A cloud id: up to 19 digits.
pub fn id19(text: &str) -> Option<u64> {
    (text.len() <= 19 && text.bytes().all(|b| b.is_ascii_digit())).then(|| text.parse().ok())?
}

fn is_account(text: &str) -> bool {
    (1..=64).contains(&text.len()) && text.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

/// Loopback is where the app proxies from; the secret stays in the app. 127.0.0.2 is not that address.
fn is_local(peer: IpAddr) -> bool {
    peer == IpAddr::from([127, 0, 0, 1]) || peer == IpAddr::from([0, 0, 0, 0, 0, 0, 0, 1])
}

/// Whether the route exists, as (open to the network, largest body).
fn rule(method: &str, path: &[&str]) -> Option<(bool, u64)> {
    let printer = |s: &str| is_serial(s);
    Some(match (method, path) {
        ("GET", ["health"]) => (true, 0),
        ("GET", ["camera", s, "live"]) if printer(s) => (true, 0),
        ("GET", ["camera", s, "url" | "snapshot"]) if printer(s) => (false, 0),
        ("GET", ["printers" | "tasks" | "filament"] | ["tasks", "file"]) => (false, 0),
        ("GET", ["status" | "ams" | "drying" | "print-progress", s]) if printer(s) => (false, 0),
        ("DELETE", ["accounts", id]) if is_account(id) => (false, 0),
        ("DELETE", ["filament", id]) if id19(id).is_some() => (false, 0),
        ("PUT", ["filament", id]) if id19(id).is_some() => (false, MAX_SMALL_BODY),
        ("POST", ["print"]) => (false, print::MAX_BODY),
        ("POST", ["filament"] | ["login", "start" | "code"]) => (false, MAX_SMALL_BODY),
        ("POST", ["light" | "rfid" | "pause" | "stop" | "resume" | "hms" | "skip" | "speed", s]) if printer(s) => (false, MAX_SMALL_BODY),
        ("POST", ["ams", s, "drying"] | ["ams", s, "drying", "stop"]) if printer(s) => (false, MAX_SMALL_BODY),
        _ => return None,
    })
}

pub fn handle(h: &mut Conn) -> Reply {
    let full = h.path.clone();
    if h.method == "GET" && full == "/" && is_local(h.peer) {
        return Reply::bytes(200, include_str!("page.html"), "text/html; charset=utf-8");
    }
    let path: Vec<&str> = full.strip_prefix("/api/").map(|p| p.split('/').collect()).unwrap_or_default();
    let rule = if full == "/" { Some((false, 0)) } else { rule(&h.method, &path) };
    let Some((open, limit)) = rule else { return Reply::error(404, "not found") };
    if !open && !is_local(h.peer) {
        return Reply::error(403, "Only the app may use this route.");
    }
    let length = match h.content_length() {
        Ok(n) => n,
        Err(text) => return Reply::error(400, text),
    };
    if length > limit {
        return Reply::error(413, format!("Body too large (limit {limit} bytes)."));
    }
    let Ok(raw) = h.body(length) else { return Reply::Done }; // the client stopped sending
    let body = if raw.is_empty() { Ok(Value::Null) } else { serde_json::from_slice(&raw) };
    drop(raw);
    let Ok(body) = body else { return Reply::error(400, "Body is not valid JSON.") };
    route(h, &path, body).unwrap_or_else(|e| match e {
        Fail::Bad(text) => Reply::error(400, text),
        Fail::Cloud(e) => Reply::error(502, e.message),
    })
}

fn route(h: &mut Conn, path: &[&str], body: Value) -> Result<Reply, Fail> {
    let method = h.method.clone();
    match (method.as_str(), path) {
        ("GET", ["health"]) => Ok(health(is_local(h.peer))),
        ("GET", ["printers"]) => Ok(printers()),
        ("GET", ["status", s]) => Ok(status::get(s)),
        ("GET", ["ams", s]) => Ok(ams(s)),
        ("GET", ["drying", s]) => Ok(drying::list(s)),
        ("GET", ["print-progress", s]) => Ok(Reply::json(200, print::progress(s))),
        ("GET", ["camera", s, "live"]) => Ok(live::get(h, s)),
        ("GET", ["camera", s, kind]) => Ok(camera::get(h, kind, s)),
        ("GET", ["tasks"]) => tasks::list(h),
        ("GET", ["tasks", "file"]) => tasks::file(h),
        ("GET", ["filament"]) => filament::list(&h.query("account")),
        ("POST", ["filament"]) => filament::add(&h.query("account"), &body),
        ("PUT", ["filament", id]) => filament::change(&h.query("account"), id19(id).unwrap_or_default(), &body),
        ("DELETE", ["filament", id]) => filament::remove(&h.query("account"), id19(id).unwrap_or_default()),
        ("POST", ["login", "start"]) => login_start(&body),
        ("POST", ["login", "code"]) => login_code(&body),
        ("DELETE", ["accounts", id]) => Ok(delete_account(id)),
        ("POST", ["print"]) => print::post(body),
        ("POST", ["light", s]) => commands::light(s, &body),
        ("POST", ["rfid", s]) => commands::rfid(s, &body),
        ("POST", [command @ ("pause" | "stop"), s]) => commands::plain(s, command),
        ("POST", ["resume", s]) => commands::resume(s, &body),
        ("POST", ["hms", s]) => commands::hms(s, &body),
        ("POST", ["skip", s]) => commands::skip(s, &body),
        ("POST", ["speed", s]) => commands::speed(s, &body),
        ("POST", ["ams", s, "drying"]) => drying::start(s, &body),
        ("POST", ["ams", s, "drying", "stop"]) => drying::stop(s, &body),
        _ => Ok(Reply::error(404, "not found")),
    }
}

fn health(local: bool) -> Reply {
    let view = |a: &std::sync::Arc<accounts::Account>| {
        let mut out = json!({"id": a.id});
        if local {
            out["email"] = json!(a.email);
        }
        out["logged_in"] = json!(true);
        out["daemon"] = json!({"running": a.daemon.running(), "restarts": a.daemon.restarts(), "health": a.get_json("/health", 3.0)});
        out
    };
    let accounts: Vec<Value> = accounts::all().iter().map(view).collect();
    Reply::json(200, json!({"server": "ok", "plugin": plugin::status(), "accounts": accounts}))
}

fn printers() -> Reply {
    let mut out = vec![];
    for a in accounts::all() {
        let answer = a.get_json("/printers", 5.0).unwrap_or_default();
        let live = answer["printers"].as_array().cloned().unwrap_or_default();
        for d in a.devices() {
            let (serial, Value::Object(mut view)) = (d["dev_id"].clone(), d) else { continue };
            view.retain(|k, _| !k.contains("access_code")); // the LAN code is not for clients
            view.extend([
                ("serial".to_string(), serial.clone()),
                ("account".to_string(), json!(a.id)),
                ("email".to_string(), json!(a.email)),
                ("live".to_string(), live.iter().find(|p| p["serial"] == serial).cloned().unwrap_or_default()),
            ]);
            out.push(Value::Object(view));
        }
    }
    Reply::json(200, out.into())
}

fn ams(serial: &str) -> Reply {
    let Some(acc) = owner(serial) else { return Reply::error(404, "unknown printer") };
    match call("GET", &acc.url(&format!("/ams/{serial}")), &[], None, 15.0) {
        Ok(a) => Reply::bytes(a.status, a.body, a.ctype),
        Err(_) => Reply::error(503, "daemon not reachable"),
    }
}

fn login_start(body: &Value) -> Result<Reply, Fail> {
    let given = |key: &str| body[key].as_str().filter(|v| !v.is_empty());
    let (Some(email), Some(password)) = (given("email"), given("password")) else {
        return bad("Body must be JSON with email and password.");
    };
    Ok(Reply::json(200, json!({"state": accounts::login_start(email, password)?, "account": accounts::slug(email)})))
}

fn login_code(body: &Value) -> Result<Reply, Fail> {
    let Some(code) = body["code"].as_str().filter(|c| !c.is_empty()) else { return bad("Body must be JSON with a code.") };
    if body.get("email").is_some_and(|e| !e.is_string()) {
        return bad("email must be a string.");
    }
    let (email, state) = accounts::login_code(code, body["email"].as_str())?;
    Ok(Reply::json(200, json!({"state": state, "account": accounts::slug(&email)})))
}

fn delete_account(id: &str) -> Reply {
    if accounts::delete(id) { Reply::json(200, json!({"deleted": id})) } else { Reply::error(404, "unknown account") }
}
