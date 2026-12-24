//! Supervisor behaviour with a scripted engine and seedbox, so every failure
//! class can be produced on demand and checked quickly.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use seedsync_core::{
    AutoQueuePattern, Command, FileState, Phase, ScannedFile, Settings, TransferEngine,
};
use seedsync_extract::ExtractError;
use seedsync_remote::{RemoteDigest, RemoteError};
use seedsync_store::Store;
use seedsync_supervisor::{
    Backend, BackendFactory, FixAction, Listing, PinnedHostKey, ProblemId, ProgressFn,
    RemoteLister, RemoteState, Snapshot, SupervisorConfig, SupervisorHandle, Unpacker, spawn,
};
use seedsync_transfer::{
    Engine, StopHandle, Transfer, TransferError, TransferErrorKind as K, TransferJob, partial,
};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::watch;

// ---------- a scripted seedbox and engine ----------

#[derive(Debug, Clone, Copy)]
enum Plan {
    /// Write the file and finish.
    Succeed,
    /// Fail at once with this class.
    Fail(K),
    /// Write nothing and wait until stopped.
    Hang,
    /// Wait until stopped, then finish anyway (a download that completes
    /// just as it is told to stop).
    FinishAfterStop,
}

#[derive(Debug, Clone, Copy)]
enum Unpack {
    /// Report progress, write `<name>.unpacked` next to it and finish.
    Succeed,
    /// Fail at once with this error.
    Fail(fn() -> ExtractError),
    /// Wait until stopped.
    Hang,
    /// Wait until stopped, then report success anyway.
    FinishAfterStop,
}

#[derive(Debug, Default)]
struct World {
    remote: Vec<ScannedFile>,
    remote_error: Option<fn() -> RemoteError>,
    scans: usize,
    plans: HashMap<String, VecDeque<Plan>>,
    started: Vec<String>,
    running_now: usize,
    max_running: usize,
    forgot_key: bool,
    unpack_plans: HashMap<String, VecDeque<Unpack>>,
    unpacked: Vec<String>,
    unpacking_now: usize,
    max_unpacking: usize,
    deleted_remote: Vec<String>,
    /// Each file a seedbox delete removed.
    deleted_files: Vec<String>,
    /// Files that appear on the seedbox as the next scan after a checksum
    /// lists it, each once (top-level name, file).
    appear_after_sum: Vec<(String, ScannedFile)>,
    engines_used: Vec<TransferEngine>,
    /// Each start, and whether it was told to use a temporary name.
    temp_names: Vec<(String, bool)>,
    /// The folder each start was given, in order.
    dirs: Vec<PathBuf>,
    /// The host key the fake seedbox shows (`SHA256:fake` when unset).
    host_key: Option<String>,
    /// Its public key line, if any.
    host_public_key: Option<String>,
    /// The pinned fingerprint each scan ran with.
    scan_pins: Vec<Option<String>>,
    /// The pin each backend was built with.
    builds: Vec<PinnedHostKey>,
    /// Report listings as partial (some entries unreadable).
    partial: bool,
    /// Seedbox checksums that differ from what the fake engine writes,
    /// each used once (by path under the seedbox folder).
    bad_sums: HashMap<String, usize>,
    /// The seedbox has no sha256sum.
    no_sum_tool: bool,
    sums_asked: Vec<String>,
    /// Files whose seedbox copy changes while it is checked, each used
    /// once.
    changing: HashMap<String, usize>,
    /// Paths (under the download folder) the fake engine leaves out, as
    /// the real engines leave out links inside a folder.
    not_written: Vec<String>,
    /// How long each seedbox checksum takes.
    sum_delay: Duration,
}

#[derive(Debug, Clone)]
struct Fake(Arc<Mutex<World>>);

impl Fake {
    fn new() -> Self {
        Self(Arc::default())
    }
    fn with<T>(&self, f: impl FnOnce(&mut World) -> T) -> T {
        f(&mut self.0.lock().unwrap())
    }
    fn set_remote(&self, files: Vec<ScannedFile>) {
        self.with(|w| w.remote = files);
    }
    fn plan(&self, name: &str, plans: &[Plan]) {
        self.with(|w| w.plans.insert(name.into(), plans.iter().cloned().collect()));
    }
    fn started(&self, name: &str) -> usize {
        self.with(|w| w.started.iter().filter(|n| *n == name).count())
    }
    fn plan_unpack(&self, name: &str, plans: &[Unpack]) {
        self.with(|w| {
            w.unpack_plans
                .insert(name.into(), plans.iter().cloned().collect())
        });
    }
    fn unpacked(&self, name: &str) -> usize {
        self.with(|w| w.unpacked.iter().filter(|n| *n == name).count())
    }
}

#[derive(Debug)]
struct FakeLister(Fake, PinnedHostKey);

impl RemoteLister for FakeLister {
    async fn scan(&mut self) -> Result<Listing, RemoteError> {
        self.0.with(|w| {
            w.scans += 1;
            w.scan_pins.push(self.1.fingerprint.clone());
            match w.remote_error {
                Some(make) => Err(make()),
                None => {
                    let mut files = w.remote.clone();
                    files.sort_by(|a, b| a.name.cmp(&b.name));
                    Ok(Listing {
                        files,
                        complete: !w.partial,
                    })
                }
            }
        })
    }
    fn host_key(&mut self) -> Option<String> {
        Some(
            self.0
                .with(|w| w.host_key.clone())
                .unwrap_or_else(|| "SHA256:fake".into()),
        )
    }
    fn host_public_key(&mut self) -> Option<String> {
        self.0.with(|w| w.host_public_key.clone())
    }
    async fn disconnect(&mut self) {}
    async fn delete(&mut self, name: &str) -> Result<(), RemoteError> {
        self.0.with(|w| {
            w.deleted_remote.push(name.to_owned());
            w.remote.retain(|f| f.name != name);
        });
        Ok(())
    }
    async fn delete_files(&mut self, name: &str, files: &[String]) -> Result<(), RemoteError> {
        fn prune(f: &mut ScannedFile, at: &str, files: &[String]) -> bool {
            if f.is_dir {
                f.children
                    .retain_mut(|c| prune(c, &format!("{at}/{}", c.name), files));
                f.size = f.children.iter().map(|c| c.size).sum();
                !f.children.is_empty()
            } else {
                !files.iter().any(|x| x == at)
            }
        }
        self.0.with(|w| {
            w.deleted_remote.push(name.to_owned());
            w.deleted_files.extend(files.iter().cloned());
            w.remote
                .retain_mut(|f| f.name != name || prune(f, name, files));
        });
        Ok(())
    }
    async fn digest(&mut self, rel: &str, _: Duration) -> Result<RemoteDigest, RemoteError> {
        let delay = self.0.with(|w| w.sum_delay);
        tokio::time::sleep(delay).await;
        self.0.with(|w| {
            w.sums_asked.push(rel.to_owned());
            // The fake engine writes zeros of the listed size.
            let mut parts = rel.split('/');
            let top = parts.next().unwrap_or_default();
            let mut node = w.remote.iter().find(|f| f.name == top);
            for p in parts {
                node = node.and_then(|n| n.children.iter().find(|c| c.name == p));
            }
            let Some(node) = node else {
                return Ok(RemoteDigest {
                    before: None,
                    after: None,
                    sha256: None,
                });
            };
            let stat = Some((node.size, node.modified));
            let mut after = stat;
            if let Some(left) = w.changing.get_mut(rel)
                && *left > 0
            {
                *left -= 1;
                after = Some((node.size, node.modified.map(|t| t + 1)));
            }
            let mut sum: [u8; 32] = Sha256::digest(vec![0u8; node.size as usize]).into();
            for (top, f) in std::mem::take(&mut w.appear_after_sum) {
                if let Some(d) = w.remote.iter_mut().find(|d| d.name == top) {
                    d.size += f.size;
                    d.children.push(f);
                }
            }
            if let Some(left) = w.bad_sums.get_mut(rel)
                && *left > 0
            {
                *left -= 1;
                sum[0] ^= 1;
            }
            Ok(RemoteDigest {
                before: stat,
                after,
                sha256: (!w.no_sum_tool).then_some(sum),
            })
        })
    }
}

#[derive(Debug)]
struct FakeUnpacker(Fake);

impl Unpacker for FakeUnpacker {
    async fn unpack(
        &self,
        _local_root: PathBuf,
        name: String,
        out_base: PathBuf,
        _overwrite: bool,
        mut progress: ProgressFn,
        mut stop: watch::Receiver<bool>,
    ) -> Result<(), ExtractError> {
        let plan = self.0.with(|w| {
            w.unpacked.push(name.clone());
            w.unpacking_now += 1;
            w.max_unpacking = w.max_unpacking.max(w.unpacking_now);
            w.unpack_plans
                .get_mut(&name)
                .and_then(VecDeque::pop_front)
                .unwrap_or(Unpack::Succeed)
        });
        let result = match plan {
            Unpack::Succeed => {
                progress(50);
                tokio::time::sleep(Duration::from_millis(30)).await;
                progress(100);
                std::fs::write(out_base.join(format!("{name}.unpacked")), b"x").unwrap();
                Ok(())
            }
            Unpack::Fail(make) => Err(make()),
            Unpack::Hang | Unpack::FinishAfterStop => {
                progress(10);
                while !*stop.borrow() {
                    if stop.changed().await.is_err() {
                        break;
                    }
                }
                if matches!(plan, Unpack::Hang) {
                    Err(ExtractError::Stopped)
                } else {
                    Ok(())
                }
            }
        };
        self.0.with(|w| w.unpacking_now -= 1);
        result
    }
}

#[derive(Debug)]
struct FakeEngine(Fake, TransferEngine);

#[derive(Debug)]
struct FakeTransfer {
    world: Fake,
    plan: Plan,
    job: TransferJob,
    stop: StopHandle,
    stop_rx: watch::Receiver<bool>,
}

impl Engine for FakeEngine {
    type Running = FakeTransfer;
    async fn start(&self, job: &TransferJob) -> Result<FakeTransfer, TransferError> {
        // Like the real engines: claim the target, never write over
        // something that isn't SeedSync's.
        if let Err(e) = partial::take(&job.local_dir, &job.name, job.is_dir).unwrap() {
            return Err(TransferError::new(K::LocalExists, e.to_string()));
        }
        let plan = self.0.with(|w| {
            w.started.push(job.name.clone());
            w.temp_names.push((job.name.clone(), job.use_temp_file));
            w.dirs.push(job.local_dir.clone());
            w.engines_used.push(self.1);
            w.running_now += 1;
            w.max_running = w.max_running.max(w.running_now);
            w.plans
                .get_mut(&job.name)
                .and_then(VecDeque::pop_front)
                .unwrap_or(Plan::Succeed)
        });
        let (stop, stop_rx) = StopHandle::new();
        Ok(FakeTransfer {
            world: self.0.clone(),
            plan,
            job: job.clone(),
            stop,
            stop_rx,
        })
    }
}

impl Transfer for FakeTransfer {
    fn stop_handle(&self) -> StopHandle {
        self.stop.clone()
    }
    async fn wait(mut self) -> Result<(), TransferError> {
        let size = self.job.expected_size.unwrap_or(1);
        let result = match self.plan {
            Plan::Succeed => {
                tokio::time::sleep(Duration::from_millis(20)).await;
                // Copy what the seedbox has under that name.
                let remote = self
                    .world
                    .with(|w| w.remote.iter().find(|f| f.name == self.job.name).cloned());
                match remote {
                    Some(tree) => {
                        write_tree(&self.job.local_dir, &tree);
                        for p in self.world.with(|w| w.not_written.clone()) {
                            let _ = std::fs::remove_file(self.job.local_dir.join(p));
                        }
                    }
                    None => std::fs::write(
                        self.job.local_dir.join(&self.job.name),
                        vec![0u8; size as usize],
                    )
                    .unwrap(),
                }
                // Like lftp and the native engine: a finished file has no
                // progress file.
                let _ = std::fs::remove_file(
                    self.job
                        .local_dir
                        .join(format!("{}.lftp-pget-status", self.job.name)),
                );
                Ok(())
            }
            Plan::Fail(kind) => Err(TransferError {
                kind,
                message: format!("scripted {kind:?}"),
            }),
            Plan::Hang | Plan::FinishAfterStop => {
                while !*self.stop_rx.borrow() {
                    if self.stop_rx.changed().await.is_err() {
                        break;
                    }
                }
                if matches!(self.plan, Plan::Hang) {
                    Err(TransferError {
                        kind: K::Stopped,
                        message: "stopped".into(),
                    })
                } else {
                    Ok(())
                }
            }
        };
        self.world.with(|w| w.running_now -= 1);
        result
    }
}

fn write_tree(dir: &Path, f: &ScannedFile) {
    let path = dir.join(&f.name);
    if f.is_dir {
        std::fs::create_dir_all(&path).unwrap();
        for c in &f.children {
            write_tree(&path, c);
        }
    } else {
        std::fs::write(path, vec![0u8; f.size as usize]).unwrap();
    }
}

