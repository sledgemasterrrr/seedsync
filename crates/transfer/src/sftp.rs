//! The native SFTP engine: SeedSync's own downloader, an alternative to lftp.
//!
//! Each file is split into byte ranges that are fetched at the same time over
//! separate SSH connections (like lftp's `pget -n`), and every connection
//! keeps many read requests in flight, so a far-away seedbox stays busy
//! instead of waiting for one reply at a time. When a connection finishes its
//! range early it takes half of the largest range still running, so one slow
//! connection doesn't hold up the end of a file.
//!
//! Partial downloads use lftp's own `.lftp-pget-status` file, so progress
//! shows the same way, and a download started with one engine can be
//! finished by the other. Everything goes over SSH with the pinned host key.

use crate::error::{TransferError, TransferErrorKind};
use crate::lftp::{StopHandle, TransferJob, check_free_space, validate_name};
use futures_util::StreamExt;
use futures_util::stream::FuturesOrdered;
use russh_sftp::client::RawSftpSession;
use russh_sftp::client::error::Error as SftpError;
use russh_sftp::client::rawsession::Limits;
use russh_sftp::extensions::LIMITS;
use russh_sftp::protocol::{FileAttributes, OpenFlags, SftpHandle, StatusCode};
use seedsync_remote::local_scan::LFTP_TEMP_SUFFIX;
use seedsync_remote::remote_scan::LFTP_STATUS_SUFFIX;
use seedsync_remote::{ErrorClass, RemoteError, SshClient, SshTarget};
use std::collections::VecDeque;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, UNIX_EPOCH};
use tokio::sync::{Semaphore, watch};
use tokio::task::JoinSet;
use tracing::{debug, info, warn};

/// Settings for the native engine.
#[derive(Debug, Clone)]
pub struct SftpConfig {
    /// Where and how to log in. `pinned_host_key` should be the key the
    /// seedbox scan recorded; a different key is refused.
    pub target: SshTarget,
    /// Reconnects in a row without progress before a connection gives up.
    /// The supervisor retries the whole download after that, with backoff.
    pub max_retries: u32,
    /// First wait before reconnecting; doubles each time.
    pub retry_base: Duration,
    /// How long one SFTP reply may take before the connection counts as
    /// dead.
    pub request_timeout: Duration,
    /// Read requests kept in flight on each connection.
    pub reads_in_flight: usize,
    /// How often the partial-download status file is saved.
    pub status_every: Duration,
    /// Smallest piece of a file worth giving its own connection.
    pub min_piece: u64,
}

/// The SSH channel window for transfer connections. With up to
/// `reads_in_flight` replies of up to 255 KiB each in flight, a bigger window
/// than the 2 MiB default keeps a long, fast link full.
pub const TRANSFER_WINDOW: u32 = 16 * 1024 * 1024;

impl SftpConfig {
    /// A configuration with sensible defaults for `target`.
    pub fn new(mut target: SshTarget) -> Self {
        target.window_size = target.window_size.max(TRANSFER_WINDOW);
        Self {
            target,
            max_retries: 3,
            retry_base: Duration::from_secs(2),
            request_timeout: Duration::from_secs(30),
            reads_in_flight: 32,
            status_every: Duration::from_secs(1),
            // lftp's pget:min-chunk-size is 1M.
            min_piece: 1024 * 1024,
        }
    }
}

/// Starts native SFTP downloads.
#[derive(Debug, Clone)]
pub struct SftpEngine {
    config: Arc<SftpConfig>,
}

/// A native download in progress.
#[derive(Debug)]
pub struct SftpTransfer {
    name: String,
    task: Option<tokio::task::JoinHandle<Result<(), TransferError>>>,
    stop: StopHandle,
}

impl SftpEngine {
    /// An engine for one seedbox.
    pub fn new(config: SftpConfig) -> Self {
        Self {
            config: Arc::new(config),
        }
    }

    /// The settings.
    pub fn config(&self) -> &SftpConfig {
        &self.config
    }

    /// Checks the job and starts it in the background.
    pub async fn start(&self, job: &TransferJob) -> Result<SftpTransfer, TransferError> {
        validate_name(&job.name)?;
        check_free_space(job).await?;
        let (stop, stop_rx) = StopHandle::new();
        let config = self.config.clone();
        let job = job.clone();
        let name = job.name.clone();
        info!(name = %job.name, is_dir = job.is_dir, engine = "native", "transfer started");
        let task = tokio::spawn(async move { run_job(config, job, stop_rx).await });
        Ok(SftpTransfer {
            name,
            task: Some(task),
            stop,
        })
    }
}

impl SftpTransfer {
    /// The file or folder name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// A handle that can stop this transfer while another task waits on it.
    pub fn stop_handle(&self) -> StopHandle {
        self.stop.clone()
    }

    /// Waits for the download to end. `Ok` means everything arrived.
    pub async fn wait(mut self) -> Result<(), TransferError> {
        let Some(task) = self.task.take() else {
            return Err(TransferError::new(
                TransferErrorKind::Temporary,
                "the download was already collected",
            ));
        };
        match task.await {
            Ok(r) => r,
            Err(e) => Err(TransferError::new(
                TransferErrorKind::Temporary,
                format!("the download task ended unexpectedly: {e}"),
            )),
        }
    }
}

impl Drop for SftpTransfer {
    fn drop(&mut self) {
        // Dropped without waiting: stop it, keeping what's on disk.
        if let Some(task) = self.task.take() {
            self.stop.stop();
            task.abort();
        }
    }
}

