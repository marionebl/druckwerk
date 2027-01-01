//! Home Assistant access: the REST API through the Supervisor, and the websocket for registries, users and events.
use super::fail::{Fail, Res};
use super::store::{log, wall};
use crate::client;
use crate::sync::{Event, Locked, now};
use serde_json::{Map, Value, json};
use std::net::TcpStream;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tungstenite::{Message, WebSocket};

/// 503: Home Assistant cannot answer right now; the page shows the text and tries again.
const RESTARTING: &str = "Home Assistant is restarting. This page tries again in a few seconds.";

fn restarting() -> Fail {
    Fail::new(503, RESTARTING)
}

fn refused(text: impl Into<String>) -> Fail {
    Fail::new(502, text)
}

struct Socket(WebSocket<TcpStream>);

enum Heard {
    Message(Value),
    /// Something else arrived, such as a pong.
    Alive,
    Silence,
}

impl Socket {
    fn open(url: &str, timeout: Duration) -> Result<Self, String> {
        let rest = url.strip_prefix("ws://").ok_or("the websocket address must start with ws://")?;
        let host = rest.split('/').next().unwrap_or(rest);
        let address = if host.contains(':') { host.to_string() } else { format!("{host}:80") };
        let stream = TcpStream::connect(address).map_err(|e| e.to_string())?;
        _ = stream.set_read_timeout(Some(timeout)).and_then(|()| stream.set_write_timeout(Some(timeout)));
        let (ws, _) = tungstenite::client(url, stream).map_err(|e| e.to_string())?;
        Ok(Socket(ws))
    }

    fn send(&mut self, message: &Value) -> Result<(), String> {
        self.0.send(Message::text(message.to_string())).map_err(|e| e.to_string())
    }

    fn hear(&mut self) -> Result<Heard, String> {
        use std::io::ErrorKind::{TimedOut, WouldBlock};
        match self.0.read() {
            Ok(Message::Text(text)) => serde_json::from_str(&text).map(Heard::Message).map_err(|e| e.to_string()),
            Ok(Message::Close(_)) => Err("websocket closed".into()),
            Ok(_) => Ok(Heard::Alive),
            Err(tungstenite::Error::Io(e)) if [TimedOut, WouldBlock].contains(&e.kind()) => Ok(Heard::Silence),
            Err(e) => Err(e.to_string()),
        }
    }

    /// The next JSON message; silence is an error here.
    fn next(&mut self) -> Result<Value, String> {
        loop {
            match self.hear()? {
                Heard::Message(m) => return Ok(m),
                Heard::Alive => {}
                Heard::Silence => return Err("no answer".into()),
            }
        }
    }
}

pub struct Ha {
    core: String,
    ws_url: String,
    token: String,
    states: Mutex<(f64, Arc<Map<String, Value>>)>,
}

impl Ha {
    pub fn new(core: &str, ws_url: &str, token: &str) -> Self {
        Ha { core: core.trim_end_matches('/').into(), ws_url: ws_url.into(), token: token.into(), states: Mutex::default() }
    }

    // -- REST --
    fn rest(&self, method: &str, path: &str, body: Option<&Value>, timeout: f64) -> Res<Value> {
        let bearer = format!("Bearer {}", self.token);
        let headers = [("Authorization", bearer.as_str()), ("Content-Type", "application/json")];
        let data = body.map(|b| b.to_string());
        let url = format!("{}{path}", self.core);
        let answer = client::call(method, &url, &headers, data.as_deref().map(str::as_bytes), timeout).map_err(|_| restarting())?;
        let parsed = serde_json::from_slice::<Value>(&answer.body);
        match answer.status {
            200..=299 => Ok(parsed.unwrap_or_default()),
            // The gateway has nothing behind it while Home Assistant starts.
            502..=504 => Err(restarting()),
            status => {
                let raw = || String::from_utf8_lossy(&answer.body).chars().take(300).collect();
                let text = parsed.map_or_else(|_| raw(), |d| crate::py::text(&crate::py::first(&d, &["message", "error"], d.clone())));
                Err(refused(format!("Home Assistant answered {status}: {text}")))
            }
        }
    }

