//! Scanning the seedbox folder over SSH.
//!
//! SeedSync v0.8.6 uploaded a helper program (`scanfs`) to the seedbox and
//! ran it. That install step could fail, so this scanner runs the standard
//! `find` command instead and builds the same tree. GNU `find` (almost every
//! seedbox) is used with `-printf`, which handles any file name. Where
//! `-printf` is missing (BusyBox), it falls back to `find -exec stat`.

use crate::error::RemoteError;
use crate::ssh::{SshClient, shell_quote};
use seedsync_core::{Backoff, FlatEntry, ScannedFile, build_tree};
use std::time::Duration;
use tracing::{info, warn};

/// lftp writes these next to partial downloads; never show them.
pub const LFTP_STATUS_SUFFIX: &str = ".lftp-pget-status";

/// Exit code our scan script uses when the folder is missing.
const NO_DIR_EXIT: u32 = 3;
/// Exit status for "the file could not be read while hashing it".
const READ_FAILED_EXIT: u32 = 5;

/// Which listing command the seedbox supports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListMode {
    /// GNU `find -printf`, NUL-separated; handles every possible name.
    GnuFind,
    /// `find -exec stat`, newline-separated; names with a newline are
    /// skipped with a warning.
    FindStat,
}

/// The outcome of one scan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteScan {
    /// Top-level files and folders, sorted by name.
    pub files: Vec<ScannedFile>,
    /// Entries that could not be read (permissions, vanished mid-scan).
    pub warnings: Vec<String>,
    /// True when the listing command finished cleanly (exit 0), so a name
    /// missing from `files` really is gone from the seedbox. `false` when
    /// `find` finished but skipped entries it couldn't read: the names it
    /// did list are real, but a missing name proves nothing.
    pub complete: bool,
}

/// How far a listing command got, from its exit status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Finished {
    /// Exit 0: every entry was listed.
    Complete,
    /// Exit 1 with output: `find` walked everything but couldn't read some
    /// entries (permissions, a file removed mid-scan).
    SkippedSome,
    /// Anything else: killed, cut off, timed out or failed outright. The
    /// output may stop part-way, so it isn't used at all.
    Failed,
}

fn finished(exit: Option<u32>, has_output: bool) -> Finished {
    match exit {
        Some(0) => Finished::Complete,
        Some(1) if has_output => Finished::SkippedSome,
        _ => Finished::Failed,
    }
}

/// Scans one folder on the seedbox.
#[derive(Debug)]
pub struct RemoteScanner {
    client: SshClient,
    remote_path: String,
    mode: Option<ListMode>,
    timeout: Duration,
}

impl RemoteScanner {
    /// A scanner for `remote_path`, using `client` for the connection.
    pub fn new(client: SshClient, remote_path: impl Into<String>) -> Self {
        Self {
            client,
            remote_path: remote_path.into(),
            mode: None,
            timeout: Duration::from_secs(600),
        }
    }

    /// Forces a listing mode instead of detecting it (for tests).
    pub fn with_mode(mut self, mode: ListMode) -> Self {
        self.mode = Some(mode);
        self
    }

    /// Limit for one scan command.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// The SSH client, for running other commands on the same connection.
    pub fn client(&mut self) -> &mut SshClient {
        &mut self.client
    }

    /// The listing mode in use, once detected.
    pub fn mode(&self) -> Option<ListMode> {
        self.mode
    }

    /// Scans once. Temporary errors are returned, not retried.
    pub async fn scan(&mut self) -> Result<RemoteScan, RemoteError> {
        let mode = match self.mode {
            Some(m) => m,
            None => {
                let m = self.detect_mode().await?;
                info!(?m, "remote listing mode");
                self.mode = Some(m);
                m
            }
        };
        let command = scan_command(&self.remote_path, mode);
        let out = self.client.exec(&command, self.timeout).await?;
        if out.exit_status == Some(NO_DIR_EXIT) && out.stderr_text().contains("SEEDSYNC_NO_DIR") {
            return Err(RemoteError::RemotePathMissing(self.remote_path.clone()));
        }
        let warnings: Vec<String> = out
            .stderr_text()
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(str::to_owned)
            .collect();
        let complete = match finished(out.exit_status, !out.stdout.is_empty()) {
            Finished::Complete => true,
            Finished::SkippedSome => false,
            Finished::Failed => {
                let stderr = out.stderr_text();
                return Err(RemoteError::CommandFailed {
                    command: "scan".to_owned(),
                    exit: out.exit_status,
                    stderr: if stderr.is_empty() {
                        "the listing stopped before it finished".to_owned()
                    } else {
                        stderr
                    },
                });
            }
        };
        let (entries, mut parse_warnings) = match mode {
            ListMode::GnuFind => parse_gnu_find(&out.stdout),
            ListMode::FindStat => parse_find_stat(&out.stdout),
        };
        parse_warnings.extend(warnings);
        Ok(RemoteScan {
            files: build_tree(entries),
            warnings: parse_warnings,
            complete,
        })
    }

