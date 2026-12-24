//! Why a transfer failed, sorted into the reliability model's classes.

use std::fmt;

/// What kind of failure this was, which decides the automatic response.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransferErrorKind {
    /// Network trouble or the seedbox went away. Retry with backoff; lftp
    /// resumes from what is already on disk.
    Temporary,
    /// The seedbox refused the login. Don't retry; tell the user.
    Auth,
    /// The seedbox's host key changed. Don't retry; tell the user.
    HostKeyChanged,
    /// The file is gone from the seedbox.
    RemoteMissing,
    /// The seedbox refused to let SeedSync read the file (permissions).
    /// Often temporary (a torrent client still owns it), so it is retried
    /// and stays queued.
    RemotePermission,
    /// The local disk is full. Pause downloads until there is room.
    DiskFull,
    /// The local folder can't be written. Tell the user.
    LocalPermission,
    /// The local disk reported an error while writing. Ends the download
    /// with the error; the queue tries again later, from the last progress
    /// known to be safe.
    LocalDisk,
    /// The transfer was stopped on purpose.
    Stopped,
    /// lftp could not be started (not installed, wrong path).
    EngineMissing,
    /// Something of the same name is already in the download folder and
    /// isn't SeedSync's, so the engine won't write over it. The download
    /// goes beside it instead.
    LocalExists,
    /// The finished download doesn't match the seedbox's file. Fetched
    /// again a few times, then reported.
    Mismatch,
    /// The seedbox's copy changed while it was downloaded or checked, so
    /// what came down is out of date. Fetched again a few times, then
    /// reported.
    RemoteChanged,
}

impl TransferErrorKind {
    /// True if trying again later may succeed without the user doing
    /// anything.
    pub fn is_retryable(self) -> bool {
        matches!(
            self,
            TransferErrorKind::Temporary
                | TransferErrorKind::DiskFull
                | TransferErrorKind::LocalDisk
                | TransferErrorKind::RemotePermission
                | TransferErrorKind::LocalExists
                | TransferErrorKind::Mismatch
                | TransferErrorKind::RemoteChanged
        )
    }
}

/// A failed transfer, with the lines lftp printed about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransferError {
    /// The class of failure.
    pub kind: TransferErrorKind,
    /// A message for the user.
    pub message: String,
}

impl TransferError {
    /// An error of `kind` with a message for the user.
    pub fn new(kind: TransferErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }
}

impl fmt::Display for TransferError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for TransferError {}

/// Sorts lftp's error output into a class. The patterns are lftp's and
/// OpenSSH's own messages, checked against lftp 4.9 in the integration
/// tests.
pub fn classify_lftp_error(stderr: &str) -> TransferErrorKind {
    let has = |s: &str| stderr.contains(s);
    if has("Login incorrect") || has("Login failed") || has("Permission denied (publickey") {
        TransferErrorKind::Auth
    } else if has("REMOTE HOST IDENTIFICATION HAS CHANGED") || has("Host key verification failed") {
        TransferErrorKind::HostKeyChanged
    } else if has("No space left on device") || has("Disk quota exceeded") || has("seek failed") {
        TransferErrorKind::DiskFull
    } else if has("Access failed: Permission denied") {
        TransferErrorKind::RemotePermission
    } else if has("Access failed") {
        // lftp prefixes remote-side errors with "Access failed".
        TransferErrorKind::RemoteMissing
    } else if has("Permission denied") || has("Read-only file system") {
        TransferErrorKind::LocalPermission
    } else {
        TransferErrorKind::Temporary
    }
}

/// True if a single line of lftp output means the local disk is full. lftp
/// keeps retrying forever in that case, so the engine stops it at once.
pub(crate) fn is_disk_full_line(line: &str) -> bool {
    line.contains("No space left on device")
        || line.contains("Disk quota exceeded")
        || line.contains("seek failed")
}

#[cfg(test)]
mod tests {
    use super::*;
    use TransferErrorKind as K;

    #[test]
    fn classifies_real_lftp_messages() {
        let cases = [
            ("pget: /x: Login failed: Login incorrect", K::Auth),
            ("Permission denied (publickey,password).", K::Auth),
            (
                "pget: Access failed: Permission denied (/data/locked.bin)",
                K::RemotePermission,
            ),
            (
                "pget: Access failed: No such file (/config/data/nope.bin)",
                K::RemoteMissing,
            ),
            (
                "mirror: Access failed: Permission denied (/root)",
                K::RemotePermission,
            ),
            ("pget-chunk: /config/data/big.bin: seek failed", K::DiskFull),
            (
                "get: /x: Write failed: No space left on device",
                K::DiskFull,
            ),
            (
                "pget: /config/data/d/a: /tmp/lt/out/a: Permission denied",
                K::LocalPermission,
            ),
            (
                "@@@ WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED! @@@",
                K::HostKeyChanged,
            ),
            ("Host key verification failed.", K::HostKeyChanged),
            (
                "pget: /x: Fatal error: max-retries exceeded (connect to host 127.0.0.1 port 2299: Connection refused)",
                K::Temporary,
            ),
            ("", K::Temporary),
        ];
        for (text, want) in cases {
            assert_eq!(classify_lftp_error(text), want, "{text}");
        }
    }

    #[test]
    fn retryable_kinds() {
        assert!(K::Temporary.is_retryable());
        assert!(K::DiskFull.is_retryable());
        assert!(K::LocalDisk.is_retryable());
        for k in [
            K::Auth,
            K::HostKeyChanged,
            K::RemoteMissing,
            K::LocalPermission,
            K::Stopped,
            K::EngineMissing,
        ] {
            assert!(!k.is_retryable(), "{k:?}");
        }
    }
}