    /// All states by entity id, kept for 3 s, so a page of printers is one request.
    pub fn states(&self) -> Res<Arc<Map<String, Value>>> {
        {
            let states = self.states.get();
            if wall() - states.0 < 3.0 {
                return Ok(states.1.clone());
            }
        }
        let Value::Array(list) = self.rest("GET", "/states", None, 15.0)? else { return Err(refused("Home Assistant gave no states")) };
        let by_id: Map<String, Value> = list.into_iter().filter_map(|s| Some((s["entity_id"].as_str()?.to_string(), s))).collect();
        let by_id = Arc::new(by_id);
        *self.states.get() = (wall(), by_id.clone());
        Ok(by_id)
    }

    #[cfg(debug_assertions)]
    pub fn forget_states(&self) {
        *self.states.get() = Default::default();
    }

    pub fn call_service(&self, domain: &str, service: &str, data: &Value, response: bool) -> Res<Value> {
        let query = if response { "?return_response" } else { "" };
        self.rest("POST", &format!("/services/{domain}/{service}{query}"), Some(data), 360.0)
    }

    pub fn fire_event(&self, kind: &str, data: &Value) -> Res<()> {
        self.rest("POST", &format!("/events/{kind}"), Some(data), 15.0).map(|_| ())
    }

    // -- websocket --
    fn connect(&self, timeout: Duration) -> Res<Socket> {
        let mut ws = Socket::open(&self.ws_url, timeout).map_err(|_| restarting())?;
        if ws.next().map_err(|_| restarting())?["type"] != "auth_required" {
            return Err(refused("unexpected websocket greeting"));
        }
        ws.send(&json!({"type": "auth", "access_token": self.token})).map_err(|_| restarting())?;
        if ws.next().map_err(|_| restarting())?["type"] != "auth_ok" {
            return Err(refused("websocket login refused"));
        }
        Ok(ws)
    }

    /// One websocket command on its own short connection, for rare calls (registries, users).
    pub fn command(&self, kind: &str, fields: Value) -> Res<Value> {
        let failed = |e: String| refused(format!("Home Assistant websocket failed: {e}"));
        let mut ws = self.connect(Duration::from_secs(30))?;
        let mut message = fields;
        message["id"] = json!(1);
        message["type"] = json!(kind);
        ws.send(&message).map_err(failed)?;
        loop {
            let mut m = ws.next().map_err(failed)?;
            if m["id"] == 1 && m["type"] == "result" {
                if m["success"] == true {
                    return Ok(m["result"].take());
                }
                return Err(refused(m["error"]["message"].as_str().unwrap_or("command failed")));
            }
        }
    }

    /// Calls `heard(event data, user id)` for each event of one type; it connects again until `stop` is set.
    pub fn watch_events(&self, kind: &str, stop: &Event, idle: f64, heard: &dyn Fn(&Value, Option<&str>)) {
        let mut pause = 2.0;
        while !stop.is_set() {
            let start = now();
            if let Err(e) = self.watch_once(kind, stop, idle, heard) {
                if now() - start > 60.0 {
                    log(&format!("{kind} watcher: {e}; connecting again"));
                    pause = 2.0;
                }
                stop.wait(pause);
                pause = f64::min(pause * 2.0, 60.0);
            }
        }
    }

    fn watch_once(&self, kind: &str, stop: &Event, idle: f64, heard: &dyn Fn(&Value, Option<&str>)) -> Result<(), String> {
        let mut ws = self.connect(Duration::from_secs_f64(idle)).map_err(|e| e.text)?;
        ws.send(&json!({"id": 1, "type": "subscribe_events", "event_type": kind}))?;
        let mut pinged = false;
        while !stop.is_set() {
            match ws.hear()? {
                // An idle socket is normal; a ping that nothing answers is a dead one.
                Heard::Silence if pinged => return Err("no answer to the websocket ping".into()),
                Heard::Silence => {
                    ws.0.send(Message::Ping(Default::default())).map_err(|e| e.to_string())?;
                    pinged = true;
                }
                Heard::Alive => pinged = false,
                Heard::Message(m) => {
                    pinged = false;
                    if m["type"] == "event" {
                        let call = || heard(&m["event"]["data"], m["event"]["context"]["user_id"].as_str());
                        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(call)).is_err() {
                            log(&format!("{kind} callback failed"));
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// Like `watch_events` for state changes: `heard(entity id, new state)`.
    pub fn watch_states(&self, stop: &Event, heard: &dyn Fn(&str, &str)) {
        self.watch_events("state_changed", stop, 60.0, &|data, _| {
            if let (Some(entity), Some(state)) = (data["entity_id"].as_str(), data["new_state"]["state"].as_str()) {
                heard(entity, state);
            }
        });
    }
}
