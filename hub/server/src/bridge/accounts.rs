//! Cloud accounts: their files under accounts/<id>/, the login steps and the move of the v0.1 layout.
use super::config::cfg;
use super::daemon::Supervisor;
use super::{Fail, bad, cloud, hide, log};
use crate::client::Upstream;
use crate::sync::Locked;
use regex::Regex;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

/// The print being sent, from the daemon's log. The percent is set during the upload stage only.
#[derive(Clone)]
pub struct Upload {
    pub serial: String,
    pub stage: String,
    pub percent: Option<i64>,
}

pub struct Account {
    pub id: String,
    pub email: String,
    pub dir: PathBuf,
    pub port: u16,
    pub upload: Mutex<Option<Upload>>,
    pub daemon: Supervisor,
}

#[derive(Default)]
struct Store {
    accounts: Vec<Arc<Account>>,
    /// Lower-case email to the login that waits for a code. The password is never kept.
    pending: Vec<(String, Pending)>,
}

#[derive(Clone)]
struct Pending {
    email: String,
    /// None: the code from the email; else the key of the two-factor step.
    tfa_key: Option<Value>,
}

/// Never held during a cloud call.
static STORE: LazyLock<Mutex<Store>> = LazyLock::new(Default::default);

fn underscored(text: &str) -> String {
    static OTHER: LazyLock<Regex> = LazyLock::new(|| Regex::new("[^a-z0-9]+").unwrap());
    OTHER.replace_all(&text.to_lowercase(), "_").trim_matches('_').to_string()
}

pub fn slug(email: &str) -> String {
    underscored(email).chars().take(64).collect()
}

fn write_private(path: &Path, text: &str) -> std::io::Result<()> {
    let tmp = path.with_added_extension("tmp");
    let mut file = fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp)?;
    file.write_all(text.as_bytes())?;
    fs::rename(tmp, path)
}

/// The [cloud] table of a credentials file; empty when it cannot be read.
fn cloud_table(path: &Path) -> toml::Table {
    let text = fs::read_to_string(path).unwrap_or_default();
    let mut all: toml::Table = text.parse().unwrap_or_default();
    match all.remove("cloud") {
        Some(toml::Value::Table(t)) => t,
        _ => Default::default(),
    }
}

fn entry(table: &toml::Table, key: &str) -> Option<String> {
    table.get(key)?.as_str().filter(|v| !v.is_empty()).map(str::to_string)
}

impl Account {
    fn open(id: &str, email: &str, others: &[Arc<Account>]) -> std::io::Result<Arc<Account>> {
        let dir = cfg().accounts().join(id);
        fs::DirBuilder::new().recursive(true).mode(0o700).create(dir.join("home"))?;
        let file = dir.join("port");
        let port = match fs::read_to_string(&file).ok().and_then(|t| t.trim().parse().ok()) {
            Some(port) => port,
            None => {
                let port = (cfg().daemon_port_base..).find(|p| others.iter().all(|a| a.port != *p)).expect("a free port");
                write_private(&file, &port.to_string())?; // kept, so the port stays the same across restarts
                port
            }
        };
        Ok(Arc::new(Account { id: id.into(), email: email.into(), dir, port, upload: Mutex::new(None), daemon: Supervisor::default() }))
    }

    pub fn creds(&self) -> PathBuf {
        self.dir.join("credentials.toml")
    }

    pub fn home(&self) -> PathBuf {
        self.dir.join("home")
    }

    pub fn url(&self, path: &str) -> String {
        format!("http://{}:{}{path}", cfg().daemon_host, self.port)
    }

    pub fn token(&self) -> Option<String> {
        entry(&cloud_table(&self.creds()), "token")
    }

    pub fn devices(&self) -> Vec<Value> {
        let raw = fs::read(self.dir.join("printers.json")).unwrap_or_default();
        serde_json::from_slice(&raw).unwrap_or_default()
    }
}

pub fn all() -> Vec<Arc<Account>> {
    STORE.get().accounts.clone()
}

pub fn find(id: &str) -> Option<Arc<Account>> {
    all().into_iter().find(|a| a.id == id)
}

/// The account that a printer belongs to.
pub fn owner(serial: &str) -> Option<Arc<Account>> {
    all().into_iter().find(|a| a.devices().iter().any(|d| d["dev_id"] == serial))
}

