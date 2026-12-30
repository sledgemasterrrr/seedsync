"""The SeedSync test lab: a seedbox (fake or real), a network fault proxy and
one SeedSync, all driven from here. server.py offers it to agents over MCP.

Safety rules this file enforces (tests: test_lab.py):

- It works in two folders only: /lab, and one folder on the seedbox whose
  name must start with "seedsync-lab". Each gets a marker file when the lab
  makes it. A folder that already has things in it and no marker is refused,
  so a wrong path mapping can't point the lab at real downloads.
- Names from the caller are single path parts, never paths.
- The seedbox address, user and password are never returned, and are cut out
  of logs.
- SeedSync builds only come from this project's own releases and images.
"""

import asyncio
import configparser
import gzip
import hashlib
import http.cookiejar
import io
import json
import os
import platform
import re
import secrets
import shlex
import shutil
import signal
import subprocess
import tarfile
import tempfile
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path

MB = 1_000_000
MARKER = ".seedsync-lab"
FOLDER_PREFIX = "seedsync-lab"
REPO = "sledgemasterrrr/seedsync"
IMAGE = "sledgemasterrrr/seedsync-revamped"
SSHD_PORT = 2200
PROXY_PORT = 2201
WEB_PORT = 8800
TARGETS = ("local", "seedbox")


class LabError(Exception):
    """A refusal or failure, worded for the agent that called."""


def check_name(name):
    """A file or folder name made by or for the lab: one path part."""
    if (
        not isinstance(name, str)
        or not name
        or name.startswith(".")
        or "/" in name
        or "\\" in name
        or any(ord(c) < 32 or ord(c) == 127 for c in name)
        or len(name.encode()) > 200
    ):
        raise LabError(
            "a name must be one file or folder name: no slashes, no control "
            "characters, not starting with a dot, at most 200 bytes"
        )
    return name


def claim_folder(path):
    """Marks a local folder as the lab's, or refuses it."""
    path = Path(path)
    path.mkdir(parents=True, exist_ok=True)
    if not os.access(path, os.W_OK | os.X_OK):
        raise LabError(f"no permission to write to {path}; give the mapped folder to user 99, group 100: "
                       "chown 99:100 <folder>")
    if (path / MARKER).is_file():
        return path
    # A second disk for the fake seedbox is mounted at /lab/seedbox, and Docker
    # makes that mount point first. The lab only uses its own folder in there.
    if any(p for p in path.iterdir() if not (p.name == "seedbox" and (p.is_mount() or not any(p.iterdir())))):
        raise LabError(
            f"{path} already has files in it and no {MARKER} marker, so it isn't the "
            "lab's. Map an empty folder made for the lab"
        )
    (path / MARKER).write_text("This folder belongs to the SeedSync test lab. It gets wiped.\n")
    return path


def empty(folder):
    """Deletes what is in one of the lab's own folders. Links are removed,
    never followed."""
    for entry in Path(folder).iterdir():
        if entry.is_dir() and not entry.is_symlink():
            shutil.rmtree(entry)
        else:
            entry.unlink()


# ---------- the seedbox ----------


