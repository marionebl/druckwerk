//! Debug builds only: lets the HTTP tests reach what has no route. A release build does not contain it.
use super::app::App;
use super::fail::{Fail, Res};
use super::web::ok;
use crate::http::{Conn, Reply};
use crate::py::text;
use serde_json::{Value, json};
use std::path::Path;

pub fn run(app: &'static App, h: &mut Conn, name: &str) -> Res<Reply> {
    let length = h.content_length().map_err(Fail::bad)?;
    let a: Value = serde_json::from_slice(&h.body(length)?).unwrap_or_default();
    let (s0, s1) = (text(&a[0]), text(&a[1]));
    ok(match name {
        "secret" => json!(app.secret),
        "jobs" => json!(app.queue().jobs()),
        "history" => json!(app.queue().history()),
        "set_jobs" => {
            let mut state = app.queue().lock();
            if let Some(jobs) = a[0].as_array() {
                state.jobs = jobs.clone();
            }
            if let Some(history) = a[1].as_array() {
                state.history = history.clone();
            }
            Value::Null
        }
        "save_queue" => {
            app.queue().save(&mut app.queue().lock(), app)?;
            Value::Null
        }
        "finish" => app.queue().test_finish(app, &s0, &s1, a[2].as_str())?,
        "tick_all" => {
            app.tick_all();
            Value::Null
        }
        "sync" => {
            app.sync()?;
            Value::Null
        }
        "forget_cache" => {
            app.forget_cache(a[0].as_str().unwrap_or(""));
            Value::Null
        }
        "flush" => {
            app.notifier.flush(app);
            Value::Null
        }
        "on_action" => {
            app.notifier.on_action(app, &a[0], a[1].as_str());
            Value::Null
        }
        "forget_states" => {
            app.ha.forget_states();
            Value::Null
        }
        "wait_idle" => {
            // The threads of a send, a pause, an auto start and a frame; each is counted in `BACKGROUND`.
            for _ in 0..1000 {
                if super::store::BACKGROUND.load(std::sync::atomic::Ordering::SeqCst) == 0 {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Value::Null
        }
        "printers" => json!(app.registry.all()),
        "registry_set" => {
            app.registry.test_set(&s0, a[1].clone());
            Value::Null
        }
        "registry_put" => app.registry.put(&s0, &a[1])?,
        "registry_get" => json!(app.registry.find(&s0)),
        "registry_remove" => {
            app.registry.remove(&s0)?;
            Value::Null
        }
        "registry_mark_removed" => {
            app.registry.mark_removed(&s0)?;
            Value::Null
        }
        "registry_is_removed" => json!(app.registry.is_removed(&s0)),
        "set_plate" => {
            app.registry.set_plate(&s0, &a[1], a[2] == true)?;
            Value::Null
        }
        "set_owner" => {
            app.registry.set_owner(&s0, &s1)?;
            Value::Null
        }
        "plate" => app.plates.plate(&s0),
        "set_plate_state" => app.plates.set_state(&s0, &s1, &text(&a[2]), a[3].as_array().cloned().unwrap_or_default())?,
        "grants" => json!(app.access.grants.all()),
        "grant_add" => app.access.grants.add(&a[0])?,
        "grant_remove" => {
            app.access.grants.remove(&s0)?;
            Value::Null
        }
        "prices_set" => {
            app.prices.set(&a[0], a[1].clone())?;
            Value::Null
        }
        "price" => app.prices.of(&a[0]),
        "peers" => json!(app.peers.all()),
        "layout_of" => super::testlink::shown(app.plates.layout_of(&s0)),
        "stop_measuring" => {
            app.plates.test_stop_measuring();
            Value::Null
        }
        "recipients" => app.notifier.test_recipients(),
        "pushed" => {
            app.notifier.test_pushed(&s0, &s1);
            Value::Null
        }
        "loads" => json!(app.loads.all()),
        "load_add" => json!(app.loads.add(a[0].clone())?.0),
        "nozzle_requests" => json!(app.nozzle_requests.all()),
        "cloud_file" => json!(app.cloud_file(&a[0])?),
        "drop_job_files" => {
            super::queue::Host::drop_job(app, &a[0]);
            Value::Null
        }
        "slicer_printers" => json!(super::jobs::slicer_printers(app)?),
        "user" => json!(app.user(&s0)),
        "is_global_admin" => json!(app.is_admin_caller(&super::access::Caller::new(&s0, &s0, &s0, false))),
        "peer_add" => app.peers.add(&a[0])?,
        "status" => app.status(&s0, a[1].as_f64().unwrap_or(super::app::STATUS_STALE_MAX)).map_or(Value::Null, |v| (*v).clone()),
        "installed_nozzle" => app.installed_nozzle(&s0),
        "watches" => json!(app.watchdog.test_watches()),
        "watch" => {
            app.watchdog.started(&s0, &s1);
            Value::Null
        }
        "watch_tick" => {
            app.watchdog.tick(app);
            Value::Null
        }
        "sender_result" => app.sender.result(&s0),
        "sender_set" => {
            app.sender.test_set(&s0, Some(a[1].clone()).filter(|r| !r.is_null()), a[2].as_str().map(String::from));
            Value::Null
        }
        "slice_job" => json!(app.slicer.job(&s0)),
        "slice_save" => {
            app.slicer.save(&a[0])?;
            Value::Null
        }
        "slice_forget" => {
            app.slicer.forget(&s0);
            Value::Null
        }
        "settle" => json!(app.settle(&a[0])?),
        "slice_facts" => app.slice_facts(Path::new(&s0), &s1)?,
        "plate_check" => super::autostart::plate_check(app, &s0, &[], &[]),
        "apply_plate" => json!(super::autostart::apply_plate(app, &s0, &a[1])),
        "autostart_idle" => json!(app.autostart.is_idle()),
        "attempt" => {
            app.autostart.attempt(app, &s0, &s1)?;
            Value::Null
        }
        "auto_register" => {
            app.try_auto_register(0.0, Some(&a[0]).filter(|l| l.is_array()));
            Value::Null
        }
        "on_state" => {
            app.on_state(&s0, &s1);
            Value::Null
        }
        "cloud_online" => json!(app.cloud_online(&s0)),
        "inbox_poll" => json!(app.inbox.poll(app)),
        "remotes_poll" => {
            app.remotes.poll();
            Value::Null
        }
        "discovery" => app.discovery()?,
        "clock" => {
            *super::store::CLOCK.lock().expect("the clock") = a[0].as_f64();
            Value::Null
        }
        _ => return Err(Fail::missing(format!("no test hook {name}"))),
    })
}
