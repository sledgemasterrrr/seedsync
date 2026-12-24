//! Builds the file model from what the scans found, what is transferring and
//! what was downloaded before.
//!
//! The state rules are the ones SeedSync v0.8.6 uses (`model_builder.py`), so
//! files land in the same states as before. Two differences: progress comes
//! from bytes on disk instead of lftp's output, and archive names are matched
//! without regard to case (`.RAR` counts).

use crate::file::{FileState, ModelFile, Phase};
use crate::scan::ScannedFile;
use std::collections::{BTreeMap, BTreeSet, HashMap};

/// A transfer the supervisor is running or waiting to run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActiveTransfer {
    /// True while the transfer runs, false while it waits in the queue.
    pub running: bool,
    /// Speed in bytes per second, if known.
    pub speed: Option<u64>,
    /// What a running transfer is doing after its last byte, if anything.
    pub phase: Option<Phase>,
}

/// A download SeedSync compared with the seedbox and found identical:
/// what both copies were then. A local copy counts as Downloaded only while
/// neither has changed since: every seedbox file still has the size and
/// date it had, and every local file of those the size and date it had.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CheckedCopy {
    /// Total bytes on the seedbox when checked.
    pub size: u64,
    /// The seedbox file's modification time when checked (files only).
    pub modified: Option<i64>,
    /// [`remote_fingerprint`] of the seedbox's copy when checked.
    pub remote_tree: u64,
    /// [`local_fingerprint`] of the local copy when checked.
    pub local_tree: u64,
}

impl CheckedCopy {
    /// The record for a check that just matched `remote` and `local`.
    pub fn of(remote: &ScannedFile, local: &ScannedFile) -> Self {
        Self {
            size: remote.size,
            modified: (!remote.is_dir).then_some(remote.modified).flatten(),
            remote_tree: remote_fingerprint(remote),
            local_tree: local_fingerprint(remote, Some(local)),
        }
    }

    /// True if `remote` and `local` are still the copies that were checked.
    pub fn still_matches(&self, remote: &ScannedFile, local: Option<&ScannedFile>) -> bool {
        self.size == remote.size
            && self.remote_tree == remote_fingerprint(remote)
            && self.local_tree == local_fingerprint(remote, local)
    }
}

/// FNV-1a, so a fingerprint means the same in every build.
struct Fnv(u64);

impl Fnv {
    fn new() -> Self {
        Self(0xcbf2_9ce4_8422_2325)
    }
    fn add(&mut self, bytes: &[u8]) {
        for b in bytes {
            self.0 ^= u64::from(*b);
            self.0 = self.0.wrapping_mul(0x0100_0000_01b3);
        }
    }
    fn file(&mut self, path: &str, f: Option<&ScannedFile>) {
        self.add(path.as_bytes());
        self.add(&[0]);
        match f {
            Some(f) if !f.is_dir => {
                self.add(&f.size.to_le_bytes());
                self.add(&f.modified.unwrap_or(i64::MIN).to_le_bytes());
            }
            _ => self.add(b"-"),
        }
    }
}

/// Every file in `f` (itself for a file), by path inside it.
fn files_of<'a>(f: &'a ScannedFile, at: &str, out: &mut Vec<(String, &'a ScannedFile)>) {
    if f.is_dir {
        for c in &f.children {
            let path = if at.is_empty() {
                c.name.clone()
            } else {
                format!("{at}/{}", c.name)
            };
            files_of(c, &path, out);
        }
    } else {
        out.push((at.to_owned(), f));
    }
}

/// The paths, sizes and dates of every seedbox file of an item.
pub fn remote_fingerprint(remote: &ScannedFile) -> u64 {
    let mut files = Vec::new();
    files_of(remote, "", &mut files);
    files.sort_by(|a, b| a.0.cmp(&b.0));
    let mut h = Fnv::new();
    for (path, f) in files {
        h.file(&path, Some(f));
    }
    h.0
}

/// The sizes and dates of the local copies of the seedbox's files of an
/// item. Other local files (extracted ones, the user's own) don't count.
pub fn local_fingerprint(remote: &ScannedFile, local: Option<&ScannedFile>) -> u64 {
    let mut files = Vec::new();
    files_of(remote, "", &mut files);
    files.sort_by(|a, b| a.0.cmp(&b.0));
    let mut h = Fnv::new();
    for (path, _) in files {
        let here = match local {
            None => None,
            Some(l) if path.is_empty() => Some(l),
            Some(l) => l.find(&path),
        };
        h.file(&path, here);
    }
    h.0
}

