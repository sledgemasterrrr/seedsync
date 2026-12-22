//! Makes resuming an lftp download safe.
//!
//! lftp's `pget -c` reads `<file>.lftp-pget-status` to know which parts of a
//! partial file are done. With no status file it "resumes at the file end",
//! trusting every byte before it. But lftp only writes that file every
//! `pget:save-status` (10 s by default) once it has been started with `-c`,
//! while its connections already write at offsets spread over the whole
//! file. Stopped in between, it leaves a file whose length covers ranges
//! that were never written (holes of zeros) and no status file; the next
//! `pget -c` then skips those ranges and the download "finishes" with zeros
//! in it. (lftp source: `pgetJob.cc`, `LoadStatus0` and the `!pget_cont`
//! branch that saves the status up front only without `-c`.)
//!
//! So before lftp runs:
//! - a single file with nothing on disk yet is fetched without `-c`, which
//!   makes lftp write its status file before any connection writes;
//! - every partial file with no status file is cut back to the data that is
//!   certainly there (up to its first hole, less one block) and given a
//!   status file saying so. lftp resumes from that point, and until it saves
//!   its own status ours stays on disk, claiming less than is done, which is
//!   always safe.
//!
//! The built-in SFTP engine writes its status before the first byte, so its
//! own partial files never need this; it uses [`solid_prefix`] for partial
//! files that lftp left without a status file.

use seedsync_remote::local_scan::LFTP_TEMP_SUFFIX;
use seedsync_remote::remote_scan::LFTP_STATUS_SUFFIX;
use std::collections::BTreeMap;
use std::fs::File;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use tracing::warn;

/// The block size assumed when the file system doesn't say.
const DEFAULT_BLOCK: u64 = 4096;

/// A file this much longer than the space it takes is full of holes even
/// where the file system can't say where they are.
const SPARSE_SLACK: u64 = 1024 * 1024;

/// Bytes at the start of `file` (`len` long) that were certainly written:
/// everything before the first hole, less the block the hole starts after
/// (a connection may have stopped part-way into it). Where the file system
/// reports no hole but the file clearly takes far less space than its
/// length, nothing can be trusted.
pub fn solid_prefix(file: &File, len: u64) -> io::Result<u64> {
    let meta = file.metadata()?;
    let block = match meta.blksize() {
        0 => DEFAULT_BLOCK,
        b => b,
    };
    let hole = match rustix::fs::seek(file, rustix::fs::SeekFrom::Hole(0)) {
        Ok(h) => h.min(len),
        // ENXIO: empty file. Anything else: the file system can't tell.
        Err(_) => len,
    };
    if hole < len {
        return Ok((hole / block * block).saturating_sub(block));
    }
    if meta
        .blocks()
        .saturating_mul(512)
        .saturating_add(SPARSE_SLACK)
        < len
    {
        return Ok(0);
    }
    Ok(len)
}

/// The status file lftp keeps next to `path`.
pub fn status_path(path: &Path) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(LFTP_STATUS_SUFFIX);
    PathBuf::from(s)
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(suffix);
    PathBuf::from(s)
}

// ---------- who owns what is on disk ----------

/// Suffix of a marker being rewritten; never a claim itself.
const STAMP_TMP: &str = ".seedsync-stamp-tmp";

fn marker(local_dir: &Path, name: &str) -> PathBuf {
    local_dir.join(seedsync_core::JOBS_DIR).join(name)
}

/// Names with a SeedSync claim in `local_dir`: downloads it started there
/// and hasn't finished.
pub fn claimed(local_dir: &Path) -> std::collections::BTreeSet<String> {
    let Ok(dir) = std::fs::read_dir(local_dir.join(seedsync_core::JOBS_DIR)) else {
        return std::collections::BTreeSet::new();
    };
    dir.flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| !n.ends_with(STAMP_TMP))
        .collect()
}

/// True if anything of `name` is in `local_dir`: the item itself or its
/// lftp temp file.
pub fn exists(local_dir: &Path, name: &str) -> bool {
    let target = local_dir.join(name);
    [target.clone(), with_suffix(&target, LFTP_TEMP_SUFFIX)]
        .iter()
        .any(|p| std::fs::symlink_metadata(p).is_ok())
}

/// True if what is at `local_dir/name` is SeedSync's own unfinished work:
/// it has a job marker, or (for a single file) a download record or temp
/// file of lftp's or SeedSync's. Only such data may be resumed, cut back or
/// replaced; anything else was there before and is left alone.
///
/// A marker records which file it belongs to (see [`stamp`]): if what is
/// there now is another file (the user deleted SeedSync's and put their
/// own under that name), it isn't SeedSync's, whatever else is around.
///
/// On a network or FUSE share (an Unraid user share) the device and inode
/// numbers can change with a remount, a restart or the mover, so a file
/// whose numbers differ still counts as SeedSync's if it is unchanged since
/// the stamp: same size, modification time and first and last bytes (for
/// a folder, the same files with the same sizes and times).
pub fn owns(local_dir: &Path, name: &str, is_dir: bool) -> bool {
    match marker_stamp(local_dir, name) {
        Some(Some(stamped)) => {
            let Some(now) = identity(local_dir, name) else {
                return true;
            };
            return now == stamped.id
                || stamped
                    .proof
                    .is_some_and(|p| content_proof(local_dir, name) == Some(p));
        }
        Some(None) => return true,
        None => {}
    }
    if is_dir {
        return false;
    }
    let target = local_dir.join(name);
    let temp = with_suffix(&target, LFTP_TEMP_SUFFIX);
    status_path(&target).exists() || temp.exists() || status_path(&temp).exists()
}

