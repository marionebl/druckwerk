//! Blocking HTTP requests to the daemon, the printer cloud and the plugin download.
use std::io;
use std::sync::LazyLock;
use std::time::Duration;
use ureq::Agent;
use ureq::http;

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

/// One request with a limit on the whole call; never through a proxy.
pub fn call(method: &str, url: &str, headers: &[(&str, &str)], body: Option<&[u8]>, timeout: f64) -> Result<Answer, Upstream> {
    let mut request = http::Request::builder().method(method).uri(url).header("Connection", "close");
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let run = |agent: &Agent| {
        let limit = Some(Duration::from_secs_f64(timeout));
        let built = |e: http::Error| ureq::Error::Http(e);
        match body {
            Some(data) => {
                let r = request.body(data).map_err(built)?;
                agent.run(agent.configure_request(r).timeout_global(limit).allow_non_standard_methods(true).build())
            }
            None => {
                let r = request.body(()).map_err(built)?;
                agent.run(agent.configure_request(r).timeout_global(limit).build())
            }
        }
    };
    let mut answer = run(&DIRECT).map_err(failure)?;
    let ctype = answer.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("application/json").to_string();
    let data = answer.body_mut().with_config().limit(u64::MAX).read_to_vec().map_err(failure)?;
    Ok(Answer { status: answer.status().as_u16(), ctype, body: data })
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