// ---------- errors ----------

fn err(kind: TransferErrorKind, message: impl Into<String>) -> TransferError {
    TransferError::new(kind, message)
}

fn from_remote(e: &RemoteError) -> TransferError {
    let kind = match (e, e.class()) {
        (RemoteError::NoKey(_), _) | (_, ErrorClass::Auth) => TransferErrorKind::Auth,
        (_, ErrorClass::HostKeyChanged) => TransferErrorKind::HostKeyChanged,
        _ => TransferErrorKind::Temporary,
    };
    err(kind, e.to_string())
}

fn from_sftp(what: &str, e: &SftpError) -> TransferError {
    match e {
        SftpError::Status(s)
            if matches!(
                s.status_code,
                StatusCode::NoSuchFile | StatusCode::PermissionDenied
            ) =>
        {
            err(
                TransferErrorKind::RemoteMissing,
                format!("{what} on the seedbox: {}", s.status_code),
            )
        }
        _ => err(TransferErrorKind::Temporary, format!("{what}: {e}")),
    }
}

fn from_local(path: &Path, e: &std::io::Error) -> TransferError {
    let kind = match e.raw_os_error() {
        // ENOSPC, EDQUOT
        Some(28 | 122) => TransferErrorKind::DiskFull,
        // EACCES, EPERM, EROFS
        Some(13 | 1 | 30) => TransferErrorKind::LocalPermission,
        _ => TransferErrorKind::Temporary,
    };
    err(kind, format!("{}: {e}", path.display()))
}

fn is_fatal(e: &TransferError) -> bool {
    e.kind != TransferErrorKind::Temporary
}

// ---------- connections ----------

/// One SSH connection with an SFTP session on it.
struct Conn {
    client: SshClient,
    sftp: Arc<RawSftpSession>,
    read_len: u32,
}

impl Conn {
    async fn open(config: &SftpConfig) -> Result<Conn, TransferError> {
        let mut client = SshClient::new(config.target.clone());
        let stream = client.open_sftp().await.map_err(|e| from_remote(&e))?;
        let cfg = russh_sftp::client::Config {
            request_timeout_secs: config.request_timeout.as_secs().max(1),
            ..Default::default()
        };
        let mut sftp = RawSftpSession::new_with_config(stream, cfg);
        let version = sftp
            .init()
            .await
            .map_err(|e| from_sftp("starting SFTP", &e))?;
        // OpenSSH tells us its largest read; without that, 32 KiB is what
        // every server accepts (the SFTP draft's minimum).
        let mut read_len: u64 = 32 * 1024;
        if version.extensions.get(LIMITS).is_some_and(|v| v == "1") {
            let limits = Limits::from(
                sftp.limits()
                    .await
                    .map_err(|e| from_sftp("reading SFTP limits", &e))?,
            );
            if let Some(r) = limits.read_len {
                read_len = r;
            }
            sftp.set_limits(limits);
        }
        // russh-sftp's own packet limit is 256 KiB, header included.
        let read_len = read_len.clamp(4096, 255 * 1024) as u32;
        Ok(Conn {
            client,
            sftp: Arc::new(sftp),
            read_len,
        })
    }

    async fn close(mut self) {
        let _ = self.sftp.close_session();
        self.client.close().await;
    }
}

/// Connections shared by every file of one job, up to the job's limit.
struct Pool {
    config: Arc<SftpConfig>,
    permits: Arc<Semaphore>,
    idle: Mutex<Vec<Conn>>,
}

impl Pool {
    fn new(config: Arc<SftpConfig>, limit: usize) -> Self {
        Self {
            config,
            permits: Arc::new(Semaphore::new(limit.max(1))),
            idle: Mutex::new(Vec::new()),
        }
    }

    fn take_idle(&self) -> Option<Conn> {
        self.idle.lock().ok().and_then(|mut v| v.pop())
    }

    fn put_back(&self, conn: Conn) {
        if let Ok(mut v) = self.idle.lock() {
            v.push(conn);
        }
    }

    async fn close_all(&self) {
        let conns: Vec<Conn> = self
            .idle
            .lock()
            .map(|mut v| std::mem::take(&mut *v))
            .unwrap_or_default();
        for c in conns {
            c.close().await;
        }
    }
}

// ---------- the job ----------

async fn run_job(
    config: Arc<SftpConfig>,
    job: TransferJob,
    mut stop: watch::Receiver<bool>,
) -> Result<(), TransferError> {
    let per_file = job.connections_per_file.max(1) as usize;
    let files_at_once = if job.is_dir {
        job.parallel_files.max(1) as usize
    } else {
        1
    };
    let mut limit = per_file * files_at_once;
    if job.connection_limit > 0 {
        limit = limit.min(job.connection_limit as usize);
    }
    let pool = Arc::new(Pool::new(config.clone(), limit));
    let remote = format!("{}/{}", job.remote_dir.trim_end_matches('/'), job.name);
    let local = job.local_dir.join(&job.name);

    let result = tokio::select! {
        r = run_items(&pool, &job, remote.as_bytes(), &local, per_file, files_at_once, stop.clone()) => r,
        _ = stop.wait_for(|s| *s) => Err(err(TransferErrorKind::Stopped, "stopped")),
    };
    pool.close_all().await;
    match &result {
        Ok(()) => info!(name = %job.name, engine = "native", "transfer finished"),
        Err(e) => warn!(name = %job.name, engine = "native", error = %e, "transfer ended"),
    }
    result
}