    /// Deletes one top-level file or folder in the scanned folder, like
    /// `rm -rf`. The name must be a single path segment, and the command
    /// changes into the seedbox folder first, so nothing outside it can be
    /// touched even if the name is odd.
    pub async fn delete_entry(&mut self, name: &str) -> Result<(), RemoteError> {
        let refuse = |why: &str| RemoteError::CommandFailed {
            command: "delete".to_owned(),
            exit: None,
            stderr: format!("refused to delete '{name}': {why}"),
        };
        if name.is_empty()
            || name == "."
            || name == ".."
            || name.contains('/')
            || name.contains('\0')
        {
            return Err(refuse("not a single file or folder name"));
        }
        if self.remote_path.trim().is_empty() {
            return Err(refuse("the seedbox folder is not set"));
        }
        let command = format!(
            "cd -- {} || exit {NO_DIR_EXIT}; rm -rf -- {}",
            shell_quote(&self.remote_path),
            shell_quote(name)
        );
        let out = self.client.exec(&command, Duration::from_secs(600)).await?;
        if out.exit_status == Some(NO_DIR_EXIT) {
            return Err(RemoteError::RemotePathMissing(self.remote_path.clone()));
        }
        if !out.success() {
            return Err(RemoteError::CommandFailed {
                command: "delete".to_owned(),
                exit: out.exit_status,
                stderr: out.stderr_text(),
            });
        }
        Ok(())
    }

    /// Deletes the files `files` (paths under the seedbox folder, with `/`)
    /// of the top-level item `name`, and then each folder of it that is left
    /// empty. Anything else in it stays, and so does a folder still holding
    /// something.
    pub async fn delete_files(&mut self, name: &str, files: &[String]) -> Result<(), RemoteError> {
        let refuse = |why: String| RemoteError::CommandFailed {
            command: "delete".to_owned(),
            exit: None,
            stderr: format!("refused to delete in '{name}': {why}"),
        };
        if name.is_empty()
            || name == "."
            || name == ".."
            || name.contains('/')
            || name.contains('\0')
        {
            return Err(refuse("not a single file or folder name".into()));
        }
        if self.remote_path.trim().is_empty() {
            return Err(refuse("the seedbox folder is not set".into()));
        }
        let mut dirs = std::collections::BTreeSet::new();
        for f in files {
            let inside = f == name || f.strip_prefix(name).is_some_and(|r| r.starts_with('/'));
            if !inside
                || f.contains('\0')
                || f.split('/').any(|s| s.is_empty() || s == "." || s == "..")
            {
                return Err(refuse(format!("'{f}' is not a path inside it")));
            }
            let mut at = f.as_str();
            while let Some((parent, _)) = at.rsplit_once('/') {
                dirs.insert(parent.to_owned());
                at = parent;
            }
        }
        let cd = format!(
            "cd -- {} || exit {NO_DIR_EXIT}; ",
            shell_quote(&self.remote_path)
        );
        // A few hundred at a time keeps each command well under any limit.
        for chunk in files.chunks(200) {
            let mut command = cd.clone();
            command.push_str("rm -f --");
            for f in chunk {
                command.push(' ');
                command.push_str(&shell_quote(f));
            }
            self.run_delete(&command).await?;
        }
        if !dirs.is_empty() {
            // Deepest first; one still holding something stays.
            let mut dirs: Vec<String> = dirs.into_iter().collect();
            dirs.sort_by_key(|d| std::cmp::Reverse(d.matches('/').count()));
            for chunk in dirs.chunks(200) {
                let mut command = cd.clone();
                for d in chunk {
                    command.push_str(&format!("rmdir -- {} 2>/dev/null; ", shell_quote(d)));
                }
                command.push_str("true");
                self.run_delete(&command).await?;
            }
        }
        Ok(())
    }