/// v0.1 kept one account in the data dir itself; move it into an account dir once.
fn migrate_v01() -> std::io::Result<()> {
    let data = &cfg().data;
    let old = data.join("credentials.toml");
    if !old.exists() {
        return Ok(());
    }
    let id = Some(slug(&entry(&cloud_table(&old), "email").unwrap_or_default())).filter(|s| !s.is_empty()).unwrap_or("legacy".into());
    let dir = cfg().accounts().join(&id);
    fs::DirBuilder::new().recursive(true).mode(0o700).create(dir.join("home"))?;
    // The credentials move last: after a crash before that, the next start repeats the whole move.
    for name in ["printers.json", "credentials.toml"] {
        let from = data.join(name);
        if from.exists() {
            fs::set_permissions(&from, fs::Permissions::from_mode(0o600))?;
            fs::rename(from, dir.join(name))?;
        }
    }
    log(&format!("migrated v0.1 login to account {id}"));
    Ok(())
}

pub fn load() {
    migrate_v01().expect("cannot move the v0.1 login");
    let mut ids: Vec<String> =
        fs::read_dir(cfg().accounts()).into_iter().flatten().flatten().map(|d| d.file_name().to_string_lossy().into_owned()).collect();
    ids.sort();
    for id in ids {
        let cloud = cloud_table(&cfg().accounts().join(&id).join("credentials.toml"));
        if entry(&cloud, "token").is_none() {
            continue;
        }
        ["token", "refresh_token"].iter().filter_map(|k| entry(&cloud, k)).for_each(|s| hide(&s));
        let email = entry(&cloud, "email").unwrap_or_else(|| id.clone());
        let mut store = STORE.get();
        match Account::open(&id, &email, &store.accounts) {
            Ok(acc) => {
                store.accounts.push(acc.clone());
                acc.supervise();
            }
            Err(e) => log(&format!("[{id}] cannot open the account: {e}")),
        }
    }
}

pub fn delete(id: &str) -> bool {
    let mut store = STORE.get();
    let Some(at) = store.accounts.iter().position(|a| a.id == id) else { return false };
    let acc = store.accounts.remove(at);
    store.pending.retain(|(key, _)| *key != acc.email.to_lowercase());
    acc.daemon.stop();
    let _ = fs::remove_dir_all(&acc.dir);
    true
}

// -- login --

/// Two logins of one account run one after the other.
fn login_lock(email: &str) -> Arc<Mutex<()>> {
    static LOCKS: LazyLock<Mutex<HashMap<String, Arc<Mutex<()>>>>> = LazyLock::new(Default::default);
    LOCKS.get().entry(slug(email)).or_default().clone()
}

fn wait_for_code(email: &str, tfa_key: Option<Value>) {
    let mut store = STORE.get();
    let key = email.to_lowercase();
    store.pending.retain(|(k, _)| *k != key);
    store.pending.push((key, Pending { email: email.into(), tfa_key }));
}

/// Looks at a login answer: finishes, or says which code is needed next.
fn advance(email: &str, answer: &Value) -> Result<&'static str, Fail> {
    let given = |key: &str| answer[key].as_str().filter(|v| !v.is_empty());
    if let Some(token) = given("accessToken") {
        finish(email, token, given("refreshToken").unwrap_or(""))?;
        return Ok("done");
    }
    if given("tfaKey").is_some() {
        wait_for_code(email, Some(answer["tfaKey"].clone()));
        return Ok("need_tfa");
    }
    if answer["loginType"] == "verifyCode" {
        wait_for_code(email, None);
        cloud::send("POST", "/v1/user-service/user/sendemail/code", Some(&json!({"email": email, "type": "codeLogin"})), None)?;
        return Ok("need_code");
    }
    Err(Upstream::new("Login failed: no access token in the answer").into())
}

fn credentials(token: &str, refresh: &str, uid: &str, email: &str, devices: &[Value]) -> String {
    let quoted = |text: &str| Value::from(text).to_string(); // a JSON string is a valid TOML basic string
    let mut out = format!(
        "[cloud]\ntoken = {}\nrefresh_token = {}\nuid = {}\nemail = {}\n",
        quoted(token),
        quoted(refresh),
        quoted(uid),
        quoted(email)
    );
    let mut used = HashSet::new();
    for d in devices {
        let serial = d["dev_id"].as_str().unwrap_or_default();
        let mut name = underscored(d["name"].as_str().unwrap_or_default());
        if name.is_empty() {
            name = serial.to_lowercase();
        }
        if used.contains(&name) {
            name = format!("{name}_{}", serial.to_lowercase());
        }
        out += &format!("\n[printers.{name}]\nserial = {}\n", quoted(serial));
        used.insert(name);
    }
    out
}

