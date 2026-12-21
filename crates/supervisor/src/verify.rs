//! Checks a finished download against the seedbox before it counts as
//! done.
//!
//! An engine saying "finished" is not proof: lftp 4.9.x reported success
//! for files it had resumed past gaps of zeros (see
//! `seedsync_transfer::partial`). So every file of a finished download is
//! hashed here and on the seedbox (SHA-256, both sides at once), and only
//! a match counts. A file that differs is deleted, with its resume record,
//! so the retry fetches it again from scratch.

use crate::backend::RemoteLister;
use seedsync_remote::{ErrorClass, RemoteError};
use seedsync_transfer::partial::status_path;
use seedsync_transfer::{TransferError, TransferErrorKind, TransferJob};
use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tracing::{info, warn};

/// How a finished download was checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Checked {
    /// Every file matches the seedbox.
    Same { files: usize },
    /// It could not be checked; the reason is shown to the user.
    Unchecked(String),
}

/// One file to compare.
struct Item {
    /// Path under the seedbox folder, with `/`.
    remote: String,
    local: PathBuf,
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
    TransferError {
        kind: TransferErrorKind::Temporary,
        message,
    }
}

fn from_remote(e: &RemoteError) -> TransferError {
    let kind = match e.class() {
        ErrorClass::Auth => TransferErrorKind::Auth,
        ErrorClass::HostKeyChanged => TransferErrorKind::HostKeyChanged,
        _ => TransferErrorKind::Temporary,
    };
    TransferError {
        kind,
        message: format!("checking against the seedbox failed: {e}"),
    }
}

/// SHA-256 of a local file, read in 1 MiB blocks off the async threads.
async fn local_sha256(path: PathBuf) -> std::io::Result<[u8; 32]> {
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

/// Drops a bad file and its resume record, so the retry starts it afresh.
fn discard(path: &Path) {
    for p in [path.to_path_buf(), status_path(path)] {
        if let Err(e) = std::fs::remove_file(&p)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            warn!(path = %p.display(), error = %e, "can't remove a file that differs from the seedbox");
        }
    }
}

/// Compares every file of a finished download with the seedbox.
///
/// `Err` means the download must not count as done: a file differs (it
/// was deleted, so the retry fetches it again), is missing, or the check
/// itself failed and is retried.
pub(crate) async fn verify<L: RemoteLister>(
    lister: &mut L,
    job: &TransferJob,
) -> Result<Checked, TransferError> {
    let items = items(job);
    if items.is_empty() {
        return Ok(Checked::Unchecked(
            "the seedbox listed no files in it".into(),
        ));
    }
    let mut bad = Vec::new();
    for item in &items {
        let len = match std::fs::metadata(&item.local) {
            Ok(m) => m.len(),
            Err(e) => {
                return Err(temporary(format!(
                    "'{}' is missing after the download ({e})",
                    item.remote
                )));
            }
        };
        if item.size.is_some_and(|s| s != len) {
            warn!(file = %item.remote, len, expected = ?item.size, "finished file has the wrong size");
            discard(&item.local);
            bad.push(item.remote.clone());
            continue;
        }
        let (local, remote) = tokio::join!(
            local_sha256(item.local.clone()),
            lister.sha256(&item.remote, remote_timeout(len))
        );
        let local = local.map_err(|e| temporary(format!("can't read '{}': {e}", item.remote)))?;
        let Some(remote) = remote.map_err(|e| from_remote(&e))? else {
            return Ok(Checked::Unchecked(
                "the seedbox has neither sha256sum nor shasum".into(),
            ));
        };
        if local != remote {
            warn!(file = %item.remote, "finished file differs from the seedbox, fetching it again");
            discard(&item.local);
            bad.push(item.remote.clone());
        }
    }
    lister.disconnect().await;
    if bad.is_empty() {
        info!(name = %job.name, files = items.len(), "download matches the seedbox");
        return Ok(Checked::Same { files: items.len() });
    }
    let first = &bad[0];
    let message = if bad.len() == 1 {
        format!("'{first}' did not match the seedbox and will be downloaded again")
    } else {
        format!(
            "{} files (first '{first}') did not match the seedbox and will be downloaded again",
            bad.len()
        )
    };
    Err(temporary(message))
}
