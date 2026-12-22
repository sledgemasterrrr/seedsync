//! One SSH connection to the seedbox that reconnects on demand.
//!
//! [`SshClient::exec`] runs a command and returns its output. If the
//! connection is gone (seedbox rebooted, link dropped, keepalive missed), the
//! next call opens a new one. Callers decide whether to retry, using
//! [`crate::RemoteError::is_temporary`].

use crate::error::RemoteError;
use russh::client::{self, Handle};
use russh::keys::{HashAlg, PrivateKeyWithHashAlg, PublicKeyOrCertificate, load_secret_key};
use russh::{ChannelMsg, Disconnect};
use seedsync_core::{Secret, Settings};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tracing::{debug, info, warn};

/// The SSH channel window russh and OpenSSH use by default (2 MiB).
pub const DEFAULT_WINDOW: u32 = 2 * 1024 * 1024;

/// A byte stream to an SFTP server running on the seedbox.
pub type SftpStream = russh::ChannelStream<client::Msg>;

/// How to log in.
#[derive(Debug, Clone)]
pub enum Auth {
    /// Password, tried as `password` then as `keyboard-interactive`, the way
    /// the OpenSSH client does.
    Password(Secret),
    /// Private key files, tried in order. Keys with a passphrase are skipped.
    Keys(Vec<PathBuf>),
}

impl Auth {
    fn method(&self) -> &'static str {
        match self {
            Auth::Password(_) => "password",
            Auth::Keys(_) => "SSH key",
        }
    }

    /// The key files OpenSSH tries by default, in `$HOME/.ssh`.
    pub fn default_keys() -> Vec<PathBuf> {
        let Some(home) = std::env::var_os("HOME") else {
            return Vec::new();
        };
        let dir = PathBuf::from(home).join(".ssh");
        ["id_ed25519", "id_ecdsa", "id_rsa"]
            .iter()
            .map(|f| dir.join(f))
            .collect()
    }
}

/// Where and how to connect.
#[derive(Debug, Clone)]
pub struct SshTarget {
    /// Host name or IP.
    pub host: String,
    /// Port.
    pub port: u16,
    /// User name.
    pub user: String,
    /// Login method.
    pub auth: Auth,
    /// The host key fingerprint seen on first connect (`SHA256:...`). When
    /// set, a different key is refused.
    pub pinned_host_key: Option<String>,
    /// Limit for TCP connect plus SSH handshake and login.
    pub connect_timeout: Duration,
    /// How often to send a keepalive when idle.
    pub keepalive_interval: Duration,
    /// Missed keepalives before the connection is treated as dead.
    pub keepalive_max: usize,
    /// Largest command output kept in memory.
    pub max_output: usize,
    /// How much data the seedbox may send ahead before waiting for us (the
    /// SSH channel window). Bigger keeps a fast, far-away link busy; the
    /// native SFTP engine raises it.
    pub window_size: u32,
}

impl SshTarget {
    /// A target with sensible timeouts.
    pub fn new(host: impl Into<String>, port: u16, user: impl Into<String>, auth: Auth) -> Self {
        Self {
            host: host.into(),
            port,
            user: user.into(),
            auth,
            pinned_host_key: None,
            connect_timeout: Duration::from_secs(20),
            keepalive_interval: Duration::from_secs(15),
            keepalive_max: 3,
            max_output: 256 * 1024 * 1024,
            window_size: DEFAULT_WINDOW,
        }
    }

    /// Builds a target from settings.
    pub fn from_settings(settings: &Settings) -> Self {
        let l = &settings.lftp;
        let auth = if l.use_ssh_key {
            Auth::Keys(Auth::default_keys())
        } else {
            Auth::Password(l.remote_password.clone())
        };
        Self::new(
            l.remote_address.clone(),
            l.remote_port.get(),
            l.remote_username.clone(),
            auth,
        )
    }
}

/// The result of a remote command.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExecOutput {
    /// Exit status, if the server sent one.
    pub exit_status: Option<u32>,
    /// Standard output.
    pub stdout: Vec<u8>,
    /// Standard error.
    pub stderr: Vec<u8>,
}

impl ExecOutput {
    /// True if the command exited with status 0.
    pub fn success(&self) -> bool {
        self.exit_status == Some(0)
    }

    /// Standard error as text, trimmed.
    pub fn stderr_text(&self) -> String {
        String::from_utf8_lossy(&self.stderr).trim().to_owned()
    }
}

