//! Makes resuming an lftp download safe.
//!
//! lftp's `pget -c` reads `<file>.lftp-pget-status` to know which parts of a
//! partial file are done. With no status file it "resumes at the file end",
//! trusting every byte before it. But started with `-c` and no status file,
//! lftp only writes one after `pget:save-status` (10 s by default), while its
//! connections already write at offsets spread over the whole file. Stopped
//! in between, it leaves a file whose length covers ranges that were never
//! written (holes of zeros) and no status file; the next `pget -c` then
//! skips those ranges and the download "finishes" with zeros in it. (lftp
//! source: `pgetJob.cc`, `LoadStatus0` and the `!pget_cont` branch that
//! saves the status up front only without `-c`.)
//!
//! So lftp never gets to spread its connections over a file that has no
//! status file:
//! - a single file with nothing on disk yet is fetched without `-c`, which
//!   makes lftp write its status file before any connection writes (`mirror`
//!   does the same by itself for files that aren't there yet);
//! - a file that is there without a status file gets one saying "done up to
//!   the end of the file", which is what lftp assumes anyway. Until lftp
//!   saves its own status that one stays, claiming no more than is done.
//!
//! Going down to one connection has one more trap. `pget -n 1` and `mirror`
//! over one connection copy plainly: they ignore a status file and carry on
//! at the file's end, so a file begun over several connections keeps its
//! gaps. The status file stays behind, and with temporary names the file
//! even gets its final name. So where there is a status file, [`prepare`]
//! says [`Start::ContinueParts`], and lftp must then use at least two
//! connections per file, which makes it read the status and remove it.
//!
//! Nothing here changes, cuts or replaces a file: it may be the user's own.
//! That also means gaps an older version already left can't be repaired here.

use seedsync_remote::local_scan::LFTP_TEMP_SUFFIX;
use seedsync_remote::remote_scan::LFTP_STATUS_SUFFIX;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// `mirror` fetches files smaller than this over one connection, without a
/// status file, and would never remove one (lftp source: `MirrorJob.cc`,
/// `pget_minchunk * 2`).
const MIRROR_PGET_MIN: u64 = 128 * 1024;

/// What [`prepare`] found on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Start {
    /// No data on disk yet: start without `-c`.
    Fresh,
    /// Something to continue (or check): start with `-c`.
    Continue,
    /// The same, with a file fetched in parts: lftp has to use at least two
    /// connections per file, or it leaves gaps.
    ContinueParts,
}

/// The status file lftp keeps next to `path`.
pub fn status_path(path: &Path) -> PathBuf {
    with_suffix(path, LFTP_STATUS_SUFFIX)
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(suffix);
    PathBuf::from(s)
}

/// Gets the local files of a job ready for `pget` / `mirror -c`.
///
/// `target` is the local file or folder. For a folder, `files` lists the
/// seedbox size of every file in it by path relative to the folder; it isn't
/// used for a single file. `temp` is whether lftp downloads to `name.lftp`,
/// `connections` how many it is meant to use per file. Over one, it fetches
/// plainly from start to end: that needs no status file, and lftp would leave
/// one behind.
pub fn prepare(
    target: &Path,
    is_dir: bool,
    files: &[(PathBuf, u64)],
    temp: bool,
    connections: u32,
) -> io::Result<Start> {
    // The path lftp writes to, which is also the one its status belongs to.
    let working = |p: PathBuf| {
        if temp {
            with_suffix(&p, LFTP_TEMP_SUFFIX)
        } else {
            p
        }
    };
    if !is_dir {
        let path = working(target.to_owned());
        return Ok(match file_len(&path)? {
            Some(0) | None => {
                // A status file without its data: `-c` would skip what it
                // claims, and one connection would leave it behind.
                match std::fs::remove_file(status_path(&path)) {
                    Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
                    _ => Start::Fresh,
                }
            }
            Some(_) if connections < 2 && !status_path(&path).exists() => Start::Continue,
            Some(len) => {
                ensure_status(&path, len)?;
                Start::ContinueParts
            }
        });
    }
    let mut parts = has_status(target);
    if connections < 2 && !parts {
        // One plain copy after another: nothing is ever spread over a file.
        return Ok(Start::Continue);
    }
    for (rel, size) in files {
        if *size < MIRROR_PGET_MIN {
            continue;
        }
        let path = working(target.join(rel));
        // Only files lftp is going to continue: next to a finished one, the
        // status file would stay behind.
        if let Some(len) = file_len(&path)?
            && len < *size
        {
            ensure_status(&path, len)?;
            parts = true;
        }
    }
    Ok(if parts {
        Start::ContinueParts
    } else {
        Start::Continue
    })
}

