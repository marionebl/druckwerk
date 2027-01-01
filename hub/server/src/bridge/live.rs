//! The live camera: one upstream per printer from a camera worker process, fanned out to any number of viewers.
use super::accounts::{self, Account, owner};
use super::camera::{self, Raw, failure, header_status, mint_url, read_header, reap, start_worker};
use super::config::{cfg, clean_command};
use super::log;
use crate::http::{Conn, Reply};
use crate::sync::{Event, Locked, Proc, now, sleep};
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::process::{ChildStdout, Stdio};
use std::sync::{Arc, Condvar, LazyLock, Mutex};

const TS_PACKET: usize = 188;
const PAT_PID: u16 = 0;
const PMT_PID: u16 = 0x1000; // ffmpeg's mpegts muxer puts the PMT here
const QUEUE_MAX: usize = 2048;
const HEAD_MAX: usize = 262_144;

type Chunk = Arc<Vec<u8>>;

/// The queue of chunks for one viewer.
#[derive(Default)]
struct Viewer {
    queue: Mutex<(VecDeque<Chunk>, bool)>,
    changed: Condvar,
}

impl Viewer {
    /// False when the viewer cannot keep up.
    fn push(&self, chunk: Chunk) -> bool {
        let mut q = self.queue.get();
        let fits = q.0.len() < QUEUE_MAX;
        if fits {
            q.0.push_back(chunk);
            self.changed.notify_one();
        }
        fits
    }

    fn end(&self, discard: bool) {
        let mut q = self.queue.get();
        if discard {
            q.0.clear();
        }
        q.1 = true;
        self.changed.notify_one();
    }

    /// Blocks for the next chunk; None after the end.
    fn next(&self) -> Option<Chunk> {
        let mut q = self.changed.wait_while(self.queue.get(), |q| q.0.is_empty() && !q.1).unwrap_or_else(|e| e.into_inner());
        q.0.pop_front()
    }
}

#[derive(Default)]
struct State {
    viewers: Vec<Arc<Viewer>>,
    closed: bool,
    /// Why there is no stream.
    error: Option<Raw>,
    /// The content type that viewers get.
    ctype: String,
    /// JPEG mode: the newest part, whole.
    jpeg: Option<Chunk>,
    /// H.264 mode: TS chunks since the last keyframe and the newest PAT and PMT, so a joiner decodes at once.
    gop: Vec<Chunk>,
    psi: [Vec<u8>; 2],
    /// The camera worker, and the ffmpeg that muxes its video.
    worker: Option<Arc<Proc>>,
    muxer: Option<Arc<Proc>>,
    /// Counts the joins; an idle timer closes only when no viewer joined since it was armed.
    joins: u64,
    armed: Option<u64>,
    stats: Stats,
}

/// Numbers for the log lines.
#[derive(Default)]
struct Stats {
    /// Name and seconds since the start.
    marks: Vec<(&'static str, f64)>,
    /// The first upstream bytes, to log which NAL units came before the first keyframe.
    head: Vec<u8>,
    first: Option<f64>,
    last_read: f64,
    stalls: u32,
    longest: f64,
    bytes: usize,
}

pub struct Live {
    acc: Arc<Account>,
    serial: String,
    query: String,
    /// Stays open without viewers.
    keep: bool,
    started: f64,
    /// Set on the first frame, or on failure.
    ready: Event,
    /// When the worker sent data last.
    beat: Mutex<f64>,
    state: Mutex<State>,
    /// The first chunk of a GOP and its keyframe as JPEG: one decode per keyframe, shared by parallel stills.
    decoded: Mutex<Option<(Chunk, Option<Vec<u8>>)>>,
}

/// Serial to upstream. Lock order: this before a Live's state.
static LIVES: LazyLock<Mutex<HashMap<String, Arc<Live>>>> = LazyLock::new(Default::default);

pub fn find(serial: &str) -> Option<Arc<Live>> {
    LIVES.get().get(serial).cloned()
}

/// NAL unit types of an Annex-B H.264 stream, run-length coded: "7 8 5 1x14" (5 IDR, 1 other slice, 6 SEI, 7 SPS, 8 PPS).
fn nal_types(raw: &[u8]) -> String {
    let mut runs: Vec<(u8, u32)> = vec![];
    let mut i = 0;
    while i + 3 < raw.len() && runs.len() < 40 {
        if raw[i..i + 3] != [0, 0, 1] {
            i += 1;
            continue;
        }
        let kind = raw[i + 3] & 0x1F;
        match runs.last_mut().filter(|r| r.0 == kind) {
            Some(run) => run.1 += 1,
            None => runs.push((kind, 1)),
        }
        i += 3;
    }
    let words: Vec<String> = runs.iter().map(|(t, n)| if *n == 1 { t.to_string() } else { format!("{t}x{n}") }).collect();
    if words.is_empty() { "none".into() } else { words.join(" ") }
}

/// Notes the newest PAT and PMT of whole TS packets, and returns the offset of the last keyframe start.
fn scan_ts(chunk: &[u8], psi: &mut [Vec<u8>; 2]) -> Option<usize> {
    let mut key = None;
    for (i, p) in chunk.as_chunks::<TS_PACKET>().0.iter().enumerate() {
        match u16::from(p[1] & 0x1F) << 8 | u16::from(p[2]) {
            PAT_PID => psi[0] = p.to_vec(),
            PMT_PID => psi[1] = p.to_vec(),
            // a payload start with the random access flag
            _ if p[1] & 0x40 != 0 && p[3] & 0x20 != 0 && p[4] != 0 && p[5] & 0x40 != 0 => key = Some(i * TS_PACKET),
            _ => {}
        }
    }
    key
}

impl Live {
    fn new(acc: Arc<Account>, serial: &str, query: String, keep: bool) -> Live {
        Live {
            acc,
            serial: serial.into(),
            query,
            keep,
            started: now(),
            ready: Event::default(),
            beat: Mutex::new(now()),
            state: Mutex::default(),
            decoded: Mutex::default(),
        }
    }