#[derive(Debug, Default)]
struct HostKeyState {
    seen: Option<String>,
    /// The same key as an OpenSSH public key line (`ssh-ed25519 AAAA...`).
    seen_openssh: Option<String>,
    mismatch: bool,
}

#[derive(Debug)]
struct Handler {
    pinned: Option<String>,
    state: Arc<Mutex<HostKeyState>>,
}

impl client::Handler for Handler {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        key: &PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        let (fingerprint, openssh) = match key {
            PublicKeyOrCertificate::PublicKey { key, .. } => (
                key.fingerprint(HashAlg::Sha256),
                key.to_openssh().ok().map(|k| k.trim().to_owned()),
            ),
            PublicKeyOrCertificate::Certificate(cert) => {
                (cert.public_key().fingerprint(HashAlg::Sha256), None)
            }
        };
        let fingerprint = fingerprint.to_string();
        let ok = self.pinned.as_ref().is_none_or(|p| *p == fingerprint);
        if let Ok(mut state) = self.state.lock() {
            state.mismatch = !ok;
            state.seen = Some(fingerprint);
            state.seen_openssh = openssh;
        }
        Ok(ok)
    }
}

/// The `SHA256:...` fingerprint of an OpenSSH public key line
/// (`ssh-ed25519 AAAA...`), or `None` if it does not parse. Used to check
/// that a saved public key really is the pinned one before trusting it.
pub fn public_key_fingerprint(openssh: &str) -> Option<String> {
    russh::keys::PublicKey::from_openssh(openssh.trim())
        .ok()
        .map(|k| k.fingerprint(HashAlg::Sha256).to_string())
}

/// An SSH connection that is opened when first needed and reopened after it
/// breaks.
pub struct SshClient {
    target: SshTarget,
    handle: Option<Handle<Handler>>,
    host_key: Arc<Mutex<HostKeyState>>,
    connects: u64,
}

impl std::fmt::Debug for SshClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SshClient")
            .field("target", &self.target)
            .field("connected", &self.is_connected())
            .field("connects", &self.connects)
            .finish()
    }
}

impl SshClient {
    /// A client for this target. Nothing is opened until the first command.
    pub fn new(target: SshTarget) -> Self {
        Self {
            target,
            handle: None,
            host_key: Arc::default(),
            connects: 0,
        }
    }

    /// The target.
    pub fn target(&self) -> &SshTarget {
        &self.target
    }

    /// The host key fingerprint seen on the last connect. Save it and set
    /// [`SshTarget::pinned_host_key`] to refuse a changed key later.
    pub fn host_key_fingerprint(&self) -> Option<String> {
        self.host_key.lock().ok().and_then(|s| s.seen.clone())
    }

    /// The seedbox's public key from the last connect, as an OpenSSH line
    /// (`ssh-ed25519 AAAA...`). lftp's ssh is given exactly this key, so it
    /// checks the same identity as the scan.
    pub fn host_public_key(&self) -> Option<String> {
        self.host_key
            .lock()
            .ok()
            .and_then(|s| s.seen_openssh.clone())
    }

    /// How many times a connection has been opened (for tests and stats).
    pub fn connect_count(&self) -> u64 {
        self.connects
    }

    /// True if a connection is open right now.
    pub fn is_connected(&self) -> bool {
        self.handle.as_ref().is_some_and(|h| !h.is_closed())
    }

    /// Runs a shell command and collects its output, connecting first if
    /// needed. A broken connection is dropped so the next call reconnects.
    pub async fn exec(
        &mut self,
        command: &str,
        timeout: Duration,
    ) -> Result<ExecOutput, RemoteError> {
        if !self.is_connected() {
            self.connect().await?;
        }
        let Some(handle) = self.handle.as_ref() else {
            return Err(RemoteError::Ssh(russh::Error::Disconnect));
        };
        let max_output = self.target.max_output;
        let run = run_command(handle, command, max_output);
        let result = match tokio::time::timeout(timeout, run).await {
            Ok(r) => r,
            Err(_) => Err(RemoteError::CommandTimeout {
                command: short(command),
                after: timeout,
            }),
        };
        if let Err(e) = &result
            && e.is_temporary()
        {
            // The link may be half dead; start clean next time.
            self.drop_connection().await;
        }
        result
    }

