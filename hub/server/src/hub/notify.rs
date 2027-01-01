//! Events to Home Assistant: bus events, and mobile notifications to the admins who are at home. One thread sends them, so a
//! slow Home Assistant does not hold up a request.
use super::app::{App, kind_word};
use super::fail::{Fail, Res};
use super::queue::{Start, is_dry};
use super::store::{log, read_json, wall, write_json};
use crate::py::{self, str_or, text, truthy};
use crate::sync::Locked;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::mpsc::{Receiver, Sender, channel};

/// A notification button's action: DRUCKWERK_START_<serial>_<job id>.
const ACTION: &str = "DRUCKWERK_START_";
/// Seconds a button works; the plate may have been used since.
const ACTION_MAX_AGE: f64 = 30.0 * 60.0;

pub struct Notifier {
    path: PathBuf,
    todo: Mutex<Sender<Value>>,
    events: Mutex<Receiver<Value>>,
    /// (serial, job id) -> time of the notification; a button works only for a notification made here.
    pushed: Mutex<HashMap<(String, String), f64>>,
    recipients: Mutex<Value>,
}

fn start_button(serial: &str, job: &Value) -> Value {
    json!([{"action": format!("{ACTION}{serial}_{}", text(&job["id"])), "title": "Plate clear, start"}])
}

fn shown(job: &Value) -> String {
    text(&py::first(job, &["name"], job["file"].clone()))
}

impl Notifier {
    pub fn new(data: &Path) -> io::Result<Self> {
        let path = data.join("integration.json");
        let recipients = read_json(&path, json!({}))?["recipients"].take();
        let (todo, events) = channel();
        Ok(Notifier {
            path,
            todo: Mutex::new(todo),
            events: Mutex::new(events),
            pushed: Mutex::default(),
            recipients: Mutex::new(recipients),
        })
    }

    pub fn set_options(&self, body: &Value) -> Res<Value> {
        let named = |r: &serde_json::Map<String, Value>| r.iter().all(|(k, v)| !k.is_empty() && v.as_str().is_some_and(|v| !v.is_empty()));
        if !body["recipients"].as_object().is_some_and(named) {
            return Err(Fail::bad("recipients must be an object of person entity id to notify service name"));
        }
        let options = json!({"recipients": body["recipients"]});
        *self.recipients.get() = body["recipients"].clone();
        write_json(&self.path, &options)?;
        Ok(options)
    }

    #[cfg(debug_assertions)]
    pub fn test_recipients(&self) -> Value {
        self.recipients.get().clone()
    }

    #[cfg(debug_assertions)]
    pub fn test_pushed(&self, serial: &str, job: &str) {
        self.pushed.get().insert((serial.into(), job.into()), wall());
    }

    pub fn put(&self, event: Value) {
        _ = self.todo.get().send(event);
    }

    pub fn run(&self, app: &App) {
        loop {
            let event = self.events.get().recv_timeout(std::time::Duration::from_millis(200));
            if let Ok(event) = event {
                self.handle(app, &event);
            }
        }
    }

    /// Handle all queued events now.
    #[cfg(debug_assertions)]
    pub fn flush(&self, app: &App) {
        let events = self.events.get();
        while let Ok(event) = events.try_recv() {
            self.handle(app, &event);
        }
    }

    fn handle(&self, app: &App, event: &Value) {
        let (kind, serial) = (str_or(&event["type"], ""), str_or(&event["serial"], ""));
        if let Err(e) = app.ha.fire_event(&format!("druckwerk_{kind}"), event) {
            log(&format!("cannot fire druckwerk_{kind}: {e}")); // the notifications below still try
        }
        if let Err(e) = self.tell(app, &kind, &serial, event) {
            log(&format!("cannot notify for {kind}: {e}"));
        }
    }

    fn remember(&self, serial: &str, job: &Value) {
        let mut pushed = self.pushed.get();
        pushed.retain(|_, at| wall() - *at < ACTION_MAX_AGE);
        pushed.insert((serial.into(), text(&job["id"])), wall());
    }

