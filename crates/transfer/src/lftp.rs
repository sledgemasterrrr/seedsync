//! The lftp engine: one `lftp -c <script>` process per download.
//!
//! The script is fixed and built here, so every setting is explicit and
//! nothing depends on the user's `~/.lftprc`. The password goes in through
//! the `LFTP_PASSWORD` environment variable (`open --env-password`), so it
//! never shows up in `ps`. lftp's output is only read for error lines; the
//! outcome comes from its exit code.
//!
//! lftp is started in its own process group, so stopping a transfer also
//! stops the `ssh` processes lftp started.

use crate::error::{TransferError, TransferErrorKind, classify_lftp_error, is_disk_full_line};
use crate::partial;
use crate::progress;
use rustix::process::{Pid, Signal, kill_process_group};
use seedsync_core::settings::{Secret, Settings};
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, watch};
use tracing::{debug, info, warn};

/// How lftp logs in.
#[derive(Debug, Clone)]
pub enum LftpAuth {
    /// Password login. lftp answers ssh's password prompt itself.
    Password(Secret),
    /// SSH key login with these key files. Empty leaves the choice to
    /// ssh, which looks in the home folder of the user in /etc/passwd.
    Key(Vec<PathBuf>),
}

/// Connection settings shared by every transfer.
#[derive(Debug, Clone)]
pub struct LftpConfig {
    /// The lftp program. Defaults to `lftp` on `PATH`.
    pub lftp_path: PathBuf,
    /// Seedbox host name or IP.
    pub host: String,
    /// SSH port.
    pub port: u16,
    /// SSH user name.
    pub user: String,
    /// Login method.
    pub auth: LftpAuth,
    /// SeedSync's own `known_hosts` file for lftp's ssh. It is rewritten
    /// with [`LftpConfig::host_key`] before every run.
    pub known_hosts: PathBuf,
    /// The seedbox's public key (`ssh-ed25519 AAAA...`), as the seedbox
    /// scan saw and pinned it. ssh accepts only this key. Until a scan has
    /// pinned one, downloads wait: lftp never trusts a key on its own.
    pub host_key: Option<String>,
    /// How long lftp waits on a silent connection before reconnecting.
    pub net_timeout: Duration,
    /// Reconnect attempts inside one lftp run before it gives up. The
    /// supervisor retries the whole transfer after that, with backoff.
    pub max_retries: u32,
    /// First wait between reconnects inside one lftp run.
    pub reconnect_base: Duration,
    /// How long a stopped lftp gets to exit before it is killed.
    pub stop_grace: Duration,
}

impl LftpConfig {
    /// A configuration with sensible timeouts.
    pub fn new(
        host: impl Into<String>,
        port: u16,
        user: impl Into<String>,
        auth: LftpAuth,
        known_hosts: PathBuf,
    ) -> Self {
        Self {
            lftp_path: PathBuf::from("lftp"),
            host: host.into(),
            port,
            user: user.into(),
            auth,
            known_hosts,
            host_key: None,
            net_timeout: Duration::from_secs(30),
            max_retries: 3,
            reconnect_base: Duration::from_secs(2),
            stop_grace: Duration::from_secs(5),
        }
    }

    /// Builds a configuration from settings.
    pub fn from_settings(settings: &Settings, known_hosts: PathBuf) -> Self {
        let l = &settings.lftp;
        let auth = if l.use_ssh_key {
            // The same key files the scan and the native engine use
            // ($HOME/.ssh). ssh itself ignores $HOME and reads the passwd
            // home, which differs when, say, the container runs as root.
            LftpAuth::Key(
                seedsync_remote::ssh::Auth::default_keys()
                    .into_iter()
                    .filter(|k| k.is_file())
                    .collect(),
            )
        } else {
            LftpAuth::Password(l.remote_password.clone())
        };
        Self::new(
            l.remote_address.clone(),
            l.remote_port.get(),
            l.remote_username.clone(),
            auth,
            known_hosts,
        )
    }
}

/// One download.
#[derive(Debug, Clone)]
pub struct TransferJob {
    /// File or folder name inside `remote_dir`.
    pub name: String,
    /// True for a folder.
    pub is_dir: bool,
    /// Folder on the seedbox that holds `name`.
    pub remote_dir: String,
    /// Local folder to download into. `name` is created inside it.
    pub local_dir: PathBuf,
    /// Size on the seedbox, if known. Used to check for free space first.
    pub expected_size: Option<u64>,
    /// Connections per file.
    pub connections_per_file: u32,
    /// Files at the same time inside a folder.
    pub parallel_files: u32,
    /// Cap on this download's connections. 0 means no cap.
    pub connection_limit: u32,
    /// Download to `name.lftp` and rename when done.
    pub use_temp_file: bool,
    /// Seedbox sizes of the files to download, used to resume safely: for a
    /// file, one entry with an empty path; for a folder, each file inside it
    /// by path relative to the folder. May be empty when unknown.
    pub files: Vec<(PathBuf, u64)>,
}

