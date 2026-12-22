//! Which file names an unfinished download already on disk uses.
//!
//! With "Download to a temporary name first" on, `a.mkv` is written as
//! `a.mkv.lftp`. When the setting is switched between two attempts, the next
//! attempt has to go on with the names the first one used. Otherwise it
//! starts over and leaves the old partial file behind.

use seedsync_remote::local_scan::LFTP_TEMP_SUFFIX;
use seedsync_remote::remote_scan::LFTP_STATUS_SUFFIX;
use std::fs;
use std::path::Path;

/// `Some(true)` if `name` in `root` was left unfinished under temporary
/// names, `Some(false)` if under its final name, `None` if there is nothing
/// to go on with. Blocking.
pub(crate) fn unfinished(root: &Path, name: &str, is_dir: bool) -> Option<bool> {
    if is_dir {
        return in_folder(&root.join(name));
    }
    if root.join(format!("{name}{LFTP_TEMP_SUFFIX}")).is_file() {
        Some(true)
    } else if root.join(format!("{name}{LFTP_STATUS_SUFFIX}")).is_file() {
        Some(false)
    } else {
        None
    }
}

fn in_folder(dir: &Path) -> Option<bool> {
    let mut found = None;
    for entry in fs::read_dir(dir).ok()?.flatten() {
        // Not following links, so a link loop can't trap this.
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        let this = if kind.is_dir() {
            in_folder(&entry.path())
        } else if name.starts_with(".seedsync-") {
            None
        } else if name.ends_with(LFTP_TEMP_SUFFIX) {
            Some(true)
        } else if let Some(file) = name.strip_suffix(LFTP_STATUS_SUFFIX) {
            Some(file.ends_with(LFTP_TEMP_SUFFIX))
        } else {
            None
        };
        if this == Some(true) {
            return this;
        }
        found = found.or(this);
    }
    found
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn finds_the_names_a_partial_download_uses() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let touch = |p: &str| {
            let p = root.join(p);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, "x").unwrap();
        };
        touch("done.mkv");
        touch("temp.mkv.lftp");
        touch("plain.mkv");
        touch("plain.mkv.lftp-pget-status");
        touch("a/s1/one.mkv");
        touch("a/s1/two.mkv.lftp");
        touch("a/s1/two.mkv.lftp.lftp-pget-status");
        touch("b/one.mkv.lftp-pget-status");
        touch("c/one.mkv");
        touch("c/.seedsync-source-one.mkv.lftp-pget-status");
        for (name, is_dir, expected) in [
            ("done.mkv", false, None),
            ("new.mkv", false, None),
            ("temp.mkv", false, Some(true)),
            ("plain.mkv", false, Some(false)),
            ("a", true, Some(true)),
            ("b", true, Some(false)),
            ("c", true, None),
            ("new", true, None),
        ] {
            assert_eq!(unfinished(root, name, is_dir), expected, "{name}");
        }
    }
}
