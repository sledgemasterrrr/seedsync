//! Running 7-Zip or tar, with progress, stop and plain-English errors.

use crate::links::remove_outward_links;
use crate::moves::{self, Failure, Move};
use crate::names::{self, CaseRules, Member};
use crate::plan::Job;
use crate::staging::{kept_files_in, make_staging, remove_abandoned, remove_tree};
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::sync::watch;

/// Why an extraction didn't finish. Messages are written for the user.
#[derive(Debug, thiserror::Error)]
pub enum ExtractError {
    /// The name isn't a single file or folder name.
    #[error("'{0}' is not a valid name")]
    BadName(String),
    /// Not something SeedSync can extract.
    #[error("'{0}' is not an archive")]
    NotAnArchive(String),
    /// A folder with no archives in it.
    #[error("'{0}' has no archives in it")]
    NoArchives(String),
    /// A zero-byte archive.
    #[error("'{0}' is empty")]
    Empty(String),
    /// No extraction program installed.
    #[error(
        "{0} is not installed. Install the 7zip and 7zip-rar packages (the Docker image has them)"
    )]
    ToolMissing(&'static str),
    /// The archive needs a password.
    #[error("{0} is password protected; extract it by hand")]
    PasswordProtected(String),
    /// Broken or incomplete archive.
    #[error("{name} can't be extracted because {detail}")]
    Damaged {
        /// Archive file name.
        name: String,
        /// Why, in plain words.
        detail: String,
    },
    /// Out of space.
    #[error("The disk is full while extracting {0}")]
    DiskFull(String),
    /// Can't write the output.
    #[error("No permission to write the extracted files of {0}")]
    Permission(String),
    /// Stopped by SeedSync (shutdown).
    #[error("Extraction stopped")]
    Stopped,
    /// File system error reading the download.
    #[error("Can't read {path}: {source}")]
    Io {
        /// Path involved.
        path: String,
        /// The OS error.
        source: std::io::Error,
    },
    /// Extracting would replace files that are already there.
    #[error(
        "{name} wasn't extracted because {existing}{more} already exists in the extract folder. \
         Move or delete it, or turn on \"Replace existing files when extracting\" in Settings"
    )]
    WouldOverwrite {
        /// Archive (or folder) name.
        name: String,
        /// The first existing path, relative to the extract folder.
        existing: String,
        /// " (and N more)" when there are more.
        more: String,
    },
    /// Two archives of one request would write different things at the
    /// same place. Replacing files can't honour both, so nothing is
    /// extracted, whatever the setting.
    #[error(
        "{name} wasn't extracted because two of its archives would both write {path}{more}. \
         Extract them one at a time into different folders"
    )]
    ArchivesClash {
        /// Archive (or folder) name.
        name: String,
        /// The first path both would write.
        path: String,
        /// " (and N more)" when there are more.
        more: String,
    },
    /// The output folder ignores case and the archive has two names that
    /// are the same there: one would be lost.
    #[error(
        "{name} wasn't extracted because the extract folder ignores upper and lower case, so \
         {first} and {second} would be the same file there. Extract to a folder on a disk that \
         keeps them apart, such as a normal Linux disk"
    )]
    SameNameIgnoringCase {
        /// Archive file name.
        name: String,
        /// The first name, as in the archive.
        first: String,
        /// The other one.
        second: String,
    },
    /// Anything else the extractor reported.
    #[error("Extracting {name} failed: {detail}")]
    Failed {
        /// Archive file name.
        name: String,
        /// What the extractor said.
        detail: String,
    },
}

impl ExtractError {
    pub(crate) fn io(path: &Path, e: &std::io::Error) -> Self {
        Self::Io {
            path: path.display().to_string(),
            source: std::io::Error::new(e.kind(), e.to_string()),
        }
    }
}

/// Runs extractions with the programs found on this machine.
///
/// Every archive is unpacked into a hidden staging folder next to its
/// output first. Only when all archives of a request unpacked cleanly is
/// anything moved into place, so a failure or stop never leaves half an
/// extraction behind. If moving itself fails or is stopped, what was moved
/// goes back. Files that already exist are never replaced unless
/// [`Extractor::overwrite`] is on (identical files don't count). Links that
/// lead outside the output folder are left out.
#[derive(Debug, Clone)]
pub struct Extractor {
    seven_zip: Option<PathBuf>,
    tar: Option<PathBuf>,
    overwrite: bool,
}