/// Which file is at `local_dir/name` (or its lftp temp file), if any:
/// device, inode and creation time. The creation time tells a new file
/// apart from a deleted one whose inode number was reused; where the file
/// system doesn't keep it, it is 0.
type FileId = (u64, u64, u128);

fn identity(local_dir: &Path, name: &str) -> Option<FileId> {
    let target = local_dir.join(name);
    [target.clone(), with_suffix(&target, LFTP_TEMP_SUFFIX)]
        .iter()
        .find_map(|p| std::fs::symlink_metadata(p).ok())
        .map(|m| file_id(&m))
}

fn born(m: &std::fs::Metadata) -> u128 {
    m.created()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos())
}

#[cfg(unix)]
fn file_id(m: &std::fs::Metadata) -> FileId {
    use std::os::unix::fs::MetadataExt;
    (m.dev(), m.ino(), born(m))
}

#[cfg(not(unix))]
fn file_id(m: &std::fs::Metadata) -> FileId {
    (0, 0, born(m))
}

/// What a marker records about the file it belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Stamp {
    id: FileId,
    /// [`content_proof`] at the time; absent in older markers.
    proof: Option<[u8; 32]>,
}

/// `None`: no marker. `Some(None)`: a marker that names no file yet (or
/// can't be read). `Some(Some(stamp))`: the file it belongs to.
fn marker_stamp(local_dir: &Path, name: &str) -> Option<Option<Stamp>> {
    let path = marker(local_dir, name);
    if !path.is_file() {
        return None;
    }
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let mut lines = text.lines();
    let mut parts = lines.next().unwrap_or_default().split_whitespace();
    let mut num = || parts.next().and_then(|p| p.parse::<u128>().ok());
    let id = match (num(), num(), num()) {
        (Some(dev), Some(ino), Some(born)) => u64::try_from(dev)
            .ok()
            .zip(u64::try_from(ino).ok())
            .map(|(dev, ino)| (dev, ino, born)),
        _ => None,
    };
    let proof = lines
        .next()
        .and_then(|l| l.strip_prefix("proof "))
        .and_then(from_hex);
    Some(id.map(|id| Stamp { id, proof }))
}

fn marker_identity(local_dir: &Path, name: &str) -> Option<Option<FileId>> {
    marker_stamp(local_dir, name).map(|s| s.map(|s| s.id))
}

fn to_hex(bytes: &[u8; 32]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn from_hex(text: &str) -> Option<[u8; 32]> {
    let text = text.trim();
    if text.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(text.get(2 * i..2 * i + 2)?, 16).ok()?;
    }
    Some(out)
}

/// Bytes read from each end of a file for [`content_proof`].
const PROOF_EDGE: u64 = 64 * 1024;

/// What `local_dir/name` (or its lftp temp file) holds, independent of
/// device and inode numbers: for a file its size, modification time and
/// first and last 64 KiB; for a folder every file in it by path, with its
/// size and modification time. `None` if it can't be read, and for an
/// empty folder.
fn content_proof(local_dir: &Path, name: &str) -> Option<[u8; 32]> {
    use sha2::{Digest, Sha256};
    let target = local_dir.join(name);
    let path = [target.clone(), with_suffix(&target, LFTP_TEMP_SUFFIX)]
        .into_iter()
        .find(|p| std::fs::symlink_metadata(p).is_ok())?;
    let meta = std::fs::symlink_metadata(&path).ok()?;
    let mut h = Sha256::new();
    let stamp = |h: &mut Sha256, m: &std::fs::Metadata| {
        h.update(m.len().to_le_bytes());
        let t = m
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_nanos());
        h.update(t.to_le_bytes());
    };
    if meta.is_dir() {
        h.update(b"dir\0");
        let mut files = Vec::new();
        let mut todo = vec![PathBuf::new()];
        while let Some(rel) = todo.pop() {
            for e in std::fs::read_dir(path.join(&rel)).ok()? {
                let e = e.ok()?;
                let m = std::fs::symlink_metadata(e.path()).ok()?;
                let r = rel.join(e.file_name());
                if m.is_dir() {
                    todo.push(r);
                } else {
                    files.push((r, m));
                }
            }
        }
        // An empty folder proves nothing: anyone could have made it.
        if files.is_empty() {
            return None;
        }
        files.sort_by(|a, b| a.0.cmp(&b.0));
        for (rel, m) in files {
            h.update(rel.as_os_str().as_encoded_bytes());
            h.update(b"\0");
            stamp(&mut h, &m);
        }
    } else {
        use std::io::{Read, Seek, SeekFrom};
        h.update(b"file\0");
        stamp(&mut h, &meta);
        let mut f = File::open(&path).ok()?;
        let len = meta.len();
        let mut buf = Vec::new();
        f.by_ref().take(PROOF_EDGE).read_to_end(&mut buf).ok()?;
        if len > PROOF_EDGE {
            f.seek(SeekFrom::Start(
                len.saturating_sub(PROOF_EDGE).max(PROOF_EDGE),
            ))
            .ok()?;
            f.take(PROOF_EDGE).read_to_end(&mut buf).ok()?;
        }
        h.update(&buf);
    }
    Some(h.finalize().into())
}

