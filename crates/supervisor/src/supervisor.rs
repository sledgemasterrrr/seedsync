//! The supervisor: one task that owns all state and decides what runs.
//!
//! Scans and downloads run in their own tasks and report back through a
//! channel, so the supervisor never waits on the network and the UI always
//! gets a fresh [`Snapshot`]. Every failure is sorted into a class with a
//! fixed response (see the reliability table in the plan): retry with
//! backoff, pause until fixed, or drop the job, and the user always sees
//! which one happened and how to fix it.

use crate::backend::{BackendFactory, Listing, PinnedHostKey, RemoteLister, Unpacker};
use crate::naming;
use crate::problem::{FixAction, Problem, ProblemId};
use crate::snapshot::{
    Activity, ExtractView, Notice, PreviouslyDownloaded, QueueView, RemoteState, Snapshot,
};
use crate::{fetch, verify};
use seedsync_core::autoqueue::{DownloadHistory, decide};
use seedsync_core::model::{ActiveTransfer, ModelInputs, build_model};
use seedsync_core::{
    AutoQueuePattern, Backoff, CheckedCopy, Command, FileState, ModelFile, Phase, ScannedFile,
    Settings,
};
use seedsync_extract::ExtractError;
use seedsync_remote::{ErrorClass, LocalScanner, RemoteError};
use seedsync_store::{FileList, QueueEntry, Store};
use seedsync_transfer::{
    Engine, StopHandle, Transfer, TransferError, TransferErrorKind, TransferJob, progress,
};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::Instant;
use tracing::{error, info, warn};

/// Store key for the pinned seedbox host key.
pub const HOST_KEY: &str = "remote_host_key";
/// Store key for the pinned seedbox public key (OpenSSH line), which lftp's
/// ssh is given so it checks the same identity.
pub const HOST_PUBLIC_KEY: &str = "remote_host_public_key";

/// Store key: the web UI password's Argon2id hash.
pub const WEB_PASSWORD_HASH: &str = "web_password_hash";

/// Store key: set while the web UI password is the one generated on first
/// start (the UI asks for a new one).
pub const WEB_PASSWORD_TEMPORARY: &str = "web_password_temporary";

/// Timings that are not in the settings file.
#[derive(Debug, Clone)]
pub struct SupervisorConfig {
    /// A download with no new bytes for this long is restarted.
    pub stall_timeout: Duration,
    /// How often to check free space while paused for a full disk.
    pub disk_recheck: Duration,
    /// How long to wait before trying a refused login or a missing folder
    /// again on its own (settings changes and Retry now try at once).
    pub problem_retry: Duration,
    /// Waits between retries of temporary failures.
    pub backoff: Backoff,
    /// Failed attempts in a row before a download is shown as a problem.
    pub attempts_before_problem: u32,
    /// How often the supervisor checks its timers.
    pub tick: Duration,
}

impl Default for SupervisorConfig {
    fn default() -> Self {
        Self {
            stall_timeout: Duration::from_secs(120),
            disk_recheck: Duration::from_secs(30),
            problem_retry: Duration::from_secs(15 * 60),
            backoff: Backoff::default(),
            attempts_before_problem: 3,
            tick: Duration::from_millis(100),
        }
    }
}

type Reply<T = ()> = oneshot::Sender<Result<T, String>>;

/// Requests from the web API.
#[derive(Debug)]
enum Request {
    Command {
        name: String,
        command: Command,
        reply: Reply,
    },
    DownloadAgain {
        name: String,
        reply: Reply,
    },
    SetRedownloadAllowed {
        name: String,
        allowed: bool,
        reply: Reply,
    },
    Fix {
        action: FixAction,
        reply: Reply,
    },
    UpdateSettings {
        settings: Box<Settings>,
        reply: Reply,
    },
    GetSettings {
        reply: oneshot::Sender<Settings>,
    },
    GetPin {
        reply: oneshot::Sender<PinnedHostKey>,
    },
    SaveWebPassword {
        hash: String,
        reply: Reply,
    },
    AddPattern {
        pattern: AutoQueuePattern,
        reply: Reply,
    },
    RemovePattern {
        pattern: AutoQueuePattern,
        reply: Reply,
    },
    Shutdown {
        reply: oneshot::Sender<()>,
    },
}

/// Talks to a running supervisor. Cheap to clone.
#[derive(Debug, Clone)]
pub struct SupervisorHandle {
    tx: mpsc::Sender<Request>,
    snapshot: watch::Receiver<Arc<Snapshot>>,
}

const GONE: &str = "SeedSync is shutting down";

impl SupervisorHandle {
    async fn ask(&self, make: impl FnOnce(Reply) -> Request) -> Result<(), String> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(make(reply))
            .await
            .map_err(|_| GONE.to_owned())?;
        rx.await.map_err(|_| GONE.to_owned())?
    }

    /// Runs a file command (queue, stop, extract, delete).
    pub async fn command(&self, name: &str, command: Command) -> Result<(), String> {
        let name = name.to_owned();
        self.ask(|reply| Request::Command {
            name,
            command,
            reply,
        })
        .await
    }

    /// Downloads a previously downloaded file again, even with protection on.
    pub async fn download_again(&self, name: &str) -> Result<(), String> {
        let name = name.to_owned();
        self.ask(|reply| Request::DownloadAgain { name, reply })
            .await
    }

    /// Turns re-download protection off (`allowed`) or on for one name.
    pub async fn set_redownload_allowed(&self, name: &str, allowed: bool) -> Result<(), String> {
        let name = name.to_owned();
        self.ask(|reply| Request::SetRedownloadAllowed {
            name,
            allowed,
            reply,
        })
        .await
    }

    /// Runs a fix button.
    pub async fn fix(&self, action: FixAction) -> Result<(), String> {
        self.ask(|reply| Request::Fix { action, reply }).await
    }

    /// Saves new settings and applies them.
    pub async fn update_settings(&self, settings: Settings) -> Result<(), String> {
        self.ask(|reply| Request::UpdateSettings {
            settings: Box::new(settings),
            reply,
        })
        .await
    }

    /// The settings in use.
    pub async fn settings(&self) -> Result<Settings, String> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(Request::GetSettings { reply })
            .await
            .map_err(|_| GONE.to_owned())?;
        rx.await.map_err(|_| GONE.to_owned())
    }

    /// Saves a new web UI password hash (no longer the generated one).
    pub async fn save_web_password(&self, hash: String) -> Result<(), String> {
        self.ask(|reply| Request::SaveWebPassword { hash, reply })
            .await
    }

    /// The seedbox identity pinned so far (empty before the first scan).
    pub async fn pinned_host_key(&self) -> Result<PinnedHostKey, String> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(Request::GetPin { reply })
            .await
            .map_err(|_| GONE.to_owned())?;
        rx.await.map_err(|_| GONE.to_owned())
    }

    /// True while the supervisor is running.
    pub fn is_alive(&self) -> bool {
        !self.tx.is_closed()
    }

    /// Adds an auto-queue pattern.
    pub async fn add_pattern(&self, pattern: AutoQueuePattern) -> Result<(), String> {
        self.ask(|reply| Request::AddPattern { pattern, reply })
            .await
    }

    /// Removes an auto-queue pattern.
    pub async fn remove_pattern(&self, pattern: AutoQueuePattern) -> Result<(), String> {
        self.ask(|reply| Request::RemovePattern { pattern, reply })
            .await
    }

    /// The latest snapshot.
    pub fn snapshot(&self) -> Arc<Snapshot> {
        self.snapshot.borrow().clone()
    }

    /// A receiver that wakes on every new snapshot (for the live stream).
    pub fn subscribe(&self) -> watch::Receiver<Arc<Snapshot>> {
        self.snapshot.clone()
    }

    /// Stops every download (keeping what is on disk and the queue) and
    /// ends the supervisor.
    pub async fn shutdown(&self) {
        let (reply, rx) = oneshot::channel();
        if self.tx.send(Request::Shutdown { reply }).await.is_ok() {
            let _ = rx.await;
        }
    }
}

/// Messages from worker tasks back to the supervisor.
enum Event<R> {
    RemoteScanned {
        generation: u64,
        lister: R,
        result: Result<Listing, RemoteError>,
        host_key: Option<String>,
        host_public_key: Option<String>,
    },
    LocalScanned {
        config: u64,
        /// The top-level entries, and the names with an unfinished claim.
        result: Result<(Vec<ScannedFile>, BTreeSet<String>), String>,
    },
    Progress {
        config: u64,
        entries: Vec<(String, Option<ScannedFile>)>,
    },
    Started {
        name: String,
        stop: StopHandle,
        temp_file: bool,
    },
    /// The engine finished; the files are being checked against the seedbox.
    Verifying {
        name: String,
    },
    /// The check is over; the copy is moved into place once `saved` is
    /// answered. `copy` is the check's record, if it matched.
    Placing {
        name: String,
        config: u64,
        copy: Option<CheckedCopy>,
        saved: oneshot::Sender<()>,
    },
    Ended {
        name: String,
        config: u64,
        result: Result<Done, TransferError>,
    },
    /// A Check of a local copy against the seedbox ended.
    CheckEnded {
        name: String,
        config: u64,
        result: Result<verify::Checked, TransferError>,
    },
    ExtractProgress {
        name: String,
        percent: u8,
    },
    ExtractEnded {
        name: String,
        config: u64,
        result: Result<(), ExtractError>,
    },
    Deleted {
        name: String,
        config: u64,
        on_seedbox: bool,
        result: Result<(), String>,
    },
}

#[derive(Debug)]
struct Extracting {
    name: String,
    /// The settings generation it started under.
    config: u64,
    percent: Option<u8>,
    stop: watch::Sender<bool>,
}

#[derive(Debug, Clone)]
struct QueueItem {
    name: String,
    attempts: u32,
    /// Downloads that failed the check or went out of date (saved).
    mismatches: u32,
    retry_at: Option<Instant>,
    last_error: Option<String>,
}

#[derive(Debug)]
struct Running {
    /// The settings generation it started under.
    config: u64,
    /// It writes to a temporary name.
    temp_file: bool,
    stop: Option<StopHandle>,
    stop_reason: Option<StopReason>,
    started: Instant,
    last_bytes: Option<u64>,
    last_progress: Instant,
    speed: Option<u64>,
    /// The engine is done and the files are being compared with the
    /// seedbox: no bytes move, so the stall watchdog leaves it alone.
    /// What it does after the last byte (checking, moving into place).
    phase: Option<Phase>,
    /// The folder the engine writes into: the download folder, or its
    /// fetch folder when something not SeedSync's is in the way.
    dir: PathBuf,
}

/// How a download that finished and was compared with the seedbox ended.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Done {
    /// It matches the seedbox's copy, which was this.
    Checked(CheckedCopy),
    /// It has the right size but could not be compared, for this reason.
    Unchecked(String),
    /// It could not be compared, for this reason, so it was let go and
    /// what was already here kept: nothing new was downloaded.
    Kept(String),
}

/// After this many downloads in a row that don't match the seedbox,
/// SeedSync stops and reports it instead of fetching it forever.
const MAX_MISMATCHES: u32 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StopReason {
    User,
    Stalled,
    Restart,
    Shutdown,
    /// The server or a folder changed; its result no longer applies.
    SettingsChanged,
}

/// Starts the supervisor on the current tokio runtime.
pub fn spawn<F: BackendFactory>(
    store: Store,
    factory: F,
    config: SupervisorConfig,
) -> SupervisorHandle {
    let (tx, rx) = mpsc::channel(64);
    let (snap_tx, snap_rx) = watch::channel(Arc::new(Snapshot::default()));
    let sup = Supervisor::new(store, factory, config, snap_tx);
    tokio::spawn(sup.run(rx));
    SupervisorHandle {
        tx,
        snapshot: snap_rx,
    }
}