/// Everything the model is built from.
#[derive(Debug, Default, Clone, Copy)]
pub struct ModelInputs<'a> {
    /// Top-level entries on the seedbox.
    pub remote: &'a [ScannedFile],
    /// Top-level entries in the local folder.
    pub local: &'a [ScannedFile],
    /// Queued and running transfers, by name.
    pub active: Option<&'a HashMap<String, ActiveTransfer>>,
    /// Names that finished downloading at some point.
    pub downloaded: Option<&'a BTreeSet<String>>,
    /// Names that were extracted.
    pub extracted: Option<&'a BTreeSet<String>>,
    /// Names being extracted right now.
    pub extracting: Option<&'a BTreeSet<String>>,
    /// Names whose local copy was compared with the seedbox and matched.
    /// Without an entry, a copy of the right size is only Unchecked.
    pub checked: Option<&'a BTreeMap<String, CheckedCopy>>,
    /// Names SeedSync started downloading and hasn't finished (its claim
    /// is still in the download folder). A copy of the right size among
    /// them is a download that stopped before its check, so it stays
    /// Default and is fetched (and checked) again, never Unchecked.
    pub unfinished: Option<&'a BTreeSet<String>>,
}

/// True if the name looks like an archive SeedSync can extract.
pub fn is_archive_name(name: &str) -> bool {
    const EXT: [&str; 13] = [
        "7z", "bz2", "gz", "lz", "rar", "tar", "tgz", "tbz", "tbz2", "txz", "zip", "zipx", "xz",
    ];
    match name.rsplit_once('.') {
        // A leading dot alone is a hidden file, not an extension.
        Some((stem, ext)) if !stem.is_empty() => EXT.iter().any(|e| e.eq_ignore_ascii_case(ext)),
        _ => false,
    }
}

/// Builds the model: one entry per top-level name, sorted by name.
///
/// When the seedbox and the local folder disagree on whether a name is a
/// file or a folder, the seedbox wins; the local side is ignored for that
/// name (it can't be the same thing).
pub fn build_model(inputs: ModelInputs<'_>) -> Vec<ModelFile> {
    let empty_set = BTreeSet::new();
    let empty_active = HashMap::new();
    let active = inputs.active.unwrap_or(&empty_active);
    let downloaded = inputs.downloaded.unwrap_or(&empty_set);
    let extracted = inputs.extracted.unwrap_or(&empty_set);
    let extracting = inputs.extracting.unwrap_or(&empty_set);
    let empty_checked = BTreeMap::new();
    let checked = inputs.checked.unwrap_or(&empty_checked);
    let unfinished = inputs.unfinished.unwrap_or(&empty_set);

    let remote: BTreeMap<&str, &ScannedFile> =
        inputs.remote.iter().map(|f| (f.name.as_str(), f)).collect();
    let local: BTreeMap<&str, &ScannedFile> =
        inputs.local.iter().map(|f| (f.name.as_str(), f)).collect();
    let mut names: BTreeSet<&str> = remote.keys().chain(local.keys()).copied().collect();
    names.extend(active.keys().map(String::as_str));

    let mut out = Vec::with_capacity(names.len());
    for name in names {
        let r = remote.get(name).copied();
        let mut l = local.get(name).copied();
        let status = active.get(name);
        let is_dir = match (r, l) {
            (Some(r), _) => r.is_dir,
            (None, Some(l)) => l.is_dir,
            // Only queued, not seen by any scan yet: skip until a scan has it.
            (None, None) => continue,
        };
        if l.is_some_and(|l| l.is_dir != is_dir) {
            l = None;
        }
        let Some(mut file) = new_file(name, is_dir) else {
            continue;
        };
        if let Some(status) = status {
            file.state = if status.running {
                FileState::Downloading
            } else {
                FileState::Queued
            };
        }
        fill(&mut file, r, l);
        if is_dir {
            let top = file.state;
            add_children(&mut file, r, l, top);
        }
        if let Some(status) = status.filter(|s| s.running) {
            file.downloading_speed = status.speed;
            file.phase = status.phase;
            if let (Some(speed), Some(total), Some(done)) =
                (status.speed, file.remote_size, file.transferred_size)
            {
                file.eta_secs = eta(total.saturating_sub(done), speed);
            }
        }

        if file.state == FileState::Default {
            if fully_downloaded(&file) {
                let matches =
                    r.is_some_and(|r| checked.get(name).is_some_and(|c| c.still_matches(r, l)));
                if unfinished.contains(name) {
                    // SeedSync's download of it isn't finished (or not yet
                    // checked): not done, whatever an older check said.
                } else if matches {
                    file.state = FileState::Downloaded;
                } else {
                    file.state = FileState::Unchecked;
                    mark_unchecked(&mut file);
                }
            } else if file.local_size.is_none() && downloaded.contains(name) {
                file.state = FileState::Deleted;
            }
        }
        if extracting.contains(name)
            && matches!(
                file.state,
                FileState::Default | FileState::Downloaded | FileState::Unchecked
            )
            && file.local_size.is_some()
        {
            file.state = FileState::Extracting;
        }
        if file.state == FileState::Downloaded && extracted.contains(name) {
            file.state = FileState::Extracted;
        }
        out.push(file);
    }
    out
}