impl BackendFactory for Fake {
    type Engine = FakeEngine;
    type Lister = FakeLister;
    type Unpacker = FakeUnpacker;
    fn build(&self, settings: &Settings, pin: &PinnedHostKey) -> Backend<FakeEngine, FakeLister> {
        self.with(|w| w.builds.push(pin.clone()));
        Backend {
            engine: FakeEngine(self.clone(), settings.lftp.transfer_engine),
            lister: FakeLister(self.clone(), pin.clone()),
        }
    }
    fn forget_host_key(&self) -> std::io::Result<()> {
        self.with(|w| w.forgot_key = true);
        Ok(())
    }
    fn unpacker(&self) -> FakeUnpacker {
        FakeUnpacker(self.clone())
    }
}

// ---------- helpers ----------

fn nz(v: u32) -> NonZeroU32 {
    NonZeroU32::new(v).unwrap()
}

fn settings(local: &Path) -> Settings {
    let mut s = Settings::default();
    s.lftp.remote_address = "seedbox.test".into();
    s.lftp.remote_username = "seed".into();
    s.lftp.remote_password = seedsync_core::Secret::new("pw");
    s.lftp.remote_path = "/data".into();
    s.lftp.local_path = local.to_string_lossy().into_owned();
    s.lftp.num_max_parallel_downloads = nz(2);
    s.controller.interval_ms_remote_scan = nz(50);
    s.controller.interval_ms_local_scan = nz(50);
    s.controller.interval_ms_downloading_scan = nz(50);
    s
}

fn config() -> SupervisorConfig {
    SupervisorConfig {
        stall_timeout: Duration::from_secs(30),
        disk_recheck: Duration::from_millis(200),
        problem_retry: Duration::from_secs(600),
        backoff: seedsync_core::Backoff {
            initial: Duration::from_millis(20),
            max: Duration::from_millis(100),
            ..Default::default()
        },
        attempts_before_problem: 3,
        tick: Duration::from_millis(10),
    }
}

struct Env {
    _dir: tempfile::TempDir,
    config_dir: PathBuf,
    local: PathBuf,
    fake: Fake,
}

impl Env {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let config_dir = dir.path().join("config");
        let local = dir.path().join("downloads");
        std::fs::create_dir_all(&local).unwrap();
        let (mut store, _) = Store::open(&config_dir).unwrap();
        store.save_settings(&settings(&local)).unwrap();
        Self {
            _dir: dir,
            config_dir,
            local,
            fake: Fake::new(),
        }
    }

    fn start(&self) -> SupervisorHandle {
        self.start_with(config())
    }

    fn start_with(&self, config: SupervisorConfig) -> SupervisorHandle {
        let (store, _) = Store::open(&self.config_dir).unwrap();
        spawn(store, self.fake.clone(), config)
    }
}

fn file(name: &str, size: u64) -> ScannedFile {
    ScannedFile::file(name, size, Some(1))
}

async fn wait_for(
    h: &SupervisorHandle,
    what: &str,
    cond: impl Fn(&Snapshot) -> bool,
) -> Arc<Snapshot> {
    let mut rx = h.subscribe();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        {
            let snap = rx.borrow_and_update().clone();
            if cond(&snap) {
                return snap;
            }
        }
        match tokio::time::timeout_at(deadline, rx.changed()).await {
            Ok(Ok(())) => {}
            _ => panic!(
                "timed out waiting for: {what}\nlast snapshot: {:#?}",
                h.snapshot()
            ),
        }
    }
}

fn state(s: &Snapshot, name: &str) -> Option<FileState> {
    s.files.iter().find(|f| f.name == name).map(|f| f.state)
}

fn has_problem(s: &Snapshot, id: &ProblemId) -> bool {
    s.problems.iter().any(|p| &p.id == id)
}

// ---------- tests ----------

#[tokio::test]
async fn auto_queue_downloads_new_files_and_remembers_them() {
    let env = Env::new();
    env.fake.set_remote(vec![
        file("a.mkv", 10),
        ScannedFile::dir("Show", Some(1), vec![file("e1", 4)]),
    ]);
    let h = env.start();
    let snap = wait_for(&h, "both downloaded", |s| {
        state(s, "a.mkv") == Some(FileState::Downloaded)
            && state(s, "Show") == Some(FileState::Downloaded)
    })
    .await;
    assert!(snap.queue.is_empty());
    assert!(snap.problems.is_empty(), "{:?}", snap.problems);
    assert!(
        snap.notices
            .iter()
            .any(|n| n.text.contains("Downloaded 'a.mkv'"))
    );
    h.shutdown().await;
    let (store, _) = Store::open(&env.config_dir).unwrap();
    let hist = store.download_history().unwrap();
    assert_eq!(hist.get("a.mkv"), Some(&Some(10)));
    assert_eq!(
        store
            .value(seedsync_supervisor::HOST_KEY)
            .unwrap()
            .as_deref(),
        Some("SHA256:fake")
    );
}

#[tokio::test]
async fn moved_files_are_not_downloaded_again_until_asked() {
    let env = Env::new();
    env.fake.set_remote(vec![file("a.mkv", 10)]);
    let h = env.start();
    wait_for(&h, "downloaded", |s| {
        state(s, "a.mkv") == Some(FileState::Downloaded)
    })
    .await;
    h.shutdown().await;

    // The user moves the file out, and SeedSync restarts (every file looks
    // new to auto-queue after a restart).
    std::fs::remove_file(env.local.join("a.mkv")).unwrap();
    let h = env.start();
    let snap = wait_for(&h, "listed as previously downloaded", |s| {
        s.previously_downloaded
            .iter()
            .any(|p| p.name == "a.mkv" && p.protected)
    })
    .await;
    assert_eq!(state(&snap, "a.mkv"), Some(FileState::Deleted));
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(env.fake.started("a.mkv"), 1, "must not download again");

    // One click brings it back.
    h.download_again("a.mkv").await.unwrap();
    wait_for(&h, "downloaded again", |s| {
        state(s, "a.mkv") == Some(FileState::Downloaded)
    })
    .await;
    assert_eq!(env.fake.started("a.mkv"), 2);
    h.shutdown().await;
}

#[tokio::test]
async fn protection_off_for_a_folder_lets_it_sync_again() {
    let env = Env::new();
    env.fake.set_remote(vec![ScannedFile::dir(
        "Show",
        Some(1),
        vec![file("e1", 4), file("e2", 4)],
    )]);
    let h = env.start();
    wait_for(&h, "downloaded", |s| {
        state(s, "Show") == Some(FileState::Downloaded)
    })
    .await;
    // Move one episode out: folder is partial, but protected.
    std::fs::remove_file(env.local.join("Show/e1")).unwrap();
    h.shutdown().await;
    let h = env.start();
    wait_for(&h, "protected", |s| {
        s.previously_downloaded.iter().any(|p| p.name == "Show")
    })
    .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(env.fake.started("Show"), 1);
    // A partly moved folder would have been picked up by the old rules; the
    // skip is logged so the user knows why.
    assert!(
        h.snapshot()
            .notices
            .iter()
            .any(|n| n.text.contains("Skipped 'Show'"))
    );

    h.set_redownload_allowed("Show", true).await.unwrap();
    wait_for(&h, "synced again", |s| {
        state(s, "Show") == Some(FileState::Downloaded)
    })
    .await;
    assert_eq!(env.fake.started("Show"), 2);
    h.shutdown().await;
}

#[tokio::test]
async fn folder_that_grew_on_the_seedbox_downloads_the_new_part() {
    let env = Env::new();
    env.fake.set_remote(vec![ScannedFile::dir(
        "Season",
        Some(1),
        vec![file("e1", 4)],
    )]);
    let h = env.start();
    wait_for(&h, "downloaded", |s| {
        state(s, "Season") == Some(FileState::Downloaded)
    })
    .await;
    env.fake.set_remote(vec![ScannedFile::dir(
        "Season",
        Some(1),
        vec![file("e1", 4), file("e2", 4)],
    )]);
    wait_for(&h, "second download", |_| env.fake.started("Season") == 2).await;
    h.shutdown().await;
}

#[tokio::test]
async fn temporary_failures_retry_then_succeed() {
    let env = Env::new();
    env.fake.set_remote(vec![file("a", 5)]);
    env.fake.plan(
        "a",
        &[
            Plan::Fail(K::Temporary),
            Plan::Fail(K::Temporary),
            Plan::Succeed,
        ],
    );
    let h = env.start();
    let snap = wait_for(&h, "downloaded", |s| {
        state(s, "a") == Some(FileState::Downloaded)
    })
    .await;
    assert_eq!(env.fake.started("a"), 3);
    assert!(snap.notices.iter().any(|n| n.text.contains("retrying in")));
    assert!(!has_problem(&snap, &ProblemId::DownloadFailing("a".into())));
    h.shutdown().await;
}

#[tokio::test]
async fn repeated_failures_show_a_problem_with_fix_buttons() {
    let env = Env::new();
    env.fake.set_remote(vec![file("a", 5)]);
    env.fake.plan("a", &[Plan::Fail(K::Temporary); 6]);
    let h = env.start();
    let snap = wait_for(&h, "problem shown", |s| {
        has_problem(s, &ProblemId::DownloadFailing("a".into()))
    })
    .await;
    let p = snap
        .problems
        .iter()
        .find(|p| p.id == ProblemId::DownloadFailing("a".into()))
        .unwrap();
    assert!(p.actions.contains(&FixAction::RestartDownload("a".into())));
    assert!(!p.steps.is_empty());
    let q = snap.queue.iter().find(|q| q.name == "a").unwrap();
    assert!(q.attempts >= 3 && q.last_error.is_some());

    // Remove from queue works.
    h.fix(FixAction::ClearJob("a".into())).await.unwrap();
    let snap = wait_for(&h, "cleared", |s| s.queue.is_empty()).await;
    assert!(!has_problem(&snap, &ProblemId::DownloadFailing("a".into())));
    h.shutdown().await;
}

#[tokio::test]
async fn seedbox_down_shows_one_card_not_one_per_download() {
    let env = Env::new();
    env.fake.set_remote(vec![file("a", 5)]);
    env.fake.plan("a", &[Plan::Fail(K::Temporary); 20]);
    let h = env.start();
    wait_for(&h, "download problem", |s| {
        has_problem(s, &ProblemId::DownloadFailing("a".into()))
    })
    .await;
    env.fake.with(|w| {
        w.remote_error = Some(|| RemoteError::Connect {
            host: "seedbox.test".into(),
            port: 22,
            source: std::io::Error::from(std::io::ErrorKind::ConnectionRefused),
        })
    });
    let snap = wait_for(&h, "only the seedbox card", |s| {
        has_problem(s, &ProblemId::SeedboxUnreachable)
    })
    .await;
    assert!(
        !has_problem(&snap, &ProblemId::DownloadFailing("a".into())),
        "{:?}",
        snap.problems
    );
    // The download itself still shows its retry state.
    assert!(snap.queue.iter().any(|q| q.name == "a" && q.attempts >= 3));
    h.shutdown().await;
}

#[tokio::test]
async fn login_refused_pauses_downloads_until_settings_change() {
    let env = Env::new();
    env.fake.set_remote(vec![file("a", 5), file("b", 5)]);
    env.fake.plan("a", &[Plan::Fail(K::Auth)]);
    let mut cfg = config();
    cfg.attempts_before_problem = 99;
    let h = env.start_with(cfg);
    let snap = wait_for(&h, "paused", |s| has_problem(s, &ProblemId::LoginRefused)).await;
    assert!(snap.activity.paused_because.is_some());
    // The next successful scan proves the login works again and resumes.
    let snap = wait_for(&h, "resumed", |s| {
        state(s, "a") == Some(FileState::Downloaded) && state(s, "b") == Some(FileState::Downloaded)
    })
    .await;
    assert!(!has_problem(&snap, &ProblemId::LoginRefused));
    h.shutdown().await;
}

#[tokio::test]
async fn seedbox_login_failure_is_not_hammered() {
    let env = Env::new();
    env.fake.with(|w| {
        w.remote_error = Some(|| RemoteError::AuthFailed {
            user: "seed".into(),
            method: "password",
        })
    });
    let h = env.start();
    let snap = wait_for(&h, "login problem", |s| {
        has_problem(s, &ProblemId::LoginRefused)
    })
    .await;
    assert!(matches!(snap.remote, RemoteState::Failed { .. }));
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(
        env.fake.with(|w| w.scans),
        1,
        "a refused login must not be retried in a loop"
    );

    // Fixing the password in settings tries again at once.
    env.fake.with(|w| w.remote_error = None);
    env.fake.set_remote(vec![file("a", 1)]);
    let mut s = settings(&env.local);
    s.lftp.remote_password = seedsync_core::Secret::new("new-pw");
    h.update_settings(s).await.unwrap();
    wait_for(&h, "recovered", |s| {
        s.remote == RemoteState::Connected && s.problems.is_empty()
    })
    .await;
    h.shutdown().await;
}

