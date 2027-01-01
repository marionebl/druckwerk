//! The hub: queue, slicing, web API and the Home Assistant side of the app.
mod access;
mod actions;
mod app;
mod autostart;
mod fail;
mod filament;
mod files;
mod frames;
mod gcode_guard;
mod github;
mod ha;
mod headless;
mod history;
mod inbox;
mod integration;
mod jobs;
mod notify;
mod peers;
mod plate_layout;
mod plate_plan;
mod preview;
mod printer_state;
mod printers;
mod prints;
mod progress;
mod queue;
mod registry;
mod remotes;
mod sender;
mod setup;
mod slice_settings;
mod slicer;
mod spools;
mod store;
#[cfg(debug_assertions)]
mod testhook;
#[cfg(debug_assertions)]
pub mod testlink;
mod watchdog;
mod web;

use crate::sync::Event;
use app::{App, Settings};
use std::net::TcpListener;
use std::path::PathBuf;
use store::log;

/// Seconds between two looks at the queue and the watchdogs.
const TICK: f64 = 10.0;

fn setting(name: &str, default: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| default.into())
}

fn settings() -> Settings {
    let path = |name: &str, default: &str| PathBuf::from(setting(name, default));
    let port = |name: &str, default: u16| setting(name, "").parse().unwrap_or(default);
    let bridge_port = port("DW_PORT", 8098);
    let listed = setting("HUB_INGRESS_IPS", "");
    let mut trusted_ips: Vec<String> = listed.split(',').map(str::trim).filter(|ip| !ip.is_empty()).map(String::from).collect();
    if trusted_ips.is_empty() {
        // An empty variable must not trust each client: no address in the list would turn the check off.
        trusted_ips.push("172.30.32.2".into());
    }
    Settings {
        data: path("HUB_DATA", "/data"),
        share: path("SLICER_SHARE", "/share/druckwerk"),
        media: path("HUB_MEDIA", "/media"),
        jobs: path("SLICER_JOBS", "/data/jobs"),
        engine: path("SLICER_ENGINE", "/srv/engine"),
        ui: path("HUB_UI", "/srv/ui"),
        bridge_port,
        sender: setting("SLICER_SENDER_URL", &format!("http://127.0.0.1:{bridge_port}")),
        port: port("SLICER_PORT", 8099),
        supervisor: setting("HUB_SUPERVISOR_URL", "http://supervisor"),
        token: setting("SUPERVISOR_TOKEN", ""),
        hostname: setting("HUB_HOSTNAME", ""),
        trusted_ips,
        light_settle: setting("HUB_LIGHT_SETTLE", "").parse().unwrap_or(3.0),
        github: setting("HUB_GITHUB_URL", github::API),
        core: setting("SLICER_CORE_URL", "http://supervisor/core/api"),
        ws: setting("HUB_HA_WS", "ws://supervisor/core/websocket"),
    }
}

fn announce(app: &App, stop: &Event) {
    loop {
        match app.discovery().and_then(|d| app.supervisor("/discovery", Some(&d))) {
            Ok(_) => return log("discovery sent"),
            Err(e) => log(&format!("discovery failed, retrying: {e}")), // Supervisor may not be ready yet
        }
        if stop.wait(30.0) {
            return;
        }
    }
}

pub fn main() {
    let host = setting("SLICER_HOST", "0.0.0.0");
    let set = settings();
    #[cfg(debug_assertions)]
    let test_clock = std::env::var("HUB_TEST_CLOCK").ok().and_then(|t| t.parse().ok());
    #[cfg(debug_assertions)]
    {
        *store::CLOCK.lock().expect("the clock") = test_clock;
    }
    let listener = TcpListener::bind((host.as_str(), set.port)).expect("the port of the hub is free");
    let app = App::start(set).expect("the data folder of the hub is readable");
    #[cfg(debug_assertions)]
    if test_clock.is_some() {
        return web::serve(app, listener); // a test runs each step itself
    }
    let stop: &'static Event = Box::leak(Box::default());
    let tick = setting("HUB_TICK", "").parse().unwrap_or(TICK);
    let spawn = |run: Box<dyn FnOnce() + Send>| drop(std::thread::spawn(run));
    spawn(Box::new(move || app.run_ticker(stop, tick)));
    spawn(Box::new(move || app.ha.watch_states(stop, &|id, state| app.on_state(id, state))));
    spawn(Box::new(move || app.notifier.run(app)));
    spawn(Box::new(move || app.inbox.run(app, stop)));
    spawn(Box::new(move || app.remotes.run(stop)));
    spawn(Box::new(move || {
        let heard = |data: &serde_json::Value, user: Option<&str>| app.notifier.on_action(app, data, user);
        app.ha.watch_events("mobile_app_notification_action", stop, 600.0, &heard);
    }));
    spawn(Box::new(move || announce(app, stop)));
    web::serve(app, listener);
}
