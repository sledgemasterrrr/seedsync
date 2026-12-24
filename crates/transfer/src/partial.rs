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
use std::fs::File;
use std::io::{self, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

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

// ---------- who owns what is on disk ----------

/// Suffix of a marker being rewritten; never a claim itself.
pub const STAMP_TMP: &str = ".seedsync-stamp-tmp";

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

/// How sure SeedSync is that what is at `local_dir/name` is its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ownership {
    /// Not SeedSync's (or nothing says it is): left alone.
    No,
    /// Probably SeedSync's: its marker's file under other device and inode
    /// numbers but with the same content proof, a download SeedSync took
    /// up again without having named its file, or lftp's records from
    /// before claims. It may be resumed, but never deleted or cut: if it
    /// turns out wrong, it is left and the item downloaded beside it.
    Adopted,
    /// SeedSync's for certain: the very file its marker names (or nothing
    /// is there yet).
    Sure,
}

/// What [`Ownership`] `local_dir/name` has. See [`owns`].
pub fn ownership(local_dir: &Path, name: &str, is_dir: bool) -> Ownership {
    match read_marker(local_dir, name) {
        Marker::Unreadable => Ownership::No,
        Marker::Empty => {
            if exists(local_dir, name) {
                // Claimed, written, but never named (SeedSync stopped
                // before it could): most likely its own, not certainly.
                Ownership::Adopted
            } else {
                Ownership::Sure
            }
        }
        Marker::Stamped { stamp, adopted, .. } => {
            let Some(now) = identity(local_dir, name) else {
                return Ownership::Sure;
            };
            if now == stamp.id {
                if adopted {
                    Ownership::Adopted
                } else {
                    Ownership::Sure
                }
            } else if stamp
                .proof
                .is_some_and(|p| content_proof(local_dir, name) == Some(p))
            {
                Ownership::Adopted
            } else {
                Ownership::No
            }
        }
        Marker::None => {
            if is_dir {
                return Ownership::No;
            }
            let target = local_dir.join(name);
            let temp = with_suffix(&target, LFTP_TEMP_SUFFIX);
            if status_path(&target).exists() || temp.exists() || status_path(&temp).exists() {
                Ownership::Adopted
            } else {
                Ownership::No
            }
        }
    }
}

/// True if what is at `local_dir/name` is SeedSync's own unfinished work:
/// it has a job marker, or (for a single file) a download record or temp
/// file of lftp's or SeedSync's. Only such data may be resumed; see
/// [`owns_surely`] for what may be deleted. Anything else was there before
/// and is left alone.
///
/// A marker records which file it belongs to (see [`stamp`]): if what is
/// there now is another file (the user deleted SeedSync's and put their
/// own under that name), it isn't SeedSync's, whatever else is around. A
/// marker that can't be read means it isn't.
///
/// On a network or FUSE share (an Unraid user share) the device and inode
/// numbers can change with a remount, a restart or the mover, so a file
/// whose numbers differ still counts as SeedSync's (adopted) if it is
/// unchanged since the stamp: same size, modification time and first and
/// last bytes (for a folder, the same files with the same sizes and times).
pub fn owns(local_dir: &Path, name: &str, is_dir: bool) -> bool {
    ownership(local_dir, name, is_dir) != Ownership::No
}