fn finish(email: &str, token: &str, refresh: &str) -> Result<(), Fail> {
    let id = slug(email);
    if find(&id).is_some_and(|a| a.email.to_lowercase() != email.to_lowercase()) {
        return bad(format!("Another account already uses the id {id}"));
    }
    hide(token);
    hide(refresh);
    let profile = cloud::ask("GET", "/v1/design-user-service/my/preference", None, Some(token))?;
    let uid = profile.get("uid").map(crate::py::text).unwrap_or_default();
    let mut devices = cloud::devices(token)?;
    devices.retain(|d| d["dev_id"].as_str().is_some_and(|s| !s.is_empty()));
    let stored = |e: std::io::Error| Fail::Cloud(Upstream::new(format!("cannot store the login: {e}")));

    let mut store = STORE.get();
    let known = store.accounts.iter().find(|a| a.id == id).cloned();
    let acc = match &known {
        Some(acc) => acc.clone(),
        None => Account::open(&id, email, &store.accounts).map_err(stored)?,
    };
    write_private(&acc.dir.join("printers.json"), &Value::from(devices.clone()).to_string()).map_err(stored)?;
    write_private(&acc.creds(), &credentials(token, refresh, &uid, email, &devices)).map_err(stored)?;
    store.pending.retain(|(key, _)| *key != email.to_lowercase());
    if known.is_some() {
        acc.daemon.restart();
    } else {
        store.accounts.push(acc.clone());
        acc.supervise();
    }
    Ok(())
}

pub fn login_start(email: &str, password: &str) -> Result<&'static str, Fail> {
    if slug(email).is_empty() {
        return bad("That is not an email address.");
    }
    let lock = login_lock(email);
    let _one = lock.get();
    let body = json!({"account": email, "password": password, "apiError": ""});
    advance(email, &cloud::ask("POST", "/v1/user-service/user/login", Some(&body), None)?)
}

/// The email may be left out while one login waits. Returns the email and the next state.
pub fn login_code(code: &str, email: Option<&str>) -> Result<(String, &'static str), Fail> {
    let waiting = {
        let store = STORE.get();
        match email.filter(|e| !e.is_empty()) {
            Some(e) => store.pending.iter().find(|(key, _)| *key == e.to_lowercase()).map(|(_, p)| p.clone()),
            None if store.pending.len() == 1 => Some(store.pending[0].1.clone()),
            None => None,
        }
    };
    let Some(p) = waiting else {
        return bad("No pending login. Start it first, and send the email when several are pending.");
    };
    let (path, body) = match &p.tfa_key {
        Some(key) => ("/v1/user-service/user/tfa", json!({"tfaKey": key, "tfaCode": code})),
        None => ("/v1/user-service/user/login", json!({"account": p.email, "code": code})),
    };
    let lock = login_lock(&p.email);
    let _one = lock.get();
    let state = advance(&p.email, &cloud::ask("POST", path, Some(&body), None)?)?;
    Ok((p.email, state))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credentials_are_valid_toml_with_one_section_per_printer() {
        let devices = [json!({"dev_id": "S1", "name": "Büro \"A\""}), json!({"dev_id": "S2", "name": "Büro A"}), json!({"dev_id": "S3"})];
        let table: toml::Table = credentials("t\"k", "r", "42", "ü@x.org", &devices).parse().unwrap();
        assert_eq!(table["cloud"]["token"].as_str(), Some("t\"k"));
        assert_eq!(table["cloud"]["email"].as_str(), Some("ü@x.org"));
        let printers = table["printers"].as_table().unwrap();
        let mut serials: Vec<(&str, &str)> = printers.iter().map(|(k, v)| (k.as_str(), v["serial"].as_str().unwrap())).collect();
        serials.sort();
        assert_eq!(serials, [("b_ro_a", "S1"), ("b_ro_a_s2", "S2"), ("s3", "S3")]);
    }

    #[test]
    fn slug_is_a_folder_name() {
        assert_eq!(slug("A.b+c@Example.com"), "a_b_c_example_com");
        assert_eq!(slug("@@"), "");
    }
}