fn find_in_path(names: &[&str]) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        for name in names {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

impl Extractor {
    /// Looks for `7z` (Debian/Ubuntu, with the rar plugin) or `7zz` (the
    /// official build), and `tar`, on `PATH`.
    pub fn detect() -> Self {
        Self {
            seven_zip: find_in_path(&["7z", "7zz"]),
            tar: find_in_path(&["tar"]),
            overwrite: false,
        }
    }

    /// Uses these programs (tests, or a custom install).
    pub fn with_programs(seven_zip: Option<PathBuf>, tar: Option<PathBuf>) -> Self {
        Self {
            seven_zip,
            tar,
            overwrite: false,
        }
    }

    /// Lets extracted files replace different files already in the output
    /// folder. Off by default: an extraction that would replace something
    /// fails with [`ExtractError::WouldOverwrite`] and changes nothing.
    pub fn overwrite(mut self, on: bool) -> Self {
        self.overwrite = on;
        self
    }

    /// The 7-Zip program in use, if any.
    pub fn seven_zip(&self) -> Option<&Path> {
        self.seven_zip.as_deref()
    }

    /// Unpacks every job in order. `progress` gets the overall percentage
    /// (by archive size). All of them are unpacked into staging folders
    /// first and moved into place only if every one succeeded; a failure or
    /// a stop (when `stop` turns true) removes the staging folders and
    /// leaves the output folders as they were.
    pub async fn extract_all(
        &self,
        jobs: &[Job],
        mut progress: impl FnMut(u8) + Send,
        stop: &mut watch::Receiver<bool>,
    ) -> Result<(), ExtractError> {
        let total: u64 = jobs.iter().map(|j| j.size.max(1)).sum::<u64>().max(1);
        let mut done: u64 = 0;
        let mut staged: Vec<Staged> = Vec::new();
        let mut result = Ok(());
        // Once per run, before any staging of ours exists: several jobs
        // can share an output folder.
        let mut cleaned = std::collections::HashSet::new();
        for job in jobs {
            if cleaned.insert(job.out_dir.clone()) {
                remove_abandoned(&job.out_dir);
            }
        }
        for job in jobs {
            let weight = job.size.max(1);
            let base = done;
            let name = archive_name(job);
            let staging = match make_staging(&job.out_dir) {
                Ok(p) => p,
                Err(e) => {
                    result = Err(classify_io(&name, &job.out_dir, &e));
                    break;
                }
            };
            let ignores_case = names::ignores_case(&staging);
            staged.push(Staged {
                staging: staging.clone(),
                out_dir: job.out_dir.clone(),
                name: name.clone(),
                ignores_case,
            });
            if let Err(e) = self
                .unpack(
                    job,
                    &staging,
                    ignores_case,
                    |p| {
                        // 100 only once everything is in place.
                        let overall = (base + weight * u64::from(p) / 100) * 100 / total;
                        progress(u8::try_from(overall.min(99)).unwrap_or(99));
                    },
                    stop,
                )
                .await
            {
                result = Err(e);
                break;
            }
            done += weight;
            progress(u8::try_from((done * 100 / total).min(99)).unwrap_or(99));
        }
        let overwrite = self.overwrite;
        let stopping = stop.clone();
        let outcome = tokio::task::spawn_blocking(move || match result {
            Ok(()) => commit(&staged, overwrite, &|| *stopping.borrow()),
            Err(e) => {
                discard(&staged);
                Err(e)
            }
        })
        .await
        .unwrap_or_else(|e| {
            Err(ExtractError::Failed {
                name: String::new(),
                detail: e.to_string(),
            })
        });
        if outcome.is_ok() {
            progress(100);
        }
        outcome
    }

    /// Unpacks one archive (staged and moved into place like
    /// [`Extractor::extract_all`]).
    pub async fn extract_one(
        &self,
        job: &Job,
        progress: impl FnMut(u8) + Send,
        stop: &mut watch::Receiver<bool>,
    ) -> Result<(), ExtractError> {
        self.extract_all(std::slice::from_ref(job), progress, stop)
            .await
    }

    /// Runs the extractor for one archive into the (empty) `staging`
    /// folder. With `ignores_case`, an archive holding names that are the
    /// same there is refused: the extractor would keep only one of them and
    /// call it a success.
    async fn unpack(
        &self,
        job: &Job,
        staging: &Path,
        ignores_case: bool,
        mut progress: impl FnMut(u8) + Send,
        stop: &mut watch::Receiver<bool>,
    ) -> Result<(), ExtractError> {
        if *stop.borrow() {
            return Err(ExtractError::Stopped);
        }
        let name = archive_name(job);
        let cmd = if job.is_compressed_tar() {
            let tar = self.tar.as_ref().ok_or(ExtractError::ToolMissing("tar"))?;
            let mut c = Command::new(tar);
            // GNU tar strips leading '/' and refuses '..' members by default;
            // --no-same-owner keeps files owned by the user SeedSync runs as.
            c.arg("-x")
                .arg("--no-same-owner")
                .arg("-f")
                .arg(&job.archive)
                .arg("-C")
                .arg(staging);
            if ignores_case {
                // Names what it extracts on stdout, unquoted.
                c.args(["-v", "--quoting-style=literal"]);
            }
            c
        } else {
            let seven = self
                .seven_zip
                .as_ref()
                .ok_or(ExtractError::ToolMissing("7-Zip"))?;
            if ignores_case {
                refuse_case_clash(&name, &list_with_7z(seven, job, stop).await?)?;
            }
            let mut c = Command::new(seven);
            // x: keep folders; -y: yes to all; -aos: never overwrite (the
            // staging folder starts empty; replacing real files is decided
            // when moving into place); -p-: never prompt for a password;
            // -bsp1: percentages on stdout; -bso0: no file list; -bse2:
            // errors on stderr.
            let mut out = std::ffi::OsString::from("-o");
            out.push(staging);
            c.args(["x", "-y", "-aos", "-p-", "-bsp1", "-bso0", "-bse2"])
                .arg(out)
                .arg("--")
                .arg(&job.archive);
            c
        };
        let is_tar = job.is_compressed_tar();
        let mut tar_names = Vec::new();
        let mut pending = Vec::new();
        let mut last = None;
        let (status, stderr_text) = run_tool(
            cmd,
            &name,
            |bytes| {
                if is_tar {
                    // File names, not percentages.
                    tar_names.extend_from_slice(bytes);
                    return;
                }
                pending.extend_from_slice(bytes);
                if let Some(p) = last_percent(&pending)
                    && last != Some(p)
                {
                    last = Some(p);
                    progress(p);
                }
                // Only the tail can hold a partial number.
                if pending.len() > 64 {
                    pending.drain(..pending.len() - 16);
                }
            },
            stop,
        )
        .await?;
        if ignores_case && is_tar {
            // First, because a clash can also be why tar failed.
            refuse_case_clash(&name, &names::parse_tar_listing(&tar_names))?;
        }
        let ok = if is_tar {
            status.success()
        } else {
            seven_zip_ok(status.code(), &stderr_text)
        };
        if ok {
            if !is_tar
                && stderr_text.contains(SKIPPED_LINK)
                && let Some(seven) = &self.seven_zip
            {
                let members = list_with_7z(seven, job, stop).await?;
                remove_link_placeholders(staging, &members, &stderr_text)
                    .map_err(|e| classify_io(&name, staging, &e))?;
            }
            let said = tidy(&stderr_text);
            if !stderr_text.trim().is_empty() {
                tracing::warn!(archive = %name, %said, "the extractor left something out");
            }
            let empty = std::fs::read_dir(staging)
                .map_err(|e| ExtractError::io(staging, &e))?
                .next()
                .is_none();
            if empty && !stderr_text.trim().is_empty() {
                return Err(ExtractError::Failed {
                    name,
                    detail: format!("nothing in it could be extracted. {said}"),
                });
            }
            if empty {
                tracing::warn!(archive = %name, "the archive has nothing in it");
            }
            progress(100);
            return Ok(());
        }
        Err(classify(&name, &stderr_text))
    }
}

/// Runs an extractor to its end, or kills it when `stop` turns true.
/// `on_stdout` gets its output as it comes. Returns how it exited and what
/// it wrote to stderr.
async fn run_tool(
    mut cmd: Command,
    name: &str,
    mut on_stdout: impl FnMut(&[u8]) + Send,
    stop: &mut watch::Receiver<bool>,
) -> Result<(ExitStatus, String), ExtractError> {
    let failed = |e: std::io::Error| ExtractError::Failed {
        name: name.to_owned(),
        detail: e.to_string(),
    };
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = cmd.spawn().map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => ExtractError::ToolMissing("7-Zip"),
        _ => failed(e),
    })?;
    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();
    let err_reader = tokio::spawn(async move {
        let mut buf = Vec::new();
        if let Some(s) = stderr.as_mut() {
            // Keep reading so the child never blocks on a full pipe.
            let _ = s.read_to_end(&mut buf).await;
        }
        buf
    });
    let mut chunk = [0u8; 4096];
    let status = loop {
        tokio::select! {
            read = async {
                match stdout.as_mut() {
                    Some(s) => s.read(&mut chunk).await,
                    None => std::future::pending().await,
                }
            } => {
                match read {
                    Ok(0) | Err(_) => stdout = None,
                    Ok(n) => on_stdout(&chunk[..n]),
                }
            }
            status = child.wait() => break status,
            changed = stop.changed() => {
                if changed.is_err() || *stop.borrow() {
                    let _ = child.kill().await;
                    return Err(ExtractError::Stopped);
                }
            }
        }
    };
    // It can exit with its last output still unread in the pipe.
    if let Some(s) = stdout.as_mut() {
        while let Ok(n) = s.read(&mut chunk).await
            && n > 0
        {
            on_stdout(&chunk[..n]);
        }
    }
    let stderr = String::from_utf8_lossy(&err_reader.await.unwrap_or_default()).into_owned();
    Ok((status.map_err(failed)?, stderr))
}

