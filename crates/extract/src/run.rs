//! Running 7-Zip or tar, with progress, stop and plain-English errors.

use crate::plan::Job;
use std::path::{Path, PathBuf};
use std::process::Stdio;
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
#[derive(Debug, Clone)]
pub struct Extractor {
    seven_zip: Option<PathBuf>,
    tar: Option<PathBuf>,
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
        }
    }

    /// Uses these programs (tests, or a custom install).
    pub fn with_programs(seven_zip: Option<PathBuf>, tar: Option<PathBuf>) -> Self {
        Self { seven_zip, tar }
    }

    /// The 7-Zip program in use, if any.
    pub fn seven_zip(&self) -> Option<&Path> {
        self.seven_zip.as_deref()
    }

    /// Unpacks every job in order. `progress` gets the overall percentage
    /// (by archive size). Stops early, leaving what was written, when
    /// `stop` turns true.
    pub async fn extract_all(
        &self,
        jobs: &[Job],
        mut progress: impl FnMut(u8) + Send,
        stop: &mut watch::Receiver<bool>,
    ) -> Result<(), ExtractError> {
        let total: u64 = jobs.iter().map(|j| j.size.max(1)).sum::<u64>().max(1);
        let mut done: u64 = 0;
        for job in jobs {
            let weight = job.size.max(1);
            let base = done;
            self.extract_one(
                job,
                |p| {
                    let overall = (base + weight * u64::from(p) / 100) * 100 / total;
                    progress(u8::try_from(overall.min(100)).unwrap_or(100));
                },
                stop,
            )
            .await?;
            done += weight;
            progress(u8::try_from(done * 100 / total).unwrap_or(100));
        }
        Ok(())
    }

    /// Unpacks one archive.
    pub async fn extract_one(
        &self,
        job: &Job,
        mut progress: impl FnMut(u8) + Send,
        stop: &mut watch::Receiver<bool>,
    ) -> Result<(), ExtractError> {
        if *stop.borrow() {
            return Err(ExtractError::Stopped);
        }
        let name = job
            .archive
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        tokio::fs::create_dir_all(&job.out_dir)
            .await
            .map_err(|e| classify_io(&name, &job.out_dir, &e))?;

        let mut cmd = if job.is_compressed_tar() {
            let tar = self.tar.as_ref().ok_or(ExtractError::ToolMissing("tar"))?;
            let mut c = Command::new(tar);
            // GNU tar strips leading '/' and refuses '..' members by default;
            // --no-same-owner keeps files owned by the user SeedSync runs as.
            c.arg("-x")
                .arg("--no-same-owner")
                .arg("-f")
                .arg(&job.archive)
                .arg("-C")
                .arg(&job.out_dir);
            c
        } else {
            let seven = self
                .seven_zip
                .as_ref()
                .ok_or(ExtractError::ToolMissing("7-Zip"))?;
            let mut c = Command::new(seven);
            // x: keep folders; -y: yes to all; -aoa: overwrite (re-extracting
            // is safe); -p-: never prompt for a password; -bsp1: percentages
            // on stdout; -bso0: no file list; -bse2: errors on stderr.
            let mut out = std::ffi::OsString::from("-o");
            out.push(&job.out_dir);
            c.args(["x", "-y", "-aoa", "-p-", "-bsp1", "-bso0", "-bse2"])
                .arg(out)
                .arg("--")
                .arg(&job.archive);
            c
        };
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = cmd.spawn().map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => ExtractError::ToolMissing("7-Zip"),
            _ => ExtractError::Failed {
                name: name.clone(),
                detail: e.to_string(),
            },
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
        let mut pending = Vec::new();
        let mut last = None;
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
                        Ok(n) => {
                            pending.extend_from_slice(&chunk[..n]);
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
                        }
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
        let stderr_text =
            String::from_utf8_lossy(&err_reader.await.unwrap_or_default()).into_owned();
        let status = status.map_err(|e| ExtractError::Failed {
            name: name.clone(),
            detail: e.to_string(),
        })?;
        // 7-Zip: 0 = ok, 1 = warnings only (files still extracted).
        let ok = status.success() || (!job.is_compressed_tar() && status.code() == Some(1));
        if ok {
            progress(100);
            return Ok(());
        }
        Err(classify(&name, &stderr_text))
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
