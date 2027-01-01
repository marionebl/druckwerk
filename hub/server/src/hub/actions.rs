//! The actions of the Home Assistant integration and the tools of its LLM API: their manifest, the check of their fields
//! and what each one does. actions.json holds their names, fields and texts.
use super::app::{App, keep_newest};
use super::autostart::media_id;
use super::fail::{Fail, Res};
use super::web::{ACT_AS, Ask, SECRET};
use crate::client;
use crate::http::{JSON, quote};
use crate::py::{self, str_or, text, truthy};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::sync::LazyLock;

/// Snapshots kept per printer.
const SNAPSHOT_KEEP: usize = 20;
/// Seconds; the app copies the file into the share before it answers.
const QUEUE_TIMEOUT: f64 = 120.0;
const START_TIMEOUT: f64 = 400.0;
const TIMEOUT: f64 = 30.0;

static TABLE: LazyLock<Value> = LazyLock::new(|| serde_json::from_str(include_str!("actions.json")).expect("actions.json is valid"));
pub static MANIFEST: LazyLock<Value> = LazyLock::new(manifest);

// -- manifest --
fn entries(of: &Value) -> impl Iterator<Item = (&String, &Value)> {
    of.as_object().into_iter().flatten()
}

fn is_required(field: &Value) -> bool {
    truthy(field.get("required"))
}

/// JSON schema of one field for the LLM; every property carries a type.
fn field_schema(f: &Value) -> Value {
    let mut out = match f["kind"].as_str().unwrap_or("") {
        "bool" => json!({"type": "boolean"}),
        "tri" => json!({"anyOf": [{"type": "boolean"}, {"type": "string", "enum": ["auto"]}]}),
        "enum" => json!({"type": "string", "enum": f["values"]}),
        "int" => json!({"type": "integer"}),
        "options" => {
            let properties: Map<String, Value> = entries(&TABLE["options"]).map(|(k, v)| (k.clone(), field_schema(v))).collect();
            json!({"type": "object", "properties": properties, "additionalProperties": false})
        }
        "variants" => json!({"type": "array", "items": TABLE["variant"]}),
        "name" => json!({"type": "string", "maxLength": 80}),
        _ => json!({"type": "string"}),
    };
    for (key, name) in [("min", "minimum"), ("max", "maximum"), ("tool", "description"), ("default", "default")] {
        if let Some(value) = f.get(key) {
            out[name] = value.clone();
        }
    }
    out
}

fn tool_view(name: &str, tool: &Value) -> Value {
    let fields = &TABLE["actions"][text(&tool["action"])]["fields"];
    let properties: Map<String, Value> = entries(fields).map(|(k, f)| (k.clone(), field_schema(f))).collect();
    let required: Vec<&String> = entries(fields).filter(|(_, f)| is_required(f)).map(|(k, _)| k).collect();
    json!({"name": name, "description": tool["description"], "annotations": tool["annotations"],
           "parameters": {"type": "object", "properties": properties, "required": required}})
}

fn action_view(name: &str, action: &Value) -> Value {
    let field = |f: &Value| {
        let mut out = json!({"required": is_required(f)});
        for key in ["title", "description", "default", "example", "selector", "advanced"] {
            if let Some(value) = f.get(key) {
                out[key] = value.clone();
            }
        }
        out
    };
    let fields: Map<String, Value> = entries(&action["fields"]).map(|(k, f)| (k.clone(), field(f))).collect();
    json!({"name": name, "description": action["description"], "response": action["response"], "serial_fields": action["serial_fields"],
           "title": action["title"], "fields": fields})
}

fn manifest() -> Value {
    let actions: Vec<Value> = entries(&TABLE["actions"]).map(|(n, a)| action_view(n, a)).collect();
    let tools: Vec<Value> = entries(&TABLE["tools"]).map(|(n, t)| tool_view(n, t)).collect();
    let mut out = json!({"api_version": TABLE["api_version"], "actions": actions, "entities": TABLE["entities"],
                         "llm": {"prompt": TABLE["prompt"], "tools": tools}});
    out["revision"] = json!(&format!("{:x}", Sha256::digest(canonical(&out)))[..12]);
    out
}

