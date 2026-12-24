//! What the supervisor drives: a seedbox lister and a transfer engine, built
//! from settings. Tests swap in fakes.

use seedsync_core::TransferEngine;
use seedsync_core::{ScannedFile, Settings};
use seedsync_extract::{ExtractError, Extractor};
use seedsync_remote::{RemoteDigest, RemoteError, RemoteScanner, SshClient, SshTarget};
use seedsync_transfer::{AnyEngine, Engine, LftpConfig, LftpEngine, SftpConfig, SftpEngine};
use std::future::Future;
use std::path::PathBuf;
use tokio::sync::watch;

/// One listing of the seedbox folder.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Listing {
    /// Top-level files and folders, sorted by name.
    pub files: Vec<ScannedFile>,
    /// True only when the listing finished cleanly, so a name missing from
    /// `files` is really gone. A partial listing (some entries unreadable)
    /// never removes anything.
    pub complete: bool,
}

/// Lists the seedbox folder.
pub trait RemoteLister: Send + 'static {
    /// One scan of the top-level entries.
    fn scan(&mut self) -> impl Future<Output = Result<Listing, RemoteError>> + Send;

    /// The host key fingerprint seen on the last connection, to pin it.
    fn host_key(&mut self) -> Option<String>;

    /// The same key as an OpenSSH public key line, for lftp's ssh.
    fn host_public_key(&mut self) -> Option<String> {
        None
    }

    /// Drops the connection so the next scan reconnects.
    fn disconnect(&mut self) -> impl Future<Output = ()> + Send;

    /// Deletes one top-level file or folder in the seedbox folder.
    fn delete(&mut self, name: &str) -> impl Future<Output = Result<(), RemoteError>> + Send;

    /// Deletes the files `files` (paths under the seedbox folder, with
    /// `/`) of the top-level item `name`, then its folders left empty.
    fn delete_files(
        &mut self,
        name: &str,
        files: &[String],
    ) -> impl Future<Output = Result<(), RemoteError>> + Send;

    /// The SHA-256 of a file under the seedbox folder (`rel` uses `/`),
    /// worked out on the seedbox, with its size and date before and after.
    fn digest(
        &mut self,
        rel: &str,
        timeout: std::time::Duration,
    ) -> impl Future<Output = Result<RemoteDigest, RemoteError>> + Send;
}

impl RemoteLister for RemoteScanner {
    async fn scan(&mut self) -> Result<Listing, RemoteError> {
        let scan = RemoteScanner::scan(self).await?;
        for w in &scan.warnings {
            tracing::warn!(warning = %w, "remote scan");
        }
        Ok(Listing {
            files: scan.files,
            complete: scan.complete,
        })
    }

    fn host_key(&mut self) -> Option<String> {
        self.client().host_key_fingerprint()
    }

    fn host_public_key(&mut self) -> Option<String> {
        self.client().host_public_key()
    }

    async fn disconnect(&mut self) {
        self.client().close().await;
    }

    async fn delete(&mut self, name: &str) -> Result<(), RemoteError> {
        self.delete_entry(name).await
    }

    async fn delete_files(&mut self, name: &str, files: &[String]) -> Result<(), RemoteError> {
        RemoteScanner::delete_files(self, name, files).await
    }

    async fn digest(
        &mut self,
        rel: &str,
        timeout: std::time::Duration,
    ) -> Result<RemoteDigest, RemoteError> {
        RemoteScanner::digest(self, rel, timeout).await
    }
}

/// Progress callback for an extraction: overall percentage.
pub type ProgressFn = Box<dyn FnMut(u8) + Send>;

/// Unpacks downloaded archives. Tests swap in a fake.
pub trait Unpacker: Send + Sync + 'static {
    /// Extracts the archives of top-level `name` in `local_root` under
    /// `out_base`, until done or `stop` turns true. Existing different
    /// files are only replaced when `overwrite` is on.
    fn unpack(
        &self,
        local_root: PathBuf,
        name: String,
        out_base: PathBuf,
        overwrite: bool,
        progress: ProgressFn,
        stop: watch::Receiver<bool>,
    ) -> impl Future<Output = Result<(), ExtractError>> + Send;
}

