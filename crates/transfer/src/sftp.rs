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
//!
//! A resume only keeps bytes from the same seedbox file: its size and date
//! are recorded next to the partial file, a partial without that record
//! (made by lftp) has samples of its bytes compared with the seedbox, and
//! the seedbox file is checked again right before the file is finished.

use crate::error::{TransferError, TransferErrorKind};
use crate::lftp::{StopHandle, TransferJob, check_free_space, validate_name};
use crate::partial::source_path;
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
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, UNIX_EPOCH};
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore, watch};
use tokio::task::JoinSet;
use tokio::time::MissedTickBehavior;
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
    local_dir: PathBuf,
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
        crate::partial::take_for(job).await?;
        let (stop, stop_rx) = StopHandle::new();
        let config = self.config.clone();
        let job = job.clone();
        let name = job.name.clone();
        let job_dir = job.local_dir.clone();
        info!(name = %job.name, is_dir = job.is_dir, engine = "native", "transfer started");
        let task = tokio::spawn(async move { run_job(config, job, stop_rx).await });
        Ok(SftpTransfer {
            name,
            local_dir: job_dir,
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
        let result = match task.await {
            Ok(r) => r,
            Err(e) => Err(TransferError::new(
                TransferErrorKind::Temporary,
                format!("the download task ended unexpectedly: {e}"),
            )),
        };
        crate::partial::stamp_after(&self.local_dir, &self.name).await;
        result
    }
}

