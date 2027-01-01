//! How a print job comes into the queue: a slice of the web UI, a sliced file, a plate review; and the slicer's own routes.
use super::access::{Caller, Role};
use super::app::App;
use super::fail::{Fail, Res};
use super::queue::{NewJob, is_model_name, token_hex};
use super::sender::Refused;
use super::slicer::{self, PRINTERS};
use super::web::{self, Ask, ok};
use super::{filament, files, gcode_guard, slice_settings};
use crate::http::Reply;
use crate::py::{self, str_or, text, truthy};
use serde_json::{Map, Value, json};
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};

pub fn file_name(path: &Path) -> String {
    path.file_name().unwrap_or_default().to_string_lossy().into_owned()
}

/// A copy with the usual rights: a downloaded file can be private to its owner.
fn copy(from: &Path, to: &Path) -> Res<()> {
    std::fs::create_dir_all(to.parent().unwrap_or(Path::new("/")))?;
    io::copy(&mut File::open(from)?, &mut File::create(to)?)?;
    Ok(())
}

fn without_suffix(name: &str) -> &str {
    name.strip_suffix(files::SUFFIX).unwrap_or(name)
}

/// A name in the share that no other job has.
fn unique(name: &str) -> String {
    format!("{}_{}{}", without_suffix(name).replace("..", "_"), token_hex(3), files::SUFFIX)
}

pub fn is_sliced_file(path: &Path) -> bool {
    files::open(path).is_ok_and(|z| files::is_sliced(&z))
}

pub fn check_sliced(path: &Path) -> Res<()> {
    let wrong = || Fail::bad("that file is not a sliced .gcode.3mf");
    let mut zip = files::open(path).map_err(|_| wrong())?;
    if !files::is_sliced(&zip) {
        return Err(Fail::bad("that 3MF is not sliced: it has no Metadata/plate_N.gcode"));
    }
    files::member(&mut zip, "Metadata/slice_info.config", files::CONFIG_MAX)?.ok_or_else(wrong).map(|_| ())
}

fn in_roots(app: &App, real: &Path) -> bool {
    app.media_roots().iter().any(|r| real.starts_with(files::realpath(r)))
}

/// The real path of a sliced file under /media or /share.
fn resolve_media(app: &App, path: &str) -> Res<PathBuf> {
    let real = files::realpath(Path::new(path));
    if !in_roots(app, &real) {
        return Err(Fail::bad("the file must be under /media or /share"));
    }
    if !real.to_string_lossy().ends_with(files::SUFFIX) || !real.is_file() {
        return Err(Fail::bad("no such .gcode.3mf file"));
    }
    check_sliced(&real)?;
    Ok(real)
}

/// The real path of a source model, named like a queue file: a share name, a name of the file list or an absolute path.
pub fn resolve_source(app: &App, name: &Value) -> Res<Option<PathBuf>> {
    if name.is_null() || name == "" {
        return Ok(None);
    }
    let name = name.as_str().ok_or_else(|| Fail::bad("source_model must be a file name or path"))?;
    let real = if name.starts_with('/') {
        let real = files::realpath(Path::new(name));
        if !in_roots(app, &real) {
            return Err(Fail::bad("the source model must be under /media or /share"));
        }
        real
    } else if !name.contains('/') {
        [app.set.share.join(name), app.media_dir().join(name)].into_iter().find(|p| p.is_file()).unwrap_or_else(|| name.into())
    } else {
        return Err(Fail::bad("source_model must be a file name or an absolute path"));
    };
    if !is_model_name(&file_name(&real)) {
        return Err(Fail::bad("source_model must be a .stl, .3mf, .obj, .step or .stp file (not a sliced .gcode.3mf)"));
    }
    if !real.is_absolute() || !real.is_file() {
        return Err(Fail::bad(format!("no such source model: {name}")));
    }
    if real.metadata()?.len() > files::MAX_UPLOAD {
        return Err(Fail::bad(format!("the source model is over {} MB", files::MAX_UPLOAD >> 20)));
    }
    Ok(Some(real))
}