/// True if there is a status file anywhere in the folder `dir`, or if part
/// of it can't be read, so there might be.
fn has_status(dir: &Path) -> bool {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) => return e.kind() != io::ErrorKind::NotFound,
    };
    entries.into_iter().any(|entry| {
        let Ok(entry) = entry else { return true };
        // Not following links, so a link loop can't trap this.
        match entry.file_type() {
            Ok(t) if t.is_dir() => has_status(&entry.path()),
            Ok(_) => entry
                .file_name()
                .as_encoded_bytes()
                .ends_with(LFTP_STATUS_SUFFIX.as_bytes()),
            Err(_) => true,
        }
    })
}

/// The length of the file at `path`, `None` if there is no regular file.
fn file_len(path: &Path) -> io::Result<Option<u64>> {
    match std::fs::metadata(path) {
        Ok(m) => Ok(m.is_file().then_some(m.len())),
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

/// Writes a status file saying bytes `0..len` are done, unless there is one.
/// lftp stretches the last range to the real size when the file is bigger.
fn ensure_status(path: &Path, len: u64) -> io::Result<()> {
    let mut file = match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(status_path(path))
    {
        Ok(f) => f,
        // lftp's own record (or ours): never ahead of the data.
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => return Ok(()),
        Err(e) => return Err(e),
    };
    file.write_all(format!("size={len}\n0.pos={len}\n0.limit={len}\n").as_bytes())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use std::os::unix::fs::FileExt;

    const MIB: u64 = 1024 * 1024;

    fn one(size: u64) -> Vec<(PathBuf, u64)> {
        vec![(PathBuf::new(), size)]
    }

    #[test]
    fn nothing_on_disk_starts_fresh() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("new.bin");
        assert_eq!(
            prepare(&p, false, &one(MIB), false, 4).unwrap(),
            Start::Fresh
        );
        // An empty file is what a stop right after lftp opened it leaves.
        std::fs::write(&p, b"").unwrap();
        assert_eq!(
            prepare(&p, false, &one(MIB), false, 4).unwrap(),
            Start::Fresh
        );
        assert!(!status_path(&p).exists());
        // A status file whose data is gone proves nothing.
        std::fs::remove_file(&p).unwrap();
        std::fs::write(status_path(&p), "size=9\n0.pos=9\n0.limit=9\n").unwrap();
        assert_eq!(
            prepare(&p, false, &one(MIB), false, 4).unwrap(),
            Start::Fresh
        );
    }

    #[test]
    fn a_partial_without_status_gets_one() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("seq.bin");
        std::fs::write(&p, vec![5u8; 700_000]).unwrap();
        assert_eq!(
            prepare(&p, false, &one(10 * MIB), false, 4).unwrap(),
            Start::ContinueParts
        );
        assert_eq!(
            std::fs::read_to_string(status_path(&p)).unwrap(),
            "size=700000\n0.pos=700000\n0.limit=700000\n"
        );
    }

    #[test]
    fn one_connection_gets_no_status() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("seq.bin");
        std::fs::write(&p, vec![5u8; 700_000]).unwrap();
        assert_eq!(
            prepare(&p, false, &one(10 * MIB), false, 1).unwrap(),
            Start::Continue
        );
        let files = [(PathBuf::from("seq.bin"), 10 * MIB)];
        prepare(d.path(), true, &files, false, 1).unwrap();
        assert!(!status_path(&p).exists());
        // Unless it was begun over several.
        std::fs::write(status_path(&p), "size=9\n").unwrap();
        assert_eq!(
            prepare(&p, false, &one(10 * MIB), false, 1).unwrap(),
            Start::ContinueParts
        );
    }

    #[test]
    fn an_existing_status_is_kept() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("a");
        let status = "size=1000\n0.pos=10\n0.limit=500\n1.pos=600\n1.limit=1000\n";
        std::fs::write(&p, vec![1u8; 1000]).unwrap();
        std::fs::write(status_path(&p), status).unwrap();
        assert_eq!(
            prepare(&p, false, &one(1000), false, 4).unwrap(),
            Start::ContinueParts
        );
        assert_eq!(std::fs::read_to_string(status_path(&p)).unwrap(), status);
    }

    #[test]
    fn with_temp_files_only_the_temp_file_counts() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("m.mkv");
        std::fs::write(&p, b"the user's own").unwrap();
        assert_eq!(
            prepare(&p, false, &one(MIB), true, 4).unwrap(),
            Start::Fresh
        );
        let temp = with_suffix(&p, LFTP_TEMP_SUFFIX);
        std::fs::write(&temp, b"part").unwrap();
        assert_eq!(
            prepare(&p, false, &one(MIB), true, 4).unwrap(),
            Start::ContinueParts
        );
        assert!(status_path(&temp).exists());
        assert!(!status_path(&p).exists());
    }

    #[test]
    fn in_a_folder_only_partial_files_get_a_status() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("Show");
        std::fs::create_dir_all(dir.join("Sub")).unwrap();
        std::fs::write(dir.join("Sub/e01.mkv"), vec![1u8; 300_000]).unwrap();
        std::fs::write(dir.join("empty.mkv"), b"").unwrap();
        std::fs::write(dir.join("done.mkv"), vec![2u8; 200_000]).unwrap();
        std::fs::write(dir.join("small.nfo"), b"par").unwrap();
        let files = vec![
            (PathBuf::from("Sub/e01.mkv"), 20 * MIB),
            (PathBuf::from("empty.mkv"), 20 * MIB),
            (PathBuf::from("done.mkv"), 200_000),
            (PathBuf::from("small.nfo"), 100),
            (PathBuf::from("not-yet.mkv"), MIB),
        ];
        prepare(&dir, true, &files, false, 4).unwrap();
        assert!(status_path(&dir.join("Sub/e01.mkv")).exists());
        assert!(status_path(&dir.join("empty.mkv")).exists());
        for name in ["done.mkv", "small.nfo", "not-yet.mkv"] {
            assert!(!status_path(&dir.join(name)).exists(), "{name}");
        }
        assert!(!dir.join("not-yet.mkv").exists());
    }

    #[test]
    fn a_folder_with_a_status_file_needs_two_connections() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("Show");
        // Not there yet, then there with nothing begun in parts.
        assert_eq!(prepare(&dir, true, &[], false, 1).unwrap(), Start::Continue);
        std::fs::create_dir_all(dir.join("Sub")).unwrap();
        std::fs::write(dir.join("a.mkv"), vec![1u8; 300_000]).unwrap();
        let files = [(PathBuf::from("a.mkv"), 20 * MIB)];
        assert_eq!(
            prepare(&dir, true, &files, false, 1).unwrap(),
            Start::Continue
        );
        // Over one connection lftp would never remove it.
        assert!(!status_path(&dir.join("a.mkv")).exists());

        std::fs::write(dir.join("Sub/b.mkv.lftp"), vec![1u8; 10]).unwrap();
        std::fs::write(dir.join("Sub/b.mkv.lftp.lftp-pget-status"), "size=9\n").unwrap();
        assert_eq!(
            prepare(&dir, true, &files, false, 1).unwrap(),
            Start::ContinueParts
        );
        // Now the other file is fetched in parts too.
        assert!(status_path(&dir.join("a.mkv")).exists());
    }

    /// A file of the user's that happens to have a seedbox name, holes and
    /// all (a disk image, say), is never cut, filled or touched, whatever
    /// size the seedbox's file has.
    #[test]
    fn never_changes_a_file() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("Show");
        std::fs::create_dir(&dir).unwrap();
        let p = dir.join("disk.img");
        let f = std::fs::File::create(&p).unwrap();
        f.write_all_at(&vec![7u8; 300_000], 0).unwrap();
        f.write_all_at(&vec![9u8; 500_000], 8 * MIB).unwrap();
        f.set_len(16 * MIB).unwrap();
        f.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000))
            .unwrap();
        drop(f);
        let state = || {
            use std::os::unix::fs::MetadataExt;
            let m = std::fs::metadata(&p).unwrap();
            (
                std::fs::read(&p).unwrap(),
                (m.ino(), m.len(), m.blocks()),
                (m.mtime(), m.mtime_nsec()),
            )
        };
        let before = state();
        for size in [0, 1000, MIB, 16 * MIB, 20 * MIB] {
            for temp in [false, true] {
                prepare(&p, false, &one(size), temp, 4).unwrap();
                let files = [(PathBuf::from("disk.img"), size)];
                prepare(&dir, true, &files, temp, 4).unwrap();
                assert!(state() == before, "changed for seedbox size {size}");
            }
        }
    }
}