impl Drop for SftpTransfer {
    fn drop(&mut self) {
        // Dropped without waiting: stop it, keeping what's on disk. Not
        // aborted, so that it still ends its disk work in order.
        if self.task.is_some() {
            self.stop.stop();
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
        SftpError::Status(s) if s.status_code == StatusCode::NoSuchFile => err(
            TransferErrorKind::RemoteMissing,
            format!("{what} on the seedbox: {}", s.status_code),
        ),
        // Not "missing": the file is there, the queue keeps it.
        SftpError::Status(s) if s.status_code == StatusCode::PermissionDenied => err(
            TransferErrorKind::RemotePermission,
            format!("the seedbox won't let SeedSync read {what} (permission denied)"),
        ),
        _ => err(TransferErrorKind::Temporary, format!("{what}: {e}")),
    }
}

fn from_local(path: &Path, e: &std::io::Error) -> TransferError {
    let kind = match e.raw_os_error() {
        // ENOSPC, EDQUOT
        Some(28 | 122) => TransferErrorKind::DiskFull,
        // EACCES, EPERM, EROFS
        Some(13 | 1 | 30) => TransferErrorKind::LocalPermission,
        // Never retried in place like network trouble: a disk that lost one
        // write has to be reported, even if the next try works.
        _ => {
            return err(
                TransferErrorKind::LocalDisk,
                format!("disk error on {}: {e}", path.display()),
            );
        }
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
    disk: DiskWork,
}

impl Pool {
    fn new(config: Arc<SftpConfig>, limit: usize) -> Self {
        Self {
            config,
            permits: Arc::new(Semaphore::new(limit.max(1))),
            idle: Mutex::new(Vec::new()),
            disk: DiskWork::new(),
        }
    }

    /// Leave to hold one connection. Whoever has one takes an idle connection
    /// before opening another, and puts it back or closes it before letting
    /// go, so the job never has more open than its limit.
    async fn permit(&self) -> Result<OwnedSemaphorePermit, TransferError> {
        self.permits
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| err(TransferErrorKind::Stopped, "stopped"))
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
    // A flush can take seconds on a slow disk. Once this job reports its end,
    // nothing of it may still write: the files may be deleted or started
    // again right after.
    pool.disk.finish().await;
    pool.close_all().await;
    match &result {
        Ok(()) => info!(name = %job.name, engine = "native", "transfer finished"),
        Err(e) => warn!(name = %job.name, engine = "native", error = %e, "transfer ended"),
    }
    result
}

/// How much of a partial file without a source record is compared with
/// the seedbox at each sample point.
const SAMPLE_BYTES: u64 = 64 * 1024;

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
        let _permit = pool.permit().await?;
        let mut conn = connect_with_retries(pool, &stop).await?;
        let listed = list(&conn, &pool.disk, remote, local, job.is_dir).await;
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
    // Names the download's file once it is there (see
    // `partial::name_if_unnamed`).
    let mut naming = tokio::time::interval(Duration::from_secs(1));
    naming.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        let done = tokio::select! {
            done = set.join_next() => match done {
                Some(done) => done,
                None => break,
            },
            _ = naming.tick() => {
                crate::partial::name_if_unnamed(&job.local_dir, &job.name);
                continue;
            }
        };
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
/// A file's size as the seedbox reports it. A missing size is refused
/// rather than taken as 0, which would "finish" an empty file.
fn known_size(shown: &str, size: Option<u64>) -> Result<u64, TransferError> {
    size.ok_or_else(|| {
        err(
            TransferErrorKind::Temporary,
            format!("the seedbox did not report the size of {shown}"),
        )
    })
}

fn safe_child(name: &[u8]) -> bool {
    !name.is_empty() && name != b"." && name != b".." && !name.contains(&b'/') && !name.contains(&0)
}

/// What to fetch: the file itself, or every file under the folder (the
/// local folders are created on the way, empty ones too).
async fn list(
    conn: &Conn,
    disk: &DiskWork,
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
            size: known_size(&shown, attrs.size)?,
            mtime: attrs.mtime,
        }]);
    }
    let mut items = Vec::new();
    let mut dirs = VecDeque::from([(remote.to_vec(), local.to_path_buf())]);
    while let Some((rdir, ldir)) = dirs.pop_front() {
        let shown = String::from_utf8_lossy(&rdir).into_owned();
        let dir = ldir.clone();
        disk.run(move || std::fs::create_dir_all(dir))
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
                let size = known_size(&String::from_utf8_lossy(&r), attrs.size)?;
                items.push(Item {
                    remote: r,
                    local: l,
                    size,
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
///
/// The caller flushes the downloaded data first, and the record itself is
/// written whole before it replaces the old one, so after a crash or power
/// loss the record never claims bytes that didn't reach the disk.
fn save_status(status: &Path, size: u64, missing: &[Span]) -> std::io::Result<()> {
    use std::io::Write;
    let name = status.file_name().unwrap_or_default().to_string_lossy();
    let tmp = status.with_file_name(format!(".seedsync-tmp-{name}"));
    let mut out = std::fs::File::create(&tmp)?;
    out.write_all(format_status(size, missing).as_bytes())?;
    out.sync_all()?;
    drop(out);
    std::fs::rename(&tmp, status)?;
    // The rename itself survives a crash only once the folder is synced.
    match status.parent().map(|d| std::fs::File::open(d)?.sync_all()) {
        Some(Err(e)) if is_io_error(&e) => Err(e),
        // Some file systems can't sync a folder. The older record is still
        // right if this one doesn't survive.
        Some(Err(e)) => {
            debug!(error = %e, "could not sync the folder of the progress file");
            Ok(())
        }
        _ => Ok(()),
    }
}

const EIO: i32 = 5;

/// True if the disk itself failed, as opposed to a full disk, permissions or
/// something the file system doesn't support.
fn is_io_error(e: &std::io::Error) -> bool {
    e.raw_os_error() == Some(EIO)
}

/// Which seedbox file a partial download belongs to: its size and date.
/// Saved next to the partial file, so a resume never mixes bytes of two
/// different files that happen to share a name (or a length).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Source {
    size: u64,
    mtime: Option<u32>,
}

impl Source {
    fn record(&self) -> String {
        let mtime = self.mtime.map_or_else(|| "-".to_owned(), |t| t.to_string());
        format!("seedsync-source 1\nsize={}\nmtime={mtime}\n", self.size)
    }
}

/// Saves the source record atomically.
fn save_source(path: &Path, source: Source) -> std::io::Result<()> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    std::fs::write(&tmp, source.record())?;
    std::fs::rename(&tmp, path)
}

fn remove_if_there(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// What to do with what is already on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Resume {
    /// Ranges still to fetch.
    missing: Vec<Span>,
    /// Throw away what is on disk first.
    restart: bool,
    /// What is on disk is known to come from this seedbox file (its saved
    /// source matches, or its date does for a complete file). When false
    /// and something is kept, the kept bytes are compared with the seedbox
    /// before carrying on.
    trusted: bool,
}

/// Works out what is missing from what is on disk, like `pget -c`, but only
/// keeps bytes that belong to the same seedbox file: a saved source record
/// for another size or date starts over.
fn resume_point(part: &Path, status: &Path, source: Source) -> std::io::Result<Resume> {
    let size = source.size;
    let whole = || {
        vec![Span {
            pos: 0,
            limit: size,
        }]
    };
    let restart = || Resume {
        missing: whole(),
        restart: true,
        trusted: true,
    };
    let meta = match std::fs::metadata(part) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Resume {
                missing: whole(),
                restart: false,
                trusted: true,
            });
        }
        Err(e) => return Err(e),
    };
    let len = meta.len();
    let saved = match std::fs::read_to_string(source_path(part)) {
        Ok(text) => Some(text == source.record()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };
    if saved == Some(false) {
        // Recorded for another version of the file.
        return Ok(restart());
    }
    let trusted = saved == Some(true);
    if let Ok(text) = std::fs::read_to_string(status) {
        if let Some((s, missing)) = parse_status(&text)
            && s == size
        {
            return Ok(Resume {
                missing,
                restart: false,
                trusted,
            });
        }
        // A status file for another size: the seedbox file changed.
        return Ok(restart());
    }
    // No status file: lftp may have left gaps behind the end (see
    // `partial`), so only the part before the first gap counts as done.
    let len = if len > 0 && len <= size {
        crate::partial::solid_prefix(&std::fs::File::open(part)?, len)?
    } else {
        len
    };
    Ok(match len.cmp(&size) {
        std::cmp::Ordering::Less => Resume {
            missing: vec![Span {
                pos: len,
                limit: size,
            }],
            restart: false,
            trusted,
        },
        std::cmp::Ordering::Equal => {
            // A finished file gets the seedbox's date.
            let same_date = source.mtime.is_some_and(|t| {
                meta.modified()
                    .ok()
                    .and_then(|m| m.duration_since(UNIX_EPOCH).ok())
                    .is_some_and(|d| d.as_secs() == u64::from(t))
            });
            Resume {
                missing: Vec::new(),
                restart: false,
                trusted: trusted || same_date,
            }
        }
        std::cmp::Ordering::Greater => restart(),
    })
}