/// Records in SeedSync's marker which file `local_dir/name` is now, so a
/// different file put there later is recognised as not SeedSync's. Does
/// nothing without a marker or a file. Called whenever SeedSync knows the
/// file there is its own: when it takes it up again and when an engine run
/// ends. On a share where the identity isn't stable, a mismatch only makes
/// SeedSync fetch beside the file instead of resuming it.
pub fn stamp(local_dir: &Path, name: &str) -> io::Result<()> {
    if marker_identity(local_dir, name).is_none() {
        return Ok(());
    }
    let Some((dev, ino, born)) = identity(local_dir, name) else {
        return Ok(());
    };
    let proof = content_proof(local_dir, name)
        .map(|p| format!("proof {}\n", to_hex(&p)))
        .unwrap_or_default();
    let path = marker(local_dir, name);
    let tmp = with_suffix(&path, STAMP_TMP);
    {
        let mut f = File::create(&tmp)?;
        io::Write::write_all(&mut f, format!("{dev} {ino} {born}\n{proof}").as_bytes())?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, &path)?;
    File::open(local_dir.join(seedsync_core::JOBS_DIR))?.sync_all()
}

/// Marks `local_dir/name` as SeedSync's before anything of it is written.
/// The marker is on disk (and synced) before this returns.
pub fn claim(local_dir: &Path, name: &str) -> io::Result<()> {
    let dir = local_dir.join(seedsync_core::JOBS_DIR);
    std::fs::create_dir_all(&dir)?;
    let f = File::create(dir.join(name))?;
    f.sync_all()?;
    File::open(&dir)?.sync_all()
}

/// Gives up the claim on `local_dir/name` once the download is finished
/// and checked: from then on it is the user's file like any other.
pub fn release(local_dir: &Path, name: &str) -> io::Result<()> {
    match std::fs::remove_file(marker(local_dir, name)) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    // Only removed when empty.
    let _ = std::fs::remove_dir(local_dir.join(seedsync_core::JOBS_DIR));
    Ok(())
}

/// Something of the same name was already there and isn't SeedSync's.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "'{0}' is already in the download folder and SeedSync didn't start it, so it is left as it is"
)]
pub struct NotOurs(pub String);

/// Claims `local_dir/name` for a download if nothing is there yet, or
/// checks that what is there is SeedSync's. Never changes anything that
/// isn't.
pub fn take(local_dir: &Path, name: &str, is_dir: bool) -> io::Result<Result<(), NotOurs>> {
    if !exists(local_dir, name) {
        // Nothing there: a fresh claim, forgetting any file an old one
        // named, since what is written now is a new file.
        claim(local_dir, name)?;
        return Ok(Ok(()));
    }
    if owns(local_dir, name, is_dir) {
        // Adopt it (a download from before claims existed has none) and
        // record which file it is.
        if marker_identity(local_dir, name).is_none() {
            claim(local_dir, name)?;
        }
        stamp(local_dir, name)?;
        return Ok(Ok(()));
    }
    Ok(Err(NotOurs(name.to_owned())))
}

/// [`take`] for an engine about to start `job`.
pub(crate) async fn take_for(job: &crate::TransferJob) -> Result<(), crate::TransferError> {
    use crate::{TransferError, TransferErrorKind as K};
    let (dir, name, is_dir) = (job.local_dir.clone(), job.name.clone(), job.is_dir);
    let shown = job.name.clone();
    let failed = |e: String| {
        TransferError::new(
            K::Temporary,
            format!("could not prepare the download of '{shown}': {e}"),
        )
    };
    match tokio::task::spawn_blocking(move || take(&dir, &name, is_dir)).await {
        Ok(Ok(Ok(()))) => Ok(()),
        Ok(Ok(Err(not_ours))) => Err(TransferError::new(K::LocalExists, not_ours.to_string())),
        Ok(Err(e)) if e.kind() == io::ErrorKind::PermissionDenied => Err(TransferError::new(
            K::LocalPermission,
            format!("can't write in {}: {e}", job.local_dir.display()),
        )),
        Ok(Err(e)) => Err(failed(e.to_string())),
        Err(e) => Err(failed(e.to_string())),
    }
}