struct Supervisor<F: BackendFactory> {
    store: Store,
    factory: F,
    config: SupervisorConfig,
    settings: Settings,
    engine: Arc<F::Engine>,
    lister: Option<F::Lister>,
    generation: u64,
    /// Bumped when the server, login or a folder changes. Every job and
    /// scan carries the generation it started under, and results from an
    /// older one are dropped, so they can't touch the new setup's history,
    /// queue or file lists.
    config_generation: u64,
    /// The seedbox identity in force, kept in memory too so a failed save
    /// never leaves the next connection unpinned.
    pin: PinnedHostKey,
    events_tx: mpsc::Sender<Event<F::Lister>>,
    events_rx: mpsc::Receiver<Event<F::Lister>>,
    snapshot_tx: watch::Sender<Arc<Snapshot>>,

    remote: Option<Vec<ScannedFile>>,
    /// True when the last listing was complete. Queued items are only
    /// dropped for being gone from the seedbox after a complete listing.
    remote_complete: bool,
    local: Vec<ScannedFile>,
    model: Vec<ModelFile>,
    prev_model_for_autoqueue: Vec<ModelFile>,
    history: DownloadHistory,
    extracted: BTreeSet<String>,
    /// Local copies compared with the seedbox and found identical.
    checked: BTreeMap<String, CheckedCopy>,
    /// Names with an unfinished SeedSync claim, from the last local scan.
    unfinished: BTreeSet<String>,
    /// Downloads in a row that didn't match the seedbox, by name.
    /// Local copies being compared with the seedbox on request.
    checking: BTreeSet<String>,
    patterns: Vec<AutoQueuePattern>,

    queue: VecDeque<QueueItem>,
    running: HashMap<String, Running>,
    unpacker: Arc<F::Unpacker>,
    extract_queue: VecDeque<String>,
    extracting: Option<Extracting>,
    /// Last failure per name; auto-extract doesn't retry these.
    extract_errors: BTreeMap<String, String>,
    /// Names that failed only because 7-Zip is missing (retried on Retry now).
    extract_waiting_for_tool: BTreeSet<String>,
    deleting: BTreeSet<String>,
    problems: BTreeMap<ProblemId, Problem>,
    notices: VecDeque<Notice>,
    skips_logged: BTreeSet<String>,

    remote_state: RemoteState,
    remote_failures: u32,
    scanning_remote: bool,
    scanning_local: bool,
    local_scanned: bool,
    measuring: bool,
    next_remote_scan: Instant,
    next_local_scan: Instant,
    next_progress: Instant,
    next_disk_check: Option<Instant>,
    last_remote_scan_at: Option<i64>,
    dirty: bool,
}

/// A partial listing (some entries couldn't be read) keeps every entry of
/// the last listing that it didn't mention, at every depth, so nothing
/// looks deleted from the seedbox, nothing queued is dropped, and a folder
/// that lost an unreadable child never looks complete because of it.
fn merge_partial(previous: Vec<ScannedFile>, fresh: Vec<ScannedFile>) -> Vec<ScannedFile> {
    let mut merged = fresh;
    for old in previous {
        match merged.binary_search_by(|f| f.name.cmp(&old.name)) {
            Err(i) => merged.insert(i, old),
            Ok(i) if merged[i].is_dir && old.is_dir => {
                let cur = &mut merged[i];
                let children = merge_partial(old.children, std::mem::take(&mut cur.children));
                *cur = ScannedFile::dir(std::mem::take(&mut cur.name), cur.modified, children);
            }
            Ok(_) => {}
        }
    }
    merged
}

/// Store key: which seedbox account and folder the saved queue is for.
const QUEUE_FOR: &str = "queue_for";

/// The seedbox account and folder a queued name refers to (no secrets).
fn queue_identity(settings: &Settings) -> String {
    let l = &settings.lftp;
    format!(
        "{}@{}:{}{}",
        l.remote_username, l.remote_address, l.remote_port, l.remote_path
    )
}

/// The saved queue, unless it was saved for another seedbox account or
/// folder: a name there is not the same file here. (A queue saved before
/// this was recorded is kept.)
fn saved_queue(store: &mut Store, settings: &Settings) -> Vec<QueueEntry> {
    let queue = store.queue().unwrap_or_default();
    match store.value(QUEUE_FOR) {
        Ok(Some(saved)) if saved != queue_identity(settings) && !queue.is_empty() => {
            warn!(
                items = queue.len(),
                "the saved queue is for another seedbox or folder; not resuming it"
            );
            if let Err(e) = store.save_queue(&[]) {
                warn!(error = %e, "could not clear the old queue");
            }
            Vec::new()
        }
        _ => queue,
    }
}

/// The seedbox identity saved in the store.
fn pinned_key(store: &Store) -> PinnedHostKey {
    PinnedHostKey {
        fingerprint: store.value(HOST_KEY).ok().flatten(),
        public_key: store.value(HOST_PUBLIC_KEY).ok().flatten(),
    }
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(0))
}

fn ms(v: std::num::NonZeroU32) -> Duration {
    Duration::from_millis(u64::from(v.get()))
}

impl<F: BackendFactory> Supervisor<F> {
    fn new(
        store: Store,
        factory: F,
        config: SupervisorConfig,
        snapshot_tx: watch::Sender<Arc<Snapshot>>,
    ) -> Self {
        let (settings, bad) = store.load_settings().unwrap_or_else(|e| {
            error!(error = %e, "could not load settings, using defaults");
            (Settings::default(), Vec::new())
        });
        for e in bad {
            warn!(error = %e, "ignored a bad stored setting");
        }
        let mut store = store;
        let queue = saved_queue(&mut store, &settings);
        let pin = pinned_key(&store);
        let backend = factory.build(&settings, &pin);
        let unpacker = Arc::new(factory.unpacker());
        let (events_tx, events_rx) = mpsc::channel(256);
        let now = Instant::now();
        let mut s = Self {
            history: DownloadHistory {
                downloaded: store.download_history().unwrap_or_default(),
                redownload_allowed: store.redownload_allowed().unwrap_or_default(),
            },
            extracted: store.files(FileList::Extracted).unwrap_or_default(),
            checked: store.checked().unwrap_or_default(),
            unfinished: BTreeSet::new(),
            checking: BTreeSet::new(),
            patterns: store.patterns().unwrap_or_default(),
            queue: queue
                .into_iter()
                .map(|e| QueueItem {
                    name: e.name,
                    attempts: e.attempts,
                    mismatches: e.mismatches,
                    retry_at: None,
                    last_error: None,
                })
                .collect(),
            store,
            factory,
            config,
            settings,
            engine: Arc::new(backend.engine),
            lister: Some(backend.lister),
            generation: 0,
            config_generation: 0,
            pin,
            events_tx,
            events_rx,
            snapshot_tx,
            remote: None,
            remote_complete: false,
            local: Vec::new(),
            model: Vec::new(),
            prev_model_for_autoqueue: Vec::new(),
            running: HashMap::new(),
            unpacker,
            extract_queue: VecDeque::new(),
            extracting: None,
            extract_errors: BTreeMap::new(),
            extract_waiting_for_tool: BTreeSet::new(),
            deleting: BTreeSet::new(),
            problems: BTreeMap::new(),
            notices: VecDeque::new(),
            skips_logged: BTreeSet::new(),
            remote_state: RemoteState::Connecting,
            remote_failures: 0,
            scanning_remote: false,
            scanning_local: false,
            local_scanned: false,
            measuring: false,
            next_remote_scan: now,
            next_local_scan: now,
            next_progress: now,
            next_disk_check: None,
            last_remote_scan_at: None,
            dirty: true,
        };
        if !s.queue.is_empty() {
            let n = s.queue.len();
            s.notice(if n == 1 {
                "Picking up 1 download from before the restart".to_owned()
            } else {
                format!("Picking up {n} downloads from before the restart")
            });
        }
        s
    }

