//! What this process and the helpers it started (lftp, ssh) are using, read
//! from `/proc`. For `seedsync benchmark`.

use std::time::Duration;

/// SSH connections that this process and its helpers (lftp, ssh) have open
/// right now to `port`: established TCP sockets from the kernel's tables
/// whose socket belongs to one of those processes.
pub fn open_connections(port: u16) -> usize {
    let ours = our_sockets();
    let want = format!(":{port:04X}");
    ["/proc/net/tcp", "/proc/net/tcp6"]
        .iter()
        .filter_map(|p| std::fs::read_to_string(p).ok())
        .map(|table| {
            table
                .lines()
                .skip(1)
                .filter(|line| {
                    let f: Vec<&str> = line.split_whitespace().collect();
                    // Field 2 is the remote address, 3 the state (01 is
                    // established) and 9 the socket's inode.
                    f.get(2).is_some_and(|r| r.ends_with(&want))
                        && f.get(3) == Some(&"01")
                        && f.get(9)
                            .and_then(|i| i.parse::<u64>().ok())
                            .is_some_and(|i| ours.contains(&i))
                })
                .count()
        })
        .sum()
}

/// Socket inodes held by this process and everything it started.
fn our_sockets() -> std::collections::HashSet<u64> {
    let me = std::process::id();
    let mut parent: std::collections::HashMap<u32, u32> = std::collections::HashMap::new();
    if let Ok(dir) = std::fs::read_dir("/proc") {
        for entry in dir.flatten() {
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|n| n.parse::<u32>().ok())
            else {
                continue;
            };
            let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
                continue;
            };
            // After the name: state, then the parent's pid.
            if let Some(ppid) = stat
                .rsplit_once(')')
                .and_then(|(_, rest)| rest.split_whitespace().nth(1))
                .and_then(|p| p.parse().ok())
            {
                parent.insert(pid, ppid);
            }
        }
    }
    let ours = |mut pid: u32| {
        for _ in 0..64 {
            if pid == me {
                return true;
            }
            match parent.get(&pid) {
                Some(&p) if p != 0 => pid = p,
                _ => return false,
            }
        }
        false
    };
    let mut sockets = std::collections::HashSet::new();
    for &pid in parent.keys().filter(|p| ours(**p)) {
        let Ok(fds) = std::fs::read_dir(format!("/proc/{pid}/fd")) else {
            continue;
        };
        for fd in fds.flatten() {
            if let Ok(target) = std::fs::read_link(fd.path())
                && let Some(inode) = target
                    .to_str()
                    .and_then(|t| t.strip_prefix("socket:["))
                    .and_then(|t| t.strip_suffix(']'))
                    .and_then(|t| t.parse().ok())
            {
                sockets.insert(inode);
            }
        }
    }
    sockets
}

/// CPU time used so far by this process and its finished children (lftp,
/// ssh), from /proc/self/stat in ticks of 1/100 s (USER_HZ on Linux).
pub fn cpu_time() -> Duration {
    let Ok(stat) = std::fs::read_to_string("/proc/self/stat") else {
        return Duration::ZERO;
    };
    let Some((_, rest)) = stat.rsplit_once(')') else {
        return Duration::ZERO;
    };
    // After the name, fields start at 3 (state); utime, stime, cutime and
    // cstime are fields 14 to 17.
    let f: Vec<&str> = rest.split_whitespace().collect();
    let ticks: u64 = (11..15)
        .filter_map(|i| f.get(i).and_then(|v| v.parse::<u64>().ok()))
        .sum();
    Duration::from_millis(ticks * 10)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn cpu_time_counts_up() {
        let before = cpu_time();
        let mut x = 0u64;
        let start = Instant::now();
        while start.elapsed() < Duration::from_millis(300) {
            x = std::hint::black_box(x.wrapping_add(1));
        }
        assert!(cpu_time() > before, "{x}");
    }

    #[test]
    fn open_connections_sees_an_established_link() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let before = open_connections(port);
        let _client = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        let _server = listener.accept().unwrap();
        // Only the client side has `port` as its remote end.
        assert_eq!(open_connections(port), before + 1);
    }
}