/// Sorted keys, no spaces, non-ASCII escaped: the revision must not change with the order of the table.
fn canonical(value: &Value) -> String {
    match value {
        Value::Array(list) => format!("[{}]", list.iter().map(canonical).collect::<Vec<_>>().join(",")),
        Value::Object(map) => {
            let mut all: Vec<(&String, &Value)> = map.iter().collect();
            all.sort_by_key(|e| e.0);
            let pair = |(k, v): (&String, &Value)| format!("{}:{}", canonical(&json!(k)), canonical(v));
            format!("{{{}}}", all.into_iter().map(pair).collect::<Vec<_>>().join(","))
        }
        plain => String::from_utf8_lossy(&py::dumps(plain)).into_owned(),
    }
}

pub fn revision() -> &'static Value {
    &MANIFEST["revision"]
}

// -- field checks: an action coerces as Home Assistant's schemas did, a tool is strict like the LLM schemas --
fn invalid<T>(what: &str, path: &str) -> Res<T> {
    Err(Fail::bad(format!("{what} for dictionary value @ data{path}")))
}

fn to_bool(v: &Value, path: &str) -> Res<Value> {
    let word = v.as_str().map(|s| s.trim().to_lowercase());
    match (word.as_deref(), v) {
        (Some("1" | "true" | "yes" | "on" | "enable"), _) => Ok(json!(true)),
        (Some("0" | "false" | "no" | "off" | "disable"), _) => Ok(json!(false)),
        (None, Value::Bool(_) | Value::Number(_)) => Ok(json!(truthy(Some(v)))),
        _ => invalid(&format!("invalid boolean value {}", plain(v)), path),
    }
}

fn plain(v: &Value) -> String {
    if v.is_string() { text(v) } else { py::repr(v) }
}

fn check(f: &Value, v: &Value, strict: bool, path: &str) -> Res<Value> {
    let kind = f["kind"].as_str().unwrap_or("");
    match kind {
        "string" | "name" => {
            if strict && !v.is_string() {
                return invalid("expected str", path);
            }
            if v.is_array() || v.is_object() || v.is_null() {
                return invalid("value should be a string", path);
            }
            let v = plain(v);
            if kind == "name" && v.chars().count() > 80 { invalid("length of value must be at most 80", path) } else { Ok(json!(v)) }
        }
        "bool" if strict && !v.is_boolean() => invalid("expected bool", path),
        "tri" if v == "auto" => Ok(v.clone()),
        "tri" if strict && !v.is_boolean() => invalid("not a valid value", path),
        "bool" | "tri" => to_bool(v, path),
        "enum" => {
            let values = f["values"].as_array().map_or(&[][..], Vec::as_slice);
            let names: Vec<String> = values.iter().map(py::repr).collect();
            if values.contains(v) { Ok(v.clone()) } else { invalid(&format!("value must be one of [{}]", names.join(", ")), path) }
        }
        "int" => {
            let number = v.as_bool().map(i64::from).or_else(|| py::int(v)).filter(|_| !strict || v.is_boolean() || v.is_i64());
            let Some(number) = number else { return invalid("expected int", path) };
            match (f["min"].as_i64(), f["max"].as_i64()) {
                (Some(min), _) if number < min => invalid(&format!("value must be at least {min}"), path),
                (_, Some(max)) if number > max => invalid(&format!("value must be at most {max}"), path),
                _ => Ok(json!(number)),
            }
        }
        "variants" => check_variants(v, path),
        _ => validate(&TABLE["options"], v, strict, path),
    }
}

fn check_variants(v: &Value, path: &str) -> Res<Value> {
    let Some(list) = v.as_array() else { return invalid("expected a list", path) };
    for (i, item) in list.iter().enumerate() {
        let Some(item) = item.as_object().filter(|o| o.values().all(Value::is_string)) else {
            return invalid("expected a dictionary of text", &format!("{path}[{i}]"));
        };
        if let Some(key) = item.keys().find(|k| TABLE["variant"]["properties"].get(k).is_none()) {
            return Err(Fail::bad(format!("extra keys not allowed @ data{path}[{i}]['{key}']")));
        }
        let required = TABLE["variant"]["required"].as_array().into_iter().flatten().map(text);
        if let Some(key) = required.into_iter().find(|k| !item.contains_key(k)) {
            return Err(Fail::bad(format!("required key not provided @ data{path}[{i}]['{key}']")));
        }
    }
    Ok(v.clone())
}