/// What [`prepare`] found for a single-file job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Start {
    /// Nothing on disk yet: start without `-c`.
    Fresh,
    /// Something to continue (or check): start with `-c`.
    Continue,
}

/// Gets the local files of a job ready for `pget -c` / `mirror -c`.
///
/// Only for a target SeedSync owns (see [`take`]): files without a record
/// are cut back to their solid part here, which is right only for
/// SeedSync's own unfinished work.
///
/// `target` is the local file or folder. `files` lists the seedbox sizes:
/// for a file, one entry with an empty path; for a folder, every file in it
/// by path relative to the folder.
///
/// `pget_n` is the connections per file. In a folder, lftp's mirror fetches
/// a file with `pget` (which honours a status file) only with more than one
/// connection and from 128 KiB up (lftp 4.9 MirrorJob: `pget_n>1`, and
/// `size >= 2 * 0x10000`); otherwise with a plain `get -c`, which ignores
/// any status file and carries on from the file's end.
pub fn prepare(
    target: &Path,
    is_dir: bool,
    files: &[(PathBuf, u64)],
    pget_n: u32,
) -> io::Result<Start> {
    if !is_dir {
        let size = files.first().map(|(_, s)| *s);
        let candidates = [target.to_owned(), with_suffix(target, LFTP_TEMP_SUFFIX)];
        // A status file whose data is gone (or empty) would have lftp start
        // writing in the middle of a new file: start over instead.
        let data = candidates.iter().any(|p| {
            std::fs::symlink_metadata(p).is_ok_and(|m| !m.file_type().is_file() || m.len() > 0)
        });
        if !data {
            for p in &candidates {
                remove_if_there(&status_path(p))?;
            }
            return Ok(Start::Fresh);
        }
        for p in &candidates {
            make_safe(p, size)?;
        }
        return Ok(Start::Continue);
    }
    for (rel, size) in files {
        let p = target.join(rel);
        let plain = pget_n <= 1 || *size < MIRROR_PGET_FROM;
        for p in [p.clone(), with_suffix(&p, LFTP_TEMP_SUFFIX)] {
            if plain {
                make_plain(&p, *size)?;
            } else {
                make_safe(&p, Some(*size))?;
            }
        }
    }
    Ok(Start::Continue)
}

/// The size from which lftp's mirror uses `pget` for a file (see
/// [`prepare`]).
const MIRROR_PGET_FROM: u64 = 2 * 0x10000;

fn remove_if_there(path: &Path) -> io::Result<()> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// For a file lftp continues with a plain `get -c` (from the file's end):
/// cut it back to the bytes that are really there from the start, by its
/// status file if it has one (then removed) and by its holes, so nothing is
/// skipped.
fn make_plain(path: &Path, remote: u64) -> io::Result<()> {
    let status = status_path(path);
    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_file() => m,
        Ok(_) => return Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return remove_if_there(&status),
        Err(e) => return Err(e),
    };
    let len = meta.len();
    let recorded = match std::fs::read_to_string(&status) {
        // Unreadable or unknown format: trust nothing.
        Ok(text) => Some(done_prefix(&text).unwrap_or(0)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };
    let file = std::fs::OpenOptions::new().write(true).open(path)?;
    let solid = solid_prefix(&file, len)?;
    let keep = solid.min(recorded.unwrap_or(u64::MAX));
    if recorded.is_none() && len <= remote && keep == len {
        // Whole as far as it goes: lftp carries on from its end.
        return Ok(());
    }
    if keep < len {
        warn!(
            file = %path.display(),
            from = len,
            to = keep,
            "partial download is continued without a status file; cut back to the part done from the start"
        );
        file.set_len(keep)?;
        file.sync_all()?;
    }
    remove_if_there(&status)
}

/// The bytes done from the start, by an lftp status file: up to the first
/// range still missing. `None` if it isn't in lftp's format.
fn done_prefix(text: &str) -> Option<u64> {
    let (size, missing) = status_ranges(text)?;
    Some(missing.first().map_or(size, |m| m.0))
}

/// Where the last byte an lftp status file calls done ends: a file shorter
/// than that lost data the status file still counts.
fn done_end(text: &str) -> Option<u64> {
    let (size, missing) = status_ranges(text)?;
    Some(match missing.last() {
        Some(&(pos, limit)) if limit >= size => pos,
        _ => size,
    })
}

