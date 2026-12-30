//! Where a download is written, and how a checked copy is put in place.
//!
//! SeedSync never writes, claims or deletes anything in the download folder
//! while it downloads. Every download is written into a hidden fetch folder
//! next to it, compared with the seedbox there, and only then moved into
//! place (see `swap_in`). Until that moment whatever is in the download
//! folder stays exactly as it was, and scripts or apps watching it only
//! ever see finished, checked files.
//!
//! An unfinished download an older version left in the download folder
//! (only probably SeedSync's, see `partial::Ownership::Adopted`) is never
//! written to either: it is copied into the fetch folder and continued
//! there, so the progress isn't lost.

use seedsync_core::FETCH_DIR;
use seedsync_transfer::partial;
use std::io;
use std::path::{Path, PathBuf};

/// Where one download is written: always the fetch folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Placement {
    /// The folder the engine writes `name` into.
    pub dir: PathBuf,
    /// True if what is in the download folder is probably an unfinished
    /// download of SeedSync's: it is copied into the fetch folder first
    /// (see [`seed`]) and continued there.
    pub seed: bool,
}

/// The fetch folder of a download folder.
pub(crate) fn fetch_dir(local_dir: &Path) -> PathBuf {
    local_dir.join(FETCH_DIR)
}

/// Decides how `name` is downloaded. Blocking (a few file checks).
pub(crate) fn place(local_dir: &Path, name: &str, is_dir: bool) -> Placement {
    let fetch = fetch_dir(local_dir);
    let already_fetching = partial::exists(&fetch, name) || swap_pending(local_dir, name);
    // Copied once only: a copy that came out wrong is fetched afresh.
    let seed = !already_fetching
        && partial::exists(local_dir, name)
        && partial::ownership(local_dir, name, is_dir) != partial::Ownership::No
        && !partial::was_copied(local_dir, name, is_dir);
    Placement { dir: fetch, seed }
}

/// Where [`seed`] assembles a copy before it goes into the fetch folder.
const SEEDS_DIR: &str = ".seedsync-seeds";

/// Copies the unfinished download `name` that is only probably SeedSync's
/// from the download folder into the fetch folder, with the engines'
/// records of it, so it is continued there and the one in the download
/// folder is never written to. Holes stay holes (they say what is missing)
/// and times are kept. The copy is put together aside first and only then
/// moved in, data before records, so a stop leaves nothing or a copy the
/// engines can continue. Blocking; reads the whole item.
///
/// What is there is listed before the first byte is copied and again after
/// the last one. Only that version may be replaced later, so it is written
/// down before the copy (or a fresh download) goes on. An error means that
/// nothing may go on now: a stop, the original changing while it is copied,
/// or no way to write down what was there. `stopped` is asked between every
/// MiB copied.
pub(crate) fn seed(
    local_dir: &Path,
    name: &str,
    is_dir: bool,
    stopped: Stopped<'_>,
) -> io::Result<Seeded> {
    let fetch = fetch_dir(local_dir);
    // One folder per item: several downloads start at once.
    let aside = fetch.join(SEEDS_DIR).join(name);
    let before = partial::contents(local_dir, name)?;
    let copied: io::Result<Vec<std::ffi::OsString>> = (|| {
        std::fs::create_dir_all(&fetch)?;
        remove_if_there(&aside)?;
        std::fs::create_dir_all(&aside)?;
        // Names in the download folder, data first.
        let mut names: Vec<std::ffi::OsString> = Vec::new();
        let src = local_dir.join(name);
        if is_dir {
            copy_tree(&src, &aside.join(name), stopped)?;
            names.push(name.into());
        } else {
            let mut records = Vec::new();
            for data in [src.clone(), lftp_temp(&src)] {
                if !std::fs::symlink_metadata(&data).is_ok_and(|m| m.is_file()) {
                    continue;
                }
                copy_sparse(
                    &data,
                    &aside.join(data.file_name().unwrap_or_default()),
                    stopped,
                )?;
                names.push(data.file_name().unwrap_or_default().to_owned());
                for record in partial::records_of(&data) {
                    if std::fs::symlink_metadata(&record).is_ok_and(|m| m.is_file()) {
                        copy_sparse(
                            &record,
                            &aside.join(record.file_name().unwrap_or_default()),
                            stopped,
                        )?;
                        records.push(record.file_name().unwrap_or_default().to_owned());
                    }
                }
            }
            names.extend(records);
        }
        std::fs::File::open(&aside)?.sync_all()?;
        Ok(names)
    })();
    let result = (|| {
        if let Err(e) = &copied
            && e.kind() == io::ErrorKind::Interrupted
        {
            return Err(io::Error::new(e.kind(), e.to_string()));
        }
        // Whether the copy worked or not: a file edited meanwhile, also one
        // that was copied long before the last, makes it no version of the
        // original, and that edit must never count as the version copied.
        if !before.untouched(&partial::contents(local_dir, name)?) {
            return Err(io::Error::other(format!(
                "{} changed while it was copied",
                local_dir.join(name).display()
            )));
        }
        partial::mark_copied(local_dir, name, &before)?;
        let moved = copied.and_then(|names| {
            // Claimed while nothing is there yet, so the copy is surely
            // SeedSync's once it is named.
            partial::claim(&fetch, name)?;
            for n in &names {
                std::fs::rename(aside.join(n), fetch.join(n))?;
            }
            std::fs::File::open(&fetch)?.sync_all()?;
            partial::stamp(&fetch, name)
        });
        Ok(match moved {
            Ok(()) => Seeded::Copied,
            Err(e) => Seeded::Afresh(e),
        })
    })();
    let _ = std::fs::remove_dir_all(&aside);
    let _ = std::fs::remove_dir(fetch.join(SEEDS_DIR));
    result
}

/// How [`seed`] went.
#[derive(Debug)]
pub(crate) enum Seeded {
    /// The copy is in the fetch folder and is continued there.
    Copied,
    /// It couldn't be copied (a full disk, say): the item is downloaded
    /// afresh beside it.
    Afresh(io::Error),
}

/// An unfinished download lftp left under its temporary name next to `to`
/// (`x.lftp`, from an older version or a crash), if it is proven to be
/// one: temporary names are on, so lftp would name `x` so, and lftp's or
/// SeedSync's record of that very file is next to it. A file with that
/// ending that isn't proven to be one is the user's and is never touched.
fn proven_lftp_partial(to: &Path, temp_names: bool) -> Option<std::fs::Metadata> {
    if !temp_names {
        return None;
    }
    let temp = lftp_temp(to);
    let m = std::fs::symlink_metadata(&temp)
        .ok()
        .filter(|m| m.is_file())?;
    partial::records_of(&temp)
        .iter()
        .any(|r| std::fs::symlink_metadata(r).is_ok_and(|m| m.is_file()))
        .then_some(m)
}

/// `path` with lftp's temporary suffix.
fn lftp_temp(path: &Path) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(seedsync_remote::local_scan::LFTP_TEMP_SUFFIX);
    PathBuf::from(s)
}

fn remove_if_there(path: &Path) -> io::Result<()> {
    match std::fs::remove_dir_all(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

/// Asked while copying: true once the download was stopped.
pub(crate) type Stopped<'a> = &'a dyn Fn() -> bool;

/// Removes copies [`seed`] was putting together when SeedSync stopped (a
/// kill or power cut). Called at start, before any download. Only ever
/// SeedSync's own folder inside its fetch folder.
pub(crate) fn clean_seeds(local_dir: &Path) {
    let seeds = fetch_dir(local_dir).join(SEEDS_DIR);
    if kind_at(&seeds) == Some(true) {
        match std::fs::remove_dir_all(&seeds) {
            Ok(()) => tracing::info!(folder = %seeds.display(), "removed copies a stop cut off"),
            Err(e) => {
                tracing::warn!(folder = %seeds.display(), error = %e, "could not remove copies a stop cut off")
            }
        }
    }
}

/// Copies a folder with its files (links and other kinds are left out).
fn copy_tree(from: &Path, to: &Path, stopped: Stopped<'_>) -> io::Result<()> {
    std::fs::create_dir(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let dst = to.join(entry.file_name());
        if kind.is_dir() {
            copy_tree(&entry.path(), &dst, stopped)?;
        } else if kind.is_file() {
            copy_sparse(&entry.path(), &dst, stopped)?;
        }
    }
    std::fs::File::open(to)?.sync_all()
}

/// Copies a file's bytes where it has data and leaves its holes as holes,
/// with the same length, permissions and modification time; synced. Fails
/// if the original changed while it was copied: such a copy is of no
/// version of it.
fn copy_sparse(from: &Path, to: &Path, stopped: Stopped<'_>) -> io::Result<()> {
    use rustix::fs::{SeekFrom, seek};
    use std::os::unix::fs::FileExt;
    let src = std::fs::File::open(from)?;
    let meta = src.metadata()?;
    let len = meta.len();
    let dst = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(to)?;
    let mut buf = vec![0u8; 1 << 20];
    let mut pos = 0;
    while pos < len {
        // Where the next data starts and ends; a file system that can't
        // say has data everywhere.
        let start = match seek(&src, SeekFrom::Data(pos)) {
            Ok(at) => at,
            Err(rustix::io::Errno::NXIO) => break,
            Err(rustix::io::Errno::INVAL | rustix::io::Errno::OPNOTSUPP) => pos,
            Err(e) => return Err(e.into()),
        };
        let end = match seek(&src, SeekFrom::Hole(start)) {
            Ok(at) => at.min(len),
            Err(rustix::io::Errno::INVAL | rustix::io::Errno::OPNOTSUPP) => len,
            Err(e) => return Err(e.into()),
        };
        let mut at = start;
        while at < end {
            if stopped() {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "stopped while copying the unfinished download",
                ));
            }
            let want = usize::try_from((end - at).min(buf.len() as u64)).unwrap_or(buf.len());
            let n = src.read_at(&mut buf[..want], at)?;
            if n == 0 {
                break;
            }
            dst.write_all_at(&buf[..n], at)?;
            at += n as u64;
        }
        pos = end.max(start + 1);
    }
    dst.set_len(len)?;
    dst.set_permissions(meta.permissions())?;
    dst.set_modified(meta.modified()?)?;
    dst.sync_all()?;
    let now = std::fs::symlink_metadata(from)?;
    if version_of(&now) != version_of(&meta) {
        return Err(io::Error::other(format!(
            "{} changed while it was copied",
            from.display()
        )));
    }
    Ok(())
}

/// Which file and which version of it: device, inode, size and date.
fn version_of(m: &std::fs::Metadata) -> (u64, u64, u64, i128) {
    use std::os::unix::fs::MetadataExt;
    let (size, date) = stamp_of(m);
    (m.dev(), m.ino(), size, date)
}