/// True only if `local_dir/name` is certainly SeedSync's own, so parts of
/// it may be deleted (a file that came out wrong).
pub fn owns_surely(local_dir: &Path, name: &str, is_dir: bool) -> bool {
    ownership(local_dir, name, is_dir) == Ownership::Sure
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

/// A job marker as read from disk.
enum Marker {
    None,
    /// There, but it can't be read or makes no sense: not SeedSync's.
    Unreadable,
    /// Claimed before anything was written; names no file yet.
    Empty,
    Stamped {
        stamp: Stamp,
        /// Taken up without certainty ([`Ownership::Adopted`]): stays so
        /// for the rest of this download.
        adopted: bool,
        /// Copied into the fetch folder once already (see [`mark_copied`]).
        copied: bool,
    },
}

const ADOPTED: &str = "adopted";
const COPIED: &str = "copied";

fn read_marker(local_dir: &Path, name: &str) -> Marker {
    let path = marker(local_dir, name);
    match std::fs::symlink_metadata(&path) {
        Ok(m) if m.is_file() => {}
        Ok(_) => return Marker::Unreadable,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Marker::None,
        Err(_) => return Marker::Unreadable,
    }
    let Ok(text) = std::fs::read_to_string(path) else {
        return Marker::Unreadable;
    };
    if text.trim().is_empty() {
        return Marker::Empty;
    }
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
    let Some(id) = id else {
        return Marker::Unreadable;
    };
    let mut proof = None;
    let mut adopted = false;
    let mut copied = false;
    for line in lines {
        if let Some(p) = line.strip_prefix("proof ") {
            match from_hex(p) {
                Some(p) => proof = Some(p),
                None => return Marker::Unreadable,
            }
        } else if line == ADOPTED {
            adopted = true;
        } else if line == COPIED {
            copied = true;
        } else if !line.is_empty() {
            return Marker::Unreadable;
        }
    }
    Marker::Stamped {
        stamp: Stamp { id, proof },
        adopted,
        copied,
    }
}

/// `None`: no marker. `Some(None)`: a marker that names no file yet (or
/// can't be read). `Some(Some(stamp))`: the file it belongs to.
#[cfg(test)]
fn marker_stamp(local_dir: &Path, name: &str) -> Option<Option<Stamp>> {
    match read_marker(local_dir, name) {
        Marker::None => None,
        Marker::Unreadable | Marker::Empty => Some(None),
        Marker::Stamped { stamp, .. } => Some(Some(stamp)),
    }
}

#[cfg(test)]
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

/// What was at `local_dir/name` at one moment: every file of it, and what
/// is needed to tell later whether it is still the same.
#[derive(Debug, Clone)]
pub struct Contents {
    /// The item's own identity.
    id: FileId,
    /// Every file by full path (for a single file also its lftp temp file
    /// and both engines' records).
    files: std::collections::BTreeMap<PathBuf, std::fs::Metadata>,
    /// See [`content_proof`].
    proof: Option<[u8; 32]>,
}

impl Contents {
    /// The file that was at `path`, if there was one.
    pub fn file(&self, path: &Path) -> Option<&std::fs::Metadata> {
        self.files.get(path)
    }

    /// True if `now` is exactly the same: the same files (not only equal
    /// ones), none written or changed since. For a short time only: a
    /// remount or Unraid's mover gives files new numbers.
    pub fn untouched(&self, now: &Contents) -> bool {
        let version = |m: &std::fs::Metadata| {
            (
                (m.dev(), m.ino(), m.len()),
                (m.mtime(), m.mtime_nsec()),
                (m.ctime(), m.ctime_nsec()),
            )
        };
        self.id == now.id
            && self.proof == now.proof
            && self.files.len() == now.files.len()
            && self
                .files
                .iter()
                .zip(&now.files)
                .all(|((p, a), (q, b))| p == q && version(a) == version(b))
    }
}

/// Lists what is at `local_dir/name` now. The dates are read before any
/// byte, so a write in between shows as a difference to a later listing.
pub fn contents(local_dir: &Path, name: &str) -> io::Result<Contents> {
    let target = local_dir.join(name);
    let temp = with_suffix(&target, LFTP_TEMP_SUFFIX);
    let path = if std::fs::symlink_metadata(&target).is_ok() {
        target.clone()
    } else {
        temp.clone()
    };
    let meta = std::fs::symlink_metadata(&path)?;
    let mut files = std::collections::BTreeMap::new();
    let proof = if meta.is_dir() {
        let mut todo = vec![path.clone()];
        while let Some(dir) = todo.pop() {
            for e in std::fs::read_dir(&dir)? {
                let p = e?.path();
                let m = std::fs::symlink_metadata(&p)?;
                if m.is_dir() {
                    todo.push(p);
                } else {
                    files.insert(p, m);
                }
            }
        }
        folder_proof(&path, &files)
    } else {
        for data in [&target, &temp] {
            let [status, source] = records_of(data);
            for p in [data.clone(), status, source] {
                match std::fs::symlink_metadata(&p) {
                    Ok(m) => drop(files.insert(p, m)),
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e),
                }
            }
        }
        file_proof(&path, &meta)
    };
    Ok(Contents {
        id: file_id(&meta),
        files,
        proof,
    })
}