impl TransferJob {
    /// A job with the settings' speed options.
    pub fn from_settings(
        settings: &Settings,
        name: impl Into<String>,
        is_dir: bool,
        expected_size: Option<u64>,
    ) -> Self {
        let l = &settings.lftp;
        Self {
            name: name.into(),
            is_dir,
            remote_dir: l.remote_path.clone(),
            local_dir: PathBuf::from(&l.local_path),
            expected_size,
            connections_per_file: if is_dir {
                l.num_max_connections_per_dir_file.get()
            } else {
                l.num_max_connections_per_root_file.get()
            },
            parallel_files: l.num_max_parallel_files_per_download.get(),
            connection_limit: l.num_max_total_connections,
            use_temp_file: l.use_temp_file,
            files: match (is_dir, expected_size) {
                (false, Some(size)) => vec![(PathBuf::new(), size)],
                _ => Vec::new(),
            },
        }
    }

    /// Files at the same time and connections per file that fit under
    /// [`TransferJob::connection_limit`], for engines that open
    /// files x connections with no cap of their own.
    ///
    /// Picks the split that uses the most of the limit. Between equal ones
    /// it keeps more connections per file, so a folder holding one big file
    /// stays fast.
    pub fn connection_split(&self) -> (u32, u32) {
        let files = if self.is_dir {
            self.parallel_files.max(1)
        } else {
            1
        };
        let per_file = self.connections_per_file.max(1);
        let limit = self.connection_limit;
        if limit == 0 || files.saturating_mul(per_file) <= limit {
            return (files, per_file);
        }
        (1..=files.min(limit))
            .map(|f| (f, per_file.min(limit / f)))
            // On a tie max_by_key keeps the last one; reversed, that is the
            // one with the fewest files.
            .rev()
            .max_by_key(|(f, n)| f * n)
            .unwrap_or((1, 1))
    }

    fn remote_path(&self) -> String {
        format!("{}/{}", self.remote_dir.trim_end_matches('/'), self.name)
    }

    fn local_path(&self) -> PathBuf {
        self.local_dir.join(&self.name)
    }
}

/// Starts lftp transfers.
#[derive(Debug, Clone)]
pub struct LftpEngine {
    config: LftpConfig,
}

/// How often a running download checks free space.
const DISK_CHECK_EVERY: Duration = Duration::from_secs(2);
/// Less free space than this counts as a full disk.
const DISK_FULL_BELOW: u64 = 1024 * 1024;

/// Most bytes of lftp output kept for the error message.
const MAX_OUTPUT: usize = 16 * 1024;

impl LftpEngine {
    /// An engine for one seedbox.
    pub fn new(config: LftpConfig) -> Self {
        Self { config }
    }

    /// The connection settings.
    pub fn config(&self) -> &LftpConfig {
        &self.config
    }

    /// Checks the job, then starts lftp.
    pub async fn start(&self, job: &TransferJob) -> Result<RunningTransfer, TransferError> {
        validate(&self.config, job)?;
        write_known_hosts(&self.config)?;
        check_free_space(job).await?;
        partial::take_for(job).await?;
        let start = prepare_resume(job).await?;
        let script = build_script(&self.config, job, start);
        debug!(name = %job.name, %script, "starting lftp");

        let mut cmd = Command::new(&self.config.lftp_path);
        cmd.arg("-c")
            .arg(&script)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .env_remove("LFTP_PASSWORD")
            .process_group(0)
            .kill_on_drop(true);
        if let LftpAuth::Password(pw) = &self.config.auth {
            cmd.env("LFTP_PASSWORD", pw.expose());
        }
        let mut child = cmd.spawn().map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                TransferError::new(
                    TransferErrorKind::EngineMissing,
                    format!(
                        "lftp is not installed ({} not found)",
                        self.config.lftp_path.display()
                    ),
                )
            } else {
                TransferError::new(
                    TransferErrorKind::EngineMissing,
                    format!("could not start lftp: {e}"),
                )
            }
        })?;

        let pgid = child
            .id()
            .and_then(|id| i32::try_from(id).ok())
            .and_then(Pid::from_raw);
        let (line_tx, lines) = mpsc::channel(64);
        if let Some(stderr) = child.stderr.take() {
            tokio::spawn(async move {
                let mut reader = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = reader.next_line().await {
                    if line_tx.send(line).await.is_err() {
                        break;
                    }
                }
            });
        }
        let (stop_tx, stop_rx) = watch::channel(false);
        info!(name = %job.name, is_dir = job.is_dir, "transfer started");
        Ok(RunningTransfer {
            name: job.name.clone(),
            child,
            pgid,
            lines,
            stop_tx,
            stop_rx,
            stop_grace: self.config.stop_grace,
            local_dir: job.local_dir.clone(),
            finished: false,
        })
    }
}

/// Stops a running transfer from another task.
#[derive(Debug, Clone)]
pub struct StopHandle(watch::Sender<bool>);

