//! Blocking HTTP requests to the daemon, the printer cloud and the plugin download.
use std::io;
use std::sync::LazyLock;
use std::time::Duration;
use ureq::{Agent, Body, http};

/// The other side did not answer. `refused`: the connection was refused, so nothing was sent.
#[derive(Debug)]
pub struct Upstream {
    pub message: String,
    pub refused: bool,
}

impl Upstream {
    pub fn new(message: impl Into<String>) -> Self {
        Upstream { message: message.into(), refused: false }
    }
}

pub struct Answer {
    pub status: u16,
    pub ctype: String,
    pub headers: http::HeaderMap,
    pub body: Vec<u8>,
}

fn agent(direct: bool) -> Agent {
    let config = Agent::config_builder().http_status_as_error(false).max_idle_connections(0); // a daemon restart leaves dead connections behind
    if direct { config.proxy(None).build() } else { config.build() }.into()
}

static DIRECT: LazyLock<Agent> = LazyLock::new(|| agent(true));
static PROXIED: LazyLock<Agent> = LazyLock::new(|| agent(false));

fn failure(e: ureq::Error) -> Upstream {
    let refused = match &e {
        ureq::Error::Io(io) => io.kind() == io::ErrorKind::ConnectionRefused,
        ureq::Error::ConnectionFailed => true,
        _ => false,
    };
    Upstream { message: if refused { "connection refused".into() } else { e.to_string() }, refused }
}

/// Seconds: on the whole call with its body, and until the answer's head.
#[derive(Default)]
struct Limits {
    whole: Option<f64>,
    head: Option<f64>,
}

fn send(
    agent: &Agent,
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
    body: Option<&[u8]>,
    limits: &Limits,
) -> Result<http::Response<Body>, Upstream> {
    let mut request = http::Request::builder().method(method).uri(url).header("Connection", "close");
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let (whole, head) = (limits.whole.map(Duration::from_secs_f64), limits.head.map(Duration::from_secs_f64));
    macro_rules! run {
        ($body:expr) => {
            request.body($body).map_err(ureq::Error::Http).and_then(|r| {
                let config = agent.configure_request(r).timeout_global(whole).timeout_connect(head).timeout_recv_response(head);
                agent.run(config.max_redirects(0).allow_non_standard_methods(true).build())
            })
        };
    }
    match body {
        Some(data) => run!(data),
        None => run!(()),
    }
    .map_err(failure)
}

/// One request with a limit on the whole call; never through a proxy.
pub fn call(method: &str, url: &str, headers: &[(&str, &str)], body: Option<&[u8]>, timeout: f64) -> Result<Answer, Upstream> {
    let limits = Limits { whole: Some(timeout), head: None };
    let mut answer = send(&DIRECT, method, url, headers, body, &limits)?;
    let ctype = answer.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("application/json").to_string();
    let data = answer.body_mut().with_config().limit(u64::MAX).read_to_vec().map_err(failure)?;
    Ok(Answer { status: answer.status().as_u16(), ctype, headers: answer.headers().clone(), body: data })
}

/// A request whose answer the caller passes on while it arrives (a camera stream has no end).
pub fn stream(method: &str, url: &str, headers: &[(&str, &str)], body: Option<&[u8]>) -> Result<http::Response<Body>, Upstream> {
    send(&DIRECT, method, url, headers, body, &Limits { whole: None, head: Some(300.0) })
}

/// A request on the internet that follows no redirect, so a token stays with its host.
pub fn internet(
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
    body: Option<&[u8]>,
    timeout: f64,
) -> Result<http::Response<Body>, Upstream> {
    send(&PROXIED, method, url, headers, body, &Limits { whole: Some(timeout), head: None })
}

/// A GET on the internet that follows no redirect: one could lead into the home network.
pub fn fetch(url: &str, whole: f64) -> Result<http::Response<Body>, String> {
    let limits = Limits { whole: Some(whole), head: Some(60.0) };
    let answer = send(&PROXIED, "GET", url, &[], None, &limits).map_err(|e| e.message)?;
    if answer.status().is_success() { Ok(answer) } else { Err(format!("HTTP {}", answer.status().as_u16())) }
}

/// A GET whose body the caller reads; 60 s without progress end it.
pub fn download(url: &str) -> Result<impl io::Read, String> {
    let wait = Some(Duration::from_secs(60));
    let answer = PROXIED.get(url).config().timeout_connect(wait).timeout_recv_response(wait).build().call().map_err(|e| e.to_string())?;
    if !answer.status().is_success() {
        return Err(format!("HTTP {}", answer.status().as_u16()));
    }
    Ok(answer.into_body().into_reader())
}