class Seedbox:
    """Runs a few fixed shell scripts over SSH, always inside the lab folder."""

    def __init__(self, target, env, home):
        self.target = target
        self.home = Path(home)
        self.root = None  # absolute path, known after prepare()
        if target == "local":
            self.host, self.port, self.user = "127.0.0.1", SSHD_PORT, "lab"
            self.password, self.key = "", self.home / "local-key/id_ed25519"
            self.folder = "/lab/seedbox/seedsync-lab"
            self.max_gb = float(env.get("LAB_LOCAL_MAX_GB") or 20)
        else:
            self.host = env.get("LAB_SEEDBOX_HOST", "")
            self.port = int(env.get("LAB_SEEDBOX_PORT") or 22)
            self.user = env.get("LAB_SEEDBOX_USER", "")
            self.password = env.get("LAB_SEEDBOX_PASSWORD", "")
            key = Path("/keys/id_ed25519")
            self.key = None if self.password else key
            self.folder = env.get("LAB_SEEDBOX_DIR") or "seedsync-lab"
            self.max_gb = float(env.get("LAB_SEEDBOX_MAX_GB") or 10)
            if not self.host or not self.user:
                raise LabError(
                    "no real seedbox is set up for this lab (LAB_SEEDBOX_HOST and "
                    "LAB_SEEDBOX_USER are empty); use target 'local'"
                )
            if not self.password and not key.is_file():
                raise LabError("no seedbox login: set LAB_SEEDBOX_PASSWORD or map a key to /keys")
        last = self.folder.rstrip("/").rsplit("/", 1)[-1]
        if not last.startswith(FOLDER_PREFIX) or ".." in self.folder.split("/"):
            raise LabError(f"the seedbox folder's name must start with '{FOLDER_PREFIX}'")

    def secrets(self):
        if self.target == "local":
            return []
        # The folder usually has the user name in it, which is one of these.
        return [s for s in (self.host, self.password, self.user) if s]

    def ssh(self, script, *args, stdin=None, timeout=600):
        """Runs `script` with "$1", "$2".. set to args. Never builds a script
        out of caller text."""
        remote = " ".join(shlex.quote(a) for a in ("sh", "-c", script, "lab", *map(str, args)))
        cmd = ["ssh", "-p", str(self.port), "-o", "ConnectTimeout=20",
               "-o", "StrictHostKeyChecking=accept-new", "-o", "LogLevel=ERROR",
               "-o", "ServerAliveInterval=15", "-o", "NumberOfPasswordPrompts=1",
               "-o", f"UserKnownHostsFile={self.home}/.ssh/known_hosts_lab"]
        env = dict(os.environ)
        if self.password:
            cmd += ["-o", "PubkeyAuthentication=no",
                    "-o", "PreferredAuthentications=password,keyboard-interactive"]
            env.update(SSH_ASKPASS="/opt/lab/askpass.sh", SSH_ASKPASS_REQUIRE="force",
                       LAB_ASKPASS=self.password)
        else:
            cmd += ["-i", str(self.key), "-o", "IdentitiesOnly=yes", "-o", "BatchMode=yes"]
        cmd += ["-l", self.user, "--", self.host, remote]
        try:
            r = subprocess.run(cmd, env=env, timeout=timeout, capture_output=True,
                               stdin=stdin if stdin is not None else subprocess.DEVNULL)
        except subprocess.TimeoutExpired:
            raise LabError(f"the seedbox didn't finish within {timeout} s") from None
        if r.returncode != 0:
            err = r.stderr.decode(errors="replace").strip()[-400:]
            raise LabError(f"seedbox command failed (exit {r.returncode}): {err}")
        return r.stdout.decode(errors="surrogateescape")

    def prepare(self):
        """Makes the lab folder, or refuses one that isn't the lab's."""
        out = self.ssh(
            'set -eu; case "$1" in /*) d=$1;; *) d=$HOME/$1;; esac\n'
            '[ ! -L "$d" ] || { echo "the lab folder is a link" >&2; exit 3; }\n'
            'mkdir -p "$d" || { echo "no permission to make the lab folder; the folder it goes in has to '
            'belong to the login user (user 99 for the fake seedbox: chown 99:100 <folder>)" >&2; exit 3; }\n'
            'cd "$d"\n'
            'if [ ! -f "$2" ]; then\n'
            '  [ -z "$(ls -A)" ] || { echo "the folder has files in it that are not the lab\'s" >&2; exit 3; }\n'
            '  echo "SeedSync test lab. This folder gets wiped." > "$2"\n'
            'fi\n'
            'mkdir -p data tmp; pwd -P',
            self.folder, MARKER, timeout=60)
        root = out.strip()
        if not root.startswith("/") or not root.rsplit("/", 1)[-1].startswith(FOLDER_PREFIX):
            raise LabError("the seedbox folder resolves to somewhere that isn't the lab's")
        self.root = root

    @property
    def data(self):
        return f"{self.root}/data"

    def run(self, script, *args, **kwargs):
        """ssh(), in the data folder and only if the marker is there."""
        if self.root is None:
            self.prepare()
        guard = 'set -eu; cd "$1"; [ -f "$2" ]; cd data; shift 2\n'
        return self.ssh(guard + script, self.root, MARKER, *args, **kwargs)

    def room_for(self, size):
        used = int(self.run("du -sk .. | cut -f1").strip()) * 1024
        if used + size > self.max_gb * 1e9:
            raise LabError(
                f"that would put {(used + size) / 1e9:.1f} GB in the lab folder on this "
                f"seedbox; the limit is {self.max_gb:g} GB. Delete some lab files first"
            )

    def make(self, name, size_mb, files=1):
        """Random data, moved into place whole so no scan sees half of it."""
        size = int(size_mb * MB)
        self.room_for(size)
        if files == 1:
            self.run('rm -rf "../tmp/$1"; head -c "$2" /dev/urandom > "../tmp/$1"; '
                     'rm -rf "./$1"; mv "../tmp/$1" "./$1"', name, size, timeout=1800)
        else:
            self.run('rm -rf "../tmp/$1"; mkdir -p "../tmp/$1/sub folder"; i=1\n'
                     'while [ $i -le "$3" ]; do d=; [ $((i % 3)) -ne 0 ] || d="sub folder/"\n'
                     'head -c "$2" /dev/urandom > "../tmp/$1/${d}part $i.bin"; i=$((i+1)); done\n'
                     'rm -rf "./$1"; mv "../tmp/$1" "./$1"',
                     name, size // files, files, timeout=1800)

    def overwrite(self, name):
        """New content, same size and same file, as if it was re-uploaded."""
        self.run('n=$(wc -c < "./$1"); head -c "$n" /dev/urandom | dd of="./$1" conv=notrunc bs=1M 2>/dev/null',
                 name, timeout=1800)

    def upload(self, name, path):
        self.room_for(os.path.getsize(path))
        with open(path, "rb") as f:
            self.run('cat > "../tmp/$1"; mv "../tmp/$1" "./$1"', name, stdin=f, timeout=1800)

    def files(self):
        out = self.run("find . -mindepth 1 -type f -size -1000000000 -exec wc -c {} \\;")
        listing = {}
        for line in out.splitlines():
            size, _, path = line.strip().partition(" ")
            listing[path.removeprefix("./")] = int(size)
        return listing

    def sums(self, name):
        out = self.run('[ -e "./$1" ]; if command -v sha256sum >/dev/null; then set -- sha256sum "$1"; '
                       'else set -- "shasum -a 256" "$1"; fi\nfind "./$2" -type f -exec $1 {} +',
                       name, timeout=3600)
        return {line[66:].removeprefix("./"): line[:64] for line in out.splitlines()}

    def delete(self, name):
        self.run('rm -rf "./$1"', name)

    def wipe(self):
        self.run("find . ../tmp -mindepth 1 -maxdepth 1 -exec rm -rf {} +", timeout=1800)

    def remove_all(self):
        """Takes the lab folder itself off the seedbox."""
        if self.root is None:
            self.prepare()
        self.ssh('set -eu; cd "$1"; [ -f "$2" ]; rm -rf ./data ./tmp; rm "./$2"; cd /; rmdir "$1"',
                 self.root, MARKER, timeout=1800)
        self.root = None


# ---------- network faults ----------


class Proxy:
    """Sits between SeedSync and the seedbox. Everything lives on one asyncio
    loop in its own thread; the other threads only set plain values."""

    def __init__(self, port=PROXY_PORT):
        self.port = port
        self.upstream = ("127.0.0.1", SSHD_PORT)
        self.calm()
        self.sent = 0  # bytes from the seedbox to SeedSync
        self.open = set()
        self.most_open = 0
        self.next_free = 0.0
        self.loop = asyncio.new_event_loop()
        ready = threading.Event()

        async def serve():
            await asyncio.start_server(self._client, "127.0.0.1", self.port, backlog=200, limit=1 << 18)
            ready.set()

        def run():
            asyncio.set_event_loop(self.loop)
            self.loop.create_task(serve())
            self.loop.run_forever()

        threading.Thread(target=run, daemon=True).start()
        if not ready.wait(10):
            raise RuntimeError("the fault proxy did not start")

    def calm(self):
        self.rate = 0.0  # bytes per second for all connections, 0 = no limit
        self.rate_each = 0.0
        self.latency = 0.0
        self.refuse_until = 0.0
        self.freeze_until = 0.0

    def view(self):
        now = time.monotonic()
        return {
            "speed_limit_mb_s": self.rate / MB,
            "speed_limit_each_mb_s": self.rate_each / MB,
            "latency_ms": round(self.latency * 1000),
            "refusing_for_s": max(0, round(self.refuse_until - now)),
            "frozen_for_s": max(0, round(self.freeze_until - now)),
            "open_connections": len(self.open),
            "most_connections_at_once": self.most_open,
            "mb_sent_by_seedbox": round(self.sent / MB, 1),
        }

    def cut(self):
        n = len(self.open)

        def go():
            for writers in list(self.open):
                for w in writers:
                    w.transport.abort()

        self.loop.call_soon_threadsafe(go)
        return n

    async def _client(self, reader, writer):
        if time.monotonic() < self.refuse_until:
            writer.transport.abort()
            return
        try:
            up_reader, up_writer = await asyncio.wait_for(
                asyncio.open_connection(*self.upstream, limit=1 << 18), 20)
        except (OSError, asyncio.TimeoutError):
            writer.transport.abort()
            return
        pair = (writer, up_writer)
        self.open.add(pair)
        self.most_open = max(self.most_open, len(self.open))
        try:
            await asyncio.gather(self._pump(reader, up_writer, False),
                                 self._pump(up_reader, writer, True))
        finally:
            self.open.discard(pair)

    async def _pump(self, reader, writer, down):
        queue = asyncio.Queue(64)

        async def read():
            free = 0.0
            try:
                while data := await reader.read(65536):
                    if down:
                        self.sent += len(data)
                        now = time.monotonic()
                        wait = 0.0
                        if self.rate:
                            self.next_free = max(self.next_free, now) + len(data) / self.rate
                            wait = self.next_free - now
                        if self.rate_each:
                            free = max(free, now) + len(data) / self.rate_each
                            wait = max(wait, free - now)
                        # Short waits add up in next_free, so none is lost.
                        if wait > 0.005:
                            await asyncio.sleep(min(wait, 5))
                    await queue.put((time.monotonic() + self.latency, data))
            except OSError:
                pass
            await queue.put((0, b""))

        async def write():
            try:
                while True:
                    due, data = await queue.get()
                    if not data:
                        break
                    while (wait := max(due, self.freeze_until) - time.monotonic()) > 0:
                        await asyncio.sleep(min(wait, 0.5))
                    writer.write(data)
                    await writer.drain()
            except OSError:
                # Keep emptying the queue, or read() would wait for ever.
                while (await queue.get())[1]:
                    pass
            finally:
                writer.close()

        await asyncio.gather(read(), write())


# ---------- SeedSync builds ----------

VERSION = re.compile(r"^(?:edge|latest|\d+\.\d+\.\d+|sha-[0-9a-f]{7}|build-[0-9a-f]{7,40})$")


class Builds:
    """SeedSync binaries, one folder each. They come from this project's own
    GitHub releases or image registry, nowhere else."""

    def __init__(self, folder):
        self.folder = Path(folder)
        self.folder.mkdir(exist_ok=True)

    def path(self, name):
        if not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9._-]{0,60}", name or ""):
            raise LabError("not a build name")
        p = self.folder / name / "seedsync"
        if not p.is_file():
            raise LabError(f"build '{name}' isn't installed; see list_builds and install_build")
        return p

    def list(self):
        out = {}
        for p in sorted(self.folder.glob("*/seedsync")):
            v = subprocess.run([p, "--version"], capture_output=True, text=True, timeout=10).stdout
            with open(p, "rb") as f:
                digest = hashlib.file_digest(f, "sha256").hexdigest()
            out[p.parent.name] = {"version": v.strip(), "sha256": digest}
        return out

    @staticmethod
    def fetch(url, headers=None, limit=200 * MB):
        req = urllib.request.Request(url, headers={"User-Agent": "seedsync-lab", **(headers or {})})
        try:
            with urllib.request.urlopen(req, timeout=60) as r:
                data = r.read(limit + 1)
        except urllib.error.HTTPError as e:
            raise LabError(f"download failed: HTTP {e.code}") from None
        except OSError as e:
            raise LabError(f"download failed: {e}") from None
        if len(data) > limit:
            raise LabError("download failed: bigger than expected")
        return data

    def install(self, version):
        if not VERSION.fullmatch(version or ""):
            raise LabError(
                "version must be edge, latest, a release like 1.1.0, sha-<7 hex> (a master "
                "commit) or build-<commit> (made by the 'Lab build' workflow)"
            )
        binary = self._deb(version) if version[0].isdigit() else self._image(version)
        target = self.folder / version
        target.mkdir(exist_ok=True)
        new = target / "seedsync.new"
        new.write_bytes(binary)
        new.chmod(0o755)
        new.rename(target / "seedsync")
        return self.list()[version]

    def _arch(self):
        return {"x86_64": "amd64", "aarch64": "arm64"}[platform.machine()]

    def _deb(self, version):
        base = f"https://github.com/{REPO}/releases/download/v{version}"
        name = f"seedsync_{version}_{self._arch()}.deb"
        sums = self.fetch(f"{base}/SHA256SUMS").decode()
        want = {n.strip().removeprefix("./"): s for s, n in
                (line.split(None, 1) for line in sums.splitlines() if line.strip())}
        deb = self.fetch(f"{base}/{name}")
        if hashlib.sha256(deb).hexdigest() != want.get(name):
            raise LabError("the package doesn't match its checksum")
        with tempfile.TemporaryDirectory() as d:
            (Path(d) / "s.deb").write_bytes(deb)
            tar = subprocess.run(["dpkg-deb", "--fsys-tarfile", f"{d}/s.deb"],
                                 capture_output=True, check=True).stdout
        return self._from_tar(tar, "usr/bin/seedsync") or self._missing()

    def _image(self, tag):
        api = f"https://ghcr.io/v2/{IMAGE}"
        token = json.loads(self.fetch(f"https://ghcr.io/token?scope=repository:{IMAGE}:pull"))["token"]
        auth = {"Authorization": f"Bearer {token}"}
        kinds = ("application/vnd.oci.image.index.v1+json, application/vnd.oci.image.manifest.v1+json, "
                 "application/vnd.docker.distribution.manifest.list.v2+json, "
                 "application/vnd.docker.distribution.manifest.v2+json")
        manifest = json.loads(self.fetch(f"{api}/manifests/{tag}", {**auth, "Accept": kinds}))
        if "manifests" in manifest:
            mine = [m for m in manifest["manifests"]
                    if m.get("platform", {}).get("architecture") == self._arch()]
            if not mine:
                raise LabError(f"no {self._arch()} image for {tag}")
            manifest = json.loads(self.blob(f"{api}/manifests/{mine[0]['digest']}",
                                            mine[0]["digest"], {**auth, "Accept": kinds}))
        # The binary is in one of the small layers near the end.
        for layer in reversed(manifest["layers"]):
            if layer["size"] > 60 * MB:
                continue
            data = self.blob(f"{api}/blobs/{layer['digest']}", layer["digest"], auth)
            if layer["mediaType"].endswith("gzip"):
                data = gzip.decompress(data)
            if binary := self._from_tar(data, "usr/local/bin/seedsync"):
                return binary
        self._missing()

    def blob(self, url, digest, headers):
        data = self.fetch(url, headers)
        if "sha256:" + hashlib.sha256(data).hexdigest() != digest:
            raise LabError("the download doesn't match its checksum")
        return data

    @staticmethod
    def _from_tar(data, path):
        with tarfile.open(fileobj=io.BytesIO(data)) as tar:
            for member in tar:
                if member.isfile() and member.name.removeprefix("./") == path:
                    return tar.extractfile(member).read()
        return None

    @staticmethod
    def _missing():
        raise LabError("no seedsync binary found in that package")


