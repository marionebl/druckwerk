//! Lets the Python tests drive the Rust code: one JSON request per line on stdin, answers and callbacks on stdout.
//! Debug builds only.
use super::access::{Access, Caller, Grants};
use super::fail::{Fail, Res};
use super::ha::Ha;
use super::plate_plan::{Measured, PlatePlan, Rules};
use super::queue::{Host, NewJob, Owner, Queue, SendFail, Start};
use super::registry::Registry;
use crate::py;
use crate::sync::{Event, Locked};
use base64::prelude::*;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::Path;
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, LazyLock, Mutex};

static WAITING: LazyLock<Mutex<HashMap<u64, Sender<Value>>>> = LazyLock::new(Mutex::default);

fn put(line: &Value) {
    let mut out = std::io::stdout().lock();
    _ = out.write_all(&[py::dumps(line), b"\n".to_vec()].concat());
    _ = out.flush();
}

/// Call a Python function of one object and wait for its result.
#[derive(Clone)]
struct Link(u64);

impl Link {
    fn ask(&self, name: &str, args: Value) -> Result<Value, Value> {
        static NEXT: Mutex<u64> = Mutex::new(0);
        let id = {
            let mut next = NEXT.get();
            *next += 1;
            *next
        };
        let (tx, rx) = channel();
        WAITING.get().insert(id, tx);
        put(&json!({"callback": id, "object": self.0, "name": name, "args": args}));
        let mut answer = rx.recv().unwrap_or_default();
        if answer.get("error").is_some() { Err(answer) } else { Ok(answer["value"].take()) }
    }

    fn value(&self, name: &str, args: Value) -> Value {
        self.ask(name, args).unwrap_or(Value::Null)
    }

    fn act(&self, name: &str, args: Value) -> Result<(), String> {
        self.ask(name, args).map(|_| ()).map_err(|e| py::text(&e["error"]))
    }

    fn act_fail(&self, name: &str, args: Value) -> Res<Value> {
        self.ask(name, args).map_err(|e| Fail::new(e["status"].as_u64().unwrap_or(500) as u16, py::text(&e["error"])))
    }

    fn text(&self, name: &str, args: Value) -> Option<String> {
        Some(self.value(name, args)).filter(|v| !v.is_null()).map(|v| py::text(&v))
    }
}

impl Host for Link {
    fn clock(&self) -> f64 {
        self.value("clock", json!([])).as_f64().unwrap_or(0.0)
    }
    fn is_admin(&self, user_id: &str) -> bool {
        self.value("is_admin", json!([user_id])) == true
    }
    fn state(&self, entity: &str) -> Option<String> {
        self.text("get_state", json!([entity]))
    }
    fn start_state(&self, entity: &str) -> Option<String> {
        self.text("get_start_state", json!([entity]))
    }
    fn call_service(&self, domain: &str, service: &str, data: &Value) -> Result<(), String> {
        self.act("call_service", json!([domain, service, data]))
    }
    fn send_print(&self, data: Value) -> Result<(), SendFail> {
        let fail = |e: Value| SendFail { text: py::text(&e["error"]), unsure: e["unsure"] == true };
        self.ask("send_print", json!([data])).map(|_| ()).map_err(fail)
    }
    fn stop_print(&self, serial: &str) -> Result<(), String> {
        self.act("stop_print", json!([serial]))
    }
    fn set_speed(&self, serial: &str, level: &str) -> Result<(), String> {
        self.act("set_speed", json!([serial, level]))
    }
    fn trays(&self, serial: &str) -> Vec<Value> {
        self.value("get_trays", json!([serial])).as_array().cloned().unwrap_or_default()
    }
    fn nozzle(&self, serial: &str) -> Option<String> {
        self.text("get_nozzle", json!([serial]))
    }
    fn bed(&self, job: &Value) -> Option<String> {
        self.text("get_bed", json!([job]))
    }
    fn requests(&self, job_id: &str, _waiting: &HashSet<String>, fresh: bool) -> Vec<Value> {
        self.value("get_requests", json!([job_id, fresh])).as_array().cloned().unwrap_or_default()
    }
    fn job_allowed(&self, job: &Value, serial: &str) -> bool {
        self.value("job_allowed", json!([job, serial])) == true
    }
    fn dry_start(&self, serial: &str, dry: &Value) -> Res<()> {
        self.act_fail("dry_start", json!([serial, dry])).map(|_| ())
    }
    fn dry_stop(&self, serial: &str, ams_id: &Value) -> Result<(), String> {
        self.act("dry_stop", json!([serial, ams_id]))
    }
    fn dry_state(&self, serial: &str, ams_id: &Value) -> Option<Value> {
        Some(self.value("dry_state", json!([serial, ams_id]))).filter(|v| !v.is_null())
    }
    fn drop_job(&self, job: &Value) {
        self.value("on_drop", json!([job]));
    }
    fn drop_file(&self, name: &str) {
        self.value("on_drop_file", json!([name]));
    }
    fn adopt(&self, job: &mut Value) -> Res<()> {
        *job = self.act_fail("on_adopt", json!([job]))?;
        Ok(())
    }
    fn has_file(&self, job: &Value) -> bool {
        self.value("has_file", json!([job])) == true
    }
    fn busy_until(&self, serial: &str) -> Option<f64> {
        self.value("busy_until", json!([serial])).as_f64()
    }
    fn detect_plate(&self, serial: &str) -> Option<Result<Value, String>> {
        match self.ask("detect_plate", json!([serial])) {
            Ok(Value::Null) => None,
            Ok(check) => Some(Ok(check)),
            Err(e) => Some(Err(py::text(&e["error"]))),
        }
    }
}