/// Files inside an unchecked folder aren't shown as Downloaded either.
fn mark_unchecked(dir: &mut ModelFile) {
    for c in &mut dir.children {
        if c.state == FileState::Downloaded {
            c.state = FileState::Unchecked;
        }
        mark_unchecked(c);
    }
}

fn eta(remaining: u64, speed: u64) -> Option<u64> {
    (speed > 0).then(|| remaining.div_ceil(speed))
}

fn new_file(name: &str, is_dir: bool) -> Option<ModelFile> {
    ModelFile::new(name, is_dir).ok()
}

fn fill(file: &mut ModelFile, r: Option<&ScannedFile>, l: Option<&ScannedFile>) {
    file.remote_size = r.map(|r| r.size);
    file.local_size = l.map(|l| l.size);
    file.remote_modified = r.and_then(|r| r.modified);
    file.local_modified = l.and_then(|l| l.modified);
    if !file.is_dir {
        if let (Some(r), Some(l)) = (r, l) {
            file.transferred_size = Some(l.size.min(r.size));
        }
        file.is_extractable = is_archive_name(&file.name);
    } else if r.is_some() && l.is_some() {
        file.transferred_size = Some(0);
    }
}

/// Adds the children of a folder, summing transferred bytes and archive
/// flags upwards.
fn add_children(
    dir: &mut ModelFile,
    r: Option<&ScannedFile>,
    l: Option<&ScannedFile>,
    top_state: FileState,
) {
    let rc: BTreeMap<&str, &ScannedFile> = r
        .map(|r| r.children.iter().map(|c| (c.name.as_str(), c)).collect())
        .unwrap_or_default();
    let lc: BTreeMap<&str, &ScannedFile> = l
        .map(|l| l.children.iter().map(|c| (c.name.as_str(), c)).collect())
        .unwrap_or_default();
    let names: BTreeSet<&str> = rc.keys().chain(lc.keys()).copied().collect();
    let mut transferred = 0u64;
    let mut any_transferred = false;
    for name in names {
        let rch = rc.get(name).copied();
        let mut lch = lc.get(name).copied();
        let is_dir = rch.map_or_else(|| lch.is_some_and(|c| c.is_dir), |c| c.is_dir);
        if lch.is_some_and(|c| c.is_dir != is_dir) {
            lch = None;
        }
        let Some(mut child) = new_file(name, is_dir) else {
            continue;
        };
        fill(&mut child, rch, lch);
        child.state = if is_dir {
            FileState::Default
        } else {
            match (rch, lch) {
                // Exactly the seedbox's size: a bigger local file is a
                // different file, not a finished one.
                (Some(rc), Some(lc)) if lc.size == rc.size => FileState::Downloaded,
                (Some(_), Some(_)) if top_state == FileState::Downloading => FileState::Downloading,
                (Some(_), _) if matches!(top_state, FileState::Queued | FileState::Downloading) => {
                    FileState::Queued
                }
                _ => FileState::Default,
            }
        };
        if is_dir {
            add_children(&mut child, rch, lch, top_state);
        }
        if let Some(t) = child.transferred_size {
            transferred = transferred.saturating_add(t);
            any_transferred = true;
        }
        dir.is_extractable |= child.is_extractable;
        dir.children.push(child);
    }
    if any_transferred || dir.transferred_size.is_some() {
        dir.transferred_size = Some(transferred);
    }
}