/// The files that a new job needs, copied after the access check. Each target is noted first, so a failure removes them.
struct Staged<'a> {
    app: &'a App,
    made: Vec<PathBuf>,
}

impl Staged<'_> {
    fn copy(&mut self, from: &Path, name: &str) -> Res<()> {
        let to = self.app.set.share.join(name);
        self.made.push(to.clone());
        copy(from, &to)
    }
}

/// The stored name of a source model. Always a new copy: the file leaves with its job's history item.
fn source_name(source: Option<&Path>) -> Option<String> {
    let name = file_name(source?);
    let (stem, kind) = name.rsplit_once('.')?;
    Some(format!("{}_{}.{}", stem.replace("..", "_"), token_hex(3), kind.to_lowercase()))
}

/// Add a job, then stage its files and facts. A failed step leaves no job and no file behind.
fn add(app: &App, c: &Caller, mut new: NewJob, source: Option<&Path>, fill: impl FnOnce(&mut Staged, &str) -> Res<Value>) -> Res<Value> {
    let stored = source_name(source);
    new.source_model = json!(stored);
    let job = app.bound(c).add(new)?;
    let id = text(&job["id"]);
    let mut staged = Staged { app, made: vec![app.plate_path(&id), app.settings_path(&id)] };
    let copied = source.zip(stored.as_deref()).map_or(Ok(()), |(from, name)| staged.copy(from, name));
    let filled = copied.and_then(|()| fill(&mut staged, &id)).and_then(|fields| app.queue().update(app, &id, fields));
    match filled {
        Ok(done) => Ok(done.unwrap_or(job)),
        Err(e) => {
            app.queue().forget(app, &id)?;
            staged.made.iter().for_each(|p| super::app::remove(p));
            Err(e)
        }
    }
}

fn filaments_of(usage: &Value) -> Value {
    let list = usage["filaments"].as_array().into_iter().flatten();
    list.map(|f| json!({"type": f["type"], "colour": f["colour"]})).collect::<Vec<_>>().into()
}

fn or(b: &Value, key: &str, default: impl FnOnce() -> Value) -> Value {
    b.get(key).filter(|v| truthy(Some(v))).cloned().unwrap_or_else(default)
}

fn given(b: &Value, key: &str, default: Value) -> Value {
    b.get(key).cloned().unwrap_or(default)
}

/// A shared printer has no local job. The remote acts as one identity for this install, so only an admin may send.
fn send_remote(app: &App, c: &Caller, path: &Path, serial: &Value, name: &Value) -> Res<Value> {
    web::need_ha_admin(app, c)?;
    app.remotes.send(path, serial, name)
}

/// Queue a finished slice of the web UI. `fallback`: the source model that a repeated print already had.
pub fn queue_slice(app: &App, c: &Caller, slice: &Value, b: &Value, fallback: Option<&Path>) -> Res<Value> {
    if slice["state"] != "done" {
        return Err(Fail::conflict("slice the model first"));
    }
    if !truthy(b.get("target")) {
        return Err(Fail::bad("target is required: a serial or any"));
    }
    let (result, filename) = (PathBuf::from(text(&slice["result"])), text(&slice["filename"]));
    let name = or(b, "name", || json!(filename.rsplit_once('.').map_or(filename.as_str(), |n| n.0)));
    if app.remotes.find(&b["target"]).is_some() {
        return send_remote(app, c, &result, &b["target"], &name);
    }
    let usage = filament::slice_usage(&result)?;
    let file = unique(&slicer::print_name(slice));
    let model = PathBuf::from(str_or(&slice["model"], ""));
    let source = if model.is_file() { Some(model.as_path()) } else { fallback };
    let new = NewJob {
        file: json!(file),
        source: slice["filename"].clone(),
        target: b["target"].clone(),
        model: or(b, "model", || slice["printer"]["model"].clone()),
        filaments: filaments_of(&usage),
        options: b["options"].clone(),
        name,
        ..Default::default()
    };
    add(app, c, new, source, |staged, id| {
        staged.copy(&result, &file)?;
        let mut facts = app.slice_facts(&result, id)?;
        let tray = &slice["settings"]["tray"];
        let (is_tray, is_loaded) = (truthy(Some(tray)), !tray["ams"].is_null());
        let spool = ["spool_id", "brand", "type", "name", "colour"].iter().map(|k| (k.to_string(), tray[*k].clone()));
        if truthy(slice.get("nozzle")) {
            facts["nozzle"] = slice["nozzle"].clone();
        }
        facts["slice_tray"] = if is_tray && is_loaded { json!([py::int(&tray["ams"]), py::int(&tray["id"])]) } else { Value::Null };
        facts["slice_spool"] = if is_tray && !is_loaded { spool.collect::<Map<_, _>>().into() } else { Value::Null };
        facts["slice_job"] = slice["id"].clone();
        // Kept on the job: the slicer forgets its jobs after ten newer ones.
        let s = &slice["settings"];
        facts["slice"] = json!({"quality": slice["quality"], "process": s["process"], "filament": s["filament"], "bed": s["bed"],
                                "tray": s["tray"], "seconds": usage["seconds"], "grams": usage["grams"],
                                "filaments": usage["filaments"], "model": slice["filename"]});
        Ok(facts)
    })
}