    async fn run(mut self, mut requests: mpsc::Receiver<Request>) {
        info!("supervisor started");
        {
            // Before any download: copies a kill or power cut left half made.
            let dir = PathBuf::from(&self.settings.lftp.local_path);
            if !dir.as_os_str().is_empty() {
                let _ = tokio::task::spawn_blocking(move || fetch::clean_seeds(&dir)).await;
            }
        }
        let mut tick = tokio::time::interval(self.config.tick);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                req = requests.recv() => match req {
                    Some(Request::Shutdown { reply }) => {
                        self.shutdown().await;
                        let _ = reply.send(());
                        return;
                    }
                    Some(req) => self.handle_request(req).await,
                    None => {
                        self.shutdown().await;
                        return;
                    }
                },
                Some(event) = self.events_rx.recv() => self.handle_event(event),
                _ = tick.tick() => self.on_tick(),
            }
            if self.dirty {
                let before = (self.queue.len(), self.running.len());
                self.rebuild();
                self.schedule();
                self.schedule_extract();
                if (self.queue.len(), self.running.len()) != before {
                    // Show what was just queued or started as such, or the
                    // page would refuse to stop it until the next event.
                    self.rebuild();
                }
                self.publish();
                self.dirty = false;
            }
        }
    }

    // ---------- timers ----------

    fn on_tick(&mut self) {
        let now = Instant::now();
        let missing = self.settings.missing_required();
        if !missing.is_empty() {
            let keys: Vec<&str> = missing.iter().map(|(_, k)| *k).collect();
            self.set_problem(Problem::not_configured(&keys));
            return;
        }
        self.clear_problem(&ProblemId::NotConfigured);

        if !self.scanning_remote && now >= self.next_remote_scan {
            self.start_remote_scan();
        }
        if !self.scanning_local && now >= self.next_local_scan {
            self.start_local_scan();
        }
        if !self.measuring && now >= self.next_progress && !self.running.is_empty() {
            self.measure_progress();
        }
        if self.next_disk_check.is_some_and(|t| now >= t) {
            self.recheck_disk();
        }
        // Retry timers and the stall watchdog.
        if self
            .queue
            .iter()
            .any(|q| q.retry_at.is_some_and(|t| now >= t))
        {
            for q in &mut self.queue {
                if q.retry_at.is_some_and(|t| now >= t) {
                    q.retry_at = None;
                }
            }
            self.dirty = true;
        }
        let stall = self.config.stall_timeout;
        let stalled: Vec<String> = self
            .running
            .iter()
            .filter(|(_, r)| {
                r.stop_reason.is_none()
                    && r.phase.is_none()
                    && now.duration_since(r.last_progress) > stall
            })
            .map(|(n, _)| n.clone())
            .collect();
        for name in stalled {
            warn!(%name, "no progress for {:?}, restarting", stall);
            self.notice(format!("'{name}' stopped making progress, restarting it"));
            self.stop_running(&name, StopReason::Stalled);
        }
    }

    fn start_remote_scan(&mut self) {
        let Some(mut lister) = self.lister.take() else {
            return;
        };
        self.scanning_remote = true;
        if matches!(
            self.remote_state,
            RemoteState::Connecting | RemoteState::Retrying { .. }
        ) || self.remote.is_none()
        {
            self.dirty = true;
        }
        let generation = self.generation;
        let tx = self.events_tx.clone();
        tokio::spawn(async move {
            let result = lister.scan().await;
            let (host_key, host_public_key) = if result.is_ok() {
                (lister.host_key(), lister.host_public_key())
            } else {
                (None, None)
            };
            let _ = tx
                .send(Event::RemoteScanned {
                    generation,
                    lister,
                    result,
                    host_key,
                    host_public_key,
                })
                .await;
        });
    }

    fn start_local_scan(&mut self) {
        self.scanning_local = true;
        let path = PathBuf::from(&self.settings.lftp.local_path);
        // A download keeps the naming it started with when the setting is
        // changed, so go on recognising its temporary file.
        let temp = self.settings.lftp.use_temp_file || self.running.values().any(|r| r.temp_file);
        let waiting: Vec<String> = if temp {
            Vec::new()
        } else {
            self.queue.iter().map(|q| q.name.clone()).collect()
        };
        let tx = self.events_tx.clone();
        let config = self.config_generation;
        tokio::spawn(async move {
            let result = tokio::task::spawn_blocking(move || {
                // The same for one that waits to go on.
                let temp = temp
                    || waiting
                        .iter()
                        .any(|n| naming::unfinished(&path, n, false) == Some(true));
                let mut files = LocalScanner::new(&path, temp)
                    .scan()
                    .map(|s| s.files)
                    .map_err(|e| e.to_string())?;
                let fetch = fetch::fetch_dir(&path);
                let fetching = seedsync_transfer::partial::claimed(&fetch);
                // A download under way or stopped is in the fetch folder:
                // shown with what it has so far, as when downloads were
                // written in place, unless something of that name is in
                // the download folder.
                for name in &fetching {
                    if files.iter().all(|f| f.name != *name)
                        && let Ok(Some(f)) = LocalScanner::new(&fetch, temp).scan_single(name)
                    {
                        files.push(f);
                    }
                }
                files.sort_by(|a, b| a.name.cmp(&b.name));
                let mut unfinished = seedsync_transfer::partial::claimed(&path);
                unfinished.extend(fetching);
                Ok((files, unfinished))
            })
            .await
            .unwrap_or_else(|e| Err(format!("local scan crashed: {e}")));
            let _ = tx.send(Event::LocalScanned { config, result }).await;
        });
    }

    /// Rescans only the files being downloaded: cheap even when the local
    /// folder holds thousands of files.
    fn measure_progress(&mut self) {
        self.measuring = true;
        // Each in the folder it is written to (the fetch folder for a
        // download beside something that isn't SeedSync's), with the names
        // that download uses.
        let names: Vec<(String, PathBuf, bool)> = self
            .running
            .iter()
            .map(|(n, r)| (n.clone(), r.dir.clone(), r.temp_file))
            .collect();
        let tx = self.events_tx.clone();
        let config = self.config_generation;
        tokio::spawn(async move {
            let entries = tokio::task::spawn_blocking(move || {
                names
                    .into_iter()
                    .map(|(n, dir, temp)| {
                        let f = LocalScanner::new(dir, temp).scan_single(&n).ok().flatten();
                        (n, f)
                    })
                    .collect::<Vec<_>>()
            })
            .await
            .unwrap_or_default();
            let _ = tx.send(Event::Progress { config, entries }).await;
        });
    }

    fn recheck_disk(&mut self) {
        self.next_disk_check = None;
        let free = progress::free_bytes(std::path::Path::new(&self.settings.lftp.local_path));
        match free {
            Ok(free) => {
                info!(free, "rechecking disk space, resuming downloads");
                self.notice("Checking disk space again and resuming downloads".to_owned());
            }
            Err(e) => warn!(error = %e, "could not read free space"),
        }
        // The engine checks each download's needs before it starts and
        // reports a full disk again if there still isn't room.
        self.clear_problem(&ProblemId::DiskFull);
    }

    // ---------- events ----------

    fn handle_event(&mut self, event: Event<F::Lister>) {
        self.dirty = true;
        match event {
            Event::RemoteScanned {
                generation,
                lister,
                result,
                host_key,
                host_public_key,
            } => {
                self.scanning_remote = false;
                if generation != self.generation {
                    // Settings changed while scanning; this lister is stale.
                    return;
                }
                self.lister = Some(lister);
                self.on_remote_scanned(result, host_key, host_public_key);
            }
            Event::LocalScanned { config, result } => {
                self.scanning_local = false;
                if config != self.config_generation {
                    // Scanned the old download folder.
                    return;
                }
                self.next_local_scan =
                    Instant::now() + ms(self.settings.controller.interval_ms_local_scan);
                match result {
                    Ok((files, unfinished)) => {
                        self.local = files;
                        self.unfinished = unfinished;
                        self.drop_stale_claims();
                        self.local_scanned = true;
                        self.clear_problem(&ProblemId::LocalFolder);
                    }
                    Err(e) => {
                        warn!(error = %e, "local scan failed");
                        self.set_problem(Problem::local_folder(e));
                    }
                }
            }
            Event::Progress { config, entries } => {
                self.measuring = false;
                if config != self.config_generation {
                    return;
                }
                self.next_progress =
                    Instant::now() + ms(self.settings.controller.interval_ms_downloading_scan);
                let now = Instant::now();
                for (name, entry) in entries {
                    let bytes = entry.as_ref().map_or(0, |f| f.size);
                    // Keep the local list current for these files.
                    match (self.local.binary_search_by(|f| f.name.cmp(&name)), entry) {
                        (Ok(i), Some(f)) => self.local[i] = f,
                        (Err(i), Some(f)) => self.local.insert(i, f),
                        (Ok(i), None) => {
                            self.local.remove(i);
                        }
                        (Err(_), None) => {}
                    }
                    let Some(r) = self.running.get_mut(&name) else {
                        continue;
                    };
                    match r.last_bytes {
                        Some(prev) if bytes > prev => {
                            let dt = now.duration_since(r.last_progress).as_secs_f64().max(0.001);
                            let inst = ((bytes - prev) as f64 / dt) as u64;
                            r.speed = Some(r.speed.map_or(inst, |s| (s * 2 + inst) / 3));
                            r.last_progress = now;
                        }
                        None if bytes > 0 => r.last_progress = now,
                        _ => {}
                    }
                    r.last_bytes = Some(bytes);
                }
            }
            Event::Started {
                name,
                stop,
                temp_file,
            } => {
                if let Some(r) = self.running.get_mut(&name) {
                    r.temp_file = temp_file;
                    if r.stop_reason.is_some() {
                        stop.stop();
                    }
                    r.stop = Some(stop);
                }
            }
            Event::Verifying { name } => {
                if let Some(r) = self.running.get_mut(&name) {
                    r.phase = Some(Phase::Checking);
                    self.dirty = true;
                }
            }
            Event::Placing {
                name,
                config,
                copy,
                saved,
            } => {
                if let Some(r) = self.running.get_mut(&name)
                    && r.config == config
                    && config == self.config_generation
                {
                    r.phase = Some(Phase::Finishing);
                    self.dirty = true;
                    // Saved before the copy is moved into place and its
                    // claim ended, so no crash leaves a finished copy
                    // without its record (an unfinished claim outranks it).
                    if let Some(copy) = copy {
                        self.record_checked(&name, copy);
                    }
                }
                let _ = saved.send(());
            }
            Event::CheckEnded {
                name,
                config,
                result,
            } => self.on_check_ended(name, config, result),
            Event::Ended {
                name,
                config,
                result,
            } => self.on_transfer_ended(name, config, result),
            Event::ExtractProgress { name, percent } => {
                if let Some(x) = self.extracting.as_mut()
                    && x.name == name
                {
                    x.percent = Some(percent);
                }
            }
            Event::ExtractEnded {
                name,
                config,
                result,
            } => self.on_extract_ended(name, config, result),
            Event::Deleted {
                name,
                config,
                on_seedbox,
                result,
            } => {
                self.deleting.remove(&name);
                if config == self.config_generation {
                    self.on_deleted(name, on_seedbox, result);
                }
            }
        }
    }

    fn on_remote_scanned(
        &mut self,
        result: Result<Listing, RemoteError>,
        host_key: Option<String>,
        host_public_key: Option<String>,
    ) {
        let interval = ms(self.settings.controller.interval_ms_remote_scan);
        match result {
            Ok(listing) => {
                if self.remote_failures > 0 {
                    self.notice("Connected to the seedbox again".to_owned());
                }
                self.remote_complete = listing.complete;
                self.remote = Some(if listing.complete {
                    listing.files
                } else {
                    warn!("the seedbox listing skipped some entries; keeping the ones it missed");
                    merge_partial(self.remote.take().unwrap_or_default(), listing.files)
                });
                self.remote_failures = 0;
                self.remote_state = RemoteState::Connected;
                self.last_remote_scan_at = Some(unix_now());
                self.next_remote_scan = Instant::now() + interval;
                for id in [
                    ProblemId::SeedboxUnreachable,
                    ProblemId::LoginRefused,
                    ProblemId::HostKeyChanged,
                    ProblemId::RemoteFolder,
                ] {
                    self.clear_problem(&id);
                }
                self.update_pin(host_key, host_public_key);
            }
            Err(e) => {
                let detail = e.to_string();
                warn!(error = %detail, class = ?e.class(), "remote scan failed");
                match e.class() {
                    ErrorClass::Temporary => {
                        self.remote_failures += 1;
                        let wait = self
                            .config
                            .backoff
                            .delay(self.remote_failures - 1, rand::random());
                        let wait = wait.min(interval.max(self.config.backoff.initial));
                        self.next_remote_scan = Instant::now() + wait;
                        self.remote_state = RemoteState::Retrying {
                            error: detail.clone(),
                            next_try_at: unix_now() + i64::try_from(wait.as_secs()).unwrap_or(0),
                        };
                        if self.remote_failures >= self.config.attempts_before_problem {
                            self.set_problem(Problem::unreachable(detail));
                        }
                    }
                    ErrorClass::Auth => {
                        self.fail_remote(Problem::login_refused(detail));
                    }
                    ErrorClass::HostKeyChanged => {
                        self.fail_remote(Problem::host_key_changed(detail));
                    }
                    ErrorClass::Config => {
                        let p = if matches!(e, RemoteError::NoKey(_)) {
                            Problem::login_refused(detail)
                        } else {
                            Problem::remote_folder(detail)
                        };
                        self.fail_remote(p);
                    }
                }
            }
        }
    }

    fn fail_remote(&mut self, problem: Problem) {
        self.remote_failures += 1;
        self.remote_state = RemoteState::Failed {
            error: problem.title.clone(),
        };
        self.next_remote_scan = Instant::now() + self.config.problem_retry;
        self.set_problem(problem);
    }

    fn on_transfer_ended(
        &mut self,
        name: String,
        config: u64,
        result: Result<Done, TransferError>,
    ) {
        if !self.running.get(&name).is_some_and(|r| r.config == config) {
            return;
        }
        let Some(run) = self.running.remove(&name) else {
            return;
        };
        if config != self.config_generation {
            info!(%name, "a download from before the settings change ended; ignoring its result");
            return;
        }
        let elapsed = run.started.elapsed();
        match result {
            Ok(done) => {
                info!(%name, secs = elapsed.as_secs(), "download complete");
                self.remove_from_queue(&name);
                let size = match &done {
                    Done::Checked(copy) => {
                        self.notice(format!(
                            "Downloaded '{name}' and checked it against the seedbox"
                        ));
                        self.record_checked(&name, *copy);
                        Some(copy.size)
                    }
                    Done::Unchecked(why) => {
                        warn!(%name, %why, "download not checked against the seedbox");
                        self.notice(format!(
                            "Downloaded '{name}', but couldn't check it against the seedbox: {why}"
                        ));
                        self.forget_checked(&name);
                        self.model_file(&name).and_then(|f| f.remote_size)
                    }
                    Done::Kept(why) => {
                        warn!(%name, %why, "new copy not taken");
                        self.forget_checked(&name);
                        self.notice(format!("'{name}': {why}"));
                        None
                    }
                };
                if !matches!(done, Done::Kept(_)) {
                    self.record_download(&name, size);
                }
                self.clear_problem(&ProblemId::DownloadFailing(name.clone()));
                self.clear_problem(&ProblemId::LocalPermission(name.clone()));
                // Show the finished file straight away.
                self.next_local_scan = Instant::now();
            }
            Err(e) => self.on_transfer_failed(&name, run.stop_reason, e),
        }
    }

    fn on_transfer_failed(&mut self, name: &str, reason: Option<StopReason>, e: TransferError) {
        use TransferErrorKind as K;
        if e.kind == K::Stopped || reason.is_some() {
            match reason {
                Some(StopReason::User) => {
                    self.remove_from_queue(name);
                    self.notice(format!("Stopped '{name}'"));
                }
                Some(StopReason::Restart)
                | Some(StopReason::Shutdown)
                | Some(StopReason::SettingsChanged) => {}
                Some(StopReason::Stalled) | None => {
                    self.retry_later(name, "stopped making progress".into())
                }
            }
            return;
        }
        warn!(%name, kind = ?e.kind, error = %e, "download failed");
        match e.kind {
            K::Temporary => self.retry_later(name, e.message),
            // Shown at once and tried again with growing waits.
            K::LocalDisk => self.retry_later(name, e.message),
            K::DiskFull => {
                self.set_problem(Problem::disk_full(e.message));
                self.next_disk_check = Some(Instant::now() + self.config.disk_recheck);
            }
            K::Auth => self.set_problem(Problem::login_refused(e.message)),
            K::HostKeyChanged => self.set_problem(Problem::host_key_changed(e.message)),
            K::EngineMissing => self.set_problem(Problem::engine_missing(e.message)),
            // Kept queued and retried: permissions on a seedbox often
            // change (a torrent client finishing), and after a few tries
            // the "keeps failing" problem explains it.
            K::RemotePermission => self.retry_later(name, e.message),
            // Something not SeedSync's appeared where the download was to
            // go; the next try downloads beside it.
            K::LocalExists => self.retry_later(name, e.message),
            // Counted with the queue entry, so a restart doesn't start the
            // count over; each try fetches the whole copy again.
            K::Mismatch | K::RemoteChanged => {
                let Some(item) = self.queue.iter_mut().find(|q| q.name == name) else {
                    return;
                };
                item.mismatches = item.mismatches.saturating_add(1);
                let tries = item.mismatches;
                if tries >= MAX_MISMATCHES {
                    self.remove_from_queue(name);
                    self.set_problem(if e.kind == K::Mismatch {
                        Problem::keeps_differing(name, tries, e.message)
                    } else {
                        Problem::keeps_changing(name, tries, e.message)
                    });
                } else {
                    self.retry_later(name, e.message);
                }
            }
            K::RemoteMissing => {
                self.remove_from_queue(name);
                self.notice(format!(
                    "'{name}' is no longer on the seedbox, removed it from the queue ({})",
                    e.message
                ));
            }
            K::LocalPermission => {
                self.remove_from_queue(name);
                self.set_problem(Problem::local_permission(name, e.message));
            }
            K::Stopped => {}
        }
    }

    fn retry_later(&mut self, name: &str, error: String) {
        let backoff = self.config.backoff;
        let threshold = self.config.attempts_before_problem;
        let Some(item) = self.queue.iter_mut().find(|q| q.name == name) else {
            return;
        };
        item.attempts = item.attempts.saturating_add(1);
        let wait = backoff.delay(item.attempts - 1, rand::random());
        item.retry_at = Some(Instant::now() + wait);
        item.last_error = Some(error.clone());
        let attempts = item.attempts;
        info!(%name, attempts, wait_secs = wait.as_secs(), "will retry");
        self.notice(format!(
            "'{name}' failed ({error}), retrying in {} s",
            wait.as_secs().max(1)
        ));
        if attempts >= threshold {
            self.set_problem(Problem::download_failing(name, attempts, error));
        }
        self.save_queue();
    }

    // ---------- requests ----------

    async fn handle_request(&mut self, req: Request) {
        self.dirty = true;
        match req {
            Request::Command {
                name,
                command,
                reply,
            } => {
                let _ = reply.send(self.command(&name, command));
            }
            Request::DownloadAgain { name, reply } => {
                let r = self.download_again(&name);
                let _ = reply.send(r);
            }
            Request::SetRedownloadAllowed {
                name,
                allowed,
                reply,
            } => {
                let r = self
                    .store
                    .set_redownload_allowed(&name, allowed)
                    .map_err(|e| e.to_string());
                if r.is_ok() {
                    if allowed {
                        self.history.redownload_allowed.insert(name.clone());
                        // Let auto-queue look at it again.
                        self.prev_model_for_autoqueue.retain(|f| f.name != name);
                    } else {
                        self.history.redownload_allowed.remove(&name);
                    }
                }
                let _ = reply.send(r);
            }
            Request::Fix { action, reply } => {
                let r = self.fix(action).await;
                let _ = reply.send(r);
            }
            Request::UpdateSettings { settings, reply } => {
                let r = self.update_settings(*settings).await;
                let _ = reply.send(r);
            }
            Request::SaveWebPassword { hash, reply } => {
                let r = self
                    .store
                    .set_value(WEB_PASSWORD_HASH, &hash)
                    .and_then(|()| self.store.remove_value(WEB_PASSWORD_TEMPORARY))
                    .map_err(|e| format!("could not save the password: {e}"));
                let _ = reply.send(r);
            }
            Request::GetPin { reply } => {
                let _ = reply.send(self.pin.clone());
            }
            Request::GetSettings { reply } => {
                self.dirty = false;
                let _ = reply.send(self.settings.clone());
            }
            Request::AddPattern { pattern, reply } => {
                let r = self
                    .store
                    .add_pattern(&pattern)
                    .map(|_| ())
                    .map_err(|e| e.to_string());
                if r.is_ok() && !self.patterns.contains(&pattern) {
                    self.patterns.push(pattern);
                    // New patterns apply to files already listed.
                    self.prev_model_for_autoqueue.clear();
                }
                let _ = reply.send(r);
            }
            Request::RemovePattern { pattern, reply } => {
                let r = self
                    .store
                    .remove_pattern(&pattern)
                    .map(|_| ())
                    .map_err(|e| e.to_string());
                self.patterns.retain(|p| p != &pattern);
                let _ = reply.send(r);
            }
            Request::Shutdown { .. } => {}
        }
    }

    fn command(&mut self, name: &str, command: Command) -> Result<(), String> {
        let file = self
            .model_file(name)
            .ok_or_else(|| format!("'{name}' not found"))?;
        file.check_command(command).map_err(|e| e.to_string())?;
        match command {
            Command::Queue => {
                self.enqueue(name, false);
                Ok(())
            }
            Command::Stop => {
                if self.running.contains_key(name) {
                    self.stop_running(name, StopReason::User);
                } else {
                    self.remove_from_queue(name);
                    self.notice(format!("Removed '{name}' from the queue"));
                }
                Ok(())
            }
            Command::Extract => {
                self.extract_errors.remove(name);
                self.enqueue_extract(name);
                Ok(())
            }
            Command::DeleteLocal => self.delete_local(name),
            Command::DeleteRemote => self.delete_remote(name, true),
            Command::DeleteRemoteAnyway => self.delete_remote(name, false),
            Command::Check => self.check_copy(name),
        }
    }

    fn download_again(&mut self, name: &str) -> Result<(), String> {
        let file = self
            .model_file(name)
            .ok_or_else(|| format!("'{name}' not found"))?;
        if !file.exists_remotely() {
            return Err(format!("'{name}' is no longer on the seedbox"));
        }
        self.enqueue(name, false);
        self.notice(format!("Downloading '{name}' again"));
        Ok(())
    }

    async fn fix(&mut self, action: FixAction) -> Result<(), String> {
        match action {
            FixAction::RetryNow => {
                self.problems
                    .retain(|_, p| !p.actions.contains(&FixAction::RetryNow));
                self.next_remote_scan = Instant::now();
                self.remote_failures = 0;
                for q in &mut self.queue {
                    q.retry_at = None;
                }
                for name in std::mem::take(&mut self.extract_waiting_for_tool) {
                    self.extract_errors.remove(&name);
                    self.enqueue_extract(&name);
                }
                self.notice("Retrying now".into());
            }
            FixAction::Reconnect => {
                if let Some(l) = self.lister.as_mut() {
                    l.disconnect().await;
                }
                self.next_remote_scan = Instant::now();
                self.notice("Reconnecting to the seedbox".into());
            }
            FixAction::RestartDownload(name) => {
                self.clear_problem(&ProblemId::DownloadFailing(name.clone()));
                self.clear_problem(&ProblemId::LocalPermission(name.clone()));
                if self.running.contains_key(&name) {
                    self.stop_running(&name, StopReason::Restart);
                }
                self.enqueue(&name, true);
                if let Some(q) = self.queue.iter_mut().find(|q| q.name == name) {
                    q.attempts = 0;
                    q.retry_at = None;
                }
                self.save_queue();
            }
            FixAction::ClearJob(name) => {
                if self.running.contains_key(&name) {
                    self.stop_running(&name, StopReason::User);
                }
                self.remove_from_queue(&name);
                self.clear_problem(&ProblemId::DownloadFailing(name.clone()));
                self.notice(format!("Removed '{name}' from the queue"));
            }
            FixAction::AcceptNewHostKey => {
                self.forget_pin()?;
                self.clear_problem(&ProblemId::HostKeyChanged);
                self.rebuild_backend();
                self.notice("Accepted the seedbox's new identity".into());
            }
            FixAction::RecheckDiskSpace => self.recheck_disk(),
            FixAction::OpenSettings => {}
        }
        Ok(())
    }

    async fn update_settings(&mut self, settings: Settings) -> Result<(), String> {
        self.store
            .save_settings(&settings)
            .map_err(|e| e.to_string())?;
        let connection_changed = {
            let (a, b) = (&self.settings.lftp, &settings.lftp);
            a.remote_address != b.remote_address
                || a.remote_port != b.remote_port
                || a.remote_username != b.remote_username
                || a.remote_password != b.remote_password
                || a.use_ssh_key != b.use_ssh_key
                || a.remote_path != b.remote_path
                || a.local_path != b.local_path
        };
        // Turning auto-queue on or widening it applies to files already
        // listed, the same as adding a pattern (v0.8.6 did this on restart).
        if self.settings.autoqueue != settings.autoqueue {
            self.prev_model_for_autoqueue.clear();
        }
        let address_changed = self.settings.lftp.remote_address != settings.lftp.remote_address
            || self.settings.lftp.remote_port != settings.lftp.remote_port;
        // Queued names mean files of that seedbox account and folder.
        let queue_scope_changed = queue_identity(&self.settings) != queue_identity(&settings);
        let local_path_changed = self.settings.lftp.local_path != settings.lftp.local_path;
        self.settings = settings;
        if address_changed {
            // A different server has a different key.
            if let Err(e) = self.forget_pin() {
                warn!(error = %e, "could not forget the old server's host key");
            }
        }
        if connection_changed {
            // Jobs started for the old server or folders stop, and their
            // results are ignored when they arrive.
            self.config_generation += 1;
            let names: Vec<String> = self.running.keys().cloned().collect();
            for name in &names {
                self.stop_running(name, StopReason::SettingsChanged);
            }
            if let Some(x) = &self.extracting {
                let _ = x.stop.send(true);
            }
            self.extract_queue.clear();
            if queue_scope_changed && !self.queue.is_empty() {
                let n = self.queue.len();
                self.queue.clear();
                self.notice(format!(
                    "Removed {n} queued download(s) for the previous seedbox or folder"
                ));
            }
            self.save_queue();
            self.remote = None;
            self.remote_complete = false;
            self.local.clear();
            self.local_scanned = false;
            self.rebuild_backend();
        } else {
            // Engine choice and its options apply to the next download;
            // running ones keep the engine they started with.
            self.engine = Arc::new(self.factory.build(&self.settings, &self.pinned()).engine);
        }
        // Anything that was waiting on a setting gets another go.
        self.problems.retain(|id, _| match id {
            ProblemId::LoginRefused
            | ProblemId::RemoteFolder
            | ProblemId::LocalFolder
            | ProblemId::EngineMissing
            | ProblemId::NotConfigured => false,
            // These were about the old download folder.
            ProblemId::DiskFull | ProblemId::LocalPermission(_) => !local_path_changed,
            _ => true,
        });
        for q in &mut self.queue {
            q.retry_at = None;
        }
        self.remote_failures = 0;
        self.next_remote_scan = Instant::now();
        self.next_local_scan = Instant::now();
        self.notice("Settings saved".into());
        Ok(())
    }

    /// The seedbox identity saved so far.
    fn pinned(&self) -> PinnedHostKey {
        self.pin.clone()
    }

    /// Pins the identity a successful scan saw. The first scan pins the
    /// fingerprint; the public key (for lftp's ssh) is kept only when its
    /// fingerprint is the pinned one. When the pin changes, the scanner and
    /// the engine are both rebuilt, so every later connection (a reconnect
    /// of the scanner included) checks the same key.
    fn update_pin(&mut self, host_key: Option<String>, host_public_key: Option<String>) {
        let mut pin = self.pin.clone();
        if pin.fingerprint.is_none()
            && let Some(key) = host_key
        {
            info!(%key, "pinning the seedbox host key");
            if let Err(e) = self.store.set_value(HOST_KEY, &key) {
                self.set_problem(Problem::database(e.to_string()));
            }
            pin.fingerprint = Some(key);
        }
        if let Some(public) = host_public_key {
            let candidate = PinnedHostKey {
                fingerprint: pin.fingerprint.clone(),
                public_key: Some(public),
            };
            match candidate.verified_public_key() {
                Some(public) if pin.public_key.as_ref() != Some(&public) => {
                    if let Err(e) = self.store.set_value(HOST_PUBLIC_KEY, &public) {
                        self.set_problem(Problem::database(e.to_string()));
                    }
                    pin.public_key = Some(public);
                }
                Some(_) => {}
                None => warn!("the seedbox's public key doesn't match the pinned fingerprint"),
            }
        }
        if pin != self.pin {
            self.pin = pin;
            let backend = self.factory.build(&self.settings, &self.pin);
            self.engine = Arc::new(backend.engine);
            if let Some(mut old) = self.lister.replace(backend.lister) {
                tokio::spawn(async move { old.disconnect().await });
            }
        }
    }

    /// Forgets the seedbox identity (a new server, or a key change the user
    /// accepted).
    fn forget_pin(&mut self) -> Result<(), String> {
        self.pin = PinnedHostKey::default();
        for key in [HOST_KEY, HOST_PUBLIC_KEY] {
            self.store.remove_value(key).map_err(|e| e.to_string())?;
        }
        self.factory
            .forget_host_key()
            .map_err(|e| format!("could not reset the saved host key: {e}"))
    }

    fn rebuild_backend(&mut self) {
        self.generation += 1;
        let backend = self.factory.build(&self.settings, &self.pinned());
        self.engine = Arc::new(backend.engine);
        self.lister = Some(backend.lister);
        self.scanning_remote = false;
        self.remote_state = RemoteState::Connecting;
        self.next_remote_scan = Instant::now();
    }

    // ---------- queue ----------

    fn enqueue(&mut self, name: &str, front: bool) {
        if self.queue.iter().any(|q| q.name == name) {
            return;
        }
        let item = QueueItem {
            name: name.to_owned(),
            attempts: 0,
            mismatches: 0,
            retry_at: None,
            last_error: None,
        };
        if front {
            self.queue.push_front(item);
        } else {
            self.queue.push_back(item);
        }
        self.save_queue();
    }

    fn remove_from_queue(&mut self, name: &str) {
        let before = self.queue.len();
        self.queue.retain(|q| q.name != name);
        if self.queue.len() != before {
            self.save_queue();
        }
    }

    fn save_queue(&mut self) {
        let entries: Vec<QueueEntry> = self
            .queue
            .iter()
            .map(|q| QueueEntry {
                name: q.name.clone(),
                is_dir: self.model_file(&q.name).is_some_and(|f| f.is_dir),
                attempts: q.attempts,
                mismatches: q.mismatches,
            })
            .collect();
        let saved = self.store.save_queue(&entries).and_then(|()| {
            self.store
                .set_value(QUEUE_FOR, &queue_identity(&self.settings))
        });
        match saved {
            Ok(()) => self.clear_problem(&ProblemId::Database),
            Err(e) => {
                error!(error = %e, "could not save the queue");
                self.set_problem(Problem::database(e.to_string()));
            }
        }
    }

    fn stop_running(&mut self, name: &str, reason: StopReason) {
        if let Some(r) = self.running.get_mut(name) {
            r.stop_reason = Some(reason);
            if let Some(stop) = &r.stop {
                stop.stop();
            }
        }
        self.dirty = true;
    }

    fn downloads_blocked(&self) -> bool {
        self.problems.values().any(|p| p.blocks_downloads)
    }

    /// Downloads that may run at once. Each needs a connection, so never
    /// more than the total connection limit.
    fn slots(&self) -> u32 {
        let slots = self.settings.lftp.num_max_parallel_downloads.get();
        match self.settings.lftp.num_max_total_connections {
            0 => slots,
            total => slots.min(total),
        }
    }

    /// Starts queued downloads while there are free slots.
    fn schedule(&mut self) {
        if self.downloads_blocked() || self.remote.is_none() || !self.local_scanned {
            return;
        }
        let slots = self.slots() as usize;
        let now = Instant::now();
        let mut to_start = Vec::new();
        for item in &self.queue {
            if self.running.len() + to_start.len() >= slots {
                break;
            }
            if self.running.contains_key(&item.name) || item.retry_at.is_some_and(|t| t > now) {
                continue;
            }
            match self.model_file(&item.name) {
                Some(f) if f.exists_remotely() => {
                    to_start.push((item.name.clone(), f.is_dir, f.remote_size))
                }
                _ => {}
            }
        }
        // Items no longer on the seedbox leave the queue, but only when the
        // last listing was complete: a partial one proves nothing is gone.
        let gone: Vec<String> = self
            .queue
            .iter()
            .filter(|q| {
                self.remote_complete
                    && !self.running.contains_key(&q.name)
                    && !self
                        .model_file(&q.name)
                        .is_some_and(ModelFile::exists_remotely)
            })
            .map(|q| q.name.clone())
            .collect();
        for name in gone {
            self.notice(format!(
                "'{name}' is no longer on the seedbox, removed it from the queue"
            ));
            self.remove_from_queue(&name);
        }
        for (name, is_dir, size) in to_start {
            self.start_transfer(name, is_dir, size);
        }
    }

    fn start_transfer(&mut self, name: String, is_dir: bool, size: Option<u64>) {
        let mut job = TransferJob::from_settings(&self.settings, name.clone(), is_dir, size);
        let remote = self
            .remote
            .as_deref()
            .and_then(|r| r.iter().find(|f| f.name == name))
            .cloned();
        if is_dir && let Some(dir) = &remote {
            job.files = remote_file_sizes(dir);
        }
        // Whatever an earlier check said, this download makes a new copy.
        self.forget_checked(&name);
        let total = self.settings.lftp.num_max_total_connections;
        if total > 0 {
            job.connection_limit = (total / self.slots()).max(1);
        }
        let local_dir = PathBuf::from(&self.settings.lftp.local_path);
        let placement = fetch::place(&local_dir, &name, is_dir);
        if placement.seed {
            info!(%name, "probably SeedSync's unfinished download, not surely; continuing a copy beside it");
        }
        job.local_dir = placement.dir.clone();
        let now = Instant::now();
        self.running.insert(
            name.clone(),
            Running {
                config: self.config_generation,
                temp_file: job.use_temp_file,
                stop: None,
                stop_reason: None,
                started: now,
                last_bytes: None,
                last_progress: now,
                speed: None,
                phase: None,
                dir: placement.dir.clone(),
            },
        );
        info!(%name, is_dir, "starting download");
        let engine = self.engine.clone();
        // Its own connection for the final check, like delete.
        let mut lister = self.factory.build(&self.settings, &self.pinned()).lister;
        let tx = self.events_tx.clone();
        let config = self.config_generation;
        tokio::spawn(async move {
            // Go on with the names an earlier attempt used, whatever the
            // setting says by now: the one under way in the fetch folder,
            // or else one an older version left in the download folder
            // (copied to go on with, or replaced once this one is checked).
            let (fetch, root, item) = (placement.dir.clone(), local_dir.clone(), name.clone());
            let earlier = tokio::task::spawn_blocking(move || {
                naming::unfinished(&fetch, &item, is_dir)
                    .or_else(|| naming::unfinished(&root, &item, is_dir))
            })
            .await
            .unwrap_or_default();
            if let Some(temp) = earlier {
                job.use_temp_file = temp;
            }
            let result = download(
                &*engine,
                &mut lister,
                &job,
                &placement,
                &local_dir,
                remote.as_ref(),
                (config, &tx),
            )
            .await;
            let _ = tx
                .send(Event::Ended {
                    name,
                    config,
                    result,
                })
                .await;
        });
    }

    /// What comparing the local copy of `name` with the seedbox's needs.
    fn check_job(&self, name: &str) -> Result<TransferJob, String> {
        let file = self
            .model_file(name)
            .ok_or_else(|| format!("'{name}' not found"))?;
        let mut job = TransferJob::from_settings(
            &self.settings,
            name.to_owned(),
            file.is_dir,
            file.remote_size,
        );
        if file.is_dir
            && let Some(dir) = self
                .remote
                .as_deref()
                .and_then(|r| r.iter().find(|f| f.name == name))
        {
            job.files = remote_file_sizes(dir);
        }
        Ok(job)
    }

    /// Compares the local copy of `name` with the seedbox's, downloading
    /// nothing. A match makes it Downloaded; nothing is changed either way.
    fn check_copy(&mut self, name: &str) -> Result<(), String> {
        if self.running.contains_key(name) || self.queue.iter().any(|q| q.name == name) {
            return Err(format!(
                "'{name}' is being downloaded; it is checked when that ends"
            ));
        }
        if !self.checking.insert(name.to_owned()) {
            return Ok(());
        }
        let job = match self.check_job(name) {
            Ok(job) => job,
            Err(e) => {
                self.checking.remove(name);
                return Err(e);
            }
        };
        self.notice(format!("Checking '{name}' against the seedbox"));
        let mut lister = self.factory.build(&self.settings, &self.pinned()).lister;
        let tx = self.events_tx.clone();
        let config = self.config_generation;
        let name = name.to_owned();
        let remote = self
            .remote
            .as_deref()
            .and_then(|r| r.iter().find(|f| f.name == name))
            .cloned();
        let root = PathBuf::from(&self.settings.lftp.local_path);
        tokio::spawn(async move {
            let mut result = verify::verify(&mut lister, &job).await;
            if let Ok(verify::Checked::Same { copy, .. }) = &mut result {
                let (item, temp) = (name.clone(), job.use_temp_file);
                let here = tokio::task::spawn_blocking(move || {
                    LocalScanner::new(root, temp)
                        .scan_single(&item)
                        .ok()
                        .flatten()
                })
                .await
                .ok()
                .flatten();
                *copy = verify::with_trees(*copy, remote.as_ref(), here.as_ref());
            }
            let _ = tx
                .send(Event::CheckEnded {
                    name,
                    config,
                    result,
                })
                .await;
        });
        Ok(())
    }

    fn on_check_ended(
        &mut self,
        name: String,
        config: u64,
        result: Result<verify::Checked, TransferError>,
    ) {
        self.checking.remove(&name);
        if config != self.config_generation {
            return;
        }
        match result {
            Ok(verify::Checked::Same { copy, .. }) => {
                self.notice(format!("'{name}' matches the seedbox"));
                self.record_checked(&name, copy);
            }
            Ok(verify::Checked::Unchecked(why)) => {
                self.notice(format!("Couldn't check '{name}': {why}"));
            }
            Ok(verify::Checked::Differs(files)) => {
                self.forget_checked(&name);
                self.notice(format!(
                    "'{name}' here is different from the seedbox's ({} file(s) differ). Your copy was left as it is; queue it to download the seedbox's copy beside it, which replaces it once it checks out",
                    files.len()
                ));
            }
            Ok(verify::Checked::Changed(why)) => {
                self.notice(format!(
                    "Couldn't check '{name}' now: {why}. Try again later"
                ));
            }
            Err(e) => self.notice(format!("Couldn't check '{name}': {e}")),
        }
    }

    // ---------- extraction ----------

    fn extract_out_base(&self) -> PathBuf {
        let c = &self.settings.controller;
        if c.use_local_path_as_extract_path {
            PathBuf::from(&self.settings.lftp.local_path)
        } else {
            PathBuf::from(&c.extract_path)
        }
    }

    fn enqueue_extract(&mut self, name: &str) {
        let busy = self.extracting.as_ref().is_some_and(|x| x.name == name)
            || self.extract_queue.iter().any(|n| n == name);
        if !busy {
            self.extract_queue.push_back(name.to_owned());
            self.dirty = true;
        }
    }

    /// One extraction at a time, like v0.8.6: they are disk-heavy and
    /// running several at once is slower overall.
    fn schedule_extract(&mut self) {
        if self.extracting.is_some() {
            return;
        }
        let Some(name) = self.extract_queue.pop_front() else {
            return;
        };
        let (stop_tx, stop_rx) = watch::channel(false);
        let config = self.config_generation;
        self.extracting = Some(Extracting {
            name: name.clone(),
            config,
            percent: None,
            stop: stop_tx,
        });
        self.dirty = true;
        info!(%name, "extracting");
        let local_root = PathBuf::from(&self.settings.lftp.local_path);
        let out_base = self.extract_out_base();
        let overwrite = self.settings.controller.extract_overwrite;
        let unpacker = self.unpacker.clone();
        let tx = self.events_tx.clone();
        let progress_tx = tx.clone();
        let progress_name = name.clone();
        tokio::spawn(async move {
            let progress = Box::new(move |percent: u8| {
                // Dropping a progress update when busy is fine.
                let _ = progress_tx.try_send(Event::ExtractProgress {
                    name: progress_name.clone(),
                    percent,
                });
            });
            let result = unpacker
                .unpack(
                    local_root,
                    name.clone(),
                    out_base,
                    overwrite,
                    progress,
                    stop_rx,
                )
                .await;
            let _ = tx
                .send(Event::ExtractEnded {
                    name,
                    config,
                    result,
                })
                .await;
        });
    }

    fn on_extract_ended(&mut self, name: String, config: u64, result: Result<(), ExtractError>) {
        if self
            .extracting
            .as_ref()
            .is_some_and(|x| x.name == name && x.config == config)
        {
            self.extracting = None;
        }
        if config != self.config_generation {
            info!(%name, "an extraction from before the settings change ended; ignoring its result");
            self.dirty = true;
            return;
        }
        match result {
            Ok(()) => {
                info!(%name, "extracted");
                self.extracted.insert(name.clone());
                if let Err(e) = self.store.add_file(FileList::Extracted, &name) {
                    self.set_problem(Problem::database(e.to_string()));
                }
                self.extract_errors.remove(&name);
                self.clear_problem(&ProblemId::ExtractorMissing);
                self.notice(format!("Extracted '{name}'"));
                // The extracted files show up in the local folder.
                self.next_local_scan = Instant::now();
            }
            Err(ExtractError::Stopped) => {}
            Err(e) => {
                warn!(%name, error = %e, "extraction failed");
                if matches!(e, ExtractError::ToolMissing(_)) {
                    self.set_problem(Problem::extractor_missing(e.to_string()));
                    self.extract_waiting_for_tool.insert(name.clone());
                }
                let text = match e {
                    ExtractError::ToolMissing(_) => format!("Couldn't extract '{name}': {e}"),
                    // These messages already name the file.
                    _ => e.to_string(),
                };
                self.notice(text);
                self.extract_errors.insert(name, e.to_string());
            }
        }
        self.dirty = true;
    }

    // ---------- deleting ----------

    fn delete_local(&mut self, name: &str) -> Result<(), String> {
        if !is_plain_name(name) {
            return Err(format!("'{name}' is not a single file or folder name"));
        }
        if self.settings.lftp.local_path.is_empty() {
            return Err("the download folder is not set".into());
        }
        if !self.deleting.insert(name.to_owned()) {
            return Ok(());
        }
        let local_dir = PathBuf::from(&self.settings.lftp.local_path);
        let path = local_dir.join(name);
        self.forget_checked(name);
        let tx = self.events_tx.clone();
        let config = self.config_generation;
        let name = name.to_owned();
        info!(%name, "deleting local copy");
        let owned_name = name.clone();
        let temp_names = self.settings.lftp.use_temp_file;
        tokio::spawn(async move {
            let result = tokio::task::spawn_blocking(move || {
                // SeedSync's own leftovers of it go too: a copy being
                // fetched beside it and the download records.
                // A swap left half-way is given up; what it replaced stays.
                fetch::drop_swap(&local_dir, &owned_name)?;
                let fetching = fetch::remove_fetched(&local_dir, &owned_name)?;
                seedsync_transfer::partial::release(&local_dir, &owned_name)?;
                fetch::remove_any(&seedsync_transfer::partial::status_path(&path))?;
                // symlink_metadata: a link is removed itself, never followed.
                let meta = match std::fs::symlink_metadata(&path) {
                    // Only the download under way was here, or what an
                    // older version left under lftp's temporary name.
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        let partial =
                            fetch::remove_lftp_partial(&local_dir, &owned_name, temp_names)?;
                        return if fetching || partial { Ok(()) } else { Err(e) };
                    }
                    other => other?,
                };
                if meta.is_dir() {
                    // Hidden from the scan, so nobody would know.
                    if let Some(kept) = seedsync_extract::kept_files_in(&path)? {
                        return Err(seedsync_extract::kept_error(&kept));
                    }
                    std::fs::remove_dir_all(&path)
                } else {
                    std::fs::remove_file(&path)
                }
            })
            .await
            .map_err(|e| e.to_string())
            .and_then(|r| r.map_err(|e| e.to_string()));
            let _ = tx
                .send(Event::Deleted {
                    name,
                    config,
                    on_seedbox: false,
                    result,
                })
                .await;
        });
        self.dirty = true;
        Ok(())
    }

    /// Deletes `name` on the seedbox. With `recheck` (the plain delete,
    /// allowed for a checked copy), both copies are compared again first,
    /// and nothing is deleted unless the copy here still matches the
    /// seedbox's: it may be the last good copy.
    fn delete_remote(&mut self, name: &str, recheck: bool) -> Result<(), String> {
        if !is_plain_name(name) {
            return Err(format!("'{name}' is not a single file or folder name"));
        }
        let job = if recheck {
            Some(self.check_job(name)?)
        } else {
            None
        };
        if !self.deleting.insert(name.to_owned()) {
            return Ok(());
        }
        // Its own connection, with the same pinned host key, so a delete
        // never waits for (or disturbs) a scan.
        let mut lister = self.factory.build(&self.settings, &self.pinned()).lister;
        let tx = self.events_tx.clone();
        let config = self.config_generation;
        let name = name.to_owned();
        info!(%name, "deleting on the seedbox");
        tokio::spawn(async move {
            let result = match job {
                None => lister.delete(&name).await.map_err(|e| e.to_string()),
                Some(job) => match checked_files(&mut lister, job).await {
                    Ok(files) => lister
                        .delete_files(&name, &files)
                        .await
                        .map_err(|e| e.to_string()),
                    Err(why) => Err(why),
                },
            };
            lister.disconnect().await;
            let _ = tx
                .send(Event::Deleted {
                    name,
                    config,
                    on_seedbox: true,
                    result,
                })
                .await;
        });
        self.dirty = true;
        Ok(())
    }

    fn on_deleted(&mut self, name: String, on_seedbox: bool, result: Result<(), String>) {
        let place = if on_seedbox {
            "the seedbox"
        } else {
            "this computer"
        };
        match result {
            Ok(()) => {
                info!(%name, on_seedbox, "deleted");
                self.notice(format!("Deleted '{name}' from {place}"));
                if on_seedbox {
                    if let Some(remote) = self.remote.as_mut() {
                        remote.retain(|f| f.name != name);
                    }
                    self.next_remote_scan = Instant::now();
                } else {
                    self.local.retain(|f| f.name != name);
                    self.next_local_scan = Instant::now();
                }
            }
            Err(e) => {
                warn!(%name, on_seedbox, error = %e, "delete failed");
                self.notice(format!("Couldn't delete '{name}' from {place}: {e}"));
            }
        }
        self.dirty = true;
    }

    // ---------- model ----------

    fn model_file(&self, name: &str) -> Option<&ModelFile> {
        self.model
            .binary_search_by(|f| f.name.as_str().cmp(name))
            .ok()
            .map(|i| &self.model[i])
    }

    /// Forgets claims whose download is gone from disk (deleted or moved
    /// away by the user) and that nothing is running for. Otherwise a file
    /// the user later puts there under the same name would look like
    /// SeedSync's own unfinished download.
    fn drop_stale_claims(&mut self) {
        let local = PathBuf::from(&self.settings.lftp.local_path);
        let fetch = fetch::fetch_dir(&local);
        let stale: Vec<String> = self
            .unfinished
            .iter()
            .filter(|n| !self.running.contains_key(*n))
            .cloned()
            .collect();
        for name in stale {
            let mut still_claimed = false;
            for dir in [&local, &fetch] {
                if !seedsync_transfer::partial::exists(dir, &name) {
                    if let Err(e) = seedsync_transfer::partial::release(dir, &name) {
                        warn!(%name, error = %e, "could not forget a stale claim");
                        still_claimed = true;
                    }
                } else if seedsync_transfer::partial::owns(dir, &name, true)
                    || seedsync_transfer::partial::owns(dir, &name, false)
                {
                    still_claimed = true;
                }
            }
            if !still_claimed {
                info!(%name, "forgot the claim of a download that is gone");
                self.unfinished.remove(&name);
                let _ = std::fs::remove_dir(&fetch);
            }
        }
    }

    fn record_checked(&mut self, name: &str, copy: CheckedCopy) {
        if let Err(e) = self.store.record_checked(name, copy) {
            self.set_problem(Problem::database(e.to_string()));
        }
        self.checked.insert(name.to_owned(), copy);
    }

    fn forget_checked(&mut self, name: &str) {
        if self.checked.remove(name).is_some()
            && let Err(e) = self.store.forget_checked(name)
        {
            self.set_problem(Problem::database(e.to_string()));
        }
    }

    fn record_download(&mut self, name: &str, remote_size: Option<u64>) {
        if let Err(e) = self.store.record_download(name, remote_size) {
            self.set_problem(Problem::database(e.to_string()));
        }
        self.history.downloaded.insert(name.to_owned(), remote_size);
        self.skips_logged.remove(name);
    }

    fn rebuild(&mut self) {
        let mut active = HashMap::new();
        for q in &self.queue {
            active.insert(
                q.name.clone(),
                ActiveTransfer {
                    running: false,
                    speed: None,
                    phase: None,
                },
            );
        }
        for (name, r) in &self.running {
            active.insert(
                name.clone(),
                ActiveTransfer {
                    running: true,
                    speed: r.speed,
                    phase: r.phase,
                },
            );
        }
        let downloaded: BTreeSet<String> = self.history.downloaded.keys().cloned().collect();
        let extracting: BTreeSet<String> = self
            .extract_queue
            .iter()
            .chain(self.extracting.as_ref().map(|x| &x.name))
            .cloned()
            .collect();
        let remote = self.remote.as_deref().unwrap_or(&[]);
        self.model = build_model(ModelInputs {
            remote,
            local: &self.local,
            active: Some(&active),
            downloaded: Some(&downloaded),
            extracted: Some(&self.extracted),
            extracting: Some(&extracting),
            checked: Some(&self.checked),
            unfinished: Some(&self.unfinished),
        });

        // A file deleted locally is no longer extracted; if it comes back it
        // gets extracted again (as in v0.8.6). Only once the local folder has
        // been scanned: before that every file looks deleted.
        let pruned: Vec<String> = if self.local_scanned {
            self.model
                .iter()
                .filter(|f| f.state == FileState::Deleted && self.extracted.contains(&f.name))
                .map(|f| f.name.clone())
                .collect()
        } else {
            Vec::new()
        };
        if self.local_scanned {
            // Forget extraction failures for files that are no longer here.
            let model = &self.model;
            let here = |n: &String| model.iter().any(|f| &f.name == n && f.local_size.is_some());
            self.extract_errors.retain(|n, _| here(n));
            self.extract_waiting_for_tool.retain(|n| here(n));
        }
        for name in pruned {
            self.extracted.remove(&name);
            if let Err(e) = self.store.remove_file(FileList::Extracted, &name) {
                self.set_problem(Problem::database(e.to_string()));
            }
        }

        // Files that reached Downloaded by any route are remembered (as in
        // SeedSync v0.8.6), so moving them away later doesn't re-download.
        // A complete but unchecked copy too: the history only stops
        // automatic downloads, it doesn't make a copy trusted.
        let newly: Vec<(String, Option<u64>)> = self
            .model
            .iter()
            .filter(|f| {
                matches!(f.state, FileState::Downloaded | FileState::Unchecked)
                    && !self.history.downloaded.contains_key(&f.name)
            })
            .map(|f| (f.name.clone(), f.remote_size))
            .collect();
        for (name, size) in newly {
            self.record_download(&name, size);
        }

        // Auto-queue only once both sides have been scanned, so files that
        // are already here aren't mistaken for new ones.
        if self.remote.is_some() && self.local_scanned {
            let d = decide(
                &self.prev_model_for_autoqueue,
                &self.model,
                &self.settings.autoqueue,
                &self.patterns,
                &self.history,
            );
            for name in d.queue {
                info!(%name, "auto-queued");
                self.enqueue(&name, false);
            }
            for name in d.extract {
                if !self.extract_errors.contains_key(&name) {
                    info!(%name, "auto-extract");
                    self.enqueue_extract(&name);
                }
            }
            for name in d.skipped_previously_downloaded {
                if self.skips_logged.insert(name.clone()) {
                    info!(%name, "not downloading again: downloaded before");
                    self.notice(format!(
                        "Skipped '{name}': it was downloaded before. Use Download again if you want it back."
                    ));
                }
            }
            self.prev_model_for_autoqueue = self.model.clone();
        }
    }

    fn publish(&mut self) {
        let now = Instant::now();
        let queue: Vec<QueueView> = self
            .queue
            .iter()
            .map(|q| QueueView {
                name: q.name.clone(),
                running: self.running.contains_key(&q.name),
                attempts: q.attempts,
                last_error: q.last_error.clone(),
                retry_in_secs: q
                    .retry_at
                    .map(|t| t.saturating_duration_since(now).as_secs()),
            })
            .collect();
        let previously_downloaded = self
            .model
            .iter()
            .filter(|f| {
                f.exists_remotely()
                    && self.history.downloaded.contains_key(&f.name)
                    && matches!(f.state, FileState::Default | FileState::Deleted)
            })
            .map(|f| PreviouslyDownloaded {
                name: f.name.clone(),
                remote_size: f.remote_size,
                local_size: f.local_size,
                protected: !self.history.redownload_allowed.contains(&f.name),
            })
            .collect();
        let blocked = self
            .problems
            .values()
            .find(|p| p.blocks_downloads)
            .map(|p| p.title.clone());
        let activity = Activity {
            scanning: self.scanning_remote,
            downloading: self.running.len(),
            waiting: self.queue.len().saturating_sub(self.running.len()),
            paused_because: blocked,
        };
        let snap = Snapshot {
            files: self.model.clone(),
            remote: self.remote_state.clone(),
            last_remote_scan_at: self.last_remote_scan_at,
            activity,
            problems: {
                // While the seedbox is down every download fails for that
                // one reason; show the cause once, not a card per download.
                let seedbox_down = self.problems.contains_key(&ProblemId::SeedboxUnreachable);
                self.problems
                    .iter()
                    .filter(|(id, _)| {
                        !(seedbox_down && matches!(id, ProblemId::DownloadFailing(_)))
                    })
                    .map(|(_, p)| p.clone())
                    .collect()
            },
            queue,
            previously_downloaded,
            patterns: self
                .patterns
                .iter()
                .map(|p| p.as_str().to_owned())
                .collect(),
            notices: self.notices.iter().cloned().collect(),
            extractions: {
                let mut v: Vec<ExtractView> = Vec::new();
                if let Some(x) = &self.extracting {
                    v.push(ExtractView {
                        name: x.name.clone(),
                        running: true,
                        percent: x.percent,
                        error: None,
                    });
                }
                v.extend(self.extract_queue.iter().map(|n| ExtractView {
                    name: n.clone(),
                    running: false,
                    percent: None,
                    error: None,
                }));
                v.extend(
                    self.extract_errors
                        .iter()
                        .filter(|(n, _)| !v.iter().any(|x| &x.name == *n))
                        .map(|(n, e)| ExtractView {
                            name: n.clone(),
                            running: false,
                            percent: None,
                            error: Some(e.clone()),
                        })
                        .collect::<Vec<_>>(),
                );
                v
            },
            deleting: self.deleting.iter().cloned().collect(),
        };
        self.snapshot_tx.send_replace(Arc::new(snap));
    }

    fn notice(&mut self, text: String) {
        if self.notices.len() >= 100 {
            self.notices.pop_front();
        }
        self.notices.push_back(Notice {
            at: unix_now(),
            text,
        });
        self.dirty = true;
    }

    fn set_problem(&mut self, p: Problem) {
        if self.problems.get(&p.id) != Some(&p) {
            if !self.problems.contains_key(&p.id) {
                warn!(problem = %p.title, detail = %p.detail, "problem");
            }
            self.problems.insert(p.id.clone(), p);
            self.dirty = true;
        }
    }

    fn clear_problem(&mut self, id: &ProblemId) {
        if self.problems.remove(id).is_some() {
            self.dirty = true;
        }
    }

    async fn shutdown(&mut self) {
        info!("stopping all downloads for shutdown");
        let names: Vec<String> = self.running.keys().cloned().collect();
        for name in &names {
            self.stop_running(name, StopReason::Shutdown);
        }
        if let Some(x) = &self.extracting {
            let _ = x.stop.send(true);
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        while (!self.running.is_empty() || self.extracting.is_some()) && Instant::now() < deadline {
            match tokio::time::timeout_at(deadline, self.events_rx.recv()).await {
                Ok(Some(Event::Started { name, stop, .. })) => {
                    stop.stop();
                    if let Some(r) = self.running.get_mut(&name) {
                        r.stop = Some(stop);
                    }
                }
                Ok(Some(Event::Ended { name, config, .. })) => {
                    if self.running.get(&name).is_some_and(|r| r.config == config) {
                        self.running.remove(&name);
                    }
                }
                Ok(Some(Event::ExtractEnded { .. })) => self.extracting = None,
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => break,
            }
        }
        self.save_queue();
        info!("supervisor stopped");
    }
}