/// One file to fetch.
struct Item {
    remote: Vec<u8>,
    local: PathBuf,
    size: u64,
    mtime: Option<u32>,
}

async fn run_items(
    pool: &Arc<Pool>,
    job: &TransferJob,
    remote: &[u8],
    local: &Path,
    per_file: usize,
    files_at_once: usize,
    stop: watch::Receiver<bool>,
) -> Result<(), TransferError> {
    let items = {
        let mut conn = connect_with_retries(pool, &stop).await?;
        let listed = list(&conn, remote, local, job.is_dir).await;
        match listed {
            Ok(items) => {
                pool.put_back(conn);
                items
            }
            Err(e) => {
                conn.sftp.close_session().ok();
                conn.client.close().await;
                return Err(e);
            }
        }
    };
    let gate = Arc::new(Semaphore::new(files_at_once));
    let mut set = JoinSet::new();
    for item in items {
        let gate = gate.clone();
        let pool = pool.clone();
        let stop = stop.clone();
        let temp = job.use_temp_file;
        set.spawn(async move {
            let _turn = gate
                .acquire_owned()
                .await
                .map_err(|_| err(TransferErrorKind::Stopped, "stopped"))?;
            fetch_file(&pool, &item, temp, per_file, stop).await
        });
    }
    let mut first_error: Option<TransferError> = None;
    while let Some(done) = set.join_next().await {
        let r = done.unwrap_or_else(|e| {
            Err(err(
                TransferErrorKind::Temporary,
                format!("a download task ended unexpectedly: {e}"),
            ))
        });
        if let Err(e) = r {
            // A problem the user has to fix ends the whole job now; network
            // trouble lets the other files finish first.
            let fatal = is_fatal(&e);
            if first_error.as_ref().is_none_or(|f| !is_fatal(f) && fatal) {
                first_error = Some(e);
            }
            if fatal {
                set.abort_all();
            }
        }
    }
    match first_error {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

async fn connect_with_retries(
    pool: &Pool,
    stop: &watch::Receiver<bool>,
) -> Result<Conn, TransferError> {
    if let Some(c) = pool.take_idle() {
        return Ok(c);
    }
    let mut attempt = 0u32;
    loop {
        match Conn::open(&pool.config).await {
            Ok(c) => return Ok(c),
            Err(e) if is_fatal(&e) || attempt >= pool.config.max_retries => return Err(e),
            Err(e) => {
                debug!(error = %e, attempt, "SFTP connect failed; retrying");
                backoff(&pool.config, attempt, stop).await?;
                attempt += 1;
            }
        }
    }
}

async fn backoff(
    config: &SftpConfig,
    attempt: u32,
    stop: &watch::Receiver<bool>,
) -> Result<(), TransferError> {
    let wait = config.retry_base.saturating_mul(1 << attempt.min(5));
    let mut stop = stop.clone();
    tokio::select! {
        _ = tokio::time::sleep(wait) => Ok(()),
        _ = stop.wait_for(|s| *s) => Err(err(TransferErrorKind::Stopped, "stopped")),
    }
}

/// True for a name a server may send in a folder listing that is safe to
/// use as one local path part.
fn safe_child(name: &[u8]) -> bool {
    !name.is_empty() && name != b"." && name != b".." && !name.contains(&b'/') && !name.contains(&0)
}

/// What to fetch: the file itself, or every file under the folder (the
/// local folders are created on the way, empty ones too).
async fn list(
    conn: &Conn,
    remote: &[u8],
    local: &Path,
    is_dir: bool,
) -> Result<Vec<Item>, TransferError> {
    let shown = String::from_utf8_lossy(remote).into_owned();
    let attrs = conn
        .sftp
        .stat(remote)
        .await
        .map_err(|e| from_sftp(&shown, &e))?
        .attrs;
    if !is_dir || !attrs.is_dir() {
        if attrs.is_dir() {
            return Err(err(
                TransferErrorKind::RemoteMissing,
                format!("{shown} is a folder on the seedbox, not a file"),
            ));
        }
        return Ok(vec![Item {
            remote: remote.to_vec(),
            local: local.to_path_buf(),
            size: attrs.size.unwrap_or(0),
            mtime: attrs.mtime,
        }]);
    }
    let mut items = Vec::new();
    let mut dirs = VecDeque::from([(remote.to_vec(), local.to_path_buf())]);
    while let Some((rdir, ldir)) = dirs.pop_front() {
        let shown = String::from_utf8_lossy(&rdir).into_owned();
        tokio::fs::create_dir_all(&ldir)
            .await
            .map_err(|e| from_local(&ldir, &e))?;
        for (name, attrs) in read_dir(conn, &rdir)
            .await
            .map_err(|e| from_sftp(&shown, &e))?
        {
            if !safe_child(&name) {
                warn!(dir = %shown, name = %String::from_utf8_lossy(&name), "skipped an unsafe name");
                continue;
            }
            let mut r = rdir.clone();
            r.push(b'/');
            r.extend_from_slice(&name);
            let l = ldir.join(OsStr::from_bytes(&name));
            if attrs.is_dir() {
                dirs.push_back((r, l));
            } else if attrs.is_regular() {
                items.push(Item {
                    remote: r,
                    local: l,
                    size: attrs.size.unwrap_or(0),
                    mtime: attrs.mtime,
                });
            } else {
                // Links and special files are left out, as the seedbox scan
                // leaves them out.
                debug!(path = %String::from_utf8_lossy(&r), "skipped: not a file or folder");
            }
        }
    }
    // Biggest first: the long downloads start early.
    items.sort_by_key(|i| std::cmp::Reverse(i.size));
    Ok(items)
}

async fn read_dir(conn: &Conn, dir: &[u8]) -> Result<Vec<(Vec<u8>, FileAttributes)>, SftpError> {
    let handle = conn.sftp.opendir(dir).await?.handle;
    let mut out = Vec::new();
    let result = loop {
        match conn.sftp.readdir(handle.clone()).await {
            Ok(name) => out.extend(
                name.files
                    .into_iter()
                    .map(|f| (f.filename.into_bytes(), f.attrs)),
            ),
            Err(SftpError::Status(s)) if s.status_code == StatusCode::Eof => break Ok(out),
            Err(e) => break Err(e),
        }
    };
    let _ = conn.sftp.close(handle).await;
    result
}

// ---------- one file ----------

/// A byte range `[pos, limit)` that still has to be fetched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Span {
    pos: u64,
    limit: u64,
}

impl Span {
    fn left(&self) -> u64 {
        self.limit.saturating_sub(self.pos)
    }
}

/// Which parts of a file are still missing: ranges nobody works on yet, and
/// the range each connection is on.
#[derive(Debug, Default)]
struct Plan {
    pending: VecDeque<Span>,
    active: Vec<Option<Span>>,
}

impl Plan {
    /// Splits the missing ranges into about `parts` pieces of at least
    /// `min_piece` bytes.
    fn new(missing: &[Span], parts: usize, min_piece: u64) -> Plan {
        let total: u64 = missing.iter().map(Span::left).sum();
        let piece = (total / parts.max(1) as u64).max(min_piece).max(1);
        let mut pending = VecDeque::new();
        for m in missing {
            let mut pos = m.pos;
            while pos < m.limit {
                // Don't leave a tiny tail piece.
                let end = if m.limit - pos < piece + piece / 2 {
                    m.limit
                } else {
                    pos + piece
                };
                pending.push_back(Span { pos, limit: end });
                pos = end;
            }
        }
        Plan {
            pending,
            active: Vec::new(),
        }
    }

    /// Gives worker `slot` its next range: a pending one, or half of the
    /// biggest range another connection is still on.
    fn next(&mut self, slot: usize, min_piece: u64) -> Option<Span> {
        if self.active.len() <= slot {
            self.active.resize(slot + 1, None);
        }
        let span = match self.pending.pop_front() {
            Some(s) => Some(s),
            None => {
                let (victim, left) = self
                    .active
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| *i != slot)
                    .filter_map(|(i, s)| s.map(|s| (i, s.left())))
                    .max_by_key(|(_, left)| *left)?;
                if left < 2 * min_piece {
                    return None;
                }
                let s = self.active[victim].as_mut()?;
                let mid = s.pos + left / 2;
                let taken = Span {
                    pos: mid,
                    limit: s.limit,
                };
                s.limit = mid;
                Some(taken)
            }
        };
        self.active[slot] = span;
        span
    }

    /// Everything still missing, in order, for the status file.
    fn missing(&self) -> Vec<Span> {
        let mut v: Vec<Span> = self
            .pending
            .iter()
            .copied()
            .chain(self.active.iter().flatten().copied())
            .filter(|s| s.left() > 0)
            .collect();
        v.sort_by_key(|s| s.pos);
        // Neighbouring pieces are written as one range.
        let mut out: Vec<Span> = Vec::with_capacity(v.len());
        for s in v {
            match out.last_mut() {
                Some(last) if last.limit == s.pos => last.limit = s.limit,
                _ => out.push(s),
            }
        }
        out
    }

    #[cfg(test)]
    fn is_done(&self) -> bool {
        self.missing().is_empty()
    }
}

