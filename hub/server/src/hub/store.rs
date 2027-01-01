//! JSON files in the data dir.
use crate::py;
#[cfg(debug_assertions)]
use crate::sync::Locked;
use serde_json::Value;
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};
#[cfg(debug_assertions)]
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

pub fn log(message: &str) {
    eprintln!("druckwerk: {message}");
}

/// Seconds since 1970. Tests set it with `druckwerk hub`'s test hook.
pub fn wall() -> f64 {
    #[cfg(debug_assertions)]
    if let Some(at) = *CLOCK.get() {
        return at;
    }
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64())
}

#[cfg(debug_assertions)]
pub static CLOCK: std::sync::Mutex<Option<f64>> = std::sync::Mutex::new(None);

/// Work beside the requests and the tick, such as a send that takes minutes.
pub fn background(work: impl FnOnce() + Send + 'static) {
    #[cfg(debug_assertions)]
    BACKGROUND.fetch_add(1, Ordering::SeqCst);
    std::thread::spawn(move || {
        let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work));
        #[cfg(debug_assertions)]
        BACKGROUND.fetch_sub(1, Ordering::SeqCst);
        if done.is_err() {
            log("work in the background failed");
        }
    });
}

/// Threads of `background` that run; the tests wait for zero.
#[cfg(debug_assertions)]
pub static BACKGROUND: AtomicUsize = AtomicUsize::new(0);

/// Write, then rename, with fsync first: after a power loss the rename must not point at an empty file.
pub fn write_json(path: &Path, data: &Value) -> io::Result<()> {
    let mut file = tempfile::Builder::new().suffix(".tmp").tempfile_in(path.parent().unwrap_or(Path::new("/")))?;
    file.write_all(&py::pretty(data))?;
    file.as_file().sync_all()?;
    file.persist(path)?;
    Ok(())
}

/// The file's JSON. A missing file, or a damaged one (set aside as <name>.corrupt-<time>), gives the default.
pub fn read_json(path: &Path, default: Value) -> io::Result<Value> {
    let data = match std::fs::read(path) {
        Ok(data) => data,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(default),
        Err(e) => return Err(e),
    };
    if let Ok(value) = serde_json::from_slice(&data) {
        return Ok(value);
    }
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    std::fs::rename(path, PathBuf::from(format!("{}.corrupt-{now}", path.display())))?;
    log(&format!("{} is damaged; moved aside, starting empty", path.display()));
    Ok(default)
}
