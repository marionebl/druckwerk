//! Settings from the environment (DW_*), read once.
use crate::externals;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::LazyLock;

pub struct Config {
    pub data: PathBuf,
    pub host: String,
    pub port: u16,
    pub api_base: String,
    pub daemon_host: String,
    pub daemon_port_base: u16,
    pub cert: PathBuf,
    pub daemon_cmd: Vec<String>,
    pub backoff: (f64, f64),
    /// Seconds between monitor ticks.
    pub sample: f64,
    /// A camera timeout alone does not restart a daemon: the printer is asked for a full report first and gets this long.
    /// An idle printer sends no status by itself, so an old status proves nothing.
    pub probe_wait: f64,
    pub health_bad: f64,
    /// Camera URL timeouts are common in the first minutes after a daemon login.
    pub start_grace: f64,
    /// A daemon that ignores SIGTERM this long is killed.
    pub term_wait: f64,
    pub restart_backoff: f64,
    pub suspect_ttl: f64,
    pub status_cache: f64,
    /// Under the hub's 10 s, so the hub gets our answer and not its own timeout.
    pub status_timeout: f64,
    pub status_stale: f64,
    /// A printer whose status fails this long is probed like after a camera timeout.
    pub status_dead: f64,
    /// The plugin stops reading its MQTT socket now and then and never recovers after the broker closed it.
    pub mqtt_port: u16,
    pub mqtt_closed: f64,
    pub mqtt_gap: f64,
    /// The app waits 300 s, so the bridge answers first.
    pub print_timeout: f64,
    pub fresh_wait: f64,
    pub retry_window: f64,
    pub live_idle: f64,
    pub live_stall: f64,
    /// Keep one live upstream per printer open: a viewer gets frames at once, and stills come from it.
    pub live_keep: bool,
    pub keep_tick: f64,
    pub keep_backoff: (f64, f64),
    pub worker_stall: f64,
    pub snapshot_cache: f64,
}

pub fn var(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

fn text(name: &str, default: &str) -> String {
    var(name).unwrap_or_else(|| default.to_string())
}

pub fn num<T: std::str::FromStr>(name: &str, default: T) -> T {
    match var(name) {
        Some(v) => v.trim().parse().unwrap_or_else(|_| panic!("{name} is not a valid number: {v}")),
        None => default,
    }
}

impl Config {
    fn from_env() -> Self {
        Config {
            data: text("DW_DATA", "/data").into(),
            host: text("DW_HOST", "0.0.0.0"),
            port: num("DW_PORT", 8098),
            api_base: text("DW_API_BASE", externals::CLOUD_API_BASE),
            daemon_host: text("DW_DAEMON_HOST", "127.0.0.1"),
            daemon_port_base: num("DW_DAEMON_PORT_BASE", 8765),
            cert: text("DW_CERT", "/opt/bridge/slicer_base64.cer").into(),
            daemon_cmd: shell_words::split(&text("DW_DAEMON_CMD", "/bridge.sh")).expect("DW_DAEMON_CMD has an open quote"),
            backoff: (num("DW_BACKOFF_MIN", 5.0), num("DW_BACKOFF_MAX", 60.0)),
            sample: num("DW_STATUS_SAMPLE", 5.0),
            probe_wait: num("DW_PROBE_WAIT", 15.0),
            health_bad: num("DW_HEALTH_BAD", 60.0),
            start_grace: num("DW_START_GRACE", 180.0),
            term_wait: num("DW_TERM_WAIT", 10.0),
            restart_backoff: num("DW_RESTART_BACKOFF", 300.0),
            suspect_ttl: num("DW_SUSPECT_TTL", 600.0),
            status_cache: num("DW_STATUS_CACHE", 5.0),
            status_timeout: num("DW_STATUS_TIMEOUT", 8.0),
            status_stale: num("DW_STATUS_STALE", 600.0),
            status_dead: num("DW_STATUS_DEAD", 120.0),
            mqtt_port: num("DW_MQTT_PORT", 8883),
            mqtt_closed: num("DW_MQTT_CLOSED", 15.0),
            mqtt_gap: num("DW_MQTT_GAP", 60.0),
            print_timeout: num("DW_PRINT_TIMEOUT", 280.0),
            fresh_wait: num("DW_FRESH_WAIT", 30.0),
            retry_window: num("DW_RETRY_WINDOW", 60.0),
            live_idle: num("DW_LIVE_IDLE", 90.0),
            live_stall: num("DW_LIVE_STALL", 2.0),
            live_keep: text("DW_LIVE_KEEP", "1") == "1",
            keep_tick: num("DW_KEEP_TICK", 5.0),
            keep_backoff: (num("DW_KEEP_BACKOFF_MIN", 5.0), num("DW_KEEP_BACKOFF_MAX", 120.0)),
            worker_stall: num("DW_WORKER_STALL", 90.0),
            snapshot_cache: num("DW_SNAPSHOT_CACHE", 30.0),
        }
    }

    pub fn accounts(&self) -> PathBuf {
        self.data.join("accounts")
    }
}

pub fn cfg() -> &'static Config {
    static CONFIG: LazyLock<Config> = LazyLock::new(Config::from_env);
    &CONFIG
}

/// A command without SUPERVISOR_TOKEN and the app's other variables: the plugin and ffmpeg must not see them.
pub fn clean_command(program: &str) -> Command {
    let mut command = Command::new(program);
    command.env_clear();
    command.envs(["PATH", "HOME", "LANG", "TZ"].into_iter().filter_map(|k| Some((k, std::env::var_os(k)?))));
    command
}

/// The daemon program with `args`, in the home dir of an account.
pub fn daemon_command(args: &[&str], home: &Path) -> Command {
    let cmd = &cfg().daemon_cmd;
    let mut command = clean_command(&cmd[0]);
    command.args(&cmd[1..]).args(args).env("HOME", home);
    command
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_print_start_ends_before_the_apps_own_300_s_timeout() {
        assert_eq!(super::cfg().print_timeout, 280.0);
    }
}