    async fn run_delete(&mut self, command: &str) -> Result<(), RemoteError> {
        let out = self.client.exec(command, Duration::from_secs(600)).await?;
        if out.exit_status == Some(NO_DIR_EXIT) {
            return Err(RemoteError::RemotePathMissing(self.remote_path.clone()));
        }
        if !out.success() {
            return Err(RemoteError::CommandFailed {
                command: "delete".to_owned(),
                exit: out.exit_status,
                stderr: out.stderr_text(),
            });
        }
        Ok(())
    }

    /// The SHA-256 of one file under the scanned folder, worked out on the
    /// seedbox, with the file's size and date read just before and just
    /// after, so a file that changed while it was read can be told apart
    /// from one that differs. `rel` is relative to the folder and may not
    /// leave it.
    ///
    /// The hash comes from the first of `sha256sum`, `shasum -a 256`,
    /// `openssl dgst -sha256`, `python3` and `perl`'s Digest::SHA the
    /// seedbox has; [`RemoteDigest::sha256`] is `None` if it has none.
    pub async fn digest(
        &mut self,
        rel: &str,
        timeout: Duration,
    ) -> Result<RemoteDigest, RemoteError> {
        let refuse = |why: &str| RemoteError::CommandFailed {
            command: "sha256".to_owned(),
            exit: None,
            stderr: format!("refused to check '{rel}': {why}"),
        };
        if rel.is_empty()
            || rel.starts_with('/')
            || rel.contains('\0')
            || rel
                .split('/')
                .any(|s| s.is_empty() || s == "." || s == "..")
        {
            return Err(refuse("not a path inside the seedbox folder"));
        }
        if self.remote_path.trim().is_empty() {
            return Err(refuse("the seedbox folder is not set"));
        }
        let out = self
            .client
            .exec(&digest_command(&self.remote_path, rel), timeout)
            .await?;
        if out.exit_status == Some(NO_DIR_EXIT) {
            return Err(RemoteError::RemotePathMissing(self.remote_path.clone()));
        }
        let bad = |why: String| RemoteError::CommandFailed {
            command: "sha256".to_owned(),
            exit: out.exit_status,
            stderr: why,
        };
        if !out.success() {
            return Err(bad(out.stderr_text()));
        }
        parse_digest(&out.stdout).ok_or_else(|| {
            bad(format!(
                "unexpected output: {}",
                String::from_utf8_lossy(&out.stdout[..out.stdout.len().min(200)])
            ))
        })
    }

    /// Scans, retrying temporary errors with backoff, up to `max_attempts`
    /// tries in total. Errors that retrying can't fix return at once.
    pub async fn scan_with_retry(
        &mut self,
        backoff: Backoff,
        max_attempts: u32,
    ) -> Result<RemoteScan, RemoteError> {
        let mut attempt = 0;
        loop {
            match self.scan().await {
                Ok(scan) => return Ok(scan),
                Err(e) if e.is_temporary() && attempt + 1 < max_attempts => {
                    let wait = backoff.delay(attempt, rand::random::<f64>());
                    warn!(attempt, ?wait, "scan failed, retrying: {e}");
                    tokio::time::sleep(wait).await;
                    attempt += 1;
                }
                Err(e) => return Err(e),
            }
        }
    }

    async fn detect_mode(&mut self) -> Result<ListMode, RemoteError> {
        let out = self
            .client
            .exec(
                "find / -maxdepth 0 -printf SEEDSYNC_GNU 2>/dev/null",
                Duration::from_secs(60),
            )
            .await?;
        Ok(if out.stdout == b"SEEDSYNC_GNU" {
            ListMode::GnuFind
        } else {
            ListMode::FindStat
        })
    }
}

/// The shell command that lists everything under `path`.
pub fn scan_command(path: &str, mode: ListMode) -> String {
    let check = format!(
        "P={}; if [ ! -d \"$P\" ]; then echo SEEDSYNC_NO_DIR >&2; exit {NO_DIR_EXIT}; fi; cd \"$P\" || exit {NO_DIR_EXIT}; ",
        shell_quote(path)
    );
    let skip = format!("-name '*{LFTP_STATUS_SUFFIX}'");
    match mode {
        ListMode::GnuFind => {
            format!("{check}find -L . -mindepth 1 {skip} -prune -o -printf '%Y\\t%s\\t%T@\\t%P\\0'")
        }
        ListMode::FindStat => {
            format!("{check}find -L . -mindepth 1 ! {skip} -exec stat -L -c '%F|%s|%Y|%n' {{}} +")
        }
    }
}