/// Every file inside a seedbox folder, by path relative to it, with its
/// size, so the engine can tell partial files from finished ones.
fn remote_file_sizes(dir: &ScannedFile) -> Vec<(std::path::PathBuf, u64)> {
    fn walk(f: &ScannedFile, at: &std::path::Path, out: &mut Vec<(std::path::PathBuf, u64)>) {
        for c in &f.children {
            if !is_plain_name(&c.name) {
                continue;
            }
            let p = at.join(&c.name);
            if c.is_dir {
                walk(c, &p, out);
            } else {
                out.push((p, c.size));
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, std::path::Path::new(""), &mut out);
    out
}

/// A single file or folder name: nothing that could point elsewhere.
fn is_plain_name(name: &str) -> bool {
    !(name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.contains('\0'))
}

/// The seedbox's item as a fresh, complete listing shows it now.
async fn listed_now<L: RemoteLister>(lister: &mut L, name: &str) -> Result<ScannedFile, String> {
    let listing = lister
        .scan()
        .await
        .map_err(|e| format!("not deleted: couldn't list the seedbox folder ({e})"))?;
    if !listing.complete {
        return Err("not deleted: the seedbox folder couldn't be listed completely".to_owned());
    }
    listing
        .files
        .into_iter()
        .find(|f| f.name == name)
        .ok_or_else(|| format!("not deleted: '{name}' is no longer on the seedbox"))
}

/// Before a seedbox delete: lists the item afresh, compares every file of
/// that listing with the copy here, and lists it again. Gives the files
/// (paths under the seedbox folder) that were checked and are still as
/// they were; nothing else may be deleted.
async fn checked_files<L: RemoteLister>(
    lister: &mut L,
    mut job: TransferJob,
) -> Result<Vec<String>, String> {
    let before = listed_now(lister, &job.name).await?;
    if before.is_dir != job.is_dir {
        return Err("not deleted: the seedbox's copy is a different kind of item now".to_owned());
    }
    if before.is_dir {
        job.files = remote_file_sizes(&before);
    } else {
        job.expected_size = Some(before.size);
    }
    match verify::verify(lister, &job).await {
        Ok(verify::Checked::Same { .. }) => {}
        Ok(verify::Checked::Unchecked(why)) => {
            return Err(format!(
                "not deleted: the copy here couldn't be checked against the seedbox's ({why})"
            ));
        }
        Ok(verify::Checked::Differs(_)) => {
            return Err("not deleted: the copy here no longer matches the seedbox's".to_owned());
        }
        Ok(verify::Checked::Changed(why)) => return Err(format!("not deleted: {why}")),
        Err(e) => {
            return Err(format!(
                "not deleted: couldn't compare the copies first ({e})"
            ));
        }
    }
    let after = listed_now(lister, &job.name).await?;
    if after.is_dir != before.is_dir
        || seedsync_core::model::remote_fingerprint(&after)
            != seedsync_core::model::remote_fingerprint(&before)
    {
        return Err("not deleted: the seedbox's copy changed while it was checked".to_owned());
    }
    Ok(if before.is_dir {
        job.files
            .iter()
            .filter_map(|(rel, _)| {
                let parts: Option<Vec<&str>> =
                    rel.components().map(|c| c.as_os_str().to_str()).collect();
                Some(format!("{}/{}", job.name, parts?.join("/")))
            })
            .collect()
    } else {
        vec![job.name.clone()]
    })
}

/// Runs blocking file work off the async threads; an error becomes a
/// transfer error starting with `what`.
async fn off_thread<T: Send + 'static>(
    what: &'static str,
    f: impl FnOnce() -> std::io::Result<T> + Send + 'static,
) -> Result<T, TransferError> {
    match tokio::task::spawn_blocking(f).await {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(e)) => Err(TransferError::new(
            if e.kind() == std::io::ErrorKind::PermissionDenied {
                TransferErrorKind::LocalPermission
            } else {
                TransferErrorKind::Temporary
            },
            format!("{what}: {e}"),
        )),
        Err(e) => Err(TransferError::new(
            TransferErrorKind::Temporary,
            format!("{what}: {e}"),
        )),
    }
}