/// The ranges of `[0, size)` that are already downloaded.
fn done_ranges(size: u64, missing: &[Span]) -> Vec<Span> {
    let mut done = Vec::new();
    let mut pos = 0;
    for m in missing {
        if m.pos > pos {
            done.push(Span { pos, limit: m.pos });
        }
        pos = pos.max(m.limit);
    }
    if pos < size {
        done.push(Span { pos, limit: size });
    }
    done
}

/// Up to four sample ranges of at most `block` bytes from the downloaded
/// ranges: the start and end of the first and of the last one.
fn samples(done: &[Span], block: u64) -> Vec<Span> {
    let mut out: Vec<Span> = Vec::new();
    let ends = match done {
        [] => return out,
        [only] => vec![*only],
        [first, .., last] => vec![*first, *last],
    };
    for r in ends {
        for s in [
            Span {
                pos: r.pos,
                limit: r.limit.min(r.pos + block),
            },
            Span {
                pos: r.limit.saturating_sub(block).max(r.pos),
                limit: r.limit,
            },
        ] {
            if s.left() > 0 && !out.contains(&s) {
                out.push(s);
            }
        }
    }
    out
}

/// Compares sample ranges of the partial file with the seedbox file. Used
/// when a partial file has no source record (lftp made it, or an older
/// SeedSync), so a resume is still tied to the right file's bytes.
async fn same_bytes(
    pool: &Arc<Pool>,
    item: &Item,
    part: &Path,
    ranges: &[Span],
    stop: &watch::Receiver<bool>,
) -> Result<bool, TransferError> {
    let _permit = pool.permit().await?;
    let mut attempt = 0;
    loop {
        let conn = connect_with_retries(pool, stop).await?;
        let result = compare_samples(&conn, item, part, ranges).await;
        if !retry_on_new_conn(pool, conn, &result, &mut attempt, stop).await? {
            return result;
        }
    }
}

/// After a check on a pooled connection: gives a working connection back,
/// and closes a broken one and says whether to try again on a new one
/// (with backoff). A connection that the seedbox or the network dropped,
/// such as an idle one left in the pool, must not fail the download.
async fn retry_on_new_conn<T>(
    pool: &Pool,
    conn: Conn,
    result: &Result<T, TransferError>,
    attempt: &mut u32,
    stop: &watch::Receiver<bool>,
) -> Result<bool, TransferError> {
    match result {
        Ok(_) => {
            pool.put_back(conn);
            Ok(false)
        }
        Err(e) => {
            conn.close().await;
            if is_fatal(e) || *attempt >= pool.config.max_retries {
                return Ok(false);
            }
            debug!(error = %e, attempt = *attempt, "connection lost; checking again on a new one");
            backoff(&pool.config, *attempt, stop).await?;
            *attempt += 1;
            Ok(true)
        }
    }
}

