//! The web server on the ingress port: who asks, which route answers, and how an answer leaves.
use super::access::Caller;
use super::app::App;
use super::fail::{Fail, Res};
use super::peers::same;
use super::store::log;
use crate::client;
use crate::http::{self, Conn, Reply};
use crate::py;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{self, Read};
use std::net::TcpListener;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

pub const SECRET: &str = "X-Hub-Secret";
pub const ACT_AS: &str = "X-Druckwerk-Act-As";
const USER_ID: &str = "X-Remote-User-Id";
const IDENTITY: [&str; 3] = [USER_ID, "X-Remote-User-Name", "X-Remote-User-Display-Name"];
pub const BODY_MAX: u64 = 8192;
/// Bytes of an unread body that are read before an error answer.
const DRAIN: u64 = 8 << 20;
/// Headers of the bridge's answer that belong to its own connection.
const HOP: [&str; 6] = ["connection", "keep-alive", "transfer-encoding", "content-length", "server", "date"];
/// Cross-origin isolation gives the multi-thread engine its SharedArrayBuffer. The first two isolate a tab, the third one
/// (Chrome 137 and later) a frame such as the Home Assistant sidebar.
const ISOLATION: [(&str, &str); 4] = [
    ("Cross-Origin-Opener-Policy", "same-origin"),
    ("Cross-Origin-Embedder-Policy", "require-corp"),
    ("Document-Isolation-Policy", "isolate-and-require-corp"),
    ("Cross-Origin-Resource-Policy", "same-origin"),
];

/// One request of one person.
pub struct Ask<'a> {
    pub app: &'static App,
    pub h: &'a mut Conn,
    pub c: Caller,
    /// The integration asks for this person, so this person's rules apply.
    pub act_as: bool,
}

pub fn ok(value: Value) -> Res<Reply> {
    Ok(Reply::json(200, value))
}

pub fn is_serial(s: &str) -> bool {
    (1..=40).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn is_hex(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn is_id(s: &str) -> bool {
    is_hex(s, 12)
}

fn is_spool(s: &str) -> bool {
    (1..=19).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit())
}

fn is_word(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
}

// -- answers --
fn isolated(mut headers: Vec<(&'static str, String)>) -> Vec<(&'static str, String)> {
    headers.extend(ISOLATION.map(|(k, v)| (k, v.to_string())));
    headers
}

/// Stream `length` bytes to the client; a client that leaves ends it.
pub fn send_stream(h: &Conn, from: &mut dyn Read, length: u64, ctype: &str, cache: &str) -> Reply {
    let headers = vec![("Content-Type", ctype.to_string()), ("Content-Length", length.to_string()), ("Cache-Control", cache.to_string())];
    _ = h.start(200, &isolated(headers)).and_then(|()| pass_on(h, from));
    Reply::Done
}

fn pass_on(h: &Conn, from: &mut dyn Read) -> io::Result<()> {
    let mut buffer = vec![0; 1 << 16];
    loop {
        match from.read(&mut buffer)? {
            0 => return Ok(()),
            n => h.write(&buffer[..n])?,
        }
    }
}

pub fn send_file(h: &Conn, path: &Path, ctype: &str, cache: &str) -> Res<Reply> {
    let mut file = File::open(path)?;
    let length = file.metadata()?.len();
    Ok(send_stream(h, &mut file, length, ctype, cache))
}

// -- the web UI --
fn is_ui(name: &str) -> bool {
    let view = |n: &str| n.strip_suffix(".js").is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_lowercase()));
    [
        "index.html",
        "style.css",
        "app.js",
        "api.js",
        "util.js",
        "feedback.js",
        "vendor/three.module.min.js",
        "vendor/mpegts.js",
        "vendor/snapdom.mjs",
    ]
    .contains(&name)
        || name.strip_prefix("views/").is_some_and(view)
}