    /// Opens an SFTP session on this connection, connecting first if needed.
    /// Each call opens a new channel; several can share one connection.
    pub async fn open_sftp(&mut self) -> Result<SftpStream, RemoteError> {
        if !self.is_connected() {
            self.connect().await?;
        }
        let Some(handle) = self.handle.as_ref() else {
            return Err(RemoteError::Ssh(russh::Error::Disconnect));
        };
        let after = self.target.connect_timeout;
        let result = match tokio::time::timeout(after, open_subsystem(handle, "sftp")).await {
            Ok(r) => r,
            Err(_) => Err(RemoteError::CommandTimeout {
                command: "sftp".into(),
                after,
            }),
        };
        if let Err(e) = &result
            && e.is_temporary()
        {
            self.drop_connection().await;
        }
        result
    }

    /// Closes the connection, if any.
    pub async fn close(&mut self) {
        if let Some(h) = self.handle.take() {
            let _ = h.disconnect(Disconnect::ByApplication, "", "en").await;
        }
    }

    async fn drop_connection(&mut self) {
        if let Some(h) = self.handle.take() {
            // Don't wait long on a link that is already broken.
            let _ = tokio::time::timeout(
                Duration::from_secs(2),
                h.disconnect(Disconnect::ByApplication, "", "en"),
            )
            .await;
        }
    }

    async fn connect(&mut self) -> Result<(), RemoteError> {
        self.drop_connection().await;
        let t = &self.target;
        let after = t.connect_timeout;
        let (host, port) = (t.host.clone(), t.port);
        let fut = connect_and_login(t, self.host_key.clone());
        let handle = match tokio::time::timeout(after, fut).await {
            Ok(r) => r?,
            Err(_) => return Err(RemoteError::ConnectTimeout { host, port, after }),
        };
        self.connects += 1;
        info!(host = %self.target.host, port = self.target.port, "connected to seedbox");
        self.handle = Some(handle);
        Ok(())
    }
}

/// The SSH client settings. Only encrypted, authenticated algorithms are
/// offered: the `none` cipher and `none` MAC are filtered out even if a
/// future russh were to list them by default.
fn client_config(t: &SshTarget) -> client::Config {
    let mut preferred = russh::Preferred::default();
    preferred.cipher = preferred
        .cipher
        .iter()
        .copied()
        .filter(|c| *c != russh::cipher::NONE)
        .collect::<Vec<_>>()
        .into();
    preferred.mac = preferred
        .mac
        .iter()
        .copied()
        .filter(|m| *m != russh::mac::NONE)
        .collect::<Vec<_>>()
        .into();
    client::Config {
        keepalive_interval: Some(t.keepalive_interval),
        keepalive_max: t.keepalive_max,
        nodelay: true,
        window_size: t.window_size,
        preferred,
        ..client::Config::default()
    }
}

async fn connect_and_login(
    t: &SshTarget,
    host_key: Arc<Mutex<HostKeyState>>,
) -> Result<Handle<Handler>, RemoteError> {
    let config = Arc::new(client_config(t));
    let stream = tokio::net::TcpStream::connect((t.host.as_str(), t.port))
        .await
        .map_err(|source| RemoteError::Connect {
            host: t.host.clone(),
            port: t.port,
            source,
        })?;
    let _ = stream.set_nodelay(true);
    let handler = Handler {
        pinned: t.pinned_host_key.clone(),
        state: host_key.clone(),
    };
    let mut handle = match client::connect_stream(config, stream, handler).await {
        Ok(h) => h,
        Err(e) => {
            let state = host_key.lock().map(|s| (s.mismatch, s.seen.clone()));
            if let Ok((true, Some(actual))) = state {
                return Err(RemoteError::HostKeyChanged {
                    expected: t.pinned_host_key.clone().unwrap_or_default(),
                    actual,
                });
            }
            return Err(classify_handshake(t, e));
        }
    };

    let ok = match &t.auth {
        Auth::Password(pw) => login_password(&mut handle, &t.user, pw).await?,
        Auth::Keys(paths) => login_keys(&mut handle, &t.user, paths).await?,
    };
    if !ok {
        return Err(RemoteError::AuthFailed {
            user: t.user.clone(),
            method: t.auth.method(),
        });
    }
    Ok(handle)
}

