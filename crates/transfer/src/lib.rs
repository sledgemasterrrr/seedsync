//! Transfer engines.
//!
//! [`lftp`] runs one `lftp` process per download: a fixed script in, an exit
//! code and error lines out. Nothing is screen-scraped, so a change in lftp's
//! progress wording can't break SeedSync. Progress comes from the size of the
//! file on disk ([`progress`]). The optional native SFTP engine arrives in
//! section 8 and will report the same [`TransferError`] classes.

pub mod engine;
pub mod error;
pub mod lftp;
pub mod progress;

pub use engine::{Engine, Transfer};
pub use error::{TransferError, TransferErrorKind};
pub use lftp::{
    LftpAuth, LftpConfig, LftpEngine, RunningTransfer, StopHandle, TransferJob, lftp_version,
};