/// What `local_dir/name` (or its lftp temp file) holds, independent of
/// device and inode numbers: for a file its size, modification time and
/// first and last 64 KiB; for a folder every file in it by path, with its
/// size and modification time. `None` if it can't be read, and for an
/// empty folder.
fn content_proof(local_dir: &Path, name: &str) -> Option<[u8; 32]> {
    contents(local_dir, name).ok()?.proof
}

fn hash_stamp(h: &mut sha2::Sha256, m: &std::fs::Metadata) {
    use sha2::Digest;
    h.update(m.len().to_le_bytes());
    let t = m
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos());
    h.update(t.to_le_bytes());
}

fn folder_proof(
    root: &Path,
    files: &std::collections::BTreeMap<PathBuf, std::fs::Metadata>,
) -> Option<[u8; 32]> {
    use sha2::{Digest, Sha256};
    // An empty folder proves nothing: anyone could have made it.
    if files.is_empty() {
        return None;
    }
    let mut h = Sha256::new();
    h.update(b"dir\0");
    for (path, m) in files {
        let rel = path.strip_prefix(root).ok()?;
        h.update(rel.as_os_str().as_encoded_bytes());
        h.update(b"\0");
        hash_stamp(&mut h, m);
    }
    Some(h.finalize().into())
}

fn file_proof(path: &Path, meta: &std::fs::Metadata) -> Option<[u8; 32]> {
    use sha2::{Digest, Sha256};
    use std::io::{Read, Seek, SeekFrom};
    let mut h = Sha256::new();
    h.update(b"file\0");
    hash_stamp(&mut h, meta);
    let mut f = File::open(path).ok()?;
    let len = meta.len();
    let mut buf = Vec::new();
    Read::by_ref(&mut f)
        .take(PROOF_EDGE)
        .read_to_end(&mut buf)
        .ok()?;
    if len > PROOF_EDGE {
        f.seek(SeekFrom::Start(
            len.saturating_sub(PROOF_EDGE).max(PROOF_EDGE),
        ))
        .ok()?;
        f.take(PROOF_EDGE).read_to_end(&mut buf).ok()?;
    }
    h.update(&buf);
    Some(h.finalize().into())
}

/// Records in SeedSync's marker which file `local_dir/name` is now, so a
/// different file put there later is recognised as not SeedSync's. Does
/// nothing without a marker or a file. Called whenever SeedSync knows the
/// file there is its own: when it takes it up again and when an engine run
/// ends. On a share where the identity isn't stable, a mismatch only makes
/// SeedSync fetch beside the file instead of resuming it.
pub fn stamp(local_dir: &Path, name: &str) -> io::Result<()> {
    let (adopted, copied) = match read_marker(local_dir, name) {
        Marker::None | Marker::Unreadable => return Ok(()),
        Marker::Empty => (false, false),
        Marker::Stamped {
            adopted, copied, ..
        } => (adopted, copied),
    };
    // What was there when it was copied stays written down as it was.
    if copied {
        return Ok(());
    }
    // Outside SeedSync's own fetch folder, a marker naming another file
    // than the one there now is never moved over to it: that file isn't
    // SeedSync's, and stays so.
    if !in_fetch_folder(local_dir) && ownership(local_dir, name, false) == Ownership::No {
        return Ok(());
    }
    write_stamp(local_dir, name, adopted)
}

/// Notes that `local_dir/name`, only probably SeedSync's, was copied into
/// the fetch folder to be continued there (or can't be), so it isn't copied
/// again. `was` is what was there before the first byte was copied: only
/// that version may ever be replaced (see [`copied`]). Only the marker is
/// written; the file stays as it is, and stays only probably SeedSync's.
pub fn mark_copied(local_dir: &Path, name: &str, was: &Contents) -> io::Result<()> {
    std::fs::create_dir_all(local_dir.join(seedsync_core::JOBS_DIR))?;
    write_marker(local_dir, name, was.id, was.proof, true, true)
}

