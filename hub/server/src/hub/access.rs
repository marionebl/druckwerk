//! Access control on top of the queue: Home Assistant accounts, per-printer grants.
//!
//! Identity comes from Supervisor ingress headers; cloud logins never reach users. A grant is active while `until` is in the
//! future and its condition entity (any helper or binary_sensor) is "on", so Home Assistant decides schedules and presence.
use super::fail::{Fail, Res};
use super::queue::{Host, NewJob, Owner, Queue, Start, token_hex};
use super::registry::Registry;
use super::store::{read_json, write_json};
use crate::py::{self, str_or};
use crate::sync::Locked;
use chrono::{DateTime, NaiveDate, NaiveDateTime};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Role {
    Admin,
    User,
}

impl Role {
    pub fn name(self) -> &'static str {
        if self == Role::Admin { "admin" } else { "user" }
    }
}

#[derive(Clone, Default, Debug)]
pub struct Caller {
    pub user_id: String,
    pub name: String,
    pub display: String,
    /// The integration's path, proven by the secret and never read from a header.
    pub internal: bool,
}

impl Caller {
    pub fn new(user_id: &str, name: &str, display: &str, internal: bool) -> Self {
        let display = if display.is_empty() { name } else { display };
        Caller { user_id: user_id.into(), name: name.into(), display: display.into(), internal }
    }

    pub fn shown(&self) -> &str {
        if self.display.is_empty() { &self.name } else { &self.display }
    }
}

/// Unix time of an ISO datetime; one without a zone is UTC.
fn until(value: &str) -> Res<f64> {
    let wrong = || Fail::bad("until must be an ISO datetime");
    let text = value.replacen(' ', "T", 1);
    let zoned = ["%Y-%m-%dT%H:%M:%S%.f%#z", "%Y-%m-%dT%H:%M%#z"];
    let plain = ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%dT%H:%M"];
    let millis = zoned
        .iter()
        .find_map(|f| DateTime::parse_from_str(&text, f).ok())
        .map(|t| t.timestamp_millis())
        .or_else(|| plain.iter().find_map(|f| NaiveDateTime::parse_from_str(&text, f).ok()).map(|t| t.and_utc().timestamp_millis()))
        .or_else(|| NaiveDate::parse_from_str(&text, "%Y-%m-%d").ok()?.and_hms_opt(0, 0, 0).map(|t| t.and_utc().timestamp_millis()));
    millis.map(|ms| ms as f64 / 1000.0).ok_or_else(wrong)
}

pub struct Grants {
    registry: Arc<Registry>,
    path: PathBuf,
    items: Mutex<Vec<Value>>,
}

impl Grants {
    pub fn new(registry: Arc<Registry>, data_dir: &Path) -> io::Result<Self> {
        let path = data_dir.join("grants.json");
        let items = read_json(&path, json!([]))?.as_array().cloned().unwrap_or_default();
        let grants = Grants { registry, path, items: Mutex::new(items) };
        grants.migrate_owners().map_err(|e| io::Error::other(e.text))?;
        Ok(grants)
    }

    pub fn all(&self) -> Vec<Value> {
        self.items.get().clone()
    }

    pub fn add(&self, fields: &Value) -> Res<Value> {
        if str_or(&fields["user_id"], "").trim().is_empty() {
            return Err(Fail::bad("user_id is required"));
        }
        let printer = fields["printer"].as_str().filter(|p| *p == "*" || self.registry.find(p).is_some());
        let printer = printer.ok_or_else(|| Fail::bad("printer must be a known serial or *"))?;
        if fields.get("role").is_some_and(|r| r != "user") {
            return Err(Fail::bad("role must be user")); // ownership is a printer property
        }
        let mut grant = json!({"id": token_hex(6), "user_id": fields["user_id"], "printer": printer, "role": "user"});
        if py::truthy(fields.get("until")) {
            until(fields["until"].as_str().unwrap_or(""))?;
            grant["until"] = fields["until"].clone();
        }
        if py::truthy(fields.get("condition_entity")) {
            if !fields["condition_entity"].as_str().is_some_and(|e| e.contains('.')) {
                return Err(Fail::bad("condition_entity must be an entity id"));
            }
            grant["condition_entity"] = fields["condition_entity"].clone();
        }
        match fields.get("needs_approval") {
            None | Some(Value::Bool(false)) => {}
            Some(Value::Bool(true)) => grant["needs_approval"] = json!(true),
            Some(_) => return Err(Fail::bad("needs_approval must be a boolean")),
        }
        let mut items = self.items.get();
        items.push(grant.clone());
        write_json(&self.path, &json!(*items))?;
        Ok(grant)
    }