    fn open(acc: Arc<Account>, serial: &str, query: String, keep: bool) -> Arc<Live> {
        let live = Arc::new(Live::new(acc, serial, query, keep));
        let running = live.clone();
        std::thread::spawn(move || {
            running.run();
            running.close();
        });
        live
    }

    fn log(&self, text: &str) {
        log(&format!("live {}: {text}", self.serial));
    }

    // -- upstream --

    fn run(self: &Arc<Self>) {
        // Minting fails now and then (the plugin never calls back); a second mint usually works at once.
        for again in [true, false] {
            let Err(error) = self.stream() else { return };
            let timed_out = camera::mint_timed_out(&error);
            let mut state = self.state.get();
            if !(again && timed_out && !state.closed) {
                state.error.get_or_insert(error);
                return;
            }
            drop(state);
            self.log("camera URL timed out, minting again");
        }
    }

    /// Streams from a camera worker until it ends. Err when no stream came.
    fn stream(self: &Arc<Self>) -> Result<(), Raw> {
        let url = mint_url(&self.acc, &self.serial, &self.query).inspect_err(|e| {
            if camera::mint_timed_out(e) {
                self.acc.camera_timeout(&self.serial);
            }
        })?;
        *self.beat.get() = now();
        let (worker, mut out) = start_worker(&self.acc, "live", &url, format!("live {}: ", self.serial))
            .map_err(|e| failure(503, json!({"error": format!("cannot start the camera worker: {e}")})))?;
        self.adopt(|s| &mut s.worker, &worker);
        let watching = self.clone();
        std::thread::spawn(move || watching.watch(&worker));
        let head = read_header(&mut out);
        self.mark("headers");
        let Some(head) = head else { return Err(failure(502, json!({"error": "camera worker failed", "stage": "worker"}))) };
        let ctype = head["content_type"].as_str().unwrap_or_default();
        if head["status"] != 200 {
            let mut body = Vec::new();
            let _ = out.read_to_end(&mut body);
            return Err((header_status(&head), body, ctype.into()));
        }
        let streamed = if ctype.starts_with("video/h264") {
            self.state.get().ctype = "video/mp2t".into();
            self.run_h264(out, &head["info"])
        } else if ctype.starts_with("multipart/x-mixed-replace") {
            self.state.get().ctype = ctype.into();
            self.run_jpeg(out)
        } else {
            return Err(failure(502, json!({"error": "unexpected live stream type"})));
        };
        match streamed {
            Err(e) if !self.ready.is_set() => Err(failure(503, json!({"error": format!("camera worker failed: {e}")}))),
            _ => Ok(()),
        }
    }

    /// Stores a child where close() finds it; kills it when close() already ran.
    fn adopt(&self, place: impl Fn(&mut State) -> &mut Option<Arc<Proc>>, proc: &Arc<Proc>) {
        let mut state = self.state.get();
        *place(&mut state) = Some(proc.clone());
        if state.closed {
            drop(state);
            reap(proc, "a late camera process");
        }
    }