/// A checked copy can't go where the seedbox has it.
fn clash(name: &str, rel: &Path, here_dir: bool) -> io::Error {
    let shown = if rel.as_os_str().is_empty() {
        name.to_owned()
    } else {
        format!("{name}/{}", rel.display())
    };
    let (here, there) = if here_dir {
        ("a folder", "a file")
    } else {
        ("a file", "a folder")
    };
    io::Error::new(
        io::ErrorKind::AlreadyExists,
        format!(
            "'{shown}' is {here} here but {there} on the seedbox, so the checked download was kept in {FETCH_DIR} instead of replacing it"
        ),
    )
}

/// Every entry under `root` (itself first), relative to it, with whether it
/// is a folder. Links are listed as files and never followed.
fn walk(root: &Path) -> io::Result<Vec<(PathBuf, bool)>> {
    let mut out = Vec::new();
    let mut stack = vec![PathBuf::new()];
    while let Some(rel) = stack.pop() {
        let path = under(root, &rel);
        let is_dir = std::fs::symlink_metadata(&path)?.is_dir();
        if is_dir {
            for entry in std::fs::read_dir(&path)? {
                stack.push(rel.join(entry?.file_name()));
            }
        }
        out.push((rel, is_dir));
    }
    out.sort();
    Ok(out)
}

/// `root/rel`, or `root` itself for an empty `rel` (joining "" would add a
/// trailing slash, which a file can't have).
fn under(root: &Path, rel: &Path) -> PathBuf {
    if rel.as_os_str().is_empty() {
        root.to_owned()
    } else {
        root.join(rel)
    }
}

fn kind_at(path: &Path) -> Option<bool> {
    std::fs::symlink_metadata(path).ok().map(|m| m.is_dir())
}

use seedsync_core::SWAPS_DIR;
/// A swap's list, written before its first move; it is the plan.
const LIST: &str = "list";
/// The same list once every file is in place; only cleaning up is left.
const PLACED: &str = "placed";
/// A list given up because the user deleted the item meanwhile.
const DROPPED: &str = "dropped";
const HEADER: &str = "seedsync-swap 3";
/// Lists before an old copy could be lftp's temp-named file; still read.
const HEADER_V2: &str = "seedsync-swap 2";

// How a checked copy is swapped in, for whoever changes this:
//
// 1. Before the first move, the swap gets its own folder
//    (`.seedsync-fetch/.seedsync-swaps/<name>.<n>`) with a list of every
//    file to move with its SHA-256 from the check, and the size and date of
//    each file it replaces, written and synced to disk. If that can't be
//    made, nothing moves.
// 2. Only the files that were checked are moved. Each file it replaces is
//    first moved into the swap's folder as `old/<i>`, then the new one is
//    moved into place. Nothing is ever renamed over something else.
// 3. On any trouble it stops at once: nothing is taken back and nothing
//    more is moved. The error says where every file is, and the next try
//    goes on from the list. A step that was done is seen as done, so going
//    over the list again never moves a file twice.
// 4. Once every file is in place, the list becomes `placed` (synced), and
//    only then are replaced files let go, each only once the new file in
//    its place was read again and has the listed SHA-256 (in this try,
//    whatever happened before), and only if the replaced file is still
//    exactly as listed. Anything else stays in the swap's folder.
// 5. A move cut off between its two steps (link, then unlink) leaves two
//    names of one file; the next try sees that and finishes it.

/// A swap's step, for tests to fail or stop at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    /// Writing the list.
    List,
    /// Moving a replaced file aside.
    Save,
    /// Moving a checked file into place.
    Place,
    /// Between the two steps of a move by link (link made, old name not
    /// yet removed).
    Link,
    /// Marking the list as placed.
    Placed,
    /// Letting go of a replaced file.
    Drop,
    /// Removing the swap's folder and the copy's leftovers.
    Clean,
}

type Fault<'a> = &'a dyn Fn(Step) -> io::Result<()>;

/// One file of a swap.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Entry {
    /// Path inside the item (empty for a single file).
    rel: PathBuf,
    /// The new file's SHA-256, from the check.
    sha: [u8; 32],
    /// Size and date (ns) of the file it replaces, if one was there.
    old: Option<(u64, i128)>,
    /// The file it replaces is lftp's unfinished one under its temporary
    /// name (`<rel>.lftp`, proven so when the list was made), not `<rel>`.
    temp: bool,
}

/// How files are renamed without replacing anything. Tests turn the
/// better ways off to try the fallbacks.
#[derive(Debug, Clone, Copy)]
struct Renamer {
    no_replace_flag: bool,
    links: bool,
}

const RENAMER: Renamer = Renamer {
    no_replace_flag: true,
    links: true,
};

/// Moves the checked files `verified` (paths inside `name`, one empty path
/// for a single file, each with its SHA-256 from the check) of `name` from
/// the fetch folder into `local_dir`,
/// replacing files of the same name and keeping anything else there. On a
/// clash (a file where the seedbox has a folder, or the other way round)
/// nothing moves. A swap left unfinished by an earlier try is finished
/// first, instead. Blocking.
/// What may be replaced is decided here, when the list is made, not by any
/// look at the folder before (see [`Over`] and [`Swapped::InTheWay`]).
pub(crate) fn swap_in(
    local_dir: &Path,
    name: &str,
    verified: &[(PathBuf, [u8; 32])],
    temp_names: bool,
    over: Over,
) -> io::Result<Swapped> {
    swap_with(
        local_dir,
        name,
        verified,
        temp_names,
        over,
        &|_| Ok(()),
        RENAMER,
    )
}

/// What a copy may replace in the download folder. An unfinished download
/// that was copied to go on with is only ever replaced in the version that
/// was copied, whatever this says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Over {
    /// Files of the same name: the copy was checked against the seedbox.
    SameName,
    /// Nothing but that unfinished download: the copy couldn't be checked.
    Nothing,
}

/// How a swap went.
#[derive(Debug)]
pub(crate) enum Swapped {
    /// In place. The files that turned out different from the check after
    /// they were placed (changed by someone since) are left as they are
    /// and the files they replaced kept.
    Done(Vec<PathBuf>),
    /// Nothing was moved: this is there and may not be replaced.
    InTheWay(PathBuf),
}

/// Finishes a swap of `name` an earlier try left unfinished, if any, and
/// says what [`swap_in`] says (`None` if there was none). Blocking.
pub(crate) fn resume_swap(local_dir: &Path, name: &str) -> io::Result<Option<Vec<PathBuf>>> {
    resume_with(local_dir, name, &|_| Ok(()), RENAMER)
}

/// True if a swap of `name` is unfinished.
pub(crate) fn swap_pending(local_dir: &Path, name: &str) -> bool {
    pending(local_dir, name).is_some()
}

fn swaps_dir(local_dir: &Path) -> PathBuf {
    fetch_dir(local_dir).join(SWAPS_DIR)
}

/// The swap folders of `name`, by number.
fn swap_folders(local_dir: &Path, name: &str) -> Vec<(u64, PathBuf)> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(swaps_dir(local_dir)) else {
        return out;
    };
    for e in entries.flatten() {
        let file_name = e.file_name();
        let Some(s) = file_name.to_str() else {
            continue;
        };
        if let Some((n, num)) = s.rsplit_once('.')
            && n == name
            && let Ok(num) = num.parse::<u64>()
        {
            out.push((num, e.path()));
        }
    }
    out.sort();
    out
}

/// The unfinished swap of `name`, if any.
fn pending(local_dir: &Path, name: &str) -> Option<PathBuf> {
    swap_folders(local_dir, name)
        .into_iter()
        .map(|(_, p)| p)
        .find(|p| kind_at(&p.join(LIST)).is_some() || kind_at(&p.join(PLACED)).is_some())
}

fn swap_with(
    local_dir: &Path,
    name: &str,
    verified: &[(PathBuf, [u8; 32])],
    temp_names: bool,
    over: Over,
    fault: Fault<'_>,
    how: Renamer,
) -> io::Result<Swapped> {
    if let Some(changed) = resume_with(local_dir, name, fault, how)? {
        return Ok(Swapped::Done(changed));
    }
    let fetch = fetch_dir(local_dir);
    let (src, dst) = (fetch.join(name), local_dir.join(name));
    // The one version of what is there that may be replaced, if only one.
    let only = match partial::copied(local_dir, name) {
        partial::Copied::Changed => return Ok(Swapped::InTheWay(dst)),
        partial::Copied::Unchanged(was) => Some(was),
        partial::Copied::No if over == Over::Nothing && partial::exists(local_dir, name) => {
            return Ok(Swapped::InTheWay(dst));
        }
        partial::Copied::No => None,
    };
    let may_go = |path: &Path, m: &std::fs::Metadata| match &only {
        Some(was) => was
            .file(path)
            .is_some_and(|w| version_of(w) == version_of(m)),
        None => over == Over::SameName,
    };
    let mut entries = Vec::new();
    let mut rels: Vec<&(PathBuf, [u8; 32])> = verified.iter().collect();
    rels.sort();
    rels.dedup_by(|a, b| a.0 == b.0);
    for (rel, sha) in rels {
        if rel.is_absolute()
            || rel
                .components()
                .any(|c| !matches!(c, std::path::Component::Normal(_)))
        {
            return Err(io::Error::other(format!(
                "'{}' is not a path inside '{name}'",
                rel.display()
            )));
        }
        let from = under(&src, rel);
        if !std::fs::symlink_metadata(&from)?.is_file() {
            return Err(io::Error::other(format!(
                "'{}' is not a file",
                from.display()
            )));
        }
        // Every folder on the way must be a folder or missing.
        let mut at = PathBuf::new();
        let mut parts = rel.components().peekable();
        if parts.peek().is_some() && kind_at(&dst) == Some(false) {
            return Err(clash(name, &at, false));
        }
        while let Some(c) = parts.next() {
            at.push(c);
            if parts.peek().is_some() && kind_at(&under(&dst, &at)) == Some(false) {
                return Err(clash(name, &at, false));
            }
        }
        let to = under(&dst, rel);
        // Where nothing is at `to`, an unfinished download proven to be
        // lftp's under its temporary name is what is replaced: listed here,
        // so it is moved aside like any other and let go only once the new
        // file is confirmed.
        let (old, temp) = match std::fs::symlink_metadata(&to) {
            Ok(m) if m.is_dir() => return Err(clash(name, rel, true)),
            Ok(m) if !may_go(&to, &m) => return Ok(Swapped::InTheWay(to)),
            Ok(m) => (Some(stamp_of(&m)), false),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                match proven_lftp_partial(&to, temp_names) {
                    Some(m) if !may_go(&lftp_temp(&to), &m) => {
                        return Ok(Swapped::InTheWay(lftp_temp(&to)));
                    }
                    Some(m) => (Some(stamp_of(&m)), true),
                    None => (None, false),
                }
            }
            Err(e) => return Err(e),
        };
        entries.push(Entry {
            rel: rel.clone(),
            sha: *sha,
            old,
            temp,
        });
    }
    // Folders of tries that stopped before their list was written hold
    // nothing; finished ones that keep files stay.
    for (_, f) in swap_folders(local_dir, name) {
        let _ = std::fs::remove_dir(f.join("old"));
        let _ = std::fs::remove_dir(&f);
    }
    let folder = new_swap_folder(local_dir, name)?;
    fault(Step::List)?;
    write_synced(&folder, LIST, &encode(&entries))?;
    run(local_dir, name, &folder, &entries, fault, how).map(Swapped::Done)
}