    fn tell(&self, app: &App, kind: &str, serial: &str, event: &Value) -> Res<()> {
        let (job, r) = (&event["job"], &event["request"]);
        let note = Some(str_or(&r["note"], "")).filter(|n| !n.is_empty()).map_or(String::new(), |n| format!(": {n}"));
        let (who, printer) = (str_or(&r["user_name"], "Someone"), str_or(&r["printer_name"], serial));
        let admins = |message: String, actions| self.push(app, &admin_ids(app, serial)?, &message, actions, false);
        match kind {
            "job_done" => {
                let Some(next) = next_job(app, serial, &job["id"]) else { return Ok(()) };
                self.remember(serial, &next);
                admins(format!("Plate clear? Start next: {}", shown(&next)), start_button(serial, &next))
            }
            "auto_start_held" => {
                // Auto-start runs while nobody watches, so this reaches the admins also when they are away.
                self.remember(serial, job);
                let again =
                    if event["recheck"] == true { " It checks the plate again every 5 minutes and starts when it is clear." } else { "" };
                let message = format!("Auto-start stopped for {}. {}{again}", shown(job), str_or(&event["reason"], ""));
                self.push(app, &admin_ids(app, serial)?, &message, start_button(serial, job), true)
            }
            "load_requested" => {
                let message = format!("{who} asks to load {} into {printer}{note}", text(&r["spool_label"]));
                self.owners(app, serial, &message)
            }
            "nozzle_requested" => {
                let message =
                    format!("{who} asks to put a {} mm {}nozzle into {printer}{note}", text(&r["diameter"]), kind_word(&r["type"]));
                self.owners(app, serial, &message)
            }
            "approval_needed" if truthy(job.get("review")) => admins(format!("{} is ready for review", shown(job)), Value::Null),
            "approval_needed" => {
                let what = if is_dry(job) { "dry" } else { "print" };
                let owner = str_or(&job["owner_name"], "Someone");
                admins(format!("{owner} needs approval to {what} {}", shown(job)), Value::Null)
            }
            _ => Ok(()),
        }
    }

    fn owners(&self, app: &App, serial: &str, message: &str) -> Res<()> {
        let ids = owner_ids(app, serial);
        if ids.is_empty() {
            log(&format!("request for {serial}: the printer has no owner to notify"));
            return Ok(());
        }
        self.push(app, &ids, message, Value::Null, false)
    }

    /// Notify the people of `ids` who have a notify service; those who are not at home only with `anywhere`.
    fn push(&self, app: &App, ids: &HashSet<String>, message: &str, actions: Value, anywhere: bool) -> Res<()> {
        let recipients = self.recipients.get().as_object().cloned().unwrap_or_default();
        if recipients.is_empty() {
            return Ok(());
        }
        let states = app.ha.states()?;
        for (person, service) in &recipients {
            let Some(s) = states.get(person) else { continue };
            if (s["state"] != "home" && !anywhere) || !ids.contains(&text(&s["attributes"]["user_id"])) {
                continue;
            }
            let data = if actions.is_null() { json!({}) } else { json!({"actions": actions}) };
            let service = service.as_str().unwrap_or("");
            let call = json!({"title": "Druckwerk", "message": message, "data": data});
            // One broken phone must not stop the others.
            if let Err(e) = app.ha.call_service("notify", service.strip_prefix("notify.").unwrap_or(service), &call, false) {
                log(&format!("cannot notify {person}: {e}"));
            }
        }
        Ok(())
    }

    /// A button on a notification was pressed by this Home Assistant user.
    pub fn on_action(&self, app: &'static App, data: &Value, user: Option<&str>) {
        let action = str_or(&data["action"], "");
        let Some((serial, job)) = action.strip_prefix(ACTION).and_then(|a| a.rsplit_once('_')) else { return };
        let (serial, job, user) = (serial.to_string(), job.to_string(), user.unwrap_or("").to_string());
        // The send can take minutes; the watcher thread must go on delivering events.
        super::store::background(move || {
            if let Err(e) = app.notifier.start(app, &serial, &job, &user) {
                log(&format!("start-next failed: {e}")); // nobody waits for this; the queue shows the job's error
            }
        });
    }

    fn start(&self, app: &App, serial: &str, job: &str, user: &str) -> Res<()> {
        let made = self.pushed.get().get(&(serial.to_string(), job.to_string())).copied();
        if made.is_none_or(|at| wall() - at > ACTION_MAX_AGE) {
            return Err(Fail::bad("the notification is unknown or older than 30 min"));
        }
        if user.is_empty() || !admin_ids(app, serial)?.contains(user) {
            return Err(Fail::bad("the phone's user is no admin of the printer"));
        }
        if next_job(app, serial, &Value::Null).is_none_or(|n| n["id"] != job) {
            return Err(Fail::bad("the job is no longer the first in the queue"));
        }
        app.queue().start(app, serial, &Start { plate_clear: true, job_id: Some(job), ..Default::default() })?;
        app.sync()
    }
}

/// The first queued job for this printer. None for a drying: it needs its own confirmation, not a plate prompt.
fn next_job(app: &App, serial: &str, not: &Value) -> Option<Value> {
    let jobs = app.queue().jobs();
    let fits = |j: &&Value| j["state"] == "queued" && (j["target"] == serial || j["target"] == "any") && &j["id"] != not;
    jobs.iter().filter(fits).find(|j| app.queue().blocked_now(app, j, false).is_none()).filter(|j| !is_dry(j)).cloned()
}

fn owner_ids(app: &App, serial: &str) -> HashSet<String> {
    let owner = app.registry.find(serial).map(|p| str_or(&p["owner"], ""));
    owner.filter(|o| !o.is_empty()).into_iter().collect()
}

/// Home Assistant admins plus the printer's owner.
fn admin_ids(app: &App, serial: &str) -> Res<HashSet<String>> {
    let mut ids = owner_ids(app, serial);
    ids.extend(app.ha_users()?.iter().filter(|u| u["is_admin"] == true).map(|u| text(&u["id"])));
    Ok(ids)
}