/// An lftp status file's size and the ranges still missing, in order.
fn status_ranges(text: &str) -> Option<(u64, Vec<(u64, u64)>)> {
    let mut size = None;
    let mut pos: BTreeMap<usize, u64> = BTreeMap::new();
    let mut limit: BTreeMap<usize, u64> = BTreeMap::new();
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let (key, value) = line.split_once('=')?;
        let value: u64 = value.parse().ok()?;
        if key == "size" {
            size = Some(value);
            continue;
        }
        let (i, what) = key.split_once('.')?;
        let i: usize = i.parse().ok()?;
        match what {
            "pos" => pos.insert(i, value),
            "limit" => limit.insert(i, value),
            _ => return None,
        };
    }
    let size = size?;
    // A lone 0.pos means lftp fetched in one piece, to the end.
    let mut missing: Vec<(u64, u64)> = pos
        .iter()
        .map(|(i, p)| {
            (
                (*p).min(size),
                limit.get(i).copied().unwrap_or(size).min(size),
            )
        })
        .filter(|(p, l)| p < l)
        .collect();
    missing.sort_unstable();
    Some((size, missing))
}

/// Leaves `path` so that `pget -c` can only resume from bytes that are
/// really there. `remote` is the seedbox size, if known.
fn make_safe(path: &Path, remote: Option<u64>) -> io::Result<()> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_file() => m,
        Ok(_) => return Ok(()),
        // A status file without its data would have lftp write into the
        // middle of a new, empty file.
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return remove_if_there(&status_path(path));
        }
        Err(e) => return Err(e),
    };
    let status = status_path(path);
    let len = meta.len();
    match std::fs::read_to_string(&status) {
        // lftp's own record (or ours), as long as the file still holds
        // everything it calls done.
        Ok(text) if done_end(&text).is_some_and(|end| len > 0 && len >= end) => return Ok(()),
        Ok(_) => {
            warn!(file = %path.display(), "lftp status file doesn't fit the file; not trusted");
            remove_if_there(&status)?;
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let file = std::fs::OpenOptions::new().write(true).open(path)?;
    let solid = solid_prefix(&file, len)?;
    match remote {
        // Complete and whole: nothing to resume.
        Some(r) if len == r && solid == len => return Ok(()),
        // Bigger than on the seedbox: lftp starts it over itself.
        Some(r) if len > r => return Ok(()),
        // Size unknown and no holes: trust it as lftp would.
        None if solid == len => return Ok(()),
        _ => {}
    }
    if solid < len {
        warn!(
            file = %path.display(),
            from = len,
            to = solid,
            "partial download has gaps and no lftp status file; resuming from the last solid byte"
        );
        file.set_len(solid)?;
    }
    write_status(&status, solid)
}

/// A status file saying bytes `0..done` are done and the rest is not. lftp
/// stretches the last range to the real size when the file is bigger.
fn write_status(status: &Path, done: u64) -> io::Result<()> {
    let tmp = with_suffix(status, ".tmp");
    std::fs::write(&tmp, format!("size={done}\n0.pos={done}\n0.limit={done}\n"))?;
    std::fs::rename(&tmp, status)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    #[test]
    fn a_file_put_in_place_of_seedsyncs_is_not_seedsyncs() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path();
        assert_eq!(take(dir, "a", false).unwrap(), Ok(()));
        std::fs::write(dir.join("a"), b"partial").unwrap();
        // Unstamped (a crash before any stamp): still trusted.
        assert!(owns(dir, "a", false));
        stamp(dir, "a").unwrap();
        // Written to in place: still SeedSync's.
        std::fs::write(dir.join("a"), b"partial, more").unwrap();
        assert!(owns(dir, "a", false));
        assert_eq!(take(dir, "a", false).unwrap(), Ok(()));
        // Deleted and replaced by the user's own file, even next to an old
        // progress file: not SeedSync's, left alone.
        std::fs::remove_file(dir.join("a")).unwrap();
        let keep = dir.join("hold");
        std::fs::write(&keep, b"x").unwrap(); // so the inode isn't reused
        std::fs::write(dir.join("a"), b"mine").unwrap();
        std::fs::write(dir.join("a.lftp-pget-status"), b"size=4\n").unwrap();
        assert!(!owns(dir, "a", false));
        assert!(take(dir, "a", false).unwrap().is_err());
        assert_eq!(std::fs::read(dir.join("a")).unwrap(), b"mine");
    }

    #[test]
    fn status_files_are_read_as_lftp_writes_them() {
        let two = "size=100\n0.pos=30\n0.limit=50\n1.pos=80\n1.limit=100\n";
        assert_eq!(done_prefix(two), Some(30));
        assert_eq!(done_end(two), Some(80));
        // Chunk 0 done; one still running.
        assert_eq!(
            done_prefix("size=100\n0.pos=50\n0.limit=50\n1.pos=70\n1.limit=80\n"),
            Some(70)
        );
        assert_eq!(
            done_end("size=100\n0.pos=50\n0.limit=50\n1.pos=70\n1.limit=80\n"),
            Some(100)
        );
        // Fetched in one piece.
        assert_eq!(done_prefix("size=100\n0.pos=40\n"), Some(40));
        assert_eq!(done_prefix("size=100\n0.pos=100\n"), Some(100));
        assert_eq!(done_prefix("garbage"), None);
        assert_eq!(done_prefix("size=1\n0.when=2\n"), None);
    }

    /// From the gap thread's review: a status file whose data file is gone
    /// or empty would have lftp write into the middle of a new file.
    #[test]
    fn a_status_file_without_its_data_starts_over() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("a.bin");
        let status = status_path(&p);
        std::fs::write(&status, "size=100\n0.pos=60\n0.limit=100\n").unwrap();
        assert_eq!(
            prepare(&p, false, &[(PathBuf::new(), 100)], 4).unwrap(),
            Start::Fresh
        );
        assert!(!status.exists());
        std::fs::write(&p, b"").unwrap();
        std::fs::write(&status, "size=100\n0.pos=60\n0.limit=100\n").unwrap();
        assert_eq!(
            prepare(&p, false, &[(PathBuf::new(), 100)], 4).unwrap(),
            Start::Fresh
        );
        assert!(!status.exists());
        // In a folder too.
        let dir = d.path().join("Show");
        std::fs::create_dir(&dir).unwrap();
        let s2 = status_path(&dir.join("e1"));
        std::fs::write(&s2, "size=300000\n0.pos=200000\n0.limit=300000\n").unwrap();
        prepare(&dir, true, &[(PathBuf::from("e1"), 300_000)], 4).unwrap();
        assert!(!s2.exists());
    }

    /// A status file that counts bytes the (shorter) file no longer has is
    /// not trusted; the file is cut back to what it really holds.
    #[test]
    fn a_status_file_ahead_of_its_data_is_not_trusted() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("a.bin");
        std::fs::write(&p, vec![1u8; 50]).unwrap();
        std::fs::write(status_path(&p), "size=100\n0.pos=90\n0.limit=100\n").unwrap();
        prepare(&p, false, &[(PathBuf::new(), 100)], 4).unwrap();
        assert_eq!(
            std::fs::read_to_string(status_path(&p)).unwrap(),
            "size=50\n0.pos=50\n0.limit=50\n"
        );
    }

    /// From the gap thread's review: a folder file lftp continues with a
    /// plain get (one connection, or under 128 KiB) is cut back to the part
    /// done from the start, by its status file, which is then removed.
    #[test]
    fn a_plain_get_continues_only_from_the_done_part() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("Show");
        std::fs::create_dir(&dir).unwrap();
        let big = dir.join("big");
        std::fs::write(&big, vec![7u8; 1_600_000]).unwrap();
        std::fs::write(
            status_path(&big),
            "size=2000000\n0.pos=600000\n0.limit=1000000\n1.pos=1600000\n1.limit=2000000\n",
        )
        .unwrap();
        let small = dir.join("small");
        std::fs::write(&small, vec![7u8; 1000]).unwrap();
        std::fs::write(status_path(&small), "size=100000\n0.pos=400\n").unwrap();
        let whole = dir.join("whole");
        std::fs::write(&whole, vec![7u8; 1000]).unwrap();
        let files = [
            (PathBuf::from("big"), 2_000_000),
            (PathBuf::from("small"), 100_000),
            (PathBuf::from("whole"), 1000),
        ];
        // With 4 connections the big file goes through pget: kept as is.
        prepare(&dir, true, &files, 4).unwrap();
        assert_eq!(std::fs::metadata(&big).unwrap().len(), 1_600_000);
        assert!(status_path(&big).exists());
        assert_eq!(std::fs::metadata(&small).unwrap().len(), 400);
        assert!(!status_path(&small).exists());
        // With one, it doesn't.
        prepare(&dir, true, &files, 1).unwrap();
        assert_eq!(std::fs::metadata(&big).unwrap().len(), 600_000);
        assert!(!status_path(&big).exists());
        assert_eq!(std::fs::metadata(&whole).unwrap().len(), 1000);
    }

    /// Copies `from` to a new file at `to` with the same modification time,
    /// as Unraid's mover does between cache and array (new inode).
    fn move_like_the_mover(from: &Path, to: &Path) {
        let t = std::fs::metadata(from).unwrap().modified().unwrap();
        let tmp = with_suffix(to, ".moving");
        std::fs::copy(from, &tmp).unwrap();
        File::options()
            .write(true)
            .open(&tmp)
            .unwrap()
            .set_modified(t)
            .unwrap();
        std::fs::rename(&tmp, to).unwrap();
    }

    /// The coordinator's question: on an Unraid user share the device and
    /// inode numbers change with a remount, a restart or the mover. A file
    /// unchanged since the stamp is still SeedSync's; a different one with
    /// the same size isn't.
    #[test]
    fn a_file_with_new_numbers_but_unchanged_is_still_seedsyncs() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path();
        assert_eq!(take(dir, "a", false).unwrap(), Ok(()));
        let mut data = vec![3u8; 300_000];
        data[299_999] = 9;
        std::fs::write(dir.join("a"), &data).unwrap();
        stamp(dir, "a").unwrap();
        let before = identity(dir, "a").unwrap();
        move_like_the_mover(&dir.join("a"), &dir.join("a"));
        assert_ne!(identity(dir, "a").unwrap(), before, "new inode");
        assert!(owns(dir, "a", false));
        assert_eq!(take(dir, "a", false).unwrap(), Ok(()));
        // Restamped with the new numbers.
        assert_eq!(
            marker_identity(dir, "a"),
            Some(Some(identity(dir, "a").unwrap()))
        );

        // Someone else's file of the same size and date: not SeedSync's.
        let t = std::fs::metadata(dir.join("a"))
            .unwrap()
            .modified()
            .unwrap();
        let mut other = data.clone();
        other[299_999] = 8;
        let tmp = dir.join("other");
        std::fs::write(&tmp, &other).unwrap();
        File::options()
            .write(true)
            .open(&tmp)
            .unwrap()
            .set_modified(t)
            .unwrap();
        std::fs::rename(&tmp, dir.join("a")).unwrap();
        assert!(!owns(dir, "a", false));
        assert!(take(dir, "a", false).unwrap().is_err());
    }

    #[test]
    fn a_folder_with_new_numbers_but_unchanged_is_still_seedsyncs() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path();
        assert_eq!(take(dir, "Show", true).unwrap(), Ok(()));
        std::fs::create_dir_all(dir.join("Show/Sub")).unwrap();
        std::fs::write(dir.join("Show/e1"), b"one").unwrap();
        std::fs::write(dir.join("Show/Sub/e2"), b"two").unwrap();
        stamp(dir, "Show").unwrap();
        // Moved as a whole: a new folder with the same files and dates.
        std::fs::create_dir(dir.join("keep")).unwrap();
        std::fs::create_dir_all(dir.join("Show2/Sub")).unwrap();
        move_like_the_mover(&dir.join("Show/e1"), &dir.join("Show2/e1"));
        move_like_the_mover(&dir.join("Show/Sub/e2"), &dir.join("Show2/Sub/e2"));
        std::fs::remove_dir_all(dir.join("Show")).unwrap();
        std::fs::rename(dir.join("Show2"), dir.join("Show")).unwrap();
        assert!(owns(dir, "Show", true));
        // A file added by someone else: no longer provably SeedSync's.
        std::fs::write(dir.join("Show/extra"), b"x").unwrap();
        assert!(!owns(dir, "Show", true));
    }

    #[test]
    fn a_folder_put_in_place_of_seedsyncs_is_not_seedsyncs() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path();
        assert_eq!(take(dir, "Show", true).unwrap(), Ok(()));
        std::fs::create_dir(dir.join("Show")).unwrap();
        stamp(dir, "Show").unwrap();
        assert!(owns(dir, "Show", true));
        std::fs::remove_dir(dir.join("Show")).unwrap();
        std::fs::create_dir(dir.join("keep")).unwrap();
        std::fs::create_dir(dir.join("Show")).unwrap();
        assert!(!owns(dir, "Show", true));
        assert!(take(dir, "Show", true).unwrap().is_err());
    }

    /// SeedSync's own file deleted, then downloaded again: the new file is
    /// SeedSync's (the old stamp is forgotten when nothing is there).
    #[test]
    fn a_fresh_start_forgets_the_old_file() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path();
        assert_eq!(take(dir, "a", false).unwrap(), Ok(()));
        std::fs::write(dir.join("a"), b"one").unwrap();
        stamp(dir, "a").unwrap();
        std::fs::remove_file(dir.join("a")).unwrap();
        assert_eq!(take(dir, "a", false).unwrap(), Ok(()));
        std::fs::write(dir.join("hold"), b"x").unwrap();
        std::fs::write(dir.join("a"), b"two").unwrap();
        assert!(owns(dir, "a", false));
        assert_eq!(take(dir, "a", false).unwrap(), Ok(()));
    }

    #[test]
    fn a_download_from_before_claims_is_adopted_and_stamped() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path();
        std::fs::write(dir.join("a"), b"half").unwrap();
        std::fs::write(
            dir.join("a.lftp-pget-status"),
            b"size=8\n0.pos=4\n0.limit=8\n",
        )
        .unwrap();
        assert_eq!(take(dir, "a", false).unwrap(), Ok(()));
        assert!(matches!(marker_identity(dir, "a"), Some(Some(_))));
    }

    use std::os::unix::fs::FileExt;

    const MIB: u64 = 1024 * 1024;

    /// A file the way lftp leaves it: some data at the start, a run of data
    /// further on, holes in between.
    fn holey(path: &Path) {
        let f = File::create(path).unwrap();
        f.write_all_at(&vec![7u8; 300_000], 0).unwrap();
        f.write_all_at(&vec![9u8; 500_000], 8 * MIB).unwrap();
        f.set_len(16 * MIB).unwrap();
    }

    fn holes_supported(dir: &Path) -> bool {
        let p = dir.join("probe");
        let f = File::create(&p).unwrap();
        f.set_len(4 * MIB).unwrap();
        let ok = rustix::fs::seek(&f, rustix::fs::SeekFrom::Hole(0)).is_ok_and(|h| h == 0);
        std::fs::remove_file(&p).unwrap();
        ok
    }

    #[test]
    fn solid_prefix_stops_before_the_first_hole() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("f");
        holey(&p);
        let f = File::open(&p).unwrap();
        let solid = solid_prefix(&f, 16 * MIB).unwrap();
        assert!(solid <= 300_000, "{solid}");
        // A dense file is trusted whole.
        std::fs::write(&p, vec![1u8; 100_000]).unwrap();
        let f = File::open(&p).unwrap();
        assert_eq!(solid_prefix(&f, 100_000).unwrap(), 100_000);
    }

    #[test]
    fn gappy_partial_is_cut_back_and_gets_a_status_file() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("big.bin");
        holey(&p);
        assert_eq!(
            prepare(&p, false, &[(PathBuf::new(), 20 * MIB)], 4).unwrap(),
            Start::Continue
        );
        let len = std::fs::metadata(&p).unwrap().len();
        assert!(len <= 300_000, "{len}");
        // Everything kept is data that was written.
        assert!(std::fs::read(&p).unwrap().iter().all(|b| *b == 7));
        assert_eq!(
            std::fs::read_to_string(status_path(&p)).unwrap(),
            format!("size={len}\n0.pos={len}\n0.limit={len}\n")
        );
        // Ready now: a second look changes nothing.
        prepare(&p, false, &[(PathBuf::new(), 20 * MIB)], 4).unwrap();
        assert_eq!(std::fs::metadata(&p).unwrap().len(), len);
    }

    #[test]
    fn full_length_file_with_holes_is_not_taken_as_complete() {
        let d = tempfile::tempdir().unwrap();
        if !holes_supported(d.path()) {
            return;
        }
        let p = d.path().join("big.bin");
        holey(&p);
        prepare(&p, false, &[(PathBuf::new(), 16 * MIB)], 4).unwrap();
        assert!(std::fs::metadata(&p).unwrap().len() <= 300_000);
        assert!(status_path(&p).exists());
    }

    #[test]
    fn files_with_lftp_status_and_complete_files_are_left_alone() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("a");
        holey(&p);
        std::fs::write(
            status_path(&p),
            "size=16777216\n0.pos=0\n0.limit=16777216\n",
        )
        .unwrap();
        prepare(&p, false, &[(PathBuf::new(), 16 * MIB)], 4).unwrap();
        assert_eq!(std::fs::metadata(&p).unwrap().len(), 16 * MIB);

        let done = d.path().join("done");
        std::fs::write(&done, vec![3u8; 200_000]).unwrap();
        prepare(&done, false, &[(PathBuf::new(), 200_000)], 4).unwrap();
        assert_eq!(std::fs::metadata(&done).unwrap().len(), 200_000);
        assert!(!status_path(&done).exists());
    }

    #[test]
    fn nothing_on_disk_starts_fresh() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("new.bin");
        assert_eq!(
            prepare(&p, false, &[(PathBuf::new(), MIB)], 4).unwrap(),
            Start::Fresh
        );
        assert!(!status_path(&p).exists());
    }

    #[test]
    fn dense_partial_without_status_gets_one_so_new_segments_are_covered() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("seq.bin");
        std::fs::write(&p, vec![5u8; 700_000]).unwrap();
        prepare(&p, false, &[(PathBuf::new(), 10 * MIB)], 4).unwrap();
        assert_eq!(std::fs::metadata(&p).unwrap().len(), 700_000);
        assert_eq!(
            std::fs::read_to_string(status_path(&p)).unwrap(),
            "size=700000\n0.pos=700000\n0.limit=700000\n"
        );
    }

    #[test]
    fn folder_files_and_temp_files_are_checked() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("Show");
        std::fs::create_dir_all(dir.join("Sub")).unwrap();
        holey(&dir.join("Sub/e01.mkv"));
        holey(&with_suffix(&dir.join("e02.mkv"), LFTP_TEMP_SUFFIX));
        std::fs::write(dir.join("done.nfo"), b"complete").unwrap();
        let files = vec![
            (PathBuf::from("Sub/e01.mkv"), 20 * MIB),
            (PathBuf::from("e02.mkv"), 20 * MIB),
            (PathBuf::from("done.nfo"), 8),
            (PathBuf::from("not-yet.mkv"), MIB),
        ];
        prepare(&dir, true, &files, 4).unwrap();
        assert!(std::fs::metadata(dir.join("Sub/e01.mkv")).unwrap().len() <= 300_000);
        assert!(status_path(&dir.join("Sub/e01.mkv")).exists());
        let temp = with_suffix(&dir.join("e02.mkv"), LFTP_TEMP_SUFFIX);
        assert!(std::fs::metadata(&temp).unwrap().len() <= 300_000);
        assert!(status_path(&temp).exists());
        assert!(!status_path(&dir.join("done.nfo")).exists());
        assert!(!dir.join("not-yet.mkv").exists());
    }
}