/// Size and date (ns) of a file, to tell later whether it changed.
fn stamp_of(m: &std::fs::Metadata) -> (u64, i128) {
    use std::os::unix::fs::MetadataExt;
    (
        m.len(),
        i128::from(m.mtime()) * 1_000_000_000 + i128::from(m.mtime_nsec()),
    )
}

fn new_swap_folder(local_dir: &Path, name: &str) -> io::Result<PathBuf> {
    let swaps = swaps_dir(local_dir);
    std::fs::create_dir_all(&swaps)?;
    let mut n = swap_folders(local_dir, name)
        .last()
        .map_or(1, |(num, _)| num + 1);
    loop {
        let folder = swaps.join(format!("{name}.{n}"));
        match std::fs::create_dir(&folder) {
            Ok(()) => {
                std::fs::create_dir(folder.join("old"))?;
                sync_dir(&folder);
                sync_dir(&swaps);
                sync_dir(&fetch_dir(local_dir));
                return Ok(folder);
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => n += 1,
            Err(e) => return Err(e),
        }
    }
}

/// Writes `folder/file` so it is either whole or not there, and on disk.
fn write_synced(folder: &Path, file: &str, text: &str) -> io::Result<()> {
    use std::io::Write;
    let tmp = folder.join(format!("{file}.tmp"));
    let mut f = std::fs::File::create(&tmp)?;
    f.write_all(text.as_bytes())?;
    f.sync_all()?;
    drop(f);
    std::fs::rename(&tmp, folder.join(file))?;
    std::fs::File::open(folder)?.sync_all()
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok())
        .collect()
}

/// One line per file: `<path in hex, or -> <sha256> <old size> <old date
/// ns>` (with ` lftp-temp` when the old copy is lftp's `<path>.lftp`), or
/// `<path> <sha256> new`, then `end`, so a cut-off list is never trusted.
fn encode(entries: &[Entry]) -> String {
    use std::os::unix::ffi::OsStrExt;
    let mut s = format!("{HEADER}\n");
    for e in entries {
        let rel = if e.rel.as_os_str().is_empty() {
            "-".to_owned()
        } else {
            hex(e.rel.as_os_str().as_bytes())
        };
        let sha = hex(&e.sha);
        match e.old {
            Some((size, ns)) if e.temp => {
                s.push_str(&format!("{rel} {sha} {size} {ns} lftp-temp\n"));
            }
            Some((size, ns)) => s.push_str(&format!("{rel} {sha} {size} {ns}\n")),
            None => s.push_str(&format!("{rel} {sha} new\n")),
        }
    }
    s.push_str("end\n");
    s
}

fn decode(text: &str) -> Option<Vec<Entry>> {
    use std::os::unix::ffi::OsStrExt;
    let mut lines = text.lines();
    let v3 = match lines.next()? {
        HEADER => true,
        HEADER_V2 => false,
        _ => return None,
    };
    let mut out = Vec::new();
    for line in lines {
        if line == "end" {
            return Some(out);
        }
        let mut f = line.split(' ');
        let rel = match f.next()? {
            "-" => PathBuf::new(),
            h => PathBuf::from(std::ffi::OsStr::from_bytes(&unhex(h)?)),
        };
        let sha: [u8; 32] = unhex(f.next()?)?.try_into().ok()?;
        let (old, temp) = match (f.next()?, f.next(), f.next(), f.next()) {
            ("new", None, None, None) => (None, false),
            (size, Some(ns), None, None) => (Some((size.parse().ok()?, ns.parse().ok()?)), false),
            (size, Some(ns), Some("lftp-temp"), None) if v3 => {
                (Some((size.parse().ok()?, ns.parse().ok()?)), true)
            }
            _ => return None,
        };
        out.push(Entry {
            rel,
            sha,
            old,
            temp,
        });
    }
    None
}

fn resume_with(
    local_dir: &Path,
    name: &str,
    fault: Fault<'_>,
    how: Renamer,
) -> io::Result<Option<Vec<PathBuf>>> {
    let Some(folder) = pending(local_dir, name) else {
        return Ok(None);
    };
    let file = if kind_at(&folder.join(PLACED)).is_some() {
        PLACED
    } else {
        LIST
    };
    let text = std::fs::read_to_string(folder.join(file))?;
    let entries = decode(&text).ok_or_else(|| {
        io::Error::other(format!(
            "the list of an unfinished swap, {}, can't be read; nothing was moved. The checked copy is in {}",
            folder.join(file).display(),
            fetch_dir(local_dir).join(name).display()
        ))
    })?;
    tracing::info!(%name, folder = %folder.display(), "finishing a swap an earlier try left");
    run(local_dir, name, &folder, &entries, fault, how).map(Some)
}

/// Goes through the list: moves what is left, then cleans up.
fn run(
    local_dir: &Path,
    name: &str,
    folder: &Path,
    entries: &[Entry],
    fault: Fault<'_>,
    how: Renamer,
) -> io::Result<Vec<PathBuf>> {
    let fetch = fetch_dir(local_dir);
    let (src, dst) = (fetch.join(name), local_dir.join(name));
    let stopped = |e: io::Error| {
        tracing::warn!(%name, error = %e, "moving the checked download into place stopped");
        io::Error::new(
            e.kind(),
            format!(
                "{e}; moving it into place stopped there and nothing more was moved. \
                 The checked files not yet moved are in {}, the files they replace are kept in {}, \
                 and the next try finishes the move",
                src.display(),
                folder.join("old").display()
            ),
        )
    };
    if kind_at(&folder.join(PLACED)).is_none() {
        for (i, e) in entries.iter().enumerate() {
            let (from, to) = (under(&src, &e.rel), under(&dst, &e.rel));
            let aside = folder.join("old").join(i.to_string());
            if e.old.is_some() {
                let old = if e.temp { lftp_temp(&to) } else { to.clone() };
                save(&old, &aside, fault, how).map_err(stopped)?;
            }
            place_one(&from, &to, fault, how).map_err(stopped)?;
        }
        // Every new file, and every folder on the way to one, on disk
        // before anything goes; if that fails, the files replaced are kept.
        let mut dirs: Vec<PathBuf> = vec![local_dir.to_owned()];
        for e in entries {
            let to = under(&dst, &e.rel);
            std::fs::File::open(&to)
                .and_then(|f| f.sync_all())
                .map_err(stopped)?;
            let mut at = to.parent();
            while let Some(d) = at
                && d.starts_with(&dst)
            {
                dirs.push(d.to_owned());
                at = d.parent();
            }
        }
        dirs.sort();
        dirs.dedup();
        for d in dirs.iter().rev() {
            std::fs::File::open(d)
                .and_then(|f| f.sync_all())
                .map_err(stopped)?;
        }
        fault(Step::Placed).map_err(stopped)?;
        std::fs::rename(folder.join(LIST), folder.join(PLACED)).map_err(stopped)?;
        std::fs::File::open(folder)
            .and_then(|f| f.sync_all())
            .map_err(stopped)?;
    }
    // Let go of a replaced file only once the new file in its place reads
    // as checked (now, in this try) and the replaced one is as listed.
    // The engines' records next to a replaced file describe its bytes, not
    // the new file's: they go, or the scan would take the new file for an
    // unfinished one.
    for e in entries {
        let to = under(&dst, &e.rel);
        let mut replaced = vec![to.clone()];
        if e.temp {
            replaced.push(lftp_temp(&to));
        }
        for data in replaced {
            for record in partial::records_of(&data) {
                match std::fs::remove_file(&record) {
                    Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
                    _ => {}
                }
            }
        }
    }
    // Every new file is read first, also those that replaced nothing: if
    // any of them changed, the copy as a whole isn't the checked one, and
    // no replaced file goes.
    let mut changed = Vec::new();
    for e in entries {
        let to = under(&dst, &e.rel);
        if !sha_of(&to).is_ok_and(|sha| sha == e.sha) {
            changed.push(to);
        }
    }
    let all_ok = changed.is_empty();
    let mut kept = 0;
    for (i, e) in entries.iter().enumerate() {
        let Some(listed) = e.old else { continue };
        let aside = folder.join("old").join(i.to_string());
        let to = under(&dst, &e.rel);
        match std::fs::symlink_metadata(&aside) {
            Ok(m) if all_ok && !m.is_dir() && stamp_of(&m) == listed => {
                fault(Step::Drop)?;
                std::fs::remove_file(&aside)?;
            }
            Ok(_) => {
                kept += 1;
                tracing::warn!(
                    %name,
                    file = %to.display(),
                    kept = %aside.display(),
                    "the file there or the one it replaced changed meanwhile; the replaced one is kept"
                );
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    fault(Step::Clean)?;
    if kept == 0 {
        std::fs::remove_file(folder.join(PLACED))?;
        let _ = std::fs::remove_dir(folder.join("old"));
        let _ = std::fs::remove_dir(folder);
        let _ = std::fs::remove_dir(swaps_dir(local_dir));
    } else {
        // Done; the folder stays for what it keeps.
        std::fs::rename(folder.join(PLACED), folder.join("finished"))?;
    }
    // A claim on what was here (one only probably SeedSync's) ends too.
    partial::release(local_dir, name)?;
    // What is left of the copy was never checked: SeedSync's own, let go.
    if let Err(e) = drop_staged(local_dir, name) {
        tracing::warn!(%name, error = %e, "the checked copy is in place; what is left of it in the fetch folder stays");
    }
    Ok(changed)
}

/// SHA-256 of a plain file (never through a link).
fn sha_of(path: &Path) -> io::Result<[u8; 32]> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    if !std::fs::symlink_metadata(path)?.is_file() {
        return Err(io::Error::other("not a plain file"));
    }
    let mut f = std::fs::File::open(path)?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            return Ok(h.finalize().into());
        }
        h.update(&buf[..n]);
    }
}

