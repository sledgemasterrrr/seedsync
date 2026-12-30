//! The whole backend against a real SSH server with real lftp: scan,
//! auto-queue, download, restart mid-download, and re-download protection.
//! Skipped without the test server (see `seedsync-test-support`).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use seedsync_core::{Command, FileState, Secret, Settings};
use seedsync_remote::SshClient;
use seedsync_store::Store;
use seedsync_supervisor::{
    LftpBackend, RemoteState, Snapshot, SupervisorConfig, SupervisorHandle, spawn,
};
use seedsync_test_support::{FaultProxy, RemoteDir, Server, T, server, sh};
use sha2::{Digest, Sha256};
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

const BIG: u64 = 30 * 1024 * 1024;

struct Env {
    _remote: RemoteDir,
    remote_root: String,
    _dir: tempfile::TempDir,
    config_dir: PathBuf,
    local: PathBuf,
}

async fn env(s: &Server) -> Env {
    let mut c = SshClient::new(s.target());
    let remote = RemoteDir::new(&mut c).await;
    let q = seedsync_remote::ssh::shell_quote(&remote.path);
    sh(
        &mut c,
        &format!(
            "cd {q} && head -c {BIG} /dev/urandom > big.bin && mkdir -p 'Show S01/Sub' && \
             head -c 200000 /dev/urandom > 'Show S01/e01.mkv' && head -c 3000 /dev/urandom > 'Show S01/Sub/e02.nfo'"
        ),
    )
    .await;
    c.close().await;
    let dir = tempfile::tempdir().unwrap();
    let local = dir.path().join("downloads");
    std::fs::create_dir_all(&local).unwrap();
    Env {
        remote_root: remote.path.clone(),
        _remote: remote,
        config_dir: dir.path().join("config"),
        local,
        _dir: dir,
    }
}

impl Env {
    fn settings(&self, s: &Server, host: &str, port: u16) -> Settings {
        let nz = |v| NonZeroU32::new(v).unwrap();
        let mut st = Settings::default();
        st.lftp.remote_address = host.into();
        st.lftp.remote_port = std::num::NonZeroU16::new(port).unwrap();
        st.lftp.remote_username = s.user.clone();
        st.lftp.remote_password = Secret::new(&s.password);
        st.lftp.remote_path = self.remote_root.clone();
        st.lftp.local_path = self.local.to_string_lossy().into_owned();
        st.controller.interval_ms_remote_scan = nz(500);
        st.controller.interval_ms_local_scan = nz(300);
        st.controller.interval_ms_downloading_scan = nz(200);
        st
    }

    fn start(&self, settings: &Settings) -> SupervisorHandle {
        let (mut store, _) = Store::open(&self.config_dir).unwrap();
        store.save_settings(settings).unwrap();
        let backend = LftpBackend {
            known_hosts: self.config_dir.join("known_hosts"),
        };
        spawn(store, backend, SupervisorConfig::default())
    }

    /// Checks local files against the seedbox with sha256 on both sides.
    async fn assert_same(&self, s: &Server, name: &str) {
        let mut c = SshClient::new(s.target());
        let q = seedsync_remote::ssh::shell_quote(&format!("{}/{name}", self.remote_root));
        let out = c
            .exec(
                &format!("find {q} -type f -exec sha256sum {{}} + | sort -k2"),
                T,
            )
            .await
            .unwrap();
        c.close().await;
        let remote = String::from_utf8(out.stdout).unwrap();
        let mut n = 0;
        for line in remote.lines() {
            let (sum, path) = line.split_once("  ").unwrap();
            let rel = path
                .strip_prefix(&format!("{}/", self.remote_root))
                .unwrap();
            assert_eq!(sha256(&self.local.join(rel)), sum, "{rel}");
            n += 1;
        }
        assert!(n > 0);
    }
}

