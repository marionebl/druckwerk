//! The shared queue (hub/SHARED_QUEUE.md): signatures, pairing codes and the other installs that may send jobs here.
//!
//! The HMAC key is the secret text as it stands in the pairing code, so both sides need no decoding step.
use super::fail::{Fail, Res};
use super::queue::random;
use super::store::{read_json, wall, write_json};
use crate::py::str_or;
use crate::sync::Locked;
use base64::{Engine, prelude::BASE64_URL_SAFE_NO_PAD};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

const PREFIX: &str = "dwpeer1.";

pub fn new_secret() -> String {
    BASE64_URL_SAFE_NO_PAD.encode(random(32))
}

/// "owner/name" with the characters that GitHub allows.
pub fn is_repo(repo: &str) -> bool {
    let part = |p: &str| !p.is_empty() && p.chars().all(|c| c.is_ascii_alphanumeric() || "_.-".contains(c));
    repo.split_once('/').is_some_and(|(owner, name)| part(owner) && part(name))
}

fn is_peer_id(peer: &str) -> bool {
    (1..=32).contains(&peer.len()) && peer.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

pub fn encode_code(repo: &str, host: &str, peer: &str, secret: &str) -> String {
    let code = json!({"repo": repo, "host": host, "peer": peer, "secret": secret});
    format!("{PREFIX}{}", BASE64_URL_SAFE_NO_PAD.encode(code.to_string()))
}

/// {"repo", "host", "peer", "secret"} from a pairing code.
pub fn decode_code(code: &Value) -> Res<Value> {
    let code = str_or(code, "");
    let read = || {
        let raw = BASE64_URL_SAFE_NO_PAD.decode(code.trim().strip_prefix(PREFIX)?.trim_end_matches('=')).ok()?;
        let d: Value = serde_json::from_slice(&raw).ok()?;
        let (repo, host, peer, secret) = (d["repo"].as_str()?, d["host"].as_str()?, d["peer"].as_str()?, d["secret"].as_str()?);
        let fine = is_repo(repo) && is_peer_id(peer) && !secret.is_empty();
        fine.then(|| json!({"repo": repo, "host": host, "peer": peer, "secret": secret}))
    };
    read().ok_or_else(|| Fail::bad("not a valid Druckwerk pairing code"))
}

/// The signed text: the fields joined with a line break, so a field may not contain one.
fn message(fields: &[&str]) -> Res<String> {
    if fields.iter().any(|f| f.contains('\n')) {
        return Err(Fail::bad("a signed field cannot contain a line break"));
    }
    Ok(fields.join("\n"))
}

pub fn plate_message(peer: &str, folder: &str, file: &str, sha256: &str, printer: &str, name: &str) -> Res<String> {
    message(&["plate", peer, folder, file, sha256, printer, name])
}

pub fn request_message(peer: &str, id: &str, action: &str, job: &str, position: &Value, at: i64) -> Res<String> {
    let position = if position.is_null() { String::new() } else { crate::py::text(position) };
    message(&["request", peer, id, action, job, &position, &at.to_string()])
}

/// HMAC-SHA256 in hex.
pub fn sign(secret: &str, message: &str) -> String {
    let mut key = [0u8; 64];
    if secret.len() > 64 {
        key[..32].copy_from_slice(&Sha256::digest(secret));
    } else {
        key[..secret.len()].copy_from_slice(secret.as_bytes());
    }
    let pad = |byte: u8| key.map(|k| k ^ byte);
    let inner = Sha256::new().chain_update(pad(0x36)).chain_update(message).finalize();
    format!("{:x}", Sha256::new().chain_update(pad(0x5c)).chain_update(inner).finalize())
}

/// Compares without an early end, so the time says nothing about the secret.
pub fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0, |d, (x, y)| d | (x ^ y)) == 0
}

pub fn verify(secret: &str, message: &str, signature: &str) -> bool {
    same(&sign(secret, message), signature)
}

pub struct Peers {
    path: PathBuf,
    items: Mutex<Vec<Value>>,
}

impl Peers {
    pub fn new(data: &Path) -> io::Result<Self> {
        let path = data.join("peers.json");
        let items = read_json(&path, json!([]))?.as_array().cloned().unwrap_or_default();
        Ok(Peers { path, items: Mutex::new(items) })
    }

    pub fn all(&self) -> Vec<Value> {
        self.items.get().clone()
    }

    pub fn find(&self, peer: &str) -> Option<Value> {
        self.items.get().iter().find(|p| p["peer"] == peer).cloned()
    }

    pub fn add(&self, name: &Value) -> Res<Value> {
        let name = str_or(name, "").trim().to_string();
        let words = name.to_lowercase();
        let words: Vec<&str> = words.split(|c: char| !(c.is_ascii_lowercase() || c.is_ascii_digit())).filter(|w| !w.is_empty()).collect();
        let peer: String = words.join("-").chars().take(32).collect();
        let peer = peer.trim_matches('-');
        if !(1..=40).contains(&name.chars().count()) || !is_peer_id(peer) {
            return Err(Fail::bad("name must be 1 to 40 characters with a letter or digit in it"));
        }
        let mut items = self.items.get();
        if items.iter().any(|p| p["peer"] == peer) {
            return Err(Fail::bad("a peer with this name exists"));
        }
        let item = json!({"peer": peer, "name": name, "secret": new_secret(), "created_at": wall() as i64});
        items.push(item.clone());
        write_json(&self.path, &json!(*items))?;
        Ok(item)
    }

    pub fn remove(&self, peer: &str) -> Res<()> {
        let mut items = self.items.get();
        let before = items.len();
        items.retain(|p| p["peer"] != peer);
        if items.len() == before {
            return Err(Fail::missing("no such peer"));
        }
        Ok(write_json(&self.path, &json!(*items))?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signs_like_hmac_sha256() {
        // RFC 4231, test case 2.
        let want = "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843";
        assert_eq!(sign("Jefe", "what do ya want for nothing?"), want);
    }

    #[test]
    fn a_code_survives_the_round_trip() {
        let code = encode_code("o/r", "Häus", "ben", "s");
        assert_eq!(decode_code(&json!(code)).unwrap(), json!({"repo": "o/r", "host": "Häus", "peer": "ben", "secret": "s"}));
        assert!(decode_code(&json!("dwpeer1.zz")).is_err());
    }
}