#[derive(Default)]
struct Objects {
    registries: HashMap<u64, Arc<Registry>>,
    planners: HashMap<u64, Arc<PlatePlan>>,
    queues: HashMap<u64, Arc<Queue>>,
    accesses: HashMap<u64, Arc<Access>>,
    stops: HashMap<u64, Arc<Event>>,
}

static OBJECTS: LazyLock<Mutex<Objects>> = LazyLock::new(Mutex::default);

fn done(result: Res<()>) -> Res<Value> {
    result.map(|()| Value::Null)
}

fn run(object: u64, name: &str, a: &Value) -> Res<Value> {
    let s = |i: usize| a[i].as_str().unwrap_or("");
    let host = Link(object);
    let registry = |id: &Value| OBJECTS.get().registries[&id.as_u64().unwrap_or(0)].clone();
    let queue = || OBJECTS.get().queues[&object].clone();
    let planner = || OBJECTS.get().planners[&object].clone();
    Ok(match name {
        "Registry" => {
            let made = Arc::new(Registry::new(Path::new(s(0)))?);
            OBJECTS.get().registries.insert(object, made);
            Value::Null
        }
        "registry.put" => registry(&json!(object)).put(s(0), &a[1])?,
        "registry.get" => json!(registry(&json!(object)).find(s(0))),
        "registry.all" => json!(registry(&json!(object)).all()),
        "registry.set_plate" => done(registry(&json!(object)).set_plate(s(0), &a[1], a[2] != false))?,
        "registry.set_owner" => done(registry(&json!(object)).set_owner(s(0), s(1)))?,
        "registry.remove" => done(registry(&json!(object)).remove(s(0)))?,
        "registry.mark_removed" => done(registry(&json!(object)).mark_removed(s(0)))?,
        "registry.is_removed" => json!(registry(&json!(object)).is_removed(s(0))),
        "PlatePlan" => {
            let (clock, keep, beside) = (host.clone(), host.clone(), host.clone());
            let rules = Rules {
                clock: Box::new(move || clock.clock()),
                keep: Box::new(move |path| keep.value("keep", json!([path])) == true),
                beside: Box::new(move |serial| beside.value("beside", json!([serial])) == true),
            };
            let made = Arc::new(PlatePlan::new(Path::new(s(0)), Path::new(s(1)), rules)?);
            OBJECTS.get().planners.insert(object, made);
            Value::Null
        }
        "plan.plate" => planner().plate(s(0)),
        "plan.set_state" => planner().set_state(s(0), s(1), s(2), a[3].as_array().cloned().unwrap_or_default())?,
        "plan.layout_of" => shown(planner().layout_of(s(0))),
        "plan.start_plan" => planner().start_plan(s(0), &a[1], a[2].as_array().map_or(&[], Vec::as_slice))?,
        "plan.preview" => planner().preview(s(0), &a[1], a[2].as_array().map_or(&[], Vec::as_slice)),
        "plan.shifted_file" => json!(planner().shifted_file(&a[0])?),
        "plan.finished" => done(planner().finished(&a[0], s(1)))?,
        "plan.sweep" => {
            let ids: Vec<String> = a[0].as_array().into_iter().flatten().map(py::text).collect();
            planner().sweep(&ids);
            Value::Null
        }
        "plan.waiting_for_layout" => json!(planner().waits_for_layout(s(0), &a[1])),
        "Queue" => {
            let planner = a[3].as_u64().map(|id| OBJECTS.get().planners[&id].clone());
            let made = Queue::new(registry(&a[0]), planner, Path::new(s(1)), a[2].as_f64().unwrap_or(600.0), &host)?;
            OBJECTS.get().queues.insert(object, Arc::new(made));
            Value::Null
        }
        "jobs" => json!(queue().jobs()),
        "history" => json!(queue().history()),
        "set_lists" => {
            let queue = queue();
            let mut state = queue.lock();
            state.jobs = a[0].as_array().cloned().unwrap_or_default();
            state.history = a[1].as_array().cloned().unwrap_or_default();
            Value::Null
        }
        "save" => {
            let queue = queue();
            let mut state = queue.lock();
            done(queue.save(&mut state, &host))?
        }
        "_finish" => queue().test_finish(&host, s(0), s(1), a[2].as_str())?,
        "add" => {
            let owner = Owner { user_id: a[1].as_str().map(String::from), name: s(2).into(), pending: a[3] == true };
            queue().add(&host, new_job(&a[0]), owner)?
        }
        "add_dry" => {
            let owner = Owner { user_id: a[3].as_str().map(String::from), name: s(4).into(), pending: a[5] == true };
            queue().add_dry(&host, s(0), &a[1], &a[2], owner)?
        }
        "reorder" => queue().reorder(&host, s(0), a[1].as_i64().unwrap_or(0), a[2].as_str(), a[3].as_str())?,
        "move" => queue().move_to(&host, s(0), &a[1], &a[2])?,
        "edit" => queue().edit(&host, s(0), &a[1], &a[2])?,
        "set_auto_start" => queue().set_auto_start(&host, s(0), &a[1])?,
        "hold_auto_start" => queue().hold_auto_start(&host, s(0), s(1), Some(a[2].clone()).filter(|c| !c.is_null()), a[3].as_f64())?,
        "cancel" => queue().cancel(&host, s(0), a[1] == true)?,
        "retry" => queue().retry(&host, s(0))?,
        "approve" => queue().approve(&host, s(0), a[1].as_str(), s(2))?,
        "reject" => queue().reject(&host, s(0), &a[1], s(2))?,
        "add_comment" => queue().add_comment(&host, s(0), &a[1], s(2), s(3))?,
        "delete_comment" => queue().delete_comment(&host, s(0), s(1))?,
        "skip" => queue().skip(&host, s(0))?,
        "find_any" => queue().find_any(s(0))?,
        "blocked" => json!(queue().blocked_now(&host, &a[0], a[1] == true)),
        "next_for" => json!(queue().next_for(&host, s(0), a[1] == true)),
        "_busy" => json!(queue().busy(s(0))),
        "start" => queue().start(&host, s(0), &how(a))?,
        "stop_dry" => queue().stop_dry(&host, s(0))?,
        "observe" => {
            queue().observe(s(0), s(1));
            Value::Null
        }
        "tick" => json!(queue().tick(&host, s(0))?),
        "expected_starts" => json!(queue().expected_starts(&host)),
        "snapshot" => queue().snapshot(&host),
        "Access" => {
            let registry = registry(&a[0]);
            let made = Access { grants: Grants::new(registry.clone(), Path::new(s(1)))?, registry };
            OBJECTS.get().accesses.insert(object, Arc::new(made));
            Value::Null
        }
        "plan.stop_measuring" => {
            planner().test_stop_measuring();
            Value::Null
        }
        _ if OBJECTS.get().accesses.contains_key(&object) => return access(object, name, a),
        _ => return plain(object, name, a),
    })
}

