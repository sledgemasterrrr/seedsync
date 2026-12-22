//! The hidden work folders in the output folder: who made them, and when
//! one left by a crash may be removed.
//!
//! The output folder can be on a share that other machines and containers
//! extract to as well. A process id from there means nothing here, so the
//! folder's name also says where it was made and when that process started.

use seedsync_core::STAGING_PREFIX;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// A folder from another machine, container or boot is abandoned once
/// nothing in it changed for this long.
const UNTOUCHED: Duration = Duration::from_secs(24 * 60 * 60);

/// Marks folders with files that were replaced. Never removed by a later
/// run: after a crash they can hold the only copy.
const BACKUP: &str = "backup-";

/// Creates a fresh, empty staging folder inside `out_dir` (same file
/// system, so moving into place is a rename).
pub(crate) fn make_staging(out_dir: &Path) -> std::io::Result<PathBuf> {
    make(out_dir, "")
}

/// Creates a folder in `out_dir` for the files an extraction replaces.
pub(crate) fn make_backup(out_dir: &Path) -> std::io::Result<PathBuf> {
    make(out_dir, BACKUP)
}

fn make(out_dir: &Path, kind: &str) -> std::io::Result<PathBuf> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    std::fs::create_dir_all(out_dir)?;
    let pid = std::process::id();
    let started = process_start(pid).unwrap_or(0);
    loop {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = out_dir.join(format!(
            "{STAGING_PREFIX}{kind}{pid}-{started}-{}-{n}",
            place()
        ));
        match std::fs::create_dir(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            other => return other.map(|()| path),
        }
    }
}

/// Removes staging folders in `out_dir` whose process is gone (a crash or a
/// kill mid-extraction).
pub(crate) fn remove_abandoned(out_dir: &Path) {
    remove_abandoned_after(out_dir, UNTOUCHED);
}

fn remove_abandoned_after(out_dir: &Path, untouched: Duration) {
    let Ok(dir) = std::fs::read_dir(out_dir) else {
        return;
    };
    for entry in dir.flatten() {
        let name = entry.file_name();
        let Some(rest) = name.to_str().and_then(|n| n.strip_prefix(STAGING_PREFIX)) else {
            continue;
        };
        if !entry.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let path = entry.path();
        if rest.starts_with(BACKUP) {
            tracing::warn!(
                path = %path.display(),
                "an interrupted extraction left the files it was replacing here"
            );
            continue;
        }
        let abandoned = match made_here(rest) {
            Some((pid, started)) => process_start(pid) != Some(started),
            None => untouched_for(&path, untouched),
        };
        if abandoned {
            tracing::info!(path = %path.display(), "removing an abandoned staging folder");
            let _ = std::fs::remove_dir_all(&path);
        }
    }
}

/// The process id and start time in a staging folder's name, if it was made
/// where this process runs.
fn made_here(rest: &str) -> Option<(u32, u64)> {
    let mut parts = rest.split('-');
    let pid = parts.next()?.parse().ok()?;
    let started = parts.next()?.parse().ok()?;
    // 0: the start time wasn't known, so whether it still runs isn't either.
    (parts.next()? == place() && parts.next().is_some() && started != 0).then_some((pid, started))
}

/// Identifies this machine, boot and container: the scope a process id
/// belongs to.
fn place() -> &'static str {
    static PLACE: OnceLock<String> = OnceLock::new();
    PLACE.get_or_init(|| {
        let mut h = DefaultHasher::new();
        std::fs::read("/proc/sys/kernel/random/boot_id")
            .ok()
            .hash(&mut h);
        std::fs::read("/proc/sys/kernel/hostname").ok().hash(&mut h);
        std::fs::read_link("/proc/self/ns/pid").ok().hash(&mut h);
        format!("{:016x}", h.finish())
    })
}

/// When the process started, in clock ticks since boot. None if there is no
/// such process, or no `/proc`.
fn process_start(pid: u32) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The name in brackets can hold spaces; the start time is the 20th
    // field after it.
    stat.rsplit_once(')')?
        .1
        .split_whitespace()
        .nth(19)?
        .parse()
        .ok()
}

/// True if nothing in the tree changed for `age`. False when in doubt.
#[cfg(unix)]
fn untouched_for(path: &Path, age: Duration) -> bool {
    use std::os::unix::fs::MetadataExt;
    fn newest(path: &Path) -> std::io::Result<i64> {
        let meta = std::fs::symlink_metadata(path)?;
        // Not the modification time: extracted files carry the archive's.
        let mut t = meta.ctime();
        if meta.is_dir() {
            for entry in std::fs::read_dir(path)? {
                t = t.max(newest(&entry?.path())?);
            }
        }
        Ok(t)
    }
    let Ok(now) = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) else {
        return false;
    };
    newest(path).is_ok_and(|t| {
        u64::try_from(t).is_ok_and(|t| t.saturating_add(age.as_secs()) <= now.as_secs())
    })
}

#[cfg(not(unix))]
fn untouched_for(_: &Path, _: Duration) -> bool {
    false
}

/// Removes a work folder. Tries for a while: on a network share a deleted
/// file can linger until the server has closed it, and its folder can't be
/// removed before that.
pub(crate) fn remove_tree(dir: &Path) {
    const TRIES: u32 = 15;
    for attempt in 1..=TRIES {
        match std::fs::remove_dir_all(dir) {
            Ok(()) => return,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
            Err(e) if attempt == TRIES => {
                tracing::warn!(path = %dir.display(), error = %e, "could not remove a work folder");
            }
            Err(_) => std::thread::sleep(Duration::from_millis(200)),
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn only_abandoned_folders_are_removed() {
        let out = tempfile::tempdir().unwrap();
        let make_named = |name: String| {
            let p = out.path().join(format!("{STAGING_PREFIX}{name}"));
            std::fs::create_dir_all(p.join("sub")).unwrap();
            std::fs::write(p.join("sub/file"), b"x").unwrap();
            p
        };
        let me = std::process::id();
        let mine = make_staging(out.path()).unwrap();
        let backup = make_backup(out.path()).unwrap();
        // A process id above the kernel's largest, and this one's id used
        // by an earlier process (as after a container restart).
        let dead = make_named(format!("4194399-5-{}-0", place()));
        let reused = make_named(format!("{me}-1-{}-0", place()));
        let init = make_named(format!("1-{}-{}-0", process_start(1).unwrap(), place()));
        let elsewhere = make_named("4194399-5-0123456789abcdef-0".into());
        let old_style = make_named("4194399-0".into());

        remove_abandoned(out.path());
        assert!(!dead.exists() && !reused.exists());
        for p in [&mine, &backup, &init, &elsewhere, &old_style] {
            assert!(p.exists(), "{} must stay", p.display());
        }
        // Once nothing in them changed for long enough, those from
        // elsewhere go too. Never a backup.
        remove_abandoned_after(out.path(), Duration::ZERO);
        assert!(!elsewhere.exists() && !old_style.exists());
        assert!(mine.exists() && init.exists() && backup.exists());
    }
}
