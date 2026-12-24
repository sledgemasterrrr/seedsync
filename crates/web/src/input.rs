//! Checks and tidies values typed on the Settings page before they are
//! saved. The core types only refuse what can't be stored at all; these
//! rules also catch values that would save fine and then not work (a
//! pasted `sftp://` address, a scan every millisecond). They only apply to
//! values being changed, so a setting saved by an older version still loads.

use seedsync_core::Settings;
use serde::Deserialize;
use std::net::Ipv6Addr;

/// A setting's new value. The web page sends text; plain JSON numbers and
/// true/false are accepted too, since that is what number boxes produce.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(untagged)]
pub(crate) enum Input {
    Text(String),
    Bool(bool),
    Number(serde_json::Number),
    /// What an emptied number box sends.
    Empty(()),
}

impl Input {
    pub(crate) fn text(&self) -> String {
        match self {
            Self::Text(t) => t.clone(),
            Self::Bool(b) => b.to_string(),
            Self::Number(n) => n.to_string(),
            Self::Empty(()) => String::new(),
        }
    }
}

/// The smallest and largest value of a number setting.
fn range(key: &str) -> Option<(u32, u32)> {
    const DAY_MS: u32 = 86_400_000;
    Some(match key {
        "remote_port" | "port" => (1, 65_535),
        "num_max_parallel_downloads"
        | "num_max_parallel_files_per_download"
        | "num_max_connections_per_root_file"
        | "num_max_connections_per_dir_file" => (1, 100),
        "num_max_total_connections" => (0, 1000),
        "interval_ms_remote_scan" | "interval_ms_local_scan" => (1000, DAY_MS),
        "interval_ms_downloading_scan" => (100, DAY_MS),
        _ => return None,
    })
}

/// Tidies one value, or says what is wrong with it.
pub(crate) fn clean(key: &str, value: &str) -> Result<String, String> {
    if let Some((min, max)) = range(key) {
        let v = value.trim();
        return match v.parse::<u32>() {
            Ok(n) if (min..=max).contains(&n) => Ok(n.to_string()),
            _ => Err(format!("Enter a whole number from {min} to {max}.")),
        };
    }
    match key {
        "remote_address" => address(value.trim()),
        "remote_path" => Ok(remote_path(value.trim())),
        "local_path" | "extract_path" => {
            let v = value.trim();
            if v.is_empty() || v.starts_with('/') {
                Ok(v.to_owned())
            } else {
                Err("Enter the full path, starting with /.".into())
            }
        }
        // Passwords stay exactly as typed.
        _ => Ok(value.to_owned()),
    }
}

/// Only the host name or IP address; `sftp://` and a trailing `/` are
/// dropped.
fn address(v: &str) -> Result<String, String> {
    let host = v
        .split_once("://")
        .map_or(v, |(_, rest)| rest)
        .trim_end_matches('/');
    let host = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    if host.parse::<Ipv6Addr>().is_ok() {
        return Ok(host.to_owned());
    }
    let problem = if host.contains('@') {
        "Enter only the address here. The user name has its own box."
    } else if host.contains(':') {
        "Enter only the address here. The port has its own box."
    } else if host.contains('/') {
        "Enter only the address here. The folder has its own box."
    } else if host.contains(char::is_whitespace) {
        "The address can't contain spaces."
    } else {
        return Ok(host.to_owned());
    };
    Err(problem.into())
}

/// `~/x` means the login's home folder, where a path without a leading `/`
/// starts anyway. Nothing on the way expands `~`, so it is dropped.
fn remote_path(v: &str) -> String {
    match v.strip_prefix('~') {
        Some("" | "/") => ".".into(),
        Some(rest) if rest.starts_with('/') => rest.trim_start_matches('/').to_owned(),
        _ => v.to_owned(),
    }
}

/// What still has to be filled in before the connection can be tested, in
/// the Settings page's words.
pub(crate) fn missing_for_test(settings: &Settings) -> Vec<&'static str> {
    settings
        .missing_required()
        .into_iter()
        .map(|(_, key)| key)
        // The test only talks to the seedbox; local folders don't matter.
        .filter(|key| key.starts_with("remote_"))
        .map(seedsync_supervisor::setting_name)
        .collect()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn numbers_and_booleans_are_read_like_text() {
        let read = |json: &str| serde_json::from_str::<Input>(json).unwrap().text();
        assert_eq!(read("16"), "16");
        assert_eq!(read("\"16\""), "16");
        assert_eq!(read("true"), "true");
        assert_eq!(read("null"), "");
        assert!(serde_json::from_str::<Input>("[1]").is_err());
    }

    #[test]
    fn numbers_have_limits_and_a_clear_message() {
        assert_eq!(
            clean("num_max_connections_per_root_file", " 16 ").unwrap(),
            "16"
        );
        assert_eq!(clean("num_max_total_connections", "0").unwrap(), "0");
        for bad in ["", "0", "-1", "1.5", "1e2", "abc", "101", "99999999999"] {
            assert_eq!(
                clean("num_max_connections_per_root_file", bad).unwrap_err(),
                "Enter a whole number from 1 to 100.",
                "{bad}"
            );
        }
        assert!(clean("interval_ms_remote_scan", "1").is_err());
        assert!(clean("port", "65536").is_err());
    }

    #[test]
    fn addresses_are_tidied_or_explained() {
        for (typed, saved) in [
            ("box.example.com", "box.example.com"),
            (" sftp://box.example.com/ ", "box.example.com"),
            ("10.0.0.2", "10.0.0.2"),
            ("[fe80::1]", "fe80::1"),
            ("::1", "::1"),
            ("", ""),
        ] {
            assert_eq!(clean("remote_address", typed).unwrap(), saved);
        }
        for bad in ["me@box", "box:2222", "box/files", "my box"] {
            assert!(clean("remote_address", bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn paths() {
        for (typed, saved) in [
            ("~/files", "files"),
            ("~", "."),
            ("~/", "."),
            ("/data/~x", "/data/~x"),
            ("files/done", "files/done"),
        ] {
            assert_eq!(clean("remote_path", typed).unwrap(), saved);
        }
        assert!(clean("local_path", "downloads").is_err());
        assert_eq!(clean("local_path", " /downloads ").unwrap(), "/downloads");
        assert_eq!(clean("remote_password", " p w ").unwrap(), " p w ");
    }
}
