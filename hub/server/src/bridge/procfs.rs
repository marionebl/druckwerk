//! What a daemon process waits on, read from /proc. Read errors give fewer rows, never a failure.
use super::config::cfg;
use std::collections::HashSet;
use std::fs;
use std::path::Path;

pub struct Socket {
    local: String,
    remote: String,
    state: String,
    tx: u64,
    rx: u64,
    retransmits: u64,
    timer: String,
}

/// aarch64 numbers.
fn syscall(number: &str) -> &str {
    match number {
        "22" => "epoll_pwait",
        "63" => "read",
        "64" => "write",
        "72" => "pselect6",
        "73" => "ppoll",
        "98" => "futex",
        "101" => "nanosleep",
        "115" => "clock_nanosleep",
        "202" => "accept",
        "203" => "connect",
        "206" => "sendto",
        "207" => "recvfrom",
        "211" => "sendmsg",
        "212" => "recvmsg",
        other => other,
    }
}

fn tcp_state(code: &str) -> &str {
    match code {
        "01" => "ESTABLISHED",
        "02" => "SYN_SENT",
        "03" => "SYN_RECV",
        "04" => "FIN_WAIT1",
        "05" => "FIN_WAIT2",
        "06" => "TIME_WAIT",
        "07" => "CLOSE",
        "08" => "CLOSE_WAIT",
        "09" => "LAST_ACK",
        "0A" => "LISTEN",
        "0B" => "CLOSING",
        other => other,
    }
}

fn hex(text: &str) -> Option<u64> {
    u64::from_str_radix(text, 16).ok()
}

/// "0100007F:1F90" to "127.0.0.1:8080"; IPv6 stays hex.
fn address(text: &str) -> Option<String> {
    let (host, port) = text.split_once(':')?;
    let host = match (host.len(), u32::from_str_radix(host, 16)) {
        (8, Ok(ip)) => std::net::Ipv4Addr::from(ip.swap_bytes()).to_string(),
        _ => host.to_string(),
    };
    Some(format!("{host}:{}", hex(port)?))
}

fn socket(row: &str, inodes: &HashSet<String>) -> Option<Socket> {
    let f: Vec<&str> = row.split_whitespace().collect();
    if !inodes.contains(*f.get(9)?) {
        return None;
    }
    let (tx, rx) = f[4].split_once(':')?;
    Some(Socket {
        local: address(f[1])?,
        remote: address(f[2])?,
        state: tcp_state(f[3]).to_string(),
        tx: hex(tx)?,
        rx: hex(rx)?,
        retransmits: hex(f[6])?,
        timer: f[5].to_string(),
    })
}

fn sockets(pid: u32, proc: &Path) -> Vec<Socket> {
    let base = proc.join(pid.to_string());
    let links = fs::read_dir(base.join("fd")).into_iter().flatten().flatten().filter_map(|fd| fs::read_link(fd.path()).ok());
    let inodes: HashSet<String> =
        links.filter_map(|l| Some(l.to_str()?.strip_prefix("socket:[")?.strip_suffix(']')?.to_string())).collect();
    let tables = ["tcp", "tcp6"].map(|name| fs::read_to_string(base.join("net").join(name)).unwrap_or_default());
    tables.iter().flat_map(|t| t.lines().skip(1)).filter_map(|row| socket(row, &inodes)).collect()
}

/// Bytes unread on the MQTT sockets that the broker closed. None also when one is still established.
pub fn mqtt_closed(pid: u32, proc: &Path) -> Option<u64> {
    let port = format!(":{}", cfg().mqtt_port);
    let rows: Vec<Socket> = sockets(pid, proc).into_iter().filter(|s| s.remote.ends_with(&port)).collect();
    let mut waiting = rows.iter().filter(|s| s.state == "CLOSE_WAIT").peekable();
    if rows.iter().any(|s| s.state == "ESTABLISHED") || waiting.peek().is_none() {
        return None;
    }
    Some(waiting.map(|s| s.rx).sum())
}