fn parse_time(text: &str) -> Option<i64> {
    let secs: f64 = text.trim().parse().ok()?;
    secs.is_finite().then_some(secs.floor() as i64)
}

/// Parses `%Y\t%s\t%T@\t%P\0` records.
pub fn parse_gnu_find(out: &[u8]) -> (Vec<FlatEntry>, Vec<String>) {
    let mut entries = Vec::new();
    let mut warnings = Vec::new();
    for record in out.split(|&b| b == 0).filter(|r| !r.is_empty()) {
        let text = String::from_utf8_lossy(record);
        let mut parts = text.splitn(4, '\t');
        let (Some(kind), Some(size), Some(time), Some(path)) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            warnings.push(format!("skipped an unreadable scan line: {text:?}"));
            continue;
        };
        let is_dir = match kind {
            "d" => true,
            // Broken links, loops and unreadable entries.
            "N" | "L" | "?" => {
                warnings.push(format!("skipped '{path}' (broken link or loop)"));
                continue;
            }
            _ => false,
        };
        entries.push(FlatEntry {
            path: path.to_owned(),
            is_dir,
            size: size.parse().unwrap_or(0),
            modified: parse_time(time),
        });
    }
    (entries, warnings)
}

/// Parses `%F|%s|%Y|%n` lines from `stat`.
pub fn parse_find_stat(out: &[u8]) -> (Vec<FlatEntry>, Vec<String>) {
    let mut entries = Vec::new();
    let mut warnings = Vec::new();
    let text = String::from_utf8_lossy(out);
    for line in text.lines().filter(|l| !l.is_empty()) {
        let mut parts = line.splitn(4, '|');
        let (Some(kind), Some(size), Some(time), Some(path)) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            warnings.push(format!("skipped an unreadable scan line: {line:?}"));
            continue;
        };
        let Some(path) = path.strip_prefix("./") else {
            warnings.push(format!("skipped an unreadable scan line: {line:?}"));
            continue;
        };
        let Ok(size) = size.parse() else {
            warnings.push(format!("skipped an unreadable scan line: {line:?}"));
            continue;
        };
        entries.push(FlatEntry {
            path: path.to_owned(),
            is_dir: kind == "directory",
            size,
            modified: parse_time(time),
        });
    }
    (entries, warnings)
}

/// The digest at the start of `sha256sum`/`shasum` output ("<64 hex>  -").
/// What the seedbox said about one file: see [`RemoteScanner::digest`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RemoteDigest {
    /// Size and modification time (seconds) before hashing; `None` if the
    /// file wasn't there.
    pub before: Option<(u64, Option<i64>)>,
    /// The same, read again after hashing.
    pub after: Option<(u64, Option<i64>)>,
    /// The file's SHA-256, or `None` if the seedbox has no tool for it (or
    /// the file wasn't there).
    pub sha256: Option<[u8; 32]>,
}

impl RemoteDigest {
    /// True if the file was there and didn't change while it was hashed.
    pub fn steady(&self) -> bool {
        self.before.is_some() && self.before == self.after
    }
}

/// The script behind [`RemoteScanner::digest`]. Reading through a redirect
/// keeps odd names out of the tools' output.
fn digest_command(root: &str, rel: &str) -> String {
    const PYTHON: &str = "import hashlib,sys\nh=hashlib.sha256()\n\
        for b in iter(lambda: sys.stdin.buffer.read(1048576), b\"\"):\n    h.update(b)\n\
        print(h.hexdigest())";
    format!(
        "cd -- {root} || exit {NO_DIR_EXIT}; f={rel}; \
         st() {{ if [ -f \"$f\" ]; then stat -L -c '%s %Y' -- \"$f\" 2>/dev/null \
         || stat -L -f '%z %m' -- \"$f\" 2>/dev/null || echo \"$(wc -c < \"$f\") -\"; \
         else echo missing; fi; }}; \
         a=$(st); \
         if [ ! -f \"$f\" ]; then h=missing; \
         elif command -v sha256sum >/dev/null 2>&1; then h=$(sha256sum < \"$f\") || exit {READ_FAILED_EXIT}; \
         elif command -v shasum >/dev/null 2>&1; then h=$(shasum -a 256 < \"$f\") || exit {READ_FAILED_EXIT}; \
         elif command -v openssl >/dev/null 2>&1; then h=$(openssl dgst -sha256 -r < \"$f\") || exit {READ_FAILED_EXIT}; \
         elif command -v python3 >/dev/null 2>&1; then h=$(python3 -c {python} < \"$f\") || exit {READ_FAILED_EXIT}; \
         elif command -v perl >/dev/null 2>&1 && perl -MDigest::SHA -e 1 2>/dev/null; then \
         h=$(perl -MDigest::SHA -e 'print Digest::SHA->new(256)->addfile(*STDIN)->hexdigest' < \"$f\") || exit {READ_FAILED_EXIT}; \
         else h=none; fi; \
         b=$(st); printf 'before %s\\nafter %s\\nsum %s\\n' \"$a\" \"$b\" \"$h\"",
        root = shell_quote(root),
        rel = shell_quote(rel),
        python = shell_quote(PYTHON),
    )
}