pub fn shown(found: Measured) -> Value {
    match found {
        Measured::Ready(layout) => json!(["ready", layout.to_json()]),
        Measured::Measuring => json!(["measuring", null]),
        Measured::Failed => json!(["failed", null]),
    }
}

fn bytes(data: &[u8]) -> Value {
    json!(BASE64_STANDARD.encode(data))
}

/// What needs no object of an earlier call.
fn plain(object: u64, name: &str, a: &Value) -> Res<Value> {
    use super::{
        filament, files, gcode_guard, headless, history, inbox, peers, plate_layout, preview, printer_state, prints, slice_settings,
    };
    let s = |i: usize| a[i].as_str().unwrap_or("");
    let path = |i: usize| Path::new(a[i].as_str().unwrap_or(""));
    let n = |i: usize| a[i].as_f64().unwrap_or(0.0);
    let list = |i: usize| a[i].as_array().map(Vec::as_slice).unwrap_or_default();
    let numbers = |i: usize| a[i].as_array().into_iter().flatten().filter_map(Value::as_f64).collect::<Vec<_>>();
    let parts = |i: usize| a[i].as_array().into_iter().flatten().map(plate_layout::Part::read).collect::<Vec<_>>();
    let layout = || plate_layout::Layout::read(&a[0]).ok_or_else(|| Fail::bad("not a layout"));
    let points = |i: usize| plate_layout::points(&a[i]);
    let ha = || Ha::new(s(0), s(1), s(2));
    Ok(match name {
        "files.member" => json!(files::member(&mut files::open(path(0))?, s(1), a[2].as_u64().unwrap_or(0))?.map(|d| bytes(&d))),
        "filament.slice_usage" => filament::slice_usage(path(0))?,
        "filament.job_cost" => json!(filament::job_cost(&numbers(0), &numbers(1), n(2), s(3), n(4))),
        "guard.check" => json!(gcode_guard::check(path(0), s(1), a[2] != false)),
        "guard.nozzle" => json!(gcode_guard::file_nozzle(path(0))),
        "preview.plate_png" => json!(preview::plate_png(path(0)).map(|d| bytes(&d))),
        "progress.steps" => json!(super::progress::steps(a[0] == true, &a[1], &a[2])),
        "printer_state.view" => json!(printer_state::view(&a[0], n(1))),
        "printer_state.installed_nozzle" => printer_state::installed_nozzle(&a[0]),
        "slice_settings.read" => json!(slice_settings::read(path(0))),
        "history.attribute" => json!(history::attribute(list(0), list(1))),
        "headless.plate" => json!(headless::plate(path(0), &a[1])?),
        "manifest" => super::actions::MANIFEST.clone(),
        "peers.new_secret" => json!(peers::new_secret()),
        "peers.encode_code" => json!(peers::encode_code(s(0), s(1), s(2), s(3))),
        "peers.decode_code" => peers::decode_code(&a[0])?,
        "peers.plate_message" => json!(peers::plate_message(s(0), s(1), s(2), s(3), s(4), s(5))?),
        "peers.request_message" => json!(peers::request_message(s(0), s(1), s(2), s(3), &a[4], a[5].as_i64().unwrap_or(0))?),
        "peers.sign" => json!(peers::sign(s(0), s(1))),
        "peers.verify" => json!(peers::verify(s(0), s(1), s(2))),
        "inbox.options" => {
            let found = inbox::options(path(0));
            json!({"repo": found.repo, "token": found.token})
        }
        "fetch_image" => {
            _ = prints::fetch_image(s(0))?;
            Value::Null
        }
        "fetch_file" => done(prints::fetch_file(s(0), path(1)))?,
        "layout.parse" => plate_layout::parse(s(0)).to_json(),
        "layout.conflicts" => json!(layout()?.conflicts((n(1), n(2)), &parts(3))),
        "layout.keepable" => json!(layout()?.keepable((n(1), n(2)))),
        "layout.place" => json!(layout()?.place(&parts(1), a[2] != false)),
        "layout.rewrite" => json!(plate_layout::rewrite(s(0), (n(1), n(2)), &parts(3)).map_err(Fail::bad)?),
        "layout.verify" => json!(plate_layout::verify(s(0), &parts(1), n(2))),
        "layout.rewrite_3mf" => done(plate_layout::rewrite_3mf(path(0), path(1), (n(2), n(3)), &parts(4)))?,
        "layout.sections" => json!(plate_layout::sections(&s(0).split('\n').collect::<Vec<_>>())),
        "layout.hull" => json!(plate_layout::hull(&points(0))),
        "layout.poly_poly" => json!(plate_layout::poly_poly(&points(0), &points(1))),
        "layout.point_poly" => json!(plate_layout::point_poly((n(0), n(1)), &points(2))),
        "layout.segment_poly" => json!(plate_layout::segment_poly((n(0), n(1)), (n(2), n(3)), &points(4))),
        "ha.command" => ha().command(s(3), a[4].clone())?,
        "ha.states" => json!(*ha().states()?),
        "ha.fire_event" => done(ha().fire_event(s(3), &a[4]))?,
        "ha.watch_events" | "ha.watch_states" => {
            let (link, stop) = (Link(object), Arc::new(Event::default()));
            OBJECTS.get().stops.insert(object, stop.clone());
            let tell = |args: Value| _ = link.ask("heard", args).expect("the callback of the test failed");
            if name == "ha.watch_states" {
                ha().watch_states(&stop, &|id, state| tell(json!([id, state])));
            } else {
                ha().watch_events(s(3), &stop, n(4), &|data, user| tell(json!([data, user])));
            }
            Value::Null
        }
        "ha.stop" => {
            OBJECTS.get().stops[&object].set();
            Value::Null
        }
        other => return Err(Fail::new(500, format!("unknown call {other}"))),
    })
}

