//! Guards against DNS rebinding: a web page on some other site that makes
//! its own domain name point at this machine, then talks to the API as if
//! it were the same site. Browsers always send the name they used in the
//! `Host` header, so requests for names SeedSync was not opened by are
//! refused (HTTP 421).
//!
//! The same rule as Transmission's fix for CVE-2018-5702 and Syncthing's
//! host check: IP addresses and `localhost` always work. Names an attacker
//! can't point at a public site also work: single-label LAN names
//! (`tower`) and the local-only suffixes `.local`, `.lan`, `.home.arpa` and
//! `.internal`. Anything else, such as a reverse proxy's public name, has
//! to be listed in the `allowed_hosts` setting.

use std::net::IpAddr;
use std::sync::{Arc, RwLock};

/// Suffixes that only resolve on the local network.
const LOCAL_SUFFIXES: [&str; 5] = [".localhost", ".local", ".lan", ".home.arpa", ".internal"];

/// The extra names the web UI answers to, from the `allowed_hosts` setting.
/// Cheap to clone; updated when the setting is saved.
#[derive(Debug, Clone, Default)]
pub struct HostCheck(Arc<RwLock<Vec<String>>>);

impl HostCheck {
    /// A check that also allows the names in `setting` (comma- or
    /// space-separated).
    pub fn new(setting: &str) -> Self {
        let check = Self::default();
        check.set(setting);
        check
    }

    /// Replaces the extra names.
    pub fn set(&self, setting: &str) {
        let names = setting
            .split([',', ' ', '\t', '\n'])
            .map(host_name)
            .filter(|n| !n.is_empty())
            .collect();
        if let Ok(mut v) = self.0.write() {
            *v = names;
        }
    }

    /// True if a request with this `Host` header may be answered.
    pub fn allows(&self, host: Option<&str>) -> bool {
        // Browsers always send Host; a request without one is not a
        // browser (the health check, curl --http1.0), so it can't be a
        // rebinding attack.
        let Some(host) = host else { return true };
        let name = strip_port(host.trim())
            .trim_end_matches('.')
            .to_ascii_lowercase();
        if name.is_empty() {
            return false;
        }
        if is_local_name(&name) {
            return true;
        }
        let Ok(extra) = self.0.read() else {
            return false;
        };
        extra.iter().any(|allowed| {
            allowed == "*"
                || *allowed == name
                || allowed
                    .strip_prefix("*.")
                    .is_some_and(|domain| name.ends_with(&format!(".{domain}")))
        })
    }
}

/// The name in one entry of the setting. A pasted `https://name:port/path`
/// counts as `name`, since only the name is compared.
fn host_name(entry: &str) -> String {
    let entry = entry.trim();
    let rest = entry.split_once("://").map_or(entry, |(_, rest)| rest);
    let host = rest.split('/').next().unwrap_or(rest);
    strip_port(host).trim_end_matches('.').to_ascii_lowercase()
}

/// `host`, `host:port`, `[v6]` or `[v6]:port` → the name or address.
fn strip_port(host: &str) -> &str {
    if let Some(rest) = host.strip_prefix('[') {
        return rest.split_once(']').map_or(rest, |(addr, _)| addr);
    }
    match host.rsplit_once(':') {
        // More than one colon without brackets: a bare IPv6 address.
        Some((name, port)) if !name.contains(':') && port.bytes().all(|b| b.is_ascii_digit()) => {
            name
        }
        _ => host,
    }
}

fn is_local_name(name: &str) -> bool {
    name.parse::<IpAddr>().is_ok()
        || name == "localhost"
        || !name.contains('.')
        || LOCAL_SUFFIXES.iter().any(|s| name.ends_with(s))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_names_and_addresses_are_allowed() {
        let c = HostCheck::default();
        for h in [
            "localhost",
            "localhost:8800",
            "127.0.0.1:8800",
            "192.168.1.10",
            "[::1]:8800",
            "[fe80::1]",
            "::1",
            "tower:8800",
            "TOWER",
            "tower.local:8800",
            "nas.lan",
            "nas.home.arpa",
            "box.internal",
            "app.localhost",
            "tower.local.",
        ] {
            assert!(c.allows(Some(h)), "{h}");
        }
        assert!(c.allows(None));
    }

    #[test]
    fn public_names_are_refused_unless_listed() {
        let c = HostCheck::default();
        for h in [
            "evil.example.com",
            "evil.example.com:8800",
            "1.2.3.4.nip.io",
            "",
            ":8800",
        ] {
            assert!(!c.allows(Some(h)), "{h}");
        }
        c.set("seedsync.example.com, *.home.example.org");
        assert!(c.allows(Some("SeedSync.Example.com:443")));
        assert!(c.allows(Some("a.home.example.org")));
        assert!(!c.allows(Some("home.example.org")));
        assert!(!c.allows(Some("evilexample.com")));
        assert!(!c.allows(Some("example.com.evil.net")));
        c.set("*");
        assert!(c.allows(Some("anything.example.net")));
        c.set("");
        assert!(!c.allows(Some("anything.example.net")));
    }
}