impl StopHandle {
    /// A new handle and the receiver an engine watches. For engines other
    /// than lftp.
    pub fn new() -> (Self, watch::Receiver<bool>) {
        let (tx, rx) = watch::channel(false);
        (Self(tx), rx)
    }

    /// True once [`StopHandle::stop`] was called.
    pub fn is_stopped(&self) -> bool {
        *self.0.borrow()
    }

    /// Asks the transfer to stop. [`RunningTransfer::wait`] then returns
    /// [`TransferErrorKind::Stopped`]. What is on disk is kept, so a later
    /// start resumes.
    pub fn stop(&self) {
        self.0.send_replace(true);
    }

    /// Resolves once [`StopHandle::stop`] has been called.
    pub async fn stopped(&self) {
        let mut rx = self.0.subscribe();
        // The sender lives in `self`, so this can only end by a stop.
        let _ = rx.wait_for(|stopped| *stopped).await;
    }
}

/// An lftp process that is downloading.
#[derive(Debug)]
pub struct RunningTransfer {
    name: String,
    child: Child,
    pgid: Option<Pid>,
    lines: mpsc::Receiver<String>,
    stop_tx: watch::Sender<bool>,
    stop_rx: watch::Receiver<bool>,
    stop_grace: Duration,
    local_dir: PathBuf,
    finished: bool,
}

/// Why the engine ended lftp itself.
enum Ended {
    Exited(ExitStatus),
    Stopped,
    DiskFull,
}

impl RunningTransfer {
    /// The file or folder name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// lftp's process id, which is also its process group id.
    pub fn pid(&self) -> Option<u32> {
        self.pgid.map(|p| p.as_raw_nonzero().get().unsigned_abs())
    }

    /// A handle that can stop this transfer while another task waits on it.
    pub fn stop_handle(&self) -> StopHandle {
        StopHandle(self.stop_tx.clone())
    }

    /// Waits for lftp to finish. `Ok` means everything was downloaded.
    pub async fn wait(mut self) -> Result<(), TransferError> {
        let mut output = String::new();
        let mut lines_open = true;
        // lftp doesn't always say the disk is full; it can just hang. So
        // free space is watched too: no room on two checks in a row ends it.
        let mut space = tokio::time::interval(DISK_CHECK_EVERY);
        space.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut full_checks = 0u32;
        let ended = loop {
            tokio::select! {
                line = self.lines.recv(), if lines_open => match line {
                    Some(line) => {
                        let full = is_disk_full_line(&line);
                        push_bounded(&mut output, &line);
                        if full {
                            // lftp keeps retrying a full disk forever.
                            break Ended::DiskFull;
                        }
                    }
                    None => lines_open = false,
                },
                status = self.child.wait() => match status {
                    Ok(status) => break Ended::Exited(status),
                    Err(e) => {
                        warn!(name = %self.name, error = %e, "lost track of lftp");
                        break Ended::Stopped;
                    }
                },
                _ = space.tick() => {
                    partial::name_if_unnamed(&self.local_dir, &self.name);
                    match progress::free_bytes(&self.local_dir) {
                        Ok(free) if free < DISK_FULL_BELOW => {
                            full_checks += 1;
                            if full_checks >= 2 {
                                push_bounded(&mut output, &format!("only {free} bytes free in {}", self.local_dir.display()));
                                break Ended::DiskFull;
                            }
                        }
                        _ => full_checks = 0,
                    }
                }
                changed = self.stop_rx.changed() => {
                    if changed.is_err() || *self.stop_rx.borrow() {
                        break Ended::Stopped;
                    }
                }
            }
        };

        let result = match ended {
            Ended::Exited(status) => {
                self.finished = true;
                // Collect the last lines lftp wrote before exiting.
                let drain = async {
                    while let Some(line) = self.lines.recv().await {
                        push_bounded(&mut output, &line);
                    }
                };
                let _ = tokio::time::timeout(Duration::from_secs(1), drain).await;
                if status.success() {
                    Ok(())
                } else {
                    let kind = classify_lftp_error(&output);
                    Err(TransferError::new(kind, error_message(&output, status)))
                }
            }
            Ended::Stopped => {
                self.terminate().await;
                Err(TransferError::new(
                    TransferErrorKind::Stopped,
                    "transfer stopped",
                ))
            }
            Ended::DiskFull => {
                self.terminate().await;
                Err(TransferError::new(
                    TransferErrorKind::DiskFull,
                    format!("local disk is full: {}", last_line(&output)),
                ))
            }
        };
        match &result {
            Ok(()) => info!(name = %self.name, "transfer finished"),
            Err(e) => info!(name = %self.name, kind = ?e.kind, error = %e, "transfer ended"),
        }
        partial::stamp_after(&self.local_dir, &self.name).await;
        result
    }

