//! Checks a finished download against the seedbox before it counts as
//! done.
//!
//! An engine saying "finished" is not proof: lftp 4.9.x reported success
//! for files it had resumed past gaps of zeros (see
//! `seedsync_transfer::partial`). So every file of a finished download is
//! hashed here and on the seedbox (SHA-256, both sides at once), and only a
//! match counts.
//!
//! The check itself never deletes or changes anything: it only reports.
//! The seedbox's size and date are read just before and just after it
//! hashes, so a file that changed on the seedbox (a new version, or one
//! still being written) is told apart from a download that went wrong.

use crate::backend::RemoteLister;
use seedsync_core::{CheckedCopy, ScannedFile};
use seedsync_remote::{ErrorClass, RemoteError};
use seedsync_transfer::{TransferError, TransferErrorKind, TransferJob};
use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::PathBuf;
use std::time::Duration;
use tracing::{info, warn};

/// What the check found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Checked {
    /// Every file matches the seedbox; `copy` is what the seedbox had.
    Same {
        copy: CheckedCopy,
        files: usize,
        /// Each local file that was compared, with its SHA-256.
        sums: Vec<(PathBuf, [u8; 32])>,
    },
    /// The sizes match but the contents could not be compared; the reason
    /// is shown to the user.
    Unchecked(String),
    /// These local files differ from the seedbox's, which didn't change.
    Differs(Vec<PathBuf>),
    /// The seedbox's copy changed since the download started (or while it
    /// was checked): not a broken download, just an old one.
    Changed(String),
}

/// One file to compare.
struct Item {
    /// Path under the seedbox folder, with `/`.
    remote: String,
    local: PathBuf,
    /// The size the download was started for.
    size: Option<u64>,
}

fn items(job: &TransferJob) -> Vec<Item> {
    let local_root = job.local_dir.join(&job.name);
    if !job.is_dir {
        return vec![Item {
            remote: job.name.clone(),
            local: local_root,
            size: job.expected_size,
        }];
    }
    job.files
        .iter()
        .filter_map(|(rel, size)| {
            let parts: Option<Vec<&str>> =
                rel.components().map(|c| c.as_os_str().to_str()).collect();
            let parts = parts?;
            Some(Item {
                remote: format!("{}/{}", job.name, parts.join("/")),
                local: local_root.join(rel),
                size: Some(*size),
            })
        })
        .collect()
}

fn temporary(message: String) -> TransferError {
    TransferError::new(TransferErrorKind::Temporary, message)
}

fn from_remote(e: &RemoteError) -> TransferError {
    let kind = match e.class() {
        ErrorClass::Auth => TransferErrorKind::Auth,
        ErrorClass::HostKeyChanged => TransferErrorKind::HostKeyChanged,
        _ => TransferErrorKind::Temporary,
    };
    TransferError::new(kind, format!("checking against the seedbox failed: {e}"))
}

/// SHA-256 of a local file, read in 1 MiB blocks off the async threads.
pub(crate) async fn local_sha256(path: PathBuf) -> std::io::Result<[u8; 32]> {
    tokio::task::spawn_blocking(move || {
        let mut file = std::fs::File::open(&path)?;
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; 1 << 20];
        loop {
            let n = file.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
        Ok(hasher.finalize().into())
    })
    .await
    .map_err(std::io::Error::other)?
}

/// Long enough for a slow seedbox disk to read the whole file.
fn remote_timeout(size: u64) -> Duration {
    Duration::from_secs(120 + size / (10 << 20))
}

/// Compares every file of a finished download with the seedbox. Changes
/// nothing on either side.
///
/// `Err` means the check itself could not be done (a file is missing here,
/// the seedbox didn't answer); it is tried again later.
pub(crate) async fn verify<L: RemoteLister>(
    lister: &mut L,
    job: &TransferJob,
) -> Result<Checked, TransferError> {
    let result = compare(lister, job).await;
    lister.disconnect().await;
    let checked = result?;
    match &checked {
        Checked::Same { files, .. } => {
            info!(name = %job.name, files, "download matches the seedbox");
        }
        Checked::Unchecked(why) => warn!(name = %job.name, %why, "download not checked"),
        Checked::Differs(bad) => {
            warn!(name = %job.name, files = bad.len(), "download differs from the seedbox");
        }
        Checked::Changed(why) => info!(name = %job.name, %why, "seedbox copy changed"),
    }
    Ok(checked)
}

