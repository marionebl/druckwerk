//! The filament library of the printer cloud, and the requests to load a spool or to change a nozzle.
use super::access::Role;
use super::fail::{Fail, Res};
use super::filament::{self, Requests};
use super::queue::{is_dry, is_waiting, token_hex};
use super::registry::check_nozzles;
use super::store::wall;
use super::web::{Ask, ok};
use crate::http::{Reply, quote};
use crate::py::{str_or, text, truthy};
use serde_json::{Map, Value, json};
use std::collections::{BTreeSet, HashSet};

type Fields = Map<String, Value>;

/// (cloud fields, price) of a request body: the cloud's library has no price, so it stays here.
fn split_price(b: Value) -> Res<(Fields, Option<Value>)> {
    let Value::Object(mut fields) = b else { return Err(Fail::bad("Body must be a JSON object.")) };
    let price = fields.shift_remove("price_per_kg");
    if price.as_ref().is_some_and(|p| !p.is_null() && !p.as_f64().is_some_and(|p| p >= 0.0)) {
        return Err(Fail::bad("price_per_kg must be a number >= 0"));
    }
    Ok((fields, price))
}

fn note_of(b: &Value) -> Res<String> {
    let note = if truthy(b.get("note")) { b["note"].as_str() } else { Some("") };
    let note = note.filter(|n| n.chars().count() <= 200).ok_or_else(|| Fail::bad("note must be text of at most 200 characters"))?;
    Ok(note.trim().into())
}

