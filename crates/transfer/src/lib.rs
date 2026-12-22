//! Transfer engines.
//!
//! [`lftp`] runs one `lftp` process per download: a fixed script in, an exit
//! code and error lines out. Nothing is screen-scraped, so a change in lftp's
//! progress wording can't break SeedSync. Progress comes from the size of the
//! file on disk ([`progress`]). [`sftp`] is SeedSync's own segmented SFTP
//! downloader; it reports the same [`TransferError`] classes and uses lftp's
//! partial-file format, so either engine can finish the other's download.

pub mod engine;
pub mod error;
pub mod lftp;
pub mod partial;
pub mod progress;
pub mod sftp;

pub use engine::{AnyEngine, AnyTransfer, Engine, Transfer};
pub use error::{TransferError, TransferErrorKind};
pub use lftp::{
    LftpAuth, LftpConfig, LftpEngine, RunningTransfer, StopHandle, TransferJob, lftp_version,
};
pub use sftp::{SftpConfig, SftpEngine, SftpTransfer};
