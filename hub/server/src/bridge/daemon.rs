//! Runs and watches one boocloud-bridge daemon per account: restart after an exit, and after the vendor plugin stalls.
use super::accounts::{Account, Upload};
use super::config::{cfg, daemon_command};
use super::{cloud, log, plugin, procfs};
use crate::client::{Answer, Upstream, call};
use crate::sync::{Event, Locked, Proc, now, sleep};
use regex::Regex;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{self, BufRead, BufReader};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

const FATAL: [&str; 3] = ["error:", "terminate called", "qemu: uncaught"];

/// A printer whose camera or status failed and that the monitor still has to look at.
#[derive(Clone)]
struct Suspect {
    serial: String,
    since: f64,
    silent: bool,
}

#[derive(Default)]
struct Watch {
    started: f64,
    restarts: u64,
    last_restart: f64,
    suspect: Option<Suspect>,
    /// No suspect is taken up before this time: the printer was offline in the printer cloud.
    quiet_until: f64,
    /// Since when /health did not answer although the process runs.
    bad_since: Option<f64>,
    /// Serial to the time since when its /status calls fail.
    status_bad: HashMap<String, f64>,
    mqtt: MqttWatch,
}

/// Calls in flight. The monitor restarts nothing meanwhile, except a daemon with a closed MQTT connection
/// while a print start is the only call: that call would hang until its timeout.
#[derive(Default)]
struct Busy {
    all: u32,
    printing: u32,
    cut: bool,
}

#[derive(Default)]
pub struct Supervisor {
    proc: Mutex<Option<Arc<Proc>>>,
    dead: AtomicBool,
    wake: Event,
    watch: Mutex<Watch>,
    busy: Mutex<Busy>,
}

#[derive(Default)]
struct MqttWatch {
    since: Option<f64>,
    last_restart: f64,
}

impl MqttWatch {
    /// True when the broker closed the connection long enough ago and neither a start nor a restart was recent.
    fn due(&mut self, now: f64, closed: bool, started: f64) -> bool {
        if !closed {
            self.since = None;
            return false;
        }
        let c = cfg();
        let since = *self.since.get_or_insert(now);
        now - since >= c.mqtt_closed && now - started >= c.mqtt_gap && now - self.last_restart >= c.mqtt_gap
    }

    fn restarted(&mut self, now: f64) {
        *self = MqttWatch { since: None, last_restart: now };
    }
}

/// Counts a call as in flight until it is dropped.
struct Working<'a>(&'a Supervisor, bool);

impl Drop for Working<'_> {
    fn drop(&mut self) {
        let mut busy = self.0.busy.get();
        busy.all -= 1;
        busy.printing -= self.1 as u32;
    }
}

impl Supervisor {
    pub fn proc(&self) -> Option<Arc<Proc>> {
        self.proc.get().clone()
    }

    pub fn running(&self) -> bool {
        self.proc().is_some_and(|p| p.running())
    }

    pub fn restarts(&self) -> u64 {
        self.watch.get().restarts
    }

    fn dead(&self) -> bool {
        self.dead.load(Ordering::SeqCst)
    }

    /// True once when a restart cut the print start in flight.
    pub fn take_cut(&self) -> bool {
        std::mem::take(&mut self.busy.get().cut)
    }

    fn working(&self, printing: bool) -> Working<'_> {
        let mut busy = self.busy.get();
        busy.all += 1;
        busy.printing += printing as u32;
        Working(self, printing)
    }

    /// Makes the daemon read the credentials again.
    pub fn restart(&self) {
        self.watch.get().status_bad.clear(); // failures of the old process say nothing about the new one
        self.wake.set();
        let Some(p) = self.proc() else { return };
        p.terminate();
        std::thread::spawn(move || {
            if matches!(p.wait(cfg().term_wait), Ok(None)) {
                p.kill();
            }
        });
    }

    pub fn stop(&self) {
        self.dead.store(true, Ordering::SeqCst);
        self.wake.set();
        if let Some(p) = self.proc() {
            p.reap();
        }
    }
}