fn ui(app: &App, h: &Conn, name: &str) -> Res<Reply> {
    let data = std::fs::read(app.set.ui.join(name)).map_err(|_| Fail::missing("no such file"))?;
    let ctype = match name.rsplit('.').next() {
        Some("html") => "text/html; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        _ => "text/javascript; charset=utf-8",
    };
    if !name.starts_with("vendor/") {
        return Ok(Reply::bytes(200, data, ctype)); // the app's own code has no versioned name, so it stays no-store
    }
    // The libraries are 1 MB: the browser asks each time, and a 304 answers.
    let etag = format!("\"{}\"", &format!("{:x}", Sha256::digest(&data))[..32]);
    let known = h.header("If-None-Match").unwrap_or("").split(',').any(|t| t.trim() == etag);
    let reply = if known { Reply::bytes(304, "", ctype) } else { Reply::bytes(200, data, ctype) };
    Ok(reply.header("Cache-Control", "no-cache".into()).header("ETag", etag))
}

// -- who asks --
/// (caller, act-as). The error is the answer to a request without an identity, or with an unknown act-as user.
fn caller(app: &App, h: &Conn) -> Res<(Caller, bool)> {
    let of = |name: &str| h.header(name).unwrap_or("").trim().to_string();
    let internal = h.header(SECRET).is_some_and(|s| same(s, &app.secret));
    let trusted = internal || app.set.trusted_ips.is_empty() || app.set.trusted_ips.contains(&h.peer.to_string());
    // Only the Supervisor's ingress gateway may vouch for a person.
    let [id, name, display] = if trusted { IDENTITY.map(of) } else { Default::default() };
    if !internal && id.is_empty() {
        return Err(Fail::new(401, format!("missing {USER_ID}: requests need a Home Assistant identity")));
    }
    let act_as = of(ACT_AS);
    if !internal || act_as.is_empty() {
        // Without an act-as user the integration stays admin: automations have no person.
        return Ok((Caller::new(&id, &name, &display, internal), false));
    }
    let wrong = || Fail::rule(&format!("act-as user {act_as} is not an active Home Assistant user"));
    let user = app.user(&act_as).ok_or_else(wrong)?;
    let name = py::text(&user["name"]);
    Ok((Caller::new(&act_as, &name, &name, false), true))
}