/// Extraction with 7-Zip and tar, found on `PATH` each time so installing
/// them later works without a restart.
#[derive(Debug, Clone, Default)]
pub struct SevenZipUnpacker;

impl Unpacker for SevenZipUnpacker {
    async fn unpack(
        &self,
        local_root: PathBuf,
        name: String,
        out_base: PathBuf,
        overwrite: bool,
        progress: ProgressFn,
        mut stop: watch::Receiver<bool>,
    ) -> Result<(), ExtractError> {
        let jobs = tokio::task::spawn_blocking(move || {
            seedsync_extract::plan(&local_root, &name, &out_base)
        })
        .await
        .map_err(|e| ExtractError::Failed {
            name: String::new(),
            detail: e.to_string(),
        })??;
        Extractor::detect()
            .overwrite(overwrite)
            .extract_all(&jobs, progress, &mut stop)
            .await
    }
}

/// A lister and an engine for one set of connection settings.
#[derive(Debug)]
pub struct Backend<E, R> {
    /// Starts downloads.
    pub engine: E,
    /// Scans the seedbox.
    pub lister: R,
}

/// The seedbox identity saved by earlier scans.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PinnedHostKey {
    /// `SHA256:...` fingerprint, checked by the scan and the native engine.
    pub fingerprint: Option<String>,
    /// The full public key, written into lftp's `known_hosts`.
    pub public_key: Option<String>,
}

impl PinnedHostKey {
    /// The saved public key, but only if it really is the pinned key: its
    /// own fingerprint must equal the pinned fingerprint. Anything else
    /// (no pin, a key from another server, a damaged value) gives `None`, so
    /// lftp's ssh is never told to trust a key the scan didn't check.
    pub fn verified_public_key(&self) -> Option<String> {
        let pinned = self.fingerprint.as_deref()?;
        let key = self.public_key.as_deref()?;
        (seedsync_remote::public_key_fingerprint(key).as_deref() == Some(pinned))
            .then(|| key.trim().to_owned())
    }
}

/// Builds a backend from settings and the pinned host key (if one was saved).
pub trait BackendFactory: Send + 'static {
    /// The engine type.
    type Engine: Engine;
    /// The lister type.
    type Lister: RemoteLister;
    /// The extractor.
    type Unpacker: Unpacker;

    /// Builds a backend.
    fn build(
        &self,
        settings: &Settings,
        pinned: &PinnedHostKey,
    ) -> Backend<Self::Engine, Self::Lister>;

    /// Forgets the seedbox's recorded host key, so the next connection
    /// records the new one.
    fn forget_host_key(&self) -> std::io::Result<()>;

    /// The extractor to use.
    fn unpacker(&self) -> Self::Unpacker;
}

/// The real backend: SSH scanning, and lftp or native SFTP downloads.
#[derive(Debug, Clone)]
pub struct LftpBackend {
    /// SeedSync's own known_hosts file for lftp's ssh.
    pub known_hosts: PathBuf,
}

impl BackendFactory for LftpBackend {
    type Engine = AnyEngine;
    type Lister = RemoteScanner;
    type Unpacker = SevenZipUnpacker;

    fn build(
        &self,
        settings: &Settings,
        pinned: &PinnedHostKey,
    ) -> Backend<AnyEngine, RemoteScanner> {
        let mut target = SshTarget::from_settings(settings);
        target.pinned_host_key = pinned.fingerprint.clone();
        let engine = match settings.lftp.transfer_engine {
            TransferEngine::Lftp => {
                let mut config = LftpConfig::from_settings(settings, self.known_hosts.clone());
                // Only a key whose fingerprint is the pinned one is handed on.
                config.host_key = pinned.verified_public_key();
                AnyEngine::Lftp(LftpEngine::new(config))
            }
            // Same login and the same pinned host key as the seedbox scan.
            TransferEngine::Native => {
                AnyEngine::Native(SftpEngine::new(SftpConfig::new(target.clone())))
            }
        };
        let lister = RemoteScanner::new(SshClient::new(target), settings.lftp.remote_path.clone());
        Backend { engine, lister }
    }

    fn forget_host_key(&self) -> std::io::Result<()> {
        match std::fs::remove_file(&self.known_hosts) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }

    fn unpacker(&self) -> SevenZipUnpacker {
        SevenZipUnpacker
    }
}