async fn compare_samples(
    conn: &Conn,
    item: &Item,
    part: &Path,
    ranges: &[Span],
) -> Result<bool, TransferError> {
    let shown = String::from_utf8_lossy(&item.remote).into_owned();
    {
        let handle = conn
            .sftp
            .open(
                item.remote.as_slice(),
                OpenFlags::READ,
                FileAttributes::empty(),
            )
            .await
            .map_err(|e| from_sftp(&shown, &e))?
            .handle;
        let mut same = true;
        let mut outcome = Ok(());
        for r in ranges {
            let mut remote = Vec::with_capacity(r.left() as usize);
            while (remote.len() as u64) < r.left() {
                let offset = r.pos + remote.len() as u64;
                let want = (r.left() - remote.len() as u64).min(u64::from(conn.read_len)) as u32;
                match conn.sftp.read(handle.clone(), offset, want).await {
                    Ok(d) if !d.data.is_empty() => remote.extend_from_slice(&d.data),
                    // The seedbox file is shorter than the range: different.
                    Ok(_) => break,
                    Err(SftpError::Status(s)) if s.status_code == StatusCode::Eof => break,
                    Err(e) => {
                        outcome = Err(from_sftp(&shown, &e));
                        break;
                    }
                }
            }
            if outcome.is_err() {
                break;
            }
            let (path, pos, len) = (part.to_owned(), r.pos, r.left() as usize);
            let local = blocking(move || {
                let f = std::fs::File::open(&path)?;
                let mut buf = vec![0u8; len];
                f.read_exact_at(&mut buf, pos)?;
                Ok(buf)
            })
            .await;
            if local.ok().as_deref() != Some(remote.as_slice()) {
                same = false;
                break;
            }
        }
        let _ = conn.sftp.close(handle).await;
        outcome.map(|()| same)
    }
}

/// Checks that the seedbox file is still the one this download started
/// from, right before the download is finished off.
async fn still_same_source(
    pool: &Arc<Pool>,
    item: &Item,
    stop: &watch::Receiver<bool>,
) -> Result<bool, TransferError> {
    let shown = String::from_utf8_lossy(&item.remote).into_owned();
    let _permit = pool.permit().await?;
    let mut attempt = 0;
    loop {
        let conn = connect_with_retries(pool, stop).await?;
        let result = conn
            .sftp
            .stat(item.remote.as_slice())
            .await
            .map_err(|e| from_sftp(&shown, &e));
        if !retry_on_new_conn(pool, conn, &result, &mut attempt, stop).await? {
            let attrs = result?.attrs;
            return Ok(attrs.size == Some(item.size)
                && (item.mtime.is_none() || attrs.mtime == item.mtime));
        }
    }
}

async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> std::io::Result<T> + Send + 'static,
) -> std::io::Result<T> {
    tokio::task::spawn_blocking(f)
        .await
        .unwrap_or_else(|e| Err(std::io::Error::other(e)))
}

/// The disk work of one job, so that the end of the job can wait for it.
/// Dropping a future doesn't stop a write or flush that already runs on a
/// blocking thread.
#[derive(Debug)]
struct DiskWork {
    running: Arc<Semaphore>,
    /// Room for data written but not flushed yet, in KiB; see [`Unflushed`].
    room: Arc<Semaphore>,
}

impl DiskWork {
    /// Far more than the job's tasks ever run at once.
    const SLOTS: u32 = 1 << 16;

    /// Most data a job may have written but not flushed. When the network is
    /// faster than the disk, each flush would otherwise leave more behind for
    /// the next one, up to a good part of the memory, and Stop and the end of
    /// the download would wait minutes for it.
    const MAX_UNFLUSHED_KIB: usize = 256 * 1024;

    fn new() -> Self {
        Self::with_room(Self::MAX_UNFLUSHED_KIB)
    }

    fn with_room(kib: usize) -> Self {
        Self {
            running: Arc::new(Semaphore::new(Self::SLOTS as usize)),
            room: Arc::new(Semaphore::new(kib)),
        }
    }

    /// Runs `f` on a blocking thread. Refused once the job has ended.
    async fn run<T: Send + 'static>(
        &self,
        f: impl FnOnce() -> std::io::Result<T> + Send + 'static,
    ) -> std::io::Result<T> {
        let slot = self
            .running
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| std::io::Error::other("the download has ended"))?;
        blocking(move || {
            let result = f();
            drop(slot);
            result
        })
        .await
    }

    /// Waits for everything still running and refuses anything new.
    async fn finish(&self) {
        let _all = self.running.acquire_many(Self::SLOTS).await;
        self.running.close();
    }
}

/// One file's share of the job's room for unflushed data.
#[derive(Debug)]
struct Unflushed {
    room: Arc<Semaphore>,
    kib: AtomicUsize,
    /// Told when there is enough for a flush before the next tick.
    enough: Notify,
}

impl Unflushed {
    /// Big enough that a hard disk isn't kept seeking between small writes.
    const FLUSH_AT_KIB: usize = 64 * 1024;

    fn new(disk: &DiskWork) -> Self {
        Self {
            room: disk.room.clone(),
            kib: AtomicUsize::new(0),
            enough: Notify::new(),
        }
    }

    /// Waits for room to write `bytes`. Dropping the result gives it back.
    async fn reserve(&self, bytes: usize) -> std::io::Result<OwnedSemaphorePermit> {
        let kib = u32::try_from(bytes.div_ceil(1024)).unwrap_or(u32::MAX);
        self.room
            .clone()
            .acquire_many_owned(kib)
            .await
            .map_err(std::io::Error::other)
    }