/// What to say when files placed by a swap were changed by someone before
/// the swap could confirm them: they are left, and what they replaced kept.
fn changed_after_placing(changed: &[PathBuf]) -> String {
    let first = changed
        .first()
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    format!(
        "{} file(s) (first {first}) changed after they were moved into place, so they are left as \
         they are and the files they replaced are kept in {}/{}",
        changed.len(),
        seedsync_core::FETCH_DIR,
        ".seedsync-swaps"
    )
}

/// Runs one download, compares it with the seedbox and, if it checks out,
/// puts it in place. Nothing that wasn't SeedSync's is changed or deleted
/// at any point.
async fn download<E: Engine, L: RemoteLister>(
    engine: &E,
    lister: &mut L,
    job: &TransferJob,
    placement: &fetch::Placement,
    local_dir: &std::path::Path,
    remote: Option<&ScannedFile>,
    (config, tx): (u64, &mpsc::Sender<Event<impl Send + 'static>>),
) -> Result<Done, TransferError> {
    let blocking = |what: &'static str, f: Box<dyn FnOnce() -> std::io::Result<()> + Send>| async move {
        match tokio::task::spawn_blocking(f).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(TransferError::new(
                if e.kind() == std::io::ErrorKind::PermissionDenied {
                    TransferErrorKind::LocalPermission
                } else {
                    TransferErrorKind::Temporary
                },
                format!("{what}: {e}"),
            )),
            Err(e) => Err(TransferError::new(
                TransferErrorKind::Temporary,
                format!("{what}: {e}"),
            )),
        }
    };
    // Tells the supervisor the copy is being moved into place, saving the
    // check's record first, and waits until it is saved.
    let placing = |copy: Option<CheckedCopy>| {
        let name = job.name.clone();
        async move {
            let (saved, done) = oneshot::channel();
            let _ = tx
                .send(Event::Placing {
                    name,
                    config,
                    copy,
                    saved,
                })
                .await;
            let _ = done.await;
        }
    };
    // The copy as it is now in `dir`, for the check's record.
    let scan_here = |dir: PathBuf| {
        let (item, temp) = (job.name.clone(), job.use_temp_file);
        async move {
            tokio::task::spawn_blocking(move || {
                LocalScanner::new(dir, temp)
                    .scan_single(&item)
                    .ok()
                    .flatten()
            })
            .await
            .ok()
            .flatten()
        }
    };
    if fetch::swap_pending(local_dir, &job.name) {
        // An earlier try stopped half-way through moving the checked copy
        // into place: that is finished first, then checked where it is.
        let (stop, _) = StopHandle::new();
        let _ = tx
            .send(Event::Started {
                name: job.name.clone(),
                stop: stop.clone(),
                temp_file: job.use_temp_file,
            })
            .await;
        let (root, item) = (local_dir.to_owned(), job.name.clone());
        let changed = off_thread(
            "could not finish moving the checked download into place",
            move || fetch::resume_swap(&root, &item),
        )
        .await?
        .unwrap_or_default();
        if !changed.is_empty() {
            return Ok(Done::Kept(changed_after_placing(&changed)));
        }
        let _ = tx
            .send(Event::Verifying {
                name: job.name.clone(),
            })
            .await;
        let mut in_place = job.clone();
        in_place.local_dir = local_dir.to_owned();
        let checked = tokio::select! {
            c = verify::verify(lister, &in_place) => c?,
            () = stop.stopped() => {
                return Err(TransferError::new(
                    TransferErrorKind::Stopped,
                    "stopped while checking against the seedbox",
                ));
            }
        };
        return match checked {
            verify::Checked::Same { copy, .. } => {
                let here = scan_here(local_dir.to_owned()).await;
                let copy = verify::with_trees(copy, remote, here.as_ref());
                placing(Some(copy)).await;
                Ok(Done::Checked(copy))
            }
            verify::Checked::Unchecked(why) => {
                placing(None).await;
                Ok(Done::Unchecked(why))
            }
            verify::Checked::Differs(_) | verify::Checked::Changed(_) => Err(TransferError::new(
                TransferErrorKind::Temporary,
                "the copy moved into place no longer matches the seedbox; it is downloaded again",
            )),
        };
    }
    {
        let dir = placement.dir.clone();
        blocking(
            "could not create the fetch folder",
            Box::new(move || std::fs::create_dir_all(dir)),
        )
        .await?;
    }
    if placement.seed {
        // Probably SeedSync's own unfinished download, but not surely: it
        // is never written to. A copy goes on in the fetch folder instead.
        // A stop ends the copy too.
        let (stop, _) = StopHandle::new();
        let _ = tx
            .send(Event::Started {
                name: job.name.clone(),
                stop: stop.clone(),
                temp_file: job.use_temp_file,
            })
            .await;
        let (root, item, is_dir) = (local_dir.to_owned(), job.name.clone(), job.is_dir);
        let asked = stop.clone();
        let copied = tokio::task::spawn_blocking(move || {
            fetch::seed(&root, &item, is_dir, &|| asked.is_stopped())
        })
        .await;
        if stop.is_stopped() {
            return Err(TransferError::new(
                TransferErrorKind::Stopped,
                "stopped while copying the unfinished download",
            ));
        }
        match copied {
            Ok(Ok(fetch::Seeded::Copied)) => {
                info!(name = %job.name, "continuing a copy of the unfinished download in the fetch folder")
            }
            Ok(Ok(fetch::Seeded::Afresh(e))) => {
                warn!(name = %job.name, error = %e, "could not copy the unfinished download; downloading it afresh beside it")
            }
            // Nobody could tell later which version of it was there, so
            // nothing is downloaded that would replace it: tried again.
            Ok(Err(e)) => {
                return Err(TransferError::new(
                    TransferErrorKind::Temporary,
                    format!("could not copy the unfinished download to carry on: {e}"),
                ));
            }
            Err(e) => {
                return Err(TransferError::new(
                    TransferErrorKind::Temporary,
                    format!("could not copy the unfinished download to carry on: {e}"),
                ));
            }
        }
    }
    let t = engine.start(job).await?;
    let stop = t.stop_handle();
    let _ = tx
        .send(Event::Started {
            name: job.name.clone(),
            stop: stop.clone(),
            temp_file: job.use_temp_file,
        })
        .await;
    let ended = t.wait().await;
    // Record which file this download is, whatever the outcome, so one the
    // user puts there instead later is never taken for SeedSync's.
    {
        let (dir, name) = (placement.dir.clone(), job.name.clone());
        let _ = tokio::task::spawn_blocking(move || seedsync_transfer::partial::stamp(&dir, &name))
            .await;
    }
    ended?;
    let _ = tx
        .send(Event::Verifying {
            name: job.name.clone(),
        })
        .await;
    // lftp never syncs; make the copy durable before it can count as
    // checked (a checked copy may be deleted on the seedbox).
    {
        let (dir, name) = (placement.dir.clone(), job.name.clone());
        blocking(
            "could not save the download to disk",
            Box::new(move || fetch::flush(&dir, &name)),
        )
        .await?;
    }
    let checked = tokio::select! {
        c = verify::verify(lister, job) => c?,
        () = stop.stopped() => {
            return Err(TransferError::new(
                TransferErrorKind::Stopped,
                "stopped while checking against the seedbox",
            ));
        }
    };
    let (dir, name, is_dir) = (placement.dir.clone(), job.name.clone(), job.is_dir);
    let local_dir = local_dir.to_owned();
    let temp_names = job.use_temp_file;
    // Moves the checked files into the download folder, each with the
    // checksum it was checked with.
    let swap = |sums: Vec<(PathBuf, [u8; 32])>, over: fetch::Over| {
        let root = dir.join(&name);
        let verified: Vec<(PathBuf, [u8; 32])> = sums
            .into_iter()
            .filter_map(|(path, sha)| {
                path.strip_prefix(&root)
                    .ok()
                    .map(|rel| (rel.to_owned(), sha))
            })
            .collect();
        let (ld, item) = (local_dir.clone(), name.clone());
        off_thread(
            "could not move the checked download into place",
            move || fetch::swap_in(&ld, &item, &verified, temp_names, over),
        )
    };
    // An unfinished download continued from a copy, changed in the
    // download folder since it was copied: that version is kept.
    let edited = {
        let (root, item) = (local_dir.clone(), name.clone());
        off_thread("could not look at the download folder", move || {
            Ok(seedsync_transfer::partial::changed_since_copied(
                &root, &item,
            ))
        })
        .await?
    };
    // Lets the new copy go; what is in the download folder stays, and from
    // now on it is a file like any other there.
    let keep_theirs = || {
        let (root, item) = (local_dir.clone(), name.clone());
        blocking(
            "could not remove the new copy",
            Box::new(move || {
                fetch::drop_staged(&root, &item)?;
                seedsync_transfer::partial::release(&root, &item)
            }),
        )
    };
    let changed_here = || {
        Done::Kept(
            "the unfinished download here was changed after SeedSync copied it to carry on, \
             so it was kept and the new copy let go; queue it again to replace it"
                .to_owned(),
        )
    };
    if edited
        && !matches!(
            checked,
            verify::Checked::Differs(_) | verify::Checked::Changed(_)
        )
    {
        keep_theirs().await?;
        return Ok(changed_here());
    }
    match checked {
        verify::Checked::Same { copy, sums, .. } => {
            // The copy as it is now in the fetch folder (moving it keeps
            // every size and date).
            let here = scan_here(dir.clone()).await;
            let copy = verify::with_trees(copy, remote, here.as_ref());
            placing(Some(copy)).await;
            match swap(sums, fetch::Over::SameName).await? {
                fetch::Swapped::Done(changed) if changed.is_empty() => Ok(Done::Checked(copy)),
                fetch::Swapped::Done(changed) => Ok(Done::Kept(changed_after_placing(&changed))),
                // Changed since the look above.
                fetch::Swapped::InTheWay(what) => {
                    info!(name = %job.name, there = %what.display(), "changed just before it was to be replaced; kept");
                    keep_theirs().await?;
                    Ok(changed_here())
                }
            }
        }
        verify::Checked::Unchecked(why) => {
            // A copy that couldn't be checked never replaces anything:
            // it goes into place only where nothing is in its way but
            // SeedSync's own unfinished download it continued, and
            // otherwise what is there is kept and the copy let go.
            let (root, item) = (local_dir.clone(), name.clone());
            let free = off_thread("could not look at the download folder", move || {
                Ok(fetch::nothing_in_the_way(&root, &item, is_dir))
            })
            .await?;
            let kept = |why: String| {
                Done::Kept(format!(
                    "couldn't check the new copy against the seedbox ({why}), so the copy that was already here was kept"
                ))
            };
            if !free {
                keep_theirs().await?;
                return Ok(kept(why));
            }
            placing(None).await;
            let (d, item) = (dir.clone(), name.clone());
            let sums = off_thread("could not read the download", move || {
                fetch::sums_of(&d, &item)
            })
            .await?;
            // Reading the download can take minutes. Anything that arrived
            // or changed in the download folder meanwhile is seen here and
            // stays.
            match swap(sums, fetch::Over::Nothing).await? {
                fetch::Swapped::Done(changed) if changed.is_empty() => Ok(Done::Unchecked(why)),
                fetch::Swapped::Done(changed) => Ok(Done::Kept(changed_after_placing(&changed))),
                fetch::Swapped::InTheWay(what) => {
                    info!(name = %job.name, there = %what.display(), "arrived while the unchecked copy was read; kept");
                    keep_theirs().await?;
                    Ok(kept(why))
                }
            }
        }
        verify::Checked::Differs(files) => {
            let count = files.len();
            let not_here = files
                .iter()
                .filter(|f| std::fs::symlink_metadata(f).map_or(true, |m| !m.is_file()))
                .count();
            let first = files
                .first()
                .and_then(|f| f.strip_prefix(&placement.dir).ok())
                .map(|f| f.display().to_string())
                .unwrap_or_default();
            // Only SeedSync's own download is touched: the files that came
            // out wrong are fetched again.
            let shown = job.name.clone();
            let removed = off_thread("could not remove a download that didn't match", move || {
                fetch::discard(&dir, &shown, is_dir, &files)
            })
            .await?;
            Err(TransferError::new(
                TransferErrorKind::Mismatch,
                if !removed {
                    format!(
                        "'{first}' did not match the seedbox; the copy here may not be SeedSync's \
                         own, so it is left as it is and the next try downloads beside it"
                    )
                } else if not_here > 0 {
                    format!(
                        "{not_here} of the seedbox's files (first '{first}') weren't downloaded; \
                         links inside a folder on the seedbox are not downloaded"
                    )
                } else if count == 1 {
                    format!("'{first}' did not match the seedbox and is downloaded again")
                } else {
                    format!(
                        "{count} files (first '{first}') did not match the seedbox and are downloaded again"
                    )
                },
            ))
        }
        verify::Checked::Changed(why) => {
            // An older version than the seedbox has now: fetched again from
            // the start, in SeedSync's own download only.
            let files: Vec<PathBuf> = if is_dir {
                job.files
                    .iter()
                    .map(|(rel, _)| dir.join(&name).join(rel))
                    .collect()
            } else {
                vec![dir.join(&name)]
            };
            let removed = off_thread("could not remove an outdated download", move || {
                fetch::discard(&dir, &name, is_dir, &files)
            })
            .await?;
            Err(TransferError::new(
                TransferErrorKind::RemoteChanged,
                if removed {
                    format!("{why}; downloading it again")
                } else {
                    format!(
                        "{why}; the copy here may not be SeedSync's own, so it is left as it is \
                         and the next try downloads beside it"
                    )
                },
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_file_sizes_lists_every_file_by_path() {
        let dir = ScannedFile::dir(
            "Show",
            None,
            vec![
                ScannedFile::file("e01.mkv", 5, None),
                ScannedFile::file("..", 9, None),
                ScannedFile::dir("Sub", None, vec![ScannedFile::file("e02.mkv", 7, None)]),
            ],
        );
        let mut files = remote_file_sizes(&dir);
        files.sort();
        assert_eq!(files, [("Sub/e02.mkv".into(), 7), ("e01.mkv".into(), 5)]);
    }
}