fn parse_digest(out: &[u8]) -> Option<RemoteDigest> {
    let text = std::str::from_utf8(out).ok()?;
    let mut lines = text.lines();
    let mut field = |key: &str| lines.next()?.strip_prefix(key).map(str::trim);
    let stat = |v: &str| -> Option<Option<(u64, Option<i64>)>> {
        if v == "missing" {
            return Some(None);
        }
        let mut parts = v.split_whitespace();
        let size = parts.next()?.parse().ok()?;
        let time = parts.next().and_then(|t| t.parse().ok());
        Some(Some((size, time)))
    };
    let before = stat(field("before ")?)?;
    let after = stat(field("after ")?)?;
    let sum = field("sum ")?;
    let sha256 = match sum {
        "none" | "missing" => None,
        hex => Some(parse_sha256(hex.as_bytes())?),
    };
    Some(RemoteDigest {
        before,
        after,
        sha256,
    })
}

fn parse_sha256(out: &[u8]) -> Option<[u8; 32]> {
    let hex = out.get(..64)?;
    if out.get(64).is_some_and(|c| !c.is_ascii_whitespace()) {
        return None;
    }
    let mut digest = [0u8; 32];
    for (i, pair) in hex.chunks(2).enumerate() {
        let text = std::str::from_utf8(pair).ok()?;
        digest[i] = u8::from_str_radix(text, 16).ok()?;
    }
    Some(digest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn digest_output_is_parsed() {
        let hex = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
        let d = parse_digest(
            format!("before 10 1700000000\nafter 10 1700000000\nsum {hex}  -\n").as_bytes(),
        )
        .unwrap();
        assert_eq!(d.before, Some((10, Some(1_700_000_000))));
        assert!(d.steady());
        assert_eq!(d.sha256.unwrap()[0], 0xe3);
        // openssl -r prints "hash *stdin"; wc's fallback has no date.
        let d = parse_digest(format!("before    10 -\nafter 11 -\nsum {hex} *stdin\n").as_bytes())
            .unwrap();
        assert_eq!(d.before, Some((10, None)));
        assert!(!d.steady());
        let d = parse_digest(b"before 10 5\nafter 10 5\nsum none\n").unwrap();
        assert!(d.sha256.is_none());
        let d = parse_digest(b"before missing\nafter missing\nsum missing\n").unwrap();
        assert!(d.before.is_none() && !d.steady());
        assert!(parse_digest(b"").is_none());
        assert!(parse_digest(b"before x\nafter 1 1\nsum none\n").is_none());
        assert!(parse_digest(b"before 1 1\nafter 1 1\nsum nothex\n").is_none());
    }

    /// Runs the real digest script with only some tools on the PATH, so
    /// each fallback is tried the way a bare seedbox would run it.
    #[cfg(unix)]
    #[test]
    fn digest_script_works_with_each_hash_tool() {
        use std::os::unix::fs::symlink;
        use std::path::Path;
        use std::process::Command;
        const ABC: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        let which = |tool: &str| -> Option<std::path::PathBuf> {
            std::env::var_os("PATH").and_then(|paths| {
                std::env::split_paths(&paths)
                    .map(|d| d.join(tool))
                    .find(|p| p.is_file())
            })
        };
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("it's a dir")).unwrap();
        std::fs::write(root.path().join("it's a dir/-n x.bin"), b"abc").unwrap();
        let run = |tools: &[&str], rel: &str| -> Option<RemoteDigest> {
            let bin = tempfile::tempdir().unwrap();
            for tool in tools {
                let Some(path) = which(tool) else {
                    eprintln!("skipping {tools:?}: no {tool} here");
                    return None;
                };
                symlink(path, bin.path().join(tool)).unwrap();
            }
            let out = Command::new(which("sh").unwrap())
                .arg("-c")
                .arg(digest_command(root.path().to_str().unwrap(), rel))
                .env_clear()
                .env("PATH", bin.path())
                .output()
                .unwrap();
            assert!(out.status.success(), "{tools:?}: {out:?}");
            Some(parse_digest(&out.stdout).unwrap_or_else(|| panic!("{tools:?}: {out:?}")))
        };
        let file = "it's a dir/-n x.bin";
        for tool in [
            &["sha256sum"][..],
            &["shasum"],
            &["openssl"],
            &["python3"],
            &["perl"],
        ] {
            let tools: Vec<&str> = ["stat"].iter().chain(tool).copied().collect();
            // A bare perl may lack Digest::SHA; then the script rightly
            // finds no tool.
            let has_digest_sha = || {
                which("perl").is_some_and(|perl| {
                    Command::new(perl)
                        .args(["-MDigest::SHA", "-e", "1"])
                        .output()
                        .is_ok_and(|o| o.status.success())
                })
            };
            if tool == ["perl"] && !has_digest_sha() {
                eprintln!("skipping perl: no Digest::SHA here");
                continue;
            }
            let Some(d) = run(&tools, file) else { continue };
            assert_eq!(d.sha256, parse_sha256(ABC.as_bytes()), "{tool:?}");
            assert!(d.steady(), "{tool:?}");
            assert_eq!(d.before.unwrap().0, 3);
            assert!(d.before.unwrap().1.is_some(), "stat gives the date");
        }
        // No hash tool, and no stat either: the size still comes from wc.
        if let Some(d) = run(&["wc"], file) {
            assert_eq!(d.sha256, None);
            assert_eq!(d.before, Some((3, None)));
            assert!(d.steady());
        }
        if let Some(d) = run(&["stat", "sha256sum"], "it's a dir/gone") {
            assert_eq!((d.before, d.after, d.sha256), (None, None, None));
        }
        let missing_root = root.path().join("nope");
        let out = Command::new(which("sh").unwrap())
            .arg("-c")
            .arg(digest_command(missing_root.to_str().unwrap(), file))
            .env_clear()
            .env("PATH", Path::new("/nonexistent"))
            .output()
            .unwrap();
        assert_eq!(
            out.status.code().and_then(|c| u32::try_from(c).ok()),
            Some(NO_DIR_EXIT)
        );
    }

    #[test]
    fn sha256_output_is_parsed() {
        let empty = b"e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855  -\n";
        let d = parse_sha256(empty).unwrap();
        assert_eq!(d[0], 0xe3);
        assert_eq!(d[31], 0x55);
        assert!(parse_sha256(b"").is_none());
        assert!(parse_sha256(b"sha256sum: not found").is_none());
        assert!(parse_sha256(&empty[..63]).is_none());
        let mut long = empty.to_vec();
        long.insert(64, b'0');
        assert!(parse_sha256(&long).is_none());
    }

    #[test]
    fn gnu_records_with_odd_names() {
        let out = b"d\t4096\t1700000000.5\tShow S01\0\
f\t10\t1700000001.0\tShow S01/ep\tone.mkv\0\
f\t20\t1700000002\tweird\nname.txt\0\
N\t0\t0\tbroken\0\
garbage\0";
        let (entries, warnings) = parse_gnu_find(out);
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].path, "Show S01");
        assert!(entries[0].is_dir);
        assert_eq!(entries[0].modified, Some(1_700_000_000));
        assert_eq!(entries[1].path, "Show S01/ep\tone.mkv");
        assert_eq!(entries[2].path, "weird\nname.txt");
        assert_eq!(warnings.len(), 2);
        let tree = build_tree(entries);
        assert_eq!(tree[0].size, 10);
    }

    #[test]
    fn invalid_utf8_names_are_replaced_like_legacy() {
        let (entries, _) = parse_gnu_find(b"f\t1\t0\tbad\xffname\0");
        assert_eq!(entries[0].path, "bad\u{fffd}name");
    }

    #[test]
    fn stat_lines() {
        let out = b"directory|4096|1700000000|./dir\nregular file|5|1700000001|./dir/a|b.txt\nregular empty file|0|1|./e\nnonsense\n";
        let (entries, warnings) = parse_find_stat(out);
        assert_eq!(entries.len(), 3);
        assert!(entries[0].is_dir);
        assert_eq!(entries[1].path, "dir/a|b.txt");
        assert_eq!(entries[1].size, 5);
        assert_eq!(warnings.len(), 1);
    }

    /// Review finding 5: a listing that was cut off (no exit status, a
    /// signal, a failure) must never count as complete, even with output.
    #[test]
    fn only_a_clean_exit_is_a_complete_listing() {
        assert_eq!(finished(Some(0), true), Finished::Complete);
        assert_eq!(finished(Some(0), false), Finished::Complete);
        assert_eq!(finished(Some(1), true), Finished::SkippedSome);
        assert_eq!(finished(Some(1), false), Finished::Failed);
        assert_eq!(finished(None, true), Finished::Failed);
        assert_eq!(finished(None, false), Finished::Failed);
        assert_eq!(finished(Some(2), true), Finished::Failed);
        assert_eq!(finished(Some(137), true), Finished::Failed);
        assert_eq!(finished(Some(NO_DIR_EXIT), true), Finished::Failed);
    }

    #[test]
    fn command_quotes_path_and_skips_status_files() {
        let cmd = scan_command("/home/me/it's here", ListMode::GnuFind);
        assert!(cmd.starts_with(r"P='/home/me/it'\''s here';"), "{cmd}");
        assert!(cmd.contains("-name '*.lftp-pget-status' -prune"));
        let cmd = scan_command("/x", ListMode::FindStat);
        assert!(cmd.contains("! -name '*.lftp-pget-status' -exec stat"));
    }
}

