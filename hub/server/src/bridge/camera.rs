//! Camera stills and the parts that the live view shares with them: the camera URL, the worker process and ffmpeg.
use super::accounts::{Account, owner};
use super::config::{cfg, clean_command, daemon_command};
use super::{live, log};
use crate::client::call;
use crate::http::{Conn, JSON, Reply};
use crate::sync::{Event, Locked, Proc, now};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::process::{ChildStdout, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

/// Status, body and content type of an answer.
pub type Raw = (u16, Vec<u8>, String);

pub fn failure(status: u16, body: Value) -> Raw {
    (status, crate::py::dumps(&body), JSON.into())
}

pub fn reply((status, body, ctype): Raw) -> Reply {
    Reply::bytes(status, body, ctype)
}

/// The printer's camera does not always say which remote transport it uses, so callers can force one.
pub fn protocols(h: &Conn) -> String {
    let p = h.query("protocols");
    let valid = (1..=40).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_lowercase() || b == b',');
    if valid { format!("protocols={p}") } else { String::new() }
}

/// The plugin never called back with a camera URL.
pub fn mint_timed_out(raw: &Raw) -> bool {
    raw.0 == 502 && String::from_utf8_lossy(&raw.1).contains("waiting for camera URL callback")
}

/// The full camera URL, or the daemon's refusal. The URL carries credentials: it goes to the worker's stdin only.
pub fn mint_url(acc: &Account, serial: &str, query: &str) -> Result<String, Raw> {
    let path = format!("/camera/{serial}/url?full=1{}{query}", if query.is_empty() { "" } else { "&" });
    let answer = call("GET", &acc.url(&path), &[], None, 60.0).map_err(|_| failure(503, json!({"error": "daemon not reachable"})))?;
    if answer.status != 200 {
        return Err((answer.status, answer.body, answer.ctype));
    }
    let body: Value = serde_json::from_slice(&answer.body).unwrap_or_default();
    let url = body["url"].as_str().filter(|u| !u.is_empty());
    url.map(str::to_string).ok_or_else(|| failure(502, json!({"error": "the daemon sent no camera URL"})))
}

/// Starts the camera worker and hands it the URL on stdin. The worker never loads the networking plugin, so a hang in
/// the video library cannot stall the daemon. Its stderr goes to the log with `tag`.
pub fn start_worker(acc: &Account, mode: &str, url: &str, tag: String) -> io::Result<(Arc<Proc>, BufReader<ChildStdout>)> {
    let mut child =
        daemon_command(&["camera", mode], &acc.home()).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
    let errors = BufReader::new(child.stderr.take().expect("is piped"));
    std::thread::spawn(move || {
        for line in errors.split(b'\n').map_while(Result::ok) {
            log(&format!("{tag}{}", String::from_utf8_lossy(&line).trim_end()));
        }
    });
    // A failed write means that the worker is already gone: read_header finds out.
    let _ = child.stdin.take().expect("is piped").write_all(format!("{url}\n").as_bytes());
    let out = BufReader::new(child.stdout.take().expect("is piped"));
    Ok((Arc::new(Proc::new(child)), out))
}

/// The worker's first line {"status", "content_type", "info"}; None if it ended without one.
pub fn read_header(out: &mut impl BufRead) -> Option<Value> {
    let mut line = String::new();
    out.read_line(&mut line).ok()?;
    serde_json::from_str(&line).ok().filter(Value::is_object)
}

pub fn header_status(head: &Value) -> u16 {
    head["status"].as_u64().and_then(|s| s.try_into().ok()).unwrap_or(502)
}

pub fn reap(proc: &Proc, what: &str) {
    if !proc.reap() {
        log(&format!("{what} did not exit after kill"));
    }
}

/// Kills a process that outlives its time. Dropping this calls it off.
struct Deadline(Arc<Event>);

impl Deadline {
    fn new(proc: Arc<Proc>, seconds: f64) -> Self {
        let done = Arc::new(Event::default());
        let waiting = done.clone();
        std::thread::spawn(move || {
            if !waiting.wait(seconds) {
                proc.kill();
            }
        });
        Deadline(done)
    }
}

impl Drop for Deadline {
    fn drop(&mut self) {
        self.0.set();
    }
}

fn worker_snapshot(acc: &Account, serial: &str, query: &str) -> Raw {
    let url = match mint_url(acc, serial, query) {
        Ok(url) => url,
        Err(raw) => return raw,
    };
    let tag = format!("[{}] camera: ", acc.id);
    let Ok((proc, mut out)) = start_worker(acc, "snapshot", &url, tag.clone()) else {
        return failure(503, json!({"error": "cannot start the camera worker"}));
    };
    let mut body = Vec::new();
    let head = {
        let _limit = Deadline::new(proc.clone(), 90.0);
        let head = read_header(&mut out);
        let _ = out.read_to_end(&mut body);
        head
    };
    reap(&proc, &format!("{tag}worker"));
    match head {
        Some(head) => (header_status(&head), body, head["content_type"].as_str().unwrap_or(JSON).into()),
        None => failure(502, json!({"error": "camera worker failed", "stage": "worker"})),
    }
}

