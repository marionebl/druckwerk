//! Print history: the printer cloud's task list is the truth; Druckwerk's own jobs only say who started a task.
use crate::py::{self, str_or};
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};

// A task belongs to a job when both ran on the same printer, a name of the job equals a name of the task, and the task
// started 60 s before to 15 min after the job. The closest start wins, so two prints of one file go to the right people.
const EARLY: f64 = 60.0;
const LATE: f64 = 900.0;
const JOB_STATES: [&str; 6] = ["sending", "starting", "printing", "done", "failed", "cancelled"];
pub const FINAL: [&str; 3] = ["done", "failed", "cancelled"];
const JOB_FIELDS: [&str; 24] = [
    "id",
    "name",
    "state",
    "error",
    "file",
    "source",
    "source_model",
    "target",
    "model",
    "filaments",
    "options",
    "spools_used",
    "grams",
    "filament_grams",
    "print_seconds",
    "cost",
    "plate_png",
    "slice_job",
    "slice",
    "owner_user_id",
    "owner_name",
    "created_at",
    "started_at",
    "finished_at",
];

fn key(name: &Value) -> String {
    let name = str_or(name, "").to_lowercase();
    let name = name.trim();
    let stem = [".gcode.3mf", ".3mf", ".gcode"].iter().find_map(|s| name.strip_suffix(s)).unwrap_or(name);
    stem.chars().filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit()).collect()
}

/// The names without extension, case and punctuation; empty ones left out.
pub fn names(values: &[&Value]) -> HashSet<String> {
    values.iter().map(|v| key(v)).filter(|k| !k.is_empty()).collect()
}

/// `{task id: job}` for the tasks that a job explains. Each task and each job is used once.
pub fn attribute(tasks: &[Value], jobs: &[Value]) -> HashMap<String, Value> {
    let mut pairs = Vec::new();
    for t in tasks {
        let Some(started) = t["started_at"].as_f64() else { continue };
        let task_names = names(&[&t["title"], &t["design_title"]]);
        for j in jobs {
            let delta = started - j["started_at"].as_f64().unwrap_or(f64::NAN);
            if j["printer"] == t["serial"]
                && (-EARLY..=LATE).contains(&delta)
                && !task_names.is_disjoint(&names(&[&j["file"], &j["source"]]))
            {
                pairs.push((delta.abs(), py::text(&t["id"]), j));
            }
        }
    }
    pairs.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let (mut out, mut used) = (HashMap::new(), HashSet::new());
    for (_, id, job) in pairs {
        if !out.contains_key(&id) && used.insert(&job["id"]) {
            out.insert(id, job.clone());
        }
    }
    out
}

/// True for a job that reached a printer, running or finished.
pub fn reached_printer(job: &Value) -> bool {
    py::truthy(job.get("printer")) && py::truthy(job.get("started_at")) && job["state"].as_str().is_some_and(|s| JOB_STATES.contains(&s))
}

/// What the detail view may show of a job; absent fields stay absent.
fn job_view(job: &Value) -> Value {
    JOB_FIELDS.iter().filter(|k| !job[**k].is_null()).map(|k| (k.to_string(), job[*k].clone())).collect::<Map<_, _>>().into()
}

fn or_null(value: &Value) -> Value {
    if py::truthy(Some(value)) { value.clone() } else { Value::Null }
}

pub fn item(task: &Value, job: Option<&Value>, printer: &Value) -> Value {
    let mut out = task.clone();
    let of = |key: &str| job.map_or(Value::Null, |j| j[key].clone());
    out["printer_name"] = py::first(printer, &["name"], task["serial"].clone());
    out["job_id"] = of("id");
    out["user_id"] = of("owner_user_id");
    out["user_name"] = or_null(&of("owner_name"));
    out["cost"] = of("cost");
    out["source"] = json!(if job.is_some() { "druckwerk" } else { "cloud" });
    out["job"] = job.map_or(Value::Null, job_view);
    out["when"] = py::first(task, &["started_at"], task["ended_at"].clone());
    out
}

/// A finished job that no cloud task explains (never sent, cancelled, or the cloud has no record).
pub fn job_item(job: &Value, printer: Option<&Value>) -> Value {
    let any = job["target"] == "any";
    let serial = py::first(job, &["printer"], if any { json!("") } else { job["target"].clone() });
    let fallback = if any && py::truthy(job.get("model")) { json!(format!("Any {}", py::text(&job["model"]))) } else { serial.clone() };
    let name = printer.map_or(fallback.clone(), |p| py::first(p, &["name"], fallback));
    let status = match job["state"].as_str() {
        Some("done") => "finished",
        Some("failed") => "failed",
        _ => "cancelled",
    };
    json!({
        "id": format!("job-{}", py::text(&job["id"])), "serial": serial, "title": py::first(job, &["name"], job["file"].clone()),
        "status": status, "started_at": job["started_at"], "ended_at": job["finished_at"], "seconds": job["print_seconds"],
        "grams": job["grams"], "cover_url": null, "printer_name": or_null(&name), "job_id": job["id"],
        "user_id": job["owner_user_id"], "user_name": or_null(&job["owner_name"]), "cost": job["cost"],
        "source": "job", "error": job["error"], "job": job_view(job),
        "when": py::first(job, &["started_at", "finished_at"], job["created_at"].clone()),
    })
}