    /// Stops lftp and its ssh processes: SIGTERM to the group, then SIGKILL
    /// after the grace period.
    async fn terminate(&mut self) {
        // The group is signalled before lftp is reaped, so its id can't have
        // been reused by then.
        self.signal_group(Signal::TERM);
        if tokio::time::timeout(self.stop_grace, self.child.wait())
            .await
            .is_err()
        {
            self.signal_group(Signal::KILL);
            let _ = self.child.wait().await;
        } else {
            // lftp is gone; make sure no ssh it started lingers.
            self.signal_group(Signal::KILL);
        }
        self.finished = true;
    }

    fn signal_group(&self, sig: Signal) {
        if let Some(pgid) = self.pgid
            && let Err(e) = kill_process_group(pgid, sig)
            && e != rustix::io::Errno::SRCH
        {
            warn!(name = %self.name, error = %e, "could not signal lftp");
        }
    }
}

impl Drop for RunningTransfer {
    fn drop(&mut self) {
        if !self.finished {
            // Dropped while running: lftp is not reaped yet, so the group id
            // is still ours.
            self.signal_group(Signal::KILL);
        }
    }
}

fn push_bounded(output: &mut String, line: &str) {
    if output.len() + line.len() + 1 > MAX_OUTPUT {
        // Keep the newest lines; the last error is what matters.
        let cut = output.len().saturating_sub(MAX_OUTPUT / 2);
        let cut = output[cut..]
            .find('\n')
            .map_or(output.len(), |i| cut + i + 1);
        output.drain(..cut);
    }
    output.push_str(line);
    output.push('\n');
}

fn last_line(output: &str) -> &str {
    output
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim()
}

fn error_message(output: &str, status: ExitStatus) -> String {
    match last_line(output) {
        "" => format!("lftp failed ({status})"),
        line => line.to_owned(),
    }
}

/// Refuses jobs lftp can't express safely, before anything starts.
/// Refuses a name that isn't one plain file or folder name.
pub(crate) fn validate_name(name: &str) -> Result<(), TransferError> {
    if name.is_empty() || name == "." || name == ".." || name.contains(['/', '\0']) {
        return Err(TransferError::new(
            TransferErrorKind::RemoteMissing,
            format!("'{}' is not a valid file name", name.escape_debug()),
        ));
    }
    Ok(())
}

fn validate(config: &LftpConfig, job: &TransferJob) -> Result<(), TransferError> {
    let bad = |what: &str| TransferError::new(TransferErrorKind::RemoteMissing, what.to_owned());
    validate_name(&job.name)?;
    if has_line_break(&job.name) || has_line_break(&job.remote_dir) {
        // lftp's command line can't carry a line break, even quoted.
        return Err(bad(&format!(
            "'{}' has a line break in its name, which lftp can't download",
            job.name.escape_debug()
        )));
    }
    if config.user.is_empty() || config.user.contains(',') || has_line_break(&config.user) {
        return Err(TransferError::new(
            TransferErrorKind::Auth,
            format!(
                "'{}' is not a user name lftp can log in with",
                config.user.escape_debug()
            ),
        ));
    }
    let local = job.local_dir.to_string_lossy();
    if has_line_break(&local) {
        return Err(TransferError::new(
            TransferErrorKind::LocalPermission,
            "the local folder's path has a line break in it",
        ));
    }
    if job.local_dir.to_str().is_none() {
        return Err(TransferError::new(
            TransferErrorKind::LocalPermission,
            "the local folder's path is not valid UTF-8",
        ));
    }
    for path in std::iter::once(&config.known_hosts).chain(match &config.auth {
        LftpAuth::Key(keys) => keys.iter(),
        LftpAuth::Password(_) => [].iter(),
    }) {
        let s = path.to_string_lossy();
        if s.contains('"') || has_line_break(&s) || path.to_str().is_none() {
            return Err(TransferError::new(
                TransferErrorKind::EngineMissing,
                format!(
                    "can't pass {} to ssh: the path has a quote or line break",
                    path.display()
                ),
            ));
        }
    }
    Ok(())
}

/// The name the seedbox's key is filed under in SeedSync's `known_hosts`,
/// whatever address or port is used to reach it.
const HOST_KEY_ALIAS: &str = "seedsync-seedbox";

/// Writes the pinned key as the only entry in lftp's `known_hosts`. The
/// file is replaced atomically, so a run starting at the same time never
/// reads half of it.
fn write_known_hosts(config: &LftpConfig) -> Result<(), TransferError> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);

    let key = config
        .host_key
        .as_deref()
        .map(str::trim)
        .filter(|k| !k.is_empty())
        .ok_or_else(|| {
            TransferError::new(
                TransferErrorKind::Temporary,
                "waiting for the first seedbox scan to verify its identity",
            )
        })?;
    if has_line_break(key) || key.split_whitespace().count() < 2 {
        return Err(TransferError::new(
            TransferErrorKind::HostKeyChanged,
            "the saved seedbox key is not a valid SSH public key",
        ));
    }
    let want = format!("{HOST_KEY_ALIAS} {key}\n");
    let path = &config.known_hosts;
    if std::fs::read_to_string(path).is_ok_and(|have| have == want) {
        return Ok(());
    }
    let fail = |e: std::io::Error| {
        TransferError::new(
            TransferErrorKind::LocalPermission,
            format!("could not write {}: {e}", path.display()),
        )
    };
    let tmp = path.with_file_name(format!(
        ".known_hosts.{}.{}.tmp",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::write(&tmp, want).map_err(fail)?;
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        fail(e)
    })
}