fn sha256(path: &Path) -> String {
    Sha256::digest(std::fs::read(path).unwrap())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

async fn wait_for(
    h: &SupervisorHandle,
    what: &str,
    secs: u64,
    cond: impl Fn(&Snapshot) -> bool,
) -> Arc<Snapshot> {
    let mut rx = h.subscribe();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(secs);
    loop {
        {
            let snap = rx.borrow_and_update().clone();
            if cond(&snap) {
                return snap;
            }
        }
        if !matches!(
            tokio::time::timeout_at(deadline, rx.changed()).await,
            Ok(Ok(()))
        ) {
            panic!("timed out waiting for: {what}\n{:#?}", h.snapshot());
        }
    }
}

fn state(s: &Snapshot, name: &str) -> Option<FileState> {
    s.files.iter().find(|f| f.name == name).map(|f| f.state)
}

fn all_done(s: &Snapshot) -> bool {
    ["big.bin", "Show S01"]
        .iter()
        .all(|n| state(s, n) == Some(FileState::Downloaded))
}

#[tokio::test]
async fn syncs_restarts_mid_download_and_protects_moved_files() {
    let Some(s) = server() else { return };
    let e = env(&s).await;

    // A slow link (each 64 KiB waits 30 ms) so the restart lands
    // mid-download however fast the machine is.
    let proxy = FaultProxy::start((s.host.clone(), s.port)).await;
    proxy.set_latency(30);
    let slow = e.settings(&s, "127.0.0.1", proxy.port);
    let h = e.start(&slow);
    wait_for(&h, "downloading with bytes on disk", 60, |snap| {
        snap.remote == RemoteState::Connected
            && snap.files.iter().any(|f| {
                f.name == "big.bin"
                    && f.state == FileState::Downloading
                    && f.local_size.unwrap_or(0) > 0
            })
    })
    .await;
    h.shutdown().await;
    // lftp reserves the whole file up front, so what is done is in its
    // status file, not the file's length.
    // Downloads are written in the fetch folder.
    let status = std::fs::read_to_string(
        e.local
            .join(seedsync_core::FETCH_DIR)
            .join("big.bin.lftp-pget-status"),
    )
    .expect("a stopped lftp download keeps its status file");
    let partial = seedsync_remote::local_scan::pget_status_size(&status);
    assert!(partial < BIG, "restart must land mid-download");

    // Restart on a direct link: the saved queue resumes and finishes.
    let fast = e.settings(&s, &s.host, s.port);
    let h = e.start(&fast);
    let snap = wait_for(&h, "everything downloaded", 120, all_done).await;
    assert!(snap.problems.is_empty(), "{:?}", snap.problems);
    e.assert_same(&s, "big.bin").await;
    e.assert_same(&s, "Show S01").await;
    h.shutdown().await;

    // Move an episode out, restart: it must not come back on its own.
    std::fs::remove_file(e.local.join("Show S01/e01.mkv")).unwrap();
    let h = e.start(&fast);
    let snap = wait_for(&h, "listed as previously downloaded", 60, |snap| {
        snap.previously_downloaded
            .iter()
            .any(|p| p.name == "Show S01" && p.protected)
    })
    .await;
    assert!(snap.queue.is_empty());
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(
        !e.local.join("Show S01/e01.mkv").exists(),
        "moved file came back"
    );

    // Download again brings it back.
    h.download_again("Show S01").await.unwrap();
    wait_for(&h, "downloaded again", 60, |snap| {
        state(snap, "Show S01") == Some(FileState::Downloaded)
    })
    .await;
    e.assert_same(&s, "Show S01").await;
    h.shutdown().await;
}

#[tokio::test]
async fn extracts_after_download_and_deletes_on_both_sides() {
    use seedsync_core::Command;
    let Some(s) = server() else { return };
    let e = env(&s).await;

    // A release folder holding one compressed tarball.
    let mut c = SshClient::new(s.target());
    let q = seedsync_remote::ssh::shell_quote(&e.remote_root);
    let out = c
        .exec(
            &format!(
                "cd {q} && mkdir -p Pack/src && head -c 400000 /dev/urandom > Pack/src/data.bin && \
                 echo hello > Pack/src/note.txt && tar -czf Pack/pack.tar.gz -C Pack/src . && \
                 sha256sum Pack/src/data.bin && rm -rf Pack/src"
            ),
            T,
        )
        .await
        .unwrap();
    let remote_sum = String::from_utf8(out.stdout).unwrap();
    let remote_sum = remote_sum.split_whitespace().next().unwrap().to_owned();
    c.close().await;

    let h = e.start(&e.settings(&s, &s.host, s.port));
    let snap = wait_for(&h, "downloaded and extracted", 120, |snap| {
        state(snap, "Pack") == Some(FileState::Extracted)
    })
    .await;
    assert!(snap.problems.is_empty(), "{:?}", snap.problems);
    // Archives in a folder unpack next to themselves (as in v0.8.6).
    assert_eq!(sha256(&e.local.join("Pack/data.bin")), remote_sum);
    assert_eq!(
        std::fs::read_to_string(e.local.join("Pack/note.txt")).unwrap(),
        "hello\n"
    );

    // Delete on the seedbox: gone there, kept here.
    h.command("Pack", Command::DeleteRemote).await.unwrap();
    wait_for(&h, "gone from the seedbox", 60, |snap| {
        snap.files
            .iter()
            .any(|f| f.name == "Pack" && !f.exists_remotely() && f.exists_locally())
    })
    .await;
    let mut c = SshClient::new(s.target());
    let gone = c
        .exec(&format!("test -e {q}/Pack && echo there || echo gone"), T)
        .await
        .unwrap();
    c.close().await;
    assert_eq!(String::from_utf8(gone.stdout).unwrap().trim(), "gone");
    assert!(e.local.join("Pack/data.bin").exists());

    // Then the local copy.
    h.command("Pack", Command::DeleteLocal).await.unwrap();
    wait_for(&h, "gone everywhere", 60, |snap| {
        state(snap, "Pack").is_none()
    })
    .await;
    assert!(!e.local.join("Pack").exists());
    h.shutdown().await;
}

#[tokio::test]
async fn native_engine_syncs_through_the_whole_app() {
    let Some(s) = server() else { return };
    let e = env(&s).await;
    let mut settings = e.settings(&s, &s.host, s.port);
    settings.lftp.transfer_engine = seedsync_core::TransferEngine::Native;
    let h = e.start(&settings);
    let snap = wait_for(&h, "everything downloaded", 120, all_done).await;
    assert!(snap.problems.is_empty(), "{:?}", snap.problems);
    e.assert_same(&s, "big.bin").await;
    e.assert_same(&s, "Show S01").await;
    h.shutdown().await;
    // The native engine checked the same host key the scan pinned.
    let (store, _) = Store::open(&e.config_dir).unwrap();
    assert!(
        store
            .value(seedsync_supervisor::HOST_KEY)
            .unwrap()
            .is_some()
    );
}

/// Roughly how many bytes of `path` were written, 0 if it isn't there. lftp
/// reserves the whole file up front, so neither its length nor the space it
/// takes says anything; the test data is random, so zeros are gaps.
fn written(path: &Path) -> u64 {
    const STEP: usize = 64 * 1024;
    std::fs::read(path).map_or(0, |data| {
        data.chunks(STEP)
            .filter(|c| c.iter().take(16).any(|b| *b != 0))
            .map(|c| c.len() as u64)
            .sum()
    })
}

/// Stops SeedSync with 4 connections per file, starts it again with 1.
/// `mirror` over one connection ignored lftp's status file, carried on at
/// the file's end and left zeros in the gaps.
async fn resumes_whole_with_one_connection(use_temp_file: bool) {
    let Some(s) = server() else { return };
    let e = env(&s).await;
    let mut c = SshClient::new(s.target());
    let q = seedsync_remote::ssh::shell_quote(&e.remote_root);
    // An old date, or lftp's mirror starts the file over instead.
    sh(
        &mut c,
        &format!(
            "cd {q} && rm -r 'Show S01' && mkdir Pack && cp big.bin Pack/a.bin && \
             touch -d 2020-01-01 big.bin Pack/a.bin"
        ),
    )
    .await;
    c.close().await;

    let proxy = FaultProxy::start((s.host.clone(), s.port)).await;
    proxy.set_latency(50);
    let mut slow = e.settings(&s, "127.0.0.1", proxy.port);
    slow.lftp.use_temp_file = use_temp_file;
    let h = e.start(&slow);
    let working = |name: &str| {
        e.local
            .join(seedsync_core::FETCH_DIR)
            .join(if use_temp_file {
                format!("{name}.lftp")
            } else {
                name.to_owned()
            })
    };
    let begun = [working("big.bin"), working("Pack/a.bin")];
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    while begun.iter().any(|p| written(p) < 1024 * 1024) {
        assert!(tokio::time::Instant::now() < deadline, "never started");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    h.shutdown().await;
    for p in &begun {
        let have = written(p);
        assert!(
            have > 0 && have < BIG,
            "bad moment: {} has {have}",
            p.display()
        );
    }

    let mut one = e.settings(&s, &s.host, s.port);
    one.lftp.use_temp_file = use_temp_file;
    one.lftp.num_max_connections_per_dir_file = NonZeroU32::MIN;
    one.lftp.num_max_connections_per_root_file = NonZeroU32::MIN;
    let h = e.start(&one);
    wait_for(&h, "both downloaded", 30, |snap| {
        ["big.bin", "Pack"]
            .iter()
            .all(|n| state(snap, n) == Some(FileState::Downloaded))
    })
    .await;
    h.shutdown().await;
    e.assert_same(&s, "big.bin").await;
    e.assert_same(&s, "Pack").await;
    let left = std::fs::read_dir(e.local.join("Pack")).unwrap().count();
    assert_eq!(left, 1, "files left behind");
}

#[tokio::test]
async fn resumes_whole_with_one_connection_final_names() {
    resumes_whole_with_one_connection(false).await;
}

#[tokio::test]
async fn resumes_whole_with_one_connection_temp_names() {
    resumes_whole_with_one_connection(true).await;
}

/// The coordinator's question on the gap thread's three open lftp points:
/// whatever lftp makes of a broken leftover, the check against the seedbox
/// catches it, so none of these shows as Downloaded with wrong bytes.
/// 1. A half-written status file next to wrong data (big.bin).
/// 2. A file under 128 KiB with a leftover status file (small.bin).
/// 3. An empty file next to a status file that says data was written,
///    inside a folder (Pack/a.bin).
/// Each is SeedSync's own (claimed), so lftp resumes it as it is.
#[tokio::test]
async fn broken_lftp_leftovers_never_count_as_downloaded() {
    let Some(s) = server() else { return };
    let e = env(&s).await;
    let mut c = SshClient::new(s.target());
    let q = seedsync_remote::ssh::shell_quote(&e.remote_root);
    // Old dates, or mirror starts files over instead of resuming them.
    sh(
        &mut c,
        &format!(
            "cd {q} && rm -r 'Show S01' && head -c 100000 /dev/urandom > small.bin && \
             mkdir Pack && head -c 3000000 /dev/urandom > Pack/a.bin && \
             touch -d 2020-01-01 big.bin small.bin Pack/a.bin"
        ),
    )
    .await;
    c.close().await;
    let claim = |name: &str| seedsync_transfer::partial::claim(&e.local, name).unwrap();
    let status = |p: &Path| seedsync_transfer::partial::status_path(p);
    // 1. Wrong bytes, and a status cut off half-way through a line.
    claim("big.bin");
    let big = e.local.join("big.bin");
    std::fs::write(&big, vec![0x55u8; 4 * 1024 * 1024]).unwrap();
    std::fs::write(
        status(&big),
        format!("size={BIG}\n0.pos=4194304\n0.limit={}\n1.pos=2000", BIG / 2),
    )
    .unwrap();
    // 2. A small file, wrong bytes, a status that says it is half done.
    claim("small.bin");
    let small = e.local.join("small.bin");
    std::fs::write(&small, vec![0x66u8; 50_000]).unwrap();
    std::fs::write(status(&small), "size=100000\n0.pos=50000\n0.limit=100000\n").unwrap();
    // 3. In a folder: an empty file whose status says 1 MB is there.
    claim("Pack");
    std::fs::create_dir(e.local.join("Pack")).unwrap();
    let a = e.local.join("Pack/a.bin");
    std::fs::write(&a, b"").unwrap();
    std::fs::write(status(&a), "size=3000000\n0.pos=1000000\n0.limit=3000000\n").unwrap();
    for p in [&big, &small, &a] {
        let t = std::fs::FileTimes::new().set_modified(std::time::SystemTime::now());
        std::fs::File::options()
            .write(true)
            .open(p)
            .unwrap()
            .set_times(t)
            .unwrap();
    }

    let h = e.start(&e.settings(&s, &s.host, s.port));
    let snap = wait_for(&h, "all three downloaded and checked", 90, |snap| {
        ["big.bin", "small.bin", "Pack"]
            .iter()
            .all(|n| state(snap, n) == Some(FileState::Downloaded))
    })
    .await;
    h.shutdown().await;
    // Downloaded means the bytes are the seedbox's.
    for name in ["big.bin", "small.bin", "Pack"] {
        e.assert_same(&s, name).await;
    }
    // And each leftover did come out wrong first: the check is what
    // caught it.
    for name in ["big.bin", "small.bin", "Pack/a.bin"] {
        assert!(
            snap.notices.iter().any(|n| n
                .text
                .contains(&format!("'{name}' did not match the seedbox"))),
            "{name}: {:?}",
            snap.notices
        );
    }
}

/// The upgrade from 1.0.0 or 1.1.0, which kept no claims: a download it
/// left half done (lftp's records only) is only probably SeedSync's. It is
/// copied into the fetch folder and carried on there, finishes, checks out
/// and replaces the leftover; no records are left.
#[tokio::test]
async fn a_download_an_older_version_left_carries_on_from_a_copy() {
    for temp in [true, false] {
        an_older_versions_download_carries_on(temp).await;
    }
}

async fn an_older_versions_download_carries_on(temp: bool) {
    let Some(s) = server() else { return };
    let e = env(&s).await;
    let proxy = FaultProxy::start((s.host.clone(), s.port)).await;
    proxy.set_latency(30);
    let mut slow = e.settings(&s, "127.0.0.1", proxy.port);
    slow.lftp.use_temp_file = temp;
    let h = e.start(&slow);
    wait_for(&h, "downloading with bytes on disk", 60, |snap| {
        snap.files.iter().any(|f| {
            f.name == "big.bin"
                && f.state == FileState::Downloading
                && f.local_size.unwrap_or(0) > 0
        })
    })
    .await;
    h.shutdown().await;
    // As the older version left it: in the download folder, with lftp's
    // records, no claims.
    let part = if temp { "big.bin.lftp" } else { "big.bin" };
    let fetch = e.local.join(seedsync_core::FETCH_DIR);
    let big = e.local.join(part);
    let status = seedsync_transfer::partial::status_path(&big);
    std::fs::rename(fetch.join(part), &big).unwrap();
    std::fs::rename(
        seedsync_transfer::partial::status_path(&fetch.join(part)),
        &status,
    )
    .unwrap();
    assert!(status.exists(), "stopped half way");
    std::fs::remove_dir_all(&fetch).unwrap();
    let _ = std::fs::remove_dir_all(e.local.join(seedsync_core::JOBS_DIR));
    assert_eq!(
        seedsync_transfer::partial::ownership(&e.local, "big.bin", false),
        seedsync_transfer::partial::Ownership::Adopted
    );

    let mut fast = e.settings(&s, &s.host, s.port);
    fast.lftp.use_temp_file = temp;
    let h = e.start(&fast);
    // Only the big file counts here: a folder the older version finished
    // but never checked is rightly Not checked.
    let snap = wait_for(&h, "downloaded", 120, |snap| {
        state(snap, "big.bin") == Some(FileState::Downloaded)
    })
    .await;
    assert!(snap.problems.is_empty(), "{:?}", snap.problems);
    h.shutdown().await;
    e.assert_same(&s, "big.bin").await;
    assert!(!status.exists(), "no records left");
    assert!(!e.local.join("big.bin.lftp").exists(), "no partial left");
    assert!(!e.local.join(seedsync_core::FETCH_DIR).exists());
    assert!(!e.local.join(seedsync_core::JOBS_DIR).exists());
}

/// dot's seventh review, on both engines with temporary names on and off:
/// Stop, then Delete local, removes the partial file with its records and
/// its claim, and says it did.
#[tokio::test]
async fn a_stopped_download_can_be_deleted_on_either_engine() {
    use seedsync_core::settings::TransferEngine;
    for engine in [TransferEngine::Lftp, TransferEngine::Native] {
        for temp in [true, false] {
            stop_then_delete(engine, temp).await;
        }
    }
}

async fn stop_then_delete(engine: seedsync_core::settings::TransferEngine, temp: bool) {
    let Some(s) = server() else { return };
    let when = format!("{engine:?}, temporary names {temp}");
    let e = env(&s).await;
    let proxy = FaultProxy::start((s.host.clone(), s.port)).await;
    proxy.set_latency(30);
    let mut slow = e.settings(&s, "127.0.0.1", proxy.port);
    slow.lftp.use_temp_file = temp;
    slow.lftp.transfer_engine = engine;
    let h = e.start(&slow);
    wait_for(&h, "downloading with bytes on disk", 60, |snap| {
        snap.files.iter().any(|f| {
            f.name == "big.bin"
                && f.state == FileState::Downloading
                && f.local_size.unwrap_or(0) > 0
        })
    })
    .await;
    h.command("big.bin", Command::Stop).await.unwrap();
    wait_for(&h, "stopped", 30, |snap| {
        snap.queue.iter().all(|q| q.name != "big.bin")
    })
    .await;
    let fetch = e.local.join(seedsync_core::FETCH_DIR);
    let part = fetch.join(if temp { "big.bin.lftp" } else { "big.bin" });
    assert!(part.exists(), "{when}: stopped half way");
    h.command("big.bin", Command::DeleteLocal).await.unwrap();
    let snap = wait_for(&h, "deleted", 30, |snap| {
        snap.notices.iter().any(|n| n.text.contains("elete"))
    })
    .await;
    assert!(
        snap.notices
            .iter()
            .any(|n| n.text == "Deleted 'big.bin' from this computer"),
        "{when}: {:?}",
        snap.notices
    );
    assert!(!part.exists(), "{when}");
    for r in seedsync_transfer::partial::records_of(&part) {
        assert!(!r.exists(), "{when}: {}", r.display());
    }
    assert!(!seedsync_transfer::partial::claimed(&fetch).contains("big.bin"));
    assert!(!e.local.join("big.bin").exists());
    h.shutdown().await;
}