/// Moves the file at `to` aside, unless that was done already.
fn save(to: &Path, aside: &Path, fault: Fault<'_>, how: Renamer) -> io::Result<()> {
    if kind_at(aside).is_some() {
        if same_file(to, aside) {
            // A move by link cut off between its two steps: finish it.
            fault(Step::Save)?;
            std::fs::remove_file(to)?;
        }
        return Ok(());
    }
    if kind_at(to).is_none() {
        // Gone meanwhile: nothing to keep.
        return Ok(());
    }
    fault(Step::Save)?;
    rename_new(to, aside, fault, how)?;
    if let Some(p) = aside.parent() {
        std::fs::File::open(p)?.sync_all()?;
    }
    Ok(())
}

/// Moves a checked file into place, unless that was done already.
fn place_one(from: &Path, to: &Path, fault: Fault<'_>, how: Renamer) -> io::Result<()> {
    match (
        std::fs::symlink_metadata(from),
        std::fs::symlink_metadata(to),
    ) {
        (Err(e), Ok(_)) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        (Ok(_), Ok(_)) => {
            if same_file(from, to) {
                // A move by link cut off between its two steps.
                fault(Step::Place)?;
                return std::fs::remove_file(from);
            }
            Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("something new is at {}", to.display()),
            ))
        }
        (Ok(_), Err(e)) if e.kind() == io::ErrorKind::NotFound => {
            if let Some(parent) = to.parent() {
                std::fs::create_dir_all(parent)?;
            }
            fault(Step::Place)?;
            rename_new(from, to, fault, how)
        }
        (Err(e), Err(_)) if e.kind() == io::ErrorKind::NotFound => Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("the checked file {} is gone", from.display()),
        )),
        (Err(e), _) | (_, Err(e)) => Err(e),
    }
}

/// True if both paths are names of one file (not through links).
fn same_file(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (std::fs::symlink_metadata(a), std::fs::symlink_metadata(b)) {
        (Ok(a), Ok(b)) => !a.is_dir() && (a.dev(), a.ino()) == (b.dev(), b.ino()),
        _ => false,
    }
}

/// Renames `from` to `to`, never replacing anything at `to`.
fn rename_new(from: &Path, to: &Path, fault: Fault<'_>, how: Renamer) -> io::Result<()> {
    if how.no_replace_flag {
        use rustix::fs::{CWD, RenameFlags, renameat_with};
        use rustix::io::Errno;
        match renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE) {
            // Not every file system knows the flag (NFS, some FUSE ones).
            Err(Errno::INVAL | Errno::NOSYS | Errno::OPNOTSUPP) => {}
            other => return other.map_err(io::Error::from),
        }
    }
    if how.links && !std::fs::symlink_metadata(from)?.is_dir() {
        // Making a link refuses to replace, too. A crash between the two
        // steps leaves two names of one file, which the next try sees.
        match std::fs::hard_link(from, to) {
            Ok(()) => {
                fault(Step::Link)?;
                return std::fs::remove_file(from);
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => return Err(e),
            Err(_) => {}
        }
    }
    // The best such a disk allows: a file appearing right between the
    // check and the rename would be replaced.
    if kind_at(to).is_some() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("{} already exists", to.display()),
        ));
    }
    std::fs::rename(from, to)
}

/// Gives up an unfinished swap of `name` (the user deleted the item). The
/// files it replaced stay in its folder. Blocking.
pub(crate) fn drop_swap(local_dir: &Path, name: &str) -> io::Result<()> {
    while let Some(folder) = pending(local_dir, name) {
        let file = if kind_at(&folder.join(PLACED)).is_some() {
            PLACED
        } else {
            LIST
        };
        std::fs::rename(folder.join(file), folder.join(DROPPED))?;
        tracing::warn!(%name, kept = %folder.display(), "gave up an unfinished swap; the files it replaced are kept there");
    }
    Ok(())
}

/// True if a copy of `name` that couldn't be checked may go into the
/// download folder: nothing is there, or only the unfinished download
/// SeedSync continued from a copy of it, unchanged since.
pub(crate) fn nothing_in_the_way(local_dir: &Path, name: &str, is_dir: bool) -> bool {
    !partial::exists(local_dir, name)
        || (partial::was_copied(local_dir, name, is_dir)
            && !partial::changed_since_copied(local_dir, name))
}

/// SHA-256 of every file of the download `dir/name` (not the engines'
/// records), by full path. Blocking; reads it all.
pub(crate) fn sums_of(dir: &Path, name: &str) -> io::Result<Vec<(PathBuf, [u8; 32])>> {
    let root = dir.join(name);
    let mut out = Vec::new();
    for (rel, is_dir) in walk(&root)? {
        let path = under(&root, &rel);
        // lftp's and SeedSync's records all end so.
        let record = path.file_name().is_some_and(|n| {
            n.as_encoded_bytes()
                .ends_with(seedsync_remote::remote_scan::LFTP_STATUS_SUFFIX.as_bytes())
        });
        if is_dir || record || !std::fs::symlink_metadata(&path)?.is_file() {
            continue;
        }
        out.push((path.clone(), sha_of(&path)?));
    }
    Ok(out)
}

/// Lets go of SeedSync's copy of `name` in the fetch folder (one that
/// mustn't replace what is in `local_dir`), with its resume records, and
/// ends the claim. Only SeedSync's own copy is ever removed. Blocking.
pub(crate) fn drop_staged(local_dir: &Path, name: &str) -> io::Result<()> {
    if swap_pending(local_dir, name) {
        return Err(io::Error::other(format!(
            "'{name}' is half moved into place; that is finished first"
        )));
    }
    let fetch = fetch_dir(local_dir);
    let staged = fetch.join(name);
    let is_dir = kind_at(&staged) == Some(true);
    if kind_at(&staged).is_some() && !partial::owns(&fetch, name, is_dir) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("'{name}' in {FETCH_DIR} isn't SeedSync's own download, so it is left"),
        ));
    }
    remove_fetched(local_dir, name).map(|_| ())
}

/// Removes everything of the download `name` in the fetch folder: the file
/// or folder, a file still under lftp's temporary name, the engines'
/// records of both, and last the claim (so one that couldn't be removed is
/// still known). True if there was anything. Blocking.
pub(crate) fn remove_fetched(local_dir: &Path, name: &str) -> io::Result<bool> {
    let fetch = fetch_dir(local_dir);
    let item = fetch.join(name);
    let temp = lftp_temp(&item);
    let mut parts = vec![item];
    // `x.lftp` can also be an item of that name with a claim of its own;
    // it is this one's only if this one is claimed or lftp's record is
    // next to it.
    let claimed = partial::claimed(&fetch);
    let own_item = temp
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| claimed.contains(n));
    if !own_item
        && (claimed.contains(name) || proven_lftp_partial(&fetch.join(name), true).is_some())
    {
        parts.push(temp);
    }
    let mut any = false;
    for part in parts {
        let [status, source] = partial::records_of(&part);
        for p in [part, status, source] {
            any |= remove_any(&p)?;
        }
    }
    finish(&fetch, name)?;
    Ok(any)
}

/// Removes what lftp left of `name` in the download folder under its
/// temporary name (from an older version), if it is proven to be that, for
/// a user deleting `name`. True if it was there. Blocking.
pub(crate) fn remove_lftp_partial(
    local_dir: &Path,
    name: &str,
    temp_names: bool,
) -> io::Result<bool> {
    let to = local_dir.join(name);
    if proven_lftp_partial(&to, temp_names).is_none() {
        return Ok(false);
    }
    let temp = lftp_temp(&to);
    let [status, source] = partial::records_of(&temp);
    for p in [temp, status, source] {
        remove_any(&p)?;
    }
    Ok(true)
}

