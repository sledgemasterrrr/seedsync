//! Integration tests against a real OpenSSH server.
//!
//! They need a server to talk to, set through environment variables:
//!
//! - `SEEDSYNC_TEST_SSH_HOST`, `SEEDSYNC_TEST_SSH_PORT`
//! - `SEEDSYNC_TEST_SSH_USER`, `SEEDSYNC_TEST_SSH_PASSWORD`
//!
//! CI starts `linuxserver/openssh-server` in Docker for this. Without the
//! variables the tests are skipped, unless `SEEDSYNC_REQUIRE_SSH_TESTS=1`
//! (set in CI) makes a missing server a failure.
//!
//! Network faults are injected with a small TCP proxy between the client and
//! the server that can add latency, cut every connection, or refuse new ones
//! for a while (a seedbox reboot).

// Test helpers outside `#[test]` functions: panicking on failure is the point.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use seedsync_core::{Backoff, ScannedFile, Secret};
use seedsync_remote::{
    Auth, ErrorClass, ListMode, RemoteError, RemoteScanner, SshClient, SshTarget,
};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex;
use tokio::task::JoinHandle;

const T: Duration = Duration::from_secs(30);

struct Server {
    host: String,
    port: u16,
    user: String,
    password: String,
}

fn server() -> Option<Server> {
    let get = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    match (
        get("SEEDSYNC_TEST_SSH_HOST"),
        get("SEEDSYNC_TEST_SSH_PORT"),
        get("SEEDSYNC_TEST_SSH_USER"),
        get("SEEDSYNC_TEST_SSH_PASSWORD"),
    ) {
        (Some(host), Some(port), Some(user), Some(password)) => Some(Server {
            host,
            port: port.parse().expect("SEEDSYNC_TEST_SSH_PORT must be a port"),
            user,
            password,
        }),
        _ => {
            assert!(
                get("SEEDSYNC_REQUIRE_SSH_TESTS").is_none(),
                "SEEDSYNC_REQUIRE_SSH_TESTS is set but the SSH test server variables are missing"
            );
            eprintln!("skipping: no SSH test server configured");
            None
        }
    }
}

impl Server {
    fn target(&self) -> SshTarget {
        self.target_via(&self.host.clone(), self.port)
    }
    fn target_via(&self, host: &str, port: u16) -> SshTarget {
        let mut t = SshTarget::new(
            host,
            port,
            &self.user,
            Auth::Password(Secret::new(&self.password)),
        );
        t.connect_timeout = Duration::from_secs(10);
        t
    }
}

/// A unique scratch folder on the server, removed on drop (best effort).
struct RemoteDir {
    path: String,
    target: SshTarget,
}

impl RemoteDir {
    async fn new(client: &mut SshClient) -> Self {
        let out = client
            .exec("mktemp -d \"$HOME/seedsync-test.XXXXXXXX\"", T)
            .await
            .unwrap();
        assert!(out.success(), "{}", out.stderr_text());
        let path = String::from_utf8(out.stdout).unwrap().trim().to_owned();
        Self {
            path,
            target: client.target().clone(),
        }
    }
}

impl Drop for RemoteDir {
    fn drop(&mut self) {
        let path = self.path.clone();
        let target = self.target.clone();
        let _ = std::thread::spawn(move || {
            let rt = tokio::runtime::Runtime::new().unwrap();
            rt.block_on(async move {
                let mut c = SshClient::new(target);
                let _ = c
                    .exec(
                        &format!("rm -rf {}", seedsync_remote::ssh::shell_quote(&path)),
                        T,
                    )
                    .await;
                c.close().await;
            });
        })
        .join();
    }
}

async fn sh(client: &mut SshClient, cmd: &str) {
    let out = client.exec(cmd, T).await.unwrap();
    assert!(out.success(), "{cmd}: {}", out.stderr_text());
}