impl Ask<'_> {
    /// The cloud accounts whose library the caller sees: all for an admin, else those with a printer the caller sees.
    fn library_accounts(&self) -> Res<Vec<String>> {
        let accounts =
            |list: &[Value]| -> BTreeSet<String> { list.iter().map(|p| str_or(&p["account"], "")).filter(|a| !a.is_empty()).collect() };
        let found = if self.app.is_admin_caller(&self.c) {
            let ask = || Ok(json!(accounts(self.app.bridge("GET", "/api/printers", None, 20.0)?.as_array().map_or(&[], Vec::as_slice))));
            self.app.cached("accounts", 60.0, ask)?.as_array().into_iter().flatten().map(text).collect()
        } else {
            let mut mine = self.app.registry.all();
            mine.retain(|p| self.app.role(&self.c, &text(&p["serial"])).is_some());
            accounts(&mine)
        };
        if found.is_empty() {
            return Err(Fail::conflict("No printer cloud account is linked for your printers; link one in the bridge setup."));
        }
        Ok(found.into_iter().collect())
    }

    pub fn visible_spools(&self) -> Res<Vec<Value>> {
        let is_admin = self.app.is_admin_caller(&self.c);
        let mut out = Vec::new();
        for account in self.library_accounts()? {
            for spool in self.app.library(&account)?.as_array().into_iter().flatten() {
                // A spool in a printer that the caller cannot see stays hidden.
                let printer = str_or(&spool["printer"], "");
                if is_admin || printer.is_empty() || self.app.role(&self.c, &printer).is_some() {
                    let mut spool = spool.clone();
                    spool["price_per_kg"] = self.app.prices.of(&spool["id"]);
                    out.push(spool);
                }
            }
        }
        Ok(out)
    }

    fn need_spool_admin(&self, account: &str) -> Res<()> {
        let here = |p: &Value| p["account"] == account && self.app.role(&self.c, &text(&p["serial"])) == Some(Role::Admin);
        if self.app.is_admin_caller(&self.c) || self.app.registry.all().iter().any(here) {
            return Ok(());
        }
        Err(Fail::rule("only an admin of the spool's printer (or a Home Assistant admin) manages spools"))
    }

    fn visible_spool(&self, id: &str) -> Res<Value> {
        self.visible_spools()?.into_iter().find(|s| s["id"] == id).ok_or_else(|| Fail::missing("no such spool"))
    }

    fn own_spool(&self, id: &str) -> Res<(Value, String)> {
        let spool = self.visible_spool(id)?;
        let account = text(&spool["account"]);
        self.need_spool_admin(&account)?;
        Ok((spool, account))
    }

    pub fn add_spool(&mut self) -> Res<Reply> {
        let (mut fields, price) = split_price(self.json()?)?;
        let accounts = self.library_accounts()?;
        let named = fields.shift_remove("account").filter(|a| truthy(Some(a))).map(|a| text(&a));
        let account = match (named, &accounts[..]) {
            (Some(named), _) => named,
            (None, [only]) => only.clone(),
            _ => return Err(Fail::bad(format!("account is required: {}", accounts.join(", ")))),
        };
        if !accounts.contains(&account) {
            return Err(Fail::rule("this printer cloud account is not one of yours"));
        }
        self.need_spool_admin(&account)?;
        let path = format!("/api/filament?account={}", quote(&account));
        let mut made = self.app.bridge("POST", &path, Some(&fields.into()), 30.0)?;
        self.app.forget_library(&account);
        if let Some(price) = price.filter(|p| !p.is_null() && !made["id"].is_null()) {
            self.app.prices.set(&made["id"], price)?;
        }
        made["price_per_kg"] = self.app.prices.of(&made["id"]);
        ok(made)
    }

    pub fn change_spool(&mut self, id: &str) -> Res<Reply> {
        let (mut spool, account) = self.own_spool(id)?;
        let (fields, price) = split_price(self.json()?)?;
        if !fields.is_empty() {
            let path = format!("/api/filament/{id}?account={}", quote(&account));
            let made = self.app.bridge("PUT", &path, Some(&fields.clone().into()), 30.0)?;
            self.app.forget_library(&account);
            let out = spool.as_object_mut().expect("a spool is an object");
            out.extend(fields);
            out.extend(made.as_object().cloned().unwrap_or_default());
        }
        if let Some(price) = price {
            self.app.prices.set(&json!(id), price)?;
        }
        spool["price_per_kg"] = self.app.prices.of(&json!(id));
        ok(spool)
    }

    pub fn delete_spool(&self, id: &str) -> Res<Reply> {
        let (_, account) = self.own_spool(id)?;
        self.app.bridge("DELETE", &format!("/api/filament/{id}?account={}", quote(&account)), None, 30.0)?;
        self.app.forget_library(&account);
        self.app.prices.set(&json!(id), Value::Null)?;
        ok(json!({"removed": id}))
    }

    // -- requests to the printer's owner --
    fn list(&self, is_load: bool) -> &'static Requests {
        if is_load { &self.app.loads } else { &self.app.nozzle_requests }
    }

    pub fn requests(&self, is_load: bool) -> Res<Reply> {
        let jobs = self.app.queue().jobs();
        let waiting: HashSet<String> = jobs.iter().filter(|j| is_waiting(j)).map(|j| text(&j["id"])).collect();
        self.app.settle_requests(&waiting, is_load)?;
        let mut all = self.list(is_load).all();
        all.retain(|r| self.app.role(&self.c, &text(&r["printer"])).is_some());
        ok(all.into())
    }

    pub fn delete_request(&self, id: &str, is_load: bool) -> Res<Reply> {
        let list = self.list(is_load);
        let hit = list.all().into_iter().find(|r| r["id"] == id);
        let hit = hit.and_then(|r| Some((self.app.role(&self.c, &text(&r["printer"]))?, r)));
        let kind = if is_load { "load" } else { "nozzle" };
        let (role, request) = hit.ok_or_else(|| Fail::missing(format!("no such {kind} request")))?;
        if request["user_id"] != self.c.user_id.as_str() && role != Role::Admin {
            return Err(Fail::rule("only the requester or an admin of the printer can cancel this request"));
        }
        list.remove(&request["id"])?;
        ok(json!({"removed": id}))
    }

    /// The waiting print job that a request is for.
    fn request_job(&self, b: &Value, serial: &str) -> Res<Value> {
        let id = b["job_id"].as_str().filter(|i| i.len() == 12 && i.bytes().all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c)));
        let id = id.ok_or_else(|| Fail::bad("job_id is required: ask from a queue entry"))?;
        let job = self.app.queue().jobs().into_iter().find(|j| j["id"] == id && is_waiting(j) && !is_dry(j));
        let job = job.ok_or_else(|| Fail::missing("no such waiting print job"))?;
        if !self.app.access.serials_of(&job).iter().any(|s| s == serial) {
            return Err(Fail::bad("that job does not print on this printer"));
        }
        if self.app.role(&self.c, serial) != Some(Role::Admin) && job["owner_user_id"] != self.c.user_id.as_str() {
            return Err(Fail::rule("only the job's owner or an admin of the printer can ask for a change for it"));
        }
        Ok(job)
    }

    /// Store the request, and tell the owner unless another job already asked for the same.
    fn ask_owner(&self, is_load: bool, fields: Value, job: &Value, printer: &Value, note: String, same: &[&str]) -> Res<Reply> {
        let list = self.list(is_load);
        let mut request = json!({"id": token_hex(6), "printer": printer["serial"], "job_id": job["id"], "job_name": job["name"],
                                 "user_id": self.c.user_id, "user_name": self.c.shown(), "note": note, "created_at": wall() as i64});
        request.as_object_mut().expect("an object").extend(fields.as_object().cloned().unwrap_or_default());
        let told = list.all().iter().any(|r| r["printer"] == request["printer"] && same.iter().all(|k| r[*k] == request[*k]));
        let (request, created) = list.add(request)?;
        if created && !told {
            let mut event = request.clone();
            event["printer_name"] = printer["name"].clone();
            let kind = if is_load { "load_requested" } else { "nozzle_requested" };
            self.app.emit(kind, &text(&printer["serial"]), None, json!({"request": event}));
        }
        ok(request)
    }

    pub fn request_load(&mut self, id: &str) -> Res<Reply> {
        let b = self.json()?;
        let serial = Some(str_or(&b["printer"], "")).filter(|s| !s.is_empty()).ok_or_else(|| Fail::bad("printer is required"))?;
        let note = note_of(&b)?;
        let printer = self.printer(&serial)?;
        let job = self.request_job(&b, &serial)?;
        let spool = self.visible_spool(id)?;
        if self.app.ams(&serial, &self.app.status_now(&serial)).is_empty() {
            return Err(Fail::bad("this printer has no AMS"));
        }
        if spool["printer"] == serial.as_str() && truthy(spool.get("in_printer")) {
            return Err(Fail::conflict("this spool is already in that printer"));
        }
        let words: Vec<String> = ["brand", "type", "name"].iter().map(|k| str_or(&spool[*k], "")).filter(|w| !w.is_empty()).collect();
        let fields = json!({"spool_id": id, "spool_label": words.join(" "), "colour": spool["colour"]});
        self.ask_owner(true, fields, &job, &printer, note, &["spool_id"])
    }

    pub fn request_nozzle(&mut self, serial: &str) -> Res<Reply> {
        let b = self.json()?;
        let (diameter, kind) = (str_or(&b["diameter"], ""), if truthy(b.get("type")) { b["type"].clone() } else { json!("") });
        let fields = json!({"diameter": diameter, "type": kind});
        check_nozzles(&json!([fields]))?;
        let note = note_of(&b)?;
        let printer = self.printer(serial)?;
        let job = self.request_job(&b, serial)?;
        if filament::nozzle_fits(&self.app.installed_nozzle(serial), &diameter, &text(&kind)) {
            return Err(Fail::conflict("this nozzle is already in that printer"));
        }
        self.ask_owner(false, fields, &job, &printer, note, &["diameter", "type"])
    }
}