    /// The reserved bytes are written: they take up room until a flush.
    fn written(&self, reserved: OwnedSemaphorePermit) {
        let kib = reserved.num_permits();
        reserved.forget();
        let before = self.kib.fetch_add(kib, Ordering::SeqCst);
        if before < Self::FLUSH_AT_KIB && before + kib >= Self::FLUSH_AT_KIB {
            self.enough.notify_one();
        }
    }

    /// Runs `flush` and gives back the room of what was written before it.
    fn flushed<T>(&self, flush: impl FnOnce() -> T) -> T {
        let kib = self.kib.swap(0, Ordering::SeqCst);
        let result = flush();
        self.room.add_permits(kib);
        result
    }
}

impl Drop for Unflushed {
    fn drop(&mut self) {
        self.room.add_permits(self.kib.load(Ordering::SeqCst));
    }
}

/// Saves how far a download is, flushing its data to disk first.
///
/// Flushing while the download runs matters for speed too: left to the end,
/// the whole file can still be in memory then, and the disk only starts
/// working when the network is done.
#[derive(Debug)]
struct Checkpoint {
    file: Arc<std::fs::File>,
    status: PathBuf,
    size: u64,
    /// The error of a failed flush. Linux reports a lost write only once per
    /// open file, so later flushes of it would wrongly succeed.
    failed: Mutex<Option<i32>>,
    unflushed: Arc<Unflushed>,
    /// A record that can't be saved is reported once, not every second.
    warned: AtomicBool,
}

impl Checkpoint {
    /// Flushes the data written so far. After one failure, always fails.
    fn flush(&self) -> std::io::Result<()> {
        let mut failed = self
            .failed
            .lock()
            .map_err(|_| std::io::Error::other("internal lock poisoned"))?;
        if let Some(code) = *failed {
            return Err(std::io::Error::from_raw_os_error(code));
        }
        self.unflushed
            .flushed(|| self.file.sync_data())
            .inspect_err(|e| *failed = Some(e.raw_os_error().unwrap_or(EIO)))
    }

    /// Records `missing`, which must have been read before this call so that
    /// everything it leaves out is covered by the flush. Fails when the disk
    /// does; the last good record then stays.
    fn save(&self, missing: &[Span]) -> std::io::Result<()> {
        self.flush()?;
        match save_status(&self.status, self.size, missing) {
            Err(e) if is_io_error(&e) => Err(e),
            Err(e) => {
                // The older record is still right, only less far.
                if !self.warned.swap(true, Ordering::Relaxed) {
                    warn!(file = %self.status.display(), error = %e, "can't save the download's progress; a restart would fetch more again");
                }
                Ok(())
            }
            Ok(()) => Ok(()),
        }
    }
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

    // Already here and complete (temp mode: under the final name), with
    // the seedbox's date that a finished download gets.
    if use_temp
        && let Ok(m) = tokio::fs::metadata(&item.local).await
        && m.len() == size
        && item.mtime.is_none_or(|t| {
            m.modified()
                .ok()
                .and_then(|m| m.duration_since(UNIX_EPOCH).ok())
                .is_some_and(|d| d.as_secs() == u64::from(t))
        })
        && !tokio::fs::try_exists(&status).await.unwrap_or(false)
    {
        return Ok(());
    }