/// Creates a tree with awkward names, a partial-download status file and a
/// folder symlink loop.
async fn make_fixture(client: &mut SshClient, root: &str) {
    let q = seedsync_remote::ssh::shell_quote(root);
    sh(
        client,
        &format!(
            "cd {q} && mkdir -p 'Show S01/Sub' Empty \"it's\" && \
             head -c 1000 /dev/zero > 'Show S01/e01.mkv' && \
             head -c 234 /dev/zero > 'Show S01/Sub/e02.mkv' && \
             head -c 5 /dev/zero > \"it's/quote.txt\" && \
             head -c 77 /dev/zero > 'top.bin' && \
             printf 'size=1\\n' > 'top.bin.lftp-pget-status' && \
             head -c 3 /dev/zero > \"$(printf 'tab\\there')\" && \
             ln -s ../'Show S01' 'Show S01/Sub/loop'"
        ),
    )
    .await;
}

fn expected_top(files: &[ScannedFile]) {
    let names: Vec<&str> = files.iter().map(|f| f.name.as_str()).collect();
    assert_eq!(names, ["Empty", "Show S01", "it's", "tab\there", "top.bin"]);
    let show = &files[1];
    assert!(show.is_dir);
    assert_eq!(show.size, 1234, "loop must not be counted");
    assert_eq!(show.find("Sub/e02.mkv").unwrap().size, 234);
    assert_eq!(files[0].size, 0);
    assert_eq!(files[2].find("quote.txt").unwrap().size, 5);
    assert_eq!(files[4].size, 77, "remote size is the real size");
    assert!(files.iter().all(|f| f.modified.is_some()));
}

#[tokio::test]
async fn password_login_and_host_key_pinning() {
    let Some(s) = server() else { return };
    let mut c = SshClient::new(s.target());
    let out = c
        .exec("echo hello; echo oops >&2; exit 7", T)
        .await
        .unwrap();
    assert_eq!(out.stdout, b"hello\n");
    assert_eq!(out.stderr_text(), "oops");
    assert_eq!(out.exit_status, Some(7));
    let fp = c.host_key_fingerprint().unwrap();
    assert!(fp.starts_with("SHA256:"), "{fp}");
    c.close().await;

    // The same key pinned: fine.
    let mut t = s.target();
    t.pinned_host_key = Some(fp);
    let mut c = SshClient::new(t.clone());
    assert!(c.exec("true", T).await.unwrap().success());
    c.close().await;

    // A different pinned key: refused, never retried.
    t.pinned_host_key = Some("SHA256:not-the-real-key".into());
    let err = SshClient::new(t).exec("true", T).await.unwrap_err();
    assert_eq!(err.class(), ErrorClass::HostKeyChanged, "{err}");
}

#[tokio::test]
async fn wrong_password_is_an_auth_error() {
    let Some(s) = server() else { return };
    let mut t = s.target();
    t.auth = Auth::Password(Secret::new("definitely-wrong"));
    let err = SshClient::new(t).exec("true", T).await.unwrap_err();
    assert!(matches!(err, RemoteError::AuthFailed { .. }), "{err}");
    assert_eq!(err.class(), ErrorClass::Auth);
}

#[tokio::test]
async fn nothing_listening_is_temporary() {
    let Some(s) = server() else { return };
    // Bind then drop to get a port with nothing on it.
    let port = TcpListener::bind("127.0.0.1:0")
        .await
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let err = SshClient::new(s.target_via("127.0.0.1", port))
        .exec("true", T)
        .await
        .unwrap_err();
    assert_eq!(err.class(), ErrorClass::Temporary, "{err}");
}

