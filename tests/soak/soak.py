#!/usr/bin/env python3
"""Long-running soak test for SeedSync Revamped.

Runs the real `seedsync` binary against the SSH test server (see
tests/e2e/ssh-test-server.sh) through a fault-injecting TCP proxy, keeps
adding files on the "seedbox", and checks for:

- every new file downloaded, byte for byte (SHA-256 on both sides);
- deleted local copies never downloaded again (re-download protection);
- no memory, file-descriptor or thread growth over time (no leaks);
- the web API always answering quickly and the seedbox scan never stalling
  outside the planned outages;
- no stray lftp or ssh processes left behind.

While it runs, the proxy cuts every connection every few minutes, blackholes
the seedbox for 40 s now and then, the download engine is switched between
lftp and the built-in downloader, and (in the first half) SeedSync and its
downloads are killed outright and restarted, like a container crash or a
power cut, to prove downloads resume and nothing is lost or re-fetched.

Usage (Python 3.9+, standard library only):

    eval "$(tests/e2e/ssh-test-server.sh start)"
    cargo build --release
    tests/soak/soak.py --minutes 60 --binary target/release/seedsync

Writes samples.csv and report.json to --out. Exits 1 if any check fails.
"""

import argparse
import csv
import hashlib
import json
import os
import random
import select
import shutil
import signal
import socket
import statistics
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.request

SSH_USER_IN_CONTAINER = "seed"
# One folder per run, so runs never touch each other.
REMOTE_ROOT = f"/config/soak-{os.getpid()}"


def log(msg):
    print(time.strftime("%H:%M:%S"), msg, flush=True)


# ---------- fault-injecting proxy ----------


class FaultProxy:
    """Forwards TCP to the SSH server. Can drop every connection, or swallow
    traffic (a blackhole) for a while, like a flaky home connection."""

    def __init__(self, upstream):
        self.upstream = upstream
        self.sock = socket.socket()
        self.sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        self.sock.bind(("127.0.0.1", 0))
        self.sock.listen(64)
        self.port = self.sock.getsockname()[1]
        self.lock = threading.Lock()
        self.conns = set()
        self.blackhole_until = 0.0
        threading.Thread(target=self._accept, daemon=True).start()

    def _accept(self):
        while True:
            client, _ = self.sock.accept()
            try:
                server = socket.create_connection(self.upstream, timeout=10)
                server.settimeout(None)
            except OSError:
                client.close()
                continue
            with self.lock:
                self.conns.add((client, server))
            threading.Thread(target=self._pump, args=(client, server), daemon=True).start()

    def _pump(self, a, b):
        socks = [a, b]
        try:
            while True:
                ready, _, _ = select.select(socks, [], [], 1.0)
                for s in ready:
                    data = s.recv(65536)
                    if not data:
                        return
                    if time.time() < self.blackhole_until:
                        continue  # swallowed: the peer sees silence
                    (b if s is a else a).sendall(data)
        except OSError:
            return
        finally:
            with self.lock:
                self.conns.discard((a, b))
            for s in (a, b):
                try:
                    s.close()
                except OSError:
                    pass

    def cut_all(self):
        with self.lock:
            conns = list(self.conns)
        for a, b in conns:
            for s in (a, b):
                try:
                    s.shutdown(socket.SHUT_RDWR)
                except OSError:
                    pass
        return len(conns)

    def blackhole(self, seconds):
        self.blackhole_until = time.time() + seconds


# ---------- helpers ----------


def remote(container, script, check=True):
    """Runs a shell script on the seedbox as the SSH user."""
    r = subprocess.run(
        ["docker", "exec", "-u", SSH_USER_IN_CONTAINER, container, "sh", "-c", script],
        capture_output=True,
        text=True,
    )
    if check and r.returncode != 0:
        raise RuntimeError(f"remote command failed: {script!r}: {r.stderr.strip()}")
    return r.stdout


