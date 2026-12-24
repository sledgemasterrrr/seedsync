//! Shared helpers for integration tests that need a real SSH server.
//!
//! The server comes from environment variables:
//!
//! - `SEEDSYNC_TEST_SSH_HOST`, `SEEDSYNC_TEST_SSH_PORT`
//! - `SEEDSYNC_TEST_SSH_USER`, `SEEDSYNC_TEST_SSH_PASSWORD`
//!
//! CI starts `linuxserver/openssh-server` in Docker for this
//! (`tests/e2e/ssh-test-server.sh`). Without the variables the tests are
//! skipped, unless `SEEDSYNC_REQUIRE_SSH_TESTS=1` (set in CI) makes a missing
//! server a failure.
//!
//! [`FaultProxy`] sits between client and server and can add latency, cut
//! every connection, or refuse new ones for a while (a seedbox reboot).

// Test helpers: panicking on failure is the point.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use seedsync_core::Secret;
use seedsync_remote::{Auth, SshClient, SshTarget};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex;
use tokio::task::JoinHandle;

/// Default time limit for a test command.
pub const T: Duration = Duration::from_secs(30);

/// The SSH test server.
#[derive(Debug, Clone)]
pub struct Server {
    /// Host.
    pub host: String,
    /// Port.
    pub port: u16,
    /// User.
    pub user: String,
    /// Password.
    pub password: String,
}

/// The configured test server, or `None` (test skipped).
pub fn server() -> Option<Server> {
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
    /// A password login target for this server.
    pub fn target(&self) -> SshTarget {
        self.target_via(&self.host.clone(), self.port)
    }
    /// A password login target that connects through `host:port`, such as
    /// a [`FaultProxy`].
    pub fn target_via(&self, host: &str, port: u16) -> SshTarget {
        let mut t = SshTarget::new(
            host,
            port,
            &self.user,
            Auth::Password(Secret::new(&self.password)),
        );
        t.connect_timeout = Duration::from_secs(10);
        t
    }

    /// The server's public key as an OpenSSH line, read over a real login
    /// (what SeedSync pins after its first scan).
    pub async fn public_key(&self) -> String {
        let mut c = SshClient::new(self.target());
        let out = c.exec("true", Duration::from_secs(30)).await;
        assert!(out.is_ok(), "could not log in to read the host key");
        let key = c.host_public_key();
        c.close().await;
        key.unwrap_or_default()
    }
}

/// A unique scratch folder on the server, removed on drop (best effort).
#[derive(Debug)]
pub struct RemoteDir {
    /// Absolute path on the server.
    pub path: String,
    target: SshTarget,
}