/// Queue the sliced file at `real`, which is copied into the share. `b`: the body of POST /api/queue.
pub fn queue_sliced(app: &App, c: &Caller, real: &Path, b: &Value, shown: Option<&str>, source: Option<&Path>) -> Res<Value> {
    let shown = shown.map_or_else(|| file_name(real), String::from);
    let usage = filament::slice_usage(real)?;
    let name = or(b, "name", || json!(without_suffix(&shown).replace("..", "_")));
    if app.remotes.find(&b["target"]).is_some() {
        return send_remote(app, c, real, &b["target"], &name);
    }
    let file = unique(&shown);
    let new = NewJob {
        file: json!(file),
        source: json!(shown),
        target: given(b, "target", json!("any")),
        model: given(b, "model", json!("")),
        filaments: or(b, "filaments", || filaments_of(&usage)),
        options: b["options"].clone(),
        name,
        ..Default::default()
    };
    add(app, c, new, source, |staged, id| {
        staged.copy(real, &file)?;
        app.slice_facts(real, id)
    })
}

struct Variant {
    spec: Value,
    real: PathBuf,
    copied: bool,
    usage: Value,
}

/// A plate review: one job with the variants of a plate, which waits for approval. `trusted`: the paths are files that the
/// caller already fetched and checked.
pub fn queue_review(app: &App, c: &Caller, b: &Value, trusted: bool, source: Option<&Path>) -> Res<Value> {
    let specs = if b["variants"].is_null() { json!([{"id": "plate", "file": b["file"]}]) } else { b["variants"].clone() };
    let specs = specs.as_array().filter(|l| l.iter().all(Value::is_object));
    let specs = specs.ok_or_else(|| Fail::bad("variants must be a list of {id, label, file}"))?;
    if app.remotes.find(&b["target"]).is_some() {
        return Err(Fail::bad("a plate review needs a printer of this install"));
    }
    let mut found = Vec::new();
    for spec in specs {
        let file = spec["file"].as_str().unwrap_or("");
        let copied = file.starts_with('/');
        let (real, name) = if copied {
            let real = if trusted { check_sliced(Path::new(file)).map(|()| PathBuf::from(file)) } else { resolve_media(app, file) }?;
            let name = unique(&file_name(&real));
            (real, name)
        } else {
            if !file.ends_with(files::SUFFIX) || file.contains('/') || file.contains("..") {
                return Err(Fail::bad("a variant file must be a .gcode.3mf name in the share"));
            }
            let real = app.set.share.join(file);
            if !real.is_file() {
                return Err(Fail::bad(format!("no such file in the share: {file}")));
            }
            check_sliced(&real)?;
            (real, file.to_string())
        };
        let usage = filament::slice_usage(&real)?;
        let mut spec = spec.clone();
        spec["file"] = json!(name);
        spec["seconds"] = usage["seconds"].clone();
        spec["grams"] = usage["grams"].clone();
        spec["layer_height"] = json!(slice_settings::layer_height(&real));
        found.push(Variant { spec, real, copied, usage });
    }
    let first = found.first().ok_or_else(|| Fail::bad("variants must name at least one file"))?;
    let default = or(b, "default", || first.spec["id"].clone());
    let chosen = found.iter().find(|v| v.spec["id"] == default).unwrap_or(first);
    let shown = file_name(&chosen.real);
    let variants: Vec<&Value> = found.iter().map(|v| &v.spec).collect();
    let new = NewJob {
        file: chosen.spec["file"].clone(),
        source: json!(shown),
        target: given(b, "target", json!("any")),
        model: given(b, "model", json!("")),
        filaments: or(b, "filaments", || filaments_of(&chosen.usage)),
        options: b["options"].clone(),
        name: or(b, "name", || json!(without_suffix(&shown))),
        review: json!({"variants": variants, "default": default}),
        ..Default::default()
    };
    add(app, c, new, source, |staged, id| {
        for v in found.iter().filter(|v| v.copied) {
            staged.copy(&v.real, &text(&v.spec["file"]))?;
        }
        app.slice_facts(&chosen.real, id)
    })
}