/// {stage, percent} of the daemon's "print progress" log line, which may hold colour codes.
fn parse_progress(line: &str) -> Option<(String, Option<i64>)> {
    static ANSI: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\x1b\[[0-9;]*m").unwrap());
    static PROGRESS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"print progress\s+stage="(\w+)"\s+code=(-?\d+)"#).unwrap());
    let plain = ANSI.replace_all(line, "");
    let found = PROGRESS.captures(&plain)?;
    let (stage, code) = (found[1].to_lowercase(), found[2].parse().ok()?);
    let percent = (stage == "upload" && (0..=100).contains(&code)).then_some(code);
    Some((stage, percent))
}

fn install_cert(home: &Path) -> io::Result<()> {
    let dest = home.join(".local/share/bambox/cert/slicer_base64.cer"); // where the daemon looks first
    if cfg().cert.exists() && !dest.exists() {
        std::fs::create_dir_all(dest.parent().expect("has a parent"))?;
        std::fs::copy(&cfg().cert, &dest)?;
    }
    Ok(())
}

impl Account {
    fn log(&self, message: &str) {
        log(&format!("[{}] {message}", self.id));
    }

    pub fn supervise(self: &Arc<Self>) {
        let (runner, monitor) = (self.clone(), self.clone());
        std::thread::spawn(move || runner.run());
        std::thread::spawn(move || monitor.monitor());
    }

    // -- the process --

    fn run(&self) {
        let (sup, (least, most)) = (&self.daemon, cfg().backoff);
        let mut delay = least;
        while !sup.dead() {
            if !plugin::ready(1.0) {
                continue; // a daemon without the plugin would only crash-loop
            }
            let began = now();
            let ended = self.run_once().unwrap_or_else(|e| format!("start failed: {e}"));
            if sup.dead() {
                return;
            }
            if sup.wake.is_set() {
                sup.wake.clear(); // a requested restart
                delay = least;
                continue;
            }
            sup.watch.get().restarts += 1;
            if now() - began > most {
                delay = least; // it ran for a while, so this is a fresh failure
            }
            self.log(&format!("daemon exited ({ended}), restarting in {delay:.1}s"));
            if sup.wake.wait(delay) {
                sup.wake.clear();
                delay = least;
            } else {
                delay = (delay * 2.0).min(most);
            }
        }
    }

    /// Starts the daemon and logs its output until it ends; says how it ended.
    fn run_once(&self) -> io::Result<String> {
        install_cert(&self.home())?;
        let (output, pipe) = io::pipe()?;
        let mut command = daemon_command(&[&self.creds().to_string_lossy(), &self.port.to_string()], &self.home());
        let proc = Arc::new(Proc::new(command.stdout(pipe.try_clone()?).stderr(pipe).spawn()?));
        drop(command); // it holds the write ends of the pipe
        *self.daemon.proc.get() = Some(proc.clone());
        {
            let mut watch = self.daemon.watch.get();
            (watch.started, watch.bad_since) = (now(), None);
        }
        if self.daemon.dead() {
            proc.kill(); // stop() ran before the process existed
        }
        let (mut output, mut raw) = (BufReader::new(output), Vec::new());
        while output.read_until(b'\n', &mut raw)? > 0 {
            let line = String::from_utf8_lossy(&raw);
            self.log(&format!("daemon: {}", line.trim_end()));
            self.note_progress(&line);
            if FATAL.iter().any(|f| line.starts_with(f)) {
                proc.kill(); // under qemu an abort leaves the process hanging
            }
            raw.clear();
        }
        let status = proc.wait(f64::from(u32::MAX))?;
        Ok(status.map_or("unknown".into(), |s| s.to_string()))
    }

    fn note_progress(&self, line: &str) {
        let Some((stage, percent)) = parse_progress(line) else { return };
        if let Some(up) = self.upload.get().as_mut() {
            (up.stage, up.percent) = (stage, percent);
        }
    }

    pub fn set_upload(&self, serial: &str) {
        *self.upload.get() = Some(Upload { serial: serial.into(), stage: "create".into(), percent: None });
    }

    // -- asking the daemon --

    pub fn get_json(&self, path: &str, timeout: f64) -> Option<Value> {
        let answer = call("GET", &self.url(path), &[], None, timeout).ok().filter(|a| a.status == 200)?;
        serde_json::from_slice(&answer.body).ok()
    }

    /// The "print" part of the daemon's cached status.
    fn status_print(&self, serial: &str) -> Option<Value> {
        let status = self.get_json(&format!("/status/{serial}"), 3.0)?;
        match status.get("print") {
            Some(p) => Some(p.clone()).filter(Value::is_object),
            None => status.is_object().then(|| json!({})),
        }
    }

    /// Changes with each report of the printer.
    fn stamp(&self, serial: &str) -> Option<(Value, Value)> {
        self.status_print(serial).map(|p| (p["sequence_id"].clone(), p["t_utc"].clone()))
    }

    /// Asks the printer for a full report. Seconds until the cached status changed, None if it did not in time.
    fn probe(&self, serial: &str) -> Option<f64> {
        let (began, before) = (now(), self.stamp(serial));
        let push = json!({"pushing": {"sequence_id": "0", "command": "pushall", "version": 1, "push_target": 1}});
        self.command(serial, &push, 15.0).ok()?;
        while now() < began + cfg().probe_wait && !self.daemon.dead() {
            let fresh = self.stamp(serial);
            if fresh.is_some() && fresh != before {
                return Some(now() - began);
            }
            sleep((cfg().probe_wait / 10.0).min(0.5));
        }
        None
    }

    /// The printer's status after a full report.
    pub fn report(&self, serial: &str) -> Option<Value> {
        self.probe(serial)?;
        self.status_print(serial)
    }

    /// Waits until a daemon process other than `old` answers /status. False when `end` comes first.
    pub fn wait_fresh(&self, old: Option<&Arc<Proc>>, serial: &str, end: f64) -> bool {
        while now() < end && !self.daemon.dead() {
            let current = self.daemon.proc();
            let replaced = old.is_none_or(|o| current.as_ref().is_some_and(|c| !Arc::ptr_eq(o, c)));
            if replaced && self.daemon.running() && self.stamp(serial).is_some() {
                return true;
            }
            sleep(0.2);
        }
        false
    }

    fn command(&self, serial: &str, payload: &Value, timeout: f64) -> Result<Answer, Upstream> {
        let body = payload.to_string();
        call("POST", &self.url(&format!("/command/{serial}")), &[("Content-Type", "application/json")], Some(body.as_bytes()), timeout)
    }

    pub fn send_command(&self, serial: &str, payload: &Value) -> Result<Answer, Upstream> {
        self.in_flight(false, || self.command(serial, payload, 30.0))
    }

    /// Runs a print start or a command. While the daemon is not up (refused, so nothing was sent) it waits and tries again.
    pub fn in_flight(&self, printing: bool, send: impl Fn() -> Result<Answer, Upstream>) -> Result<Answer, Upstream> {
        let end = now() + cfg().retry_window;
        let _working = self.daemon.working(printing);
        loop {
            match send() {
                Err(e) if e.refused && !self.daemon.dead() && now() + 0.5 <= end => sleep(0.5),
                done => return done,
            }
        }
    }

    // -- the monitor --

    pub fn camera_timeout(&self, serial: &str) {
        let mut watch = self.daemon.watch.get();
        let (now, age) = (now(), now() - watch.started);
        if now < watch.quiet_until {
            return;
        }
        let early = age < cfg().start_grace;
        let then = if early { "within the grace period, ignored" } else { "will probe the printer status" };
        self.log(&format!("camera timeout {age:.0}s after daemon start: {then}"));
        if !early {
            watch.suspect = Some(Suspect { serial: serial.into(), since: now, silent: false });
        }
    }

    /// A /status call answered or failed. Live the daemon once ran for hours while every call timed out.
    pub fn status_result(&self, serial: &str, ok: bool) {
        let (mut watch, now) = (self.daemon.watch.get(), now());
        if ok {
            watch.status_bad.remove(serial);
            return;
        }
        let failed = now - *watch.status_bad.entry(serial.into()).or_insert(now);
        if failed >= cfg().status_dead && watch.suspect.is_none() && now - watch.started >= cfg().start_grace && now >= watch.quiet_until {
            self.log(&format!("status {serial} failed for {failed:.0}s: will probe the printer status"));
            watch.suspect = Some(Suspect { serial: serial.into(), since: now, silent: false });
        }
    }

    fn monitor(&self) {
        while !self.daemon.dead() {
            sleep(cfg().sample);
            if self.daemon.dead() {
                return;
            }
            self.check_health();
            self.check_suspect();
            self.check_mqtt();
        }
    }

    fn check_health(&self) {
        let bad = self.daemon.running() && self.get_json("/health", 3.0).is_none();
        let mut watch = self.daemon.watch.get();
        watch.bad_since = bad.then(|| watch.bad_since.unwrap_or_else(now));
    }

    /// The printer cloud's online flag; None when it cannot say.
    fn cloud_online(&self, serial: &str) -> Option<bool> {
        let devices = cloud::devices(&self.token()?).ok()?;
        devices.iter().find(|d| d["dev_id"] == serial)?["online"].as_bool()
    }

    fn check_suspect(&self) {
        let (c, now) = (cfg(), now());
        let (suspect, dead) = {
            let mut watch = self.daemon.watch.get();
            let Some(s) = watch.suspect.clone() else { return };
            if now - s.since > c.suspect_ttl {
                watch.suspect = None;
                return;
            }
            if now - watch.last_restart < c.restart_backoff {
                return;
            }
            (s, watch.bad_since.is_some_and(|since| now - since > c.health_bad))
        };
        if self.daemon.busy.get().all > 0 {
            return;
        }
        if !dead && !suspect.silent && !self.is_silent(&suspect.serial) {
            return;
        }
        let busy = self.daemon.busy.get();
        if busy.all > 0 {
            return; // look again at the next tick
        }
        {
            let mut watch = self.daemon.watch.get();
            (watch.suspect, watch.last_restart) = (None, now);
        }
        let why = if dead { "daemon does not answer /health" } else { "printer status did not change after a probe" };
        self.restart_with_dump(&format!("{why}, restarting daemon"));
    }

    /// Asks the cloud and the printer about a suspect, and clears it when the daemon is not to blame.
    fn is_silent(&self, serial: &str) -> bool {
        // A switched-off printer sends no status either, and a restart does not bring it back.
        if self.cloud_online(serial) == Some(false) {
            self.log(&format!("printer {serial} is offline in the printer cloud: no probe, no restart"));
            let mut watch = self.daemon.watch.get();
            (watch.suspect, watch.quiet_until) = (None, now() + cfg().restart_backoff);
            return false;
        }
        let answered = self.probe(serial);
        let mut watch = self.daemon.watch.get();
        match answered {
            Some(seconds) => {
                self.log(&format!("camera timeout probe: status answered in {seconds:.1}s, no restart"));
                watch.suspect = None;
            }
            None => {
                self.log(&format!("camera timeout probe: no status in {:.0}s, restarting", cfg().probe_wait));
                if let Some(s) = watch.suspect.as_mut() {
                    s.silent = true;
                }
            }
        }
        answered.is_none()
    }

    fn mqtt_closed(&self) -> Option<u64> {
        let proc = self.daemon.proc().filter(|p| p.running())?;
        procfs::mqtt_closed(proc.pid, Path::new("/proc"))
    }

    fn check_mqtt(&self) {
        let (now, unread) = (now(), self.mqtt_closed());
        {
            let mut watch = self.daemon.watch.get();
            let started = watch.started;
            if !watch.mqtt.due(now, unread.is_some(), started) {
                return;
            }
        }
        let mut busy = self.daemon.busy.get();
        if busy.all > busy.printing {
            return; // a command runs: look again at the next tick
        }
        self.daemon.watch.get().mqtt.restarted(now);
        busy.cut = busy.printing > 0;
        let (wait, unread) = (cfg().mqtt_closed, unread.unwrap_or(0));
        self.restart_with_dump(&if busy.cut {
            format!("MQTT connection closed during a print start, restarting daemon (CLOSE_WAIT for {wait:.0}s, {unread} bytes unread)")
        } else {
            format!("MQTT connection closed by the broker for {wait:.0}s (CLOSE_WAIT, {unread} bytes unread), restarting daemon")
        });
    }

    /// Before a print start: a daemon with a closed MQTT connection is restarted at once.
    pub fn restart_if_mqtt_closed(&self) -> bool {
        let Some(unread) = self.mqtt_closed() else { return false };
        self.daemon.watch.get().mqtt.restarted(now());
        self.log(&format!(
            "MQTT connection closed by the broker (CLOSE_WAIT, {unread} bytes unread) before a print start, restarting daemon"
        ));
        self.daemon.restart();
        true
    }

    fn restart_with_dump(&self, why: &str) {
        self.log(why);
        if let Some(p) = self.daemon.proc().filter(|p| p.running()) {
            procfs::thread_dump(p.pid, Path::new("/proc")).iter().for_each(|line| self.log(line));
        }
        self.daemon.restart();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Command, Stdio};

    #[test]
    fn progress_takes_the_percent_of_the_upload_stage_only() {
        let line =
            "INFO\x1b[0m agent: print progress \x1b[3mstage\x1b[0m\x1b[2m=\x1b[0m\"Upload\" \x1b[3mcode\x1b[0m\x1b[2m=\x1b[0m45 msg=\"\"";
        assert_eq!(parse_progress(line), Some(("upload".into(), Some(45))));
        assert_eq!(parse_progress("print progress stage=\"Create\" code=0"), Some(("create".into(), None)));
        assert_eq!(parse_progress("print progress stage=\"Upload\" code=101"), Some(("upload".into(), None)));
        assert_eq!(parse_progress(&format!("print progress stage=\"Upload\" code={}", "9".repeat(5000))), None);
    }

    #[test]
    fn a_closed_connection_is_due_after_15_s_and_then_rests_for_60() {
        let mut w = MqttWatch::default();
        assert!(!w.due(1000.0, true, 0.0) && !w.due(1014.0, true, 0.0));
        assert!(w.due(1015.0, true, 0.0));
        w.restarted(1015.0);
        assert!(!w.due(1020.0, true, 0.0) && !w.due(1040.0, true, 0.0));
        assert!(w.due(1076.0, true, 0.0));
    }

    #[test]
    fn an_open_connection_or_a_young_daemon_is_not_due() {
        let mut w = MqttWatch::default();
        w.due(1000.0, true, 0.0);
        assert!(!w.due(1010.0, false, 0.0) && !w.due(1020.0, true, 0.0)); // the time starts again
        let mut young = MqttWatch::default();
        assert!(!young.due(1000.0, true, 990.0) && !young.due(1030.0, true, 990.0));
        assert!(young.due(1050.0, true, 990.0));
    }

    #[test]
    fn terminate_reaches_a_child_and_kill_ends_one_that_ignores_it() {
        let script = "trap '' TERM; echo up; while :; do sleep 0.1; done";
        let mut child = Command::new("sh").args(["-c", script]).stdout(Stdio::piped()).spawn().unwrap();
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap()).read_line(&mut line).unwrap();
        let p = Proc::new(child);
        p.terminate();
        assert!(p.wait(0.3).unwrap().is_none());
        assert!(p.reap() && !p.running());
    }
}