/// Runs ffmpeg with `data` on stdin for at most 60 s. Its output, or its error text.
fn ffmpeg(args: &[&str], data: &[u8]) -> Result<Vec<u8>, String> {
    let mut command = clean_command("ffmpeg");
    command.args(["-loglevel", "error"]).args(args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command.spawn().map_err(|e| format!("cannot start ffmpeg: {e}"))?;
    let (mut input, mut output, mut errors) = (child.stdin.take().unwrap(), child.stdout.take().unwrap(), child.stderr.take().unwrap());
    let proc = Arc::new(Proc::new(child));
    let _limit = Deadline::new(proc.clone(), 60.0);
    let (mut out, mut err) = (Vec::new(), Vec::new());
    std::thread::scope(|s| {
        s.spawn(move || input.write_all(data)); // ffmpeg may stop reading after the first frame
        s.spawn(|| errors.read_to_end(&mut err));
        let _ = output.read_to_end(&mut out);
    });
    match proc.wait(5.0) {
        Ok(Some(status)) if status.success() => Ok(out),
        _ => {
            proc.reap();
            Err(String::from_utf8_lossy(&err).into_owned())
        }
    }
}

/// The first decoded frame of a stream as JPEG, or ffmpeg's error text.
pub fn first_jpeg(format: &str, data: &[u8]) -> Result<Vec<u8>, String> {
    let jpeg = ffmpeg(&["-f", format, "-i", "-", "-frames:v", "1", "-f", "image2", "-c:v", "mjpeg", "-"], data)?;
    if jpeg.is_empty() { Err("no frame".into()) } else { Ok(jpeg) }
}

/// The last frame of a transport stream as JPEG: -update 1 writes each frame over the one before.
pub fn last_jpeg(data: &[u8]) -> Option<Vec<u8>> {
    let dir = tempfile::tempdir().ok()?;
    let out = dir.path().join("last.jpg");
    ffmpeg(&["-f", "mpegts", "-i", "-", "-update", "1", "-c:v", "mjpeg", out.to_str()?], data).ok()?;
    std::fs::read(out).ok()
}

fn fetch_still(acc: &Account, serial: &str, query: &str) -> Raw {
    let raw = worker_snapshot(acc, serial, query);
    if mint_timed_out(&raw) {
        acc.camera_timeout(serial);
    }
    if raw.0 != 200 || !raw.2.starts_with("video/h264") {
        return raw;
    }
    match first_jpeg("h264", &raw.1) {
        Ok(jpeg) => (200, jpeg, "image/jpeg".into()),
        Err(text) => {
            let from = text.char_indices().rev().nth(299).map_or(0, |(i, _)| i);
            failure(502, json!({"error": "could not decode keyframe", "stage": "decode", "detail": text[from..]}))
        }
    }
}

/// The newest good still of one printer. Only one request at a time asks the daemon.
#[derive(Default)]
struct Snap {
    runs: AtomicU64,
    last: Mutex<SnapResult>,
}

#[derive(Default)]
struct SnapResult {
    /// The JPEG and when it was taken.
    good: Option<(Vec<u8>, f64)>,
    failure: Option<Raw>,
}

fn jpeg_reply(jpeg: Vec<u8>, age: f64) -> Reply {
    Reply::bytes(200, jpeg, "image/jpeg").header("X-Snapshot-Age", format!("{age:.1}"))
}

/// `fresh`: only a picture taken after this request came in (after a light switch, say), not the cached one.
fn snapshot(acc: &Account, serial: &str, query: &str, fresh: bool) -> Reply {
    static SNAPS: LazyLock<Mutex<HashMap<String, Arc<Snap>>>> = LazyLock::new(Default::default);
    let snap = SNAPS.get().entry(serial.into()).or_default().clone();
    let (seen, asked) = (snap.runs.load(Ordering::SeqCst), now());
    let mut last = snap.last.get();
    let now = now();
    if let Some((jpeg, at)) = &last.good
        && (if fresh { *at >= asked } else { now - at < cfg().snapshot_cache })
    {
        return jpeg_reply(jpeg.clone(), now - at);
    }
    if let Some(failed) = last.failure.clone().filter(|_| snap.runs.load(Ordering::SeqCst) != seen) {
        return reply(failed); // the request we waited for failed: do not ask the daemon again at once
    }
    let raw = fetch_still(acc, serial, query);
    snap.runs.fetch_add(1, Ordering::SeqCst);
    if raw.0 == 200 && raw.2.starts_with("image/jpeg") {
        *last = SnapResult { good: Some((raw.1.clone(), crate::sync::now())), failure: None };
        return jpeg_reply(raw.1, 0.0);
    }
    last.failure = Some(raw.clone());
    reply(raw)
}

/// kind: "url" (the camera URL info, from the daemon) or "snapshot".
pub fn get(h: &Conn, kind: &str, serial: &str) -> Reply {
    let Some(acc) = owner(serial) else { return Reply::error(404, "unknown printer") };
    let (query, fresh) = (protocols(h), h.query("fresh") == "1");
    if kind == "snapshot" {
        // A printer sends one stream at a time, so an open live view is the only source of stills.
        return match live::find(serial).filter(|l| l.playing(90.0)) {
            Some(live) => match live.still(fresh) {
                Some(jpeg) => jpeg_reply(jpeg, 0.0),
                None => reply(failure(502, json!({"error": "could not decode keyframe", "stage": "decode"}))),
            },
            None => snapshot(&acc, serial, &query, fresh),
        };
    }
    let mark = if query.is_empty() { "" } else { "?" };
    match call("GET", &acc.url(&format!("/camera/{serial}/{kind}{mark}{query}")), &[], None, 90.0) {
        Err(_) => Reply::error(503, "daemon not reachable"),
        Ok(a) => {
            let raw = (a.status, a.body, a.ctype);
            if mint_timed_out(&raw) {
                acc.camera_timeout(serial);
            }
            reply(raw)
        }
    }
}
