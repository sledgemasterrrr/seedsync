#!/usr/bin/env python3
"""Upgrades a SeedSync container in the middle of a 200 MB download.

    eval "$(tests/e2e/ssh-test-server.sh start)"
    packaging/docker/test-upgrade.py OLD_IMAGE NEW_IMAGE

1. The old image runs with Unraid's PUID/PGID. It downloads one file, which
   is then moved away (so it is only in the history), and is halfway through
   a 200 MB file with another one waiting when the container is stopped.
2. The new image starts on the same /config and /downloads, which is what an
   update on Unraid does. The settings, saved server key, queue, history and
   patterns must all still be there, the moved file must not come back, the
   200 MB file must carry on from where it was, and everything must match the
   seedbox (SHA-256).
3. The new container is killed outright (SIGKILL, like a power cut) a few
   times, early in a fresh 200 MB download. That file must match too.

A small proxy in front of the SSH server keeps the downloads slow enough to
stop them halfway, and counts what was really sent. Standard library only.
"""

import argparse
import http.cookiejar
import io
import json
import os
import re
import socket
import sqlite3
import subprocess
import sys
import tarfile
import tempfile
import threading
import time
import urllib.error
import urllib.request
from pathlib import Path

MB = 1_000_000
BIG = 200 * MB
SLOW = 8 * MB  # bytes per second
FAST = 1000 * MB
WEB_PORT = 8895
PROXY_PORT = 8896
SSH_CONTAINER = "seedsync-ssh-test"
REMOTE = "/config/upgrade-test"
NAME = "seedsync-upgrade-test"
STATUS_SUFFIX = ".lftp-pget-status"


def run(*cmd, **kwargs):
    return subprocess.run(cmd, check=True, stdout=subprocess.PIPE, **kwargs).stdout


def ok(text):
    print(f"ok: {text}", flush=True)


def check(condition, text):
    if not condition:
        raise AssertionError(text)
    ok(text)


def wait(what, probe, timeout=90):
    """Waits until probe() is truthy and returns that value."""
    end = time.monotonic() + timeout
    while time.monotonic() < end:
        value = probe()
        if value:
            return value
        time.sleep(0.2)
    raise AssertionError(f"timed out after {timeout} s waiting for: {what}")


class SlowProxy:
    """Forwards to the SSH server with one speed limit for all connections."""

    def __init__(self, target):
        self.target = target
        self.rate = FAST
        self.sent = 0  # bytes from the seedbox
        self.lock = threading.Lock()
        self.next_free = 0.0
        self.listener = socket.create_server(("127.0.0.1", PROXY_PORT), backlog=128)
        threading.Thread(target=self.accept, daemon=True).start()

    def accept(self):
        while True:
            client, _ = self.listener.accept()
            try:
                server = socket.create_connection(self.target)
            except OSError:
                client.close()
                continue
            for source, sink, limited in ((server, client, True), (client, server, False)):
                threading.Thread(
                    target=self.pump, args=(source, sink, limited), daemon=True
                ).start()

    def throttle(self, size):
        with self.lock:
            self.sent += size
            now = time.monotonic()
            self.next_free = max(self.next_free, now) + size / self.rate
            delay = self.next_free - now
        time.sleep(delay)

    def pump(self, source, sink, limited):
        try:
            while data := source.recv(65536):
                if limited:
                    self.throttle(len(data))
                sink.sendall(data)
        except OSError:
            pass
        for s in (source, sink):
            try:
                s.shutdown(socket.SHUT_RDWR)
            except OSError:
                pass


