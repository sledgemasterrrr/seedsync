//! The interface every transfer engine offers, so the supervisor doesn't
//! care which one runs (lftp now, native SFTP in section 8).

use crate::error::TransferError;
use crate::lftp::{LftpEngine, RunningTransfer, StopHandle, TransferJob};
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
