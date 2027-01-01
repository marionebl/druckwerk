//! Second safety layer after the G-code guard: pause a Druckwerk print that runs without filament.
use super::app::{App, STATUS_STALE_MAX};
use super::store::{log, wall};
use crate::py::str_or;
use crate::sync::Locked;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Mutex;

/// Seconds without filament while "printing" before the pause.
const AIR_FOR: f64 = 120.0;
/// A print that did not reach running in this time was not started.
const GIVE_UP_WAITING: f64 = 15.0 * 60.0;

#[derive(Clone, Default)]
struct Watch {
    file: String,
    at: f64,
    seen_running: bool,
    changing_filament: bool,
    air_since: Option<f64>,
}

#[derive(Default)]
pub struct Watchdog {
    watches: Mutex<HashMap<String, Watch>>,
}

enum Next {
    Watch,
    Stop,
    Pause,
}

impl Watch {
    fn check(&mut self, view: &Value) -> Next {
        let now = wall();
        let (status, stage) = (view["status"].as_str().unwrap_or(""), view["stage"].as_str().unwrap_or(""));
        if status == "running" {
            self.seen_running = true;
        } else if self.seen_running && status != "pause" {
            return Next::Stop; // finished, failed or cancelled
        } else if !self.seen_running && now - self.at > GIVE_UP_WAITING {
            return Next::Stop;
        }
        if status != "running" {
            self.air_since = None;
            return Next::Watch;
        }
        let tray = view["active_tray"]["name"].as_str().unwrap_or("none");
        self.changing_filament |= stage == "changing_filament";
        if self.changing_filament && !["none", "unknown", "unavailable"].contains(&tray) {
            return Next::Stop; // filament is loaded
        }
        // idle counts like printing: a print without filament can stay in stage idle for an hour, while a good print passes
        // through other stages.
        if tray != "none" || !["printing", "idle"].contains(&stage) {
            self.air_since = None;
            return Next::Watch;
        }
        if now - *self.air_since.get_or_insert(now) >= AIR_FOR { Next::Pause } else { Next::Watch }
    }
}

impl Watchdog {
    /// Call when a print with use_ams was sent.
    pub fn started(&self, serial: &str, file: &str) {
        self.watches.get().insert(serial.into(), Watch { file: file.into(), at: wall(), ..Default::default() });
    }

    #[cfg(debug_assertions)]
    pub fn test_watches(&self) -> HashMap<String, String> {
        self.watches.get().iter().map(|(serial, w)| (serial.clone(), w.file.clone())).collect()
    }

    /// changing_filament lasts about a second, shorter than the check interval.
    pub fn on_stage(&self, serial: &str, stage: &str) {
        if let Some(watch) = self.watches.get().get_mut(serial).filter(|_| stage == "changing_filament") {
            watch.changing_filament = true;
        }
    }

    pub fn tick(&self, app: &'static App) {
        let serials: Vec<String> = self.watches.get().keys().cloned().collect();
        for serial in serials {
            // No view: the bridge could not say; the next tick asks again.
            let Some(view) = app.status(&serial, STATUS_STALE_MAX) else { continue };
            let mut watches = self.watches.get();
            let Some(watch) = watches.get_mut(&serial) else { continue };
            let next = watch.check(&view);
            if matches!(next, Next::Watch) {
                continue;
            }
            let file = watches.remove(&serial).map(|w| w.file).unwrap_or_default();
            if matches!(next, Next::Pause) {
                // The bridge call takes up to 60 s; the ticker must go on with the other printers.
                super::store::background(move || pause(app, &serial, &file));
            }
        }
    }
}

fn pause(app: &App, serial: &str, file: &str) {
    let name = app.registry.find(serial).map(|p| str_or(&p["name"], "")).unwrap_or_default();
    let printer = if name.is_empty() { serial.to_string() } else { format!("{name} ({serial})") };
    let outcome = match app.command(&format!("/api/pause/{serial}"), json!({})) {
        Ok(_) => "The print was paused.".to_string(),
        Err(e) => format!("Pausing FAILED ({e}); stop the print yourself."),
    };
    let message = format!(
        "{printer} is printing {file} without filament: for 120 s no filament was loaded (active tray none, stage printing or idle). {outcome}"
    );
    let data = json!({"message": message, "title": "Print without filament", "notification_id": format!("druckwerk_air_{serial}")});
    if let Err(e) = app.ha.call_service("persistent_notification", "create", &data, false) {
        log(&format!("air-print notification for {printer} failed: {e}. {outcome}"));
    }
}