# ---------- SeedSync under test ----------

# What an agent may change. The seedbox address, login and all folders are
# not in here: they are what keeps SeedSync inside the lab.
SETTINGS = {
    "General": {"debug", "verbose"},
    "Lftp": {
        "num_max_parallel_downloads", "num_max_parallel_files_per_download",
        "num_max_connections_per_root_file", "num_max_connections_per_dir_file",
        "num_max_total_connections", "use_temp_file", "transfer_engine",
    },
    "Controller": {
        "interval_ms_remote_scan", "interval_ms_local_scan",
        "interval_ms_downloading_scan", "extract_overwrite",
    },
    "AutoQueue": {"enabled", "patterns_only", "auto_extract"},
}
MAX_CONNECTIONS = 64


def check_settings(settings):
    """{"Lftp": {"transfer_engine": "native"}} with allowed keys only."""
    clean = {}
    for section, values in (settings or {}).items():
        for key, value in values.items():
            if key not in SETTINGS.get(section, ()):
                raise LabError(f"the lab doesn't let {section}.{key} be changed; allowed: "
                               + json.dumps({k: sorted(v) for k, v in SETTINGS.items()}))
            value = str(value).lower() if isinstance(value, bool) else str(value)
            if not re.fullmatch(r"[A-Za-z0-9_]{1,20}", value):
                raise LabError(f"{section}.{key}: not a plain number, word or true/false")
            if key == "num_max_total_connections" and not 1 <= int(value or 0) <= MAX_CONNECTIONS:
                raise LabError(f"num_max_total_connections must be 1 to {MAX_CONNECTIONS} in the lab")
            clean.setdefault(section, {})[key] = value
    return clean


