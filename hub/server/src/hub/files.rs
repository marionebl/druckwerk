//! Print files: the list under /media/druckwerk, path checks, and the checks of an upload.
use super::fail::{Fail, Res};
use regex::Regex;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;
use zip::ZipArchive;

pub const SUFFIX: &str = ".gcode.3mf";
pub const MAX_UPLOAD: u64 = 64 << 20;
/// Bytes of one zip member, by kind: a small zip can unpack to gigabytes.
pub const CONFIG_MAX: u64 = 1 << 20;
pub const PNG_MAX: u64 = 10 << 20;
pub const GCODE_MAX: u64 = 150 << 20;

static NAME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z0-9][A-Za-z0-9._ -]{0,118}\.gcode\.3mf$").unwrap());

pub type Archive = ZipArchive<File>;

pub fn open(path: &Path) -> Res<Archive> {
    let file = File::open(path).map_err(|e| Fail::bad(format!("{}: {e}", path.display())))?;
    ZipArchive::new(file).map_err(|_| Fail::bad("File is not a zip file"))
}

/// The number N of a member Metadata/plate_N.gcode.
pub fn plate_number(member: &str) -> Option<u64> {
    let digits = member.strip_prefix("Metadata/plate_")?.strip_suffix(".gcode")?;
    if digits.bytes().all(|b| b.is_ascii_digit()) { digits.parse().ok() } else { None }
}

pub fn is_sliced(zip: &Archive) -> bool {
    zip.file_names().any(|n| plate_number(n).is_some())
}

/// The bytes of a zip member, or None when it is absent. An error when it is over the limit.
pub fn member(zip: &mut Archive, name: &str, limit: u64) -> Res<Option<Vec<u8>>> {
    let Ok(file) = zip.by_name(name) else { return Ok(None) };
    let size = file.size();
    if size > limit {
        return Err(Fail::bad(format!("{name} is too big ({size} bytes, limit {limit})")));
    }
    let mut out = Vec::new();
    file.take(limit).read_to_end(&mut out).map_err(|e| Fail::bad(format!("{name}: {e}")))?;
    Ok(Some(out))
}

/// Relative paths of all *.gcode.3mf below base, sorted.
pub fn scan(base: &Path) -> Vec<String> {
    let (mut found, mut left) = (Vec::new(), vec![base.to_path_buf()]);
    while let Some(dir) = left.pop() {
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                left.push(path);
            } else if !path.is_dir() && entry.file_name().to_string_lossy().to_lowercase().ends_with(SUFFIX) {
                found.extend(path.strip_prefix(base).ok().map(|p| p.to_string_lossy().into_owned()));
            }
        }
    }
    found.sort();
    found
}

/// The absolute path without symlinks and `..`; parts that do not exist stay as they are.
pub fn realpath(path: &Path) -> PathBuf {
    let mut at = std::env::current_dir().unwrap_or("/".into());
    for part in path.components() {
        match part {
            Component::RootDir | Component::Prefix(_) => at = "/".into(),
            Component::CurDir => {}
            Component::ParentDir => _ = at.pop(),
            Component::Normal(name) => {
                at.push(name);
                at = at.canonicalize().unwrap_or(at);
            }
        }
    }
    at
}

/// The real path of a file the caller named: a relative name inside base, an absolute path inside one of the roots.
pub fn resolve(file: &str, base: &Path, roots: &[PathBuf]) -> Res<PathBuf> {
    let base = realpath(base);
    let real = realpath(&base.join(file));
    if Path::new(file).is_absolute() {
        if !roots.iter().any(|r| real.starts_with(realpath(r))) {
            return Err(Fail::bad(format!("Path {file} is outside the allowed folders (/media, /share)")));
        }
    } else if !real.starts_with(&base) {
        return Err(Fail::bad(format!("Path {file} is outside the druckwerk media folder")));
    }
    if !real.to_string_lossy().to_lowercase().ends_with(SUFFIX) {
        return Err(Fail::bad(format!("Only {SUFFIX} files can be printed")));
    }
    if !real.is_file() {
        return Err(Fail::bad(format!("File not found: {file}")));
    }
    Ok(real)
}

/// Copy `length` bytes from the stream into base/name after checking them. Returns {file, bytes, sha256}.
pub fn store(base: &Path, name: &str, src: &mut dyn Read, length: u64, overwrite: bool) -> Res<Value> {
    let broken = |e: io::Error| Fail::new(500, e.to_string());
    if !NAME.is_match(name) {
        return Err(Fail::bad("Name must be letters, digits, '._ -' and end in .gcode.3mf."));
    }
    if length == 0 {
        return Err(Fail::new(411, "Content-Length is required."));
    }
    if length > MAX_UPLOAD {
        return Err(Fail::new(413, format!("File too large (limit {MAX_UPLOAD} bytes).")));
    }
    std::fs::create_dir_all(base).map_err(broken)?;
    // In the same folder, so the final rename is atomic.
    let mut part = tempfile::Builder::new().suffix(".part").tempfile_in(base).map_err(broken)?;
    let (mut digest, mut left, mut buffer) = (Sha256::new(), length, vec![0; 1 << 16]);
    while left > 0 {
        let want = buffer.len().min(left as usize);
        let got = src.read(&mut buffer[..want]).unwrap_or(0);
        if got == 0 {
            return Err(Fail::bad("The upload was cut short."));
        }
        digest.update(&buffer[..got]);
        part.write_all(&buffer[..got]).map_err(broken)?;
        left -= got as u64;
    }
    let zip = open(part.path()).map_err(|_| Fail::bad("Body is not a 3MF (zip) file."))?;
    if !is_sliced(&zip) {
        return Err(Fail::bad("The 3MF has no sliced plate (Metadata/plate_N.gcode); export it as .gcode.3mf."));
    }
    let dest = base.join(name);
    if dest.exists() && !overwrite {
        return Err(Fail::conflict("File exists; add ?overwrite=1 to replace it."));
    }
    part.as_file().set_permissions(PermissionsExt::from_mode(0o644)).map_err(broken)?;
    part.persist(&dest).map_err(|e| broken(e.error))?;
    Ok(json!({"file": name, "bytes": length, "sha256": format!("{:x}", digest.finalize())}))
}