/// A job for a file that is in the share already.
fn queue_shared(app: &App, c: &Caller, b: &Value, source: Option<&Path>) -> Res<Value> {
    let new = NewJob {
        file: b["file"].clone(),
        source: given(b, "source", json!("")),
        target: given(b, "target", json!("any")),
        model: given(b, "model", json!("")),
        filaments: b["filaments"].clone(),
        options: b["options"].clone(),
        name: b["name"].clone(),
        ..Default::default()
    };
    add(app, c, new, source, |_, _| Ok(json!({"nozzle": gcode_guard::file_nozzle(&app.share_path(&b["file"]))})))
}

/// The printers that the slicer has presets for, with their loaded trays. Shared printers have no trays here.
pub fn slicer_printers(app: &App) -> Res<Vec<Value>> {
    let view = |serial: &Value, name: &Value, model: &Value, trays: Vec<Value>, online: bool| {
        let cfg = PRINTERS.get(text(model))?;
        let qualities: Vec<&String> = cfg["quality"].as_object().into_iter().flat_map(Map::keys).collect();
        let name = if truthy(Some(name)) { name } else { serial };
        Some(json!({"serial": serial, "name": name, "model": model, "bed": cfg["bed"], "qualities": qualities, "trays": trays,
                    "online": online}))
    };
    let mut out = Vec::new();
    for p in app.bridge("GET", "/api/printers", None, 10.0)?.as_array().into_iter().flatten() {
        let model = json!(super::app::model_of(p));
        if PRINTERS.get(text(&model)).is_none() {
            continue;
        }
        let ams = app.bridge_json("GET", &format!("/api/ams/{}", text(&p["serial"])), None, 10.0)?;
        let trays = if ams.0 == 200 { slicer::trays(&ams.1) } else { Vec::new() };
        out.extend(view(&p["serial"], &p["name"], &model, trays, truthy(p.get("live"))));
    }
    for r in app.remotes.printers() {
        let s = &r["state"];
        out.extend(view(&r["serial"], &s["name"], &s["model"], Vec::new(), s["online"] == true));
    }
    Ok(out)
}

/// Same formula as at the end of a print: the printer's matching spools, with grams and time from the slice.
fn estimate_cost(app: &App, slice: &Value) -> Res<f64> {
    let serial = text(&slice["printer"]["serial"]);
    let usage = filament::slice_usage(Path::new(&text(&slice["result"])))?;
    let tray = &slice["settings"]["tray"];
    let hint = py::int(&tray["ams"]).zip(py::int(&tray["id"])).map(|(a, i)| (json!(a), json!(i)));
    let spools = app.match_spools(&serial, &usage["filaments"], hint.as_ref().map(|(a, i)| (a, i)));
    let prices: Vec<f64> = spools.into_iter().map(|s| s.0).collect();
    let grams: Vec<f64> = usage["filaments"].as_array().into_iter().flatten().filter_map(|f| f["grams"].as_f64()).collect();
    Ok(app.cost(&serial, &grams, &prices, usage["seconds"].as_f64().unwrap_or(0.0)))
}

