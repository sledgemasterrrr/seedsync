//! The supervisor owns all state and drives every worker: remote and local
//! scans, the download queue, auto-queue with re-download protection,
//! retries, the stall watchdog and crash recovery.
//!
//! The web API talks to it through a [`SupervisorHandle`] and shows the
//! [`Snapshot`] it publishes after every change, so the UI always knows what
//! is happening. Every [`Problem`] carries plain fix steps and
//! [`FixAction`] buttons.

pub mod backend;
mod fetch;
mod naming;
pub mod problem;
pub mod snapshot;
mod supervisor;
mod verify;

pub use backend::{
    Backend, BackendFactory, LftpBackend, Listing, PinnedHostKey, ProgressFn, RemoteLister,
    SevenZipUnpacker, Unpacker,
};
pub use problem::{FixAction, Problem, ProblemId, setting_name};
pub use snapshot::{
    Activity, ExtractView, Notice, PreviouslyDownloaded, QueueView, RemoteState, Snapshot,
};
pub use supervisor::{
    HOST_KEY, HOST_PUBLIC_KEY, SupervisorConfig, SupervisorHandle, WEB_PASSWORD_HASH,
    WEB_PASSWORD_TEMPORARY, spawn,
};