/// Reads lftp's `.lftp-pget-status`: the total size and the ranges still
/// missing. `None` if it is malformed.
fn parse_status(text: &str) -> Option<(u64, Vec<Span>)> {
    let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
    let size: u64 = lines.next()?.strip_prefix("size=")?.parse().ok()?;
    let field = |line: Option<&str>, i: usize, key: &str| -> Option<u64> {
        let (left, value) = line?.split_once('=')?;
        let (index, name) = left.split_once('.')?;
        (index.parse::<usize>().ok()? == i && name == key)
            .then(|| value.parse().ok())
            .flatten()
    };
    let mut spans = Vec::new();
    let mut i = 0;
    while let Some(line) = lines.next() {
        let pos = field(Some(line), i, "pos")?;
        let Some(limit) = field(lines.next(), i, "limit") else {
            // lftp writes a lone "0.pos" when it fetches in one piece.
            if i == 0 {
                spans.push(Span { pos, limit: size });
                break;
            }
            return None;
        };
        spans.push(Span {
            pos: pos.min(size),
            limit: limit.min(size),
        });
        i += 1;
    }
    spans.retain(|s| s.left() > 0);
    spans.sort_by_key(|s| s.pos);
    // Overlaps would mean a broken file; start over instead of guessing.
    if spans.windows(2).any(|w| w[0].limit > w[1].pos) {
        return None;
    }
    Some((size, spans))
}

/// Writes lftp's status format, so lftp can resume this file too.
fn format_status(size: u64, missing: &[Span]) -> String {
    let mut s = format!("size={size}\n");
    for (i, m) in missing.iter().enumerate() {
        s.push_str(&format!("{i}.pos={}\n{i}.limit={}\n", m.pos, m.limit));
    }
    s
}