impl Ask<'_> {
    pub fn need_internal(&self) -> Res<()> {
        let fine = self.act_as || self.c.internal;
        if fine { Ok(()) } else { Err(Fail::rule("only the Home Assistant integration can do this")) }
    }

    pub fn need_ha_admin(&self) -> Res<()> {
        need_ha_admin(self.app, &self.c)
    }

    pub fn json(&mut self) -> Res<Value> {
        self.json_up_to(BODY_MAX)
    }

    /// A cross-site form can post text/plain without a preflight; only a script of our own origin sets the JSON type.
    fn need_json(&self) -> Res<()> {
        let ctype = self.h.header("Content-Type").unwrap_or("").split(';').next().unwrap_or("").trim().to_lowercase();
        if ctype == http::JSON { Ok(()) } else { Err(Fail::bad("Content-Type must be application/json.")) }
    }

    /// The body as a JSON object; no body is an empty one.
    pub fn json_up_to(&mut self, limit: u64) -> Res<Value> {
        let length = self.h.content_length().map_err(Fail::bad)?;
        if length == 0 {
            return Ok(json!({}));
        }
        self.need_json()?;
        if length > limit {
            return Err(Fail::bad("Body too large."));
        }
        let body: Value = serde_json::from_slice(&self.h.body(length)?).map_err(|e| Fail::bad(format!("Body is not JSON: {e}")))?;
        if body.is_object() { Ok(body) } else { Err(Fail::bad("Body must be a JSON object.")) }
    }

    /// Stream a bridge answer to the client: the camera stream has no length.
    pub fn proxy(&mut self, path: &str, query: &str) -> Res<Reply> {
        let length = self.h.content_length().map_err(Fail::bad)?;
        let body = self.h.body(length)?;
        let url = self.app.bridge_url(&if query.is_empty() { path.to_string() } else { format!("{path}?{query}") });
        let ctype = self.h.header("Content-Type").map(|v| ("Content-Type", v));
        let headers: Vec<(&str, &str)> = ctype.into_iter().collect();
        let answer = client::stream(&self.h.method, &url, &headers, Some(body.as_slice()).filter(|b| !b.is_empty()))
            .map_err(|e| Fail::new(502, format!("bridge is not reachable: {}", e.message)))?;
        let passed = answer.headers().iter().filter(|(k, _)| !HOP.contains(&k.as_str()));
        let headers: Vec<(&str, String)> = passed.map(|(k, v)| (k.as_str(), String::from_utf8_lossy(v.as_bytes()).into_owned())).collect();
        let started = self.h.start(answer.status().as_u16(), &headers);
        _ = started.and_then(|()| pass_on(self.h, &mut answer.into_body().into_reader()));
        Ok(Reply::Done)
    }

    fn route(&mut self, method: &str, path: &[&str]) -> Res<Reply> {
        match path {
            ["setup" | "ha" | "peers" | "remotes" | "remote-printers" | "integration", ..]
                if path != ["integration"] && path[0] == "integration" =>
            {
                self.integration(method, &path[1..])
            }
            ["setup" | "ha" | "peers" | "remotes" | "remote-printers" | "integration" | "bridge", rest @ ..] => {
                self.need_ha_admin()?;
                self.admin(method, path[0], rest)
            }
            ["printers", rest @ ..] => self.printers(method, rest),
            ["queue", rest @ ..] => self.queue(method, rest),
            ["jobs", rest @ ..] => self.slices(method, rest),
            ["history", rest @ ..] => self.history(method, rest),
            _ => self.other(method, path),
        }
    }

    fn integration(&mut self, method: &str, path: &[&str]) -> Res<Reply> {
        match (method, path) {
            ("GET", ["printers", serial, _]) if !is_serial(serial) => not_found(),
            ("GET", path) => self.integration_get(path),
            ("PUT", ["options"]) => self.integration_options(),
            ("POST", ["printers", serial, what @ ("light" | "rfid")]) if is_serial(serial) => self.integration_post(serial, what),
            _ => not_found(),
        }
    }

    fn admin(&mut self, method: &str, area: &str, path: &[&str]) -> Res<Reply> {
        match (method, area, path) {
            ("GET", "integration", []) => self.integration_address(),
            ("GET", "setup", []) => self.setup(),
            ("POST", "setup", ["login", step @ ("start" | "code")]) => self.login(step),
            ("DELETE", "setup", ["accounts", id]) => self.delete_account(id),
            ("PUT", "setup", ["printers", serial]) if is_serial(serial) => self.put_printer(serial),
            ("DELETE", "setup", ["printers", serial]) if is_serial(serial) => self.delete_printer(serial),
            ("GET", "ha", ["users"]) => ok(json!(self.app.ha_users()?)),
            ("GET", "ha", ["entities"]) => self.entities(),
            ("POST", "ha", ["switches"]) => self.create_switch(),
            ("GET", "peers", []) => self.peers(),
            ("POST", "peers", []) => self.add_peer(),
            ("DELETE", "peers", [peer]) => self.delete_peer(peer),
            ("GET", "remotes", []) => ok(json!(self.app.remotes.views())),
            ("POST", "remotes", []) => self.add_remote(),
            ("DELETE", "remotes", [key]) => self.delete_remote(key),
            ("GET", "remote-printers", []) => ok(json!(self.app.remotes.printers())),
            ("POST", "remote-printers", [serial, "jobs", id, action @ ("cancel" | "move")]) if is_id(id) => {
                self.remote_request(serial, id, action)
            }
            // The bridge's own page and API (account login).
            ("GET" | "POST" | "DELETE", "bridge", path) => {
                let query = self.h.query.clone();
                self.proxy(&format!("/{}", path.join("/")), &query)
            }
            _ => not_found(),
        }
    }

    fn printers(&mut self, method: &str, path: &[&str]) -> Res<Reply> {
        match (method, path) {
            ("GET", []) => self.printer_views(),
            ("GET", [serial, "camera"]) => self.camera(serial),
            ("GET", [serial, "cover"]) => self.cover(serial),
            ("POST", [serial, "drying"]) => self.dry(serial),
            ("POST", [serial, "drying", "stop"]) => self.stop_dry(serial),
            ("POST", [serial, "light"]) => self.light(serial),
            ("POST", [serial, "pause"]) => self.pause(serial),
            ("POST", [serial, "resume"]) => self.resume(serial),
            ("POST", [serial, "stop"]) => self.stop(serial),
            ("POST", [serial, "hms"]) => self.hms(serial),
            ("POST", [serial, "skip"]) => self.skip_objects(serial),
            ("POST", [serial, "skip", "suggest"]) => self.suggest_skip(serial),
            ("POST", [serial, "plate"]) => self.set_plate(serial),
            ("POST", [serial, "plate", "detect"]) => self.detect_plate(serial),
            ("POST", [serial, "plate", "clear"]) => self.clear_plate(serial),
            ("POST", [serial, "nozzle-request"]) if is_serial(serial) => self.request_nozzle(serial),
            ("POST", [serial, start @ ("start" | "start-next")]) => self.start(serial, *start == "start"),
            _ => not_found(),
        }
    }

    fn queue(&mut self, method: &str, path: &[&str]) -> Res<Reply> {
        match (method, path) {
            ("GET", []) => ok(self.app.bound(&self.c).snapshot()),
            ("POST", []) => self.add_job(),
            (_, [id, ..]) if !is_id(id) => not_found(),
            ("GET", [id]) => ok(self.app.bound(&self.c).get_job(id)?),
            ("GET", [id, "plate.png"]) => self.plate_picture(id),
            ("GET", [id, "gcode"]) => self.job_gcode(id),
            ("GET", [id, "source"]) => self.job_source(id),
            ("DELETE", [id, "comments", comment]) if is_hex(comment, 8) => ok(self.app.bound(&self.c).delete_comment(id, comment)?),
            ("POST", [id, action]) => self.change_job(id, action),
            _ => not_found(),
        }
    }

    fn slices(&mut self, method: &str, path: &[&str]) -> Res<Reply> {
        match (method, path) {
            ("POST", []) => {
                let owner = self.c.user_id.clone();
                ok(self.app.slicer.upload(self.h, &owner)?)
            }
            (_, [id, ..]) if !is_id(id) => not_found(),
            (method, [id, rest @ ..]) => {
                let job = self.own_slice(id)?;
                match (method, rest) {
                    ("GET", []) => self.slice(&job),
                    ("GET", [name @ ("plate.png" | "plate.gcode")]) => self.app.slicer.slice_file(&job, name),
                    ("GET", ["model"]) => self.slice_model(&job),
                    ("POST", ["model"]) => self.app.slicer.upload_part(self.h, job),
                    ("POST", ["gcode"]) => self.take_gcode(job),
                    ("POST", ["print"]) => self.print_slice(job),
                    ("POST", ["queue"]) => {
                        let body = self.json()?;
                        ok(super::jobs::queue_slice(self.app, &self.c, &job, &body, None)?)
                    }
                    _ => not_found(),
                }
            }
            _ => not_found(),
        }
    }

    fn history(&mut self, method: &str, path: &[&str]) -> Res<Reply> {
        match (method, path) {
            ("GET", []) => self.prints(),
            (_, [id, _]) if !is_serial(id) => not_found(),
            ("GET", [id, "settings"]) => self.print_settings(id),
            ("GET", [id, "file"]) => self.print_file(id),
            ("GET", [id, "gcode"]) => self.print_gcode(id),
            ("GET", [id, "objects"]) => self.print_objects(id),
            ("GET", [id, "cover"]) => self.print_cover(id),
            ("GET", [id, "frame"]) => self.print_frame(id),
            ("POST", [id, "queue"]) => self.print_again(id),
            _ => not_found(),
        }
    }

    fn other(&mut self, method: &str, path: &[&str]) -> Res<Reply> {
        match (method, path) {
            ("GET", ["me"]) => self.me(),
            ("GET", ["events"]) => self.events(),
            ("POST", ["feedback"]) => {
                self.need_json()?;
                self.feedback()
            }
            ("GET", ["engine", "filament"]) => self.engine_filament(),
            ("GET", ["spools"]) => ok(json!(self.visible_spools()?)),
            ("POST", ["spools"]) => self.add_spool(),
            ("GET", ["spools", id, "prints"]) if is_spool(id) => self.spool_prints(id),
            ("PUT", ["spools", id]) if is_spool(id) => self.change_spool(id),
            ("DELETE", ["spools", id]) if is_spool(id) => self.delete_spool(id),
            ("POST", ["spools", id, "load-request"]) if is_spool(id) => self.request_load(id),
            ("GET", ["load-requests"]) => self.requests(true),
            ("GET", ["nozzle-requests"]) => self.requests(false),
            ("DELETE", ["load-requests", id]) if is_id(id) => self.delete_request(id, true),
            ("DELETE", ["nozzle-requests", id]) if is_id(id) => self.delete_request(id, false),
            ("GET", ["files"]) => self.files(),
            ("PUT", ["upload", name]) => self.upload(name),
            ("POST", [kind @ ("actions" | "tools"), name]) if is_word(name) => self.action(name, *kind == "tools"),
            ("GET", ["grants"]) => self.grants(),
            ("POST", ["grants"]) => self.add_grant(),
            ("DELETE", ["grants", id]) if is_id(id) => ok(self.app.bound(&self.c).remove_grant(id)?),
            _ => not_found(),
        }
    }
}