#[tokio::test]
async fn key_login() {
    let Some(s) = server() else { return };
    let mut c = SshClient::new(s.target());
    let key =
        russh::keys::PrivateKey::random(&mut rand::rng(), russh::keys::Algorithm::Ed25519).unwrap();
    let public = key.public_key().to_openssh().unwrap();
    sh(
        &mut c,
        &format!(
            "mkdir -p ~/.ssh && chmod 700 ~/.ssh && echo {} >> ~/.ssh/authorized_keys && chmod 600 ~/.ssh/authorized_keys",
            seedsync_remote::ssh::shell_quote(&public)
        ),
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("id_ed25519");
    std::fs::write(
        &path,
        key.to_openssh(russh::keys::ssh_key::LineEnding::LF)
            .unwrap()
            .as_bytes(),
    )
    .unwrap();

    let mut t = s.target();
    t.auth = Auth::Keys(vec![dir.path().join("missing"), path]);
    let mut kc = SshClient::new(t.clone());
    let out = kc.exec("echo key-ok", T).await.unwrap();
    assert_eq!(out.stdout, b"key-ok\n");

    // No key files at all: a config error, not an endless retry.
    t.auth = Auth::Keys(vec![dir.path().join("missing")]);
    let err = SshClient::new(t).exec("true", T).await.unwrap_err();
    assert_eq!(err.class(), ErrorClass::Config, "{err}");
}

#[tokio::test]
async fn scan_matches_in_both_listing_modes() {
    let Some(s) = server() else { return };
    let mut c = SshClient::new(s.target());
    let dir = RemoteDir::new(&mut c).await;
    make_fixture(&mut c, &dir.path).await;

    let mut auto = RemoteScanner::new(c, &dir.path);
    let scan = auto.scan().await.unwrap();
    assert_eq!(auto.mode(), Some(ListMode::GnuFind));
    expected_top(&scan.files);
    // The loop is reported, not followed.
    assert!(!scan.warnings.is_empty());

    let mut fallback =
        RemoteScanner::new(SshClient::new(s.target()), &dir.path).with_mode(ListMode::FindStat);
    let scan2 = fallback.scan().await.unwrap();
    expected_top(&scan2.files);
}

#[tokio::test]
async fn missing_remote_folder_is_a_config_error() {
    let Some(s) = server() else { return };
    let mut scanner = RemoteScanner::new(SshClient::new(s.target()), "/no/such/folder/here");
    let err = scanner.scan().await.unwrap_err();
    assert!(matches!(err, RemoteError::RemotePathMissing(_)), "{err}");
    assert_eq!(err.class(), ErrorClass::Config);
}

#[tokio::test]
async fn command_timeout_then_recovers() {
    let Some(s) = server() else { return };
    let mut c = SshClient::new(s.target());
    let err = c
        .exec("sleep 10", Duration::from_millis(500))
        .await
        .unwrap_err();
    assert!(matches!(err, RemoteError::CommandTimeout { .. }), "{err}");
    assert!(err.is_temporary());
    assert!(c.exec("true", T).await.unwrap().success());
    assert_eq!(c.connect_count(), 2, "a timed-out link is replaced");
}

// ---------- fault injection ----------

/// A TCP proxy that can add latency, cut all connections, or refuse new ones.
struct FaultProxy {
    port: u16,
    refuse: Arc<AtomicBool>,
    latency_ms: Arc<std::sync::atomic::AtomicU64>,
    conns: Arc<Mutex<Vec<JoinHandle<()>>>>,
    accept: JoinHandle<()>,
}

impl FaultProxy {
    async fn start(upstream: (String, u16)) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let refuse = Arc::new(AtomicBool::new(false));
        let latency_ms = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let conns: Arc<Mutex<Vec<JoinHandle<()>>>> = Arc::default();
        let accept = {
            let (refuse, latency_ms, conns) = (refuse.clone(), latency_ms.clone(), conns.clone());
            tokio::spawn(async move {
                loop {
                    let Ok((inbound, _)) = listener.accept().await else {
                        return;
                    };
                    if refuse.load(Ordering::SeqCst) {
                        drop(inbound);
                        continue;
                    }
                    let up = upstream.clone();
                    let lat = latency_ms.clone();
                    let task = tokio::spawn(async move {
                        let Ok(outbound) = TcpStream::connect(up).await else {
                            return;
                        };
                        let (ri, wi) = inbound.into_split();
                        let (ro, wo) = outbound.into_split();
                        // Both directions run inside this task, so aborting
                        // it closes both sockets.
                        tokio::join!(pipe(ri, wo, lat.clone()), pipe(ro, wi, lat));
                    });
                    conns.lock().await.push(task);
                }
            })
        };
        Self {
            port,
            refuse,
            latency_ms,
            conns,
            accept,
        }
    }

    fn set_latency(&self, ms: u64) {
        self.latency_ms.store(ms, Ordering::SeqCst);
    }

    /// Cuts every open connection, like a dropped link.
    async fn cut_all(&self) {
        for task in self.conns.lock().await.drain(..) {
            task.abort();
        }
    }

    fn set_refusing(&self, on: bool) {
        self.refuse.store(on, Ordering::SeqCst);
    }
}

