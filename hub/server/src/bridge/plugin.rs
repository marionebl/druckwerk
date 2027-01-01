//! Fetches the printer vendor's network plugin at app start instead of shipping it in the image: download, SHA-256 check,
//! five libraries kept under <data>/plugin/<version>/, then a copy where the daemon loads them from. Failures are retried.
use super::config::{cfg, num, var};
use crate::client;
use crate::externals::{PLUGIN_HOST_LINKED, PLUGIN_LIBS, PLUGIN_SHA256, PLUGIN_URL, PLUGIN_VERSION};
use crate::sync::{Event, Locked, sleep};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

const MAX_ZIP: usize = 200 * 1024 * 1024;
const MAX_LIB: u64 = 200 * 1024 * 1024;

struct Progress {
    state: &'static str,
    error: Option<String>,
    attempt: u32,
    retry_in: Option<f64>,
}

struct Plugin {
    version: String,
    url: String,
    sha256: String,
    /// <data>/plugin/<version>
    dir: PathBuf,
    link_dir: PathBuf,
    host_link_dir: Option<PathBuf>,
    progress: Mutex<Progress>,
    ready: Event,
}

/// Unset when the image does not fetch the plugin at start (the tests): the plugin is then assumed present.
static PLUGIN: OnceLock<Plugin> = OnceLock::new();

fn log(message: &str) {
    eprintln!("plugin: {message}");
}

pub fn start() {
    let filled = |name: &str| var(name).filter(|v| !v.is_empty());
    let Some(link_dir) = filled("DW_PLUGIN_LINK_DIR") else { return };
    let version = var("DW_PLUGIN_VERSION").unwrap_or(PLUGIN_VERSION.into());
    let plugin = PLUGIN.get_or_init(|| Plugin {
        url: var("DW_PLUGIN_URL").unwrap_or(PLUGIN_URL.into()),
        sha256: var("DW_PLUGIN_SHA256").unwrap_or(PLUGIN_SHA256.into()).to_lowercase(),
        dir: cfg().data.join("plugin").join(&version),
        version,
        link_dir: link_dir.into(),
        host_link_dir: filled("DW_PLUGIN_HOST_LINK_DIR").map(Into::into),
        progress: Mutex::new(Progress { state: "checking", error: None, attempt: 0, retry_in: None }),
        ready: Event::default(),
    });
    let backoff = (num("DW_PLUGIN_BACKOFF_MIN", 10.0), num("DW_PLUGIN_BACKOFF_MAX", 600.0));
    std::thread::spawn(move || plugin.run(backoff));
}

/// True when the plugin is in place, or gets there within `seconds`.
pub fn ready(seconds: f64) -> bool {
    PLUGIN.get().is_none_or(|p| p.ready.wait(seconds))
}

pub fn status() -> Value {
    let Some(plugin) = PLUGIN.get() else { return json!({"state": "ready"}) };
    let p = plugin.progress.get();
    json!({"state": p.state, "version": plugin.version, "error": p.error, "attempt": p.attempt, "retry_in": p.retry_in})
}

/// Removes the work folder on every way out.
struct Work(PathBuf);

impl Drop for Work {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn same_content(a: &Path, b: &Path) -> bool {
    let equal = || -> io::Result<bool> {
        let (mut a, mut b) = (File::open(a)?, File::open(b)?);
        if a.metadata()?.len() != b.metadata()?.len() {
            return Ok(false);
        }
        let (mut x, mut y) = (vec![0; 1 << 16], vec![0; 1 << 16]);
        loop {
            let n = a.read(&mut x)?;
            b.read_exact(&mut y[..n])?;
            if n == 0 || x[..n] != y[..n] {
                return Ok(n == 0);
            }
        }
    };
    equal().unwrap_or(false)
}

impl Plugin {
    fn run(&self, (least, most): (f64, f64)) {
        let mut delay = least;
        loop {
            self.progress.get().attempt += 1;
            let done = self.install();
            let mut p = self.progress.get();
            let Err(error) = done else {
                (p.state, p.error, p.retry_in) = ("ready", None, None);
                drop(p);
                log(&format!("ready (version {})", self.version));
                return self.ready.set();
            };
            log(&format!("{error} (retry in {delay:.0}s)"));
            (p.state, p.error, p.retry_in) = ("failed", Some(error), Some(delay));
            drop(p);
            sleep(delay);
            delay = (delay * 2.0).min(most);
        }
    }

    fn install(&self) -> Result<(), String> {
        if !self.installed() {
            {
                let mut p = self.progress.get();
                (p.state, p.error) = ("downloading", None);
            }
            self.download()?;
        }
        self.place().map_err(|e| format!("cannot place the plugin: {e}"))
    }