/// A file whose local copy has exactly the remote size, or a folder where
/// every remote file is downloaded. (v0.8.6 took "at least the remote
/// size", which showed a bigger, different local file as downloaded.)
fn fully_downloaded(file: &ModelFile) -> bool {
    if !file.is_dir {
        return matches!((file.local_size, file.remote_size), (Some(l), Some(r)) if l == r);
    }
    if file.remote_size.is_none() {
        return false;
    }
    fn all(dir: &ModelFile) -> bool {
        dir.children.iter().all(|c| {
            if c.is_dir {
                all(c)
            } else {
                c.remote_size.is_none() || c.state == FileState::Downloaded
            }
        })
    }
    all(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f(name: &str, size: u64) -> ScannedFile {
        ScannedFile::file(name, size, Some(100))
    }

    fn d(name: &str, children: Vec<ScannedFile>) -> ScannedFile {
        ScannedFile::dir(name, Some(100), children)
    }

    /// Check records for `names`, as if each was just compared with `remote`.
    fn checked_as(remote: &[ScannedFile], names: &[&str]) -> BTreeMap<String, CheckedCopy> {
        remote
            .iter()
            .filter(|r| names.contains(&r.name.as_str()))
            .map(|r| (r.name.clone(), CheckedCopy::of(r, r)))
            .collect()
    }

    fn state_of(model: &[ModelFile], name: &str) -> FileState {
        model
            .iter()
            .find(|m| m.name == name)
            .map(|m| m.state)
            .unwrap_or_else(|| panic!("{name} missing"))
    }

    #[test]
    fn archive_names() {
        for n in ["a.rar", "A.RAR", "x.tar.gz", "p.7z", "q.zipx"] {
            assert!(is_archive_name(n), "{n}");
        }
        for n in [".rar", "movie.mkv", "rar", "a.r00x"] {
            assert!(!is_archive_name(n), "{n}");
        }
    }

    #[test]
    fn basic_states() {
        let remote = [
            f("new", 10),
            f("done", 10),
            f("partial", 10),
            f("gone", 10),
            d("Show", vec![f("e1", 5), f("e2", 5)]),
        ];
        let local = [
            f("done", 10),
            f("partial", 4),
            f("local-only", 3),
            d("Show", vec![f("e1", 5), f("e2", 5)]),
        ];
        let downloaded: BTreeSet<String> = ["gone".to_owned()].into();
        let checked = checked_as(&remote, &["done", "Show"]);
        let m = build_model(ModelInputs {
            remote: &remote,
            local: &local,
            downloaded: Some(&downloaded),
            checked: Some(&checked),
            ..Default::default()
        });
        assert_eq!(state_of(&m, "new"), FileState::Default);
        assert_eq!(state_of(&m, "done"), FileState::Downloaded);
        assert_eq!(state_of(&m, "partial"), FileState::Default);
        assert_eq!(state_of(&m, "gone"), FileState::Deleted);
        assert_eq!(state_of(&m, "local-only"), FileState::Default);
        assert_eq!(state_of(&m, "Show"), FileState::Downloaded);
        let partial = m.iter().find(|x| x.name == "partial").unwrap();
        assert_eq!(partial.transferred_size, Some(4));
        // Sorted by name.
        let names: Vec<_> = m.iter().map(|x| x.name.as_str()).collect();
        let mut sorted = names.clone();
        sorted.sort();
        assert_eq!(names, sorted);
    }

    #[test]
    fn folder_progress_and_child_states() {
        let remote = [d(
            "Show",
            vec![f("e1.rar", 5), f("e2", 5), d("Sub", vec![f("e3", 7)])],
        )];
        let local = [d("Show", vec![f("e1.rar", 5), f("e2", 2)])];
        let mut active = HashMap::new();
        active.insert(
            "Show".to_owned(),
            ActiveTransfer {
                running: true,
                speed: Some(4),
                phase: None,
            },
        );
        let m = build_model(ModelInputs {
            remote: &remote,
            local: &local,
            active: Some(&active),
            ..Default::default()
        });
        let show = &m[0];
        assert_eq!(show.state, FileState::Downloading);
        assert_eq!(show.transferred_size, Some(7));
        assert_eq!(show.remote_size, Some(17));
        assert_eq!(show.eta_secs, Some(3)); // 10 left at 4/s
        assert!(show.is_extractable);
        assert_eq!(show.child("e1.rar").unwrap().state, FileState::Downloaded);
        assert_eq!(show.child("e2").unwrap().state, FileState::Downloading);
        assert_eq!(
            show.child("Sub").unwrap().child("e3").unwrap().state,
            FileState::Queued
        );
    }

    #[test]
    fn queued_extracting_extracted() {
        let remote = [f("q", 10), f("x", 10), f("y", 10)];
        let local = [f("x", 10), f("y", 10)];
        let mut active = HashMap::new();
        active.insert(
            "q".to_owned(),
            ActiveTransfer {
                running: false,
                speed: None,
                phase: None,
            },
        );
        active.insert(
            "not-scanned-yet".to_owned(),
            ActiveTransfer {
                running: false,
                speed: None,
                phase: None,
            },
        );
        let extracting: BTreeSet<String> = ["x".to_owned()].into();
        let extracted: BTreeSet<String> = ["y".to_owned()].into();
        let checked = checked_as(&remote, &["x", "y"]);
        let m = build_model(ModelInputs {
            remote: &remote,
            local: &local,
            active: Some(&active),
            extracting: Some(&extracting),
            extracted: Some(&extracted),
            checked: Some(&checked),
            ..Default::default()
        });
        assert_eq!(m.len(), 3);
        assert_eq!(state_of(&m, "q"), FileState::Queued);
        assert_eq!(state_of(&m, "x"), FileState::Extracting);
        assert_eq!(state_of(&m, "y"), FileState::Extracted);
    }

    #[test]
    fn partly_moved_folder_is_default_not_deleted() {
        // The user moved one episode out: the folder is still there locally.
        let remote = [d("Show", vec![f("e1", 5), f("e2", 5)])];
        let local = [d("Show", vec![f("e2", 5)])];
        let downloaded: BTreeSet<String> = ["Show".to_owned()].into();
        let m = build_model(ModelInputs {
            remote: &remote,
            local: &local,
            downloaded: Some(&downloaded),
            ..Default::default()
        });
        assert_eq!(m[0].state, FileState::Default);
    }

    #[test]
    fn file_folder_mismatch_trusts_the_seedbox() {
        let remote = [f("x", 10)];
        let local = [d("x", vec![f("y", 1)])];
        let m = build_model(ModelInputs {
            remote: &remote,
            local: &local,
            ..Default::default()
        });
        assert!(!m[0].is_dir);
        assert_eq!(m[0].local_size, None);
    }

    /// dot's review: a bigger local file is a different file, not a
    /// finished download, on its own and inside a folder.
    #[test]
    fn bigger_local_copy_is_not_downloaded() {
        let remote = [f("movie", 10), d("Show", vec![f("e1", 5), f("e2", 5)])];
        let local = [f("movie", 12), d("Show", vec![f("e1", 5), f("e2", 9)])];
        let m = build_model(ModelInputs {
            remote: &remote,
            local: &local,
            ..Default::default()
        });
        let movie = m.iter().find(|x| x.name == "movie").unwrap();
        assert_eq!(movie.state, FileState::Default);
        let show = m.iter().find(|x| x.name == "Show").unwrap();
        assert_eq!(show.state, FileState::Default);
        let e1 = show.children.iter().find(|c| c.name == "e1").unwrap();
        let e2 = show.children.iter().find(|c| c.name == "e2").unwrap();
        assert_eq!(e1.state, FileState::Downloaded);
        assert_eq!(e2.state, FileState::Default);
    }

    /// dot's review: a copy of the right size that SeedSync didn't confirm
    /// matches the seedbox is Unchecked, not Downloaded, and so is one whose
    /// seedbox copy changed since it was checked.
    #[test]
    fn right_size_alone_is_unchecked() {
        let remote = [
            f("never-checked", 10),
            f("checked", 10),
            f("changed-date", 10),
            f("changed-size", 12),
            d("Show", vec![f("e1", 5), f("e2", 5)]),
        ];
        let local = [
            f("never-checked", 10),
            f("checked", 10),
            f("changed-date", 10),
            f("changed-size", 12),
            d("Show", vec![f("e1", 5), f("e2", 5)]),
        ];
        let mut checked = checked_as(&remote, &["checked", "changed-date", "changed-size"]);
        checked.get_mut("changed-date").unwrap().remote_tree ^= 1;
        checked.get_mut("changed-size").unwrap().size = 10;
        let extracted: BTreeSet<String> = ["never-checked".to_owned()].into();
        let m = build_model(ModelInputs {
            remote: &remote,
            local: &local,
            checked: Some(&checked),
            extracted: Some(&extracted),
            ..Default::default()
        });
        assert_eq!(state_of(&m, "checked"), FileState::Downloaded);
        // Extracted needs a checked copy too.
        assert_eq!(state_of(&m, "never-checked"), FileState::Unchecked);
        assert_eq!(state_of(&m, "changed-date"), FileState::Unchecked);
        assert_eq!(state_of(&m, "changed-size"), FileState::Unchecked);
        let show = m.iter().find(|x| x.name == "Show").unwrap();
        assert_eq!(show.state, FileState::Unchecked);
        assert!(
            show.children
                .iter()
                .all(|c| c.state == FileState::Unchecked)
        );

        // A folder's date may change (a client touching it); its size is
        // what counts.
        let mut checked = checked_as(&remote, &["Show"]);
        checked.get_mut("Show").unwrap().modified = Some(1);
        let m = build_model(ModelInputs {
            remote: &remote,
            local: &local,
            checked: Some(&checked),
            ..Default::default()
        });
        assert_eq!(state_of(&m, "Show"), FileState::Downloaded);
    }

    /// dot's review: a check covers the copies as they were. A local file
    /// changed since (another date, same size) or a seedbox file inside a
    /// folder changed since (same total) makes it Unchecked again; files
    /// added here (extracted ones) don't.
    #[test]
    fn a_check_covers_both_copies_as_they_were() {
        let remote = [d("Show", vec![f("e1", 5), f("e2", 5)]), f("a", 10)];
        let local = remote.clone();
        let checked = checked_as(&remote, &["Show", "a"]);
        let state = |remote: &[ScannedFile], local: &[ScannedFile]| {
            let m = build_model(ModelInputs {
                remote,
                local,
                checked: Some(&checked),
                ..Default::default()
            });
            (state_of(&m, "Show"), state_of(&m, "a"))
        };
        assert_eq!(
            state(&remote, &local),
            (FileState::Downloaded, FileState::Downloaded)
        );
        let mut touched = local.clone();
        touched[1].modified = Some(999);
        touched[0].children[0].modified = Some(999);
        assert_eq!(
            state(&remote, &touched),
            (FileState::Unchecked, FileState::Unchecked)
        );
        // A seedbox file inside the folder replaced by another of the same
        // size: the folder's total is the same, its record isn't.
        let mut replaced = remote.clone();
        replaced[0].children[0].modified = Some(999);
        assert_eq!(state(&replaced, &local).0, FileState::Unchecked);
    }

    /// A download SeedSync stopped after the last byte but before the check
    /// isn't done: it stays Default so it is fetched and checked again.
    #[test]
    fn stopped_before_its_check_is_not_done() {
        let remote = [f("a", 10), d("Show", vec![f("e1", 5)])];
        let local = remote.clone();
        let unfinished: BTreeSet<String> = ["a".to_owned(), "Show".to_owned()].into();
        let m = build_model(ModelInputs {
            remote: &remote,
            local: &local,
            unfinished: Some(&unfinished),
            ..Default::default()
        });
        assert_eq!(state_of(&m, "a"), FileState::Default);
        assert_eq!(state_of(&m, "Show"), FileState::Default);
        // An older check doesn't make a download in progress done.
        let checked = checked_as(&remote, &["a"]);
        let m = build_model(ModelInputs {
            remote: &remote,
            local: &local,
            unfinished: Some(&unfinished),
            checked: Some(&checked),
            ..Default::default()
        });
        assert_eq!(state_of(&m, "a"), FileState::Default);
    }
}