#[tokio::test]
async fn unreachable_seedbox_retries_and_reports() {
    let env = Env::new();
    env.fake.with(|w| {
        w.remote_error = Some(|| RemoteError::Connect {
            host: "seedbox.test".into(),
            port: 22,
            source: std::io::Error::from(std::io::ErrorKind::ConnectionRefused),
        })
    });
    let h = env.start();
    let snap = wait_for(&h, "unreachable problem", |s| {
        has_problem(s, &ProblemId::SeedboxUnreachable)
    })
    .await;
    assert!(matches!(snap.remote, RemoteState::Retrying { .. }));
    assert!(!snap.problems[0].blocks_downloads);
    env.fake.with(|w| w.remote_error = None);
    let snap = wait_for(&h, "reconnected", |s| s.remote == RemoteState::Connected).await;
    assert!(!has_problem(&snap, &ProblemId::SeedboxUnreachable));
    assert!(
        snap.notices
            .iter()
            .any(|n| n.text.contains("Connected to the seedbox again"))
    );
    h.shutdown().await;
}

#[tokio::test]
async fn changed_host_key_needs_the_user_to_accept() {
    let env = Env::new();
    env.fake.with(|w| {
        w.remote_error = Some(|| RemoteError::HostKeyChanged {
            expected: "old".into(),
            actual: "new".into(),
        })
    });
    let h = env.start();
    let snap = wait_for(&h, "host key problem", |s| {
        has_problem(s, &ProblemId::HostKeyChanged)
    })
    .await;
    let p = &snap.problems[0];
    assert!(p.blocks_downloads && p.actions == [FixAction::AcceptNewHostKey]);
    env.fake.with(|w| w.remote_error = None);
    h.fix(FixAction::AcceptNewHostKey).await.unwrap();
    wait_for(&h, "connected", |s| s.remote == RemoteState::Connected).await;
    assert!(env.fake.with(|w| w.forgot_key));
    h.shutdown().await;
}

/// An OpenSSH key line and its `ssh-keygen -lf` fingerprint.
const KEY_LINE: &str =
    "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIPe7a8CXyCuRiHah+8O0+sEkfW7YscvvreugN9RMwkYy";
const KEY_FP: &str = "SHA256:CUQjfaMYilS+QcHyMCHx8TkCIP1kRUIldVH1He7fpdM";