/// True if [`mark_copied`] noted `local_dir/name`, and it is still that
/// file.
pub fn was_copied(local_dir: &Path, name: &str, is_dir: bool) -> bool {
    matches!(
        read_marker(local_dir, name),
        Marker::Stamped { copied: true, .. }
    ) && ownership(local_dir, name, is_dir) != Ownership::No
}

/// What became of an unfinished download that was copied into the fetch
/// folder (see [`mark_copied`]).
#[derive(Debug, Clone)]
pub enum Copied {
    /// It never was, or nothing is there any more.
    No,
    /// It is as it was before it was copied: these files, and no others.
    Unchanged(Contents),
    /// Changed since: what is there now is a version SeedSync never saw,
    /// so it is kept rather than replaced.
    Changed,
}

/// See [`Copied`]. What can't be read counts as changed.
pub fn copied(local_dir: &Path, name: &str) -> Copied {
    let Marker::Stamped {
        copied: true,
        stamp,
        ..
    } = read_marker(local_dir, name)
    else {
        return Copied::No;
    };
    match contents(local_dir, name) {
        Ok(now) if stamp.proof.is_some() && stamp.proof == now.proof => Copied::Unchanged(now),
        Err(e) if e.kind() == io::ErrorKind::NotFound && !exists(local_dir, name) => Copied::No,
        _ => Copied::Changed,
    }
}

/// True for [`Copied::Changed`].
pub fn changed_since_copied(local_dir: &Path, name: &str) -> bool {
    matches!(copied(local_dir, name), Copied::Changed)
}

/// Writes the marker of `local_dir/name` naming the file there now.
fn write_stamp(local_dir: &Path, name: &str, adopted: bool) -> io::Result<()> {
    let Some(id) = identity(local_dir, name) else {
        return Ok(());
    };
    let proof = content_proof(local_dir, name);
    write_marker(local_dir, name, id, proof, adopted, false)
}