/// Removes a file or folder if it is there (true); links are removed, not
/// followed.
pub(crate) fn remove_any(path: &Path) -> io::Result<bool> {
    let removed = match std::fs::symlink_metadata(path) {
        Ok(m) if m.is_dir() => std::fs::remove_dir_all(path),
        Ok(_) => std::fs::remove_file(path),
        Err(e) => Err(e),
    };
    match removed {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// Ends SeedSync's claim on `dir/name` once the download is checked (or
/// moved), and removes the fetch folder when nothing else is in it.
pub(crate) fn finish(dir: &Path, name: &str) -> io::Result<()> {
    partial::release(dir, name)?;
    if dir.file_name().is_some_and(|n| n == FETCH_DIR) {
        let _ = std::fs::remove_dir(dir);
    }
    Ok(())
}

/// Removes files of a download that turned out wrong, with their resume
/// records, so the next try fetches them again. Only ever within a
/// download that is certainly SeedSync's (in the download folder: the very
/// file its claim names; the fetch folder is SeedSync's alone). One that is
/// only probably SeedSync's is left as it is and the claim on it ended, so
/// the next try downloads beside it: false. Refused for anything else.
/// Blocking.
pub(crate) fn discard(dir: &Path, name: &str, is_dir: bool, files: &[PathBuf]) -> io::Result<bool> {
    let in_fetch = dir.file_name().is_some_and(|n| n == FETCH_DIR);
    match partial::ownership(dir, name, is_dir) {
        partial::Ownership::No => {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("'{name}' isn't SeedSync's own download, so nothing of it is deleted"),
            ));
        }
        partial::Ownership::Adopted if !in_fetch => {
            tracing::warn!(%name, "may not be SeedSync's own download; left, and fetched beside it");
            partial::release(dir, name)?;
            return Ok(false);
        }
        _ => {}
    }
    for f in files {
        for p in [f.clone(), partial::status_path(f)] {
            match std::fs::remove_file(&p) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
    }
    Ok(true)
}

/// Makes the finished download `dir/name` durable: every file's data, then
/// every folder, so a power cut after it is checked (and perhaps deleted on
/// the seedbox) can't lose it. lftp never syncs what it writes. Blocking.
pub(crate) fn flush(dir: &Path, name: &str) -> io::Result<()> {
    let root = dir.join(name);
    let entries = walk(&root)?;
    for (rel, is_dir) in &entries {
        let path = under(&root, rel);
        if !is_dir && std::fs::symlink_metadata(&path)?.is_file() {
            std::fs::File::open(&path)?.sync_all()?;
        }
    }
    for (rel, is_dir) in entries.iter().rev() {
        if *is_dir {
            std::fs::File::open(under(&root, rel))?.sync_all()?;
        }
    }
    sync_dir(dir);
    Ok(())
}

fn sync_dir(dir: &Path) {
    if let Ok(d) = std::fs::File::open(dir) {
        let _ = d.sync_all();
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::{swap_in as swap_in_over, swap_with as swap_with_over, *};
    use std::fs;

    #[test]
    fn flush_syncs_files_and_folders_and_skips_links() {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path();
        fs::create_dir_all(d.join("Show/Sub")).unwrap();
        fs::write(d.join("Show/a"), b"a").unwrap();
        fs::write(d.join("Show/Sub/b"), b"b").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("/nonexistent", d.join("Show/link")).unwrap();
        fs::write(d.join("one"), b"1").unwrap();
        flush(d, "Show").unwrap();
        flush(d, "one").unwrap();
        assert!(flush(d, "missing").is_err());
    }

    impl Swapped {
        /// The files that changed after they were placed; a panic if
        /// something was in the way.
        fn done(self) -> Vec<PathBuf> {
            match self {
                Swapped::Done(changed) => changed,
                Swapped::InTheWay(p) => panic!("{} is in the way", p.display()),
            }
        }
    }

    /// Swaps in a checked copy.
    fn swap_in(
        local: &Path,
        name: &str,
        verified: &[(PathBuf, [u8; 32])],
        temp_names: bool,
    ) -> io::Result<Vec<PathBuf>> {
        swap_in_over(local, name, verified, temp_names, Over::SameName).map(Swapped::done)
    }

    fn swap_with(
        local: &Path,
        name: &str,
        verified: &[(PathBuf, [u8; 32])],
        temp_names: bool,
        fault: Fault<'_>,
        how: Renamer,
    ) -> io::Result<Vec<PathBuf>> {
        let over = Over::SameName;
        swap_with_over(local, name, verified, temp_names, over, fault, how).map(Swapped::done)
    }

    fn read(p: &Path) -> String {
        fs::read_to_string(p).unwrap()
    }

    /// dot's sixth review: every download is written in the fetch folder,
    /// also with nothing in the download folder, so nothing there is ever
    /// claimed or written to while it downloads.
    #[test]
    fn every_download_is_written_in_the_fetch_folder() {
        let d = tempfile::tempdir().unwrap();
        for (name, is_dir) in [("x", false), ("Show", true)] {
            let p = place(d.path(), name, is_dir);
            assert_eq!(p.dir, fetch_dir(d.path()), "{name}");
            assert!(!p.seed, "{name}");
        }
    }

    #[test]
    fn something_else_there_is_fetched_beside_it() {
        let d = tempfile::tempdir().unwrap();
        fs::write(d.path().join("x"), "mine").unwrap();
        fs::create_dir(d.path().join("Show")).unwrap();
        let p = place(d.path(), "x", false);
        assert!(!p.seed);
        assert_eq!(p.dir, d.path().join(FETCH_DIR));
        assert!(!place(d.path(), "Show", true).seed);
        // Nothing was touched.
        assert_eq!(read(&d.path().join("x")), "mine");
    }

    /// dot's fifth review: what is only probably SeedSync's (claimed but
    /// never named, or lftp's record without a claim) is never written to:
    /// a copy goes on in the fetch folder.
    #[test]
    fn a_probably_own_partial_is_continued_on_a_copy() {
        let d = tempfile::tempdir().unwrap();
        partial::claim(d.path(), "Show").unwrap();
        fs::create_dir(d.path().join("Show")).unwrap();
        let p = place(d.path(), "Show", true);
        assert!(p.seed);
        fs::write(d.path().join("x"), "part").unwrap();
        fs::write(partial::status_path(&d.path().join("x")), "size=9\n").unwrap();
        let p = place(d.path(), "x", false);
        assert_eq!(p.dir, fetch_dir(d.path()));
        assert!(p.seed);
        // Once the copy is there, it is carried on without copying again;
        // one that came out wrong and was let go is fetched afresh.
        seed(d.path(), "x", false, &|| false).unwrap();
        let p = place(d.path(), "x", false);
        assert!(!p.seed);
        drop_staged(d.path(), "x").unwrap();
        let p = place(d.path(), "x", false);
        assert!(!p.seed);
        assert_eq!(read(&d.path().join("x")), "part");
        assert_eq!(
            partial::ownership(d.path(), "x", false),
            partial::Ownership::Adopted
        );
    }

    /// A file only probably SeedSync's, with lftp's record, 3 MiB of data.
    fn probably_ours(local: &Path, name: &str) {
        fs::write(local.join(name), vec![5u8; 3 << 20]).unwrap();
        fs::write(partial::status_path(&local.join(name)), "size=1\n").unwrap();
    }

    /// dot's sixth review: a stop ends a copy under way (it is asked
    /// between every MiB), and leaves nothing of it.
    #[test]
    fn a_stop_ends_the_copy_at_once() {
        let d = tempfile::tempdir().unwrap();
        let local = d.path();
        probably_ours(local, "x");
        let asked = std::cell::Cell::new(0);
        let err = seed(local, "x", false, &|| {
            asked.set(asked.get() + 1);
            asked.get() > 1
        })
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Interrupted, "{err}");
        assert_eq!(asked.get(), 2, "stopped after the first MiB");
        assert!(!partial::exists(&fetch_dir(local), "x"));
        assert!(!fetch_dir(local).join(SEEDS_DIR).exists());
        assert!(!partial::was_copied(local, "x", false));
    }

    /// dot's sixth review: an original changed while it is copied gives no
    /// copy to go on with (it is of no version of it), and one changed
    /// after it was copied is kept rather than replaced.
    #[test]
    fn an_original_changed_during_or_after_the_copy_is_kept() {
        use std::os::unix::fs::FileExt;
        let d = tempfile::tempdir().unwrap();
        let local = d.path();
        probably_ours(local, "x");
        let x = local.join("x");
        let edited = std::cell::Cell::new(false);
        let err = seed(local, "x", false, &|| {
            if !edited.replace(true) {
                fs::OpenOptions::new()
                    .write(true)
                    .open(&x)
                    .unwrap()
                    .write_all_at(b"edited", 2 << 20)
                    .unwrap();
            }
            false
        })
        .unwrap_err();
        assert!(
            err.to_string().contains("changed while it was copied"),
            "{err}"
        );
        assert!(!partial::exists(&fetch_dir(local), "x"));
        assert!(!partial::was_copied(local, "x", false));
        // Copied whole this time; then changed.
        seed(local, "x", false, &|| false).unwrap();
        assert!(nothing_in_the_way(local, "x", false));
        assert!(!partial::changed_since_copied(local, "x"));
        fs::OpenOptions::new()
            .write(true)
            .open(&x)
            .unwrap()
            .write_all_at(b"edited again", 1)
            .unwrap();
        assert!(partial::changed_since_copied(local, "x"));
        assert!(!nothing_in_the_way(local, "x", false));
    }

    /// dot's seventh review: a file of a folder edited after it was copied,
    /// while a later one is still being copied, is noticed: the copy is
    /// given up, nothing says that version was copied, and the next try
    /// copies the edited one.
    #[test]
    fn a_folder_edited_while_its_later_files_are_copied_is_noticed() {
        let d = tempfile::tempdir().unwrap();
        let local = d.path();
        partial::claim(local, "Show").unwrap();
        fs::create_dir(local.join("Show")).unwrap();
        for n in ["a", "b"] {
            fs::write(local.join("Show").join(n), vec![5u8; 1 << 20]).unwrap();
        }
        let aside = fetch_dir(local).join(SEEDS_DIR).join("Show/Show");
        let edited = std::cell::RefCell::new(None);
        let err = seed(local, "Show", true, &|| {
            let there: Vec<_> = fs::read_dir(&aside).unwrap().flatten().collect();
            if there.len() == 2 && edited.borrow().is_none() {
                // The second file is being copied; the first one is done.
                let done = there
                    .iter()
                    .find(|e| e.metadata().unwrap().len() > 0)
                    .unwrap()
                    .file_name();
                fs::write(local.join("Show").join(&done), "edited").unwrap();
                *edited.borrow_mut() = Some(done);
            }
            false
        })
        .unwrap_err();
        let edited = edited.into_inner().expect("edited during the copy");
        assert!(
            err.to_string().contains("changed while it was copied"),
            "{err}"
        );
        assert!(!partial::exists(&fetch_dir(local), "Show"));
        assert!(!partial::was_copied(local, "Show", true));
        seed(local, "Show", true, &|| false).unwrap();
        assert_eq!(read(&fetch_dir(local).join("Show").join(&edited)), "edited");
        assert!(!partial::changed_since_copied(local, "Show"));
    }

    /// The same when it couldn't be copied at all (here the claim can't be
    /// written) and the item is downloaded afresh: the version there is
    /// written down, so an edit after that is still kept.
    #[test]
    fn a_failed_copy_still_records_what_was_there() {
        let d = tempfile::tempdir().unwrap();
        let local = d.path();
        probably_ours(local, "x");
        let fetch = fetch_dir(local);
        fs::create_dir(&fetch).unwrap();
        fs::write(fetch.join(seedsync_core::JOBS_DIR), "in the way").unwrap();
        let r = seed(local, "x", false, &|| false).unwrap();
        assert!(matches!(r, Seeded::Afresh(_)), "{r:?}");
        assert!(matches!(
            partial::copied(local, "x"),
            partial::Copied::Unchanged(_)
        ));
        fs::write(fetch.join("x"), "new").unwrap();
        fs::write(local.join("x"), "mine").unwrap();
        let r = swap_in_over(local, "x", &sums(local, "x", &[""]), false, Over::SameName).unwrap();
        assert!(matches!(r, Swapped::InTheWay(_)), "{r:?}");
        assert_eq!(read(&local.join("x")), "mine");
    }

    /// dot's seventh review: only the version that was copied is ever
    /// replaced, decided when the list of moves is made. An edit, or a new
    /// file, in the original at any time before that stops the swap with
    /// nothing moved, whether the new copy was checked or not. Unchanged,
    /// it is replaced; gone, there is nothing to keep.
    #[test]
    fn a_swap_replaces_only_the_version_that_was_copied() {
        for over in [Over::SameName, Over::Nothing] {
            for change in ["none", "edit", "add", "gone"] {
                let when = format!("{over:?} {change}");
                let d = tempfile::tempdir().unwrap();
                let local = d.path();
                let show = local.join("Show");
                partial::claim(local, "Show").unwrap();
                fs::create_dir(&show).unwrap();
                fs::write(show.join("e1"), "half").unwrap();
                fs::write(show.join("e2"), "half").unwrap();
                seed(local, "Show", true, &|| false).unwrap();
                let staged = fetch_dir(local).join("Show");
                for n in ["e1", "e2", "e3"] {
                    fs::write(staged.join(n), format!("new {n}")).unwrap();
                }
                let checked = sums(local, "Show", &["e1", "e2", "e3"]);
                match change {
                    "edit" => fs::write(show.join("e2"), "mine").unwrap(),
                    "add" => fs::write(show.join("e3"), "mine").unwrap(),
                    "gone" => fs::remove_dir_all(&show).unwrap(),
                    _ => {}
                }
                let r = swap_in_over(local, "Show", &checked, false, over).unwrap();
                if matches!(change, "edit" | "add") {
                    assert!(matches!(r, Swapped::InTheWay(_)), "{when}: {r:?}");
                    assert_eq!(read(&show.join("e1")), "half", "{when}");
                    let mine = if change == "edit" { "e2" } else { "e3" };
                    assert_eq!(read(&show.join(mine)), "mine", "{when}");
                    assert_eq!(read(&staged.join("e1")), "new e1", "{when}");
                    assert!(!swap_pending(local, "Show"), "{when}");
                } else {
                    assert_eq!(r.done(), Vec::<PathBuf>::new(), "{when}");
                    for n in ["e1", "e2", "e3"] {
                        assert_eq!(read(&show.join(n)), format!("new {n}"), "{when}");
                    }
                }
            }
        }
    }

    /// dot's seventh review: a copy that couldn't be checked replaces
    /// nothing that arrived after the folder was looked at (its files were
    /// being read, which takes minutes): not a file, not one inside a
    /// folder, not lftp's temporary file.
    #[test]
    fn an_unchecked_copy_never_replaces_what_arrived_meanwhile() {
        for arrives in ["x", "x.lftp", "Show/e1", "Show/other"] {
            let d = tempfile::tempdir().unwrap();
            let local = d.path();
            let fetch = fetch_dir(local);
            let name = if arrives.starts_with("Show") {
                "Show"
            } else {
                "x"
            };
            fs::create_dir_all(fetch.join("Show")).unwrap();
            partial::claim(&fetch, name).unwrap();
            fs::write(fetch.join("x"), "new").unwrap();
            fs::write(fetch.join("Show/e1"), "new").unwrap();
            assert!(nothing_in_the_way(local, name, name == "Show"));
            let checked = sums(local, name, &[if name == "x" { "" } else { "e1" }]);
            fs::create_dir_all(local.join(arrives).parent().unwrap()).unwrap();
            fs::write(local.join(arrives), "mine").unwrap();
            fs::write(partial::status_path(&local.join(arrives)), "size=9\n").unwrap();
            let r = swap_in_over(local, name, &checked, true, Over::Nothing).unwrap();
            assert!(matches!(r, Swapped::InTheWay(_)), "{arrives}: {r:?}");
            assert_eq!(read(&local.join(arrives)), "mine", "{arrives}");
            assert!(partial::status_path(&local.join(arrives)).exists());
            assert!(!swap_pending(local, name));
        }
        // With nothing there it goes into place.
        let d = tempfile::tempdir().unwrap();
        let local = d.path();
        fs::create_dir(fetch_dir(local)).unwrap();
        fs::write(fetch_dir(local).join("x"), "new").unwrap();
        let checked = sums(local, "x", &[""]);
        let r = swap_in_over(local, "x", &checked, true, Over::Nothing).unwrap();
        assert!(r.done().is_empty());
        assert_eq!(read(&local.join("x")), "new");
    }

    /// dot's seventh review: a download stopped under lftp's temporary name
    /// goes whole, with its records, before its claim does. An item that is
    /// itself called `x.lftp` isn't touched.
    #[test]
    fn a_fetch_under_a_temporary_name_is_removed_whole() {
        let d = tempfile::tempdir().unwrap();
        let local = d.path();
        let fetch = fetch_dir(local);
        let write = |item: &str| {
            fs::write(fetch.join(item), "half").unwrap();
            for r in partial::records_of(&fetch.join(item)) {
                fs::write(r, "record").unwrap();
            }
        };
        partial::claim(&fetch, "x").unwrap();
        write("x.lftp");
        assert!(remove_fetched(local, "x").unwrap());
        assert!(!fetch.exists(), "nothing may be left");
        assert!(!remove_fetched(local, "x").unwrap());

        partial::claim(&fetch, "x").unwrap();
        partial::claim(&fetch, "x.lftp").unwrap();
        write("x");
        write("x.lftp");
        assert!(remove_fetched(local, "x").unwrap());
        assert!(!fetch.join("x").exists());
        assert_eq!(read(&fetch.join("x.lftp")), "half");
        assert_eq!(partial::claimed(&fetch).len(), 1);
    }

    /// dot's sixth review: a copy a kill cut off is removed at the next
    /// start, not only when that item is tried again.
    #[test]
    fn copies_a_kill_cut_off_are_removed_at_start() {
        let d = tempfile::tempdir().unwrap();
        let local = d.path();
        let seeds = fetch_dir(local).join(SEEDS_DIR);
        fs::create_dir_all(seeds.join("x")).unwrap();
        fs::write(seeds.join("x/x"), "half").unwrap();
        fs::write(fetch_dir(local).join("other"), "kept").unwrap();
        clean_seeds(local);
        assert!(!seeds.exists());
        assert_eq!(read(&fetch_dir(local).join("other")), "kept");
    }

    /// The copy has the same bytes, holes where the original has holes, the
    /// same time and the engines' records; it is surely SeedSync's; the
    /// original isn't touched.
    #[test]
    fn a_seeded_copy_is_exact_and_the_original_untouched() {
        use std::os::unix::fs::MetadataExt;
        let d = tempfile::tempdir().unwrap();
        let local = d.path();
        let x = local.join("x");
        {
            use std::io::{Seek, SeekFrom, Write};
            let mut f = fs::File::create(&x).unwrap();
            f.write_all(&[7u8; 100_000]).unwrap();
            f.seek(SeekFrom::Start(8 << 20)).unwrap();
            f.write_all(&[9u8; 1000]).unwrap();
            f.set_len(12 << 20).unwrap();
            f.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_600_000_000))
                .unwrap();
        }
        fs::write(partial::status_path(&x), "size=12582912\n").unwrap();
        fs::write(partial::source_path(&x), "src").unwrap();
        // Probably SeedSync's: claimed, never named.
        partial::claim(local, "x").unwrap();
        let before = fs::read(&x).unwrap();
        let meta = fs::metadata(&x).unwrap();
        seed(local, "x", false, &|| false).unwrap();
        let copy = fetch_dir(local).join("x");
        assert_eq!(fs::read(&copy).unwrap(), before);
        let cm = fs::metadata(&copy).unwrap();
        assert_eq!(cm.mtime(), 1_600_000_000);
        assert!(cm.blocks() <= meta.blocks(), "holes kept");
        assert_eq!(
            fs::read_to_string(partial::status_path(&copy)).unwrap(),
            "size=12582912\n"
        );
        assert_eq!(
            fs::read_to_string(partial::source_path(&copy)).unwrap(),
            "src"
        );
        assert!(partial::owns_surely(&fetch_dir(local), "x", false));
        assert!(!fetch_dir(local).join(SEEDS_DIR).exists());
        // Untouched: bytes, time, records, inode.
        assert_eq!(fs::read(&x).unwrap(), before);
        let m2 = fs::metadata(&x).unwrap();
        assert_eq!(
            (m2.ino(), m2.mtime(), m2.mtime_nsec()),
            (meta.ino(), meta.mtime(), meta.mtime_nsec())
        );
        assert!(partial::status_path(&x).exists());
        // A folder is copied whole.
        partial::claim(local, "Show").unwrap();
        fs::create_dir_all(local.join("Show/Sub")).unwrap();
        fs::write(local.join("Show/Sub/e1"), "e1").unwrap();
        fs::write(partial::status_path(&local.join("Show/Sub/e1")), "size=9\n").unwrap();
        seed(local, "Show", true, &|| false).unwrap();
        let f = fetch_dir(local);
        assert_eq!(read(&f.join("Show/Sub/e1")), "e1");
        assert!(partial::status_path(&f.join("Show/Sub/e1")).exists());
        assert!(local.join("Show/Sub/e1").exists());
    }

    /// The CI upgrade test from 1.0.0: lftp's partial under its temporary
    /// name, proven so by its record, is replaced along with the item,
    /// records and all, instead of staying next to it.
    #[test]
    fn a_proven_partial_under_lftps_temporary_name_is_replaced_too() {
        let d = tempfile::tempdir().unwrap();
        let local = d.path();
        fs::write(local.join("x.lftp"), "half").unwrap();
        fs::write(partial::status_path(&local.join("x.lftp")), "size=9\n").unwrap();
        fs::create_dir_all(local.join("Show")).unwrap();
        fs::write(local.join("Show/e1.lftp"), "e1 half").unwrap();
        fs::write(
            partial::status_path(&local.join("Show/e1.lftp")),
            "size=9\n",
        )
        .unwrap();
        let fetch = fetch_dir(local);
        partial::claim(&fetch, "x").unwrap();
        fs::write(fetch.join("x"), "whole new").unwrap();
        partial::claim(&fetch, "Show").unwrap();
        fs::create_dir_all(fetch.join("Show")).unwrap();
        fs::write(fetch.join("Show/e1"), "e1").unwrap();
        swap_in(local, "x", &sums(local, "x", &[""]), true).unwrap();
        swap_in(local, "Show", &sums(local, "Show", &["e1"]), true).unwrap();
        assert_eq!(read(&local.join("x")), "whole new");
        assert_eq!(read(&local.join("Show/e1")), "e1");
        for gone in [
            "x.lftp",
            "x.lftp.lftp-pget-status",
            "Show/e1.lftp",
            "Show/e1.lftp.lftp-pget-status",
        ] {
            assert!(!local.join(gone).exists(), "{gone}");
        }
        assert!(!fetch.exists());
    }

    /// dot's sixth review, point 1: a file ending in `.lftp` that isn't
    /// proven to be lftp's unfinished download (no record of it, or
    /// temporary names off) is the user's: it stays exactly as it is.
    #[test]
    fn an_unproven_file_ending_in_lftp_stays() {
        for (temp_names, with_record) in [(false, false), (false, true), (true, false)] {
            let d = tempfile::tempdir().unwrap();
            let local = d.path();
            fs::write(local.join("x.lftp"), "user's").unwrap();
            if with_record {
                fs::write(partial::status_path(&local.join("x.lftp")), "size=9\n").unwrap();
            }
            let fetch = fetch_dir(local);
            partial::claim(&fetch, "x").unwrap();
            fs::write(fetch.join("x"), "whole new").unwrap();
            swap_in(local, "x", &sums(local, "x", &[""]), temp_names).unwrap();
            let case = format!("temp names {temp_names}, record {with_record}");
            assert_eq!(read(&local.join("x")), "whole new", "{case}");
            assert_eq!(read(&local.join("x.lftp")), "user's", "{case}");
            assert_eq!(
                partial::status_path(&local.join("x.lftp")).exists(),
                with_record,
                "{case}"
            );
        }
    }

    /// dot's sixth review, point 1: a proven leftover is in the swap's list
    /// before anything of it moves, so a stop at any point leaves it where
    /// it was or recorded in the list, and the next try goes on from there.
    #[test]
    fn a_proven_lftp_partial_is_listed_before_it_moves() {
        let d = tempfile::tempdir().unwrap();
        let local = d.path();
        fs::write(local.join("x.lftp"), "half").unwrap();
        fs::write(partial::status_path(&local.join("x.lftp")), "size=9\n").unwrap();
        let fetch = fetch_dir(local);
        partial::claim(&fetch, "x").unwrap();
        fs::write(fetch.join("x"), "whole new").unwrap();
        let checked = sums(local, "x", &[""]);
        // Stopped before the list is written: nothing moved.
        let stop_at = |at: Step| {
            move |s: Step| {
                if s == at {
                    Err(io::Error::other("stopped"))
                } else {
                    Ok(())
                }
            }
        };
        swap_with(local, "x", &checked, true, &stop_at(Step::List), RENAMER).unwrap_err();
        assert_eq!(read(&local.join("x.lftp")), "half");
        assert!(!local.join("x").exists());
        // Stopped right after it was moved aside: the list says where it is.
        swap_with(local, "x", &checked, true, &stop_at(Step::Place), RENAMER).unwrap_err();
        assert!(!local.join("x.lftp").exists());
        let folder = pending(local, "x").unwrap();
        let list = read(&folder.join(LIST));
        assert!(list.starts_with(HEADER), "{list}");
        assert!(list.contains(" lftp-temp\n"), "{list}");
        assert_eq!(read(&folder.join("old/0")), "half");
        // The next try finishes it.
        assert!(resume_swap(local, "x").unwrap().unwrap().is_empty());
        assert_eq!(read(&local.join("x")), "whole new");
        assert!(!partial::status_path(&local.join("x.lftp")).exists());
        assert!(!fetch.exists());
    }

    /// Several downloads start at once; each copy is put together apart.
    #[test]
    fn copies_made_at_the_same_time_dont_mix() {
        let d = tempfile::tempdir().unwrap();
        let local = d.path();
        let names: Vec<String> = (0..8).map(|i| format!("f{i}")).collect();
        for n in &names {
            partial::claim(local, n).unwrap();
            fs::write(local.join(n), vec![n.as_bytes()[1]; 3_000_000]).unwrap();
        }
        std::thread::scope(|s| {
            for n in &names {
                s.spawn(move || seed(local, n, false, &|| false).unwrap());
            }
        });
        for n in &names {
            assert_eq!(
                fs::read(fetch_dir(local).join(n)).unwrap(),
                vec![n.as_bytes()[1]; 3_000_000],
                "{n}"
            );
        }
        assert!(!fetch_dir(local).join(SEEDS_DIR).exists());
    }

    #[test]
    fn a_fetch_under_way_carries_on_there() {
        let d = tempfile::tempdir().unwrap();
        let fetch = fetch_dir(d.path());
        fs::create_dir_all(&fetch).unwrap();
        fs::write(fetch.join("x"), "part").unwrap();
        partial::claim(&fetch, "x").unwrap();
        fs::write(d.path().join("x"), "part").unwrap();
        fs::write(partial::status_path(&d.path().join("x")), "size=9\n").unwrap();
        // Not copied again over the one going on.
        assert!(!place(d.path(), "x", false).seed);
    }

    #[test]
    fn swap_replaces_matching_files_and_keeps_the_rest() {
        let d = tempfile::tempdir().unwrap();
        let local = d.path();
        fs::create_dir_all(local.join("Show/Sub")).unwrap();
        fs::write(local.join("Show/e1"), "old").unwrap();
        fs::write(local.join("Show/notes.txt"), "user's").unwrap();
        let fetch = fetch_dir(local);
        partial::claim(&fetch, "Show").unwrap();
        fs::create_dir_all(fetch.join("Show/Sub/Deeper")).unwrap();
        fs::write(fetch.join("Show/e1"), "new").unwrap();
        fs::write(fetch.join("Show/Sub/Deeper/e2"), "two").unwrap();
        swap_in(
            local,
            "Show",
            &sums(local, "Show", &["e1", "Sub/Deeper/e2"]),
            false,
        )
        .unwrap();
        assert_eq!(read(&local.join("Show/e1")), "new");
        assert_eq!(read(&local.join("Show/Sub/Deeper/e2")), "two");
        assert_eq!(read(&local.join("Show/notes.txt")), "user's");
        assert!(!fetch.exists(), "the fetch folder is cleaned up");

        // A single file.
        fs::write(local.join("x"), "old").unwrap();
        fs::create_dir_all(&fetch).unwrap();
        partial::claim(&fetch, "x").unwrap();
        fs::write(fetch.join("x"), "new").unwrap();
        swap_in(local, "x", &sums(local, "x", &[""]), false).unwrap();
        assert_eq!(read(&local.join("x")), "new");
        assert!(!fetch.exists());
    }

    #[test]
    fn a_clash_moves_nothing() {
        let d = tempfile::tempdir().unwrap();
        let local = d.path();
        fs::create_dir_all(local.join("Show")).unwrap();
        fs::write(local.join("Show/e1"), "old").unwrap();
        // A file where the seedbox has a folder.
        fs::write(local.join("Show/Sub"), "user's file").unwrap();
        let fetch = fetch_dir(local);
        fs::create_dir_all(fetch.join("Show/Sub")).unwrap();
        fs::write(fetch.join("Show/e1"), "new").unwrap();
        fs::write(fetch.join("Show/Sub/e2"), "two").unwrap();
        let err = swap_in(
            local,
            "Show",
            &sums(local, "Show", &["e1", "Sub/e2"]),
            false,
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("'Show/Sub' is a file here"),
            "{err}"
        );
        assert_eq!(read(&local.join("Show/e1")), "old");
        assert_eq!(read(&local.join("Show/Sub")), "user's file");
        assert_eq!(read(&fetch.join("Show/e1")), "new");

        // A folder where the seedbox has a file.
        fs::create_dir(local.join("y")).unwrap();
        fs::write(fetch.join("y"), "new").unwrap();
        let err = swap_in(local, "y", &sums(local, "y", &[""]), false).unwrap_err();
        assert!(err.to_string().contains("'y' is a folder here"), "{err}");
        assert!(local.join("y").is_dir());
        assert!(!swap_pending(local, "Show") && !swap_pending(local, "y"));
    }

    #[test]
    fn only_the_checked_files_are_moved() {
        let d = tempfile::tempdir().unwrap();
        let local = d.path();
        fs::create_dir_all(local.join("Show")).unwrap();
        fs::write(local.join("Show/e1"), "old").unwrap();
        let fetch = fetch_dir(local);
        partial::claim(&fetch, "Show").unwrap();
        fs::create_dir_all(fetch.join("Show")).unwrap();
        fs::write(fetch.join("Show/e1"), "new").unwrap();
        // Never checked: let go with the rest of the copy, never moved in.
        fs::write(fetch.join("Show/stray"), "unchecked").unwrap();
        swap_in(local, "Show", &sums(local, "Show", &["e1"]), false).unwrap();
        assert_eq!(read(&local.join("Show/e1")), "new");
        assert!(!local.join("Show/stray").exists());
        assert!(!fetch.exists());
    }

    /// Every distinct content under `root`, by what it says.
    fn contents(root: &Path) -> Vec<String> {
        let mut out = Vec::new();
        for (rel, is_dir) in walk(root).unwrap() {
            let p = under(root, &rel);
            let n = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if !is_dir
                && ![LIST, PLACED, DROPPED, "finished"].contains(&n)
                && let Ok(s) = fs::read_to_string(&p)
            {
                out.push(s);
            }
        }
        out
    }

    fn set_up(local: &Path) {
        fs::create_dir_all(local.join("Show/sub")).unwrap();
        fs::write(local.join("Show/a"), "old-a").unwrap();
        fs::write(local.join("Show/sub/b"), "old-b").unwrap();
        fs::write(local.join("Show/mine"), "mine").unwrap();
        let fetch = fetch_dir(local);
        partial::claim(&fetch, "Show").unwrap();
        fs::create_dir_all(fetch.join("Show/sub")).unwrap();
        fs::create_dir_all(fetch.join("Show/new")).unwrap();
        fs::write(fetch.join("Show/a"), "new-a").unwrap();
        fs::write(fetch.join("Show/sub/b"), "new-b").unwrap();
        fs::write(fetch.join("Show/new/c"), "new-c").unwrap();
        fs::write(fetch.join("Show/x"), "unchecked").unwrap();
    }

    /// The staged files `rels` of `name`, with their checksums.
    fn sums(local: &Path, name: &str, rels: &[&str]) -> Vec<(PathBuf, [u8; 32])> {
        let root = fetch_dir(local).join(name);
        rels.iter()
            .map(|r| {
                (
                    PathBuf::from(r),
                    sha_of(&under(&root, Path::new(r))).unwrap(),
                )
            })
            .collect()
    }

    fn sha(text: &str) -> [u8; 32] {
        use sha2::{Digest, Sha256};
        Sha256::digest(text.as_bytes()).into()
    }

    fn checked() -> Vec<(PathBuf, [u8; 32])> {
        [("a", "new-a"), ("sub/b", "new-b"), ("new/c", "new-c")]
            .map(|(p, t)| (PathBuf::from(p), sha(t)))
            .to_vec()
    }

    /// Runs one swap try that stops at step `stop` (counted from 0), if it
    /// gets that far. True if it stopped there.
    fn try_swap(
        local: &Path,
        how: Renamer,
        stop: Option<usize>,
    ) -> (io::Result<Vec<PathBuf>>, bool) {
        let count = std::cell::Cell::new(0);
        let fault = |_: Step| {
            let n = count.get();
            count.set(n + 1);
            if Some(n) == stop {
                Err(io::Error::other("stopped here"))
            } else {
                Ok(())
            }
        };
        let r = swap_with(local, "Show", &checked(), false, &fault, how);
        let stopped = stop.is_some_and(|s| count.get() > s);
        (r, stopped)
    }

    /// After any try: every one of `need` is somewhere, except an original
    /// the swap let go, and that only while the new file in its place is
    /// the checked one (dot's fourth review: an old copy goes only once the
    /// new file was confirmed, after the last stop; nobody writes during a
    /// try, so what is there now is what was confirmed).
    fn assert_kept(local: &Path, need: &[&str], when: &str) {
        let all = contents(local);
        let show = local.join("Show");
        for n in need {
            if all.iter().any(|c| c == n) {
                continue;
            }
            let (path, new) = match *n {
                "old-a" | "old-edited" => ("a", "new-a"),
                "old-b" => ("sub/b", "new-b"),
                _ => panic!("'{n}' lost {when}"),
            };
            let there = fs::read_to_string(show.join(path)).unwrap_or_default();
            assert_eq!(
                there, new,
                "'{n}' let go without its new file confirmed {when}"
            );
        }
    }

    /// One case: stop at `first`, maybe edit, stop at `second` of the next
    /// try, then a try that runs through. False once `first` (or `second`)
    /// is past the last step.
    fn case(base: &Path, how: Renamer, edit: bool, first: usize, second: Option<usize>) -> bool {
        let tmp = tempfile::tempdir_in(base).unwrap();
        let local = tmp.path();
        set_up(local);
        let mut need = vec!["new-a", "new-b", "new-c", "mine", "old-a", "old-b"];
        let when = format!("(stops {first}, {second:?}, edit {edit}, {how:?})");
        let (r, stopped) = try_swap(local, how, Some(first));
        if !stopped {
            r.unwrap();
            return false;
        }
        assert!(r.is_err());
        assert_kept(local, &need, &when);
        let mut conflict = false;
        // Whether the original was still kept when the user wrote over
        // the new file (then it must stay).
        let mut old_a_kept_at_edit = false;
        let mut old_b_kept_at_edit = false;
        if edit {
            // The user writes the file while the swap is half done.
            let a = local.join("Show/a");
            // Before the list is written nothing has started: what is there
            // then is simply the file the swap replaces.
            let listed = pending(local, "Show").is_some();
            let text = if listed { "edited!" } else { "old-edited" };
            match fs::read_to_string(&a) {
                // The user writes over it: what it said is theirs to lose.
                Ok(was) => {
                    if was == "new-a" {
                        old_a_kept_at_edit = contents(local).iter().any(|c| c == "old-a");
                        old_b_kept_at_edit = contents(local).iter().any(|c| c == "old-b");
                        if !old_a_kept_at_edit {
                            // Let go before, while the new file was there
                            // and confirmed (checked above).
                            need.retain(|n| *n != "old-a");
                        }
                    }
                    need.retain(|n| *n != was);
                }
                // Moved aside, the new one not in yet: a new file there now
                // must stop the swap for good, with everything kept.
                Err(_) => conflict = true,
            }
            fs::write(&a, text).unwrap();
            need.push(text);
        }
        let (r, stopped) = try_swap(local, how, second);
        if second.is_some() && !stopped {
            return false;
        }
        assert_kept(local, &need, &when);
        let r = if stopped {
            let (r, _) = try_swap(local, how, None);
            assert_kept(local, &need, &when);
            r
        } else {
            r
        };
        let show = local.join("Show");
        if conflict {
            let e = r.unwrap_err().to_string();
            assert!(
                e.contains("something new is at") && e.contains("next try"),
                "{e} {when}"
            );
            assert!(swap_pending(local, "Show"));
            return true;
        }
        let changed = r.unwrap_or_else(|e| panic!("{e} {when}"));
        assert!(!swap_pending(local, "Show"), "{when}");
        let a = read(&show.join("a"));
        assert!(a == "new-a" || a == "edited!", "{a} {when}");
        assert_eq!(read(&show.join("sub/b")), "new-b");
        assert_eq!(read(&show.join("new/c")), "new-c");
        assert_eq!(read(&show.join("mine")), "mine");
        assert!(!show.join("x").exists(), "{when}");
        assert!(!fetch_dir(local).join("Show").exists(), "{when}");
        // Originals are let go once every new file is confirmed. Once the
        // user wrote over a new file, none that was still there goes, and
        // that is said.
        let all = contents(local);
        let off = a == "edited!";
        assert_eq!(
            all.iter().any(|c| c == "old-b"),
            off && old_b_kept_at_edit,
            "{when}"
        );
        assert_eq!(
            all.iter().any(|c| c == "old-a"),
            a == "edited!" && old_a_kept_at_edit,
            "{when}"
        );
        if off {
            assert_eq!(changed, [show.join("a")], "{when}");
        } else {
            assert!(changed.is_empty(), "{when}");
        }
        assert_eq!(
            all.iter().filter(|c| *c == "edited!").count(),
            usize::from(need.contains(&"edited!")),
            "{when}"
        );
        assert!(!all.iter().any(|c| c == "old-edited"), "{when}");
        true
    }

    /// The coordinator's test for dot's third review: the swap is stopped
    /// (a failure, or a kill: it does nothing more either way) at every
    /// single step, and then at every step of the next try, with the user
    /// writing the file in between or not, on disks with and without hard
    /// links and a rename that refuses to replace. At every point every
    /// byte of the old, the new and the written files is somewhere, and in
    /// the end the new copy is in place with the user's writing kept.
    fn stop_at_every_step_loses_nothing_in(base: &Path, pairs: bool) -> usize {
        let ways = [
            RENAMER,
            Renamer {
                no_replace_flag: false,
                links: true,
            },
            Renamer {
                no_replace_flag: false,
                links: false,
            },
        ];
        let mut cases = 0;
        for how in ways {
            for edit in [false, true] {
                for first in 0.. {
                    if !case(base, how, edit, first, None) {
                        break;
                    }
                    cases += 1;
                    if pairs {
                        for second in 0.. {
                            if !case(base, how, edit, first, Some(second)) {
                                break;
                            }
                            cases += 1;
                        }
                    }
                }
            }
        }
        cases
    }

    #[test]
    fn stop_at_every_step_loses_nothing() {
        let base = tempfile::tempdir().unwrap();
        let cases = stop_at_every_step_loses_nothing_in(base.path(), true);
        assert!(cases > 300, "{cases}");
    }

    /// The same on a FUSE mount (bindfs), as Unraid's shares are. Needs
    /// bindfs and root or passwordless sudo: set SEEDSYNC_TEST_FUSE=1.
    #[test]
    fn stop_at_every_step_loses_nothing_on_fuse() {
        if std::env::var_os("SEEDSYNC_TEST_FUSE").is_none() {
            return;
        }
        let under_dir = tempfile::tempdir().unwrap();
        let mnt = tempfile::tempdir().unwrap();
        let root = rustix::process::getuid().is_root();
        let run = |cmd: &[&str]| {
            let mut c = if root {
                std::process::Command::new(cmd[0])
            } else {
                let mut c = std::process::Command::new("sudo");
                c.arg("-n").arg(cmd[0]);
                c
            };
            c.args(&cmd[1..]).status().unwrap().success()
        };
        let (u, m) = (
            under_dir.path().to_str().unwrap().to_owned(),
            mnt.path().to_str().unwrap().to_owned(),
        );
        assert!(run(&["bindfs", "-o", "allow_other", &u, &m]));
        let result =
            std::panic::catch_unwind(|| stop_at_every_step_loses_nothing_in(mnt.path(), true));
        run(&["umount", &m]);
        match result {
            Ok(cases) => assert!(cases > 300, "{cases}"),
            Err(p) => std::panic::resume_unwind(p),
        }
    }

    /// dot's fourth review, his repro: stopped once every file is placed,
    /// the visible file is edited, then the swap resumes. The original is
    /// kept (the new file no longer has the checked SHA-256), and the swap
    /// says which file changed.
    #[test]
    fn an_edit_after_placing_keeps_the_original() {
        let d = tempfile::tempdir().unwrap();
        let local = d.path();
        set_up(local);
        let placed_at = {
            let count = std::cell::Cell::new(0);
            let at = std::cell::Cell::new(None);
            let fault = |step: Step| {
                if step == Step::Placed && at.get().is_none() {
                    at.set(Some(count.get()));
                }
                count.set(count.get() + 1);
                Ok(())
            };
            let tmp = tempfile::tempdir().unwrap();
            set_up(tmp.path());
            swap_with(tmp.path(), "Show", &checked(), false, &fault, RENAMER).unwrap();
            at.get().unwrap()
        };
        // dot's fifth review: a changed file that replaced nothing counts
        // too, and while any file is off, no original goes.
        for (edit, other) in [("Show/a", "old-b"), ("Show/new/c", "old-a")] {
            let d = tempfile::tempdir().unwrap();
            let local = d.path();
            set_up(local);
            let (r, stopped) = try_swap(local, RENAMER, Some(placed_at));
            assert!(stopped && r.is_err());
            fs::write(local.join(edit), "edited!").unwrap();
            let changed = resume_swap(local, "Show").unwrap().unwrap();
            assert_eq!(changed, [local.join(edit)], "{edit}");
            let all = contents(local);
            assert!(all.iter().any(|c| c == "old-a"), "{edit}: old-a kept");
            assert!(all.iter().any(|c| c == "old-b"), "{edit}: old-b kept");
            assert!(all.iter().any(|c| c == other));
            assert_eq!(read(&local.join(edit)), "edited!");
        }
        let _ = local;
    }

    /// dot's edge from PR 15: what a swap keeps never goes with the item.
    /// Deleting the item gives up a half-done swap, and its folder, with
    /// the original in it, stays; so does one that kept an edited file.
    #[test]
    fn a_swaps_kept_files_outlive_deleting_the_item() {
        let d = tempfile::tempdir().unwrap();
        let local = d.path();
        set_up(local);
        let (r, stopped) = try_swap(local, RENAMER, Some(3));
        assert!(stopped && r.is_err());
        assert!(swap_pending(local, "Show"));
        // What delete_local does.
        drop_swap(local, "Show").unwrap();
        std::fs::remove_dir_all(local.join("Show")).unwrap();
        std::fs::remove_dir_all(fetch_dir(local).join("Show")).unwrap();
        finish(&fetch_dir(local), "Show").unwrap();
        assert!(!swap_pending(local, "Show"));
        assert!(contents(local).iter().any(|c| c == "old-a"));
        // A new swap of the same name takes a folder of its own.
        set_up(local);
        swap_in(local, "Show", &checked(), false).unwrap();
        assert!(contents(local).iter().any(|c| c == "old-a"));
        assert_eq!(read(&local.join("Show/a")), "new-a");
    }

    #[test]
    fn discard_only_touches_seedsyncs_own_downloads() {
        let d = tempfile::tempdir().unwrap();
        let local = d.path();
        fs::write(local.join("x"), "user's").unwrap();
        let err = discard(local, "x", false, &[local.join("x")]).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(read(&local.join("x")), "user's");

        partial::claim(local, "Show").unwrap();
        fs::create_dir(local.join("Show")).unwrap();
        let bad = local.join("Show/e1");
        fs::write(&bad, "wrong").unwrap();
        fs::write(partial::status_path(&bad), "size=5\n").unwrap();
        fs::write(local.join("Show/e2"), "right").unwrap();
        // Claimed and written, but never named (a crash): only probably
        // SeedSync's, so left, and the claim ended to download beside it.
        assert!(!discard(local, "Show", true, std::slice::from_ref(&bad)).unwrap());
        assert!(bad.exists());
        assert!(!partial::owns(local, "Show", true));
        partial::claim(local, "Show").unwrap();
        // Named by its claim (as after every engine run): certain.
        partial::stamp(local, "Show").unwrap();
        assert!(discard(local, "Show", true, std::slice::from_ref(&bad)).unwrap());
        assert!(!bad.exists());
        assert!(!partial::status_path(&bad).exists());
        assert_eq!(read(&local.join("Show/e2")), "right");
    }
}