def remote_sums(container, name):
    out = remote(container, f"cd {REMOTE_ROOT} && find '{name}' -type f -exec sha256sum {{}} + | sort -k2")
    return [tuple(line.split(None, 1)) for line in out.splitlines() if line.strip()]


def local_sums(root, name):
    sums = []
    base = os.path.join(root, name)
    paths = [base] if os.path.isfile(base) else [
        os.path.join(d, f) for d, _, fs in os.walk(base) for f in fs
    ]
    for p in paths:
        h = hashlib.sha256()
        with open(p, "rb") as f:
            for chunk in iter(lambda: f.read(1 << 20), b""):
                h.update(chunk)
        sums.append((h.hexdigest(), os.path.relpath(p, root)))
    return sorted(sums, key=lambda s: s[1])


# Talk to the local app directly, never through an HTTP proxy from the
# environment.
# Keeps the login cookie between calls.
OPENER = urllib.request.build_opener(
    urllib.request.ProxyHandler({}), urllib.request.HTTPCookieProcessor()
)
WEB_PASSWORD = "soak test password"


def api(port, path, method="GET", body=None, timeout=10):
    data = json.dumps(body).encode() if body is not None else None
    req = urllib.request.Request(f"http://127.0.0.1:{port}{path}", data=data, method=method)
    if data is not None:
        req.add_header("Content-Type", "application/json")
    with OPENER.open(req, timeout=timeout) as r:
        raw = r.read()
        is_json = r.headers.get("Content-Type", "").startswith("application/json")
        return json.loads(raw) if raw and is_json else raw


def proc_stats(pid):
    with open(f"/proc/{pid}/status") as f:
        status = dict(line.split(":", 1) for line in f if ":" in line)
    rss_kb = int(status["VmRSS"].split()[0])
    threads = int(status["Threads"])
    fds = len(os.listdir(f"/proc/{pid}/fd"))
    with open(f"/proc/{pid}/stat") as f:
        fields = f.read().rsplit(")", 1)[1].split()
    ticks = int(fields[11]) + int(fields[12])  # utime + stime
    return rss_kb, threads, fds, ticks / os.sysconf("SC_CLK_TCK")


def descendants(pid):
    out = subprocess.run(["ps", "-e", "-o", "pid=,ppid=,comm="], capture_output=True, text=True).stdout
    children = {}
    for line in out.splitlines():
        p, pp, comm = line.split(None, 2)
        children.setdefault(int(pp), []).append((int(p), comm.strip()))
    found, todo = [], [pid]
    while todo:
        for c in children.get(todo.pop(), []):
            found.append(c)
            todo.append(c[0])
    return found


def free_port():
    s = socket.socket()
    s.bind(("127.0.0.1", 0))
    port = s.getsockname()[1]
    s.close()
    return port


def flat(files):
    return {f["name"]: f for f in files}


