//! The few GitHub API calls that the plates inbox and the shared printers need.
use super::fail::{Fail, Res};
use crate::client;
use crate::http::quote;
use crate::py::text;
use base64::{Engine, prelude::BASE64_STANDARD};
use serde_json::{Value, json};
use std::io::Read;

pub const API: &str = "https://api.github.com";
const JSON: &str = "application/vnd.github+json";
pub const RAW: &str = "application/vnd.github.raw+json";

/// One repository with its token. Error texts are safe to show: they do not hold the token. The status is GitHub's.
pub struct Repo<'a> {
    pub api: &'a str,
    pub name: &'a str,
    pub token: &'a str,
}

impl Repo<'_> {
    fn open(&self, method: &str, path: &str, accept: &str, body: Option<&Value>, timeout: f64) -> Res<impl Read + use<>> {
        let tail = if path.is_empty() { String::new() } else { format!("/{}", quote(path)) };
        let url = format!("{}/repos/{}{tail}", self.api, self.name);
        let bearer = format!("Bearer {}", self.token);
        let headers = [
            ("Authorization", bearer.as_str()),
            ("Accept", accept),
            ("X-GitHub-Api-Version", "2022-11-28"),
            ("User-Agent", "druckwerk"),
            ("Content-Type", "application/json"),
        ];
        let data = body.map(|b| b.to_string());
        let answer = client::internet(method, &url, &headers, data.as_deref().map(str::as_bytes), timeout)
            .map_err(|e| Fail::new(502, format!("GitHub not reachable: {}", e.message)))?;
        let status = answer.status().as_u16();
        if !answer.status().is_success() {
            let what = if path.is_empty() { self.name } else { path };
            return Err(Fail::new(status, format!("GitHub answered {status} for {method} {what}")));
        }
        Ok(answer.into_body().into_reader())
    }

    pub fn call(&self, method: &str, path: &str, body: Option<&Value>) -> Res<Value> {
        let mut raw = Vec::new();
        let lost = |e: std::io::Error| Fail::new(502, format!("GitHub not reachable: {e}"));
        self.open(method, path, JSON, body, 60.0)?.read_to_end(&mut raw).map_err(lost)?;
        if raw.is_empty() { Ok(Value::Null) } else { serde_json::from_slice(&raw).map_err(|e| Fail::new(502, e.to_string())) }
    }

    /// A file's or folder's entry; null when the path does not exist.
    pub fn contents(&self, path: &str) -> Res<Value> {
        none_if_missing(self.call("GET", &format!("contents/{path}"), None), Value::Null)
    }

    pub fn list(&self, path: &str) -> Res<Vec<Value>> {
        Ok(self.contents(path)?.as_array().cloned().unwrap_or_default())
    }

    /// A small file's bytes; None when it does not exist.
    pub fn file(&self, path: &str) -> Res<Option<Vec<u8>>> {
        let read = self.open("GET", &format!("contents/{path}"), RAW, None, 60.0).and_then(|r| {
            let mut raw = Vec::new();
            r.take(16 << 20).read_to_end(&mut raw).map_err(|e| Fail::new(502, e.to_string()))?;
            Ok(Some(raw))
        });
        none_if_missing(read, None)
    }

    /// The bytes of a blob. The blobs API serves up to 100 MB, which the contents API does not.
    pub fn blob(&self, sha: &Value) -> Res<impl Read + use<>> {
        self.open("GET", &format!("git/blobs/{}", text(sha)), RAW, None, 120.0)
    }

    pub fn put(&self, path: &str, message: &str, data: &[u8], sha: &Value) -> Res<Value> {
        let mut body = json!({"message": message, "content": BASE64_STANDARD.encode(data)});
        if sha.is_string() {
            body["sha"] = sha.clone();
        }
        Ok(self.call("PUT", &format!("contents/{path}"), Some(&body))?["content"]["sha"].take())
    }

    pub fn delete(&self, entry: &Value) -> Res<()> {
        let path = text(&entry["path"]);
        let body = json!({"message": format!("Druckwerk took {path}"), "sha": entry["sha"]});
        self.call("DELETE", &format!("contents/{path}"), Some(&body)).map(|_| ())
    }

    /// Several files in one commit. When the branch moved in between, the same tree is built on the new head.
    pub fn commit(&self, files: &[(String, Vec<u8>)], message: &str) -> Res<()> {
        let mut tree = Vec::new();
        for (path, data) in files {
            let blob = self.call("POST", "git/blobs", Some(&json!({"content": BASE64_STANDARD.encode(data), "encoding": "base64"})))?;
            tree.push(json!({"path": path, "mode": "100644", "type": "blob", "sha": blob["sha"]}));
        }
        let branch = text(&self.call("GET", "", None)?["default_branch"]);
        for _ in 0..5 {
            let head = self.call("GET", &format!("git/ref/heads/{branch}"), None)?["object"]["sha"].take();
            let base = self.call("GET", &format!("git/commits/{}", text(&head)), None)?["tree"]["sha"].take();
            let made = self.call("POST", "git/trees", Some(&json!({"base_tree": base, "tree": tree})))?;
            let commit = json!({"message": message, "tree": made["sha"], "parents": [head]});
            let commit = self.call("POST", "git/commits", Some(&commit))?;
            match self.call("PATCH", &format!("git/refs/heads/{branch}"), Some(&json!({"sha": commit["sha"]}))) {
                Ok(_) => return Ok(()),
                Err(e) if e.status == 422 => {}
                Err(e) => return Err(e),
            }
        }
        Err(Fail::new(502, "GitHub kept moving the branch; try again"))
    }
}

fn none_if_missing<T>(answer: Res<T>, none: T) -> Res<T> {
    match answer {
        Err(e) if e.status == 404 => Ok(none),
        other => other,
    }
}