    let source = Source {
        size,
        mtime: item.mtime,
    };
    let source_file = source_path(&part);
    let (part2, status2) = (part.clone(), status.clone());
    let Resume {
        mut missing,
        mut restart,
        trusted,
    } = pool
        .disk
        .run(move || resume_point(&part2, &status2, source))
        .await
        .map_err(|e| from_local(&part, &e))?;
    missing.retain(|s| s.left() > 0);
    if !restart && !trusted {
        let check = samples(&done_ranges(size, &missing), SAMPLE_BYTES);
        if !check.is_empty() && !same_bytes(pool, item, &part, &check, &stop).await? {
            warn!(file = %shown, "the partial file doesn't match the seedbox's; starting it again");
            restart = true;
            missing = vec![Span {
                pos: 0,
                limit: size,
            }];
            missing.retain(|s| s.left() > 0);
        }
    }
    let (part2, status2, source2) = (part.clone(), status.clone(), source_file.clone());
    let file = pool
        .disk
        .run(move || {
            let f = std::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(false)
                .open(&part2)?;
            if restart {
                f.set_len(0)?;
                remove_if_there(&status2)?;
            }
            if !missing.is_empty() {
                // Recorded before any byte is written, so a resume can always
                // tell which seedbox file these bytes came from.
                save_source(&source2, source)?;
                f.sync_data()?;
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
            unflushed: Arc::new(Unflushed::new(&pool.disk)),
            in_flight: pool.config.reads_in_flight.max(1),
        });

        // Flush and save progress regularly, so the UI and a restart see it.
        // Ends early only when a flush fails.
        let checkpoint = Arc::new(Checkpoint {
            file: file.clone(),
            status: status.clone(),
            size,
            failed: Mutex::new(None),
            unflushed: ctx.unflushed.clone(),
            warned: AtomicBool::new(false),
        });
        let (saver_stop, mut saver_rx) = watch::channel(false);
        let mut saver = {
            let (pool, plan, checkpoint) = (pool.clone(), plan.clone(), checkpoint.clone());
            let every = pool.config.status_every;
            tokio::spawn(async move {
                let mut tick = tokio::time::interval(every);
                // A flush may take longer than a tick: wait a full one after
                // it instead of catching up in a burst.
                tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
                tick.tick().await;
                loop {
                    tokio::select! {
                        _ = tick.tick() => {}
                        _ = checkpoint.unflushed.enough.notified() => {}
                        _ = saver_rx.changed() => return Ok(()),
                    }
                    let missing = plan.lock().map(|p| p.missing()).unwrap_or_default();
                    if missing.is_empty() {
                        return Ok(());
                    }
                    let checkpoint = checkpoint.clone();
                    pool.disk.run(move || checkpoint.save(&missing)).await?;
                }
            })
        };

        let mut set = JoinSet::new();
        for slot in 0..workers {
            let (pool, ctx, stop) = (pool.clone(), ctx.clone(), stop.clone());
            set.spawn(async move { worker(&pool, &ctx, slot, stop).await });
        }
        let mut result = Ok(());
        let mut flushed: Option<std::io::Result<()>> = None;
        loop {
            let done = tokio::select! {
                done = set.join_next() => done,
                r = &mut saver, if flushed.is_none() => {
                    let r = r.unwrap_or_else(|e| Err(std::io::Error::other(e)));
                    if r.is_err() {
                        // Data was lost on its way to the disk: more of it
                        // won't help.
                        set.abort_all();
                    }
                    flushed = Some(r);
                    continue;
                }
            };
            let Some(done) = done else { break };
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
        let flushed = match flushed {
            Some(r) => r,
            None => saver
                .await
                .unwrap_or_else(|e| Err(std::io::Error::other(e))),
        };
        // The last good record stays, so a retry fetches again whatever may
        // not have reached the disk.
        flushed.map_err(|e| from_local(&part, &e))?;

        let missing = plan.lock().map(|p| p.missing()).unwrap_or_default();
        // An error the user has to know about counts even if another
        // connection fetched that part again before it was told to stop.
        let fatal = result.as_ref().is_err_and(is_fatal);
        let arrived = missing.is_empty();
        // Flushed also when everything arrived: the check below may wait for
        // a connection, and other files may be waiting for this one's room.
        let saved = pool
            .disk
            .run(move || {
                if arrived {
                    checkpoint.flush()
                } else {
                    checkpoint.save(&missing)
                }
            })
            .await
            .map_err(|e| from_local(&part, &e));
        if fatal {
            return result;
        }
        saved?;
        if !arrived {
            return Err(result.err().unwrap_or_else(|| {
                err(
                    TransferErrorKind::Temporary,
                    format!("{shown}: every connection gave up before the end"),
                )
            }));
        }
        // Connections lost after everything arrived don't matter.
    }

    // The seedbox file must still be the one these bytes came from: if it
    // was replaced or changed while downloading, start again.
    if !still_same_source(pool, item, &stop).await? {
        let source_file = source_file.clone();
        let _ = pool.disk.run(move || remove_if_there(&source_file)).await;
        return Err(err(
            TransferErrorKind::Temporary,
            format!("{shown} changed on the seedbox while downloading; it will be fetched again"),
        ));
    }

    // Complete: exact size, no status file, the seedbox's date, final name.
    let (local, mtime) = (item.local.clone(), item.mtime);
    pool.disk
        .run(move || {
            file.set_len(size)?;
            if let Some(t) = mtime {
                let _ = file.set_modified(UNIX_EPOCH + Duration::from_secs(u64::from(t)));
            }
            file.sync_all()?;
            drop(file);
            remove_if_there(&status)?;
            if use_temp {
                std::fs::rename(&part, &local)?;
            }
            remove_if_there(&source_file)?;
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
    unflushed: Arc<Unflushed>,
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
    let _permit = pool.permit().await?;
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
        match fetch_span(&c, &pool.disk, ctx, slot).await {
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
async fn fetch_span(
    conn: &Conn,
    disk: &DiskWork,
    ctx: &FileCtx,
    slot: usize,
) -> Result<(), TransferError> {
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
    let result = fetch_open(conn, disk, ctx, slot, &handle).await;
    let _ = sftp.close(handle).await;
    result
}

async fn fetch_open(
    conn: &Conn,
    disk: &DiskWork,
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
            let room = ctx.unflushed.reserve(keep).await;
            let room = room.map_err(|e| from_local(&path, &e))?;
            let unflushed = ctx.unflushed.clone();
            disk.run(move || {
                file.write_all_at(&data, offset)?;
                unflushed.written(room);
                Ok(())
            })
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

    #[tokio::test]
    async fn the_end_of_a_job_waits_for_disk_work_and_refuses_more() {
        let disk = Arc::new(DiskWork::new());
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (started_tx, started) = tokio::sync::oneshot::channel();
        let task = {
            let (disk, done) = (disk.clone(), done.clone());
            tokio::spawn(async move {
                disk.run(move || {
                    let _ = started_tx.send(());
                    std::thread::sleep(Duration::from_millis(300));
                    done.store(true, std::sync::atomic::Ordering::SeqCst);
                    Ok(())
                })
                .await
            })
        };
        started.await.unwrap();
        // As when Stop drops the download while a flush runs.
        task.abort();
        disk.finish().await;
        assert!(done.load(std::sync::atomic::Ordering::SeqCst));
        assert!(disk.run(|| Ok(())).await.is_err());
    }

    #[tokio::test]
    async fn unflushed_data_is_capped_and_a_flush_makes_room() {
        let disk = DiskWork::with_room(100);
        let (a, b) = (Unflushed::new(&disk), Unflushed::new(&disk));
        a.written(a.reserve(60 * 1024).await.unwrap());
        // Rounded up to 1 KiB: 39 left.
        b.written(b.reserve(1).await.unwrap());
        let wait = Duration::from_millis(50);
        assert!(
            tokio::time::timeout(wait, b.reserve(40 * 1024))
                .await
                .is_err(),
            "wrote past the cap"
        );
        // A write that failed gives its room back.
        drop(b.reserve(39 * 1024).await.unwrap());
        a.flushed(|| ());
        b.written(b.reserve(99 * 1024).await.unwrap());
        assert_eq!(disk.room.available_permits(), 0);
        // So does a file that ends without a flush.
        drop(b);
        assert_eq!(disk.room.available_permits(), 100);
    }

    #[test]
    fn disk_errors_end_the_download() {
        let e = from_local(Path::new("/d/f"), &std::io::Error::from_raw_os_error(EIO));
        assert_eq!(e.kind, TransferErrorKind::LocalDisk);
        assert!(is_fatal(&e));
        assert!(e.message.starts_with("disk error on /d/f: "), "{e}");
    }

    #[test]
    fn a_failed_flush_keeps_the_last_good_record_and_stays_failed() {
        let dir = tempfile::tempdir().unwrap();
        let status = dir.path().join("f.lftp-pget-status");
        let path = dir.path().join("f");
        let checkpoint = |file: std::fs::File| Checkpoint {
            file: Arc::new(file),
            status: status.clone(),
            size: 100,
            failed: Mutex::new(None),
            unflushed: Arc::new(Unflushed::new(&DiskWork::new())),
            warned: AtomicBool::new(false),
        };
        let good = checkpoint(std::fs::File::create(&path).unwrap());
        good.save(&[span(40, 100)]).unwrap();
        let recorded = std::fs::read_to_string(&status).unwrap();
        // /dev/null can't be flushed (EINVAL).
        let bad = checkpoint(std::fs::File::create("/dev/null").unwrap());
        assert!(bad.save(&[span(80, 100)]).is_err());
        assert_eq!(std::fs::read_to_string(&status).unwrap(), recorded);
        // Linux forgets the error once it was reported; the record must not.
        let bad = Checkpoint {
            file: good.file.clone(),
            ..bad
        };
        assert!(bad.save(&[span(80, 100)]).is_err());
        assert_eq!(std::fs::read_to_string(&status).unwrap(), recorded);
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

    fn resume(missing: Vec<Span>, restart: bool, trusted: bool) -> Resume {
        Resume {
            missing,
            restart,
            trusted,
        }
    }

    #[test]
    fn resume_matches_pget_c() {
        let dir = tempfile::tempdir().unwrap();
        let part = dir.path().join("f");
        let status = dir.path().join("f.lftp-pget-status");
        let src = |size| Source { size, mtime: None };
        // Nothing yet.
        assert_eq!(
            resume_point(&part, &status, src(10)).unwrap(),
            resume(vec![span(0, 10)], false, true)
        );
        // A plain partial file continues at its end, once its bytes are
        // checked (no source record).
        std::fs::write(&part, [0; 4]).unwrap();
        assert_eq!(
            resume_point(&part, &status, src(10)).unwrap(),
            resume(vec![span(4, 10)], false, false)
        );
        // Complete (no date to go by, so checked too).
        assert_eq!(
            resume_point(&part, &status, src(4)).unwrap(),
            resume(vec![], false, false)
        );
        // Bigger than the seedbox's: start over.
        assert_eq!(
            resume_point(&part, &status, src(3)).unwrap(),
            resume(vec![span(0, 3)], true, true)
        );
        // The status file wins.
        std::fs::write(
            &status,
            "size=10\n0.pos=2\n0.limit=5\n1.pos=7\n1.limit=10\n",
        )
        .unwrap();
        assert_eq!(
            resume_point(&part, &status, src(10)).unwrap(),
            resume(vec![span(2, 5), span(7, 10)], false, false)
        );
        // A status file for another size means the file changed.
        assert_eq!(
            resume_point(&part, &status, src(12)).unwrap(),
            resume(vec![span(0, 12)], true, true)
        );
    }

    /// Review finding 3: a resume is tied to the seedbox file's size and
    /// date, not just the byte count.
    #[test]
    fn resume_needs_the_same_source() {
        let dir = tempfile::tempdir().unwrap();
        let part = dir.path().join("f");
        let status = dir.path().join("f.lftp-pget-status");
        let v1 = Source {
            size: 10,
            mtime: Some(1_000),
        };
        std::fs::write(&part, [7; 4]).unwrap();
        std::fs::write(&status, "size=10\n0.pos=4\n0.limit=10\n").unwrap();
        save_source(&source_path(&part), v1).unwrap();
        // Same file: carry on, trusted.
        assert_eq!(
            resume_point(&part, &status, v1).unwrap(),
            resume(vec![span(4, 10)], false, true)
        );
        // Same size, new date (replaced on the seedbox): start over.
        let v2 = Source {
            size: 10,
            mtime: Some(2_000),
        };
        assert_eq!(
            resume_point(&part, &status, v2).unwrap(),
            resume(vec![span(0, 10)], true, true)
        );
        // A complete file with the seedbox's date is trusted without a record.
        std::fs::remove_file(source_path(&part)).unwrap();
        std::fs::remove_file(&status).unwrap();
        std::fs::write(&part, [7; 10]).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&part)
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::from_secs(1_000))
            .unwrap();
        assert_eq!(
            resume_point(&part, &status, v1).unwrap(),
            resume(vec![], false, true)
        );
        assert_eq!(
            resume_point(&part, &status, v2).unwrap(),
            resume(vec![], false, false)
        );
        // The record is hidden from scans like the status file.
        let name = source_path(&part);
        let name = name.file_name().unwrap().to_string_lossy();
        assert!(
            name.starts_with('.') && name.ends_with(LFTP_STATUS_SUFFIX),
            "{name}"
        );
    }

    #[test]
    fn done_ranges_and_samples() {
        assert_eq!(done_ranges(10, &[span(0, 10)]), vec![]);
        assert_eq!(done_ranges(10, &[]), vec![span(0, 10)]);
        assert_eq!(
            done_ranges(10, &[span(2, 5), span(7, 9)]),
            vec![span(0, 2), span(5, 7), span(9, 10)]
        );
        assert_eq!(samples(&[], 4), vec![]);
        assert_eq!(samples(&[span(0, 3)], 4), vec![span(0, 3)]);
        assert_eq!(samples(&[span(0, 100)], 4), vec![span(0, 4), span(96, 100)]);
        assert_eq!(
            samples(&[span(0, 10), span(20, 30), span(50, 60)], 4),
            vec![span(0, 4), span(6, 10), span(50, 54), span(56, 60)]
        );
    }

    #[test]
    fn lftp_partial_with_gaps_and_no_status_resumes_before_the_first_gap() {
        use std::os::unix::fs::FileExt;
        let dir = tempfile::tempdir().unwrap();
        let part = dir.path().join("f");
        let status = dir.path().join("f.lftp-pget-status");
        let mib = 1024 * 1024;
        let f = std::fs::File::create(&part).unwrap();
        f.write_all_at(&vec![1u8; 200_000], 0).unwrap();
        f.write_all_at(&vec![2u8; 300_000], 6 * mib).unwrap();
        f.set_len(12 * mib).unwrap();
        let r = resume_point(
            &part,
            &status,
            Source {
                size: 12 * mib,
                mtime: None,
            },
        )
        .unwrap();
        assert!(!r.restart);
        let missing = r.missing;
        assert_eq!(missing.len(), 1);
        assert!(missing[0].pos <= 200_000, "{missing:?}");
        assert_eq!(missing[0].limit, 12 * mib);
    }

    #[test]
    fn a_missing_size_is_refused_not_taken_as_zero() {
        assert_eq!(known_size("f", Some(0)).unwrap(), 0);
        let e = known_size("f", None).unwrap_err();
        assert_eq!(e.kind, TransferErrorKind::Temporary);
        assert!(e.message.contains("did not report the size of f"), "{e}");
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