async fn compare<L: RemoteLister>(
    lister: &mut L,
    job: &TransferJob,
) -> Result<Checked, TransferError> {
    let items = items(job);
    if items.is_empty() {
        return Ok(Checked::Unchecked(
            "the seedbox listed no files in it".into(),
        ));
    }
    let mut differs = Vec::new();
    let mut changed: Option<String> = None;
    let mut no_tool = false;
    let mut sums = Vec::new();
    let mut total = 0u64;
    let mut modified = None;
    for item in &items {
        let len = match std::fs::symlink_metadata(&item.local) {
            Ok(m) if m.is_file() => m.len(),
            // Missing (or not a plain file) after the download: the engine
            // didn't bring it, so it is a difference, counted toward the
            // retry cap, never an endless retry. A link inside a folder on
            // the seedbox ends up here: the scan follows it, the engines
            // don't.
            _ => {
                warn!(file = %item.remote, "not downloaded");
                differs.push(item.local.clone());
                continue;
            }
        };
        let (local, digest) = tokio::join!(
            local_sha256(item.local.clone()),
            lister.digest(&item.remote, remote_timeout(len))
        );
        let digest = digest.map_err(|e| from_remote(&e))?;
        let Some((size, time)) = digest.after.filter(|_| digest.steady()) else {
            changed.get_or_insert_with(|| match digest.after {
                None => format!("'{}' is no longer on the seedbox", item.remote),
                Some(_) => format!(
                    "'{}' changed on the seedbox while it was checked",
                    item.remote
                ),
            });
            continue;
        };
        if item.size.is_some_and(|s| s != size) {
            changed.get_or_insert_with(|| {
                format!(
                    "'{}' changed on the seedbox since the download started",
                    item.remote
                )
            });
            continue;
        }
        total = total.saturating_add(size);
        if !job.is_dir {
            modified = time;
        }
        if len != size {
            warn!(file = %item.remote, len, size, "finished file has the wrong size");
            differs.push(item.local.clone());
            continue;
        }
        let Some(remote) = digest.sha256 else {
            no_tool = true;
            continue;
        };
        let local = local.map_err(|e| temporary(format!("can't read '{}': {e}", item.remote)))?;
        if local == remote {
            sums.push((item.local.clone(), local));
        } else {
            warn!(file = %item.remote, "finished file differs from the seedbox");
            differs.push(item.local.clone());
        }
    }
    // The whole result decides, so nothing is acted on half-way through.
    Ok(if let Some(why) = changed {
        Checked::Changed(why)
    } else if !differs.is_empty() {
        Checked::Differs(differs)
    } else if no_tool {
        Checked::Unchecked(
            "the seedbox has no tool to compute SHA-256 (sha256sum, shasum, openssl, python3 or perl)"
                .into(),
        )
    } else {
        Checked::Same {
            // The caller adds what both copies are (`with_trees`).
            copy: CheckedCopy {
                size: total,
                modified,
                remote_tree: 0,
                local_tree: 0,
            },
            files: items.len(),
            sums,
        }
    })
}

/// `copy` with the fingerprints of the seedbox's copy (`remote`, as the scan
/// listed it) and the local copy (`local`, scanned after the check), so the
/// record stops counting once either changes. Without `remote` it never
/// counts.
pub(crate) fn with_trees(
    mut copy: CheckedCopy,
    remote: Option<&ScannedFile>,
    local: Option<&ScannedFile>,
) -> CheckedCopy {
    if let Some(r) = remote {
        copy.remote_tree = seedsync_core::model::remote_fingerprint(r);
        copy.local_tree = seedsync_core::model::local_fingerprint(r, local);
    } else {
        copy.remote_tree = 0;
        copy.local_tree = 0;
    }
    copy
}