/// Lists an archive's entries, for what 7-Zip unpacks.
async fn list_with_7z(
    seven: &Path,
    job: &Job,
    stop: &mut watch::Receiver<bool>,
) -> Result<Vec<Member>, ExtractError> {
    let name = archive_name(job);
    let mut cmd = Command::new(seven);
    cmd.args(["l", "-slt", "-ba", "-p-", "-sccUTF-8", "-bse2", "--"])
        .arg(&job.archive);
    let mut listing = Vec::new();
    let (status, errors) = run_tool(cmd, &name, |b| listing.extend_from_slice(b), stop).await?;
    // 1 = warnings only.
    if !matches!(status.code(), Some(0 | 1)) {
        return Err(classify(&name, &errors));
    }
    Ok(names::parse_7z_listing(&String::from_utf8_lossy(&listing)))
}

/// How 7-Zip starts the line for a link it left out because it leads
/// outside. The link and its target follow, separated by " : ".
const SKIPPED_LINK: &str = "ERROR: Dangerous link path was ignored : ";

/// Whether 7-Zip extracted all it should: 0 = ok, 1 = warnings only (files
/// still extracted), 2 = errors, fine if they are all about links it left
/// out. No code means it was killed, whatever it said before that.
fn seven_zip_ok(code: Option<i32>, stderr: &str) -> bool {
    match code {
        Some(0 | 1) => true,
        Some(2) => {
            let mut lines = stderr.lines().map(str::trim).filter(|l| !l.is_empty());
            let first = lines.next();
            first
                .into_iter()
                .chain(lines)
                .all(|l| l.starts_with(SKIPPED_LINK))
                && first.is_some()
        }
        _ => false,
    }
}

/// Newer versions of 7-Zip (26.00 does, 23.01 doesn't) leave an empty file
/// where they left out a link. It isn't in the archive, so it goes: only
/// where the archive has a link, and nothing else, by exactly that name, and
/// 7-Zip said it left that one out.
fn remove_link_placeholders(
    staging: &Path,
    members: &[Member],
    stderr: &str,
) -> std::io::Result<()> {
    let said: Vec<&str> = stderr
        .lines()
        .filter_map(|l| l.trim().strip_prefix(SKIPPED_LINK))
        .collect();
    let others: std::collections::HashSet<&Path> = members
        .iter()
        .filter(|m| !m.is_link)
        .map(|m| m.path.as_path())
        .collect();
    for link in members.iter().filter(|m| m.is_link) {
        let start = format!("{} : ", link.path.display());
        let plain = link
            .path
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)));
        if !plain || others.contains(link.path.as_path()) {
            continue;
        }
        let path = staging.join(&link.path);
        if said.iter().any(|l| l.starts_with(&start))
            && std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_file() && m.len() == 0)
        {
            std::fs::remove_file(&path)?;
        }
    }
    Ok(())
}

fn refuse_case_clash(name: &str, members: &[Member]) -> Result<(), ExtractError> {
    match names::case_clash(members) {
        None => Ok(()),
        Some((first, second)) => Err(ExtractError::SameNameIgnoringCase {
            name: name.to_owned(),
            first: first.display().to_string(),
            second: second.display().to_string(),
        }),
    }
}

