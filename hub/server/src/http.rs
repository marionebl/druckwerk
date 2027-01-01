//! A small HTTP/1.0 server: one thread and one request per connection, and streamed answers.
use crate::py;
use serde_json::Value;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{IpAddr, Shutdown, TcpListener, TcpStream};
use std::sync::Arc;
use std::time::Duration;

const LINE_MAX: u64 = 65536;
const HEADERS_MAX: usize = 100;
pub const JSON: &str = "application/json";

/// A full answer, or `Done` when the handler wrote to the connection itself.
pub enum Reply {
    Full { status: u16, ctype: String, body: Vec<u8>, headers: Vec<(&'static str, String)> },
    Done,
}

impl Reply {
    pub fn bytes(status: u16, body: impl Into<Vec<u8>>, ctype: impl Into<String>) -> Self {
        Reply::Full { status, ctype: ctype.into(), body: body.into(), headers: vec![] }
    }

    pub fn json(status: u16, value: Value) -> Self {
        Reply::bytes(status, py::dumps(&value), JSON)
    }

    pub fn error(status: u16, text: impl Into<String>) -> Self {
        Reply::json(status, serde_json::json!({"error": text.into()}))
    }

    pub fn header(mut self, name: &'static str, value: String) -> Self {
        if let Reply::Full { headers, .. } = &mut self {
            headers.push((name, value));
        }
        self
    }
}

pub struct Conn {
    pub method: String,
    pub path: String,
    pub query: String,
    pub headers: Vec<(String, String)>,
    pub peer: IpAddr,
    reader: BufReader<TcpStream>,
    /// Body bytes that nobody has read yet.
    left: u64,
}

impl Conn {
    /// None when the client closed or sent no HTTP request.
    fn accept(stream: TcpStream) -> io::Result<Option<Conn>> {
        let peer = stream.peer_addr()?.ip();
        let mut reader = BufReader::new(stream);
        let line = head_line(&mut reader)?;
        let mut words = line.split_whitespace();
        let (Some(method), Some(target)) = (words.next(), words.next()) else { return Ok(None) };
        let (path, query) = target.split_once('?').unwrap_or((target, ""));
        let path = if path.starts_with("//") { format!("/{}", path.trim_start_matches('/')) } else { path.to_string() };
        let mut conn = Conn { method: method.into(), path, query: query.into(), headers: vec![], peer, reader, left: 0 };
        loop {
            let line = head_line(&mut conn.reader)?;
            if line.is_empty() {
                conn.left = conn.content_length().unwrap_or(0);
                return Ok(Some(conn));
            }
            if conn.headers.len() == HEADERS_MAX {
                return Err(io::Error::other("too many headers"));
            }
            let (name, value) = line.split_once(':').unwrap_or((&line, ""));
            conn.headers.push((name.trim().into(), value.trim().into()));
        }
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }

    /// A missing header is 0. A negative or non-numeric value is refused: the body has no known end then.
    pub fn content_length(&self) -> Result<u64, String> {
        let raw = self.header("Content-Length").filter(|v| !v.is_empty()).unwrap_or("0");
        let digits = raw.bytes().all(|b| b.is_ascii_digit());
        digits.then(|| raw.parse().ok()).flatten().ok_or_else(|| "Content-Length must be a non-negative integer.".into())
    }

    pub fn body(&mut self, length: u64) -> io::Result<Vec<u8>> {
        let mut data = Vec::new();
        self.take(length).read_to_end(&mut data)?;
        Ok(data)
    }

    /// Read what is left of the body, up to `most`: a client that still sends sees a reset connection, not the answer.
    pub fn drain(&mut self, most: u64) {
        _ = io::copy(&mut self.take(most), &mut io::sink());
    }

    /// The first value of a query key, decoded; "" when it is missing.
    pub fn query(&self, key: &str) -> String {
        let hit = self.query.split('&').filter_map(|p| p.split_once('=')).find(|(k, v)| unquote_plus(k) == key && !v.is_empty());
        hit.map(|(_, v)| unquote_plus(v)).unwrap_or_default()
    }

    pub fn start(&self, status: u16, headers: &[(&str, String)]) -> io::Result<()> {
        self.write(&head(status, headers))
    }

    pub fn write(&self, data: &[u8]) -> io::Result<()> {
        self.reader.get_ref().write_all(data)
    }

    fn send(&self, status: u16, ctype: &str, body: &[u8], extra: Vec<(&str, String)>) -> io::Result<()> {
        let mut headers = vec![("Content-Type", ctype.to_string()), ("Content-Length", body.len().to_string())];
        if !extra.iter().any(|(name, _)| *name == "Cache-Control") {
            headers.push(("Cache-Control", "no-store".to_string()));
        }
        headers.extend(extra);
        self.start(status, &headers)?;
        self.write(body)
    }
}

impl Read for Conn {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let most = buffer.len().min(usize::try_from(self.left).unwrap_or(usize::MAX));
        if most == 0 {
            return Ok(0); // a BufReader waits for the client even when asked for nothing
        }
        let n = self.reader.read(&mut buffer[..most])?;
        self.left -= n as u64;
        Ok(n)
    }
}

fn head(status: u16, headers: &[(&str, String)]) -> Vec<u8> {
    let reason = ureq::http::StatusCode::from_u16(status).ok().and_then(|s| s.canonical_reason()).unwrap_or("");
    let mut out = format!("HTTP/1.0 {status} {reason}\r\n");
    for (name, value) in headers {
        // A line break in a value would start a new header.
        out += &format!("{name}: {}\r\n", value.replace(['\r', '\n'], " "));
    }
    (out + "\r\n").into_bytes()
}

fn head_line(reader: &mut impl BufRead) -> io::Result<String> {
    let mut line = Vec::new();
    let n = reader.take(LINE_MAX).read_until(b'\n', &mut line)?;
    if n as u64 == LINE_MAX {
        return Err(io::Error::other("header line too long"));
    }
    Ok(String::from_utf8_lossy(&line).trim_end_matches(['\r', '\n']).to_string())
}

/// %XX decoded; a broken escape stays as it is.
pub fn unquote(text: &str) -> String {
    let (raw, mut out, mut i) = (text.as_bytes(), Vec::new(), 0);
    while i < raw.len() {
        let hex = (raw[i] == b'%').then(|| raw.get(i + 1..i + 3)).flatten();
        let byte = hex
            .filter(|h| h.iter().all(u8::is_ascii_hexdigit))
            .and_then(|h| std::str::from_utf8(h).ok())
            .and_then(|h| u8::from_str_radix(h, 16).ok());
        out.push(byte.unwrap_or(raw[i]));
        i += if byte.is_some() { 3 } else { 1 };
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// %XX for everything but letters, digits and `_.-~/`.
pub fn quote(text: &str) -> String {
    let safe = |b: u8| b.is_ascii_alphanumeric() || b"_.-~/".contains(&b);
    text.bytes().map(|b| if safe(b) { char::from(b).to_string() } else { format!("%{b:02X}") }).collect()
}

fn unquote_plus(text: &str) -> String {
    unquote(&text.replace('+', " "))
}

pub type Handler = dyn Fn(&mut Conn) -> Reply + Send + Sync;
pub type Log = dyn Fn(&str) + Send + Sync;

/// Serves until the process ends. `timeout`: a client that stops reading or sending must not hold a thread.
pub fn serve(listener: TcpListener, timeout: Duration, handler: Arc<Handler>, log: Arc<Log>) {
    for stream in listener.incoming() {
        let stream = match stream {
            Ok(s) => s,
            Err(e) => {
                log(&format!("accept: {e}"));
                std::thread::sleep(Duration::from_millis(100)); // out of file handles: do not spin
                continue;
            }
        };
        let (handler, logger) = (handler.clone(), log.clone());
        let spawned = std::thread::Builder::new().spawn(move || {
            let _ = stream.set_read_timeout(Some(timeout));
            let _ = stream.set_write_timeout(Some(timeout));
            let _ = stream.set_nodelay(true);
            let Ok(Some(mut conn)) = Conn::accept(stream) else { return };
            answer(&mut conn, &*handler, &*logger);
            let _ = conn.reader.get_ref().shutdown(Shutdown::Write);
        });
        if let Err(e) = spawned {
            log(&format!("cannot start a thread: {e}"));
        }
    }
}

fn answer(conn: &mut Conn, handler: &Handler, log: &Log) {
    let reply = match conn.method.as_str() {
        "GET" | "POST" | "PUT" | "DELETE" => {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| handler(conn))).unwrap_or_else(|_| Reply::error(500, "internal error"))
        }
        _ => Reply::error(501, "unsupported method"),
    };
    let Reply::Full { status, ctype, body, headers } = reply else { return };
    if conn.send(status, &ctype, &body, headers).is_err() {
        log(&format!("client went away: {} {}", conn.method, conn.path)); // no query: it may hold private values
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unquote_keeps_broken_escapes() {
        assert_eq!(unquote("a%20b%2Fc%zz%4"), "a b/c%zz%4");
        assert_eq!(unquote("%C3%BC%+1"), "ü%+1");
    }

    #[test]
    fn a_header_value_cannot_add_a_header() {
        let out = String::from_utf8(head(200, &[("X", "a\r\nY: b".into())])).unwrap();
        assert_eq!(out, "HTTP/1.0 200 OK\r\nX: a  Y: b\r\n\r\n");
    }
}