impl Drop for FaultProxy {
    fn drop(&mut self) {
        self.accept.abort();
    }
}

async fn pipe(
    mut from: tokio::net::tcp::OwnedReadHalf,
    mut to: tokio::net::tcp::OwnedWriteHalf,
    latency_ms: Arc<std::sync::atomic::AtomicU64>,
) {
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = match from.read(&mut buf).await {
            Ok(0) | Err(_) => return,
            Ok(n) => n,
        };
        let ms = latency_ms.load(Ordering::SeqCst);
        if ms > 0 {
            tokio::time::sleep(Duration::from_millis(ms)).await;
        }
        if to.write_all(&buf[..n]).await.is_err() {
            return;
        }
    }
}

#[tokio::test]
async fn reconnects_after_the_link_is_cut() {
    let Some(s) = server() else { return };
    let proxy = FaultProxy::start((s.host.clone(), s.port)).await;
    let mut c = SshClient::new(s.target_via("127.0.0.1", proxy.port));
    assert!(c.exec("true", T).await.unwrap().success());
    proxy.cut_all().await;
    // The first call after the cut may fail as temporary; the next one must
    // reconnect and work.
    if let Err(e) = c.exec("true", T).await {
        assert!(e.is_temporary(), "{e}");
    }
    let out = c.exec("echo back", T).await.unwrap();
    assert_eq!(out.stdout, b"back\n");
    assert!(c.connect_count() >= 2);
}

#[tokio::test]
async fn scan_survives_a_seedbox_outage() {
    let Some(s) = server() else { return };
    let mut setup = SshClient::new(s.target());
    let dir = RemoteDir::new(&mut setup).await;
    make_fixture(&mut setup, &dir.path).await;

    let proxy = FaultProxy::start((s.host.clone(), s.port)).await;
    let mut scanner = RemoteScanner::new(
        SshClient::new(s.target_via("127.0.0.1", proxy.port)),
        &dir.path,
    );
    expected_top(&scanner.scan().await.unwrap().files);

    // The seedbox "reboots": every link drops and new ones are refused for
    // a few seconds.
    proxy.cut_all().await;
    proxy.set_refusing(true);
    let fast = Backoff {
        initial: Duration::from_millis(300),
        max: Duration::from_secs(1),
        ..Backoff::default()
    };
    let restore = {
        let refuse = proxy.refuse.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(3)).await;
            refuse.store(false, Ordering::SeqCst);
        })
    };
    let scan = scanner.scan_with_retry(fast, 30).await.unwrap();
    expected_top(&scan.files);
    restore.await.unwrap();
    assert!(scanner.client().connect_count() >= 2);
}

#[tokio::test]
async fn scan_works_over_a_slow_link() {
    let Some(s) = server() else { return };
    let mut setup = SshClient::new(s.target());
    let dir = RemoteDir::new(&mut setup).await;
    make_fixture(&mut setup, &dir.path).await;

    let proxy = FaultProxy::start((s.host.clone(), s.port)).await;
    proxy.set_latency(150);
    let mut scanner = RemoteScanner::new(
        SshClient::new(s.target_via("127.0.0.1", proxy.port)),
        &dir.path,
    );
    expected_top(&scanner.scan().await.unwrap().files);
}

#[tokio::test]
async fn retry_gives_up_fast_on_errors_retrying_cannot_fix() {
    let Some(s) = server() else { return };
    let mut t = s.target();
    t.auth = Auth::Password(Secret::new("wrong"));
    let mut scanner = RemoteScanner::new(SshClient::new(t), "/tmp");
    let started = std::time::Instant::now();
    let err = scanner
        .scan_with_retry(Backoff::default(), 10)
        .await
        .unwrap_err();
    assert_eq!(err.class(), ErrorClass::Auth);
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "must not back off on auth errors"
    );
}