fn archive_name(job: &Job) -> String {
    job.archive
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// One archive unpacked into a staging folder, waiting to be moved into
/// `out_dir`.
#[derive(Debug)]
struct Staged {
    staging: PathBuf,
    out_dir: PathBuf,
    name: String,
    /// `out_dir` treats names that differ only by case as the same.
    ignores_case: bool,
}

fn discard(staged: &[Staged]) {
    for s in staged {
        remove_tree(&s.staging);
    }
}

/// Moves every staged tree into place. First removes links that lead outside
/// the output folder, then checks all of them for files
/// that would be replaced; unless `overwrite` is on, any such file stops
/// the whole extraction before anything moves. A failure while moving, or
/// `stopped` turning true, takes back every move.
fn commit(
    staged: &[Staged],
    overwrite: bool,
    stopped: &dyn Fn() -> bool,
) -> Result<(), ExtractError> {
    for s in staged {
        if let Err(e) = drop_outward_links(s) {
            discard(staged);
            return Err(e);
        }
    }
    let mut conflicts = Vec::new();
    for s in staged {
        if let Err(e) = find_conflicts(&s.staging, &s.out_dir, Path::new(""), &mut conflicts) {
            discard(staged);
            return Err(classify_io(&s.name, &s.out_dir, &e));
        }
    }
    // The archives must not clash with each other either, wherever their
    // output folders are (the same one, or one inside another). Unlike a
    // clash with an existing file, replacing can't settle it (one would
    // undo the other, or remove the folder another is staged in), so it is
    // refused even when replacing is on, before anything moves.
    let mut clashes = Vec::new();
    let layout = match batch_clashes(staged, &mut clashes) {
        Ok(l) => l,
        Err(e) => {
            discard(staged);
            let first = &staged[0];
            return Err(classify_io(&first.name, &first.out_dir, &e));
        }
    };
    if !clashes.is_empty() {
        discard(staged);
        clashes.sort();
        clashes.dedup();
        let more = match clashes.len() {
            1 => String::new(),
            n => format!(" (and {} more)", n - 1),
        };
        // Shown relative to the outermost output folder.
        let base = staged
            .iter()
            .map(|s| s.out_dir.as_path())
            .min_by_key(|p| p.components().count());
        let show = |p: &Path| {
            base.and_then(|b| p.strip_prefix(b).ok())
                .unwrap_or(p)
                .display()
                .to_string()
        };
        let (path, other) = &clashes[0];
        let mut path_text = show(path);
        if path != other {
            path_text = format!(
                "{path_text} (the same as {} in a folder that ignores upper and lower case)",
                show(other)
            );
        }
        return Err(ExtractError::ArchivesClash {
            name: staged.first().map(|s| s.name.clone()).unwrap_or_default(),
            path: path_text,
            more,
        });
    }
    conflicts.sort();
    conflicts.dedup();
    if !conflicts.is_empty() && !overwrite {
        discard(staged);
        let name = staged.first().map(|s| s.name.clone()).unwrap_or_default();
        let more = match conflicts.len() {
            1 => String::new(),
            n => format!(" (and {} more)", n - 1),
        };
        return Err(ExtractError::WouldOverwrite {
            name,
            existing: conflicts[0].display().to_string(),
            more,
        });
    }
    let mut plan = Plan {
        layout,
        overwrite,
        made: std::collections::HashSet::new(),
        moves: Vec::new(),
        archives: Vec::new(),
    };
    for (i, s) in staged.iter().enumerate() {
        if let Err(e) = plan.add(&s.staging, &s.out_dir, i, &s.out_dir, false) {
            discard(staged);
            if e.kind() == std::io::ErrorKind::Other {
                // Not from the disk: a folder that must not be replaced.
                return Err(ExtractError::Failed {
                    name: s.name.clone(),
                    detail: e.to_string(),
                });
            }
            return Err(classify_io(&s.name, &s.out_dir, &e));
        }
    }
    let result = moves::run(&plan.moves, stopped);
    // Only what never left them is in the staging folders: identical files,
    // merged folders and, after a failure, files that weren't moved yet.
    discard(staged);
    let explain = |i: usize, e: &std::io::Error| {
        let s = &staged[plan.archives[i]];
        if stopped() {
            ExtractError::Stopped
        } else {
            classify_io(&s.name, &s.out_dir, e)
        }
    };
    match result {
        Ok(()) => Ok(()),
        Err(Failure::Undone(i, e)) => Err(explain(i, &e)),
        Err(Failure::Halfway(i, e, second, folders)) => {
            let what = format!(
                "{}. Putting everything back stopped halfway ({second}), so some extracted files \
                 may be in the extract folder",
                explain(i, &e)
            );
            Err(kept_failure(&staged[plan.archives[i]].name, what, &folders))
        }
        Err(Failure::Unsaved(e, folders)) => {
            let what = format!(
                "the files are extracted, but it isn't sure that they are safely on the disk ({e})"
            );
            Err(kept_failure(&staged[0].name, what, &folders))
        }
    }
}

/// An error that says which protected folders are left.
fn kept_failure(name: &str, mut detail: String, folders: &[PathBuf]) -> ExtractError {
    for f in folders {
        detail += &format!(
            ". Files that were set aside are kept in {}; original-names.txt in it says where they \
             belong",
            f.display()
        );
    }
    tracing::error!(%detail, "an extraction left files in a protected folder");
    ExtractError::Failed {
        name: name.to_owned(),
        detail,
    }
}

/// Leaves out links that lead outside the output folder (the log says
/// which). An archive with nothing else in it is an error, not a success.
fn drop_outward_links(s: &Staged) -> Result<(), ExtractError> {
    let io = |e: std::io::Error| classify_io(&s.name, &s.out_dir, &e);
    let removed = remove_outward_links(&s.staging, &s.out_dir).map_err(io)?;
    let Some(first) = removed.first() else {
        return Ok(());
    };
    tracing::warn!(
        archive = %s.name, link = %first.display(), count = removed.len(),
        "left out links that point outside the extract folder"
    );
    if std::fs::read_dir(&s.staging).map_err(io)?.next().is_none() {
        return Err(ExtractError::Failed {
            name: s.name.clone(),
            detail: "it only holds links that point outside the extract folder".into(),
        });
    }
    Ok(())
}

/// What fills a final path.
struct Seen {
    staged: PathBuf,
    to: PathBuf,
    is_dir: bool,
}

/// Everything a batch puts in place, by [`names::key`]: the first archive's
/// spelling of each path.
struct Layout {
    seen: std::collections::HashMap<Vec<u8>, Seen>,
    rules: CaseRules,
}

impl Layout {
    /// Where `name` goes in `dst`: spelled as the first archive that has it
    /// did. `Show` and `show` are one folder where case is ignored, but a
    /// network share can go on saying for a second that `show` isn't there
    /// after `Show` was made, so the disk can't be asked.
    fn target(&self, dst: &Path, name: &std::ffi::OsStr) -> PathBuf {
        let to = dst.join(name);
        match self.seen.get(&self.rules.key(&to)) {
            Some(s) => dst.join(s.to.file_name().unwrap_or(name)),
            None => to,
        }
    }
}

/// Final paths that two staged trees of one batch would both fill with
/// different things (different files, or a file and a folder), each with
/// the other archive's path for it. Folders merge; identical files don't
/// count. Names are compared the way the disk they go to does.
fn batch_clashes(staged: &[Staged], out: &mut Vec<(PathBuf, PathBuf)>) -> std::io::Result<Layout> {
    fn walk(
        src: &Path,
        dst: &Path,
        rules: &CaseRules,
        seen: &mut std::collections::HashMap<Vec<u8>, Seen>,
        out: &mut Vec<(PathBuf, PathBuf)>,
    ) -> std::io::Result<()> {
        for entry in std::fs::read_dir(src)? {
            let entry = entry?;
            let from = entry.path();
            let to = dst.join(entry.file_name());
            let is_dir = entry.file_type()?.is_dir();
            let key = rules.key(&to);
            match seen.get(&key) {
                None => {
                    seen.insert(
                        key,
                        Seen {
                            staged: from.clone(),
                            to: to.clone(),
                            is_dir,
                        },
                    );
                }
                Some(s) if s.is_dir && is_dir => {}
                Some(s) if !s.is_dir && !is_dir && same_entry(&s.staged, &from)? => {}
                Some(s) => out.push((to.clone(), s.to.clone())),
            }
            if is_dir {
                walk(&from, &to, rules, seen, out)?;
            }
        }
        Ok(())
    }
    let rules = CaseRules::new(staged.iter().map(|s| (s.out_dir.as_path(), s.ignores_case)));
    let mut seen = std::collections::HashMap::new();
    // Every output folder (and the folders above it) must stay a folder:
    // a file from another archive there would replace the folder this
    // archive is staged in.
    for s in staged {
        for dir in s.out_dir.ancestors() {
            seen.insert(
                rules.key(dir),
                Seen {
                    staged: s.staging.clone(),
                    to: dir.to_path_buf(),
                    is_dir: true,
                },
            );
        }
    }
    for s in staged {
        walk(&s.staging, &s.out_dir, &rules, &mut seen, out)?;
    }
    Ok(Layout { seen, rules })
}

/// Paths (relative to the output folder) that exist and differ from what
/// was extracted. Folders merge; identical files don't count.
fn find_conflicts(
    src: &Path,
    dst: &Path,
    rel: &Path,
    out: &mut Vec<PathBuf>,
) -> std::io::Result<()> {
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let target = dst.join(entry.file_name());
        let Some(existing) = symlink_meta(&target)? else {
            continue;
        };
        let kind = entry.file_type()?;
        let rel = rel.join(entry.file_name());
        if kind.is_dir() && existing.is_dir() {
            find_conflicts(&entry.path(), &target, &rel, out)?;
        } else if !same_entry(&entry.path(), &target)? {
            out.push(rel);
        }
    }
    Ok(())
}