fn classify_handshake(t: &SshTarget, e: russh::Error) -> RemoteError {
    match e {
        russh::Error::Version
        | russh::Error::NoCommonAlgo { .. }
        | russh::Error::UnknownAlgo
        | russh::Error::KexInit => RemoteError::Protocol {
            host: t.host.clone(),
            port: t.port,
            source: e,
        },
        other => RemoteError::Ssh(other),
    }
}

async fn login_password(
    handle: &mut Handle<Handler>,
    user: &str,
    password: &Secret,
) -> Result<bool, RemoteError> {
    let res = handle
        .authenticate_password(user, password.expose())
        .await
        .map_err(RemoteError::Ssh)?;
    if res.success() {
        return Ok(true);
    }
    // Many servers only offer passwords through keyboard-interactive.
    debug!("password auth refused, trying keyboard-interactive");
    use russh::client::KeyboardInteractiveAuthResponse as R;
    let mut resp = handle
        .authenticate_keyboard_interactive_start(user, None)
        .await
        .map_err(RemoteError::Ssh)?;
    // Answer at most a few rounds of prompts with the password.
    for _ in 0..4 {
        match resp {
            R::Success => return Ok(true),
            R::Failure { .. } => return Ok(false),
            R::InfoRequest { prompts, .. } => {
                let answers = prompts
                    .iter()
                    .map(|_| password.expose().to_owned())
                    .collect();
                resp = handle
                    .authenticate_keyboard_interactive_respond(answers)
                    .await
                    .map_err(RemoteError::Ssh)?;
            }
        }
    }
    Ok(false)
}

async fn login_keys(
    handle: &mut Handle<Handler>,
    user: &str,
    paths: &[PathBuf],
) -> Result<bool, RemoteError> {
    let mut loaded = 0;
    let mut problems = Vec::new();
    for path in paths {
        if !path.exists() {
            continue;
        }
        let key = match load_secret_key(path, None) {
            Ok(k) => k,
            Err(e) => {
                warn!(path = %path.display(), "skipping SSH key: {e}");
                problems.push(format!("{}: {e}", path.display()));
                continue;
            }
        };
        loaded += 1;
        let hash = handle
            .best_supported_rsa_hash()
            .await
            .map_err(RemoteError::Ssh)?
            .flatten();
        let res = handle
            .authenticate_publickey(user, PrivateKeyWithHashAlg::new(Arc::new(key), hash))
            .await
            .map_err(RemoteError::Ssh)?;
        if res.success() {
            return Ok(true);
        }
    }
    if loaded == 0 {
        let tried: Vec<String> = paths.iter().map(|p| p.display().to_string()).collect();
        let detail = if problems.is_empty() {
            format!("looked for {}", tried.join(", "))
        } else {
            problems.join("; ")
        };
        return Err(RemoteError::NoKey(detail));
    }
    Ok(false)
}

async fn open_subsystem(handle: &Handle<Handler>, name: &str) -> Result<SftpStream, RemoteError> {
    let mut channel = handle
        .channel_open_session()
        .await
        .map_err(RemoteError::Ssh)?;
    channel
        .request_subsystem(true, name)
        .await
        .map_err(RemoteError::Ssh)?;
    // Wait for the server's answer, so "no SFTP on this server" is a clear
    // error instead of a hang later.
    loop {
        match channel.wait().await {
            Some(ChannelMsg::Success) => return Ok(channel.into_stream()),
            Some(ChannelMsg::Failure) => {
                return Err(RemoteError::CommandFailed {
                    command: name.to_owned(),
                    exit: None,
                    stderr: format!("the seedbox refused to start {name}"),
                });
            }
            Some(_) => {}
            None => return Err(RemoteError::Ssh(russh::Error::Disconnect)),
        }
    }
}

async fn run_command(
    handle: &Handle<Handler>,
    command: &str,
    max_output: usize,
) -> Result<ExecOutput, RemoteError> {
    let mut channel = handle
        .channel_open_session()
        .await
        .map_err(RemoteError::Ssh)?;
    channel
        .exec(true, command)
        .await
        .map_err(RemoteError::Ssh)?;
    let mut out = ExecOutput::default();
    let mut closed_cleanly = false;
    while let Some(msg) = channel.wait().await {
        match msg {
            ChannelMsg::Data { data } => out.stdout.extend_from_slice(&data),
            ChannelMsg::ExtendedData { data, ext: 1 } => out.stderr.extend_from_slice(&data),
            ChannelMsg::ExitStatus { exit_status } => out.exit_status = Some(exit_status),
            ChannelMsg::Eof | ChannelMsg::Close => closed_cleanly = true,
            _ => {}
        }
        if out.stdout.len() + out.stderr.len() > max_output {
            let _ = channel.close().await;
            return Err(RemoteError::OutputTooLarge {
                command: short(command),
                limit: max_output,
            });
        }
    }
    if out.exit_status.is_none() && !closed_cleanly {
        // The channel ended without an exit status: the connection broke.
        return Err(RemoteError::Ssh(russh::Error::Disconnect));
    }
    Ok(out)
}