    /// The zip's hash and the library sizes, stored with an install. None when a library is missing or empty.
    fn stamp(&self, dir: &Path) -> Option<String> {
        let mut out = format!("{}\n", self.sha256);
        for name in PLUGIN_LIBS {
            let size = fs::metadata(dir.join(name)).ok()?.len();
            if size == 0 {
                return None;
            }
            out += &format!("{name} {size}\n");
        }
        Some(out)
    }

    /// False for a truncated install and for one of another zip.
    fn installed(&self) -> bool {
        let stored = fs::read_to_string(self.dir.join(".sha256")).ok();
        stored.is_some() && stored == self.stamp(&self.dir)
    }

    fn download(&self) -> Result<(), String> {
        let parent = self.dir.parent().expect("has a parent");
        let io = |e: io::Error| format!("cannot store the plugin: {e}");
        fs::create_dir_all(parent).map_err(io)?;
        let work = Work(tempfile::Builder::new().prefix(".part-").tempdir_in(parent).map_err(io)?.keep());
        log(&format!("downloading {}", self.url));
        let path = work.0.join("plugin.zip");
        self.fetch(&path)?;
        let stage = work.0.join("libs");
        fs::create_dir(&stage).map_err(io)?;
        unpack(&path, &stage)?;
        fs::write(stage.join(".sha256"), self.stamp(&stage).ok_or("a library is empty")?).map_err(io)?;
        if self.dir.is_dir() {
            fs::remove_dir_all(&self.dir).map_err(io)?;
        }
        fs::rename(stage, &self.dir).map_err(io) // a half-extracted directory never carries the final name
    }

    fn fetch(&self, path: &Path) -> Result<(), String> {
        let mut body = client::download(&self.url)?;
        let mut out = File::create(path).map_err(|e| e.to_string())?;
        let (mut digest, mut size, mut chunk) = (Sha256::new(), 0, vec![0; 1 << 16]);
        loop {
            let n = body.read(&mut chunk).map_err(|e| format!("download broke off: {e}"))?;
            if n == 0 {
                break;
            }
            size += n;
            if size > MAX_ZIP {
                return Err(format!("download larger than {MAX_ZIP} bytes"));
            }
            digest.update(&chunk[..n]);
            out.write_all(&chunk[..n]).map_err(|e| e.to_string())?;
        }
        let got: String = digest.finalize().iter().map(|b| format!("{b:02x}")).collect();
        if got != self.sha256 {
            return Err(format!("SHA-256 mismatch: got {got}, expected {}", self.sha256));
        }
        Ok(())
    }

    /// Copies, no symlinks: under qemu -L an absolute link into /data would not resolve like the rootfs paths.
    fn place(&self) -> io::Result<()> {
        fs::create_dir_all(&self.link_dir)?;
        for name in PLUGIN_LIBS {
            let (src, dest) = (self.dir.join(name), self.link_dir.join(name));
            if same_content(&src, &dest) {
                continue;
            }
            let tmp = self.link_dir.join(format!("{name}.tmp"));
            fs::copy(src, &tmp)?;
            fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755))?;
            fs::rename(tmp, dest)?;
        }
        let Some(host) = &self.host_link_dir else { return Ok(()) };
        for name in &PLUGIN_LIBS[..PLUGIN_HOST_LINKED] {
            let link = host.join(name);
            if link.symlink_metadata().is_ok() {
                fs::remove_file(&link)?;
            }
            symlink(self.link_dir.join(name), link)?;
        }
        Ok(())
    }
}

fn unpack(path: &Path, stage: &Path) -> Result<(), String> {
    let text = |e: zip::result::ZipError| format!("cannot read the zip: {e}");
    let mut zip = zip::ZipArchive::new(File::open(path).map_err(|e| e.to_string())?).map_err(text)?;
    for name in PLUGIN_LIBS {
        let hits: Vec<String> = zip.file_names().filter(|n| n.rsplit('/').next() == Some(name)).map(str::to_string).collect();
        let unusable = || format!("zip does not hold exactly one usable {name}");
        let [hit] = hits.as_slice() else { return Err(unusable()) };
        let entry = zip.by_name(hit).map_err(text)?;
        if entry.size() == 0 || entry.size() > MAX_LIB {
            return Err(unusable());
        }
        let mut out = File::create(stage.join(name)).map_err(|e| e.to_string())?;
        io::copy(&mut entry.take(MAX_LIB), &mut out).map_err(|e| format!("cannot extract {name}: {e}"))?;
    }
    Ok(())
}