/// Works out every move before the first one is made.
struct Plan {
    layout: Layout,
    overwrite: bool,
    /// Keys of the folders the moves so far bring in. What the disk has at
    /// those places now no longer counts.
    made: std::collections::HashSet<Vec<u8>>,
    moves: Vec<Move>,
    /// Which archive each move is for.
    archives: Vec<usize>,
}

impl Plan {
    /// Plans moving `src`'s contents into the folder `dst`, merging folders.
    /// Identical files stay where they are; different ones are replaced
    /// (only reached with overwrite on, or when nothing conflicts). `fresh`:
    /// `dst` is a folder brought in by an earlier move.
    fn add(
        &mut self,
        src: &Path,
        dst: &Path,
        archive: usize,
        out_dir: &Path,
        fresh: bool,
    ) -> std::io::Result<()> {
        for entry in std::fs::read_dir(src)? {
            let entry = entry?;
            let from = entry.path();
            let is_dir = entry.file_type()?.is_dir();
            let to = self.layout.target(dst, &entry.file_name());
            let key = self.layout.rules.key(&to);
            // An earlier archive has the same: a folder to merge with, or an
            // identical file (anything else was refused).
            let earlier = self.layout.seen.get(&key).is_some_and(|s| s.staged != from);
            let fresh = fresh || self.made.contains(&key);
            if fresh && earlier {
                if is_dir {
                    self.add(&from, &to, archive, out_dir, true)?;
                }
                continue;
            }
            let existing = if fresh { None } else { symlink_meta(&to)? };
            let replace = match existing {
                Some(m) if is_dir && m.is_dir() => {
                    self.add(&from, &to, archive, out_dir, false)?;
                    continue;
                }
                Some(_) if same_entry(&from, &to)? => continue,
                // Moved in by an earlier archive, once its turn comes.
                _ if earlier => continue,
                None => false,
                Some(m) if self.overwrite => {
                    // The folder goes, and all in it.
                    if m.is_dir()
                        && let Some(kept) = kept_files_in(&to)?
                    {
                        return Err(moves::kept_error(&kept));
                    }
                    true
                }
                // Appeared after the check: never replace it unasked.
                Some(_) => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::AlreadyExists,
                        format!("{} already exists", to.display()),
                    ));
                }
            };
            if is_dir {
                self.made.insert(key);
            }
            self.moves.push(Move {
                from,
                to,
                replace,
                out_dir: out_dir.to_path_buf(),
            });
            self.archives.push(archive);
        }
        Ok(())
    }
}

