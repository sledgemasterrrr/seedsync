//! What the supervisor drives: a seedbox lister and a transfer engine, built
//! from settings. Tests swap in fakes.

use seedsync_core::TransferEngine;
use seedsync_core::{ScannedFile, Settings};
use seedsync_extract::{ExtractError, Extractor};
use seedsync_remote::{RemoteError, RemoteScanner, SshClient, SshTarget};
use seedsync_transfer::{AnyEngine, Engine, LftpConfig, LftpEngine, SftpConfig, SftpEngine};
use std::future::Future;
use std::path::PathBuf;
use tokio::sync::watch;

/// Lists the seedbox folder.
pub trait RemoteLister: Send + 'static {
    /// One scan of the top-level entries.
    fn scan(&mut self) -> impl Future<Output = Result<Vec<ScannedFile>, RemoteError>> + Send;

    /// The host key fingerprint seen on the last connection, to pin it.
    fn host_key(&mut self) -> Option<String>;

    /// Drops the connection so the next scan reconnects.
    fn disconnect(&mut self) -> impl Future<Output = ()> + Send;

    /// Deletes one top-level file or folder in the seedbox folder.
    fn delete(&mut self, name: &str) -> impl Future<Output = Result<(), RemoteError>> + Send;
}

impl RemoteLister for RemoteScanner {
    async fn scan(&mut self) -> Result<Vec<ScannedFile>, RemoteError> {
        let scan = RemoteScanner::scan(self).await?;
        for w in &scan.warnings {
            tracing::warn!(warning = %w, "remote scan");
        }
        Ok(scan.files)
    }

    fn host_key(&mut self) -> Option<String> {
        self.client().host_key_fingerprint()
    }

    async fn disconnect(&mut self) {
        self.client().close().await;
    }

    async fn delete(&mut self, name: &str) -> Result<(), RemoteError> {
        self.delete_entry(name).await
    }
}

/// Progress callback for an extraction: overall percentage.
pub type ProgressFn = Box<dyn FnMut(u8) + Send>;

/// Unpacks downloaded archives. Tests swap in a fake.
pub trait Unpacker: Send + Sync + 'static {
    /// Extracts the archives of top-level `name` in `local_root` under
    /// `out_base`, until done or `stop` turns true.
    fn unpack(
        &self,
        local_root: PathBuf,
        name: String,
        out_base: PathBuf,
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
        pinned_host_key: Option<String>,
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
        pinned_host_key: Option<String>,
    ) -> Backend<AnyEngine, RemoteScanner> {
        let mut target = SshTarget::from_settings(settings);
        target.pinned_host_key = pinned_host_key;
        let engine = match settings.lftp.transfer_engine {
            TransferEngine::Lftp => AnyEngine::Lftp(LftpEngine::new(LftpConfig::from_settings(
                settings,
                self.known_hosts.clone(),
            ))),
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