def children_of(pid):
    kids = {}
    for p in Path("/proc").glob("[0-9]*/stat"):
        try:
            fields = p.read_text().rsplit(")", 1)[1].split()
        except OSError:
            continue
        kids.setdefault(int(fields[1]), []).append(int(p.parent.name))
    found, todo = [], [pid]
    while todo:
        for k in kids.get(todo.pop(), []):
            found.append(k)
            todo.append(k)
    return found


class App:
    def __init__(self, base, builds, proxy):
        self.base = Path(base)
        self.builds = builds
        self.proxy = proxy
        self.process = None
        self.setup = None
        self.box = None
        self.password = secrets.token_urlsafe(18)
        self.log = self.base / "seedsync.log"
        for d in ("config", "downloads"):
            (self.base / d).mkdir(exist_ok=True)

    @property
    def downloads(self):
        small = self.setup and self.setup["small_disk"]
        return Path("/small") if small else self.base / "downloads"

    def running(self):
        return self.process is not None and self.process.poll() is None

    def start(self, box, build="edge", settings=None, via_proxy=True, small_disk=False, fresh=False):
        if self.running():
            raise LabError("SeedSync is already running; stop_seedsync first")
        settings = check_settings(settings)
        binary = self.builds.path(build)
        if small_disk and not os.path.ismount("/small"):
            raise LabError("no small disk here; start the container with --tmpfs /small:size=64m,uid=99,gid=100")
        box.prepare()
        setup = {"target": box.target, "via_proxy": via_proxy, "small_disk": small_disk}
        config = self.base / "config"
        old = config / "lab-setup.json"
        same = old.is_file() and json.loads(old.read_text()) == setup
        self.setup, self.box = setup, box
        if fresh or not same:
            empty(config)
            empty(self.downloads)
            self.log.write_text("")
        self.proxy.upstream = (box.host, box.port)
        host, port = ("127.0.0.1", PROXY_PORT) if via_proxy else (box.host, box.port)
        if not (config / "settings.cfg").exists():
            self._settings_file(config, box, host, port)
            old.write_text(json.dumps(setup))
        # SeedSync logs in with the key of its own user. Only the one for
        # this target may be there.
        own_key = Path(os.environ["HOME"]) / ".ssh/id_ed25519"
        own_key.unlink(missing_ok=True)
        if box.key:
            with open(os.open(own_key, os.O_WRONLY | os.O_CREAT, 0o600), "wb") as f:
                f.write(box.key.read_bytes())
        self._launch(binary)
        self.build = build
        if settings:
            self.api("/api/settings", settings, "PUT")

    def _settings_file(self, config, box, host, port):
        """The way a v0.8.6 user arrives: every version can import this."""
        c = configparser.RawConfigParser()
        c.optionxform = str
        esc = lambda v: str(v).replace("%", "%%")
        c["General"] = {"debug": "False", "verbose": "False"}
        c["Lftp"] = {
            "remote_address": esc(host), "remote_username": esc(box.user),
            "remote_password": esc(box.password), "remote_port": port,
            "remote_path": esc(box.data), "local_path": self.downloads,
            "remote_path_to_scan_script": "/tmp", "use_ssh_key": str(not box.password),
            "num_max_parallel_downloads": 2, "num_max_parallel_files_per_download": 4,
            "num_max_connections_per_root_file": 4, "num_max_connections_per_dir_file": 4,
            "num_max_total_connections": 16, "use_temp_file": "False",
        }
        c["Controller"] = {
            "interval_ms_remote_scan": 3000, "interval_ms_local_scan": 1000,
            "interval_ms_downloading_scan": 500, "extract_path": self.downloads,
            "use_local_path_as_extract_path": "True",
        }
        c["Web"] = {"port": WEB_PORT}
        c["AutoQueue"] = {"enabled": "False", "patterns_only": "False", "auto_extract": "False"}
        with open(os.open(config / "settings.cfg", os.O_WRONLY | os.O_CREAT, 0o600), "w") as f:
            c.write(f)

    def _launch(self, binary):
        self.binary = binary
        # Only what SeedSync needs: not the lab's token or the seedbox login.
        env = {k: os.environ[k] for k in ("PATH", "HOME", "LANG", "LC_ALL") if k in os.environ}
        env.update(NO_COLOR="1", SEEDSYNC_BIND="127.0.0.1", SEEDSYNC_WEB_PASSWORD=self.password)
        with open(self.log, "a") as log:
            self.process = subprocess.Popen(
                [binary, "run", "--config-dir", self.base / "config"],
                stdout=log, stderr=subprocess.STDOUT, env=env, cwd="/", start_new_session=True)
        self.opener = urllib.request.build_opener(
            urllib.request.ProxyHandler({}),
            urllib.request.HTTPCookieProcessor(http.cookiejar.CookieJar()))
        end = time.monotonic() + 40
        while True:
            if not self.running():
                raise LabError("SeedSync stopped right after starting; see get_logs")
            try:
                self.api("/healthz")
                break
            except LabError:
                if time.monotonic() > end:
                    raise LabError("SeedSync did not answer within 40 s; see get_logs") from None
                time.sleep(0.2)
        try:
            self.api("/api/login", {"password": self.password})
        except LabError as e:
            # 1.0.0 has no login.
            if "404" not in str(e) and "405" not in str(e):
                raise

    def restart(self):
        self._launch(self.binary)

    def kill(self):
        """SeedSync and its downloads all at once, like a power cut."""
        if not self.running():
            raise LabError("SeedSync isn't running")
        for pid in [self.process.pid, *children_of(self.process.pid)]:
            try:
                os.kill(pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
        self.process.wait()

    def stop(self):
        """Like `docker stop`. Returns what was left running."""
        if not self.running():
            raise LabError("SeedSync isn't running")
        kids = children_of(self.process.pid)
        self.process.terminate()
        try:
            self.process.wait(30)
        except subprocess.TimeoutExpired:
            self.kill()
            return "SeedSync did not stop within 30 s and was killed"
        time.sleep(0.5)
        left = [k for k in kids if Path(f"/proc/{k}/stat").exists()
                and Path(f"/proc/{k}/stat").read_text().rsplit(")", 1)[1].split()[0] != "Z"]
        for k in left:
            os.kill(k, signal.SIGKILL)
        return f"left {len(left)} processes running, killed them" if left else "clean"

    def api(self, path, body=None, method=None):
        data = None if body is None else json.dumps(body).encode()
        req = urllib.request.Request(f"http://127.0.0.1:{WEB_PORT}{path}", data=data,
                                     method=method, headers={"Content-Type": "application/json"})
        try:
            with self.opener.open(req, timeout=15) as r:
                raw = r.read()
                if r.headers.get("Content-Type", "").startswith("application/json"):
                    return json.loads(raw)
                return raw.decode(errors="replace")
        except urllib.error.HTTPError as e:
            raise LabError(f"SeedSync answered {e.code}: {e.read().decode(errors='replace')[:500]}") from None
        except OSError as e:
            raise LabError(f"SeedSync's web API didn't answer: {e}") from None

    def need(self):
        if not self.running():
            raise LabError("SeedSync isn't running; start_seedsync first")

    def snapshot(self):
        self.need()
        return self.api("/api/status")

    def file(self, name):
        return next((f for f in self.snapshot()["files"] if f["name"] == name), None)

    def command(self, name, command):
        self.need()
        self.api(f"/api/files/{urllib.parse.quote(name, safe='')}/{command}", {})

    def sums(self, name):
        top = self.downloads / name
        files = [top] if top.is_file() else sorted(p for p in top.rglob("*") if p.is_file())
        out = {}
        for p in files:
            with open(p, "rb") as f:
                out[os.fsencode(p.relative_to(self.downloads)).decode(errors="surrogateescape")] = (
                    hashlib.file_digest(f, "sha256").hexdigest())
        return out


# ---------- disks ----------


def mount_of(path):
    """What disk a folder is on, as the container sees it."""
    path, best = os.path.realpath(path), None
    for line in Path("/proc/self/mountinfo").read_text().splitlines():
        left, right = line.split(" - ", 1)
        point = left.split()[4].encode().decode("unicode_escape")
        if (path == point or path.startswith(point.rstrip("/") + "/")) and (
                best is None or len(point) >= len(best[0])):
            best = (point, left.split()[2], right.split()[0])
    return {"device": best[1], "type": best[2]}


def in_memory(path):
    """How much of a file the system has cached, 0 to 1. None if unknown."""
    r = subprocess.run(["fincore", "--bytes", "--noheadings", "--output", "RES,SIZE", path],
                       check=False, capture_output=True, text=True)
    try:
        cached, size = map(int, r.stdout.split())
        return cached / size
    except (ValueError, ZeroDivisionError):
        return None


def forget(path):
    """Drops a file from memory, so the next read comes from the disk."""
    with open(path, "rb") as f:
        os.fsync(f.fileno())
        os.posix_fadvise(f.fileno(), 0, 0, os.POSIX_FADV_DONTNEED)
    return in_memory(path)


def timed_copy(source, target):
    """Plain read, write or copy in MB/s, until really on disk. None for a
    side means nothing is read or written there."""
    block = os.urandom(4 << 20)
    done, limit = 0, source if isinstance(source, int) else None
    reader = None if limit else open(source, "rb", buffering=0)  # noqa: SIM115
    writer = open(target, "wb", buffering=0) if target else None  # noqa: SIM115
    started = time.monotonic()
    try:
        while limit is None or done < limit:
            data = reader.read(4 << 20) if reader else block
            if not data:
                break
            if writer:
                writer.write(data)
            done += len(data)
        if writer:
            os.fsync(writer.fileno())
        return round(done / MB / (time.monotonic() - started), 1)
    finally:
        for f in (reader, writer):
            if f:
                f.close()


# ---------- everything together ----------


class Lab:
    def __init__(self, base="/lab", env=None):
        self.env = dict(os.environ if env is None else env)
        self.base = claim_folder(base)
        self.home = Path(os.environ["HOME"])
        self.lock = threading.RLock()
        self.proxy = Proxy()
        self.builds = Builds(self.base / "builds")
        self.app = App(self.base, self.builds, self.proxy)
        self.boxes = {}

    def box(self, target):
        if target not in TARGETS:
            raise LabError("target must be 'local' or 'seedbox'")
        if target not in self.boxes:
            box = Seedbox(target, self.env, self.home)
            box.prepare()
            self.boxes[target] = box
        return self.boxes[target]

    def has_seedbox(self):
        return bool(self.env.get("LAB_SEEDBOX_HOST"))

    def redact(self, text):
        hidden = [self.env.get(k) for k in ("LAB_SEEDBOX_HOST", "LAB_SEEDBOX_USER",
                                            "LAB_SEEDBOX_PASSWORD", "LAB_TOKEN", "LAB_PASSWORD")]
        for s in sorted(filter(None, hidden), key=len, reverse=True):
            text = text.replace(s, "[hidden]").replace(json.dumps(s)[1:-1], "[hidden]")
        return text

    def disk_room(self, size):
        free = shutil.disk_usage(self.base).free
        if free - size < 5e9:
            raise LabError(f"the lab's disk has {free / 1e9:.1f} GB free; it keeps 5 GB clear")

    def compare(self, name, box=None):
        """Byte for byte, by SHA-256 made on both sides."""
        box = box or self.app.box
        if box is None:
            raise LabError("start SeedSync first, so it's known which target to compare with")
        want, got = box.sums(name), self.app.sums(name)
        extra = sorted(set(got) - set(want))
        return {
            "same": want == got,
            "files": len(want),
            "different": sorted(k for k in want if k in got and want[k] != got[k])[:20],
            "missing_here": sorted(set(want) - set(got))[:20],
            "only_here": extra[:20],
        }