fn suffixed(path: &Path, suffix: &str) -> PathBuf {
    let mut p = path.as_os_str().to_owned();
    p.push(suffix);
    PathBuf::from(p)
}

/// Saves the status file atomically: a reader never sees half of it. The
/// temporary name also ends in the status suffix, so scans hide it.
fn save_status(status: &Path, size: u64, missing: &[Span]) -> std::io::Result<()> {
    let name = status.file_name().unwrap_or_default().to_string_lossy();
    let tmp = status.with_file_name(format!(".seedsync-tmp-{name}"));
    std::fs::write(&tmp, format_status(size, missing))?;
    std::fs::rename(&tmp, status)
}

/// Works out what is missing from what is on disk, like `pget -c`.
fn resume_point(part: &Path, status: &Path, size: u64) -> std::io::Result<(Vec<Span>, bool)> {
    let whole = vec![Span {
        pos: 0,
        limit: size,
    }];
    let on_disk = match std::fs::metadata(part) {
        Ok(m) => Some(m.len()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };
    let Some(len) = on_disk else {
        return Ok((whole, false));
    };
    if let Ok(text) = std::fs::read_to_string(status) {
        if let Some((s, missing)) = parse_status(&text)
            && s == size
        {
            return Ok((missing, false));
        }
        // A status file for another size: the seedbox file changed.
        return Ok((whole, true));
    }
    Ok(match len.cmp(&size) {
        std::cmp::Ordering::Less => (
            vec![Span {
                pos: len,
                limit: size,
            }],
            false,
        ),
        std::cmp::Ordering::Equal => (Vec::new(), false),
        std::cmp::Ordering::Greater => (whole, true),
    })
}

async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> std::io::Result<T> + Send + 'static,
) -> std::io::Result<T> {
    tokio::task::spawn_blocking(f)
        .await
        .unwrap_or_else(|e| Err(std::io::Error::other(e)))
}

async fn fetch_file(
    pool: &Arc<Pool>,
    item: &Item,
    use_temp: bool,
    connections: usize,
    stop: watch::Receiver<bool>,
) -> Result<(), TransferError> {
    let shown = String::from_utf8_lossy(&item.remote).into_owned();
    let part = if use_temp {
        suffixed(&item.local, LFTP_TEMP_SUFFIX)
    } else {
        item.local.clone()
    };
    let status = suffixed(&part, LFTP_STATUS_SUFFIX);
    let size = item.size;

    // Already here and complete (temp mode: under the final name).
    if use_temp
        && let Ok(m) = tokio::fs::metadata(&item.local).await
        && m.len() == size
        && !tokio::fs::try_exists(&status).await.unwrap_or(false)
    {
        return Ok(());
    }

    let (part2, status2) = (part.clone(), status.clone());
    let (mut missing, restart) = blocking(move || resume_point(&part2, &status2, size))
        .await
        .map_err(|e| from_local(&part, &e))?;
    missing.retain(|s| s.left() > 0);
    let (part2, status2) = (part.clone(), status.clone());
    let file = blocking(move || {
        let f = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&part2)?;
        if restart {
            f.set_len(0)?;
        }
        if !missing.is_empty() {
            save_status(&status2, size, &missing)?;
        }
        Ok((Arc::new(f), missing))
    })
    .await
    .map_err(|e| from_local(&part, &e));
    let (file, missing) = file?;

    if !missing.is_empty() {
        let left: u64 = missing.iter().map(Span::left).sum();
        debug!(file = %shown, size, left, "fetching");
        let plan = Arc::new(Mutex::new(Plan::new(
            &missing,
            connections,
            pool.config.min_piece,
        )));
        let workers = connections
            .min(plan.lock().map(|p| p.pending.len()).unwrap_or(1))
            .max(1);
        let ctx = Arc::new(FileCtx {
            remote: item.remote.clone(),
            shown: shown.clone(),
            size,
            file: file.clone(),
            path: part.clone(),
            plan: plan.clone(),
            in_flight: pool.config.reads_in_flight.max(1),
        });

        // Save progress regularly so the UI and a restart see it.
        let (saver_stop, mut saver_rx) = watch::channel(false);
        let saver = {
            let (plan, status, every) = (plan.clone(), status.clone(), pool.config.status_every);
            tokio::spawn(async move {
                let mut tick = tokio::time::interval(every);
                tick.tick().await;
                loop {
                    tokio::select! {
                        _ = tick.tick() => {}
                        _ = saver_rx.changed() => break,
                    }
                    let missing = plan.lock().map(|p| p.missing()).unwrap_or_default();
                    if missing.is_empty() {
                        break;
                    }
                    let status = status.clone();
                    let _ = blocking(move || save_status(&status, size, &missing)).await;
                }
            })
        };

        let mut set = JoinSet::new();
        for slot in 0..workers {
            let (pool, ctx, stop) = (pool.clone(), ctx.clone(), stop.clone());
            set.spawn(async move { worker(&pool, &ctx, slot, stop).await });
        }
        let mut result = Ok(());
        while let Some(done) = set.join_next().await {
            let r = done.unwrap_or_else(|e| {
                Err(err(
                    TransferErrorKind::Temporary,
                    format!("a connection task ended unexpectedly: {e}"),
                ))
            });
            if let Err(e) = r {
                let fatal = is_fatal(&e);
                if result.is_ok() || fatal {
                    result = Err(e);
                }
                if fatal {
                    set.abort_all();
                }
            }
        }
        let _ = saver_stop.send(true);
        let _ = saver.await;

        let missing = plan.lock().map(|p| p.missing()).unwrap_or_default();
        if !missing.is_empty() {
            let status = status.clone();
            let _ = blocking(move || save_status(&status, size, &missing)).await;
            return Err(result.err().unwrap_or_else(|| {
                err(
                    TransferErrorKind::Temporary,
                    format!("{shown}: every connection gave up before the end"),
                )
            }));
        }
        // Workers that failed after everything arrived don't matter.
    }

    // Complete: exact size, no status file, the seedbox's date, final name.
    let (local, mtime) = (item.local.clone(), item.mtime);
    blocking(move || {
        file.set_len(size)?;
        if let Some(t) = mtime {
            let _ = file.set_modified(UNIX_EPOCH + Duration::from_secs(u64::from(t)));
        }
        drop(file);
        match std::fs::remove_file(&status) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
        if use_temp {
            std::fs::rename(&part, &local)?;
        }
        Ok(())
    })
    .await
    .map_err(|e| from_local(&item.local, &e))?;
    debug!(file = %shown, "file complete");
    Ok(())
}