impl RemoteDir {
    /// Creates the folder with `mktemp -d`.
    pub async fn new(client: &mut SshClient) -> Self {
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

/// Runs a shell command on the server and asserts it succeeded.
pub async fn sh(client: &mut SshClient, cmd: &str) {
    let out = client.exec(cmd, T).await.unwrap();
    assert!(out.success(), "{cmd}: {}", out.stderr_text());
}

/// A TCP proxy that can add latency, cut all connections, or refuse new ones.
#[derive(Debug)]
pub struct FaultProxy {
    /// Local port to connect to.
    pub port: u16,
    refuse: Arc<AtomicBool>,
    latency_ms: Arc<std::sync::atomic::AtomicU64>,
    delay_ms: Arc<std::sync::atomic::AtomicU64>,
    conns: Arc<Mutex<Vec<JoinHandle<()>>>>,
    open: Arc<OpenCount>,
    accept: JoinHandle<()>,
}

/// Connections open now, and the most there have been at once.
#[derive(Debug, Default)]
struct OpenCount {
    now: AtomicUsize,
    peak: AtomicUsize,
}

/// Counts one connection until dropped, also when its task is aborted.
struct Counted(Arc<OpenCount>);

impl Counted {
    fn new(count: &Arc<OpenCount>) -> Self {
        let now = count.now.fetch_add(1, Ordering::SeqCst) + 1;
        count.peak.fetch_max(now, Ordering::SeqCst);
        Self(count.clone())
    }
}

impl Drop for Counted {
    fn drop(&mut self) {
        self.0.now.fetch_sub(1, Ordering::SeqCst);
    }
}

impl FaultProxy {
    /// Starts a proxy to `upstream`.
    pub async fn start(upstream: (String, u16)) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let refuse = Arc::new(AtomicBool::new(false));
        let latency_ms = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let delay_ms = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let conns: Arc<Mutex<Vec<JoinHandle<()>>>> = Arc::default();
        let open: Arc<OpenCount> = Arc::default();
        let accept = {
            let open = open.clone();
            let (refuse, latency_ms, delay_ms, conns) = (
                refuse.clone(),
                latency_ms.clone(),
                delay_ms.clone(),
                conns.clone(),
            );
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
                    let delay = delay_ms.load(Ordering::SeqCst);
                    let counted = Counted::new(&open);
                    let task = tokio::spawn(async move {
                        let _counted = counted;
                        let Ok(outbound) = TcpStream::connect(up).await else {
                            return;
                        };
                        let (ri, wi) = inbound.into_split();
                        let (ro, wo) = outbound.into_split();
                        // Both directions run inside this task, so aborting
                        // it closes both sockets.
                        if delay > 0 {
                            tokio::join!(delay_line(ri, wo, delay), delay_line(ro, wi, delay));
                        } else {
                            tokio::join!(pipe(ri, wo, lat.clone()), pipe(ro, wi, lat));
                        }
                    });
                    conns.lock().await.push(task);
                }
            })
        };
        Self {
            port,
            refuse,
            latency_ms,
            delay_ms,
            conns,
            open,
            accept,
        }
    }

    /// The most connections that were open at the same time so far.
    pub fn peak_connections(&self) -> usize {
        self.open.peak.load(Ordering::SeqCst)
    }

    /// Adds this much delay to every chunk, both ways.
    pub fn set_latency(&self, ms: u64) {
        self.latency_ms.store(ms, Ordering::SeqCst);
    }

    /// Makes new connections behave like a far-away link: every byte
    /// arrives `ms` later, each way, with no cap on speed (unlike
    /// [`FaultProxy::set_latency`], which slows every chunk down).
    pub fn set_delay(&self, ms: u64) {
        self.delay_ms.store(ms, Ordering::SeqCst);
    }

    /// Cuts every open connection, like a dropped link.
    pub async fn cut_all(&self) {
        for task in self.conns.lock().await.drain(..) {
            task.abort();
        }
    }

    /// While on, new connections are closed at once.
    pub fn set_refusing(&self, on: bool) {
        self.refuse.store(on, Ordering::SeqCst);
    }

    /// Refuses new connections for `duration`, then accepts again. Await the
    /// handle to know the outage is over.
    pub fn refuse_for(&self, duration: Duration) -> JoinHandle<()> {
        self.set_refusing(true);
        let refuse = self.refuse.clone();
        tokio::spawn(async move {
            tokio::time::sleep(duration).await;
            refuse.store(false, Ordering::SeqCst);
        })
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

/// Forwards bytes, each chunk released `ms` after it was read, while
/// reading goes on: pure delay, no throughput cap.
async fn delay_line(
    mut from: tokio::net::tcp::OwnedReadHalf,
    mut to: tokio::net::tcp::OwnedWriteHalf,
    ms: u64,
) {
    let (tx, mut rx) = tokio::sync::mpsc::channel::<(tokio::time::Instant, Vec<u8>)>(4096);
    let reader = async move {
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let n = match from.read(&mut buf).await {
                Ok(0) | Err(_) => return,
                Ok(n) => n,
            };
            let due = tokio::time::Instant::now() + Duration::from_millis(ms);
            if tx.send((due, buf[..n].to_vec())).await.is_err() {
                return;
            }
        }
    };
    let writer = async move {
        while let Some((due, data)) = rx.recv().await {
            tokio::time::sleep_until(due).await;
            if to.write_all(&data).await.is_err() {
                return;
            }
        }
    };
    tokio::join!(reader, writer);
}