pub fn not_found() -> Res<Reply> {
    Err(Fail::missing("not found"))
}

pub fn need_ha_admin(app: &App, c: &Caller) -> Res<()> {
    if app.is_admin_caller(c) { Ok(()) } else { Err(Fail::rule("only Home Assistant admins can do this")) }
}

fn answer(app: &'static App, h: &mut Conn) -> Res<Reply> {
    let (method, path) = (h.method.clone(), h.path.clone());
    let path = path.strip_prefix('/').unwrap_or(&path);
    // These files carry no data, so they load without an identity; the API behind them does not.
    if method == "GET" && (path.is_empty() || is_ui(path)) {
        return ui(app, h, if path.is_empty() { "index.html" } else { path });
    }
    #[cfg(debug_assertions)]
    if let Some(name) = path.strip_prefix("__test/") {
        return super::testhook::run(app, h, name);
    }
    let (c, act_as) = caller(app, h)?;
    if let Some(name) = path.strip_prefix("engine/").filter(|n| method == "GET" && !n.is_empty()) {
        return app.slicer.engine_file(h, name);
    }
    let Some(api) = path.strip_prefix("api/") else { return not_found() };
    let segments: Vec<&str> = api.split('/').collect();
    let reply = Ask { app, h, c, act_as }.route(&method, &segments)?;
    if method != "GET" {
        // Before the answer, so a client that reads it and then polls the events sees the change.
        app.sync_logged();
    }
    Ok(reply)
}

fn handle(app: &'static App, h: &mut Conn) -> Reply {
    let reply = answer(app, h).unwrap_or_else(|e| {
        h.drain(DRAIN);
        let mut body = json!({"error": e.text});
        if e.status == 503 {
            body["retry"] = json!(true);
        }
        Reply::json(e.status, body)
    });
    match reply {
        Reply::Full { status, ctype, body, headers } => Reply::Full { status, ctype, body, headers: isolated(headers) },
        Reply::Done => Reply::Done,
    }
}

pub fn serve(app: &'static App, listener: TcpListener) {
    // A client that stops sending must not hold a thread.
    http::serve(listener, Duration::from_secs(120), Arc::new(move |h: &mut Conn| handle(app, h)), Arc::new(|m: &str| log(m)));
}