struct FileCtx {
    remote: Vec<u8>,
    shown: String,
    size: u64,
    file: Arc<std::fs::File>,
    path: PathBuf,
    plan: Arc<Mutex<Plan>>,
    in_flight: usize,
}

impl FileCtx {
    fn plan<T>(&self, f: impl FnOnce(&mut Plan) -> T) -> Result<T, TransferError> {
        self.plan
            .lock()
            .map(|mut p| f(&mut p))
            .map_err(|_| err(TransferErrorKind::Temporary, "internal lock poisoned"))
    }
}

/// One connection's work on a file: take ranges until none are left.
/// Network trouble reconnects (with backoff) and carries on from the same
/// byte; giving up hands the range back to the other connections.
async fn worker(
    pool: &Arc<Pool>,
    ctx: &FileCtx,
    slot: usize,
    stop: watch::Receiver<bool>,
) -> Result<(), TransferError> {
    let min_piece = pool.config.min_piece;
    let mut failures = 0u32;
    let mut conn: Option<Conn> = None;
    // One permit for this connection's whole life keeps the job within its
    // connection limit.
    let Ok(_permit) = pool.permits.clone().acquire_owned().await else {
        return Err(err(TransferErrorKind::Stopped, "stopped"));
    };
    let result = loop {
        // Carry on with this slot's range, or take a new one.
        let current = ctx.plan(|p| p.active.get(slot).copied().flatten())?;
        let span = match current.filter(|s| s.left() > 0) {
            Some(s) => s,
            None => match ctx.plan(|p| p.next(slot, min_piece))? {
                Some(s) => s,
                None => break Ok(()),
            },
        };
        let c = match conn.take() {
            Some(c) => c,
            None => match connect_with_retries(pool, &stop).await {
                Ok(c) => c,
                Err(e) => break Err(e),
            },
        };
        let before = span.pos;
        match fetch_span(&c, ctx, slot).await {
            Ok(()) => {
                failures = 0;
                conn = Some(c);
            }
            Err(e) if is_fatal(&e) => {
                c.close().await;
                break Err(e);
            }
            Err(e) => {
                c.close().await;
                let moved = ctx
                    .plan(|p| p.active.get(slot).copied().flatten())?
                    .is_some_and(|s| s.pos > before);
                failures = if moved { 1 } else { failures + 1 };
                if failures > pool.config.max_retries {
                    break Err(e);
                }
                debug!(file = %ctx.shown, error = %e, failures, "connection lost; reconnecting");
                if let Err(stopped) = backoff(&pool.config, failures - 1, &stop).await {
                    break Err(stopped);
                }
            }
        }
    };
    if let Some(c) = conn {
        pool.put_back(c);
    }
    if result.is_err() {
        // Give the unfinished range back for the other connections.
        let _ = ctx.plan(|p| {
            if let Some(s) = p.active.get_mut(slot).and_then(Option::take)
                && s.left() > 0
            {
                p.pending.push_front(s);
            }
        });
    }
    result
}

/// Fetches the slot's current range, keeping several reads in flight. The
/// range's end can shrink while this runs (another connection took half).
async fn fetch_span(conn: &Conn, ctx: &FileCtx, slot: usize) -> Result<(), TransferError> {
    let sftp = &conn.sftp;
    let handle: SftpHandle = sftp
        .open(
            ctx.remote.as_slice(),
            OpenFlags::READ,
            FileAttributes::empty(),
        )
        .await
        .map_err(|e| from_sftp(&ctx.shown, &e))?
        .handle;
    let result = fetch_open(conn, ctx, slot, &handle).await;
    let _ = sftp.close(handle).await;
    result
}