    /// Stops a worker whose tunnel stalls: it neither sends nor ends.
    fn watch(&self, worker: &Proc) {
        let limit = cfg().worker_stall;
        while worker.running() {
            if now() - *self.beat.get() > limit {
                self.log(&format!("no data for {limit:.0}s, stopping the worker"));
                return worker.kill();
            }
            sleep(limit.min(5.0));
        }
    }

    fn run_h264(self: &Arc<Self>, mut video: BufReader<ChildStdout>, info: &Value) -> io::Result<()> {
        // The raw stream has no timestamps: stamp frames at the advertised rate (15 if unknown).
        // Short probing keeps the start fast. Stream copy needs a camera feed without B-frames.
        let rate = &info["frame_rate"];
        let rate = rate.as_f64().or_else(|| rate.as_str()?.trim().parse().ok()).filter(|r| (1.0..=60.0).contains(r)).unwrap_or(15.0);
        let mut child = clean_command("ffmpeg")
            .args(["-loglevel", "error", "-probesize", "32", "-analyzeduration", "0", "-framerate", &rate.to_string()])
            .args(["-f", "h264", "-i", "-", "-c", "copy", "-flush_packets", "1", "-f", "mpegts", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let (mut input, output) = (child.stdin.take().expect("is piped"), child.stdout.take().expect("is piped"));
        self.adopt(|s| &mut s.muxer, &Arc::new(Proc::new(child)));
        let reading = self.clone();
        std::thread::spawn(move || {
            reading.read_ts(output);
            reading.close();
        });
        loop {
            let data = video.fill_buf()?;
            let n = data.len();
            if n == 0 {
                return Ok(());
            }
            self.got(data, true);
            if input.write_all(data).is_err() {
                return Ok(()); // ffmpeg is gone; read_ts and close() finish up
            }
            video.consume(n);
        }
    }

    fn read_ts(&self, mut output: ChildStdout) {
        let (mut buf, mut rest) = (vec![0; 65536], Vec::new());
        while let Ok(n) = output.read(&mut buf) {
            if n == 0 {
                return;
            }
            self.mark("ts");
            rest.extend_from_slice(&buf[..n]);
            let whole = rest.len() / TS_PACKET * TS_PACKET;
            if whole == 0 {
                continue;
            }
            let tail = rest.split_off(whole);
            let chunk = Arc::new(std::mem::replace(&mut rest, tail));
            let mut state = self.state.get();
            let key = scan_ts(&chunk, &mut state.psi);
            match key {
                Some(at) => state.gop = vec![if at == 0 { chunk.clone() } else { Arc::new(chunk[at..].to_vec()) }],
                None if !state.gop.is_empty() => state.gop.push(chunk.clone()),
                None => {}
            }
            self.broadcast(&mut state, &chunk);
            drop(state);
            if key.is_some() {
                self.mark_ready();
            }
        }
    }

    fn run_jpeg(&self, mut parts: BufReader<ChildStdout>) -> io::Result<()> {
        let mut line = Vec::new();
        loop {
            line.clear();
            if parts.read_until(b'\n', &mut line)? == 0 {
                return Ok(());
            }
            if !line.starts_with(b"--") {
                continue;
            }
            let (mut part, mut length) = (line.clone(), 0);
            loop {
                line.clear();
                parts.read_until(b'\n', &mut line)?;
                part.extend_from_slice(&line);
                let text = String::from_utf8_lossy(&line).trim().to_ascii_lowercase();
                if text.is_empty() {
                    break;
                }
                if let Some(v) = text.strip_prefix("content-length:") {
                    length = v.trim().parse().map_err(io::Error::other)?;
                }
            }
            let mut body = Vec::new();
            if (&mut parts).take(length).read_to_end(&mut body)? < length as usize {
                return Ok(());
            }
            part.extend_from_slice(&body);
            parts.read_until(b'\n', &mut part)?; // the line break after the body
            self.got(&body, false);
            let mut state = self.state.get();
            state.jpeg = Some(Arc::new(body));
            self.broadcast(&mut state, &Arc::new(part));
            drop(state);
            self.mark_ready();
        }
    }

    fn mark(&self, name: &'static str) {
        let marks = &mut self.state.get().stats.marks;
        if !marks.iter().any(|(n, _)| *n == name) {
            marks.push((name, now() - self.started));
        }
    }

    fn got(&self, data: &[u8], video: bool) {
        self.mark("data");
        let now = now();
        *self.beat.get() = now;
        let s = &mut self.state.get().stats;
        if s.first.is_some() {
            let gap = now - s.last_read;
            if gap > cfg().live_stall {
                s.stalls += 1;
                s.longest = s.longest.max(gap);
            }
        } else if video && s.head.len() < HEAD_MAX {
            s.head.extend_from_slice(data);
        }
        s.last_read = now;
        s.bytes += data.len();
    }

    fn mark_ready(&self) {
        let s = &mut self.state.get().stats;
        if s.first.is_none() {
            let first = now() - self.started;
            s.first = Some(first);
            let marks: Vec<String> = s.marks.iter().map(|(name, at)| format!("{name} {at:.1}s")).collect();
            self.log(&format!("first frame after {first:.1}s ({}; NAL types before it: {})", marks.join(", "), nal_types(&s.head)));
            s.head = Vec::new();
        }
        self.ready.set();
    }

    fn broadcast(self: &Live, state: &mut State, chunk: &Chunk) {
        state.viewers.retain(|v| {
            let keeps_up = v.push(chunk.clone());
            if !keeps_up {
                v.end(true); // a viewer that cannot keep up must not hold memory
            }
            keeps_up
        });
        if state.viewers.is_empty() {
            self.arm_idle(state); // a dropped viewer's handler may be stuck in a write and not call leave()
        }
    }

    /// Closes after live_idle seconds without viewers.
    fn arm_idle(&self, state: &mut State) {
        if state.closed || self.keep || state.armed == Some(state.joins) {
            return;
        }
        let joins = state.joins;
        state.armed = Some(joins);
        let serial = self.serial.clone();
        std::thread::spawn(move || {
            sleep(cfg().live_idle);
            idle_close(&serial, joins);
        });
    }

    // -- viewers --

    /// The queue starts at a keyframe or a part boundary.
    fn join(&self) -> Arc<Viewer> {
        let viewer = Arc::new(Viewer::default());
        let mut state = self.state.get();
        if state.closed {
            viewer.end(false);
            return viewer;
        }
        state.joins += 1;
        if let Some(jpeg) = &state.jpeg {
            let mut part = format!("--frame\r\nContent-Type: image/jpeg\r\nContent-Length: {}\r\n\r\n", jpeg.len()).into_bytes();
            part.extend_from_slice(jpeg);
            part.extend_from_slice(b"\r\n");
            viewer.push(Arc::new(part));
        } else if !state.gop.is_empty() {
            viewer.push(Arc::new(state.psi.concat()));
            state.gop.iter().for_each(|chunk| _ = viewer.push(chunk.clone()));
        }
        state.viewers.push(viewer.clone());
        viewer
    }

    fn leave(&self, viewer: &Arc<Viewer>) {
        let mut state = self.state.get();
        state.viewers.retain(|v| !Arc::ptr_eq(v, viewer));
        if state.viewers.is_empty() {
            self.arm_idle(&mut state);
        }
    }

    fn close(&self) {
        let (worker, muxer) = {
            let mut state = self.state.get();
            if std::mem::replace(&mut state.closed, true) {
                return;
            }
            std::mem::take(&mut state.viewers).iter().for_each(|v| v.end(false));
            if !self.ready.is_set() && state.error.is_none() {
                state.error = Some(failure(502, json!({"error": "stream ended before the first frame"})));
            }
            let (age, s) = (now() - self.started, &state.stats);
            self.log(&match s.first {
                None => format!("no frame, ended after {age:.1}s ({})", state.error.as_ref().map_or(0, |e| e.0)),
                Some(first) => format!(
                    "ended after {age:.0}s, first frame after {first:.1}s, {:.1} MB, {} stalls over {:.0}s, longest gap {:.1}s",
                    s.bytes as f64 / 1e6,
                    s.stalls,
                    cfg().live_stall,
                    s.longest
                ),
            });
            (state.worker.take(), state.muxer.take())
        };
        {
            let mut lives = LIVES.get();
            if lives.get(&self.serial).is_some_and(|l| std::ptr::eq(&**l, self)) {
                lives.remove(&self.serial);
            }
        }
        if let Some(worker) = worker {
            reap(&worker, &format!("live {}: worker", self.serial)); // the kill wakes the blocked read
        }
        if let Some(muxer) = muxer {
            reap(&muxer, &format!("live {}: ffmpeg", self.serial));
        }
        self.ready.set();
    }

    // -- stills --

    /// Waits for the first frame. False when none came or the stream is over.
    pub fn playing(&self, seconds: f64) -> bool {
        self.ready.wait(seconds) && {
            let state = self.state.get();
            state.error.is_none() && !state.closed
        }
    }

    /// The last keyframe as JPEG, whatever its age; `newest`: the last frame, which decodes everything since that keyframe.
    pub fn still(&self, newest: bool) -> Option<Vec<u8>> {
        let (key, data) = {
            let state = self.state.get();
            if state.closed {
                return None;
            }
            if let Some(jpeg) = &state.jpeg {
                return Some(jpeg.to_vec());
            }
            (state.gop.first()?.clone(), [state.psi.concat(), state.gop.iter().flat_map(|c| c.iter().copied()).collect()].concat())
        };
        if newest {
            return camera::last_jpeg(&data);
        }
        let mut decoded = self.decoded.get();
        if let Some((_, jpeg)) = decoded.as_ref().filter(|(k, _)| Arc::ptr_eq(k, &key)) {
            return jpeg.clone();
        }
        let jpeg = camera::first_jpeg("mpegts", &data).ok();
        *decoded = Some((key, jpeg.clone()));
        jpeg
    }
}

/// Closes an upstream that no viewer joined since its timer was armed.
fn idle_close(serial: &str, joins: u64) {
    let live = {
        // Decided under the locks that a join takes, and out of LIVES in the same step.
        let mut lives = LIVES.get();
        let Some(live) = lives.get(serial).cloned() else { return };
        let state = live.state.get();
        if state.closed || !state.viewers.is_empty() || state.armed != Some(joins) || state.joins != joins {
            return;
        }
        lives.remove(serial);
        drop(state);
        live
    };
    live.close();
}

/// Keeps a live upstream open for each printer of each account; a dropped one is reopened after a backoff.
pub fn keeper() {
    let (least, most) = cfg().keep_backoff;
    let mut retry: HashMap<String, (f64, f64)> = HashMap::new(); // serial to (not before, next backoff)
    loop {
        sleep(cfg().keep_tick);
        for acc in accounts::all() {
            // Upload and video both go through the one plugin under qemu: open nothing new while a print is sent.
            if !acc.daemon.running() || acc.upload.get().is_some() {
                continue;
            }
            for serial in acc.devices().iter().filter_map(|d| d["dev_id"].as_str()).filter(|s| !s.is_empty()) {
                if let Some(live) = find(serial) {
                    if live.state.get().stats.first.is_some() {
                        retry.remove(serial); // it played, so the next drop retries after the shortest backoff
                    }
                    continue;
                }
                let (at, back) = retry.get(serial).copied().unwrap_or((0.0, least));
                if now() < at {
                    continue;
                }
                retry.insert(serial.into(), (now() + back, (back * 2.0).min(most)));
                LIVES.get().entry(serial.into()).or_insert_with(|| Live::open(acc.clone(), serial, String::new(), true));
            }
        }
    }
}

pub fn get(h: &Conn, serial: &str) -> Reply {
    let Some(acc) = owner(serial) else { return Reply::error(404, "unknown printer") };
    let (live, viewer) = {
        let mut lives = LIVES.get();
        let live = lives.entry(serial.into()).or_insert_with(|| Live::open(acc, serial, camera::protocols(h), false)).clone();
        let viewer = live.join();
        (live, viewer)
    };
    // Same budget as a snapshot: minting plus the first keyframe can take 60 s under qemu.
    if !live.ready.wait(100.0) {
        live.close();
        return Reply::error(504, "no frame from the camera");
    }
    let (error, ctype) = {
        let state = live.state.get();
        (state.error.clone(), state.ctype.clone())
    };
    if let Some((status, body, ctype)) = error {
        return Reply::bytes(status, body, ctype);
    }
    // HTTP/1.0: the body ends when the connection closes.
    let mut sent = h.start(200, &[("Content-Type", ctype), ("Cache-Control", "no-store".into())]);
    while sent.is_ok() {
        let Some(chunk) = viewer.next() else { break };
        sent = h.write(&chunk);
    }
    live.leave(&viewer);
    Reply::Done
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nal_types_are_run_length_coded() {
        let nal = |t: u8| [0, 0, 1, t, 9];
        assert_eq!(nal_types(&[nal(0x67), nal(0x68), nal(0x65), nal(0x41), nal(0x41)].concat()), "7 8 5 1x2");
        assert_eq!(nal_types(b""), "none");
    }

    #[test]
    fn a_slow_viewer_is_ended_and_holds_no_memory() {
        let v = Viewer::default();
        let chunk = Arc::new(vec![1]);
        assert!((0..QUEUE_MAX).all(|_| v.push(chunk.clone())) && !v.push(chunk.clone()));
        v.end(true);
        assert!(v.next().is_none());
        assert_eq!(Arc::strong_count(&chunk), 1);
    }

    #[test]
    fn a_normal_end_still_gives_the_queued_chunks() {
        let v = Viewer::default();
        v.push(Arc::new(vec![1]));
        v.end(false);
        assert!(v.next().is_some() && v.next().is_none());
    }

    /// A live in LIVES without its upstream thread.
    fn idle(serial: &str) -> Arc<Live> {
        let (id, email) = (String::new(), String::new());
        let acc = Account { id, email, dir: "/nonexistent".into(), port: 0, upload: Mutex::default(), daemon: Default::default() };
        let live = Arc::new(Live::new(Arc::new(acc), serial, String::new(), false));
        LIVES.get().insert(serial.into(), live.clone());
        live
    }

    #[test]
    fn the_idle_timer_does_not_close_a_live_that_got_a_viewer() {
        let live = idle("S1");
        live.leave(&live.join());
        let armed = live.state.get().armed.unwrap();
        let viewer = live.join(); // joins just before the timer takes the lock
        idle_close("S1", armed);
        assert!(!live.state.get().closed && find("S1").is_some());
        live.leave(&viewer);
        idle_close("S1", armed); // the old timer is void, the new one decides
        assert!(!live.state.get().closed);
        let armed = live.state.get().armed.unwrap();
        idle_close("S1", armed);
        assert!(live.state.get().closed && find("S1").is_none());
    }

    #[test]
    fn dropping_the_last_slow_viewer_arms_the_idle_timer() {
        let live = idle("S2");
        let viewer = live.join();
        let chunk = Arc::new(vec![1]);
        for _ in 0..=QUEUE_MAX {
            live.broadcast(&mut live.state.get(), &chunk);
        }
        assert!(live.state.get().viewers.is_empty() && live.state.get().armed.is_some());
        assert!(viewer.next().is_none());
        live.close();
    }

    #[test]
    fn close_waits_for_its_children_so_no_zombie_stays() {
        let live = idle("S3");
        let proc = Arc::new(Proc::new(std::process::Command::new("sleep").arg("60").spawn().unwrap()));
        live.adopt(|s| &mut s.muxer, &proc);
        live.close();
        assert!(!std::path::Path::new(&format!("/proc/{}", proc.pid)).exists());
        let late = Arc::new(Proc::new(std::process::Command::new("sleep").arg("60").spawn().unwrap()));
        live.adopt(|s| &mut s.worker, &late);
        assert!(!late.running());
    }

    #[test]
    fn a_keyframe_is_decoded_once() {
        let live = idle("S4");
        let key = Arc::new(vec![1]);
        live.state.get().gop = vec![key.clone(), Arc::new(vec![2])];
        *live.decoded.get() = Some((key, Some(b"jpeg".to_vec())));
        assert_eq!(live.still(false).as_deref(), Some(&b"jpeg"[..]));
        live.state.get().gop = vec![Arc::new(vec![1])]; // another keyframe, which does not decode
        assert_eq!(live.still(false), None);
        live.close();
    }

    #[test]
    fn a_joiner_starts_at_the_keyframe() {
        let packet = |pid: u16, key: bool| {
            let mut p = vec![0xFF; TS_PACKET];
            p[1..6].copy_from_slice(&[(pid >> 8) as u8 | 0x40, pid as u8, 0x30, 7, if key { 0x40 } else { 0 }]);
            p
        };
        let chunk = [packet(PAT_PID, false), packet(PMT_PID, false), packet(256, false), packet(256, true), packet(256, false)].concat();
        let mut psi = Default::default();
        assert_eq!(scan_ts(&chunk, &mut psi), Some(3 * TS_PACKET));
        assert_eq!(psi.concat(), chunk[..2 * TS_PACKET]);
        assert_eq!(scan_ts(&chunk[4 * TS_PACKET..], &mut psi), None);
    }
}
