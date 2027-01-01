//! Printer status, shared. The daemon asks the printer for a full push on each call that finds its cache older than 10 s,
//! and calls queue up behind it. So one call runs at a time per printer, and a failed one is answered with the last good status.
use super::accounts::owner;
use super::camera::Raw;
use super::config::cfg;
use super::{camera, log};
use crate::client::{Answer, call};
use crate::http::Reply;
use crate::sync::{Locked, now};
use serde_json::json;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

#[derive(Default)]
struct Stat {
    runs: AtomicU64,
    last: Mutex<Last>,
}

#[derive(Default)]
struct Last {
    good: Option<(Vec<u8>, String, f64)>,
    failure: Option<Raw>,
}

impl Last {
    /// The last good status when it is younger than `limit`.
    fn reply(&self, limit: f64) -> Option<Reply> {
        let (raw, ctype, at) = self.good.as_ref()?;
        let age = now() - at;
        (age < limit).then(|| Reply::bytes(200, raw.clone(), ctype.clone()).header("X-Status-Age", format!("{age:.1}")))
    }
}

pub fn get(serial: &str) -> Reply {
    static STATS: LazyLock<Mutex<HashMap<String, Arc<Stat>>>> = LazyLock::new(Default::default);
    let Some(acc) = owner(serial) else { return Reply::error(404, "unknown printer") };
    let stat = STATS.get().entry(serial.into()).or_default().clone();
    let seen = stat.runs.load(Ordering::SeqCst);
    let mut last = stat.last.get();
    if let Some(reply) = last.reply(cfg().status_cache) {
        return reply;
    }
    if stat.runs.load(Ordering::SeqCst) == seen {
        // nobody asked while we waited
        let answer = call("GET", &acc.url(&format!("/status/{serial}")), &[], None, cfg().status_timeout);
        stat.runs.fetch_add(1, Ordering::SeqCst);
        acc.status_result(serial, matches!(&answer, Ok(a) if a.status == 200)); // a 504 without reports is a failure too
        match answer {
            Ok(Answer { status: 200, body, ctype, .. }) => {
                *last = Last { good: Some((body, ctype, now())), failure: None };
            }
            Ok(a) => last.failure = Some((a.status, a.body, a.ctype)),
            Err(e) => {
                log(&format!("[{}] status {serial}: {}", acc.id, e.message));
                last.failure = Some(camera::failure(503, json!({"error": "daemon not reachable"})));
            }
        }
    }
    let failed = last.failure.clone();
    last.reply(cfg().status_stale).or_else(|| failed.map(camera::reply)).unwrap_or_else(|| Reply::error(503, "no status yet"))
}