/// Lines that say what each thread of the process waits on and the state of its TCP sockets.
pub fn thread_dump(pid: u32, proc: &Path) -> Vec<String> {
    let tasks = proc.join(pid.to_string()).join("task");
    let mut tids: Vec<String> = match fs::read_dir(&tasks) {
        Ok(dir) => dir.flatten().map(|d| d.file_name().to_string_lossy().into_owned()).collect(),
        Err(e) => return vec![format!("thread dump failed: {e}")],
    };
    tids.sort_by_key(|t| (t.len(), t.clone()));
    let mut groups: Vec<([String; 4], Vec<String>)> = vec![];
    for tid in tids {
        let read = |name: &str| fs::read_to_string(tasks.join(&tid).join(name)).ok().map(|t| t.trim().to_string());
        let first = |text: String| text.split_whitespace().next().map(str::to_string);
        let unknown = || "?".to_string();
        let row = [
            read("comm").unwrap_or_else(unknown),
            read("stat").and_then(|s| first(s.rsplit(')').next()?.to_string())).unwrap_or_else(unknown),
            read("wchan").map(|w| if w.is_empty() { "0".into() } else { w }).unwrap_or_else(unknown),
            read("syscall").and_then(first).map(|n| syscall(&n).to_string()).unwrap_or_else(unknown),
        ];
        match groups.iter_mut().find(|(r, _)| *r == row) {
            Some((_, ids)) => ids.push(tid),
            None => groups.push((row, vec![tid])),
        }
    }
    let threads = groups.iter().map(|([comm, state, wchan, call], ids)| {
        let more = if ids.len() > 1 { "..." } else { "" };
        format!("thread x{} tid={}{more} comm={comm} state={state} wchan={wchan} syscall={call}", ids.len(), ids[0])
    });
    let tcp = sockets(pid, proc).into_iter().map(|s| {
        format!(
            "tcp {} -> {} {} tx_queue={} rx_queue={} retransmits={} timer={}",
            s.local, s.remote, s.state, s.tx, s.rx, s.retransmits, s.timer
        )
    });
    threads.chain(tcp).take(60).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn write(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    /// A fake /proc/42 with sockets to 192.168.0.1:8883; each is (state, bytes unread).
    fn fake(socks: &[(&str, u32)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("42");
        for (tid, comm, call) in [("42", "main", "98 0x1 0x80"), ("43", "mqtt", "73 0x2")] {
            let t = base.join("task").join(tid);
            write(&t.join("comm"), &format!("{comm}\n"));
            write(&t.join("stat"), &format!("{tid} ({comm}) S 1 1\n"));
            write(&t.join("wchan"), "0\n");
            write(&t.join("syscall"), &format!("{call}\n"));
        }
        fs::create_dir_all(base.join("fd")).unwrap();
        symlink("/dev/null", base.join("fd/99")).unwrap();
        let mut table = "  sl  local_address rem_address   st\n   0: 0100007F:1F90 00000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 111 1\n".to_string();
        for (i, (state, rx)) in socks.iter().enumerate() {
            symlink(format!("socket:[{}]", 700 + i), base.join("fd").join((3 + i).to_string())).unwrap();
            table +=
                &format!("   1: 0A00000A:C350 0100A8C0:22B3 {state} 00001F40:{rx:08X} 01:00000064 00000005  1000        0 {} 2\n", 700 + i);
        }
        write(&base.join("net/tcp"), &table);
        dir
    }

    #[test]
    fn thread_dump_reads_threads_and_sockets() {
        let dir = fake(&[("01", 0)]);
        assert_eq!(
            thread_dump(42, dir.path()),
            [
                "thread x1 tid=42 comm=main state=S wchan=0 syscall=futex",
                "thread x1 tid=43 comm=mqtt state=S wchan=0 syscall=ppoll",
                "tcp 10.0.0.10:50000 -> 192.168.0.1:8883 ESTABLISHED tx_queue=8000 rx_queue=0 retransmits=5 timer=01:00000064",
            ]
        );
    }

    #[test]
    fn a_missing_process_is_one_line_and_not_closed() {
        let dir = tempfile::tempdir().unwrap();
        assert!(thread_dump(1, dir.path())[0].starts_with("thread dump failed"));
        assert_eq!(mqtt_closed(1, dir.path()), None);
    }

    #[test]
    fn only_closed_sockets_without_an_established_one_count() {
        assert_eq!(mqtt_closed(42, fake(&[("08", 3600)]).path()), Some(3600));
        assert_eq!(mqtt_closed(42, fake(&[("08", 10), ("01", 0)]).path()), None);
        assert_eq!(mqtt_closed(42, fake(&[("01", 0)]).path()), None);
    }
}
