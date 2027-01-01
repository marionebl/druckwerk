//! The routes of the setup page: accounts, printers, grants, peers and shared printers; and what the page asks about itself.
use super::app::{App, model_of};
use super::fail::{Fail, Res};
use super::store::{log, wall};
use super::web::{Ask, ok};
use super::{actions, inbox, peers};
use crate::http::{Reply, unquote};
use crate::py::{str_or, text, truthy};
use crate::sync::Locked;
use serde_json::{Map, Value, json};

/// Bytes; JSON escapes the description a second time.
const FEEDBACK_MAX: u64 = 1_500_000;
const DESCRIPTION_MAX: usize = 300_000;
/// Each item starts a Claude session.
const FEEDBACK_PER_HOUR: usize = 10;
const DOMAINS: &str = "schedule,input_boolean,binary_sensor,person";

/// The setup form's view of a registered printer.
fn config_view(p: &Value) -> Value {
    json!({"serial": p["serial"], "name": p["name"], "model": p["model"], "account": p["account"], "ha_prefix": p["prefix"],
           "plate": p["plate_type"], "nozzles": p["nozzles"], "pause_entities": p["pause_entities"],
           "electricity_kwh_price": p["electricity_kwh_price"].as_f64().map_or(json!(0), |_| p["electricity_kwh_price"].clone()),
           "owner": str_or(&p["owner"], ""), "beside_parts": truthy(p.get("beside_parts"))})
}

fn same_serial(list: &Value, serial: &str) -> Option<Value> {
    list.as_array()?.iter().find(|d| d["serial"] == serial).cloned()
}

impl App {
    /// Display name of a Home Assistant user or a peer; None when unknown.
    fn user_name(&self, id: &str) -> Option<String> {
        if let Some(peer) = id.strip_prefix("peer:") {
            return self.peers.find(peer).map(|p| format!("{} (peer)", text(&p["name"])));
        }
        self.user(id).map(|u| text(&u["name"])).filter(|n| !n.is_empty())
    }

    fn grant_view(&self, grant: &Value) -> Value {
        let id = text(&grant["user_id"]);
        let mut out = grant.clone();
        out["active"] = json!(self.access.grants.is_active(self, grant));
        out["user_name"] = json!(self.user_name(&id).unwrap_or(id));
        out
    }
}