fn new_job(f: &Value) -> NewJob {
    NewJob {
        file: f["file"].clone(),
        source: f["source"].clone(),
        target: f["target"].clone(),
        model: f["model"].clone(),
        filaments: f["filaments"].clone(),
        options: f["options"].clone(),
        name: f["name"].clone(),
        review: f["review"].clone(),
        source_model: f["source_model"].clone(),
    }
}

fn how(a: &Value) -> Start<'_> {
    Start { plate_clear: a[1] == true, job_id: a[2].as_str(), confirmed: a[3] == true, plate: a[4].clone(), looked: a[5] == false }
}

/// `a` is [access arguments]; a bound call adds [queue, caller] in front.
fn access(object: u64, name: &str, a: &Value) -> Res<Value> {
    let access = OBJECTS.get().accesses[&object].clone();
    let host = Link(object);
    let s = |i: usize| a[i].as_str().unwrap_or("");
    let caller =
        |v: &Value| Caller::new(v[0].as_str().unwrap_or(""), v[1].as_str().unwrap_or(""), v[2].as_str().unwrap_or(""), v[3] == true);
    let Some(name) = name.strip_prefix("bound.") else {
        return Ok(match name {
            "grants.add" => access.grants.add(&a[0])?,
            "grants.all" => json!(access.grants.all()),
            "grants.remove" => done(access.grants.remove(s(0)))?,
            "grants.is_active" => json!(access.grants.is_active(&host, &a[0])),
            "grants.migrate_owners" => done(access.grants.migrate_owners())?,
            "is_global_admin" => json!(access.is_global_admin(&host, &caller(&a[0]))),
            "role" => json!(access.role(&host, &caller(&a[0]), s(1)).map(|r| r.name())),
            "serials_of" => json!(access.serials_of(&a[0])),
            "job_allowed" => json!(access.job_allowed(&host, &a[0], s(1))),
            other => return Err(Fail::new(500, format!("unknown call {other}"))),
        });
    };
    let queue = OBJECTS.get().queues[&a[0].as_u64().unwrap_or(0)].clone();
    let (host, caller, a) = (Link(a[0].as_u64().unwrap_or(0)), caller(&a[1]), &a[2]);
    let s = |i: usize| a[i].as_str().unwrap_or("");
    let bound = access.bind(&queue, &host, &caller);
    match name {
        "add" => bound.add(new_job(&a[0])),
        "add_dry" => bound.add_dry(&a[0], &a[1], &a[2]),
        "reorder" => bound.reorder(s(0), a[1].as_i64().unwrap_or(0), a[2].as_str()),
        "move" => bound.move_to(s(0), &a[1], &a[2]),
        "edit" => bound.edit(s(0), &a[1], &a[2]),
        "cancel" => bound.cancel(s(0), a[1] == true),
        "retry" => bound.retry(s(0)),
        "approve" => bound.approve(s(0), a[1].as_str()),
        "reject" => bound.reject(s(0), &a[1]),
        "get_job" => bound.get_job(s(0)),
        "add_comment" => bound.add_comment(s(0), &a[1]),
        "delete_comment" => bound.delete_comment(s(0), s(1)),
        "skip" => bound.skip(s(0)),
        "start" => bound.start(s(0), &how(a)),
        "set_auto_start" => bound.set_auto_start(s(0), &a[1]),
        "stop_dry" => bound.stop_dry(s(0)),
        "snapshot" => Ok(bound.snapshot()),
        "grants_list" => bound.grants().map(|g| json!(g)),
        "grants_add" => bound.add_grant(&a[0]),
        "grants_remove" => bound.remove_grant(s(0)),
        other => Err(Fail::new(500, format!("unknown call {other}"))),
    }
}

pub fn main() {
    for line in std::io::stdin().lines().map_while(Result::ok) {
        let Ok(q) = serde_json::from_str::<Value>(&line) else { continue };
        if let Some(id) = q["callback"].as_u64() {
            if let Some(tx) = WAITING.get().remove(&id) {
                _ = tx.send(q);
            }
            continue;
        }
        std::thread::spawn(move || {
            let object = q["object"].as_u64().unwrap_or(0);
            let work = std::panic::AssertUnwindSafe(|| run(object, q["name"].as_str().unwrap_or(""), &q["args"]));
            let result = std::panic::catch_unwind(work).unwrap_or_else(|_| Err(Fail::new(500, "panic")));
            put(&match result {
                Ok(value) => json!({"answer": q["id"], "value": value}),
                Err(e) => json!({"answer": q["id"], "status": e.status, "error": e.text}),
            });
        });
    }
}