class Api:
    def __init__(self):
        self.opener = urllib.request.build_opener(
            urllib.request.ProxyHandler({}),
            urllib.request.HTTPCookieProcessor(http.cookiejar.CookieJar()),
        )

    def __call__(self, path, body=None):
        request = urllib.request.Request(
            f"http://127.0.0.1:{WEB_PORT}{path}",
            data=None if body is None else json.dumps(body).encode(),
            headers={"Content-Type": "application/json"},
        )
        with self.opener.open(request, timeout=10) as response:
            return json.loads(response.read())

    def code(self, path):
        try:
            self(path)
            return 200
        except urllib.error.HTTPError as e:
            return e.code
        except OSError:
            return None

    def queue(self):
        return [q["name"] for q in self("/api/status")["queue"]]


class Test:
    def __init__(self, work, proxy, new_image):
        self.config = work / "config"
        self.downloads = work / "downloads"
        self.config.mkdir()
        self.downloads.mkdir()
        self.proxy = proxy
        self.new_image = new_image

    # ---- the seedbox ----

    def add_remote(self, name, size):
        """Makes a file of random data on the seedbox and returns its SHA-256."""
        path = f"{REMOTE}/{name}"
        out = run(
            "docker", "exec", SSH_CONTAINER, "sh", "-c",
            f"mkdir -p {REMOTE} && head -c {size} /dev/urandom > {REMOTE}.new"
            f" && chown -R 1000:1000 {REMOTE} {REMOTE}.new && mv {REMOTE}.new {path}"
            f" && sha256sum {path}",
        )
        return out.split()[0].decode()

    # ---- the SeedSync container ----

    def start(self, image):
        subprocess.run(["docker", "rm", "-f", NAME], capture_output=True)
        run(
            "docker", "run", "-d", "--name", NAME, "--network", "host",
            "-e", "PUID=99", "-e", "PGID=100",
            "-v", f"{self.config}:/config", "-v", f"{self.downloads}:/downloads", image,
        )
        api = Api()
        wait("the web page", lambda: api.code("/api/settings") in (200, 401))
        return api

    def logs(self):
        done = subprocess.run(["docker", "logs", NAME], capture_output=True, text=True)
        return done.stdout + done.stderr

    def as_root(self, script, **kwargs):
        """Runs a shell script in a container that sees both folders."""
        return run(
            "docker", "run", "--rm", "--network", "none", "--entrypoint", "sh",
            "-v", f"{self.config}:/config", "-v", f"{self.downloads}:/downloads",
            self.new_image, "-c", script, **kwargs,
        )

    def saved(self):
        """What the database holds. Reads a copy, so nothing is changed."""
        with tempfile.TemporaryDirectory() as d:
            with tarfile.open(fileobj=io.BytesIO(self.as_root("cd /config && tar c seedsync.db*"))) as t:
                for member in t.getmembers():
                    (Path(d) / os.path.basename(member.name)).write_bytes(t.extractfile(member).read())
            db = sqlite3.connect(Path(d) / "seedsync.db")
            rows = {
                "server key": "SELECT value FROM meta WHERE key = 'remote_host_key'",
                "queue": "SELECT name FROM queue ORDER BY position",
                "history": "SELECT name, remote_size, recorded_at FROM downloaded_files ORDER BY name",
                "patterns": "SELECT pattern FROM autoqueue_patterns ORDER BY id",
            }
            found = {what: db.execute(sql).fetchall() for what, sql in rows.items()}
            db.close()
        return found

    # ---- downloaded files ----

    def data_file(self, name):
        # A download that is only probably SeedSync's (killed before it was
        # named, or left by an older version) goes on as a copy in the fetch
        # folder; the one there is the one that grows.
        fetch = self.downloads / ".seedsync-fetch"
        for candidate in (
            fetch / name,
            fetch / f"{name}.lftp",
            self.downloads / name,
            self.downloads / f"{name}.lftp",
        ):
            if candidate.exists():
                return candidate
        return None

    def written(self, name):
        """Roughly how many bytes have arrived. lftp reserves the whole file
        up front, so its size and disk use say nothing: look for data."""
        path = self.data_file(name)
        if path is None:
            return 0
        step = MB // 4
        with open(path, "rb") as f:
            size = os.fstat(f.fileno()).st_size
            return step * sum(any(os.pread(f.fileno(), 64, at)) for at in range(0, size, step))

    def status_files(self):
        return [p.name for p in self.downloads.rglob(f"*{STATUS_SUFFIX}")]

    def sha256(self, name):
        path = self.downloads / name
        return run("sha256sum", str(path)).split()[0].decode() if path.exists() else None

    def wait_finished(self, api, *names):
        def finished():
            states = {f["name"]: f["state"] for f in api("/api/status")["files"]}
            return all(states.get(n) == "downloaded" for n in names)

        wait(f"{', '.join(names)} to finish", finished)