impl Ask<'_> {
    pub fn me(&self) -> Res<Reply> {
        let all = self.app.registry.all();
        let role = |p: &Value| Some(json!({"serial": p["serial"], "role": self.app.role(&self.c, &text(&p["serial"]))?.name()}));
        let roles: Vec<Value> = all.iter().filter_map(role).collect();
        let named = || self.app.user(&self.c.user_id).map_or(String::new(), |u| text(&u["name"]));
        let name = if self.c.display.is_empty() { named() } else { self.c.display.clone() };
        ok(json!({"user_id": self.c.user_id, "name": name, "is_admin": self.app.is_admin_caller(&self.c), "setup_done": !all.is_empty(),
                  "printers": roles}))
    }

    pub fn setup(&self) -> Res<Reply> {
        let health = self.app.bridge("GET", "/api/health", None, 10.0)?;
        let listed = self.app.bridge("GET", "/api/printers", None, 20.0)?;
        self.app.try_auto_register(0.0, Some(&listed));
        let printer = |d: &Value| {
            let serial = text(&d["serial"]);
            let (name, config) = (str_or(&d["name"], &serial), self.app.registry.find(&serial));
            json!({"serial": serial, "device_name": name, "model": model_of(d), "account": d["account"], "configured": config.is_some(),
                   "suggested_prefix": self.app.default_prefix(&serial, &name), "config": config.as_ref().map(config_view)})
        };
        let account = |a: &Value| {
            json!({"id": a["id"], "email": a["email"], "logged_in": a.get("logged_in").unwrap_or(&json!(true)),
                   "daemon_running": truthy(a["daemon"].get("running"))})
        };
        let printers: Vec<Value> = listed.as_array().into_iter().flatten().map(printer).collect();
        let accounts: Vec<Value> = health["accounts"].as_array().into_iter().flatten().map(account).collect();
        ok(json!({"accounts": accounts, "printers": printers, "plates_inbox": self.app.inbox.status()}))
    }

    pub fn login(&mut self, step: &str) -> Res<Reply> {
        let body = self.json()?;
        ok(self.app.bridge("POST", &format!("/api/login/{step}"), Some(&body), 120.0)?)
    }

    pub fn delete_account(&self, id: &str) -> Res<Reply> {
        let known = (1..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
        if !known {
            return super::web::not_found();
        }
        ok(self.app.bridge("DELETE", &format!("/api/accounts/{id}"), None, 30.0)?)
    }

    pub fn put_printer(&mut self, serial: &str) -> Res<Reply> {
        let (app, b) = (self.app, self.json()?);
        let price = b.get("electricity_kwh_price").cloned().unwrap_or(json!(0));
        if !price.as_f64().is_some_and(|p| p >= 0.0) {
            return Err(Fail::bad("electricity_kwh_price must be a number >= 0"));
        }
        let known = same_serial(&app.bridge("GET", "/api/printers", None, 20.0)?, serial);
        let old = app.registry.find(serial);
        if known.is_none() && old.is_none() {
            return Err(Fail::missing("the logged-in accounts have no printer with that serial"));
        }
        let (had, old) = (old.is_some(), old.unwrap_or_default());
        // A missing key keeps the owner.
        let owner = b.get("owner").cloned().unwrap_or_else(|| if had { old["owner"].clone() } else { json!("") });
        if truthy(Some(&owner)) && app.user(&text(&owner)).is_none() {
            return Err(Fail::bad("owner must be an active Home Assistant user id (or empty for none)"));
        }
        let prefix = str_or(&b["ha_prefix"], "").trim().to_string();
        let prefix = if prefix.is_empty() { app.default_prefix(serial, &str_or(&b["name"], serial)) } else { prefix };
        let model = known.as_ref().map(model_of).filter(|m| !m.is_empty()).map_or_else(|| old["model"].clone(), |m| json!(m));
        let fields = json!({
            "name": b["name"], "model": model, "account": known.map_or_else(|| old["account"].clone(), |k| k["account"].clone()),
            "prefix": prefix, "plate_type": b["plate"], "nozzles": b.get("nozzles").unwrap_or(&old["nozzles"]),
            "pause_entities": b["pause_entities"], "electricity_kwh_price": price, "owner": owner,
            "beside_parts": b.get("beside_parts").unwrap_or(&old["beside_parts"]),
        });
        ok(config_view(&app.registry.put(serial, &fields)?))
    }

    pub fn delete_printer(&self, serial: &str) -> Res<Reply> {
        self.app.registry.find(serial).ok_or_else(|| Fail::missing("unknown printer"))?;
        self.app.registry.remove(serial)?;
        self.app.registry.mark_removed(serial)?;
        ok(json!({"removed": serial}))
    }

    /// The values that connect the integration by hand.
    pub fn integration_address(&self) -> Res<Reply> {
        let found = self.app.ha.command("config_entries/get", json!({"domain": "druckwerk"}));
        let connected = found.unwrap_or_else(|e| {
            log(&format!("config entries: {e}"));
            Value::Null
        });
        let url = format!("http://{}:{}", self.app.hostname()?, self.app.set.port);
        ok(json!({"url": url, "secret": self.app.secret, "connected": truthy(Some(&connected))}))
    }

    // -- grants --
    pub fn grants(&self) -> Res<Reply> {
        ok(self.app.bound(&self.c).grants()?.iter().map(|g| self.app.grant_view(g)).collect::<Vec<_>>().into())
    }

    pub fn add_grant(&mut self) -> Res<Reply> {
        let b = self.json()?;
        let keys = ["user_id", "printer", "role", "until", "condition_entity", "needs_approval"];
        let fields: Map<String, Value> = keys.iter().filter_map(|k| Some((k.to_string(), b.get(k)?.clone()))).collect();
        let user = str_or(&b["user_id"], "");
        if user.starts_with("peer:") && self.app.user_name(&user).is_none() {
            return Err(Fail::bad("user_id must name an existing peer"));
        }
        ok(self.app.grant_view(&self.app.bound(&self.c).add_grant(&fields.into())?))
    }

    // -- peers and shared printers --
    pub fn peers(&self) -> Res<Reply> {
        let view = |p: &Value| json!({"peer": p["peer"], "name": p["name"], "created_at": p["created_at"]});
        ok(self.app.peers.all().iter().map(view).collect::<Vec<_>>().into())
    }

    /// The pairing code holds the secret and is shown once; the repository is the one of the plates inbox.
    pub fn add_peer(&mut self) -> Res<Reply> {
        let peer = self.app.peers.add(&self.json()?["name"])?;
        let repo = inbox::options(&self.app.set.data).repo;
        let code = peers::encode_code(&repo, &self.app.host_label(), &text(&peer["peer"]), &text(&peer["secret"]));
        ok(json!({"peer": peer["peer"], "name": peer["name"], "code": code}))
    }

    /// A new peer with the same name gets the same id, so the old grants go with it.
    pub fn delete_peer(&self, peer: &str) -> Res<Reply> {
        self.app.peers.remove(peer)?;
        for grant in self.app.access.grants.all().iter().filter(|g| g["user_id"] == format!("peer:{peer}")) {
            self.app.access.grants.remove(&text(&grant["id"]))?;
        }
        ok(json!({"removed": peer}))
    }

    pub fn add_remote(&mut self) -> Res<Reply> {
        let b = self.json()?;
        ok(self.app.remotes.add(&b["code"], &b["token"])?)
    }

    pub fn delete_remote(&self, key: &str) -> Res<Reply> {
        let key = unquote(key);
        self.app.remotes.remove(&key)?;
        ok(json!({"removed": key}))
    }

    /// Cancel or move a job of this install on a shared printer; the host applies it under its own rules.
    pub fn remote_request(&mut self, serial: &str, job: &str, action: &str) -> Res<Reply> {
        let position = self.json()?["position"].take();
        ok(self.app.remotes.request(serial, action, job, &position)?)
    }

    // -- Home Assistant lookups --
    pub fn entities(&self) -> Res<Reply> {
        let domains = Some(self.h.query("domains")).filter(|d| !d.is_empty()).unwrap_or(DOMAINS.into());
        let states = self.app.ha.states()?;
        let wanted = |id: &&String| domains.split(',').any(|d| id.split('.').next() == Some(d));
        let mut ids: Vec<&String> = states.keys().filter(wanted).collect();
        ids.sort();
        let view = |id: &String| {
            let s = &states[id];
            json!({"entity_id": id, "name": str_or(&s["attributes"]["friendly_name"], id), "state": s["state"]})
        };
        ok(ids.into_iter().map(view).collect::<Vec<_>>().into())
    }

    /// A switch for the condition of a grant, named after its person and printer.
    pub fn create_switch(&mut self) -> Res<Reply> {
        let b = self.json()?;
        let user = self.app.user_name(&str_or(&b["user_id"], ""));
        let user = user.ok_or_else(|| Fail::bad("user_id must be an active Home Assistant user"))?;
        let printer = self.app.registry.find(&str_or(&b["printer"], ""));
        if b["printer"] != "*" && printer.is_none() {
            return Err(Fail::bad("printer must be a known serial or *"));
        }
        let name = format!("Druckwerk {user} {}", printer.map_or("All printers".into(), |p| text(&p["name"])));
        let made = self.app.ha.command("input_boolean/create", json!({"name": name, "icon": "mdi:printer-3d"}))?;
        // The state is not in the shared list of states yet.
        ok(json!({"entity_id": format!("input_boolean.{}", text(&made["id"])), "name": name, "state": "off"}))
    }

    /// One item of the to-do list todo.feedback, which an automation turns into a Claude session.
    pub fn feedback(&mut self) -> Res<Reply> {
        let wrong = || Fail::bad(format!("expected {{\"item\": ..., \"description\": ...}} of at most {FEEDBACK_MAX} bytes"));
        let length = self.h.content_length().map_err(Fail::bad)?;
        if !(1..=FEEDBACK_MAX).contains(&length) {
            return Err(wrong());
        }
        let b: Value = serde_json::from_slice(&self.h.body(length)?).map_err(|_| wrong())?;
        let item = b["item"].as_str().filter(|i| (1..=300).contains(&i.chars().count())).ok_or_else(wrong)?;
        let description = b["description"].as_str().filter(|d| !d.is_empty()).ok_or_else(wrong)?;
        if description.len() > DESCRIPTION_MAX {
            return Err(Fail::bad(format!("description is longer than {DESCRIPTION_MAX} bytes")));
        }
        {
            let mut all = self.app.feedback.get();
            let sent = all.entry(self.c.user_id.clone()).or_default();
            sent.retain(|at| wall() - at < 3600.0);
            if sent.len() >= FEEDBACK_PER_HOUR {
                return Err(Fail::new(429, format!("at most {FEEDBACK_PER_HOUR} feedback items per hour")));
            }
            sent.push(wall());
        }
        let from = if self.c.display.is_empty() { String::new() } else { format!(" · from {}", self.c.display) };
        let data = json!({"entity_id": "todo.feedback", "item": format!("{item}{from}"), "description": description});
        self.app.ha.call_service("todo", "add_item", &data, false)?;
        ok(json!({"ok": true}))
    }

    /// The events after ?since=; without it only the number to start from.
    pub fn events(&self) -> Res<Reply> {
        if !self.c.internal {
            return Err(Fail::rule("only the Home Assistant integration can do this"));
        }
        self.app.sync()?;
        let since = self.h.query("since");
        let events = self.app.events.get();
        let list: Vec<&Value> = if since.is_empty() {
            Vec::new()
        } else {
            let since = since.trim().parse::<f64>().map_err(|_| Fail::bad("since must be an integer"))? as i64;
            events.list.iter().filter(|e| e["seq"].as_i64().is_some_and(|s| s > since)).collect()
        };
        ok(json!({"seq": events.seq, "manifest_revision": actions::revision(), "events": list}))
    }
}