/// The start of a command, for error messages.
fn short(command: &str) -> String {
    const MAX: usize = 80;
    if command.chars().count() <= MAX {
        command.to_owned()
    } else {
        let cut: String = command.chars().take(MAX).collect();
        format!("{cut}...")
    }
}

/// Quotes a value for a POSIX shell.
pub fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', r"'\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The encryption guard: the client never offers an unencrypted or
    /// unauthenticated algorithm.
    #[test]
    fn only_encrypted_algorithms_are_offered() {
        let t = SshTarget::new(
            "h",
            22,
            "u",
            Auth::Password(seedsync_core::Secret::new("p")),
        );
        let c = client_config(&t);
        assert!(!c.preferred.cipher.is_empty());
        assert!(!c.preferred.cipher.contains(&russh::cipher::NONE));
        assert!(!c.preferred.mac.contains(&russh::mac::NONE));
        assert!(
            c.preferred.cipher.iter().all(|n| n.as_ref() != "none"),
            "{:?}",
            c.preferred.cipher
        );
    }

    /// Matches `ssh-keygen -lf key.pub -E sha256` for the same key.
    #[test]
    fn fingerprint_of_a_public_key_line() {
        let line =
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIPe7a8CXyCuRiHah+8O0+sEkfW7YscvvreugN9RMwkYy";
        assert_eq!(
            public_key_fingerprint(line).as_deref(),
            Some("SHA256:CUQjfaMYilS+QcHyMCHx8TkCIP1kRUIldVH1He7fpdM")
        );
        assert_eq!(
            public_key_fingerprint(&format!("  {line} comment\n")).as_deref(),
            Some("SHA256:CUQjfaMYilS+QcHyMCHx8TkCIP1kRUIldVH1He7fpdM")
        );
        assert_eq!(public_key_fingerprint("ssh-ed25519 not-base64"), None);
        assert_eq!(public_key_fingerprint(""), None);
    }

    #[test]
    fn quoting() {
        assert_eq!(shell_quote("plain"), "'plain'");
        assert_eq!(shell_quote("it's"), r"'it'\''s'");
        assert_eq!(shell_quote("$(rm -rf /)"), "'$(rm -rf /)'");
    }

    #[test]
    fn short_commands() {
        assert_eq!(short("ls"), "ls");
        assert!(short(&"x".repeat(200)).ends_with("..."));
    }

    #[test]
    fn target_from_settings() {
        let mut s = Settings::default();
        s.lftp.remote_address = "box".into();
        s.lftp.remote_username = "me".into();
        s.lftp.remote_password = Secret::new("pw");
        let t = SshTarget::from_settings(&s);
        assert_eq!(
            (t.host.as_str(), t.port, t.user.as_str()),
            ("box", 22, "me")
        );
        assert!(matches!(t.auth, Auth::Password(_)));
        s.lftp.use_ssh_key = true;
        assert!(matches!(SshTarget::from_settings(&s).auth, Auth::Keys(_)));
    }
}

#[cfg(test)]
mod prop_tests {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        // Each case starts a real shell, so fewer cases.
        #![proptest_config(ProptestConfig::with_cases(128))]

        /// A real POSIX shell gets back exactly the text that was quoted:
        /// no `$()`, backtick, quote or glob in a path can break out.
        #[test]
        fn real_shell_reads_back_quoted_text(value in "[^\u{0}]{0,40}|[$`'\"\\\\*?;&|<> \n]{0,20}") {
            let out = std::process::Command::new("sh")
                .arg("-c")
                .arg(format!("printf '%s' {}", shell_quote(&value)))
                .output()
                .unwrap();
            prop_assert!(out.status.success());
            prop_assert_eq!(String::from_utf8_lossy(&out.stdout), value);
        }
    }
}