fn validate(fields: &Value, data: &Value, strict: bool, path: &str) -> Res<Value> {
    let Some(data) = data.as_object() else { return invalid("expected a dictionary", path) };
    if let Some(key) = data.keys().find(|k| fields.get(k).is_none()) {
        return Err(Fail::bad(format!("extra keys not allowed @ data{path}['{key}']")));
    }
    let mut out = json!({});
    for (key, f) in entries(fields) {
        if let Some(value) = data.get(key) {
            out[key] = check(f, value, strict, &format!("{path}['{key}']"))?;
        } else if is_required(f) {
            return Err(Fail::bad(format!("required key not provided @ data{path}['{key}']")));
        } else if let Some(default) = f.get("default") {
            out[key] = default.clone();
        }
    }
    Ok(out)
}

// -- operations --
fn duration(seconds: f64) -> String {
    let minutes = seconds as i64 / 60;
    if minutes >= 60 { format!("{} h {:02} min", minutes / 60, minutes % 60) } else { format!("{minutes} min") }
}

fn summary(job: &Value) -> Value {
    if !job.is_object() {
        return job.clone();
    }
    let keys = [
        "id",
        "kind",
        "name",
        "file",
        "state",
        "target",
        "printer",
        "model",
        "owner_name",
        "grams",
        "print_seconds",
        "cost",
        "error",
        "options",
        "created_at",
        "started_at",
        "finished_at",
        "auto_start",
        "auto_wait",
        "auto_hold",
        "auto_recheck_at",
        "plate_check",
        "expected_start",
    ];
    let mut out: Map<String, Value> = keys.iter().filter_map(|k| Some((k.to_string(), job.get(k)?.clone()))).collect();
    if let Some(seconds) = job["print_seconds"].as_f64().filter(|s| *s != 0.0) {
        out.insert("print_time".into(), json!(duration(seconds)));
    }
    out.into()
}

/// One call of one person. It asks the app's own routes as that person, so the same rules apply as in the web UI.
struct Ops<'a> {
    app: &'static App,
    ask: &'a Ask<'a>,
}