    /// Owner grants of older versions become the printer's `owner`. A grant is dropped once every printer it covered is owned
    /// by its user; otherwise (another owner, or no printer yet for "*") it stays as a user grant or waits.
    pub fn migrate_owners(&self) -> Res<()> {
        let (mut items, mut changed) = (self.items.get(), false);
        let mut kept = Vec::new();
        for mut grant in items.clone() {
            let serials: Vec<String> = match grant["printer"].as_str() {
                _ if grant["role"] != "owner" => Vec::new(),
                Some("*") => self.registry.all().iter().map(|p| py::text(&p["serial"])).collect(),
                printer => printer.map(String::from).into_iter().collect(),
            };
            if serials.is_empty() {
                kept.push(grant);
                continue;
            }
            changed = true;
            let user = py::text(&grant["user_id"]);
            for s in &serials {
                if self.registry.find(s).is_some_and(|p| !py::truthy(p.get("owner"))) {
                    self.registry.set_owner(s, &user)?;
                }
            }
            if !serials.iter().all(|s| self.registry.find(s).is_some_and(|p| p["owner"] == user.as_str())) {
                grant["role"] = json!("user");
                kept.push(grant);
            }
        }
        if changed {
            *items = kept;
            write_json(&self.path, &json!(*items))?;
        }
        Ok(())
    }

    pub fn remove(&self, id: &str) -> Res<()> {
        let mut items = self.items.get();
        let at = items.iter().position(|g| g["id"] == id).ok_or_else(|| Fail::missing("no such grant"))?;
        items.remove(at);
        Ok(write_json(&self.path, &json!(*items))?)
    }

    pub fn is_active(&self, h: &dyn Host, grant: &Value) -> bool {
        let over = py::truthy(grant.get("until")) && !until(&py::text(&grant["until"])).is_ok_and(|t| h.clock() < t);
        let condition = grant["condition_entity"].as_str().filter(|e| !e.is_empty());
        !over && condition.is_none_or(|e| h.state(e).as_deref() == Some("on"))
    }

    fn active(&self, h: &dyn Host, user_id: &str, serial: &str) -> Vec<Value> {
        let covers = |g: &Value| g["user_id"] == user_id && (g["printer"] == serial || g["printer"] == "*");
        self.all().into_iter().filter(|g| covers(g) && self.is_active(h, g)).collect()
    }
}

pub struct Access {
    pub registry: Arc<Registry>,
    pub grants: Grants,
}

impl Access {
    pub fn is_global_admin(&self, h: &dyn Host, c: &Caller) -> bool {
        c.internal || h.is_admin(&c.user_id)
    }

    /// This caller's role on one printer.
    pub fn role(&self, h: &dyn Host, c: &Caller, serial: &str) -> Option<Role> {
        let owner = || self.registry.find(serial).is_some_and(|p| py::truthy(p.get("owner")) && p["owner"] == c.user_id.as_str());
        if self.is_global_admin(h, c) || owner() {
            return Some(Role::Admin);
        }
        if self.grants.active(h, &c.user_id, serial).is_empty() { None } else { Some(Role::User) }
    }

    fn serials_for(&self, target: &Value, model: &Value) -> Vec<String> {
        if target != "any" {
            return vec![py::text(target)];
        }
        let same = |p: &Value| py::text(&p["model"]).to_lowercase() == py::text(model).to_lowercase();
        self.registry.all().iter().filter(|p| same(p)).map(|p| py::text(&p["serial"])).collect()
    }

    /// Printers a job can run on (or ran on).
    pub fn serials_of(&self, job: &Value) -> Vec<String> {
        if py::truthy(job.get("printer")) { vec![py::text(&job["printer"])] } else { self.serials_for(&job["target"], &job["model"]) }
    }

    pub fn best(&self, h: &dyn Host, c: &Caller, serials: &[String]) -> Option<Role> {
        let roles: Vec<Role> = serials.iter().filter_map(|s| self.role(h, c, s)).collect();
        if roles.contains(&Role::Admin) { Some(Role::Admin) } else { roles.first().copied() }
    }

    /// Start-time check, so an "any" job never lands where its owner has no active grant.
    pub fn job_allowed(&self, h: &dyn Host, job: &Value, serial: &str) -> bool {
        job["owner_user_id"].as_str().is_none_or(|uid| self.role(h, &Caller::new(uid, "", "", false), serial).is_some())
    }

    pub fn bind<'a>(&'a self, queue: &'a Queue, h: &'a dyn Host, caller: &'a Caller) -> Bound<'a> {
        Bound { a: self, q: queue, h, c: caller }
    }
}

