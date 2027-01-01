//! The printer cloud bridge: login page and JSON API in front of the boocloud-bridge daemons (routes: routes.rs).
//! One daemon per cloud account, because the vendor plugin holds one login per process.
mod accounts;
mod camera;
mod cloud;
mod commands;
mod config;
mod daemon;
mod drying;
mod filament;
mod live;
mod plugin;
mod print;
mod procfs;
mod routes;
mod status;
mod tasks;

use crate::client::Upstream;
use crate::http::{Conn, Reply};
use crate::sync::Locked;
use config::cfg;
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Token texts, masked in everything we log.
static SECRETS: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn hide(secret: &str) {
    let mut seen = SECRETS.get();
    if !secret.is_empty() && !seen.iter().any(|s| s == secret) {
        seen.push(secret.to_string());
    }
}

pub fn log(message: &str) {
    let masked = SECRETS.get().iter().fold(message.to_string(), |m, s| m.replace(s.as_str(), "***"));
    eprintln!("druckwerk-bridge: {masked}");
}

/// Why a request failed: `Bad` is the caller's fault (400), `Cloud` is an upstream that did not answer (502).
pub enum Fail {
    Bad(String),
    Cloud(Upstream),
}

impl From<Upstream> for Fail {
    fn from(e: Upstream) -> Self {
        Fail::Cloud(e)
    }
}

fn bad<T>(text: impl Into<String>) -> Result<T, Fail> {
    Err(Fail::Bad(text.into()))
}

/// Answer a request and log it. Pollers ask every few seconds; an answered poll is not news.
fn noted(h: &mut Conn) -> Reply {
    let reply = routes::handle(h);
    if let Reply::Full { status, .. } = &reply
        && (h.method != "GET" || *status != 200)
    {
        log(&format!("{} {}", h.method, h.path)); // path only, a query may hold private values
    }
    reply
}

pub fn main() {
    let c = cfg();
    plugin::start();
    std::fs::create_dir_all(c.accounts()).expect("the data dir must be writable");
    accounts::load();
    if c.live_keep {
        std::thread::spawn(live::keeper);
    }
    let listener = TcpListener::bind((c.host.as_str(), c.port)).expect("cannot listen on the bridge port");
    log(&format!("listening on port {}", c.port));
    crate::http::serve(listener, Duration::from_secs(30), Arc::new(noted), Arc::new(log));
}