impl Ops<'_> {
    fn call(&self, method: &str, path: &str, body: Option<&Value>, timeout: f64) -> Res<Vec<u8>> {
        let mut headers = vec![(SECRET, self.app.secret.as_str()), ("Content-Type", JSON)];
        if self.ask.act_as {
            headers.push((ACT_AS, &self.ask.c.user_id));
        }
        let url = format!("http://127.0.0.1:{}{path}", self.app.set.port);
        let data = body.map(|b| b.to_string());
        let answer = client::call(method, &url, &headers, data.as_deref().map(str::as_bytes), timeout)
            .map_err(|e| Fail::new(502, format!("the app is not reachable: {}", e.message)))?;
        if answer.status < 300 {
            return Ok(answer.body);
        }
        let named = serde_json::from_slice::<Value>(&answer.body).ok().and_then(|d| d["error"].as_str().map(String::from));
        let raw = || String::from_utf8_lossy(&answer.body).chars().take(300).collect();
        Err(Fail::new(answer.status, named.unwrap_or_else(raw)))
    }

    fn get(&self, path: &str) -> Res<Value> {
        parsed(&self.call("GET", path, None, TIMEOUT)?)
    }

    fn post(&self, path: &str, body: &Value, timeout: f64) -> Res<Value> {
        parsed(&self.call("POST", path, Some(body), timeout)?)
    }

    fn printers(&self) -> Res<Vec<Value>> {
        Ok(self.get("/api/printers")?.as_array().cloned().unwrap_or_default())
    }

    /// Serial from a serial or a printer name; unknown text goes on as a serial.
    fn serial(&self, printer: &Value) -> Res<String> {
        let printer = str_or(printer, "").trim().to_string();
        let named = |p: &&Value| p["serial"] == printer.as_str() || str_or(&p["name"], "").to_lowercase() == printer.to_lowercase();
        Ok(self.printers()?.iter().find(named).map_or(printer, |p| text(&p["serial"])))
    }

    fn get_printers(&self, f: &Value) -> Res<Value> {
        let mut printers = self.printers()?;
        if truthy(f.get("printer")) {
            let wanted = self.serial(&f["printer"])?;
            printers.retain(|p| p["serial"] == wanted.as_str());
            if printers.is_empty() {
                return Err(Fail::bad(format!("No printer {} visible to you", text(&f["printer"]))));
            }
        }
        Ok(json!({"printers": printers}))
    }

    fn get_queue(&self, f: &Value) -> Res<Value> {
        let snapshot = self.get("/api/queue")?;
        let (mut waiting, mut running, mut approvals) = (Map::new(), Vec::new(), Vec::new());
        for job in snapshot["jobs"].as_array().into_iter().flatten() {
            let state = job["state"].as_str().unwrap_or("");
            if ["sending", "starting", "printing"].contains(&state) {
                running.push(summary(job));
            } else if ["queued", "pending_approval"].contains(&state) {
                let rows = waiting.entry(str_or(&job["target"], "any")).or_insert_with(|| json!([])).as_array_mut().expect("a list");
                let mut row = summary(job);
                row["position"] = json!(rows.len()); // 0-based, as reorder_job takes it
                rows.push(row.clone());
                if state == "pending_approval" {
                    approvals.push(row);
                }
            }
        }
        let limit = f["history_limit"].as_u64().unwrap_or(0) as usize;
        let history: Vec<Value> = snapshot["history"].as_array().into_iter().flatten().take(limit).map(summary).collect();
        let printers = snapshot.get("printers").cloned().unwrap_or(json!([]));
        Ok(json!({"waiting": waiting, "pending_approvals": approvals, "running": running, "history": history, "printers": printers}))
    }

    fn add_to_queue(&self, f: &Value) -> Res<Value> {
        let any = f["target"] == "any";
        let target = if any { "any".into() } else { self.serial(&f["target"])? };
        let mut body = json!({"target": target, "options": py::first(f, &["options"], json!({}))});
        for key in ["name", "default", "source_model"] {
            if truthy(f.get(key)) {
                body[key] = f[key].clone();
            }
        }
        let files = if truthy(f.get("variants")) { "variants" } else { "file" };
        body[files] = f[files].clone();
        if truthy(f.get("review")) {
            body["review"] = json!(true);
        }
        if any {
            body["model"] = if truthy(f.get("model")) { f["model"].clone() } else { self.only_model()? };
        }
        Ok(json!({"job": self.post("/api/queue", &body, QUEUE_TIMEOUT)?}))
    }

    fn only_model(&self) -> Res<Value> {
        let printers = self.printers()?;
        let model = printers.first().map(|p| p["model"].clone());
        let same = model.filter(|m| printers.iter().all(|p| &p["model"] == m));
        same.ok_or_else(|| Fail::bad("target any needs model (the printer model, e.g. H2S) when printers differ"))
    }

    fn job_action(&self, action: &str, f: &Value, keys: &[&str]) -> Res<Value> {
        let mut body: Map<String, Value> = keys.iter().filter(|k| !f[**k].is_null()).map(|k| (k.to_string(), f[*k].clone())).collect();
        if action == "reorder" && truthy(f.get("printer")) {
            body.insert("scope".into(), json!(self.serial(&f["printer"])?));
        }
        if action == "move" && f["target"] != "any" {
            body.insert("target".into(), json!(self.serial(&f["target"])?));
        }
        let path = format!("/api/queue/{}/{action}", segment(&text(&f["job_id"])));
        Ok(json!({"job": summary(&self.post(&path, &body.into(), TIMEOUT)?)}))
    }

    fn get_review(&self, f: &Value) -> Res<Value> {
        let job = self.get(&format!("/api/queue/{}", segment(&text(&f["job_id"]))))?;
        Ok(json!({"job_id": job["id"], "name": job["name"], "state": job["state"], "error": job["error"], "file": job["file"],
                  "review": job["review"]}))
    }

    fn start(&self, f: &Value) -> Res<Value> {
        // Checked before any call, so a refused start never reaches the queue.
        if f["plate_clear"] != true || f["confirmed_by_person"] != true {
            return Err(Fail::bad(text(&TABLE["confirm"])));
        }
        let serial = segment(&self.serial(&f["printer"])?);
        let mut body = json!({"plate_clear": true, "confirmed": true});
        let mut route = "start-next";
        if truthy(f.get("job_id")) {
            body["job_id"] = f["job_id"].clone();
            route = "start";
        }
        Ok(json!({"job": summary(&self.post(&format!("/api/printers/{serial}/{route}"), &body, START_TIMEOUT)?)}))
    }

    fn camera_snapshot(&self, f: &Value) -> Res<Value> {
        let serial = self.serial(&f["printer"])?;
        let taken = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();
        let data = self.call("GET", &format!("/api/printers/{}/camera?mode=snapshot", segment(&serial)), None, 120.0)?;
        let (dir, name) = (self.app.media_dir(), format!("{serial}-{taken}.jpg"));
        std::fs::create_dir_all(&dir)?;
        std::fs::write(dir.join(&name), &data)?;
        keep_newest(&dir, &format!("{serial}-"), ".jpg", SNAPSHOT_KEEP);
        Ok(json!({"printer": serial, "path": dir.join(&name), "media_content_id": media_id(&name), "taken_at": taken,
                  "size_bytes": data.len()}))
    }

    /// Only an admin of the printer sends directly, as in the web UI; that includes force.
    fn print_file(&self, f: &Value) -> Res<Value> {
        let serial = text(&py::first(f, &["serial", "device_id"], json!("")));
        if self.ask.act_as && self.app.role(&self.ask.c, &serial) != Some(super::access::Role::Admin) {
            return Err(Fail::rule("only an admin of the printer can print directly; use the queue"));
        }
        self.app.sender.print_file(self.app, f).map_err(|e| e.fail)
    }

    fn run(&self, name: &str, f: &Value) -> Res<Value> {
        match name {
            "slice" | "get_slice" => {
                let c = &self.ask.c;
                if !self.app.is_admin_caller(c) {
                    return Err(Fail::rule("only Home Assistant admins can slice on the hub"));
                }
                if name == "slice" {
                    self.app.slices.start(self.app, c, f)
                } else {
                    self.app.slices.status(&c.user_id, &text(&f["slice_id"]))
                }
            }
            "print_file" => self.print_file(f),
            "get_printers" => self.get_printers(f),
            "get_queue" => self.get_queue(f),
            "add_to_queue" => self.add_to_queue(f),
            "cancel_job" => self.job_action("cancel", f, &[]),
            "skip_job" => self.job_action("skip", f, &[]),
            "retry_job" => self.job_action("retry", f, &[]),
            "set_auto_start" => self.job_action("auto-start", f, &["on"]),
            "approve_job" => self.job_action("approve", f, &["variant"]),
            "reject_job" => self.job_action("reject", f, &["note"]),
            "reorder_job" => self.job_action("reorder", f, &["position"]),
            "move_job" => self.job_action("move", f, &["target", "model"]),
            "get_review" => self.get_review(f),
            "start_next" | "start_job" => self.start(f),
            "camera_snapshot" => self.camera_snapshot(f),
            _ => Err(Fail::missing("no such action")),
        }
    }
}

fn parsed(body: &[u8]) -> Res<Value> {
    if body.is_empty() { Ok(Value::Null) } else { serde_json::from_slice(body).map_err(|e| Fail::new(502, e.to_string())) }
}

/// One path segment: `quote` keeps a slash.
fn segment(text: &str) -> String {
    quote(text).replace('/', "%2F")
}

/// Runs an action, or the action of a tool, and returns its answer.
pub fn run(ask: &Ask, name: &str, data: &Value, is_tool: bool) -> Res<Value> {
    let action = if is_tool {
        text(TABLE["tools"].get(name).map(|t| &t["action"]).ok_or_else(|| Fail::missing("no such tool"))?)
    } else {
        name.to_string()
    };
    let known = TABLE["actions"].get(&action).ok_or_else(|| Fail::missing("no such action"))?;
    let fields = validate(&known["fields"], data, is_tool, "")?;
    Ops { app: ask.app, ask }.run(&action, &fields)
}