async fn fetch_open(
    conn: &Conn,
    ctx: &FileCtx,
    slot: usize,
    handle: &SftpHandle,
) -> Result<(), TransferError> {
    let sftp = conn.sftp.clone();
    let in_flight = ctx.in_flight;
    let mut chunk = conn.read_len;
    let pos_now = |ctx: &FileCtx| ctx.plan(|p| p.active.get(slot).copied().flatten());
    let Some(start) = pos_now(ctx)? else {
        return Ok(());
    };
    let mut next = start.pos;
    let mut reads = FuturesOrdered::new();
    loop {
        // Keep the pipe full, but never ask past the (current) end.
        let limit = pos_now(ctx)?.map_or(0, |s| s.limit);
        while reads.len() < in_flight && next < limit {
            let len = (limit - next).min(u64::from(chunk)) as u32;
            let (sftp, handle, offset) = (sftp.clone(), handle.clone(), next);
            reads.push_back(async move { (offset, len, sftp.read(handle, offset, len).await) });
            next += u64::from(len);
        }
        let Some((offset, len, result)) = reads.next().await else {
            return Ok(());
        };
        let data = match result {
            Ok(d) => d.data,
            Err(SftpError::Status(s)) if s.status_code == StatusCode::Eof => Vec::new(),
            Err(e) => return Err(from_sftp(&ctx.shown, &e)),
        };
        if data.is_empty() {
            return Err(err(
                TransferErrorKind::Temporary,
                format!(
                    "{} got smaller on the seedbox (ended at {offset} of {} bytes)",
                    ctx.shown, ctx.size
                ),
            ));
        }
        // Only keep what is still ours: the end may have moved down.
        let limit = pos_now(ctx)?.map_or(0, |s| s.limit);
        let keep = (data.len() as u64).min(limit.saturating_sub(offset)) as usize;
        if keep > 0 {
            let (file, path) = (ctx.file.clone(), ctx.path.clone());
            let mut data = data;
            data.truncate(keep);
            blocking(move || file.write_all_at(&data, offset))
                .await
                .map_err(|e| from_local(&path, &e))?;
            ctx.plan(|p| {
                if let Some(Some(s)) = p.active.get_mut(slot) {
                    s.pos = s.pos.max(offset + keep as u64);
                }
            })?;
        }
        let got = keep as u32;
        if got < len && offset + u64::from(got) < limit {
            // A short read: the server sends less per reply than asked.
            // Drop the requests after it and ask again from the gap, with
            // the size the server actually uses.
            reads = FuturesOrdered::new();
            next = offset + u64::from(got);
            chunk = got.max(4096);
        }
        let done = pos_now(ctx)?.is_none_or(|s| s.left() == 0);
        if done {
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn span(pos: u64, limit: u64) -> Span {
        Span { pos, limit }
    }

    #[test]
    fn status_round_trips_in_lftp_format() {
        let missing = [span(100, 500), span(600, 1000)];
        let text = format_status(1000, &missing);
        assert_eq!(
            text,
            "size=1000\n0.pos=100\n0.limit=500\n1.pos=600\n1.limit=1000\n"
        );
        assert_eq!(parse_status(&text), Some((1000, missing.to_vec())));
        // The size the local scan shows is the same one lftp's file gives.
        assert_eq!(
            seedsync_remote::local_scan::pget_status_size(&text),
            1000 - 400 - 400
        );
    }

    #[test]
    fn reads_what_lftp_writes() {
        // Single-connection pget writes only chunk 0's position.
        assert_eq!(
            parse_status("size=50\n0.pos=20\n"),
            Some((50, vec![span(20, 50)]))
        );
        // Finished chunks (pos >= limit) are left out.
        assert_eq!(
            parse_status("size=9\n0.pos=3\n0.limit=3\n1.pos=5\n1.limit=9\n"),
            Some((9, vec![span(5, 9)]))
        );
        assert_eq!(parse_status("garbage"), None);
        assert_eq!(parse_status("size=9\n1.pos=3\n1.limit=4\n"), None);
        assert_eq!(
            parse_status("size=9\n0.pos=0\n0.limit=6\n1.pos=3\n1.limit=9\n"),
            None
        );
    }

    #[test]
    fn plan_splits_evenly_without_tiny_tails() {
        let p = Plan::new(&[span(0, 10_000_000)], 4, 1_000_000);
        let pieces: Vec<_> = p.pending.iter().copied().collect();
        assert_eq!(pieces.len(), 4);
        assert_eq!(pieces[0], span(0, 2_500_000));
        assert_eq!(pieces[3], span(7_500_000, 10_000_000));
        // Small files stay in one piece.
        let p = Plan::new(&[span(0, 1_200_000)], 4, 1_000_000);
        assert_eq!(p.pending.len(), 1);
        // Several holes from a resumed download.
        let p = Plan::new(&[span(0, 10), span(20, 30)], 4, 1);
        assert_eq!(p.missing(), vec![span(0, 10), span(20, 30)]);
    }

    #[test]
    fn idle_connection_takes_half_of_the_biggest_range() {
        let mut p = Plan::new(&[span(0, 8_000_000)], 1, 1_000_000);
        assert_eq!(p.next(0, 1_000_000), Some(span(0, 8_000_000)));
        // Slot 0 got 2 MB in; slot 1 has nothing pending, so it splits.
        if let Some(Some(s)) = p.active.get_mut(0) {
            s.pos = 2_000_000;
        }
        assert_eq!(p.next(1, 1_000_000), Some(span(5_000_000, 8_000_000)));
        assert_eq!(p.active[0], Some(span(2_000_000, 5_000_000)));
        assert_eq!(p.missing(), vec![span(2_000_000, 8_000_000)]);
        // Too small to split further.
        if let Some(Some(s)) = p.active.get_mut(0) {
            s.pos = 4_000_000;
        }
        if let Some(Some(s)) = p.active.get_mut(1) {
            s.pos = 8_000_000;
        }
        assert_eq!(p.next(1, 1_000_000), None);
        assert!(!p.is_done());
    }

    #[test]
    fn resume_matches_pget_c() {
        let dir = tempfile::tempdir().unwrap();
        let part = dir.path().join("f");
        let status = dir.path().join("f.lftp-pget-status");
        // Nothing yet.
        assert_eq!(
            resume_point(&part, &status, 10).unwrap(),
            (vec![span(0, 10)], false)
        );
        // A plain partial file continues at its end.
        std::fs::write(&part, [0; 4]).unwrap();
        assert_eq!(
            resume_point(&part, &status, 10).unwrap(),
            (vec![span(4, 10)], false)
        );
        // Complete.
        assert_eq!(resume_point(&part, &status, 4).unwrap(), (vec![], false));
        // Bigger than the seedbox's: start over.
        assert_eq!(
            resume_point(&part, &status, 3).unwrap(),
            (vec![span(0, 3)], true)
        );
        // The status file wins.
        std::fs::write(
            &status,
            "size=10\n0.pos=2\n0.limit=5\n1.pos=7\n1.limit=10\n",
        )
        .unwrap();
        assert_eq!(
            resume_point(&part, &status, 10).unwrap(),
            (vec![span(2, 5), span(7, 10)], false)
        );
        // A status file for another size means the file changed.
        assert_eq!(
            resume_point(&part, &status, 12).unwrap(),
            (vec![span(0, 12)], true)
        );
    }

    #[test]
    fn unsafe_names_are_refused() {
        for bad in [&b""[..], b".", b"..", b"a/b", b"a\0b"] {
            assert!(!safe_child(bad), "{bad:?}");
        }
        assert!(safe_child(b"Season 1"));
        assert!(safe_child(b"\xff odd bytes"));
    }

    #[test]
    fn errors_map_to_the_same_classes_as_lftp() {
        let e = from_local(Path::new("/x"), &std::io::Error::from_raw_os_error(28));
        assert_eq!(e.kind, TransferErrorKind::DiskFull);
        let e = from_local(Path::new("/x"), &std::io::Error::from_raw_os_error(13));
        assert_eq!(e.kind, TransferErrorKind::LocalPermission);
        let e = from_remote(&RemoteError::AuthFailed {
            user: "u".into(),
            method: "password",
        });
        assert_eq!(e.kind, TransferErrorKind::Auth);
        let e = from_remote(&RemoteError::HostKeyChanged {
            expected: "a".into(),
            actual: "b".into(),
        });
        assert_eq!(e.kind, TransferErrorKind::HostKeyChanged);
        let e = from_sftp("f", &SftpError::Timeout);
        assert_eq!(e.kind, TransferErrorKind::Temporary);
    }
}

#[cfg(test)]
mod prop_tests {
    use super::*;
    use proptest::prelude::*;

    fn spans() -> impl Strategy<Value = (u64, Vec<Span>)> {
        (1u64..1 << 40).prop_flat_map(|size| {
            (
                Just(size),
                prop::collection::btree_set(0..size, 0..12).prop_map(move |cuts| {
                    // Every other gap between sorted cut points is missing.
                    let cuts: Vec<u64> = cuts.into_iter().collect();
                    cuts.chunks(2)
                        .filter(|c| c.len() == 2)
                        .map(|c| Span {
                            pos: c[0],
                            limit: c[1],
                        })
                        .collect::<Vec<_>>()
                }),
            )
        })
    }

    proptest! {
        /// Any status text is read without panicking, and what comes back is
        /// sane: sorted, inside the file, no overlaps, no empty ranges.
        #[test]
        fn any_status_is_sane(text in "(size=[0-9]{1,20}\n)?([0-9]{1,2}\\.(pos|limit)=[0-9]{1,20}\n|\\PC{0,8}\n){0,10}") {
            if let Some((size, spans)) = parse_status(&text) {
                for s in &spans {
                    prop_assert!(s.pos < s.limit && s.limit <= size);
                }
                for w in spans.windows(2) {
                    prop_assert!(w[0].limit <= w[1].pos);
                }
            }
        }

        /// What we write, lftp's format, is read back the same.
        #[test]
        fn status_round_trips((size, missing) in spans()) {
            let text = format_status(size, &missing);
            let (s, got) = parse_status(&text).unwrap();
            prop_assert_eq!(s, size);
            let got: Vec<(u64, u64)> = got.iter().map(|s| (s.pos, s.limit)).collect();
            let want: Vec<(u64, u64)> = missing.iter().filter(|s| s.left() > 0).map(|s| (s.pos, s.limit)).collect();
            prop_assert_eq!(got, want);
        }

        /// A name from a server's folder listing is only used if it stays
        /// inside the local folder.
        #[test]
        fn unsafe_children_are_refused(name in prop::collection::vec(prop_oneof![Just(b'.'), Just(b'/'), Just(0u8), any::<u8>()], 0..6)) {
            if safe_child(&name) {
                use std::os::unix::ffi::OsStrExt;
                let p = Path::new("/downloads").join(std::ffi::OsStr::from_bytes(&name));
                prop_assert_eq!(p.parent(), Some(Path::new("/downloads")));
                prop_assert!(name != b".." && name != b".");
            }
        }
    }
}

/// Entry point for the fuzz targets in `fuzz/` (built only by cargo-fuzz).
#[cfg(fuzzing)]
#[doc(hidden)]
pub mod fuzzing {
    /// Reads a status file and checks what comes back is sane.
    pub fn status(text: &str) {
        if let Some((size, spans)) = super::parse_status(text) {
            for s in &spans {
                assert!(s.pos < s.limit && s.limit <= size);
            }
            for w in spans.windows(2) {
                assert!(w[0].limit <= w[1].pos);
            }
            let again = super::parse_status(&super::format_status(size, &spans));
            assert_eq!(again.map(|(s, v)| (s, v.len())), Some((size, spans.len())));
        }
    }
}