def settings_of(api):
    sections = api("/api/settings")["sections"]
    return {
        (section, e["key"]): (e.get("value"), e.get("has_value"))
        for section, entries in sections.items()
        for e in entries
    }


def legacy_settings(env):
    return f"""[General]
debug = False
verbose = False

[Lftp]
remote_address = 127.0.0.1
remote_username = {env['SEEDSYNC_TEST_SSH_USER']}
remote_password = {env['SEEDSYNC_TEST_SSH_PASSWORD']}
remote_port = {PROXY_PORT}
remote_path = {REMOTE}
local_path = /downloads
remote_path_to_scan_script = /tmp
use_ssh_key = False
num_max_parallel_downloads = 1
num_max_parallel_files_per_download = 2
num_max_connections_per_root_file = 4
num_max_connections_per_dir_file = 2
num_max_total_connections = 0
use_temp_file = True

[Controller]
interval_ms_remote_scan = 2000
interval_ms_local_scan = 1000
interval_ms_downloading_scan = 500
extract_path = /downloads
use_local_path_as_extract_path = True

[Web]
port = {WEB_PORT}

[AutoQueue]
enabled = True
patterns_only = True
auto_extract = False
"""


def upgrade(t, old_image, new_image):
    sha = {
        "moved-away.bin": t.add_remote("moved-away.bin", 3 * MB),
        "half-done.bin": t.add_remote("half-done.bin", BIG),
        "waiting.bin": t.add_remote("waiting.bin", 5 * MB),
    }
    (t.config / "settings.cfg").write_text(legacy_settings(os.environ))
    t.as_root("chown -R 99:100 /config /downloads")

    api = t.start(old_image)
    version = api("/api/about")["version"]
    # The old settings file is only read on the very first start. Without it,
    # nothing below can come from anywhere but the database.
    t.as_root("rm /config/settings.cfg")
    api("/api/autoqueue/patterns", {"pattern": "moved*"})
    t.wait_finished(api, "moved-away.bin")
    check(t.sha256("moved-away.bin") == sha["moved-away.bin"], f"{version} downloaded the first file")
    t.as_root("rm /downloads/moved-away.bin")

    t.proxy.rate = SLOW
    for name in ("half-done.bin", "waiting.bin"):
        api(f"/api/files/{name}/queue", {})
    # lftp first notes down which parts it has after ten seconds. Before
    # that, 1.0.0 could leave gaps that no later version can see.
    wait("1.0.0 to save its progress", t.status_files)
    wait("80 MB of the big file", lambda: t.written("half-done.bin") >= 80 * MB)
    old_settings = settings_of(api)
    run("docker", "stop", NAME)
    kept = t.written("half-done.bin")
    before = t.saved()
    check(kept < BIG * 0.9, f"{version} was stopped with {kept // MB} of 200 MB done")
    check([n for (n,) in before["queue"]] == ["half-done.bin", "waiting.bin"], "both files are in its queue")
    check(len(before["server key"]) == 1, "it saved the server key")
    check([r[0] for r in before["history"]] == ["moved-away.bin"], "the moved file is in its history")

    sent_before = t.proxy.sent
    api = t.start(new_image)
    check(api.code("/api/settings") == 401, "after the upgrade, the web page asks for a login")
    password = re.search(r"^SeedSync web UI password \(made up on first start\): (\S+)", t.logs(), re.M)
    check(password, "the password is in the container log")
    api("/api/login", {"password": password[1]})
    check(api.queue() == ["half-done.bin", "waiting.bin"], "the queue is still there, in order")
    new_settings = settings_of(api)
    changed = {k: (v, new_settings.get(k)) for k, v in old_settings.items() if new_settings.get(k) != v}
    check(not changed, f"all {len(old_settings)} settings are the same {changed or ''}".strip())

    t.proxy.rate = FAST
    t.wait_finished(api, "half-done.bin", "waiting.bin")
    for name in ("half-done.bin", "waiting.bin"):
        check(t.sha256(name) == sha[name], f"{name} matches the seedbox (SHA-256)")
    fetched = t.proxy.sent - sent_before
    # Half of what was kept is a wide margin for data still on its way.
    check(
        fetched < BIG + 5 * MB - kept / 2,
        f"it carried on instead of starting over ({fetched // MB} MB sent after the upgrade)",
    )
    time.sleep(5)  # two more seedbox scans
    check(not (t.downloads / "moved-away.bin").exists(), "the moved file was not downloaded again")
    check(not t.status_files(), "no lftp status files are left")
    after = t.saved()
    check(after["server key"] == before["server key"], "the saved server key is the same")
    check("pinning the seedbox host key" not in t.logs(), "and was not saved anew")
    check(after["patterns"] == before["patterns"], "the auto-queue patterns are the same")
    check(set(before["history"]) <= set(after["history"]), "the history is still there")
    return password[1]