fn symlink_meta(path: &Path) -> std::io::Result<Option<std::fs::Metadata>> {
    match std::fs::symlink_metadata(path) {
        Ok(m) => Ok(Some(m)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// True if both are regular files with the same bytes, or links to the same
/// place. Links are never followed, and nothing else (folders, pipes) counts
/// as the same.
fn same_entry(a: &Path, b: &Path) -> std::io::Result<bool> {
    let (ma, mb) = (std::fs::symlink_metadata(a)?, std::fs::symlink_metadata(b)?);
    if ma.is_symlink() && mb.is_symlink() {
        return Ok(std::fs::read_link(a)? == std::fs::read_link(b)?);
    }
    Ok(ma.is_file() && mb.is_file() && same_content(a, b)?)
}

/// True if two regular files hold the same bytes.
fn same_content(a: &Path, b: &Path) -> std::io::Result<bool> {
    use std::io::Read;
    if std::fs::metadata(a)?.len() != std::fs::metadata(b)?.len() {
        return Ok(false);
    }
    let (mut fa, mut fb) = (std::fs::File::open(a)?, std::fs::File::open(b)?);
    let (mut ba, mut bb) = (vec![0u8; 64 * 1024], vec![0u8; 64 * 1024]);
    loop {
        let n = fa.read(&mut ba)?;
        if n == 0 {
            return Ok(true);
        }
        fb.read_exact(&mut bb[..n])?;
        if ba[..n] != bb[..n] {
            return Ok(false);
        }
    }
}

/// The last `NN%` in 7-Zip's progress output.
fn last_percent(buf: &[u8]) -> Option<u8> {
    let text = String::from_utf8_lossy(buf);
    let mut found = None;
    for (i, _) in text.match_indices('%') {
        let digits: String = text[..i]
            .chars()
            .rev()
            .take_while(char::is_ascii_digit)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        if let Ok(p) = digits.parse::<u8>()
            && p <= 100
        {
            found = Some(p);
        }
    }
    found
}

fn classify_io(name: &str, path: &Path, e: &std::io::Error) -> ExtractError {
    match e.raw_os_error() {
        Some(28) => ExtractError::DiskFull(name.to_owned()),
        Some(13) | Some(1) | Some(30) => ExtractError::Permission(name.to_owned()),
        _ => ExtractError::io(path, e),
    }
}

/// Turns the extractor's error text into something a person can act on.
fn classify(name: &str, stderr: &str) -> ExtractError {
    let lower = stderr.to_lowercase();
    let has = |words: &[&str]| words.iter().any(|w| lower.contains(w));
    let name = name.to_owned();
    if has(&["wrong password", "encrypted"]) {
        ExtractError::PasswordProtected(name)
    } else if has(&["no space left", "errno=28", "disk full"]) {
        ExtractError::DiskFull(name)
    } else if has(&["permission denied", "errno=13", "read-only file system"]) {
        ExtractError::Permission(name)
    } else if has(&[
        "unexpected end",
        "unexpected eof",
        "missing volume",
        "unavailable data",
    ]) {
        ExtractError::Damaged {
            name,
            detail: "parts of it are missing. The download may be incomplete, or a part of a \
                     split archive is missing"
                .into(),
        }
    } else if has(&[
        "is not archive",
        "cannot open the file as",
        "not in gzip format",
    ]) {
        ExtractError::Damaged {
            name,
            detail: "it isn't a readable archive. The download may be incomplete or damaged".into(),
        }
    } else if has(&["data error", "crc failed", "headers error"]) {
        ExtractError::Damaged {
            name,
            detail: "its contents are damaged (checksum error). Downloading it again may fix it"
                .into(),
        }
    } else {
        ExtractError::Failed {
            name,
            detail: tidy(stderr),
        }
    }
}

/// The first few lines of an unknown error, without "ERROR:" labels or
/// full paths (only the last part of a path is kept).
fn tidy(stderr: &str) -> String {
    let detail = stderr
        .lines()
        .map(|l| {
            let l = l.trim();
            l.strip_prefix("ERROR:").unwrap_or(l).trim()
        })
        .filter(|l| !l.is_empty() && !l.starts_with("System ERROR"))
        .take(3)
        .map(|l| {
            l.split(' ')
                .map(|w| match w.rsplit_once('/') {
                    Some((_, last)) if w.starts_with('/') && !last.is_empty() => last,
                    _ => w,
                })
                .collect::<Vec<_>>()
                .join(" ")
        })
        .collect::<Vec<_>>()
        .join(" ");
    if detail.is_empty() {
        "no details given".to_owned()
    } else {
        detail
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn reads_the_newest_percentage() {
        assert_eq!(
            last_percent(b"  0%\x08\x08\x08\x08 12% 1 - a\x08\x08 80%"),
            Some(80)
        );
        assert_eq!(last_percent(b"no numbers"), None);
        assert_eq!(last_percent(b"100%"), Some(100));
    }

    #[test]
    fn archives_clash_by_case_only_where_case_is_ignored() {
        let work = tempfile::tempdir().unwrap();
        let out = work.path().join("Out");
        let staged = |ignores_case| {
            // Two archives for Out/CD1 and Out/cd1: Info.txt and INFO.txt.
            [("one", "CD1", "Info.txt"), ("two", "cd1", "INFO.txt")].map(|(name, dir, file)| {
                let staging = work.path().join(name);
                std::fs::create_dir_all(&staging).unwrap();
                std::fs::write(staging.join(file), name).unwrap();
                std::fs::create_dir_all(out.join(dir)).unwrap();
                Staged {
                    staging,
                    out_dir: out.join(dir),
                    name: name.to_owned(),
                    ignores_case,
                }
            })
        };
        let clashes = |ignores_case| {
            let mut found = Vec::new();
            batch_clashes(&staged(ignores_case), &mut found).unwrap();
            found
        };
        assert_eq!(clashes(false), []);
        let pair = (out.join("cd1/INFO.txt"), out.join("CD1/Info.txt"));
        assert_eq!(clashes(true), [pair]);
        let err = commit(&staged(true), true, &|| false)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("INFO.txt (the same as Info.txt in a folder that ignores"),
            "{err}"
        );
        assert!(
            tree(&out).values().all(Option::is_none),
            "nothing may move in"
        );
    }

    /// On a normal disk `show` really isn't there after `Show` was made,
    /// which is what a network share can claim for a moment.
    #[test]
    fn folders_that_differ_by_case_merge_without_asking_the_disk() {
        let work = tempfile::tempdir().unwrap();
        let out = work.path().join("out");
        std::fs::create_dir(&out).unwrap();
        let staged = [("one", "Show/Sub/a"), ("two", "show/sub/b")].map(|(name, file)| {
            let staging = work.path().join(name);
            let file = staging.join(file);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, name).unwrap();
            Staged {
                staging,
                out_dir: out.clone(),
                name: name.to_owned(),
                ignores_case: true,
            }
        });
        commit(&staged, false, &|| false).unwrap();
        assert_eq!(std::fs::read(out.join("Show/Sub/a")).unwrap(), b"one");
        assert_eq!(std::fs::read(out.join("Show/Sub/b")).unwrap(), b"two");
        assert_eq!(std::fs::read_dir(&out).unwrap().count(), 1);
    }

    /// Every path under `dir`, with a file's contents.
    fn tree(dir: &Path) -> std::collections::BTreeMap<PathBuf, Option<Vec<u8>>> {
        let mut all = std::collections::BTreeMap::new();
        let mut stack = vec![dir.to_path_buf()];
        while let Some(d) = stack.pop() {
            for e in std::fs::read_dir(d).unwrap().flatten() {
                let is_dir = e.file_type().unwrap().is_dir();
                all.insert(
                    e.path(),
                    (!is_dir).then(|| std::fs::read(e.path()).unwrap()),
                );
                if is_dir {
                    stack.push(e.path());
                }
            }
        }
        all
    }

    /// Stopped before each move in turn, with files, folders and a link
    /// being replaced: the output folder is as it was every time. On a
    /// normal disk, and on those in `SEEDSYNC_TEST_CASELESS_DIRS` (SMB in CI).
    #[cfg(unix)]
    #[test]
    fn a_stop_at_any_point_of_the_move_changes_nothing() {
        stop_at_every_move(&std::env::temp_dir());
        if let Some(roots) = std::env::var_os("SEEDSYNC_TEST_CASELESS_DIRS") {
            std::env::split_paths(&roots).for_each(|r| stop_at_every_move(&r));
        }
    }

    /// A folder that holds the only copy of something isn't replaced:
    /// files an interrupted extraction kept, or (dot's fifth review) files a
    /// download's move into place kept, under a download folder inside it.
    #[test]
    fn a_folder_with_kept_files_is_not_replaced() {
        a_folder_with_kept_files_is_not_replaced_in(false);
        a_folder_with_kept_files_is_not_replaced_in(true);
    }

    fn a_folder_with_kept_files_is_not_replaced_in(swap: bool) {
        let work = tempfile::tempdir().unwrap();
        let out = work.path().join("out");
        let inner = out.join("Show/Season");
        let kept = if swap {
            let kept = inner
                .join(seedsync_core::FETCH_DIR)
                .join(seedsync_core::SWAPS_DIR)
                .join("x.1");
            std::fs::create_dir_all(&kept).unwrap();
            kept
        } else {
            crate::staging::make_backup(&inner).unwrap()
        };
        std::fs::create_dir(kept.join("old")).unwrap();
        std::fs::write(kept.join("old/0"), "only copy").unwrap();
        let extract = || {
            let staging = make_staging(&out).unwrap();
            std::fs::write(staging.join("Show"), "new").unwrap();
            std::fs::write(staging.join("another"), "new").unwrap();
            let staged = [Staged {
                staging,
                out_dir: out.clone(),
                name: "a.zip".to_owned(),
                ignores_case: false,
            }];
            commit(&staged, true, &|| false)
        };
        let before = tree(&out);
        let e = extract().unwrap_err().to_string();
        assert!(e.contains(kept.to_str().unwrap()), "{e}");
        let kind = if swap {
            "a download replaced"
        } else {
            "interrupted extraction"
        };
        assert!(e.contains(kind), "{e}");
        assert_eq!(tree(&out), before);
        // Once the files are taken out, the empty folder is no obstacle.
        std::fs::remove_file(kept.join("old/0")).unwrap();
        extract().unwrap();
        assert_eq!(std::fs::read(out.join("Show")).unwrap(), b"new");
    }

    #[cfg(unix)]
    fn stop_at_every_move(root: &Path) {
        for steps in 0.. {
            let work = tempfile::tempdir_in(root).unwrap();
            let out = work.path().join("out");
            let write = |p: PathBuf, text: &str| {
                std::fs::create_dir_all(p.parent().unwrap()).unwrap();
                std::fs::write(p, text).unwrap();
            };
            for (file, text) in [
                ("same", "same"),
                ("old.txt", "old"),
                ("was-a-folder/deep/x", "x"),
                ("was-a-file", "file"),
                ("Show/kept", "kept"),
                // Named like the list in a protected folder.
                ("original-names.txt", "mine"),
            ] {
                write(out.join(file), text);
            }
            // Some network shares have no links.
            let has_link = std::os::unix::fs::symlink("same", out.join("was-a-link")).is_ok();
            let before = tree(&out);
            let staged = [
                ("one", vec!["same", "old.txt", "was-a-folder", "Show/new"]),
                (
                    "two",
                    vec![
                        "was-a-file/y",
                        "was-a-link",
                        "Show/more/z",
                        "original-names.txt/in",
                    ],
                ),
            ]
            .map(|(name, files)| {
                let staging = make_staging(&out).unwrap();
                for f in files {
                    write(staging.join(f), if f == "same" { "same" } else { "new" });
                }
                Staged {
                    staging,
                    out_dir: out.clone(),
                    name: name.to_owned(),
                    ignores_case: false,
                }
            });
            let left = std::cell::Cell::new(steps);
            let stopped = || {
                left.set(left.get() - 1);
                left.get() < 0
            };
            match commit(&staged, true, &stopped) {
                Err(e) => {
                    assert!(matches!(e, ExtractError::Stopped), "{e}");
                    assert_eq!(tree(&out), before, "stopped after {steps} steps");
                    assert_eq!(out.join("was-a-link").is_symlink(), has_link);
                }
                Ok(()) => {
                    // Asked before writing each of the 10 new files, folders
                    // and links to disk, and before each of the 7 moves (all
                    // but the identical file).
                    assert_eq!(steps, 17, "every step must have been tried");
                    let read = |f: &str| std::fs::read_to_string(out.join(f)).unwrap();
                    for f in [
                        "old.txt",
                        "was-a-folder",
                        "was-a-file/y",
                        "Show/more/z",
                        "original-names.txt/in",
                    ] {
                        assert_eq!(read(f), "new", "{f}");
                    }
                    assert_eq!(read("same"), "same");
                    assert_eq!(read("Show/kept"), "kept");
                    let names = tree(&out);
                    assert!(
                        !names
                            .keys()
                            .any(|p| p.to_string_lossy().contains(".seedsync"))
                    );
                    return;
                }
            }
        }
    }

    #[test]
    fn only_skipped_links_are_forgiven() {
        let link = format!("{SKIPPED_LINK}esc : ../OUT\n");
        assert!(seven_zip_ok(Some(2), &link));
        assert!(seven_zip_ok(Some(2), &format!("\n{link}{link}")));
        assert!(!seven_zip_ok(Some(2), ""));
        let other = format!("{link}ERROR: CRC Failed : Dangerous link path was ignored : x\n");
        assert!(!seven_zip_ok(Some(2), &other));
        // Killed, or a crash, after saying it.
        assert!(!seven_zip_ok(None, &link));
        assert!(!seven_zip_ok(None, ""));
        assert!(!seven_zip_ok(Some(255), &link));
        assert!(seven_zip_ok(Some(0), "") && seven_zip_ok(Some(1), "WARNING: x"));
    }

    #[test]
    fn empty_files_of_the_archive_are_never_taken_for_a_left_out_link() {
        let dir = tempfile::tempdir().unwrap();
        let member = |path: &str, is_link| Member {
            path: path.into(),
            is_dir: false,
            is_link,
        };
        // "a" is a real empty file; the link is called "a : b". "twice" is
        // in the archive as a link and as a file.
        let members = [
            member("a", false),
            member("a : b", true),
            member("twice", true),
            member("twice", false),
            member("fine", true),
        ];
        for f in ["a", "a : b", "twice", "fine"] {
            std::fs::write(dir.path().join(f), b"").unwrap();
        }
        let said = format!("{SKIPPED_LINK}a : b : ../x\n{SKIPPED_LINK}twice : ../x\n");
        remove_link_placeholders(dir.path(), &members, &said).unwrap();
        let mut left: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .map(|e| e.file_name())
            .collect();
        left.sort();
        assert_eq!(left, ["a", "fine", "twice"]);
    }

    /// The disk fills up between unpacking and moving: the list of replaced
    /// files can't be written, and undoing needs no space.
    #[test]
    fn a_disk_full_while_moving_changes_nothing() {
        let Some(small) = std::env::var_os("SEEDSYNC_TEST_SMALL_DISK") else {
            eprintln!("skipping: SEEDSYNC_TEST_SMALL_DISK not set");
            return;
        };
        let work = tempfile::tempdir_in(small).unwrap();
        let out = work.path().join("out");
        std::fs::create_dir(&out).unwrap();
        std::fs::write(out.join("old.txt"), b"old").unwrap();
        let before = tree(&out);
        let staged = [("one", "new.txt"), ("two", "old.txt")].map(|(name, file)| {
            let staging = make_staging(&out).unwrap();
            std::fs::write(staging.join(file), b"new").unwrap();
            Staged {
                staging,
                out_dir: out.clone(),
                name: name.to_owned(),
                ignores_case: false,
            }
        });
        let mut filler = std::fs::File::create(work.path().join("filler")).unwrap();
        while std::io::Write::write_all(&mut filler, &[1; 4096]).is_ok() {}
        let err = commit(&staged, true, &|| false).unwrap_err();
        assert!(matches!(err, ExtractError::DiskFull(_)), "{err}");
        assert_eq!(tree(&out), before);
    }

    #[test]
    fn errors_read_plainly() {
        assert!(matches!(
            classify(
                "a.rar",
                "ERROR: a.rar\nCannot open encrypted archive. Wrong password?\n"
            ),
            ExtractError::PasswordProtected(_)
        ));
        assert!(matches!(
            classify("a.rar", "ERROR: Data Error : src/big.bin\n"),
            ExtractError::Damaged { .. }
        ));
        assert!(matches!(
            classify("a.zip", "ERROR: errno=28 : No space left on device\n"),
            ExtractError::DiskFull(_)
        ));
        let e = classify("a.zip", "\nERROR:\nsomething odd\n");
        assert_eq!(e.to_string(), "Extracting a.zip failed: something odd");
        let e = classify(
            "a.zip",
            "ERROR: /downloads/a.zip : odd thing in /downloads/x/a.zip\n",
        );
        assert_eq!(
            e.to_string(),
            "Extracting a.zip failed: a.zip : odd thing in a.zip"
        );
        let e = classify(
            "P.rar",
            "ERROR: /tmp/demo-dl/P.rar\nP.rar\nCannot open the file as archive\n",
        );
        assert_eq!(
            e.to_string(),
            "P.rar can't be extracted because it isn't a readable archive. The download may be \
             incomplete or damaged"
        );
    }
}