# ---------- the soak ----------


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--minutes", type=float, default=30)
    ap.add_argument("--binary", default="target/release/seedsync")
    ap.add_argument("--container", default="seedsync-ssh-test")
    ap.add_argument("--out", default="soak-results")
    ap.add_argument("--seed", type=int, default=None)
    args = ap.parse_args()

    host = os.environ.get("SEEDSYNC_TEST_SSH_HOST", "127.0.0.1")
    port = int(os.environ.get("SEEDSYNC_TEST_SSH_PORT", "2222"))
    user = os.environ.get("SEEDSYNC_TEST_SSH_USER", "seed")
    password = os.environ.get("SEEDSYNC_TEST_SSH_PASSWORD")
    if not password:
        sys.exit("set the SEEDSYNC_TEST_SSH_* variables (tests/e2e/ssh-test-server.sh start)")
    seed = args.seed if args.seed is not None else random.randrange(1 << 30)
    rng = random.Random(seed)
    os.makedirs(args.out, exist_ok=True)
    log(f"soak for {args.minutes} min, seed {seed}")

    work = tempfile.mkdtemp(prefix="seedsync-soak-")
    config_dir = os.path.join(work, "config")
    downloads = os.path.join(work, "downloads")
    os.makedirs(config_dir)
    os.makedirs(downloads)
    remote(args.container, f"rm -rf {REMOTE_ROOT} && mkdir -p {REMOTE_ROOT}")

    proxy = FaultProxy((host, port))
    web_port = free_port()
    # Configured the way a v0.8.6 user arrives: a legacy settings.cfg that is
    # imported on first start. Auto-queue downloads everything.
    with open(os.path.join(config_dir, "settings.cfg"), "w") as f:
        f.write(
            f"""[General]
debug = False
verbose = False

[Lftp]
remote_address = 127.0.0.1
remote_username = {user}
remote_password = {password.replace('%', '%%')}
remote_port = {proxy.port}
remote_path = {REMOTE_ROOT}
local_path = {downloads}
remote_path_to_scan_script = /tmp
use_ssh_key = False
num_max_parallel_downloads = 2
num_max_parallel_files_per_download = 3
num_max_connections_per_root_file = 4
num_max_connections_per_dir_file = 2
num_max_total_connections = 0
use_temp_file = True

[Controller]
interval_ms_remote_scan = 3000
interval_ms_local_scan = 2000
interval_ms_downloading_scan = 500
extract_path = {downloads}
use_local_path_as_extract_path = True

[Web]
port = {web_port}

[AutoQueue]
enabled = True
patterns_only = False
auto_extract = False
"""
        )

    log_path = os.path.join(args.out, "seedsync.log")
    app_log = open(log_path, "w")
    env = dict(
        os.environ, SEEDSYNC_BIND="127.0.0.1", SEEDSYNC_WEB_PASSWORD=WEB_PASSWORD, RUST_LOG="info"
    )

    def launch():
        return subprocess.Popen(
            [args.binary, "run", "--config-dir", config_dir],
            stdout=app_log,
            stderr=subprocess.STDOUT,
            env=env,
        )

    def wait_healthy():
        for _ in range(120):
            try:
                api(web_port, "/healthz", timeout=2)
                # Sessions don't survive a restart, so log in after each start.
                api(web_port, "/api/login", "POST", {"password": WEB_PASSWORD})
                return
            except (urllib.error.URLError, OSError):
                time.sleep(0.5)
        raise RuntimeError("seedsync did not start; see " + log_path)

    def crash(proc):
        """Kills SeedSync and everything it started at once, like a container
        dying or the power going out."""
        victims = [proc.pid] + [p for p, _ in descendants(proc.pid)]
        for pid in victims:
            try:
                os.kill(pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
        proc.wait()

    app = launch()
    failures = []

    def fail(msg):
        log("FAIL: " + msg)
        failures.append(msg)

    try:
        wait_healthy()

        start = time.time()
        end = start + args.minutes * 60
        created = {}  # name -> created at
        verified = {}  # name -> verified at (local copy then deleted)
        removed_remote = set()
        outages = []  # (from, to) planned seedbox outages
        samples = []
        status_latencies = []
        next_create = start + 5
        next_cut = start + 120
        next_blackhole = start + 200
        next_switch = start + 300
        # Crash drills only in the first half: the second half runs without
        # restarts so the leak checks see one long-lived process.
        # A short run still gets a drill.
        next_crash = start + min(420, (end - start) / 4)
        crashes = 0
        epoch_start = 0  # index of the first sample since the last restart
        engine = "lftp"
        counter = 0
        stall_from = None

        while time.time() < end:
            now = time.time()
            if app.poll() is not None:
                fail(f"seedsync exited with code {app.returncode}")
                break

            # Workload: a new file or folder every ~20 s, at most 6 waiting.
            if now >= next_create and len(created) - len(verified) < 6:
                counter += 1
                name = f"soak-{counter:05d}"
                if rng.random() < 0.6:
                    size = rng.randint(1, 24) * 1024 * 1024 + rng.randint(0, 4095)
                    remote(args.container, f"cd {REMOTE_ROOT} && head -c {size} /dev/urandom > .{name} && mv .{name} {name}")
                else:
                    files = " && ".join(
                        f"head -c {rng.randint(1, 4_000_000)} /dev/urandom > .{name}/sub/f{i}.bin" for i in range(rng.randint(1, 5))
                    )
                    remote(args.container, f"cd {REMOTE_ROOT} && mkdir -p .{name}/sub && {files} && mv .{name} {name}")
                created[name] = now
                next_create = now + rng.uniform(10, 30)

            # Faults.
            if now >= next_cut:
                log(f"fault: cut {proxy.cut_all()} connections")
                outages.append((now, now + 60))
                next_cut = now + rng.uniform(180, 360)
            if now >= next_blackhole:
                log("fault: blackhole for 40 s")
                proxy.blackhole(40)
                outages.append((now, now + 40 + 120))
                next_blackhole = now + rng.uniform(420, 720)
            if now >= next_switch:
                engine = "native" if engine == "lftp" else "lftp"
                api(web_port, "/api/settings", "PUT", {"Lftp": {"transfer_engine": engine}})
                log(f"switched the download engine to {engine}")
                next_switch = now + rng.uniform(480, 900)

            if now >= next_crash and now < start + (end - start) / 2:
                crash(app)
                crashes += 1
                log("drill: killed SeedSync and its downloads; restarting")
                app = launch()
                wait_healthy()
                outages.append((now, time.time() + 120))
                epoch_start = len(samples)
                next_crash = time.time() + rng.uniform(600, 1200)
                continue

            # Health and progress.
            t0 = time.time()
            try:
                snap = api(web_port, "/api/status", timeout=5)
            except (urllib.error.URLError, OSError) as e:
                fail(f"/api/status failed: {e}")
                time.sleep(5)
                continue
            status_latencies.append(time.time() - t0)
            files = flat(snap["files"])

            in_outage = any(a <= now <= b for a, b in outages)
            last_scan = snap.get("last_remote_scan_at") or 0
            if now - last_scan > 120 and not in_outage:
                stall_from = stall_from or now
                if now - stall_from > 60:
                    fail(f"seedbox scan stalled: last scan {now - last_scan:.0f} s ago, state {snap['remote']}")
                    stall_from = now
            else:
                stall_from = None

            for name, at in list(created.items()):
                f = files.get(name)
                local = os.path.join(downloads, name)
                if name in verified:
                    if os.path.exists(local):
                        fail(f"{name} was downloaded again after its local copy was deleted")
                        shutil.rmtree(local, ignore_errors=True) if os.path.isdir(local) else os.remove(local)
                    # Tidy the seedbox a while later.
                    if name not in removed_remote and now - verified[name] > 120:
                        remote(args.container, f"rm -rf {REMOTE_ROOT}/{name}")
                        removed_remote.add(name)
                    continue
                if f and f["state"] == "downloaded":
                    want = remote_sums(args.container, name)
                    got = local_sums(downloads, name)
                    if want != got:
                        fail(f"{name}: local copy differs from the seedbox")
                    shutil.rmtree(local) if os.path.isdir(local) else os.remove(local)
                    verified[name] = now
                    log(f"{name}: downloaded and verified in {now - at:.0f} s")
                elif now - at > 900:
                    fail(f"{name} not downloaded after 15 minutes (state {f and f['state']})")
                    verified[name] = now  # don't report it again

            rss, threads, fds, cpu = proc_stats(app.pid)
            kids = descendants(app.pid)
            samples.append(
                {
                    "t": round(now - start, 1),
                    "rss_kb": rss,
                    "threads": threads,
                    "fds": fds,
                    "cpu_s": round(cpu, 2),
                    "children": len(kids),
                    "files": len(files),
                    "problems": len(snap["problems"]),
                }
            )
            time.sleep(5)

        # Let the last downloads finish, then everything should go quiet.
        log("workload stopped; waiting for the queue to drain")
        drain_end = time.time() + 300
        while time.time() < drain_end:
            snap = api(web_port, "/api/status")
            busy = [f["name"] for f in snap["files"] if f["state"] in ("downloading", "queued")]
            if not busy:
                break
            time.sleep(5)
        time.sleep(10)
        leftover = descendants(app.pid)
        if leftover:
            fail(f"processes left running with nothing to download: {leftover}")

        # ---------- leak checks ----------
        report = {"seed": seed, "minutes": args.minutes, "samples": len(samples), "created": counter,
                  "verified": len(verified), "crash_drills": crashes, "failures": failures}
        # Leak checks look at the process running since the last drill.
        all_samples, samples = samples, samples[epoch_start:]
        n = len(samples)
        if n >= 20:
            warm = samples[n // 5 : 2 * n // 5]
            last = samples[4 * n // 5 :]
            rss_warm = statistics.median(s["rss_kb"] for s in warm)
            rss_last = statistics.median(s["rss_kb"] for s in last)
            fds_warm = max(s["fds"] for s in warm)
            fds_last = max(s["fds"] for s in last)
            thr_warm = max(s["threads"] for s in warm)
            thr_last = max(s["threads"] for s in last)
            cpu_rate = (samples[-1]["cpu_s"] - samples[0]["cpu_s"]) / max(1, samples[-1]["t"] - samples[0]["t"])
            report.update(
                rss_mb_warm=round(rss_warm / 1024, 1), rss_mb_last=round(rss_last / 1024, 1),
                rss_mb_peak=round(max(s["rss_kb"] for s in samples) / 1024, 1),
                fds_warm=fds_warm, fds_last=fds_last, threads_warm=thr_warm, threads_last=thr_last,
                cpu_percent_avg=round(cpu_rate * 100, 1),
                status_ms_median=round(statistics.median(status_latencies) * 1000, 1),
                status_ms_max=round(max(status_latencies) * 1000, 1),
            )
            # Allow allocator noise: 25 % plus 16 MB.
            if rss_last > rss_warm * 1.25 + 16 * 1024:
                fail(f"memory grew from {rss_warm/1024:.1f} MB to {rss_last/1024:.1f} MB")
            if fds_last > fds_warm + 16:
                fail(f"open files grew from {fds_warm} to {fds_last}")
            if thr_last > thr_warm + 8:
                fail(f"threads grew from {thr_warm} to {thr_last}")
            if max(status_latencies) > 2.0:
                fail(f"the web API took {max(status_latencies):.1f} s to answer")
        else:
            fail("too few samples for the leak checks; run for at least 5 minutes")
        if counter and len(verified) < counter * 0.8:
            fail(f"only {len(verified)} of {counter} items were downloaded")

        with open(os.path.join(args.out, "samples.csv"), "w", newline="") as f:
            if all_samples:
                w = csv.DictWriter(f, fieldnames=list(all_samples[0]))
                w.writeheader()
                w.writerows(all_samples)
        report["failures"] = failures
        with open(os.path.join(args.out, "report.json"), "w") as f:
            json.dump(report, f, indent=2)
        log(json.dumps(report, indent=2))
    finally:
        app.send_signal(signal.SIGTERM)
        try:
            app.wait(timeout=30)
        except subprocess.TimeoutExpired:
            fail("seedsync did not stop within 30 s of SIGTERM")
            app.kill()
        app_log.close()
        remote(args.container, f"rm -rf {REMOTE_ROOT}", check=False)
        shutil.rmtree(work, ignore_errors=True)

    if failures:
        log(f"{len(failures)} check(s) failed")
        sys.exit(1)
    log("soak passed")


if __name__ == "__main__":
    main()