def hard_kills(t, new_image, password):
    sha = t.add_remote("killed.bin", BIG)
    t.proxy.rate = SLOW
    api = Api()
    api("/api/login", {"password": password})
    wait("the new file to be seen", lambda: any(
        f["name"] == "killed.bin" for f in api("/api/status")["files"]))
    api("/api/files/killed.bin/queue", {})
    for more in (5, 15, 30):
        goal = t.written("killed.bin") + more * MB
        wait(f"{more} MB more", lambda: t.written("killed.bin") >= goal)
        run("docker", "kill", "--signal", "KILL", NAME)
        ok(f"killed outright with {t.written('killed.bin') // MB} of 200 MB done")
        api = t.start(new_image)
        api("/api/login", {"password": password})
        check(api.queue() == ["killed.bin"], "the download is still in the queue")
    t.proxy.rate = FAST
    t.wait_finished(api, "killed.bin")
    check(t.sha256("killed.bin") == sha, "killed.bin matches the seedbox (SHA-256)")
    check(not t.status_files(), "no lftp status files are left")


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("old_image")
    parser.add_argument("new_image")
    args = parser.parse_args()
    target = (os.environ["SEEDSYNC_TEST_SSH_HOST"], int(os.environ["SEEDSYNC_TEST_SSH_PORT"]))
    proxy = SlowProxy(target)
    with tempfile.TemporaryDirectory(prefix="seedsync-upgrade-") as d:
        os.chmod(d, 0o755)
        t = Test(Path(d), proxy, args.new_image)
        try:
            password = upgrade(t, args.old_image, args.new_image)
            hard_kills(t, args.new_image, password)
        except (AssertionError, urllib.error.URLError, subprocess.CalledProcessError) as e:
            print(t.logs()[-6000:], file=sys.stderr)
            print(f"FAIL: {e}", file=sys.stderr)
            return 1
        finally:
            subprocess.run(["docker", "rm", "-f", NAME], capture_output=True)
            subprocess.run(["docker", "exec", SSH_CONTAINER, "rm", "-rf", REMOTE, f"{REMOTE}.new"])
            # These belong to 99:100, so a container has to remove them.
            t.as_root("find /config /downloads -mindepth 1 -delete")
    print("all upgrade checks passed")
    return 0


if __name__ == "__main__":
    sys.exit(main())
