//! Errors from talking to the seedbox, sorted into the classes the
//! reliability model acts on.

use std::time::Duration;

/// How the app should react to an error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorClass {
    /// Network trouble, timeouts, a server restart. Retry with backoff.
    Temporary,
    /// Wrong user name, password or key. Retrying won't help; tell the user.
    Auth,
    /// The seedbox's host key changed since we first connected. Could be a
    /// reinstall or an attack; stop and tell the user.
    HostKeyChanged,
    /// Something in the settings is wrong (bad path, unreadable key file,
    /// not an SSH server). Stop and tell the user.
    Config,
}

/// An error from the SSH layer or a remote command.
#[derive(Debug, thiserror::Error)]
pub enum RemoteError {
    /// Could not open a TCP connection.
    #[error("can't reach {host}:{port}: {source}")]
    Connect {
        host: String,
        port: u16,
        source: std::io::Error,
    },
    /// Connecting took too long.
    #[error("connecting to {host}:{port} timed out after {after:?}")]
    ConnectTimeout {
        host: String,
        port: u16,
        after: Duration,
    },
    /// The SSH session failed after connecting.
    #[error("SSH connection problem: {0}")]
    Ssh(#[source] russh::Error),
    /// The server is not an SSH server we can talk to.
    #[error("{host}:{port} did not respond like a compatible SSH server: {source}")]
    Protocol {
        host: String,
        port: u16,
        source: russh::Error,
    },
    /// The seedbox refused the login.
    #[error(
        "the seedbox refused the login for '{user}' ({method}); check the user name and {method}"
    )]
    AuthFailed { user: String, method: &'static str },
    /// The seedbox's key is not the one we saw before.
    #[error(
        "the seedbox's identity changed (expected {expected}, got {actual}). If you reinstalled \
         or moved the seedbox, reset the saved host key in settings"
    )]
    HostKeyChanged { expected: String, actual: String },
    /// No usable SSH key was found.
    #[error("no usable SSH key found ({0})")]
    NoKey(String),
    /// A remote command ran longer than allowed.
    #[error("the seedbox did not finish '{command}' within {after:?}")]
    CommandTimeout { command: String, after: Duration },
    /// A remote command printed more than we are willing to hold.
    #[error("output of '{command}' is larger than {limit} bytes")]
    OutputTooLarge { command: String, limit: usize },
    /// The remote folder to scan does not exist or is not a folder.
    #[error("the folder '{0}' does not exist on the seedbox")]
    RemotePathMissing(String),
    /// A remote command failed.
    #[error("'{command}' failed on the seedbox (exit {exit:?}): {stderr}")]
    CommandFailed {
        command: String,
        exit: Option<u32>,
        stderr: String,
    },
    /// The local folder to scan does not exist or is not a folder.
    #[error("the local folder '{0}' does not exist")]
    LocalPathMissing(String),
    /// Reading the local folder failed.
    #[error("can't read local folder '{path}': {source}")]
    LocalIo {
        path: String,
        source: std::io::Error,
    },
}

impl RemoteError {
    /// How the app should react to this error.
    pub fn class(&self) -> ErrorClass {
        match self {
            RemoteError::Connect { .. }
            | RemoteError::ConnectTimeout { .. }
            | RemoteError::Ssh(_)
            | RemoteError::CommandTimeout { .. }
            | RemoteError::CommandFailed { .. }
            | RemoteError::LocalIo { .. } => ErrorClass::Temporary,
            RemoteError::AuthFailed { .. } => ErrorClass::Auth,
            RemoteError::HostKeyChanged { .. } => ErrorClass::HostKeyChanged,
            RemoteError::Protocol { .. }
            | RemoteError::NoKey(_)
            | RemoteError::OutputTooLarge { .. }
            | RemoteError::RemotePathMissing(_)
            | RemoteError::LocalPathMissing(_) => ErrorClass::Config,
        }
    }

    /// True if retrying might succeed.
    pub fn is_temporary(&self) -> bool {
        self.class() == ErrorClass::Temporary
    }
}
