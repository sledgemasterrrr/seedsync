//! Everything that talks to the seedbox over SSH, plus the local folder scan.
//!
//! - [`ssh`]: one SSH connection with password or key login, keepalives,
//!   host key pinning, and automatic reconnect on the next call.
//! - [`remote_scan`]: lists the seedbox folder with `find` and builds the
//!   file tree, retrying temporary errors with backoff.
//! - [`local_scan`]: lists the local download folder.
//! - [`error`]: errors sorted into the reliability model's classes.

pub mod error;
pub mod local_scan;
pub mod remote_scan;
pub mod ssh;

pub use error::{ErrorClass, RemoteError};
pub use local_scan::{LocalScan, LocalScanner};
pub use remote_scan::{ListMode, RemoteDigest, RemoteScan, RemoteScanner};
pub use ssh::{
    Auth, DEFAULT_WINDOW, ExecOutput, SftpStream, SshClient, SshTarget, public_key_fingerprint,
};