#[cfg(test)]
mod prop_tests {
    use super::*;
    use proptest::prelude::*;

    /// A name `find` could print: anything but `/` and NUL.
    const PART: &str = "[^/\u{0}]{1,12}";

    proptest! {
        #[test]
        fn any_output_is_safe(out in prop::collection::vec(any::<u8>(), 0..400)) {
            let _ = parse_gnu_find(&out);
            let _ = parse_find_stat(&out);
        }

        /// What GNU find prints is read back exactly, odd names included
        /// (tabs, line breaks, `|`, non-ASCII).
        #[test]
        fn gnu_find_round_trips(rows in prop::collection::vec(
            (prop::collection::vec(PART, 1..4), any::<bool>(), any::<u64>(), 0i64..4_000_000_000),
            0..20,
        )) {
            let mut out = Vec::new();
            for (parts, is_dir, size, time) in &rows {
                let kind = if *is_dir { 'd' } else { 'f' };
                out.extend(format!("{kind}\t{size}\t{time}.25\t{}\0", parts.join("/")).bytes());
            }
            let (entries, warnings) = parse_gnu_find(&out);
            prop_assert!(warnings.is_empty());
            prop_assert_eq!(entries.len(), rows.len());
            for (e, (parts, is_dir, size, time)) in entries.iter().zip(&rows) {
                prop_assert_eq!(&e.path, &parts.join("/"));
                prop_assert_eq!(e.is_dir, *is_dir);
                prop_assert_eq!(e.size, *size);
                prop_assert_eq!(e.modified, Some(*time));
            }
        }

        /// Same for the `stat` fallback, for names without line breaks
        /// (that format is line-based).
        #[test]
        fn find_stat_round_trips(rows in prop::collection::vec(
            (prop::collection::vec("[^/\u{0}\n\r]{1,12}", 1..4), any::<bool>(), any::<u64>(), 0i64..4_000_000_000),
            0..20,
        )) {
            let mut out = String::new();
            for (parts, is_dir, size, time) in &rows {
                let kind = if *is_dir { "directory" } else { "regular file" };
                out.push_str(&format!("{kind}|{size}|{time}|./{}\n", parts.join("/")));
            }
            let (entries, warnings) = parse_find_stat(out.as_bytes());
            prop_assert!(warnings.is_empty());
            prop_assert_eq!(entries.len(), rows.len());
            for (e, (parts, is_dir, size, time)) in entries.iter().zip(&rows) {
                prop_assert_eq!(&e.path, &parts.join("/"));
                prop_assert_eq!(e.is_dir, *is_dir);
                prop_assert_eq!(e.size, *size);
                prop_assert_eq!(e.modified, Some(*time));
            }
        }
    }
}
