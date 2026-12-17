//! The interface every transfer engine offers, so the supervisor doesn't
//! care which one runs.

use crate::error::TransferError;
use crate::lftp::{LftpEngine, RunningTransfer, StopHandle, TransferJob};
use crate::sftp::{SftpEngine, SftpTransfer};
use std::future::Future;

/// Starts downloads.
pub trait Engine: Send + Sync + 'static {
    /// A running download.
    type Running: Transfer;

    /// Checks the job and starts it.
    fn start(
        &self,
        job: &TransferJob,
    ) -> impl Future<Output = Result<Self::Running, TransferError>> + Send;
}

/// A running download.
pub trait Transfer: Send + 'static {
    /// A handle that stops the download from another task.
    fn stop_handle(&self) -> StopHandle;

    /// Waits for the download to end. `Ok` means everything arrived.
    fn wait(self) -> impl Future<Output = Result<(), TransferError>> + Send;
}

impl Engine for LftpEngine {
    type Running = RunningTransfer;

    fn start(
        &self,
        job: &TransferJob,
    ) -> impl Future<Output = Result<RunningTransfer, TransferError>> + Send {
        LftpEngine::start(self, job)
    }
}

impl Transfer for RunningTransfer {
    fn stop_handle(&self) -> StopHandle {
        RunningTransfer::stop_handle(self)
    }

    fn wait(self) -> impl Future<Output = Result<(), TransferError>> + Send {
        RunningTransfer::wait(self)
    }
}

impl Engine for SftpEngine {
    type Running = SftpTransfer;

    fn start(
        &self,
        job: &TransferJob,
    ) -> impl Future<Output = Result<SftpTransfer, TransferError>> + Send {
        SftpEngine::start(self, job)
    }
}

impl Transfer for SftpTransfer {
    fn stop_handle(&self) -> StopHandle {
        SftpTransfer::stop_handle(self)
    }

    fn wait(self) -> impl Future<Output = Result<(), TransferError>> + Send {
        SftpTransfer::wait(self)
    }
}

/// Whichever engine the settings pick.
#[derive(Debug, Clone)]
pub enum AnyEngine {
    /// lftp.
    Lftp(LftpEngine),
    /// The native SFTP engine.
    Native(SftpEngine),
}

/// A download from [`AnyEngine`].
#[derive(Debug)]
pub enum AnyTransfer {
    /// From lftp.
    Lftp(Box<RunningTransfer>),
    /// From the native engine.
    Native(SftpTransfer),
}

impl Engine for AnyEngine {
    type Running = AnyTransfer;

    async fn start(&self, job: &TransferJob) -> Result<AnyTransfer, TransferError> {
        match self {
            AnyEngine::Lftp(e) => e.start(job).await.map(|t| AnyTransfer::Lftp(Box::new(t))),
            AnyEngine::Native(e) => e.start(job).await.map(AnyTransfer::Native),
        }
    }
}

impl Transfer for AnyTransfer {
    fn stop_handle(&self) -> StopHandle {
        match self {
            AnyTransfer::Lftp(t) => t.stop_handle(),
            AnyTransfer::Native(t) => t.stop_handle(),
        }
    }

    async fn wait(self) -> Result<(), TransferError> {
        match self {
            AnyTransfer::Lftp(t) => (*t).wait().await,
            AnyTransfer::Native(t) => t.wait().await,
        }
    }
}
