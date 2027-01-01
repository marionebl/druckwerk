//! The routes of a printer: its view, the camera, the commands to it and its build plate.
use super::access::Role;
use super::fail::{Fail, Res};
use super::integration::on_of;
use super::jobs::dry_of;
use super::queue::{Start, is_dry};
use super::store::log;
use super::web::{Ask, not_found, ok};
use super::{autostart, printer_state};
use crate::http::Reply;
use crate::py::{repr, str_or, text, truthy};
use serde_json::{Value, json};
use std::sync::Arc;

/// Seconds: the last view of the past minute will do for a command, as the bridge can be slow.
const VIEW_AGE: f64 = 60.0;
const MAX_OBJECTS: usize = 64;

fn is_point(p: &Value, len: usize) -> bool {
    p.as_array().is_some_and(|p| p.len() == len && p.iter().all(Value::is_number))
}

fn object_id(id: &Value) -> Option<i64> {
    id.as_i64().filter(|id| *id > 0)
}

impl Ask<'_> {
    /// The printer, for a caller with an active grant on it.
    pub fn printer(&self, serial: &str) -> Res<Value> {
        let printer = self.app.registry.find(serial).ok_or_else(|| Fail::missing("unknown printer"))?;
        let role = self.app.role(&self.c, serial);
        role.map(|_| printer).ok_or_else(|| Fail::rule("you have no active grant on this printer"))
    }

    fn need_admin(&self, serial: &str, what: &str) -> Res<Value> {
        let printer = self.printer(serial)?;
        let is_admin = self.app.role(&self.c, serial) == Some(Role::Admin);
        if is_admin { Ok(printer) } else { Err(Fail::rule(&format!("only an admin of the printer can {what}"))) }
    }

    pub fn printer_views(&self) -> Res<Reply> {
        let mut out = Vec::new();
        for p in self.app.registry.all() {
            if let Some(role) = self.app.role(&self.c, &text(&p["serial"])) {
                out.push(self.app.printer_view(&p, role));
            }
        }
        ok(out.into())
    }

    pub fn camera(&mut self, serial: &str) -> Res<Reply> {
        self.printer(serial)?;
        if self.h.query("mode") == "snapshot" {
            let fresh = if self.h.query("fresh") == "1" { "fresh=1" } else { "" };
            return self.proxy(&format!("/api/camera/{serial}/snapshot"), fresh);
        }
        let query = self.h.query.clone();
        self.proxy(&format!("/api/camera/{serial}/live"), &query)
    }

    /// The printer's view, when its status allows the command.
    fn control(&self, serial: &str, act: &str, states: &[&str]) -> Res<Arc<Value>> {
        self.need_admin(serial, &format!("{act} a print"))?;
        let view = self.app.status(serial, VIEW_AGE);
        let status = view.as_ref().map(|v| str_or(&v["status"], "")).filter(|s| !s.is_empty());
        let busy = || Fail::conflict(format!("the printer is {}; nothing to {act}", status.as_deref().unwrap_or("not reachable")));
        view.filter(|v| v["status"].as_str().is_some_and(|s| states.contains(&s))).ok_or_else(busy)
    }

    pub fn pause(&self, serial: &str) -> Res<Reply> {
        self.control(serial, "pause", &["running", "prepare"])?;
        self.app.command(&format!("/api/pause/{serial}"), json!({}))?;
        ok(json!({"sent": "pause"}))
    }

    pub fn resume(&self, serial: &str) -> Res<Reply> {
        let view = self.control(serial, "resume", &["pause"])?;
        let error = &view["print_error"];
        let body = if truthy(Some(error)) { json!({"err": error, "job_id": str_or(&view["job_id"], "")}) } else { json!({}) };
        self.app.command(&format!("/api/resume/{serial}"), body)?;
        ok(json!({"sent": "resume"}))
    }

    pub fn stop(&self, serial: &str) -> Res<Reply> {
        self.control(serial, "stop", &["running", "pause", "prepare"])?;
        self.app.command(&format!("/api/stop/{serial}"), json!({}))?;
        ok(json!({"sent": "stop"}))
    }

    /// An action on one error that the printer reports.
    pub fn hms(&mut self, serial: &str) -> Res<Reply> {
        let b = self.json()?;
        let action = b["action"].as_str().filter(|a| ["resume", "ignore", "dismiss", "stop"].contains(a));
        let action = action.ok_or_else(|| Fail::bad("action must be resume, ignore, dismiss or stop"))?;
        self.need_admin(serial, "act on its errors")?;
        let view = self.app.status(serial, VIEW_AGE).unwrap_or_default();
        let error = view["hms"].as_array().into_iter().flatten().find(|e| e["code"] == b["code"]);
        let code = b["code"].as_str().map_or_else(|| repr(&b["code"]), String::from);
        let error = error.ok_or_else(|| Fail::conflict(format!("the printer does not report {code}")))?;
        let status = str_or(&view["status"], "None");
        if !printer_state::hms_actions(&status).contains(&action) {
            return Err(Fail::conflict(format!("the printer is {status}; nothing to {action}")));
        }
        let mut body = json!({"err": error["err"], "job_id": str_or(&view["job_id"], "")});
        if action == "resume" {
            self.app.command(&format!("/api/resume/{serial}"), body)?;
        } else {
            body["action"] = json!(action);
            self.app.command(&format!("/api/hms/{serial}"), body)?;
        }
        ok(json!({"sent": action}))
    }

    pub fn skip_objects(&mut self, serial: &str) -> Res<Reply> {
        self.control(serial, "skip objects of", &["running", "pause"])?;
        let b = self.json()?;
        let fine = |l: &&Vec<Value>| (1..=MAX_OBJECTS).contains(&l.len()) && l.iter().all(|i| object_id(i).is_some());
        let ids = b["objects"].as_array().filter(fine);
        let ids = ids.ok_or_else(|| Fail::bad("Body must be {\"objects\": [<object id>, ...]}, 1 to 64 positive integers."))?;
        self.app.command(&format!("/api/skip/{serial}"), json!({"objects": ids}))?;
        ok(json!({"sent": "skip"}))
    }

    /// The objects that a camera frame shows failing; the person still decides. Takes up to two minutes.
    pub fn suggest_skip(&mut self, serial: &str) -> Res<Reply> {
        self.control(serial, "check the objects of", &["running", "pause"])?;
        let b = self.json()?;
        let object = |o: &Value| {
            let id = object_id(&o["id"]).filter(|_| is_point(&o["box"], 4) && o["z"].is_number())?;
            let name: String = str_or(&o["name"], &format!("Object {id}")).chars().take(80).collect();
            Some(json!({"id": id, "name": name, "box": o["box"], "z": o["z"]}))
        };
        let objects: Option<Vec<Value>> = b["objects"].as_array().and_then(|l| l.iter().map(object).collect());
        let objects = objects.filter(|l| (1..=MAX_OBJECTS).contains(&l.len()));
        let bed = b["bed"].as_array().filter(|l| l.len() >= 3 && l.iter().all(|p| is_point(p, 2)));
        let (Some(objects), Some(bed)) = (objects, bed) else {
            let shape = r#"Body must be {"objects": [{"id", "name", "box": [x0, y0, x1, y1], "z"}, ...], "bed": [[x, y], ...]}."#;
            return Err(Fail::bad(shape));
        };
        let found = autostart::failed_objects(self.app, serial, &objects, bed);
        ok(found.map_err(|e| Fail::new(502, format!("the camera check failed: {e}")))?)
    }

    pub fn light(&mut self, serial: &str) -> Res<Reply> {
        self.need_admin(serial, "switch its light")?;
        let on = on_of(&self.json()?)?;
        self.app.command(&format!("/api/light/{serial}"), json!({"on": on}))?;
        ok(json!({"on": on}))
    }

    /// A plate name sets the person's choice; null gives the decision back to the camera.
    pub fn set_plate(&mut self, serial: &str) -> Res<Reply> {
        self.need_admin(serial, "set its build plate")?;
        let b = self.json()?;
        let plate = b.get("plate").ok_or_else(|| Fail::bad("plate is required: a build plate name, or null for the camera"))?;
        self.app.registry.set_plate(serial, plate, true)?;
        let now = self.app.registry.find(serial).map(|p| str_or(&p["plate_type"], "")).filter(|p| !p.is_empty());
        ok(json!({"plate": now, "plate_manual": !plate.is_null()}))
    }

    pub fn detect_plate(&self, serial: &str) -> Res<Reply> {
        self.need_admin(serial, "detect its build plate")?;
        let check = autostart::plate_check(self.app, serial, &[], &[]);
        if check["result"] == "error" {
            log(&format!("plate detection of {serial}: {}", text(&check["reason"])));
            return Err(Fail::new(500, "internal error"));
        }
        // Refused while a print of ours is on it: the check cannot have seen an empty plate then.
        let empty = (check["result"] == "empty").then(|| self.app.plate_is_empty(serial, "the plate check found it empty"));
        let since = empty.and_then(Result::ok).map_or(Value::Null, |e| e["since"].clone());
        let set = autostart::apply_plate(self.app, serial, &check);
        ok(json!({"plate": check["plate_type"], "confidence": check["plate_confidence"], "reason": check["plate_reason"], "set": set,
                  "image": check["image"], "clear_since": since}))
    }

    pub fn clear_plate(&self, serial: &str) -> Res<Reply> {
        self.need_admin(serial, "say its plate is clear")?;
        let who = Some(self.c.shown()).filter(|n| !n.is_empty()).unwrap_or("a person");
        let entry = self.app.plate_is_empty(serial, &format!("{who} said the plate is clear"))?;
        self.app.queue_changed();
        ok(entry)
    }

    /// Dry now: a job that starts at once, so the busy checks and the queue view are the same as for a queued one.
    pub fn dry(&mut self, serial: &str) -> Res<Reply> {
        self.need_admin(serial, "dry an AMS")?;
        let b = self.json()?;
        let api = self.app.bound(&self.c);
        let job = api.add_dry(&json!(serial), &dry_of(&b), &b["name"])?;
        let id = text(&job["id"]);
        match api.start(serial, &Start { job_id: Some(&id), confirmed: b["confirmed"] == true, ..Default::default() }) {
            Ok(job) => ok(job),
            Err(e) => {
                self.app.queue().forget(self.app, &id)?; // a refused start leaves no job behind
                Err(e)
            }
        }
    }

    pub fn stop_dry(&mut self, serial: &str) -> Res<Reply> {
        self.need_admin(serial, "stop a drying")?;
        let ams_id = self.json()?["ams_id"].as_i64().ok_or_else(|| Fail::bad("ams_id is required"))?;
        let here = |j: &&Value| is_dry(j) && j["state"] == "drying" && j["printer"] == serial && j["dry"]["ams_id"] == ams_id;
        if let Some(job) = self.app.queue().jobs().iter().find(here) {
            return ok(self.app.queue().stop_dry(self.app, &text(&job["id"]))?);
        }
        self.app.command(&format!("/api/ams/{serial}/drying/stop"), json!({"ams_id": ams_id}))?;
        ok(json!({"stopped": ams_id}))
    }

    /// Start the next job of a printer, or a named one.
    pub fn start(&mut self, serial: &str, named: bool) -> Res<Reply> {
        let b = self.json()?;
        let id = Some(str_or(&b["job_id"], "")).filter(|i| named && !i.is_empty());
        if named && id.is_none() {
            return Err(Fail::bad("job_id is required"));
        }
        let how = Start {
            plate_clear: b["plate_clear"] == true,
            job_id: id.as_deref(),
            confirmed: b["confirmed"] == true,
            plate: b["plate"].clone(),
            looked: false,
        };
        ok(self.app.bound(&self.c).start(serial, &how)?)
    }

    /// The changes of a waiting job.
    pub fn change_job(&mut self, id: &str, action: &str) -> Res<Reply> {
        let known = ["reorder", "move", "edit", "cancel", "retry", "approve", "reject", "comments", "skip", "stop", "auto-start"];
        if !known.contains(&action) {
            return not_found();
        }
        if ["retry", "skip", "stop"].contains(&action) {
            let api = self.app.bound(&self.c);
            return ok(match action {
                "retry" => api.retry(id),
                "skip" => api.skip(id),
                _ => api.stop_dry(id),
            }?);
        }
        let b = self.json()?;
        let api = self.app.bound(&self.c);
        let optional = |key: &str, wrong: &str| match &b[key] {
            Value::Null => Ok(None),
            Value::String(s) => Ok(Some(s.as_str())),
            _ => Err(Fail::bad(wrong)),
        };
        ok(match action {
            "reorder" => {
                let position = b["position"].as_i64().ok_or_else(|| Fail::bad("position must be an integer"))?;
                api.reorder(id, position, optional("scope", "scope must be a printer serial")?)
            }
            "move" => api.move_to(id, &b["target"], b.get("model").unwrap_or(&json!(""))),
            "edit" => api.edit(id, &b["name"], &b["options"]),
            "cancel" => api.cancel(id, b["force"] == true),
            "approve" => api.approve(id, optional("variant", "variant must be the id of a variant")?),
            "reject" => api.reject(id, &b["note"]),
            "comments" => api.add_comment(id, &b),
            _ => api.set_auto_start(id, &b["on"]),
        }?)
    }
}