impl Ask<'_> {
    /// POST /api/queue: a file in the share, a file of the file list or an absolute path (both copied), a review or a drying.
    pub fn add_job(&mut self) -> Res<Reply> {
        let b = self.json()?;
        let (app, c) = (self.app, &self.c);
        let fils = &b["filaments"];
        if !fils.is_null() && !fils.as_array().is_some_and(|l| l.iter().all(Value::is_object)) {
            return Err(Fail::bad("filaments must be a list of {type, colour}"));
        }
        if !b["options"].is_null() && !b["options"].is_object() {
            return Err(Fail::bad("options must be an object"));
        }
        if b["kind"] == "dry" {
            return ok(app.bound(c).add_dry(&b["target"], &dry_of(&b), &b["name"])?);
        }
        let source = resolve_source(app, &b["source_model"])?;
        if !b["variants"].is_null() || b["review"] == true {
            return ok(queue_review(app, c, &b, false, source.as_deref())?);
        }
        let file = b["file"].as_str().unwrap_or("");
        let listed = app.media_dir().join(file);
        if file.starts_with('/') {
            return ok(queue_sliced(app, c, &resolve_media(app, file)?, &b, None, source.as_deref())?);
        }
        if !file.is_empty() && !file.contains('/') && !app.set.share.join(file).is_file() && listed.is_file() {
            return ok(queue_sliced(app, c, &resolve_media(app, &listed.to_string_lossy())?, &b, None, source.as_deref())?);
        }
        ok(queue_shared(app, c, &b, source.as_deref())?)
    }

    /// The caller's own slice; an admin sees all.
    pub fn own_slice(&self, id: &str) -> Res<Value> {
        let job = self.app.slicer.job(id).ok_or_else(|| Fail::missing("unknown job"))?;
        if self.app.is_admin_caller(&self.c) || job["owner_user_id"] == self.c.user_id.as_str() {
            return Ok(job);
        }
        Err(Fail::rule("slices belong to the person who uploaded them"))
    }

    pub fn slice(&self, job: &Value) -> Res<Reply> {
        let mut out = slicer::public(job);
        if job["state"] == "done" && truthy(job.get("result")) {
            out["cost_estimate"] = json!(estimate_cost(self.app, job).ok());
        }
        ok(out)
    }

    pub fn slice_model(&self, job: &Value) -> Res<Reply> {
        let path = PathBuf::from(str_or(&job["model"], ""));
        if !path.is_file() {
            return Err(Fail::missing("no model"));
        }
        web::send_file(self.h, &path, "application/octet-stream", "no-store")
    }

    fn need_slicing(&self) -> Res<()> {
        let role = self.app.role(&self.c, &self.h.query("serial"));
        role.map(|_| ()).ok_or_else(|| Fail::rule("slicing needs an active grant on the printer"))
    }

    pub fn engine_filament(&self) -> Res<Reply> {
        self.need_slicing()?;
        ok(self.app.slicer.filament(self.h, &slicer_printers(self.app)?)?)
    }

    pub fn take_gcode(&mut self, job: Value) -> Res<Reply> {
        self.need_slicing()?;
        let app = self.app;
        app.slicer.take_gcode(self.h, job, &|| slicer_printers(app))
    }

    /// Print a slice now, past the queue.
    pub fn print_slice(&mut self, job: Value) -> Res<Reply> {
        let serial = str_or(&job["printer"]["serial"], "");
        if self.app.role(&self.c, &serial) != Some(Role::Admin) {
            return Err(Fail::rule("only an admin of the printer can print directly; use the queue"));
        }
        if job["state"] != "done" {
            return Err(Fail::missing("no slice"));
        }
        let b = self.json()?;
        if b["confirm"] != true {
            return Err(Fail::bad("Confirm the print first."));
        }
        let name = unique(&slicer::print_name(&job));
        let dest = self.app.set.share.join(&name);
        copy(Path::new(&text(&job["result"])), &dest)?;
        let call = json!({"serial": serial, "file": dest, "use_ams": true, "bed_leveling": true, "timelapse": truthy(b.get("timelapse")),
                          "force": truthy(b.get("force"))});
        let sent = self.app.sender.print_file(self.app, &call);
        let (status, answer) = match &sent {
            Ok(answer) => (200, answer.clone()),
            Err(Refused { fail, .. }) => (fail.status, json!({"error": fail.text})),
        };
        self.app.slicer.sent(job, &dest, status, &answer)?;
        sent.map_err(|e| e.fail)?;
        ok(json!({"answer": answer, "file": name}))
    }

    /// A job of the queue or the history that the caller may see.
    fn seen_job(&self, id: &str) -> Option<Value> {
        let snapshot = self.app.bound(&self.c).snapshot();
        let all = ["jobs", "history"].into_iter().flat_map(|k| snapshot[k].as_array().into_iter().flatten());
        all.into_iter().find(|j| j["id"] == id).cloned()
    }

    pub fn plate_picture(&self, id: &str) -> Res<Reply> {
        self.seen_job(id).ok_or_else(|| Fail::missing("no such job"))?;
        let png = std::fs::read(self.app.plate_path(id)).map_err(|_| Fail::missing("no plate image"))?;
        Ok(Reply::bytes(200, png, "image/png"))
    }

    /// The G-code of a job's own file, or of one variant of a review: not every job has a slice to read it from.
    pub fn job_gcode(&self, id: &str) -> Res<Reply> {
        let job = self.seen_job(id).filter(|j| truthy(j.get("file"))).ok_or_else(|| Fail::missing("no such job"))?;
        let variant = self.h.query("variant");
        let mut file = &job["file"];
        if !variant.is_empty() {
            let hit = job["review"]["variants"].as_array().into_iter().flatten().find(|v| v["id"] == variant.as_str());
            file = &hit.ok_or_else(|| Fail::missing("no such variant"))?["file"];
        }
        self.send_gcode(Some(&self.app.share_path(file)))
    }

    pub fn job_source(&self, id: &str) -> Res<Reply> {
        let path =
            self.seen_job(id).and_then(|j| source_path(self.app, &j)).ok_or_else(|| Fail::missing("this job has no source model"))?;
        web::send_file(self.h, &path, "application/octet-stream", "no-store")
    }

    /// The first plate's G-code out of a sliced file, for the 3D preview.
    pub fn send_gcode(&self, path: Option<&Path>) -> Res<Reply> {
        let none = || Fail::missing("no G-code for this print");
        let mut zip = files::open(path.ok_or_else(none)?).map_err(|_| none())?;
        let name = zip.file_names().filter(|n| files::plate_number(n).is_some()).min().map(String::from).ok_or_else(none)?;
        let mut member = zip.by_name(&name).map_err(|_| none())?;
        let size = member.size();
        if size > files::GCODE_MAX {
            return Err(Fail::missing(format!("the G-code of this print is too big to show ({} MB)", size >> 20)));
        }
        Ok(web::send_stream(self.h, &mut member, size, "text/plain; charset=utf-8", "no-store"))
    }
}

/// The settings of a drying in a request body.
pub fn dry_of(b: &Value) -> Value {
    json!({"ams_id": b["ams_id"], "temp": b["temp"], "hours": b["hours"], "filament": given(b, "filament", json!(""))})
}

/// The share copy of a job's source model.
pub fn source_path(app: &App, job: &Value) -> Option<PathBuf> {
    let name = job["source_model"].as_str().filter(|n| is_model_name(n))?;
    Some(app.share_path(&json!(name))).filter(|p| p.is_file())
}