fn write_marker(
    local_dir: &Path,
    name: &str,
    (dev, ino, born): FileId,
    proof: Option<[u8; 32]>,
    adopted: bool,
    copied: bool,
) -> io::Result<()> {
    let proof = proof
        .map(|p| format!("proof {}\n", to_hex(&p)))
        .unwrap_or_default();
    let path = marker(local_dir, name);
    let tmp = with_suffix(&path, STAMP_TMP);
    {
        let mut f = File::create(&tmp)?;
        let mut flag = String::new();
        if adopted {
            flag.push_str(ADOPTED);
            flag.push('\n');
        }
        if copied {
            flag.push_str(COPIED);
            flag.push('\n');
        }
        io::Write::write_all(
            &mut f,
            format!("{dev} {ino} {born}\n{proof}{flag}").as_bytes(),
        )?;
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
    match ownership(local_dir, name, is_dir) {
        Ownership::Sure => {
            stamp(local_dir, name)?;
            Ok(Ok(()))
        }
        Ownership::Adopted if !in_fetch_folder(local_dir) => {
            // Probably SeedSync's, but not surely: never written to in the
            // download folder. The supervisor copies it into the fetch
            // folder and goes on there.
            Ok(Err(NotOurs(name.to_owned())))
        }
        Ownership::Adopted => {
            // Taken up again, but only as probably SeedSync's: recorded
            // so, with which file it is now.
            if matches!(read_marker(local_dir, name), Marker::None) {
                claim(local_dir, name)?;
            }
            write_stamp(local_dir, name, true)?;
            Ok(Ok(()))
        }
        Ownership::No => Ok(Err(NotOurs(name.to_owned()))),
    }
}

/// Names the file of a download under way as soon as it is there, so a
/// hard kill or power cut later leaves it surely SeedSync's (resumed in
/// place) instead of only probably (continued on a copy). Only a claim
/// that names nothing yet is filled in. Called by the engines every second
/// or two while they run; a failure is only logged.
pub(crate) fn name_if_unnamed(local_dir: &Path, name: &str) {
    if matches!(read_marker(local_dir, name), Marker::Empty)
        && exists(local_dir, name)
        && let Err(e) = write_stamp(local_dir, name, false)
    {
        tracing::warn!(%name, error = %e, "could not record which file the download is");
    }
}

/// Records which file a download that just ended (finished, stopped or
/// failed) is, so it is resumed as surely SeedSync's and one the user puts
/// there instead is never taken for it. A failure only means the next try
/// treats it as probably SeedSync's.
pub(crate) async fn stamp_after(local_dir: &Path, name: &str) {
    let (dir, item) = (local_dir.to_owned(), name.to_owned());
    if let Ok(Err(e)) = tokio::task::spawn_blocking(move || stamp(&dir, &item)).await {
        tracing::warn!(%name, error = %e, "could not record which file the download is");
    }
}

/// True for SeedSync's own fetch folder, where nobody else's files are.
fn in_fetch_folder(dir: &Path) -> bool {
    dir.file_name() == Some(std::ffi::OsStr::new(seedsync_core::FETCH_DIR))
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

/// Where the native engine notes which seedbox file the bytes of `part`
/// came from. Hidden, and ending in the status suffix so the scans never
/// list it.
pub fn source_path(part: &Path) -> PathBuf {
    let mut name = std::ffi::OsString::from(".seedsync-source-");
    name.push(part.file_name().unwrap_or_default());
    name.push(LFTP_STATUS_SUFFIX);
    part.with_file_name(name)
}

/// The records both engines keep next to a partial file `path` (lftp's
/// status file and the native engine's source note). They describe that
/// file's bytes only.
pub fn records_of(path: &Path) -> [PathBuf; 2] {
    [status_path(path), source_path(path)]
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

    /// dot's sixth review, point 2: a stamp (as at the end of a download,
    /// also a stopped or failed one) never moves a marker over to another
    /// file put in place of SeedSync's: that file stays not SeedSync's.
    #[test]
    fn a_stamp_never_takes_over_a_file_put_in_place_of_seedsyncs() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path();
        assert_eq!(take(dir, "a", false).unwrap(), Ok(()));
        std::fs::write(dir.join("a"), b"partial").unwrap();
        stamp(dir, "a").unwrap();
        std::fs::remove_file(dir.join("a")).unwrap();
        std::fs::write(dir.join("hold"), b"x").unwrap(); // so the inode isn't reused
        std::fs::write(dir.join("a"), b"the user's, longer").unwrap();
        assert_eq!(ownership(dir, "a", false), Ownership::No);
        stamp(dir, "a").unwrap();
        assert_eq!(ownership(dir, "a", false), Ownership::No);
        assert!(take(dir, "a", false).unwrap().is_err());
        assert_eq!(std::fs::read(dir.join("a")).unwrap(), b"the user's, longer");
    }

    /// dot's fourth review: a marker that can't be read, or makes no
    /// sense, means "not ours"; one claimed and written but never named
    /// (a crash) is resumed but never deleted; a fresh one is certain.
    #[test]
    fn only_a_named_file_is_surely_seedsyncs() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path();
        assert_eq!(take(dir, "a", false).unwrap(), Ok(()));
        assert!(owns_surely(dir, "a", false), "nothing there yet");
        std::fs::write(dir.join("a"), b"partial").unwrap();
        assert_eq!(ownership(dir, "a", false), Ownership::Adopted);
        stamp(dir, "a").unwrap();
        assert_eq!(ownership(dir, "a", false), Ownership::Sure);

        // A crash before the stamp: probably SeedSync's, never written to
        // in the download folder (dot's fifth review). In the fetch folder,
        // SeedSync's alone, it is taken up again, and adopted for good.
        let fetch = dir.join(seedsync_core::FETCH_DIR);
        std::fs::create_dir(&fetch).unwrap();
        for d in [dir, fetch.as_path()] {
            assert_eq!(take(d, "b", false).unwrap(), Ok(()));
            std::fs::write(d.join("b"), b"partial").unwrap();
        }
        assert!(take(dir, "b", false).unwrap().is_err());
        assert_eq!(ownership(dir, "b", false), Ownership::Adopted);
        assert_eq!(take(&fetch, "b", false).unwrap(), Ok(()));
        stamp(&fetch, "b").unwrap();
        assert_eq!(ownership(&fetch, "b", false), Ownership::Adopted);

        // lftp's records from before claims: adopted, not certain.
        std::fs::write(dir.join("c"), b"part").unwrap();
        std::fs::write(status_path(&dir.join("c")), b"size=9\n").unwrap();
        assert!(take(dir, "c", false).unwrap().is_err());
        assert_eq!(ownership(dir, "c", false), Ownership::Adopted);
        assert_eq!(std::fs::read(dir.join("c")).unwrap(), b"part");

        for bad in [
            &b"garbage"[..],
            b"1 2 3\nproof zz\n",
            b"1 2\n",
            b"1 2 3\nwhat\n",
            &[0xff, 0xfe],
        ] {
            std::fs::write(marker(dir, "a"), bad).unwrap();
            assert!(!owns(dir, "a", false), "{bad:?}");
            assert!(take(dir, "a", false).unwrap().is_err());
        }
        assert_eq!(std::fs::read(dir.join("a")).unwrap(), b"partial");
        // A marker that is a folder can't be read either.
        std::fs::remove_file(marker(dir, "a")).unwrap();
        std::fs::create_dir(marker(dir, "a")).unwrap();
        assert!(!owns(dir, "a", false));
    }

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

    /// A download under way is named as soon as its file is there, so a
    /// hard kill later leaves it surely SeedSync's; a claim that already
    /// names a file, or one only probably SeedSync's, is left as it is.
    #[test]
    fn a_running_download_is_named_once_its_file_is_there() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path();
        assert_eq!(take(dir, "a", false).unwrap(), Ok(()));
        name_if_unnamed(dir, "a");
        assert!(
            matches!(read_marker(dir, "a"), Marker::Empty),
            "nothing there yet"
        );
        std::fs::write(dir.join("a.lftp"), b"part").unwrap();
        name_if_unnamed(dir, "a");
        assert_eq!(ownership(dir, "a", false), Ownership::Sure);
        // Not for someone else's file, nor one only probably SeedSync's.
        std::fs::write(dir.join("b"), b"x").unwrap();
        name_if_unnamed(dir, "b");
        assert_eq!(ownership(dir, "b", false), Ownership::No);
        std::fs::write(dir.join("c"), b"x").unwrap();
        std::fs::write(status_path(&dir.join("c")), b"size=9\n").unwrap();
        name_if_unnamed(dir, "c");
        assert_eq!(ownership(dir, "c", false), Ownership::Adopted);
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
        // dot's fourth and fifth reviews: a proof is no certainty. It is
        // never deleted, nor written to in the download folder.
        assert_eq!(ownership(dir, "a", false), Ownership::Adopted);
        assert!(take(dir, "a", false).unwrap().is_err());
        assert_eq!(ownership(dir, "a", false), Ownership::Adopted);
        assert!(!owns_surely(dir, "a", false));
        // Left exactly as it was: the marker still names the old numbers.
        assert_eq!(marker_identity(dir, "a"), Some(Some(before)));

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
        // The engine records the new file when it ends.
        stamp(dir, "a").unwrap();
        assert!(owns_surely(dir, "a", false));
        assert_eq!(take(dir, "a", false).unwrap(), Ok(()));
    }

    /// In the download folder it is left for the supervisor to copy; in
    /// the fetch folder it is taken up and named.
    #[test]
    fn a_download_from_before_claims_is_adopted_and_stamped() {
        let d = tempfile::tempdir().unwrap();
        let fetch = d.path().join(seedsync_core::FETCH_DIR);
        std::fs::create_dir(&fetch).unwrap();
        for dir in [d.path(), fetch.as_path()] {
            std::fs::write(dir.join("a"), b"half").unwrap();
            std::fs::write(
                dir.join("a.lftp-pget-status"),
                b"size=8\n0.pos=4\n0.limit=8\n",
            )
            .unwrap();
        }
        assert!(take(d.path(), "a", false).unwrap().is_err());
        assert!(marker_identity(d.path(), "a").is_none());
        assert_eq!(take(&fetch, "a", false).unwrap(), Ok(()));
        assert!(matches!(marker_identity(&fetch, "a"), Some(Some(_))));
    }

    /// A file the way lftp leaves it: some data at the start, a run of data
    /// further on, holes in between.
    fn holey(path: &Path) {
        let f = File::create(path).unwrap();
        f.write_all_at(&vec![7u8; 300_000], 0).unwrap();
        f.write_all_at(&vec![9u8; 500_000], 8 * MIB).unwrap();
        f.set_len(16 * MIB).unwrap();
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
}