/// Review finding: after the first pin only the engine was rebuilt, so the
/// scanner reconnected unpinned. Every scan after the first must run with
/// the pin, and the engine gets the matching public key.
#[tokio::test]
async fn first_pin_applies_to_the_scanner_and_the_engine() {
    let env = Env::new();
    env.fake.with(|w| {
        w.host_key = Some(KEY_FP.into());
        w.host_public_key = Some(KEY_LINE.into());
    });
    let h = env.start();
    wait_for(&h, "connected", |s| s.remote == RemoteState::Connected).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while env.fake.with(|w| w.scans) < 4 {
        assert!(tokio::time::Instant::now() < deadline, "no more scans");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    h.shutdown().await;
    let (pins, builds) = env.fake.with(|w| (w.scan_pins.clone(), w.builds.clone()));
    assert_eq!(pins[0], None, "the very first scan has nothing to pin yet");
    assert!(
        pins[1..].iter().all(|p| p.as_deref() == Some(KEY_FP)),
        "later scans must be pinned: {pins:?}"
    );
    let last = builds.last().unwrap();
    assert_eq!(last.fingerprint.as_deref(), Some(KEY_FP));
    assert_eq!(last.verified_public_key().as_deref(), Some(KEY_LINE));

    // A restart loads the same pin for the first scan.
    let h = env.start();
    wait_for(&h, "connected", |s| s.remote == RemoteState::Connected).await;
    h.shutdown().await;
    let first_after_restart = env.fake.with(|w| w.scan_pins[pins.len()].clone());
    assert_eq!(first_after_restart.as_deref(), Some(KEY_FP));
}

/// A public key whose fingerprint isn't the pinned one is never saved or
/// handed to lftp.
#[tokio::test]
async fn public_key_that_does_not_match_the_pin_is_ignored() {
    let env = Env::new();
    env.fake.with(|w| {
        w.host_key = Some("SHA256:someone-else".into());
        w.host_public_key = Some(KEY_LINE.into());
    });
    let h = env.start();
    wait_for(&h, "connected", |s| s.remote == RemoteState::Connected).await;
    h.shutdown().await;
    let builds = env.fake.with(|w| w.builds.clone());
    assert!(builds.iter().all(|b| b.public_key.is_none()), "{builds:?}");
    let (store, _) = Store::open(&env.config_dir).unwrap();
    assert_eq!(
        store.value("remote_host_key").unwrap().as_deref(),
        Some("SHA256:someone-else")
    );
    assert_eq!(store.value("remote_host_public_key").unwrap(), None);
}

#[test]
fn verified_public_key_needs_a_matching_pin() {
    let pin = |fp: Option<&str>, key: Option<&str>| PinnedHostKey {
        fingerprint: fp.map(Into::into),
        public_key: key.map(Into::into),
    };
    assert_eq!(
        pin(Some(KEY_FP), Some(KEY_LINE))
            .verified_public_key()
            .as_deref(),
        Some(KEY_LINE)
    );
    assert_eq!(pin(None, Some(KEY_LINE)).verified_public_key(), None);
    assert_eq!(
        pin(Some("SHA256:x"), Some(KEY_LINE)).verified_public_key(),
        None
    );
    assert_eq!(
        pin(Some(KEY_FP), Some("garbage")).verified_public_key(),
        None
    );
    assert_eq!(pin(Some(KEY_FP), None).verified_public_key(), None);
}

/// Review finding 5: a partial listing that misses a queued item must not
/// drop it from the queue or make it look deleted; a complete one does.
#[tokio::test]
async fn partial_listing_never_drops_queued_items() {
    let env = Env::new();
    env.fake
        .set_remote(vec![file("keep", 10), file("other", 5)]);
    // Downloads hang so "keep" stays queued behind a full slot.
    env.fake.plan("other", &[Plan::Hang]);
    env.fake.plan("keep", &[Plan::Hang]);
    let mut s = settings(&env.local);
    s.lftp.num_max_parallel_downloads = nz(1);
    s.autoqueue.enabled = false;
    {
        let (mut store, _) = Store::open(&env.config_dir).unwrap();
        store.save_settings(&s).unwrap();
    }
    let h = env.start();
    wait_for(&h, "listed", |s| state(s, "keep").is_some()).await;
    h.command("other", Command::Queue).await.unwrap();
    h.command("keep", Command::Queue).await.unwrap();
    wait_for(&h, "both queued", |s| s.queue.len() == 2).await;

    // The seedbox listing now skips "keep" and says it is partial.
    env.fake.with(|w| {
        w.partial = true;
        w.remote.retain(|f| f.name != "keep");
    });
    let scans = env.fake.with(|w| w.scans);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while env.fake.with(|w| w.scans) < scans + 3 {
        assert!(tokio::time::Instant::now() < deadline, "no more scans");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let snap = h.snapshot();
    assert!(
        snap.queue.iter().any(|q| q.name == "keep"),
        "{:#?}",
        snap.queue
    );
    assert!(
        state(&snap, "keep").is_some(),
        "kept from the last full listing"
    );

    // A complete listing without it really is gone.
    env.fake.with(|w| w.partial = false);
    wait_for(&h, "dropped after a complete listing", |s| {
        !s.queue.iter().any(|q| q.name == "keep")
    })
    .await;
    h.shutdown().await;
}

#[tokio::test]
async fn full_disk_pauses_then_resumes() {
    let env = Env::new();
    env.fake.set_remote(vec![file("a", 5)]);
    env.fake.plan("a", &[Plan::Fail(K::DiskFull)]);
    let h = env.start();
    wait_for(&h, "disk problem", |s| has_problem(s, &ProblemId::DiskFull)).await;
    // Rechecks on its own after `disk_recheck` and carries on.
    wait_for(&h, "resumed", |s| {
        state(s, "a") == Some(FileState::Downloaded)
    })
    .await;
    h.shutdown().await;
}

#[tokio::test]
async fn missing_remote_file_and_unwritable_folder() {
    let env = Env::new();
    env.fake.set_remote(vec![file("gone", 5), file("ro", 5)]);
    env.fake.plan("gone", &[Plan::Fail(K::RemoteMissing)]);
    env.fake.plan("ro", &[Plan::Fail(K::LocalPermission)]);
    let h = env.start();
    let snap = wait_for(&h, "both handled", |s| {
        s.queue.is_empty() && has_problem(s, &ProblemId::LocalPermission("ro".into()))
    })
    .await;
    assert!(
        snap.notices
            .iter()
            .any(|n| n.text.contains("'gone' is no longer on the seedbox"))
    );
    // Restart download after fixing permissions.
    h.fix(FixAction::RestartDownload("ro".into()))
        .await
        .unwrap();
    wait_for(&h, "ro downloaded", |s| {
        state(s, "ro") == Some(FileState::Downloaded)
    })
    .await;
    h.shutdown().await;
}

#[tokio::test]
async fn stalled_download_is_restarted() {
    let env = Env::new();
    env.fake.set_remote(vec![file("a", 5)]);
    env.fake.plan("a", &[Plan::Hang]);
    let mut cfg = config();
    cfg.stall_timeout = Duration::from_millis(300);
    let h = env.start_with(cfg);
    let snap = wait_for(&h, "restarted and done", |s| {
        state(s, "a") == Some(FileState::Downloaded)
    })
    .await;
    assert_eq!(env.fake.started("a"), 2);
    assert!(
        snap.notices
            .iter()
            .any(|n| n.text.contains("stopped making progress"))
    );
    h.shutdown().await;
}

/// dot's sixth review, point 2: a file put in the download folder under
/// the item's name while it downloads is never claimed, named as
/// SeedSync's, or written to. Every try writes in the fetch folder; what
/// is in the download folder is replaced only by a checked copy.
#[tokio::test]
async fn a_file_put_there_during_a_download_is_never_taken_over() {
    let env = Env::new();
    env.fake.set_remote(vec![file("a", 50)]);
    env.fake.plan("a", &[Plan::Hang]);
    let h = env.start();
    wait_for(&h, "running", |s| s.queue.iter().any(|q| q.running)).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while env.fake.started("a") == 0 {
        assert!(tokio::time::Instant::now() < deadline, "never started");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    std::fs::write(env.local.join("a"), "the user's").unwrap();
    h.command("a", Command::Stop).await.unwrap();
    wait_for(&h, "stopped", |s| s.queue.is_empty()).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        std::fs::read_to_string(env.local.join("a")).unwrap(),
        "the user's"
    );
    assert!(
        !env.local.join(".seedsync-jobs").exists(),
        "nothing in the download folder is claimed"
    );
    assert!(!partial::owns(&env.local, "a", false));
    // The next try neither writes to it nor deletes it: it is replaced
    // only by the copy checked against the seedbox.
    env.fake.plan("a", &[Plan::Hang]);
    h.command("a", Command::Queue).await.unwrap();
    wait_for(&h, "running again", |s| s.queue.iter().any(|q| q.running)).await;
    assert_eq!(
        std::fs::read_to_string(env.local.join("a")).unwrap(),
        "the user's"
    );
    let fetch = env.local.join(".seedsync-fetch");
    assert!(env.fake.with(|w| w.dirs.iter().all(|d| *d == fetch)));
    h.shutdown().await;
}

/// A stopped download, kept in the fetch folder, still shows how far it got
/// (as when downloads were written in place), and deleting the local copy
/// removes it.
#[tokio::test]
async fn a_stopped_download_shows_its_progress_and_can_be_deleted() {
    let env = Env::new();
    env.fake.set_remote(vec![file("a", 50)]);
    env.fake.plan("a", &[Plan::Hang]);
    let h = env.start();
    wait_for(&h, "running", |s| s.queue.iter().any(|q| q.running)).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while env.fake.started("a") == 0 {
        assert!(tokio::time::Instant::now() < deadline, "never started");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let fetch = env.local.join(".seedsync-fetch");
    std::fs::write(fetch.join("a"), vec![1u8; 20]).unwrap();
    h.command("a", Command::Stop).await.unwrap();
    wait_for(&h, "stopped with its progress", |s| {
        s.queue.is_empty()
            && s.files
                .iter()
                .any(|f| f.name == "a" && f.local_size == Some(20) && f.state == FileState::Default)
    })
    .await;
    h.command("a", Command::DeleteLocal).await.unwrap();
    wait_for(&h, "deleted", |s| {
        s.files
            .iter()
            .any(|f| f.name == "a" && f.local_size.is_none())
    })
    .await;
    assert!(!fetch.join("a").exists());
    assert!(!env.local.join("a").exists());
    h.shutdown().await;
}

/// dot's seventh review: the same with temporary names on, where a stopped
/// download is `a.lftp` with its records: Delete local removes all of it
/// and says so, instead of failing and forgetting whose it was.
#[tokio::test]
async fn a_download_stopped_under_a_temporary_name_can_be_deleted() {
    let env = Env::new();
    env.fake.set_remote(vec![file("a", 50)]);
    env.fake.plan("a", &[Plan::Hang, Plan::Hang]);
    let mut s = settings(&env.local);
    s.lftp.use_temp_file = true;
    let h = env.start();
    h.update_settings(s).await.unwrap();
    wait_for(&h, "running", |s| s.queue.iter().any(|q| q.running)).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while env.fake.started("a") == 0 {
        assert!(tokio::time::Instant::now() < deadline, "never started");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    h.command("a", Command::Stop).await.unwrap();
    wait_for(&h, "stopped", |s| s.queue.is_empty()).await;
    let fetch = env.local.join(".seedsync-fetch");
    let part = fetch.join("a.lftp");
    std::fs::create_dir_all(&fetch).unwrap();
    seedsync_transfer::partial::claim(&fetch, "a").unwrap();
    std::fs::write(&part, vec![1u8; 20]).unwrap();
    for r in seedsync_transfer::partial::records_of(&part) {
        std::fs::write(r, "size=50\n").unwrap();
    }
    wait_for(&h, "shown", |s| {
        s.files
            .iter()
            .any(|f| f.name == "a" && f.local_size.is_some())
    })
    .await;
    h.command("a", Command::DeleteLocal).await.unwrap();
    let snap = wait_for(&h, "deleted", |s| {
        s.notices.iter().any(|n| n.text.contains("elete"))
    })
    .await;
    assert!(
        snap.notices
            .iter()
            .any(|n| n.text == "Deleted 'a' from this computer"),
        "{:?}",
        snap.notices
    );
    assert!(!fetch.exists(), "nothing of it may be left");
    h.shutdown().await;
}

/// dot's seventh review: while an older version's unfinished download keeps
/// changing as it is copied, nothing is downloaded that would replace it;
/// once it is left alone, its last version is copied and continued.
#[tokio::test]
async fn an_original_that_keeps_changing_is_waited_for() {
    use std::io::Write;
    use std::sync::atomic::{AtomicBool, Ordering};
    let env = Env::new();
    env.fake.set_remote(vec![file("a.mkv", 1 << 30)]);
    env.fake.plan("a.mkv", &[Plan::Hang]);
    let a = env.local.join("a.mkv");
    std::fs::write(&a, vec![1u8; 32 << 20]).unwrap();
    std::fs::write(
        seedsync_transfer::partial::status_path(&a),
        "size=1073741824\n0.pos=1048576\n0.limit=1073741824\n",
    )
    .unwrap();
    let stop = std::sync::Arc::new(AtomicBool::new(false));
    let writer = std::thread::spawn({
        let (a, stop) = (a.clone(), stop.clone());
        move || {
            let mut f = std::fs::OpenOptions::new().append(true).open(a).unwrap();
            while !stop.load(Ordering::Relaxed) {
                f.write_all(b"x").unwrap();
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    });
    let h = env.start();
    h.command("a.mkv", Command::Queue).await.ok();
    wait_for(&h, "tried twice", |s| {
        s.queue.iter().any(|q| q.name == "a.mkv" && q.attempts >= 2)
    })
    .await;
    assert_eq!(
        env.fake.started("a.mkv"),
        0,
        "downloaded over a moving file"
    );
    stop.store(true, Ordering::Relaxed);
    writer.join().unwrap();
    let last = std::fs::read(&a).unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while env.fake.started("a.mkv") == 0 {
        assert!(tokio::time::Instant::now() < deadline, "never started");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let copy = env.local.join(".seedsync-fetch/a.mkv");
    assert!(std::fs::read(copy).unwrap() == last, "the last version");
    assert!(std::fs::read(&a).unwrap() == last);
    h.shutdown().await;
}

/// Switching "Download to a temporary name first" off while a download is
/// writing to its temporary name: its progress still counts and the
/// temporary file isn't listed as a file of its own.
#[tokio::test]
async fn temporary_name_is_recognised_until_the_download_that_uses_it_ends() {
    let env = Env::new();
    env.fake.set_remote(vec![file("a", 50)]);
    env.fake.plan("a", &[Plan::Hang]);
    let mut s = settings(&env.local);
    s.lftp.use_temp_file = true;
    let h = env.start();
    h.update_settings(s.clone()).await.unwrap();
    wait_for(&h, "running", |s| s.queue.iter().any(|q| q.running)).await;
    // Which setting the first start saw is up to timing; start it afresh.
    h.command("a", Command::Stop).await.unwrap();
    wait_for(&h, "stopped", |s| s.queue.is_empty()).await;
    env.fake.plan("a", &[Plan::Hang]);
    h.command("a", Command::Queue).await.unwrap();
    std::fs::write(env.local.join("a.lftp"), vec![0u8; 20]).unwrap();
    wait_for(&h, "progress", |s| {
        s.files
            .iter()
            .any(|f| f.name == "a" && f.local_size == Some(20))
    })
    .await;

    s.lftp.use_temp_file = false;
    h.update_settings(s).await.unwrap();
    std::fs::write(env.local.join("a.lftp"), vec![0u8; 30]).unwrap();
    let snap = wait_for(&h, "still counted", |s| {
        s.files
            .iter()
            .any(|f| f.name == "a" && f.local_size == Some(30))
    })
    .await;
    assert!(snap.files.iter().all(|f| f.name != "a.lftp"));
    // Also after a few more full scans of the folder.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let snap = h.snapshot();
    assert!(snap.files.iter().all(|f| f.name != "a.lftp"), "{snap:#?}");
    h.shutdown().await;
}

/// A download that is stopped and started again keeps the names of the
/// partial files it left behind, whatever the setting says by then.
#[tokio::test]
async fn a_retry_goes_on_with_the_names_of_the_partial_file() {
    for temp in [true, false] {
        let env = Env::new();
        let h = env.start();
        let mut s = settings(&env.local);
        s.lftp.use_temp_file = !temp;
        h.update_settings(s).await.unwrap();
        let partial = if temp { "a.lftp" } else { "a.lftp-pget-status" };
        std::fs::write(env.local.join(partial), "size=50\n").unwrap();
        env.fake.plan("a", &[Plan::Hang]);
        env.fake.plan("new", &[Plan::Hang]);
        env.fake.set_remote(vec![file("a", 50), file("new", 50)]);
        wait_for(&h, "both running", |s| {
            s.queue.iter().filter(|q| q.running).count() == 2
        })
        .await;
        let named = |name: &str| {
            let names = env.fake.with(|w| w.temp_names.clone());
            names.iter().find(|(n, _)| n == name).map(|(_, t)| *t)
        };
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while named("a").is_none() || named("new").is_none() {
            assert!(tokio::time::Instant::now() < deadline, "never started");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(named("a"), Some(temp));
        assert_eq!(named("new"), Some(!temp), "nothing to go on with");
        h.shutdown().await;
    }
}

/// Saving settings retries waiting downloads at once, and a new download
/// folder clears problems that were about the old one.
#[tokio::test]
async fn saving_settings_retries_and_drops_problems_of_the_old_folder() {
    let env = Env::new();
    env.fake.set_remote(vec![file("ro", 5), file("slow", 5)]);
    env.fake.plan("ro", &[Plan::Fail(K::LocalPermission)]);
    env.fake.plan("slow", &[Plan::Fail(K::Temporary)]);
    let mut cfg = config();
    cfg.backoff.initial = Duration::from_secs(600);
    cfg.backoff.max = Duration::from_secs(600);
    let h = env.start_with(cfg);
    wait_for(&h, "both failed", |s| {
        has_problem(s, &ProblemId::LocalPermission("ro".into()))
            && s.queue.iter().any(|q| q.name == "slow" && q.attempts == 1)
    })
    .await;
    let new_local = env.local.parent().unwrap().join("downloads2");
    std::fs::create_dir_all(&new_local).unwrap();
    h.update_settings(settings(&new_local)).await.unwrap();
    wait_for(&h, "slow downloaded", |s| {
        state(s, "slow") == Some(FileState::Downloaded)
            && !has_problem(s, &ProblemId::LocalPermission("ro".into()))
    })
    .await;
    h.shutdown().await;
}

/// Review finding 6: a download or extraction from before a server or
/// folder change that finishes afterwards must not write into the new
/// setup's history.
#[tokio::test]
async fn results_from_before_a_settings_change_are_ignored() {
    let env = Env::new();
    env.fake
        .set_remote(vec![file("old.bin", 10), file("old.rar", 10)]);
    env.fake.plan("old.bin", &[Plan::FinishAfterStop]);
    env.fake.plan_unpack("old.rar", &[Unpack::FinishAfterStop]);
    let mut s = settings(&env.local);
    s.autoqueue.enabled = false;
    {
        let (mut store, _) = Store::open(&env.config_dir).unwrap();
        store.save_settings(&s).unwrap();
    }
    std::fs::write(env.local.join("old.rar"), vec![0u8; 10]).unwrap();
    let h = env.start();
    // Both scans: old.rar is extracted from the local copy.
    wait_for(&h, "listed", |s| {
        state(s, "old.bin").is_some()
            && s.files
                .iter()
                .any(|f| f.name == "old.rar" && f.local_size.is_some())
    })
    .await;
    h.command("old.bin", Command::Queue).await.unwrap();
    h.command("old.rar", Command::Extract).await.unwrap();
    wait_for(&h, "running", |s| {
        s.queue.iter().any(|q| q.running) && state(s, "old.rar") == Some(FileState::Extracting)
    })
    .await;

    // Point at another server: both jobs are stopped, and finish "fine".
    let new_local = env.local.parent().unwrap().join("downloads2");
    std::fs::create_dir_all(&new_local).unwrap();
    s.lftp.remote_address = "other.test".into();
    s.lftp.local_path = new_local.to_string_lossy().into_owned();
    env.fake.set_remote(vec![file("new.bin", 3)]);
    h.update_settings(s).await.unwrap();
    wait_for(&h, "old jobs gone", |s| {
        !s.queue.iter().any(|q| q.running) && s.files.iter().all(|f| f.name != "old.bin")
    })
    .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let snap = h.snapshot();
    h.shutdown().await;

    let (store, _) = Store::open(&env.config_dir).unwrap();
    let history = store.download_history().unwrap();
    assert!(!history.contains_key("old.bin"), "{history:?}");
    let extracted = store.files(seedsync_store::FileList::Extracted).unwrap();
    assert!(!extracted.contains("old.rar"), "{extracted:?}");
    assert!(
        !snap
            .notices
            .iter()
            .any(|n| n.text.contains("Downloaded 'old.bin'")
                || n.text.contains("Extracted 'old.rar'")),
        "{:#?}",
        snap.notices
    );
}

#[tokio::test]
async fn user_stop_and_queue_commands() {
    let env = Env::new();
    env.fake.set_remote(vec![file("a", 5)]);
    env.fake.plan("a", &[Plan::Hang]);
    let h = env.start();
    wait_for(&h, "downloading", |s| {
        state(s, "a") == Some(FileState::Downloading)
    })
    .await;
    h.command("a", Command::Stop).await.unwrap();
    let snap = wait_for(&h, "stopped", |s| {
        state(s, "a") == Some(FileState::Default) && s.queue.is_empty()
    })
    .await;
    assert!(snap.notices.iter().any(|n| n.text.contains("Stopped 'a'")));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        env.fake.started("a"),
        1,
        "a stopped file is not auto-queued again"
    );

    // Manual queue works; unknown files and wrong states are refused.
    h.command("a", Command::Queue).await.unwrap();
    wait_for(&h, "downloaded", |s| {
        state(s, "a") == Some(FileState::Downloaded)
    })
    .await;
    assert!(h.command("nope", Command::Queue).await.is_err());
    assert!(h.command("a", Command::Stop).await.is_err());
    h.shutdown().await;
}

#[tokio::test]
async fn switching_the_engine_applies_to_the_next_download() {
    let env = Env::new();
    env.fake.set_remote(vec![file("a", 5)]);
    let h = env.start();
    wait_for(&h, "a downloaded", |s| {
        state(s, "a") == Some(FileState::Downloaded)
    })
    .await;

    let mut s = settings(&env.local);
    s.lftp.transfer_engine = TransferEngine::Native;
    h.update_settings(s).await.unwrap();
    env.fake.set_remote(vec![file("a", 5), file("b", 5)]);
    wait_for(&h, "b downloaded", |s| {
        state(s, "b") == Some(FileState::Downloaded)
    })
    .await;
    assert_eq!(
        env.fake.with(|w| w.engines_used.clone()),
        [TransferEngine::Lftp, TransferEngine::Native]
    );
    h.shutdown().await;
}

#[tokio::test]
async fn parallel_limit_is_respected() {
    let env = Env::new();
    env.fake
        .set_remote((0..6).map(|i| file(&format!("f{i}"), 3)).collect());
    let h = env.start();
    wait_for(&h, "all done", |s| {
        s.files.len() == 6 && s.files.iter().all(|f| f.state == FileState::Downloaded)
    })
    .await;
    assert!(env.fake.with(|w| w.max_running) <= 2);
    h.shutdown().await;
}

/// Every download needs a connection, so a total limit below the number of
/// downloads at once means fewer downloads at once.
#[tokio::test]
async fn connection_limit_below_the_slots_is_kept() {
    let env = Env::new();
    let h = env.start();
    let mut s = settings(&env.local);
    s.lftp.num_max_parallel_downloads = nz(4);
    s.lftp.num_max_total_connections = 1;
    h.update_settings(s).await.unwrap();
    env.fake
        .set_remote((0..6).map(|i| file(&format!("f{i}"), 3)).collect());
    wait_for(&h, "all done", |s| {
        s.files.len() == 6 && s.files.iter().all(|f| f.state == FileState::Downloaded)
    })
    .await;
    assert_eq!(env.fake.with(|w| w.max_running), 1);
    h.shutdown().await;
}

#[tokio::test]
async fn patterns_only_and_disabled_auto_queue() {
    let env = Env::new();
    let mut s = settings(&env.local);
    s.autoqueue.patterns_only = true;
    {
        let (mut store, _) = Store::open(&env.config_dir).unwrap();
        store.save_settings(&s).unwrap();
    }
    env.fake
        .set_remote(vec![file("Show.S01E01.mkv", 3), file("other.iso", 3)]);
    let h = env.start();
    h.add_pattern(AutoQueuePattern::new("Show").unwrap())
        .await
        .unwrap();
    wait_for(&h, "matching file downloaded", |s| {
        state(s, "Show.S01E01.mkv") == Some(FileState::Downloaded)
    })
    .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(env.fake.started("other.iso"), 0);
    assert_eq!(h.snapshot().patterns, ["Show"]);
    h.shutdown().await;
}

#[tokio::test]
async fn turning_patterns_only_off_queues_files_already_listed() {
    let env = Env::new();
    let mut s = settings(&env.local);
    s.autoqueue.patterns_only = true;
    {
        let (mut store, _) = Store::open(&env.config_dir).unwrap();
        store.save_settings(&s).unwrap();
    }
    env.fake.set_remote(vec![file("other.iso", 3)]);
    let h = env.start();
    wait_for(&h, "scanned", |s| state(s, "other.iso").is_some()).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(env.fake.started("other.iso"), 0);

    s.autoqueue.patterns_only = false;
    h.update_settings(s).await.unwrap();
    wait_for(&h, "downloaded after the change", |s| {
        state(s, "other.iso") == Some(FileState::Downloaded)
    })
    .await;
    h.shutdown().await;
}

#[tokio::test]
async fn queue_survives_a_restart() {
    let env = Env::new();
    env.fake.set_remote(vec![file("a", 5)]);
    env.fake.plan("a", &[Plan::Hang]);
    let h = env.start();
    wait_for(&h, "downloading", |s| {
        state(s, "a") == Some(FileState::Downloading)
    })
    .await;
    // The queue is on disk before the download finishes, so even a crash
    // (no clean shutdown) keeps it.
    {
        let (store, _) = Store::open(&env.config_dir).unwrap();
        assert_eq!(store.queue().unwrap().len(), 1);
    }
    h.shutdown().await;

    // Turn auto-queue off to prove the restart resumes from the saved queue.
    let mut s = settings(&env.local);
    s.autoqueue.enabled = false;
    {
        let (mut store, _) = Store::open(&env.config_dir).unwrap();
        store.save_settings(&s).unwrap();
    }
    let h = env.start();
    let snap = wait_for(&h, "resumed and done", |s| {
        state(s, "a") == Some(FileState::Downloaded)
    })
    .await;
    assert!(
        snap.notices
            .iter()
            .any(|n| n.text == "Picking up 1 download from before the restart")
    );
    h.shutdown().await;
}

#[tokio::test]
async fn not_configured_says_what_is_missing() {
    let dir = tempfile::tempdir().unwrap();
    let (store, _) = Store::open(dir.path()).unwrap();
    let h = spawn(store, Fake::new(), config());
    let snap = wait_for(&h, "setup problem", |s| {
        has_problem(s, &ProblemId::NotConfigured)
    })
    .await;
    let p = &snap.problems[0];
    assert!(p.detail.contains("seedbox address"), "{}", p.detail);
    assert_eq!(p.actions, [FixAction::OpenSettings]);
    h.shutdown().await;
}

#[tokio::test]
async fn snapshot_serializes_for_the_web_ui() {
    let env = Env::new();
    env.fake.set_remote(vec![file("a", 5)]);
    let h = env.start();
    let snap = wait_for(&h, "downloaded", |s| {
        state(s, "a") == Some(FileState::Downloaded)
    })
    .await;
    let json = serde_json::to_string(&*snap).unwrap();
    assert!(json.contains("\"state\":\"connected\""), "{json}");
    assert!(!json.contains("pw"), "no secrets in the snapshot");
    h.shutdown().await;
}

// ---------- extraction and delete ----------

fn no_auto_extract(env: &Env) {
    let mut s = settings(&env.local);
    s.autoqueue.auto_extract = false;
    let (mut store, _) = Store::open(&env.config_dir).unwrap();
    store.save_settings(&s).unwrap();
}

fn extracted_list(env: &Env) -> std::collections::BTreeSet<String> {
    let (store, _) = Store::open(&env.config_dir).unwrap();
    store.files(seedsync_store::FileList::Extracted).unwrap()
}

#[tokio::test]
async fn manual_extract_is_remembered_across_restarts() {
    let env = Env::new();
    no_auto_extract(&env);
    env.fake.set_remote(vec![file("a.rar", 5)]);
    let h = env.start();
    wait_for(&h, "downloaded", |s| {
        state(s, "a.rar") == Some(FileState::Downloaded)
    })
    .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(env.fake.unpacked("a.rar"), 0, "auto-extract is off");

    h.command("a.rar", Command::Extract).await.unwrap();
    let snap = wait_for(&h, "extracted", |s| {
        state(s, "a.rar") == Some(FileState::Extracted)
    })
    .await;
    assert!(snap.notices.iter().any(|n| n.text == "Extracted 'a.rar'"));
    assert!(snap.extractions.is_empty(), "{:?}", snap.extractions);
    assert!(env.local.join("a.rar.unpacked").exists());
    h.shutdown().await;
    assert!(extracted_list(&env).contains("a.rar"));

    let h = env.start();
    wait_for(&h, "still extracted after a restart", |s| {
        state(s, "a.rar") == Some(FileState::Extracted)
    })
    .await;
    h.shutdown().await;
    assert_eq!(env.fake.unpacked("a.rar"), 1);
}

#[tokio::test]
async fn archives_are_extracted_after_download_once() {
    let env = Env::new();
    env.fake
        .set_remote(vec![file("b.zip", 5), file("movie.mkv", 5)]);
    let h = env.start();
    wait_for(&h, "extracted", |s| {
        state(s, "b.zip") == Some(FileState::Extracted)
            && state(s, "movie.mkv") == Some(FileState::Downloaded)
    })
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(env.fake.unpacked("b.zip"), 1);
    assert_eq!(env.fake.unpacked("movie.mkv"), 0, "not an archive");
    h.shutdown().await;
}

#[tokio::test]
async fn failed_extraction_waits_for_the_user() {
    let env = Env::new();
    env.fake.set_remote(vec![file("c.7z", 5)]);
    env.fake.plan_unpack(
        "c.7z",
        &[
            Unpack::Fail(|| ExtractError::Damaged {
                name: "c.7z".into(),
                detail: "Unexpected end of archive".into(),
            }),
            Unpack::Succeed,
        ],
    );
    let h = env.start();
    let snap = wait_for(&h, "failure shown", |s| {
        s.extractions
            .iter()
            .any(|x| x.name == "c.7z" && !x.running && x.error.is_some())
    })
    .await;
    assert_eq!(state(&snap, "c.7z"), Some(FileState::Downloaded));
    assert!(
        snap.notices
            .iter()
            .any(|n| n.text == "c.7z can't be extracted because Unexpected end of archive"),
        "{:?}",
        snap.notices
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(env.fake.unpacked("c.7z"), 1, "no automatic retry loop");

    h.command("c.7z", Command::Extract).await.unwrap();
    let snap = wait_for(&h, "extracted on the second try", |s| {
        state(s, "c.7z") == Some(FileState::Extracted)
    })
    .await;
    assert!(snap.extractions.is_empty(), "error cleared");
    assert_eq!(env.fake.unpacked("c.7z"), 2);
    h.shutdown().await;
}

#[tokio::test]
async fn missing_7zip_shows_a_problem_and_try_again_works() {
    let env = Env::new();
    env.fake.set_remote(vec![file("d.zip", 5)]);
    env.fake.plan_unpack(
        "d.zip",
        &[
            Unpack::Fail(|| ExtractError::ToolMissing("7z")),
            Unpack::Succeed,
        ],
    );
    let h = env.start();
    let snap = wait_for(&h, "problem", |s| {
        has_problem(s, &ProblemId::ExtractorMissing)
    })
    .await;
    let p = snap
        .problems
        .iter()
        .find(|p| p.id == ProblemId::ExtractorMissing)
        .unwrap();
    assert_eq!(p.actions, [FixAction::RetryNow]);
    assert!(!p.blocks_downloads);

    // "Installed it, try again."
    h.fix(FixAction::RetryNow).await.unwrap();
    wait_for(&h, "extracted and problem gone", |s| {
        state(s, "d.zip") == Some(FileState::Extracted)
            && !has_problem(s, &ProblemId::ExtractorMissing)
    })
    .await;
    h.shutdown().await;
}

#[tokio::test]
async fn extractions_run_one_at_a_time() {
    let env = Env::new();
    env.fake
        .set_remote((0..4).map(|i| file(&format!("e{i}.zip"), 3)).collect());
    let h = env.start();
    wait_for(&h, "all extracted", |s| {
        s.files.iter().filter(|f| f.name.ends_with(".zip")).count() == 4
            && s.files
                .iter()
                .filter(|f| f.name.ends_with(".zip"))
                .all(|f| f.state == FileState::Extracted)
    })
    .await;
    assert_eq!(env.fake.with(|w| w.max_unpacking), 1);
    h.shutdown().await;
}

#[tokio::test]
async fn deleting_the_local_copy_does_not_download_it_again() {
    let env = Env::new();
    env.fake.set_remote(vec![file("a.mkv", 10)]);
    let h = env.start();
    wait_for(&h, "downloaded", |s| {
        state(s, "a.mkv") == Some(FileState::Downloaded)
    })
    .await;
    h.command("a.mkv", Command::DeleteLocal).await.unwrap();
    let snap = wait_for(&h, "deleted", |s| {
        state(s, "a.mkv") == Some(FileState::Deleted) && s.deleting.is_empty()
    })
    .await;
    assert!(!env.local.join("a.mkv").exists());
    assert!(
        snap.notices
            .iter()
            .any(|n| n.text.contains("Deleted 'a.mkv'")),
        "{:?}",
        snap.notices
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(env.fake.started("a.mkv"), 1, "still protected");
    // Nothing left locally to delete.
    assert!(h.command("a.mkv", Command::DeleteLocal).await.is_err());
    h.shutdown().await;
}

#[tokio::test]
async fn deleting_a_local_folder_removes_all_of_it() {
    let env = Env::new();
    env.fake.set_remote(vec![ScannedFile::dir(
        "Show",
        Some(1),
        vec![
            file("e1", 4),
            ScannedFile::dir("Extras", Some(1), vec![file("x", 2)]),
        ],
    )]);
    let h = env.start();
    wait_for(&h, "downloaded", |s| {
        state(s, "Show") == Some(FileState::Downloaded)
    })
    .await;
    // A link inside must be removed, never followed.
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("keep"), b"keep").unwrap();
    std::os::unix::fs::symlink(outside.path(), env.local.join("Show/link")).unwrap();

    h.command("Show", Command::DeleteLocal).await.unwrap();
    wait_for(&h, "deleted", |s| {
        state(s, "Show") == Some(FileState::Deleted)
    })
    .await;
    assert!(!env.local.join("Show").exists());
    assert!(outside.path().join("keep").exists());
    h.shutdown().await;
}

/// An extraction that was interrupted can leave the only copy of a file in a
/// hidden folder; so can a download's move into place (dot's fifth review),
/// in the fetch folder of a download folder inside the item.
#[tokio::test]
async fn a_folder_with_kept_files_is_not_deleted() {
    a_folder_with_kept_files_is_not_deleted_in(false).await;
    a_folder_with_kept_files_is_not_deleted_in(true).await;
}

async fn a_folder_with_kept_files_is_not_deleted_in(swap: bool) {
    let env = Env::new();
    env.fake
        .set_remote(vec![ScannedFile::dir("Show", Some(1), vec![file("e1", 4)])]);
    let h = env.start();
    wait_for(&h, "downloaded", |s| {
        state(s, "Show") == Some(FileState::Downloaded)
    })
    .await;
    let kept = if swap {
        env.local
            .join("Show/Sub/.seedsync-fetch/.seedsync-swaps/Ep.1")
    } else {
        env.local
            .join("Show/.seedsync-extract-backup-4194399-5-0123456789abcdef-0")
    };
    std::fs::create_dir_all(kept.join("old")).unwrap();
    std::fs::write(kept.join("old/0"), b"only copy").unwrap();

    h.command("Show", Command::DeleteLocal).await.unwrap();
    let kind = if swap {
        "a download replaced"
    } else {
        "interrupted"
    };
    let snap = wait_for(&h, "refused", |s| {
        s.deleting.is_empty() && s.notices.iter().any(|n| n.text.contains(kind))
    })
    .await;
    let kept_name = kept.to_str().unwrap();
    assert!(
        snap.notices.iter().any(|n| n.text.contains(kept_name)),
        "{:?}",
        snap.notices
    );
    assert_eq!(std::fs::read(kept.join("old/0")).unwrap(), b"only copy");
    assert!(env.local.join("Show/e1").exists());

    std::fs::remove_file(kept.join("old/0")).unwrap();
    h.command("Show", Command::DeleteLocal).await.unwrap();
    wait_for(&h, "deleted", |s| {
        state(s, "Show") == Some(FileState::Deleted)
    })
    .await;
    assert!(!env.local.join("Show").exists());
    h.shutdown().await;
}

#[tokio::test]
async fn deleting_on_the_seedbox() {
    let env = Env::new();
    env.fake.set_remote(vec![file("a.mkv", 10)]);
    let h = env.start();
    wait_for(&h, "downloaded", |s| {
        state(s, "a.mkv") == Some(FileState::Downloaded)
    })
    .await;
    h.command("a.mkv", Command::DeleteRemote).await.unwrap();
    let snap = wait_for(&h, "gone from the seedbox", |s| {
        s.files
            .iter()
            .any(|f| f.name == "a.mkv" && !f.exists_remotely() && f.exists_locally())
            && s.deleting.is_empty()
    })
    .await;
    assert_eq!(env.fake.with(|w| w.deleted_remote.clone()), ["a.mkv"]);
    assert!(env.local.join("a.mkv").exists(), "local copy kept");
    assert!(
        snap.notices
            .iter()
            .any(|n| n.text.contains("Deleted 'a.mkv'")),
        "{:?}",
        snap.notices
    );
    h.shutdown().await;
}

/// dot's third review: the seedbox delete lists the folder afresh just
/// before, checks every file of that listing, and deletes only those. A
/// file that appeared after the last scan is never deleted unchecked.
#[tokio::test]
async fn deleting_a_folder_on_the_seedbox_removes_only_checked_files() {
    let env = Env::new();
    env.fake.set_remote(vec![ScannedFile::dir(
        "Show",
        Some(1),
        vec![file("e1", 4), file("e2", 6)],
    )]);
    let h = env.start();
    wait_for(&h, "downloaded", |s| {
        state(s, "Show") == Some(FileState::Downloaded)
    })
    .await;
    // A new episode lands on the seedbox while the user clicks delete.
    env.fake.with(|w| {
        w.appear_after_sum.push(("Show".into(), file("e3", 5)));
    });
    h.command("Show", Command::DeleteRemote).await.unwrap();
    let snap = wait_for(&h, "refused", |s| {
        s.deleting.is_empty()
            && s.notices
                .iter()
                .any(|n| n.text.contains("changed while it was checked"))
    })
    .await;
    assert!(
        env.fake.with(|w| w.deleted_files.is_empty()),
        "{:?}",
        snap.notices
    );

    // A listing that holds still: only the files checked go, which here is
    // everything (the grown folder is fetched again and checked first).
    wait_for(&h, "e3 downloaded too", |s| {
        state(s, "Show") == Some(FileState::Downloaded)
            && s.files
                .iter()
                .any(|f| f.name == "Show" && f.local_size == Some(15))
    })
    .await;
    h.command("Show", Command::DeleteRemote).await.unwrap();
    wait_for(&h, "deleted", |s| {
        s.deleting.is_empty()
            && s.files
                .iter()
                .any(|f| f.name == "Show" && !f.exists_remotely())
    })
    .await;
    let mut gone = env.fake.with(|w| w.deleted_files.clone());
    gone.sort();
    assert_eq!(gone, ["Show/e1", "Show/e2", "Show/e3"]);
    h.shutdown().await;
}

/// dot's review: the plain delete compares both copies again first. A
/// copy here that no longer matches (changed since its check) keeps the
/// seedbox's: it may be the last good one.
#[tokio::test]
async fn deleting_on_the_seedbox_rechecks_both_copies_first() {
    let env = Env::new();
    env.fake.set_remote(vec![file("a.mkv", 10)]);
    let h = env.start();
    wait_for(&h, "downloaded", |s| {
        state(s, "a.mkv") == Some(FileState::Downloaded)
    })
    .await;
    // The local copy is damaged after its check (same size).
    std::fs::write(env.local.join("a.mkv"), [7u8; 10]).unwrap();
    h.command("a.mkv", Command::DeleteRemote).await.unwrap();
    let snap = wait_for(&h, "refused", |s| {
        s.deleting.is_empty()
            && s.notices
                .iter()
                .any(|n| n.text.contains("no longer matches"))
    })
    .await;
    assert!(env.fake.with(|w| w.deleted_remote.is_empty()));
    assert!(
        snap.files
            .iter()
            .any(|f| f.name == "a.mkv" && f.exists_remotely())
    );
    h.shutdown().await;
}

#[tokio::test]
async fn shutdown_stops_a_running_extraction() {
    let env = Env::new();
    env.fake.set_remote(vec![file("big.rar", 5)]);
    env.fake.plan_unpack("big.rar", &[Unpack::Hang]);
    let h = env.start();
    let snap = wait_for(&h, "extracting", |s| {
        s.extractions
            .iter()
            .any(|x| x.name == "big.rar" && x.running && x.percent == Some(10))
    })
    .await;
    assert_eq!(state(&snap, "big.rar"), Some(FileState::Extracting));
    // A file that is being extracted can't be deleted or extracted twice.
    assert!(h.command("big.rar", Command::DeleteLocal).await.is_err());
    assert!(h.command("big.rar", Command::Extract).await.is_err());

    tokio::time::timeout(Duration::from_secs(5), h.shutdown())
        .await
        .expect("shutdown waits for the extraction to stop, not forever");
    assert_eq!(env.fake.with(|w| w.unpacking_now), 0);
    assert!(!extracted_list(&env).contains("big.rar"));
}

#[tokio::test]
async fn extraction_error_goes_away_with_the_file() {
    let env = Env::new();
    env.fake.set_remote(vec![file("f.zip", 5)]);
    env.fake.plan_unpack(
        "f.zip",
        &[Unpack::Fail(|| {
            ExtractError::PasswordProtected("f.zip".into())
        })],
    );
    let h = env.start();
    wait_for(&h, "failure shown", |s| {
        s.extractions.iter().any(|x| x.error.is_some())
    })
    .await;
    h.command("f.zip", Command::DeleteLocal).await.unwrap();
    wait_for(&h, "error cleared", |s| {
        state(s, "f.zip") == Some(FileState::Deleted) && s.extractions.is_empty()
    })
    .await;
    h.shutdown().await;
}

/// dot's review: a partial listing that skips a file inside a folder must
/// not make the folder look complete (or smaller) than the last full one.
#[tokio::test]
async fn partial_listing_inside_a_folder_keeps_the_children_it_missed() {
    let env = Env::new();
    env.fake.set_remote(vec![ScannedFile::dir(
        "Show",
        Some(1),
        vec![file("e1", 5), file("e2", 5)],
    )]);
    let mut s = settings(&env.local);
    s.autoqueue.enabled = false;
    {
        let (mut store, _) = Store::open(&env.config_dir).unwrap();
        store.save_settings(&s).unwrap();
    }
    std::fs::create_dir_all(env.local.join("Show")).unwrap();
    std::fs::write(env.local.join("Show/e1"), vec![0u8; 5]).unwrap();
    let h = env.start();
    wait_for(&h, "listed", |s| {
        state(s, "Show") == Some(FileState::Default)
    })
    .await;

    // The next listing can't read e2 and says it is partial.
    env.fake.with(|w| {
        w.partial = true;
        w.remote = vec![ScannedFile::dir("Show", Some(1), vec![file("e1", 5)])];
    });
    let scans = env.fake.with(|w| w.scans);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while env.fake.with(|w| w.scans) < scans + 3 {
        assert!(tokio::time::Instant::now() < deadline, "no more scans");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let snap = h.snapshot();
    let show = snap.files.iter().find(|f| f.name == "Show").unwrap();
    assert_eq!(show.state, FileState::Default, "must not look downloaded");
    assert_eq!(show.remote_size, Some(10));
    assert!(show.children.iter().any(|c| c.name == "e2"));
    h.shutdown().await;
}

#[tokio::test]
async fn finished_files_that_differ_from_the_seedbox_are_fetched_again() {
    let env = Env::new();
    env.fake.set_remote(vec![
        file("a.mkv", 10),
        ScannedFile::dir("Show", Some(1), vec![file("e1", 4), file("e2", 5)]),
    ]);
    env.fake.with(|w| {
        w.bad_sums.insert("a.mkv".into(), 1);
        w.bad_sums.insert("Show/e2".into(), 1);
    });
    let h = env.start();
    let snap = wait_for(&h, "both downloaded", |s| {
        state(s, "a.mkv") == Some(FileState::Downloaded)
            && state(s, "Show") == Some(FileState::Downloaded)
    })
    .await;
    // Not counted as done the first time: each was downloaded again.
    assert_eq!(env.fake.started("a.mkv"), 2);
    assert_eq!(env.fake.started("Show"), 2);
    let asked = env.fake.with(|w| w.sums_asked.clone());
    for rel in ["a.mkv", "Show/e1", "Show/e2"] {
        assert!(
            asked.iter().filter(|a| *a == rel).count() >= 2,
            "{rel}: {asked:?}"
        );
    }
    assert!(
        snap.notices
            .iter()
            .any(|n| n.text.contains("'Show/e2' did not match the seedbox"))
    );
    assert!(snap.queue.is_empty());
    h.shutdown().await;
}

/// dot's review: with no way to compare, a download is Unchecked, not
/// Downloaded: usable and not fetched again, but not trusted for deleting
/// the seedbox copy or for extracting on its own.
#[tokio::test]
async fn a_seedbox_without_sha256sum_is_reported_not_retried_forever() {
    let env = Env::new();
    env.fake
        .set_remote(vec![file("a.mkv", 10), file("b.zip", 5)]);
    env.fake.with(|w| w.no_sum_tool = true);
    let h = env.start();
    let snap = wait_for(&h, "unchecked", |s| {
        state(s, "a.mkv") == Some(FileState::Unchecked)
            && state(s, "b.zip") == Some(FileState::Unchecked)
    })
    .await;
    assert!(snap.notices.iter().any(|n| {
        n.text
            .contains("Downloaded 'a.mkv', but couldn't check it against the seedbox")
    }));
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(env.fake.started("a.mkv"), 1, "not downloaded again");
    assert_eq!(env.fake.unpacked("b.zip"), 0, "not extracted on its own");
    let err = h.command("a.mkv", Command::DeleteRemote).await.unwrap_err();
    assert!(err.contains("hasn't been checked"), "{err}");
    assert!(env.fake.with(|w| w.deleted_remote.is_empty()));
    // The user can still extract it by hand.
    h.command("b.zip", Command::Extract).await.unwrap();
    wait_for(&h, "extracted by hand", |_| env.fake.unpacked("b.zip") == 1).await;
    h.shutdown().await;
}

/// dot's review: a file of the right size that was already here is never
/// trusted on its size alone, never deleted or changed by a check, and
/// becomes Downloaded only when a Check finds it identical.
#[tokio::test]
async fn a_copy_that_was_already_here_is_unchecked_until_checked() {
    let env = Env::new();
    env.fake
        .set_remote(vec![file("same.mkv", 10), file("other.mkv", 10)]);
    std::fs::write(env.local.join("same.mkv"), vec![0u8; 10]).unwrap();
    std::fs::write(env.local.join("other.mkv"), vec![7u8; 10]).unwrap();
    let h = env.start();
    wait_for(&h, "both unchecked", |s| {
        state(s, "same.mkv") == Some(FileState::Unchecked)
            && state(s, "other.mkv") == Some(FileState::Unchecked)
    })
    .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(env.fake.started("same.mkv"), 0);
    assert_eq!(env.fake.started("other.mkv"), 0);

    h.command("same.mkv", Command::Check).await.unwrap();
    wait_for(&h, "checked", |s| {
        state(s, "same.mkv") == Some(FileState::Downloaded)
    })
    .await;
    h.command("other.mkv", Command::Check).await.unwrap();
    let snap = wait_for(&h, "found different", |s| {
        s.notices.iter().any(|n| {
            n.text
                .contains("'other.mkv' here is different from the seedbox's")
        })
    })
    .await;
    assert_eq!(state(&snap, "other.mkv"), Some(FileState::Unchecked));
    assert_eq!(
        std::fs::read(env.local.join("other.mkv")).unwrap(),
        vec![7u8; 10]
    );

    // The check is remembered across a restart.
    h.shutdown().await;
    let h = env.start();
    wait_for(&h, "still checked", |s| {
        state(s, "same.mkv") == Some(FileState::Downloaded)
            && state(s, "other.mkv") == Some(FileState::Unchecked)
    })
    .await;
    h.shutdown().await;
}

/// dot's review: a copy that couldn't be checked (no hash tool on the
/// seedbox) never replaces one that was already here.
#[tokio::test]
async fn an_unchecked_download_never_replaces_whats_here() {
    let env = Env::new();
    env.fake.set_remote(vec![file("a.mkv", 10)]);
    env.fake.with(|w| w.no_sum_tool = true);
    std::fs::write(env.local.join("a.mkv"), b"mine").unwrap();
    let h = env.start();
    // Already here and the wrong size: downloaded beside it.
    h.command("a.mkv", Command::Queue).await.ok();
    let snap = wait_for(&h, "ended", |s| {
        s.notices.iter().any(|n| {
            n.text
                .contains("'a.mkv': couldn't check the new copy against the seedbox")
        })
    })
    .await;
    assert!(
        snap.notices
            .iter()
            .any(|n| n.text.contains("the copy that was already here was kept")),
        "{:?}",
        snap.notices
    );
    assert_eq!(std::fs::read(env.local.join("a.mkv")).unwrap(), b"mine");
    // dot's third review: nothing new was kept, so it doesn't count as
    // downloaded (and isn't fetched over and over either).
    assert!(snap.previously_downloaded.iter().all(|p| p.name != "a.mkv"));
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(env.fake.started("a.mkv"), 1);
    let snap = h.snapshot();
    assert_ne!(state(&snap, "a.mkv"), Some(FileState::Downloaded));
    assert_ne!(state(&snap, "a.mkv"), Some(FileState::Unchecked));
    assert!(!env.local.join(seedsync_core::FETCH_DIR).exists());
    h.shutdown().await;
}

/// dot's fourth review: a download SeedSync only probably owns (claimed but
/// never named: a crash) is resumed, but when it comes out wrong nothing of
/// it is deleted: it is left, and the next try downloads beside it.
#[tokio::test]
async fn a_copy_only_probably_seedsyncs_is_never_deleted() {
    use std::os::unix::fs::MetadataExt;
    let env = Env::new();
    env.fake.set_remote(vec![file("a.mkv", 10)]);
    env.fake.with(|w| {
        w.bad_sums.insert("a.mkv".into(), 1);
    });
    // Claimed, never named: a hard kill before the engine ended.
    seedsync_transfer::partial::claim(&env.local, "a.mkv").unwrap();
    let a = env.local.join("a.mkv");
    std::fs::write(&a, b"part").unwrap();
    std::fs::write(seedsync_transfer::partial::status_path(&a), "size=10\n").unwrap();
    let meta = std::fs::metadata(&a).unwrap();
    let untouched = || {
        let m = std::fs::metadata(&a).unwrap();
        assert_eq!(std::fs::read(&a).unwrap(), b"part");
        assert_eq!(
            (m.ino(), m.mtime(), m.mtime_nsec()),
            (meta.ino(), meta.mtime(), meta.mtime_nsec())
        );
    };
    // dot's fifth review: it is never written to. A copy is continued in
    // the fetch folder.
    env.fake.plan("a.mkv", &[Plan::Hang]);
    let h = env.start();
    h.command("a.mkv", Command::Queue).await.ok();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while env.fake.started("a.mkv") == 0 {
        assert!(tokio::time::Instant::now() < deadline, "never started");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let fetch = env.local.join(seedsync_core::FETCH_DIR);
    assert_eq!(std::fs::read(fetch.join("a.mkv")).unwrap(), b"part");
    assert!(seedsync_transfer::partial::status_path(&fetch.join("a.mkv")).exists());
    untouched();
    h.shutdown().await;
    untouched();
    // Then the copy comes out wrong once (it is SeedSync's and may go), is
    // fetched again, checks out and replaces what was here.
    let h = env.start();
    h.command("a.mkv", Command::Queue).await.ok();
    let snap = wait_for(&h, "downloaded", |s| {
        state(s, "a.mkv") == Some(FileState::Downloaded)
    })
    .await;
    assert!(
        !snap
            .notices
            .iter()
            .any(|n| n.text.contains("may not be SeedSync's own")),
        "{:?}",
        snap.notices
    );
    assert_eq!(env.fake.started("a.mkv"), 3);
    assert_eq!(std::fs::read(&a).unwrap(), vec![0u8; 10]);
    assert!(
        !seedsync_transfer::partial::status_path(&a).exists(),
        "old record gone"
    );
    assert!(!seedsync_transfer::partial::claimed(&env.local).contains("a.mkv"));
    h.shutdown().await;
}

/// dot's third review: a swap stopped half-way (a crash after its list was
/// written and the original moved aside) is finished by the next try, from
/// its list, and the result checked where it is; nothing is downloaded
/// again and the original is let go only then.
#[tokio::test]
async fn a_swap_stopped_half_way_is_finished_on_the_next_start() {
    use std::os::unix::fs::MetadataExt;
    let env = Env::new();
    env.fake.set_remote(vec![file("a.mkv", 10)]);
    let fetch = env.local.join(seedsync_core::FETCH_DIR);
    let swap = fetch.join(".seedsync-swaps/a.mkv.1");
    std::fs::create_dir_all(swap.join("old")).unwrap();
    // The checked copy (the fake seedbox's file is zeros) and the original,
    // already moved aside by the stopped swap.
    std::fs::write(fetch.join("a.mkv"), [0u8; 10]).unwrap();
    seedsync_transfer::partial::claim(&fetch, "a.mkv").unwrap();
    std::fs::write(swap.join("old/0"), b"mine").unwrap();
    let m = std::fs::metadata(swap.join("old/0")).unwrap();
    let ns = i128::from(m.mtime()) * 1_000_000_000 + i128::from(m.mtime_nsec());
    std::fs::write(
        swap.join("list"),
        format!(
            "seedsync-swap 2\n- {} 4 {ns}\nend\n",
            Sha256::digest([0u8; 10])
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>()
        ),
    )
    .unwrap();
    let h = env.start();
    h.command("a.mkv", Command::Queue).await.ok();
    wait_for(&h, "finished and checked", |s| {
        state(s, "a.mkv") == Some(FileState::Downloaded)
    })
    .await;
    assert_eq!(env.fake.started("a.mkv"), 0, "nothing downloaded again");
    assert_eq!(
        std::fs::read(env.local.join("a.mkv")).unwrap(),
        vec![0u8; 10]
    );
    assert!(!fetch.exists(), "the swap's folder and the copy are gone");
    h.shutdown().await;
}

/// dot's review: something of the same name that isn't SeedSync's is left
/// exactly as it is while the seedbox's copy downloads beside it, and is
/// replaced only by a copy that checked out, also when tries fail the check.
#[tokio::test]
async fn a_download_over_something_already_here_goes_beside_it_until_checked() {
    let env = Env::new();
    env.fake.set_remote(vec![
        file("a.mkv", 10),
        ScannedFile::dir("Show", Some(1), vec![file("e1", 4), file("e2", 5)]),
    ]);
    std::fs::write(env.local.join("a.mkv"), b"mine").unwrap();
    std::fs::create_dir(env.local.join("Show")).unwrap();
    std::fs::write(env.local.join("Show/e1"), b"old").unwrap();
    std::fs::write(env.local.join("Show/notes.txt"), b"keep me").unwrap();
    env.fake.plan("a.mkv", &[Plan::Hang]);
    env.fake.with(|w| {
        w.bad_sums.insert("Show/e2".into(), 1);
    });
    let h = env.start();
    wait_for(&h, "downloading", |s| {
        state(s, "a.mkv") == Some(FileState::Downloading)
    })
    .await;
    assert_eq!(std::fs::read(env.local.join("a.mkv")).unwrap(), b"mine");
    h.command("a.mkv", Command::Stop).await.unwrap();
    wait_for(&h, "stopped", |s| {
        state(s, "a.mkv") != Some(FileState::Downloading)
    })
    .await;
    assert_eq!(std::fs::read(env.local.join("a.mkv")).unwrap(), b"mine");

    let snap = wait_for(&h, "Show swapped in", |s| {
        state(s, "Show") == Some(FileState::Downloaded)
    })
    .await;
    assert_eq!(env.fake.started("Show"), 2, "the bad try was fetched again");
    assert!(
        snap.notices
            .iter()
            .any(|n| n.text.contains("'Show/e2' did not match the seedbox"))
    );
    assert_eq!(
        std::fs::read(env.local.join("Show/e1")).unwrap(),
        vec![0u8; 4]
    );
    assert_eq!(
        std::fs::read(env.local.join("Show/e2")).unwrap(),
        vec![0u8; 5]
    );
    assert_eq!(
        std::fs::read(env.local.join("Show/notes.txt")).unwrap(),
        b"keep me"
    );

    h.command("a.mkv", Command::Queue).await.unwrap();
    wait_for(&h, "a.mkv swapped in", |s| {
        state(s, "a.mkv") == Some(FileState::Downloaded)
    })
    .await;
    assert_eq!(
        std::fs::read(env.local.join("a.mkv")).unwrap(),
        vec![0u8; 10]
    );
    assert!(
        !env.local.join(seedsync_core::FETCH_DIR).exists(),
        "nothing left behind"
    );
    assert!(!env.local.join(seedsync_core::JOBS_DIR).exists());
    h.shutdown().await;
}

/// dot's review: a download that keeps differing from the seedbox stops
/// after a few tries with a clear problem, and what the user had stays.
#[tokio::test]
async fn downloads_that_keep_differing_stop_and_leave_the_users_file() {
    let env = Env::new();
    env.fake.set_remote(vec![file("a.mkv", 10)]);
    std::fs::write(env.local.join("a.mkv"), b"mine").unwrap();
    env.fake.with(|w| {
        w.bad_sums.insert("a.mkv".into(), 100);
    });
    let h = env.start();
    let snap = wait_for(&h, "gave up", |s| {
        s.problems.iter().any(|p| {
            p.title
                .contains("didn't match the seedbox after 3 downloads")
        })
    })
    .await;
    assert!(snap.queue.is_empty());
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(env.fake.started("a.mkv"), 3);
    assert_eq!(std::fs::read(env.local.join("a.mkv")).unwrap(), b"mine");
    h.shutdown().await;
}

/// Upgrading from 1.0.0 with a half-finished single file: it has lftp's
/// status file but no claim. It is still SeedSync's, so it resumes in
/// place and is checked.
#[tokio::test]
async fn a_half_download_from_1_0_0_is_resumed_in_place() {
    let env = Env::new();
    env.fake.set_remote(vec![file("a.mkv", 10)]);
    std::fs::write(env.local.join("a.mkv"), b"12345").unwrap();
    std::fs::write(
        env.local.join("a.mkv.lftp-pget-status"),
        "size=10\n0.pos=5\n0.limit=10\n",
    )
    .unwrap();
    let h = env.start();
    wait_for(&h, "downloaded", |s| {
        state(s, "a.mkv") == Some(FileState::Downloaded)
    })
    .await;
    assert_eq!(env.fake.started("a.mkv"), 1);
    assert!(
        !env.local.join(seedsync_core::FETCH_DIR).exists(),
        "not fetched beside"
    );
    assert!(
        !env.local
            .join(seedsync_core::JOBS_DIR)
            .join("a.mkv")
            .exists(),
        "the claim is released"
    );
    h.shutdown().await;
}

/// Upgrading from 1.0.0 with a half-finished folder: nothing marks it as
/// SeedSync's, so it is fetched beside it and swapped in once checked.
#[tokio::test]
async fn a_half_folder_from_1_0_0_is_fetched_beside_and_swapped_in() {
    let env = Env::new();
    env.fake.set_remote(vec![ScannedFile::dir(
        "Show",
        Some(1),
        vec![file("e1", 4), file("e2", 4)],
    )]);
    std::fs::create_dir_all(env.local.join("Show")).unwrap();
    std::fs::write(env.local.join("Show/e1"), b"ab").unwrap();
    let h = env.start();
    wait_for(&h, "downloaded", |s| {
        state(s, "Show") == Some(FileState::Downloaded)
    })
    .await;
    assert_eq!(
        std::fs::metadata(env.local.join("Show/e1")).unwrap().len(),
        4
    );
    assert_eq!(
        std::fs::metadata(env.local.join("Show/e2")).unwrap().len(),
        4
    );
    assert!(!env.local.join(seedsync_core::FETCH_DIR).exists());
    h.shutdown().await;
}

/// A crash in the middle of a swap: part of the new copy is in place, the
/// rest still in the fetch folder with SeedSync's claim. On restart it is
/// not trusted or left half-swapped: it is fetched there again, checked
/// and swapped in.
#[tokio::test]
async fn a_crash_during_the_swap_is_finished_after_a_restart() {
    let env = Env::new();
    env.fake.set_remote(vec![ScannedFile::dir(
        "Show",
        Some(1),
        vec![file("e1", 4), file("e2", 4)],
    )]);
    std::fs::create_dir_all(env.local.join("Show")).unwrap();
    std::fs::write(env.local.join("Show/e1"), [0u8; 4]).unwrap();
    std::fs::write(env.local.join("Show/e2"), b"old!").unwrap();
    let fetch = env.local.join(seedsync_core::FETCH_DIR);
    partial::claim(&fetch, "Show").unwrap();
    std::fs::create_dir_all(fetch.join("Show")).unwrap();
    std::fs::write(fetch.join("Show/e2"), [0u8; 4]).unwrap();
    let h = env.start();
    wait_for(&h, "downloaded", |s| {
        state(s, "Show") == Some(FileState::Downloaded)
    })
    .await;
    assert_eq!(env.fake.started("Show"), 1);
    assert_eq!(std::fs::read(env.local.join("Show/e2")).unwrap(), [0u8; 4]);
    assert!(!fetch.exists());
    h.shutdown().await;
}

/// A claim left behind by a download the user then deleted is forgotten,
/// so a file the user puts there later under that name isn't taken for
/// SeedSync's own and written over.
#[tokio::test]
async fn a_claim_whose_download_is_gone_is_forgotten() {
    let env = Env::new();
    let mut s = settings(&env.local);
    s.autoqueue.enabled = false;
    {
        let (mut store, _) = Store::open(&env.config_dir).unwrap();
        store.save_settings(&s).unwrap();
    }
    env.fake.set_remote(vec![file("a.mkv", 10)]);
    partial::claim(&env.local, "a.mkv").unwrap();
    let h = env.start();
    let marker = env.local.join(seedsync_core::JOBS_DIR).join("a.mkv");
    for _ in 0..100 {
        if !marker.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!marker.exists(), "stale claim kept");
    // Now the user's own file there is left alone.
    std::fs::write(env.local.join("a.mkv"), b"mine").unwrap();
    assert!(!partial::owns(&env.local, "a.mkv", false));
    h.shutdown().await;
}

/// A file the seedbox scan lists but the engine never brings (a link
/// inside a folder) is a difference with a cap, not an endless retry.
#[tokio::test]
async fn a_file_the_engine_never_brings_stops_after_the_cap() {
    let env = Env::new();
    env.fake.set_remote(vec![ScannedFile::dir(
        "Show",
        Some(1),
        vec![file("e1", 4), file("link", 4)],
    )]);
    env.fake.with(|w| w.not_written.push("Show/link".into()));
    let h = env.start();
    let snap = wait_for(&h, "gave up", |s| {
        s.problems.iter().any(|p| {
            p.title
                .contains("didn't match the seedbox after 3 downloads")
        })
    })
    .await;
    let p = snap
        .problems
        .iter()
        .find(|p| p.title.contains("after 3 downloads"))
        .unwrap();
    assert!(format!("{p:?}").contains("links inside a folder"), "{p:?}");
    assert!(snap.queue.is_empty());
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(env.fake.started("Show"), 3);
    assert_ne!(state(&snap, "Show"), Some(FileState::Downloaded));
    h.shutdown().await;
}

/// dot's review: a seedbox file that changes while it is checked is a new
/// version, not a broken download: fetched again, not counted as a
/// mismatch.
#[tokio::test]
async fn a_seedbox_file_changing_during_the_check_is_fetched_again() {
    let env = Env::new();
    env.fake.set_remote(vec![file("a.mkv", 10)]);
    env.fake.with(|w| {
        w.changing.insert("a.mkv".into(), 1);
    });
    let h = env.start();
    let snap = wait_for(&h, "downloaded", |s| {
        state(s, "a.mkv") == Some(FileState::Downloaded)
    })
    .await;
    assert_eq!(env.fake.started("a.mkv"), 2);
    assert!(snap.notices.iter().any(|n| {
        n.text
            .contains("changed on the seedbox while it was checked")
    }));
    assert!(snap.problems.is_empty(), "{:?}", snap.problems);
    h.shutdown().await;
}

/// dot's review: a file only on the seedbox is not deleted there by the
/// plain command (nothing would be left anywhere); the explicit one does.
#[tokio::test]
async fn deleting_on_the_seedbox_without_a_local_copy_needs_confirming() {
    let env = Env::new();
    env.fake.set_remote(vec![file("only-there.mkv", 10)]);
    let mut s = settings(&env.local);
    s.autoqueue.enabled = false;
    {
        let (mut store, _) = Store::open(&env.config_dir).unwrap();
        store.save_settings(&s).unwrap();
    }
    let h = env.start();
    wait_for(&h, "listed", |s| {
        state(s, "only-there.mkv") == Some(FileState::Default)
    })
    .await;
    let err = h
        .command("only-there.mkv", Command::DeleteRemote)
        .await
        .unwrap_err();
    assert!(err.contains("no finished download here"), "{err}");
    assert!(env.fake.with(|w| w.deleted_remote.is_empty()));

    h.command("only-there.mkv", Command::DeleteRemoteAnyway)
        .await
        .unwrap();
    wait_for(&h, "gone", |s| {
        state(s, "only-there.mkv").is_none() && s.deleting.is_empty()
    })
    .await;
    assert_eq!(
        env.fake.with(|w| w.deleted_remote.clone()),
        ["only-there.mkv"]
    );
    h.shutdown().await;
}

/// dot's review: a seedbox permission error keeps the item queued and
/// retries it, instead of dropping it as "no longer on the seedbox".
#[tokio::test]
async fn seedbox_permission_errors_are_retried_not_dropped() {
    let env = Env::new();
    env.fake.set_remote(vec![file("locked.mkv", 10)]);
    env.fake.plan(
        "locked.mkv",
        &[Plan::Fail(K::RemotePermission), Plan::Succeed],
    );
    let h = env.start();
    let snap = wait_for(&h, "downloaded after the retry", |s| {
        state(s, "locked.mkv") == Some(FileState::Downloaded)
    })
    .await;
    assert_eq!(env.fake.started("locked.mkv"), 2);
    assert!(
        !snap
            .notices
            .iter()
            .any(|n| n.text.contains("no longer on the seedbox"))
    );
    h.shutdown().await;
}

/// dot's review: queued names belong to one seedbox account and folder.
/// Pointing at another folder drops them (the same name there is another
/// file); a new password keeps them; a saved queue for another seedbox is
/// not resumed on start.
#[tokio::test]
async fn queue_is_scoped_to_the_seedbox_and_folder() {
    let env = Env::new();
    env.fake.set_remote(vec![file("a", 5), file("b", 5)]);
    // Restarted after each settings change: keep hanging.
    env.fake.plan("a", &[Plan::Hang, Plan::Hang, Plan::Hang]);
    env.fake.plan("b", &[Plan::Hang, Plan::Hang, Plan::Hang]);
    let mut s = settings(&env.local);
    s.lftp.num_max_parallel_downloads = nz(1);
    s.autoqueue.enabled = false;
    {
        let (mut store, _) = Store::open(&env.config_dir).unwrap();
        store.save_settings(&s).unwrap();
    }
    let h = env.start();
    wait_for(&h, "listed", |s| state(s, "b").is_some()).await;
    h.command("a", Command::Queue).await.unwrap();
    h.command("b", Command::Queue).await.unwrap();
    wait_for(&h, "both queued", |s| s.queue.len() == 2).await;

    // A new password: same account and folder, the queue stays.
    s.lftp.remote_password = seedsync_core::Secret::new("new password");
    h.update_settings(s.clone()).await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(h.snapshot().queue.len(), 2);

    // Another folder on the seedbox: the queue is for the old one.
    s.lftp.remote_path = "/somewhere/else".into();
    h.update_settings(s.clone()).await.unwrap();
    let snap = wait_for(&h, "queue cleared", |s| s.queue.is_empty()).await;
    assert!(
        snap.notices
            .iter()
            .any(|n| n.text.contains("Removed 2 queued download(s)")),
        "{:#?}",
        snap.notices
    );
    h.shutdown().await;

    // A saved queue for another seedbox is not resumed on start.
    {
        let (mut store, _) = Store::open(&env.config_dir).unwrap();
        store
            .save_queue(&[seedsync_store::QueueEntry {
                name: "a".into(),
                is_dir: false,
                attempts: 0,
                mismatches: 0,
            }])
            .unwrap();
        store
            .set_value("queue_for", "someone@elsewhere:22/x")
            .unwrap();
    }
    env.fake.plan("a", &[Plan::Hang]);
    let h = env.start();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(h.snapshot().queue.is_empty());
    assert_eq!(env.fake.started("a"), 2, "not started again");
    h.shutdown().await;
}

/// dot's review: a check covers both copies as they were. A local file
/// touched since, or a seedbox file inside a folder replaced by one of the
/// same size, makes the copy "Not checked" again; a new Check brings it back.
#[tokio::test]
async fn a_check_stops_counting_once_either_copy_changes() {
    let env = Env::new();
    let show = |e1_date| {
        ScannedFile::dir(
            "Show",
            Some(1),
            vec![ScannedFile::file("e1", 4, Some(e1_date)), file("e2", 5)],
        )
    };
    env.fake.set_remote(vec![file("a.mkv", 10), show(1)]);
    let h = env.start();
    for name in ["a.mkv", "Show"] {
        h.command(name, Command::Queue).await.ok();
    }
    wait_for(&h, "both checked", |s| {
        state(s, "a.mkv") == Some(FileState::Downloaded)
            && state(s, "Show") == Some(FileState::Downloaded)
    })
    .await;

    // Touched here: same size, another date.
    let touched = std::fs::File::options()
        .write(true)
        .open(env.local.join("a.mkv"))
        .unwrap();
    touched
        .set_modified(std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000))
        .unwrap();
    drop(touched);
    // Replaced on the seedbox: same size (and folder total), another date.
    env.fake.set_remote(vec![file("a.mkv", 10), show(2)]);
    wait_for(&h, "both no longer checked", |s| {
        state(s, "a.mkv") == Some(FileState::Unchecked)
            && state(s, "Show") == Some(FileState::Unchecked)
    })
    .await;

    h.command("a.mkv", Command::Check).await.unwrap();
    wait_for(&h, "checked again", |s| {
        state(s, "a.mkv") == Some(FileState::Downloaded)
    })
    .await;
    h.shutdown().await;
}

/// dot's review: a new download forgets the old record, so a copy stopped
/// half way is never shown as the checked one.
#[tokio::test]
async fn a_new_download_forgets_the_old_check() {
    let env = Env::new();
    env.fake.set_remote(vec![file("a.mkv", 10)]);
    let h = env.start();
    h.command("a.mkv", Command::Queue).await.ok();
    wait_for(&h, "checked", |s| {
        state(s, "a.mkv") == Some(FileState::Downloaded)
    })
    .await;
    env.fake.plan("a.mkv", &[Plan::Hang]);
    h.download_again("a.mkv").await.unwrap();
    wait_for(&h, "downloading", |s| {
        state(s, "a.mkv") == Some(FileState::Downloading)
    })
    .await;
    h.command("a.mkv", Command::Stop).await.unwrap();
    let snap = wait_for(&h, "stopped", |s| {
        state(s, "a.mkv").is_some_and(|st| st != FileState::Downloading)
    })
    .await;
    assert_ne!(state(&snap, "a.mkv"), Some(FileState::Downloaded));
    h.shutdown().await;
}

/// dot's review: a seedbox file that keeps changing (a torrent still
/// writing it) is fetched again only up to the cap, not forever.
#[tokio::test]
async fn a_seedbox_file_that_keeps_changing_stops_after_the_cap() {
    let env = Env::new();
    env.fake.set_remote(vec![file("a.mkv", 10)]);
    env.fake.with(|w| {
        w.changing.insert("a.mkv".into(), 100);
    });
    let h = env.start();
    let snap = wait_for(&h, "gave up", |s| {
        s.problems.iter().any(|p| {
            p.title
                .contains("changed on the seedbox during 3 downloads")
        })
    })
    .await;
    assert!(snap.queue.is_empty());
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(env.fake.started("a.mkv"), 3);
    h.shutdown().await;
}

/// dot's review: the cap counts across restarts.
#[tokio::test]
async fn the_mismatch_cap_survives_a_restart() {
    let env = Env::new();
    env.fake.set_remote(vec![file("a.mkv", 10)]);
    env.fake.with(|w| {
        w.bad_sums.insert("a.mkv".into(), 100);
    });
    let h = env.start();
    wait_for(&h, "first mismatch", |s| {
        s.notices
            .iter()
            .any(|n| n.text.contains("did not match the seedbox"))
    })
    .await;
    h.shutdown().await;
    let tries = env.fake.started("a.mkv");
    assert!(tries < 3, "{tries}");
    let h = env.start();
    wait_for(&h, "gave up", |s| {
        s.problems.iter().any(|p| {
            p.title
                .contains("didn't match the seedbox after 3 downloads")
        })
    })
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(env.fake.started("a.mkv"), 3);
    h.shutdown().await;
}

/// dot's review: the list says what a download does after its last byte:
/// "Checking" (Stop ends it), then "Finishing" while it is moved into place.
#[tokio::test]
async fn the_list_shows_the_check_and_stop_ends_it() {
    let env = Env::new();
    env.fake.set_remote(vec![file("a.mkv", 10)]);
    env.fake.with(|w| w.sum_delay = Duration::from_secs(5));
    let h = env.start();
    let phase = |s: &Snapshot| {
        s.files
            .iter()
            .find(|f| f.name == "a.mkv")
            .and_then(|f| f.phase)
    };
    wait_for(&h, "checking", |s| phase(s) == Some(Phase::Checking)).await;
    h.command("a.mkv", Command::Stop).await.unwrap();
    let snap = wait_for(&h, "stopped", |s| {
        state(s, "a.mkv").is_some_and(|st| st != FileState::Downloading)
    })
    .await;
    assert_eq!(phase(&snap), None);
    assert_ne!(state(&snap, "a.mkv"), Some(FileState::Downloaded));
    h.shutdown().await;
}