fn has_line_break(s: &str) -> bool {
    s.contains(['\n', '\r', '\0'])
}

/// Makes partial files safe for lftp to resume (see [`partial`]).
async fn prepare_resume(job: &TransferJob) -> Result<partial::Start, TransferError> {
    let (target, is_dir, temp) = (job.local_path(), job.is_dir, job.use_temp_file);
    let (files, connections) = (job.files.clone(), job.connection_split().1);
    let shown = target.display().to_string();
    let failed = |kind, e: String| {
        TransferError::new(
            kind,
            format!("could not check the partial download {shown}: {e}"),
        )
    };
    match tokio::task::spawn_blocking(move || {
        partial::prepare(&target, is_dir, &files, temp, connections)
    })
    .await
    {
        Ok(Ok(start)) => Ok(start),
        Ok(Err(e)) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            Err(failed(TransferErrorKind::LocalPermission, e.to_string()))
        }
        Ok(Err(e)) => Err(failed(TransferErrorKind::Temporary, e.to_string())),
        Err(e) => Err(failed(TransferErrorKind::Temporary, e.to_string())),
    }
}

pub(crate) async fn check_free_space(job: &TransferJob) -> Result<(), TransferError> {
    let Some(size) = job.expected_size else {
        return Ok(());
    };
    let (dir, name, temp) = (job.local_dir.clone(), job.name.clone(), job.use_temp_file);
    let free = tokio::task::spawn_blocking(move || {
        let have = progress::local_bytes(&dir, &name, temp);
        progress::free_bytes(&dir).map(|free| (free, have))
    })
    .await;
    match free {
        Ok(Ok((free, have))) => {
            let needed = size.saturating_sub(have);
            if needed > free {
                return Err(TransferError::new(
                    TransferErrorKind::DiskFull,
                    format!(
                        "not enough free space for {}: needs {needed} more bytes, {free} free",
                        job.name
                    ),
                ));
            }
            Ok(())
        }
        Ok(Err(e)) if e.kind() == std::io::ErrorKind::NotFound => Err(TransferError::new(
            TransferErrorKind::LocalPermission,
            format!("local folder {} does not exist", job.local_dir.display()),
        )),
        // Can't tell (odd file system): let lftp try and report.
        Ok(Err(_)) | Err(_) => Ok(()),
    }
}

