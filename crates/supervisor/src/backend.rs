//! What the supervisor drives: a seedbox lister and a transfer engine, built
//! from settings. Tests swap in fakes.

use seedsync_core::{ScannedFile, Settings};
use seedsync_remote::{RemoteError, RemoteScanner, SshClient, SshTarget};
use seedsync_transfer::{Engine, LftpConfig, LftpEngine};
use std::future::Future;
use std::path::PathBuf;

/// Lists the seedbox folder.
pub trait RemoteLister: Send + 'static {
    /// One scan of the top-level entries.
    fn scan(&mut self) -> impl Future<Output = Result<Vec<ScannedFile>, RemoteError>> + Send;

    /// The host key fingerprint seen on the last connection, to pin it.
    fn host_key(&mut self) -> Option<String>;

    /// Drops the connection so the next scan reconnects.
    fn disconnect(&mut self) -> impl Future<Output = ()> + Send;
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

    /// Builds a backend.
    fn build(
        &self,
        settings: &Settings,
        pinned_host_key: Option<String>,
    ) -> Backend<Self::Engine, Self::Lister>;

    /// Forgets the seedbox's recorded host key, so the next connection
    /// records the new one.
    fn forget_host_key(&self) -> std::io::Result<()>;
}

/// The real backend: SSH scanning and lftp downloads.
#[derive(Debug, Clone)]
pub struct LftpBackend {
    /// SeedSync's own known_hosts file for lftp's ssh.
    pub known_hosts: PathBuf,
}

impl BackendFactory for LftpBackend {
    type Engine = LftpEngine;
    type Lister = RemoteScanner;

    fn build(
        &self,
        settings: &Settings,
        pinned_host_key: Option<String>,
    ) -> Backend<LftpEngine, RemoteScanner> {
        let mut target = SshTarget::from_settings(settings);
        target.pinned_host_key = pinned_host_key;
        let lister = RemoteScanner::new(SshClient::new(target), settings.lftp.remote_path.clone());
        let engine = LftpEngine::new(LftpConfig::from_settings(
            settings,
            self.known_hosts.clone(),
        ));
        Backend { engine, lister }
    }

    fn forget_host_key(&self) -> std::io::Result<()> {
        match std::fs::remove_file(&self.known_hosts) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }
}