/// The queue for one caller; every call checks the rule that governs it.
pub struct Bound<'a> {
    a: &'a Access,
    q: &'a Queue,
    h: &'a dyn Host,
    pub c: &'a Caller,
}

impl Bound<'_> {
    fn role_on(&self, job: &Value) -> Option<Role> {
        self.a.best(self.h, self.c, &self.a.serials_of(job))
    }

    fn need_admin(&self, serials: &[String], rule: &str) -> Res<()> {
        if self.a.best(self.h, self.c, serials) == Some(Role::Admin) { Ok(()) } else { Err(Fail::rule(rule)) }
    }

    fn job(&self, id: &str) -> Res<Value> {
        self.q.lock().find(id).cloned()
    }

    fn owns(&self, job: &Value) -> bool {
        job["owner_user_id"] == self.c.user_id.as_str()
    }

    /// True for an admin of the job's printer, and for its owner while a grant is active.
    fn may_change(&self, job: &Value) -> bool {
        match self.role_on(job) {
            Some(Role::Admin) => true,
            Some(Role::User) => self.owns(job),
            None => false,
        }
    }

    /// The owner of a new job: needs an active grant on the target, and approval if the grants say so.
    fn owner(&self, target: &Value, model: &Value) -> Res<Owner> {
        let serials = self.a.serials_for(target, model);
        let role = self.a.best(self.h, self.c, &serials);
        let role = role.ok_or_else(|| Fail::rule("adding a job needs an active grant on the target printer"))?;
        let mut grants = serials.iter().flat_map(|s| self.a.grants.active(self.h, &self.c.user_id, s));
        let pending = role == Role::User && grants.all(|g| py::truthy(g.get("needs_approval")));
        let user_id = Some(self.c.user_id.clone()).filter(|id| !id.is_empty());
        Ok(Owner { user_id, name: self.c.display.clone(), pending })
    }

    pub fn add(&self, new: NewJob) -> Res<Value> {
        let owner = self.owner(&new.target, &new.model)?;
        self.q.add(self.h, new, owner)
    }

    pub fn add_dry(&self, target: &Value, dry: &Value, name: &Value) -> Res<Value> {
        // A drying belongs to one printer, never "any".
        let serial = target.as_str().filter(|s| self.a.registry.find(s).is_some()).ok_or_else(|| Fail::bad("unknown printer"))?;
        self.q.add_dry(self.h, serial, dry, name, self.owner(target, &json!(""))?)
    }

    pub fn reorder(&self, id: &str, position: i64, scope: Option<&str>) -> Res<Value> {
        let job = self.job(id)?;
        match self.role_on(&job) {
            Some(Role::Admin) => self.q.reorder(self.h, id, position, None, scope),
            Some(Role::User) if self.owns(&job) => self.q.reorder(self.h, id, position, Some(&self.c.user_id), scope),
            _ => Err(Fail::rule("users may only reorder their own jobs; admins reorder any job")),
        }
    }

    pub fn move_to(&self, id: &str, target: &Value, model: &Value) -> Res<Value> {
        let job = self.job(id)?;
        self.need_admin(&self.a.serials_of(&job), "only an admin of the job's printer can move it")?;
        let model_there = if py::truthy(Some(model)) { model } else { &job["model"] };
        self.need_admin(&self.a.serials_for(target, model_there), "moving a job needs admin on the destination printer too")?;
        self.q.move_to(self.h, id, target, model)
    }

    pub fn edit(&self, id: &str, name: &Value, options: &Value) -> Res<Value> {
        if !self.may_change(&self.job(id)?) {
            return Err(Fail::rule("users may only edit their own jobs; admins edit any job"));
        }
        self.q.edit(self.h, id, name, options)
    }

    pub fn cancel(&self, id: &str, force: bool) -> Res<Value> {
        let job = self.job(id)?;
        if force {
            self.need_admin(&self.a.serials_of(&job), "only an admin of the job's printer can remove a started job")?;
        } else if !self.may_change(&job) {
            return Err(Fail::rule("users may only cancel their own jobs; admins cancel any job"));
        }
        self.q.cancel(self.h, id, force)
    }

    pub fn retry(&self, id: &str) -> Res<Value> {
        let history = self.q.history();
        let job = history.iter().find(|j| j["id"] == id).ok_or_else(|| Fail::missing("no such finished job"))?;
        self.need_admin(&self.a.serials_of(job), "only an admin of the job's printer can retry it")?;
        self.q.retry(self.h, id)
    }

    pub fn approve(&self, id: &str, variant: Option<&str>) -> Res<Value> {
        let job = self.job(id)?;
        let serials = self.a.serials_of(&job);
        // An "any" job runs only where its owner has a grant: its approver must administer such a printer.
        let fits: Vec<String> = serials.iter().filter(|s| self.a.job_allowed(self.h, &job, s)).cloned().collect();
        self.need_admin(if fits.is_empty() { &serials } else { &fits }, "only an admin of a printer that the job fits can approve")?;
        self.q.approve(self.h, id, variant, &self.c.display)
    }

    fn admin_job(&self, id: &str, rule: &str) -> Res<()> {
        self.need_admin(&self.a.serials_of(&self.job(id)?), rule)
    }

    pub fn reject(&self, id: &str, note: &Value) -> Res<Value> {
        self.admin_job(id, "only an admin of the job's printer can reject")?;
        self.q.reject(self.h, id, note, &self.c.display)
    }

    /// A job in the queue or in the history, for whoever sees its printer.
    pub fn get_job(&self, id: &str) -> Res<Value> {
        let job = self.q.find_any(id)?;
        if self.role_on(&job).is_some() { Ok(job) } else { Err(Fail::rule("you have no access to this job's printer")) }
    }

    pub fn add_comment(&self, id: &str, fields: &Value) -> Res<Value> {
        if !self.may_change(&self.q.find_any(id)?) {
            return Err(Fail::rule("only the job's owner or an admin can comment on a review"));
        }
        self.q.add_comment(self.h, id, fields, self.c.shown(), &self.c.user_id)
    }

    pub fn delete_comment(&self, id: &str, comment_id: &str) -> Res<Value> {
        let job = self.q.find_any(id)?;
        let role = self.role_on(&job);
        let hit = job["review"]["comments"].as_array().into_iter().flatten().find(|c| c["id"] == comment_id);
        let wrote = hit.is_some_and(|c| py::truthy(c.get("user_id")) && c["user_id"] == self.c.user_id.as_str());
        if role != Some(Role::Admin) && !(role.is_some() && wrote) {
            return Err(Fail::rule("only the author of a comment or an admin can delete it"));
        }
        self.q.delete_comment(self.h, id, comment_id)
    }

    pub fn skip(&self, id: &str) -> Res<Value> {
        self.admin_job(id, "only an admin of the job's printer can skip a job")?;
        self.q.skip(self.h, id)
    }

    pub fn start(&self, serial: &str, how: &Start) -> Res<Value> {
        self.need_admin(&[serial.into()], "only an admin of the printer can start a job")?;
        self.q.start(self.h, serial, how)
    }

    /// Auto-start starts a job without a person, so it needs the same right as a start.
    pub fn set_auto_start(&self, id: &str, on: &Value) -> Res<Value> {
        self.admin_job(id, "only an admin of the job's printer can turn on auto-start")?;
        self.q.set_auto_start(self.h, id, on)
    }

    pub fn stop_dry(&self, id: &str) -> Res<Value> {
        self.admin_job(id, "only an admin of the job's printer can stop a drying")?;
        self.q.stop_dry(self.h, id)
    }

    pub fn snapshot(&self) -> Value {
        let mut out = self.q.snapshot(self.h);
        let serials: Vec<String> = self.a.registry.all().iter().map(|p| py::text(&p["serial"])).collect();
        let seen: HashSet<String> = serials.into_iter().filter(|s| self.a.role(self.h, self.c, s).is_some()).collect();
        for key in ["jobs", "history"] {
            let list = out[key].as_array_mut();
            list.into_iter().for_each(|l| l.retain(|j| self.a.serials_of(j).iter().any(|s| seen.contains(s))));
        }
        out["printers"].as_array_mut().into_iter().for_each(|l| l.retain(|p| seen.contains(&py::text(&p["serial"]))));
        if let Some(plates) = out.get_mut("plates").and_then(Value::as_object_mut) {
            plates.retain(|serial, _| seen.contains(serial));
        }
        out
    }

    /// Grants are managed by Home Assistant admins only; owners do not delegate, to keep the model small.
    fn need_ha_admin(&self) -> Res<()> {
        if self.a.is_global_admin(self.h, self.c) { Ok(()) } else { Err(Fail::rule("only Home Assistant admins manage grants")) }
    }

    pub fn grants(&self) -> Res<Vec<Value>> {
        self.need_ha_admin()?;
        Ok(self.a.grants.all())
    }

    pub fn add_grant(&self, fields: &Value) -> Res<Value> {
        self.need_ha_admin()?;
        self.a.grants.add(fields)
    }

    pub fn remove_grant(&self, id: &str) -> Res<Value> {
        self.need_ha_admin()?;
        self.a.grants.remove(id)?;
        Ok(json!({"removed": id}))
    }
}