/// Quotes a value for lftp's command parser: double quotes, with `\` and `"`
/// escaped. lftp does no other expansion inside double quotes.
fn lftp_quote(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for c in value.chars() {
        if c == '\\' || c == '"' {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
    out
}

/// The `ssh` command lftp runs. lftp splits it on spaces but honours double
/// quotes; ssh then takes a `"..."` value inside `-o` as one path.
fn connect_program(config: &LftpConfig) -> String {
    let mut args: Vec<String> = vec![
        "ssh".into(),
        "-a".into(),
        "-x".into(),
        "-o".into(),
        lftp_quote(&format!(
            "UserKnownHostsFile=\"{}\"",
            config.known_hosts.display()
        )),
        "-o".into(),
        format!("HostKeyAlias={HOST_KEY_ALIAS}"),
        "-o".into(),
        "StrictHostKeyChecking=yes".into(),
        "-o".into(),
        "UpdateHostKeys=no".into(),
        "-o".into(),
        "ServerAliveInterval=15".into(),
        "-o".into(),
        "ServerAliveCountMax=3".into(),
        "-o".into(),
        "ConnectTimeout=20".into(),
    ];
    match &config.auth {
        LftpAuth::Password(_) => {
            args.extend(["-o".into(), "PubkeyAuthentication=no".into()]);
        }
        LftpAuth::Key(key) => {
            args.extend(
                [
                    "-o",
                    "BatchMode=yes",
                    "-o",
                    "PasswordAuthentication=no",
                    "-o",
                    "KbdInteractiveAuthentication=no",
                ]
                .map(String::from),
            );
            if !key.is_empty() {
                args.extend(["-o".into(), "IdentitiesOnly=yes".into()]);
            }
            for k in key {
                args.extend(["-i".into(), lftp_quote(&k.display().to_string())]);
            }
        }
    }
    args.join(" ")
}

/// The whole lftp script for one job.
fn build_script(config: &LftpConfig, job: &TransferJob, start: partial::Start) -> String {
    // lftp 4.9's own net:connection-limit does nothing: the counter it checks
    // (NetAccess::SiteData::current_connection_limit) starts at 0, which it
    // reads as "no limit", and setting a limit never raises it. So the limit
    // is kept by asking for no more connections than it allows.
    let (mut files, mut n) = job.connection_split();
    if start == partial::Start::ContinueParts {
        (files, n) = at_least_two_connections(files, n, job.connection_limit);
    }
    let mut s: Vec<String> = vec![
        // Stop at the first failing command and exit non-zero.
        "set cmd:fail-exit yes".into(),
        "set cmd:interactive no".into(),
        "set log:enabled/xfer no".into(),
        format!("set net:timeout {}", config.net_timeout.as_secs().max(1)),
        format!("set net:max-retries {}", config.max_retries.max(1)),
        format!(
            "set net:reconnect-interval-base {}",
            config.reconnect_base.as_secs().max(1)
        ),
        "set net:reconnect-interval-multiplier 2".into(),
        "set net:reconnect-interval-max 60".into(),
        format!("set net:connection-limit {}", job.connection_limit),
        "set net:limit-rate 0".into(),
        "set pget:min-chunk-size 1M".into(),
        format!(
            "set xfer:use-temp-file {}",
            if job.use_temp_file { "yes" } else { "no" }
        ),
        format!(
            "set xfer:temp-file-name {}",
            lftp_quote(&format!(
                "*{}",
                seedsync_remote::local_scan::LFTP_TEMP_SUFFIX
            ))
        ),
        "set xfer:clobber yes".into(),
        "set sftp:auto-confirm no".into(),
        format!(
            "set sftp:connect-program {}",
            lftp_quote(&connect_program(config))
        ),
    ];
    // With a key, lftp only passes the user name on to ssh when it is given
    // as "user," (an empty password); "user" alone is dropped.
    let login = match config.auth {
        LftpAuth::Password(_) => format!("--env-password -u {}", lftp_quote(&config.user)),
        LftpAuth::Key(_) => format!("-u {}", lftp_quote(&format!("{},", config.user))),
    };
    s.push(format!(
        "open {login} -p {} {}",
        config.port,
        lftp_quote(&format!("sftp://{}", host_for_url(&config.host)))
    ));
    let remote = lftp_quote(&job.remote_path());
    let local = lftp_quote(&job.local_path().to_string_lossy());
    // A new file's status is saved every second: progress is read from it,
    // and less is fetched again after a stop. Not on a resume: lftp 4.9
    // saves while still connecting, before it has read the old status, and
    // would forget the parts already done (lftp's default is 10 s).
    if !job.is_dir && start == partial::Start::Fresh {
        s.push("set pget:save-status 1s".into());
    }
    if job.is_dir {
        s.push(format!(
            "mirror -c --no-perms --no-symlinks --parallel={files} --use-pget-n={n} {remote} {local}"
        ));
    } else {
        match start {
            // lftp writes its status file before any connection writes, and
            // `-c` would delay that (see `partial`). Progress is read from
            // that file, so it is refreshed every second. Not when resuming:
            // lftp also saves while it is still connecting, before it has
            // read the old status, and then forgets the finished parts.
            partial::Start::Fresh => {
                s.push("set pget:save-status 1s".into());
                s.push(format!("pget -n {n} {remote} -o {local}"));
            }
            partial::Start::Continue | partial::Start::ContinueParts => {
                s.push(format!("pget -c -n {n} {remote} -o {local}"));
            }
        }
    }
    s.join("; ")
}

/// Files at the same time and connections per file for a download with files
/// fetched in parts: never one connection per file, whatever chose it,
/// because lftp then leaves gaps (see [`partial`]). Fewer files at once
/// make room for it under `limit` (0: none). Under a limit of 1 there is no
/// room to make, and whole files matter more than the limit.
fn at_least_two_connections(files: u32, per_file: u32, limit: u32) -> (u32, u32) {
    if per_file >= 2 {
        return (files, per_file);
    }
    match limit {
        0 => (files, 2),
        _ => (files.min((limit / 2).max(1)), 2),
    }
}

/// IPv6 literals need brackets in a URL.
fn host_for_url(host: &str) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_owned()
    }
}

/// The lftp version, for the status page and startup checks.
pub async fn lftp_version(lftp_path: &Path) -> Result<String, TransferError> {
    let out = Command::new(lftp_path)
        .arg("--version")
        .stdin(Stdio::null())
        .output()
        .await
        .map_err(|e| {
            TransferError::new(
                TransferErrorKind::EngineMissing,
                format!("lftp is not installed: {e}"),
            )
        })?;
    let text = String::from_utf8_lossy(&out.stdout);
    text.lines()
        .next()
        .and_then(|l| {
            l.split_whitespace()
                .find(|w| w.chars().next().is_some_and(|c| c.is_ascii_digit()))
        })
        .map(|v| v.trim_end_matches('.').to_owned())
        .ok_or_else(|| {
            TransferError::new(
                TransferErrorKind::EngineMissing,
                "could not read lftp's version",
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(auth: LftpAuth) -> LftpConfig {
        LftpConfig::new(
            "seedbox.example",
            2222,
            "seed",
            auth,
            PathBuf::from("/config/known hosts"),
        )
    }

    fn job(name: &str, is_dir: bool) -> TransferJob {
        TransferJob {
            name: name.into(),
            is_dir,
            remote_dir: "/home/seed/done/".into(),
            local_dir: PathBuf::from("/downloads"),
            expected_size: None,
            connections_per_file: 4,
            parallel_files: 3,
            connection_limit: 0,
            use_temp_file: true,
            files: Vec::new(),
        }
    }

    #[test]
    fn quoting_escapes_only_backslash_and_quote() {
        assert_eq!(
            lftp_quote(r#"a "b" \c $d; #e*"#),
            r#""a \"b\" \\c $d; #e*""#
        );
    }

    #[test]
    fn file_script() {
        let s = build_script(
            &config(LftpAuth::Password(Secret::new("pw"))),
            &job("we*ird \"x\".mkv", false),
            partial::Start::Continue,
        );
        assert!(s.starts_with("set cmd:fail-exit yes; "));
        assert!(s.contains(r#"open --env-password -u "seed" -p 2222 "sftp://seedbox.example""#));
        assert!(s.ends_with(
            r#"pget -c -n 4 "/home/seed/done/we*ird \"x\".mkv" -o "/downloads/we*ird \"x\".mkv""#
        ));
        assert!(s.contains("set xfer:use-temp-file yes"));
        assert!(s.contains(r#"set xfer:temp-file-name "*.lftp""#));
        assert!(!s.contains("pw"), "password must not be in the script");
        // Nothing on disk yet: no -c, so lftp saves its status before writing.
        let fresh = build_script(
            &config(LftpAuth::Key(Vec::new())),
            &job("new.mkv", false),
            partial::Start::Fresh,
        );
        assert!(fresh.ends_with(r#"pget -n 4 "/home/seed/done/new.mkv" -o "/downloads/new.mkv""#));
    }

    #[test]
    fn a_download_begun_in_parts_never_gets_one_connection() {
        let script = |files, per_file, limit, start| {
            let mut j = job("Show S01", true);
            j.parallel_files = files;
            j.connections_per_file = per_file;
            j.connection_limit = limit;
            build_script(&config(LftpAuth::Key(Vec::new())), &j, start)
        };
        for (files, per_file, limit, want) in [
            (4, 1, 0, "--parallel=4 --use-pget-n=2 "),
            (4, 1, 8, "--parallel=4 --use-pget-n=2 "),
            (4, 1, 5, "--parallel=2 --use-pget-n=2 "),
            (4, 1, 2, "--parallel=1 --use-pget-n=2 "),
            (4, 1, 1, "--parallel=1 --use-pget-n=2 "),
            (3, 4, 0, "--parallel=3 --use-pget-n=4 "),
        ] {
            let s = script(files, per_file, limit, partial::Start::ContinueParts);
            assert!(s.contains(want), "{want}: {s}");
        }
        let mut j = job("a.mkv", false);
        j.connections_per_file = 1;
        let s = build_script(
            &config(LftpAuth::Key(Vec::new())),
            &j,
            partial::Start::ContinueParts,
        );
        assert!(s.contains("; pget -c -n 2 "), "{s}");
        // Nothing begun in parts: one connection stays one.
        let s = script(4, 1, 0, partial::Start::Continue);
        assert!(s.contains("--parallel=4 --use-pget-n=1 "), "{s}");
    }

    #[test]
    fn dir_script() {
        let s = build_script(
            &config(LftpAuth::Key(Vec::new())),
            &job("Show S01", true),
            partial::Start::Continue,
        );
        assert!(s.contains(r#"open -u "seed," -p 2222"#));
        assert!(s.ends_with(r#"mirror -c --no-perms --no-symlinks --parallel=3 --use-pget-n=4 "/home/seed/done/Show S01" "/downloads/Show S01""#));
    }

    #[test]
    fn connections_fit_the_limit() {
        let split = |files, per_file, limit, is_dir| {
            let mut j = job("x", is_dir);
            j.parallel_files = files;
            j.connections_per_file = per_file;
            j.connection_limit = limit;
            j.connection_split()
        };
        // No limit, or enough room: as asked.
        assert_eq!(split(4, 4, 0, true), (4, 4));
        assert_eq!(split(4, 4, 16, true), (4, 4));
        assert_eq!(split(4, 8, 0, false), (1, 8));
        // Single files are capped too.
        assert_eq!(split(4, 8, 3, false), (1, 3));
        // The defaults: 16 in all, shared by 2 downloads.
        assert_eq!(split(4, 4, 8, true), (2, 4));
        assert_eq!(split(4, 4, 6, true), (2, 3));
        assert_eq!(split(4, 16, 32, true), (2, 16));
        assert_eq!(split(4, 4, 1, true), (1, 1));
        for files in 1..=8 {
            for per_file in 1..=16 {
                for limit in 1..=40 {
                    let (f, n) = split(files, per_file, limit, true);
                    assert!(f >= 1 && n >= 1 && f <= files && n <= per_file);
                    assert!(f * n <= limit, "{files}x{per_file} under {limit}");
                }
            }
        }
    }

    #[test]
    fn dir_script_keeps_the_limit() {
        let mut j = job("Show S01", true);
        j.parallel_files = 4;
        j.connection_limit = 8;
        let s = build_script(
            &config(LftpAuth::Key(Vec::new())),
            &j,
            partial::Start::Continue,
        );
        assert!(s.contains("--parallel=2 --use-pget-n=4 "), "{s}");
    }

    #[test]
    fn connect_program_quotes_paths() {
        let c = connect_program(&config(LftpAuth::Password(Secret::new("pw"))));
        assert!(
            c.contains(r#"-o "UserKnownHostsFile=\"/config/known hosts\"""#),
            "{c}"
        );
        assert!(c.contains("PubkeyAuthentication=no"));
        let k = connect_program(&config(LftpAuth::Key(vec![
            PathBuf::from("/config/id key"),
            PathBuf::from("/config/id_rsa"),
        ])));
        assert!(k.contains(r#"-i "/config/id key""#), "{k}");
        assert!(k.contains(r#"-i "/config/id_rsa""#), "{k}");
        assert!(k.contains("IdentitiesOnly=yes"), "{k}");
        assert!(k.contains("BatchMode=yes"));
        // No key files found: ssh picks, so it isn't told to use none.
        let none = connect_program(&config(LftpAuth::Key(Vec::new())));
        assert!(
            !none.contains("IdentitiesOnly") && !none.contains("-i "),
            "{none}"
        );
    }

    #[test]
    fn ipv6_host_gets_brackets() {
        assert_eq!(host_for_url("::1"), "[::1]");
        assert_eq!(host_for_url("[::1]"), "[::1]");
        assert_eq!(host_for_url("box.example"), "box.example");
    }

    #[test]
    fn rejects_unsafe_names() {
        let c = config(LftpAuth::Key(Vec::new()));
        for name in ["", ".", "..", "a/b", "line\nbreak"] {
            let err = validate(&c, &job(name, false)).unwrap_err();
            assert_eq!(err.kind, TransferErrorKind::RemoteMissing, "{name:?}");
        }
        assert!(validate(&c, &job("ok [1] 'x' \"y\" $z.mkv", false)).is_ok());
        let mut bad = c.clone();
        bad.known_hosts = PathBuf::from("/a\"b");
        assert!(validate(&bad, &job("x", false)).is_err());
    }

    #[test]
    fn output_is_bounded_and_keeps_newest() {
        let mut out = String::new();
        for i in 0..5000 {
            push_bounded(&mut out, &format!("line {i}"));
        }
        assert!(out.len() <= MAX_OUTPUT);
        assert_eq!(last_line(&out), "line 4999");
    }
}

#[cfg(test)]
mod prop_tests {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        // Each case runs the real lftp, so fewer cases.
        #![proptest_config(ProptestConfig::with_cases(96))]

        /// The real lftp reads a quoted value back exactly: a `;`, quote,
        /// `$`, `#`, `*` or `\` in a file name can't end the command or
        /// start another one. Skipped where lftp is not installed.
        #[test]
        fn real_lftp_reads_back_quoted_text(value in "[^\u{0}\n\r]{0,40}|[;\"'\\\\$#*?&|<>!~ ]{0,20}") {
            let arg = format!("x{value}");
            let out = match std::process::Command::new("lftp")
                .arg("-c")
                .arg(format!("echo {}; echo END", lftp_quote(&arg)))
                .output()
            {
                Ok(out) => out,
                Err(_) => return Ok(()),
            };
            prop_assert!(out.status.success());
            prop_assert_eq!(String::from_utf8_lossy(&out.stdout), format!("{arg}\nEND\n"));
        }
    }

    proptest! {
        /// Names that could escape the download folder are always refused.
        #[test]
        fn names_never_escape(name in "\\PC{0,20}|(\\.\\.|\\.|/|[a-z]){0,6}") {
            if validate_name(&name).is_ok() {
                prop_assert!(!name.is_empty() && name != "." && name != "..");
                prop_assert!(!name.contains('/') && !name.contains('\0'));
                let p = std::path::Path::new("/downloads").join(&name);
                prop_assert_eq!(p.parent(), Some(std::path::Path::new("/downloads")));
            }
        }

        /// The password never ends up in the lftp script, whatever it is.
        #[test]
        fn password_never_in_script(pw in "[A-Za-z0-9]{8,20}", name in "[^/\u{0}\n\r]{1,20}") {
            let pw = format!("PW{pw}");
            let config = LftpConfig::new("h", 22, "u", LftpAuth::Password(Secret::new(pw.clone())), PathBuf::from("/k"));
            let job = TransferJob {
                name, is_dir: false, remote_dir: "/r".into(), local_dir: PathBuf::from("/l"),
                expected_size: None, connections_per_file: 2, parallel_files: 1,
                connection_limit: 0, use_temp_file: false, files: Vec::new(),
            };
            prop_assert!(!build_script(&config, &job, partial::Start::Continue).contains(&pw));
        }
    }
}
