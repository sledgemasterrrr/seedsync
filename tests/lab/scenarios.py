"""Ready-made tests. Each one makes its own files on the seedbox, does
something nasty to SeedSync, and checks every byte afterwards."""

import subprocess
import tempfile
import time
from pathlib import Path

from lab import MB, LabError

SCENARIOS = {}


def scenario(f):
    SCENARIOS[f.__name__] = f
    return f


class Failed(Exception):
    pass


class Cancelled(Exception):
    pass


class Run:
    """What a scenario works with. Steps are kept for the report."""

    def __init__(self, lab, box, build, engine, size_mb, note, cancelled):
        self.cancelled = cancelled
        self.lab, self.box, self.build, self.engine = lab, box, build, engine
        self.size, self.note = size_mb, note
        self.app, self.proxy = lab.app, lab.proxy

    def check(self, condition, text):
        if not condition:
            raise Failed(text)
        self.note("ok: " + text)

    def wait(self, what, probe, timeout=120):
        end = time.monotonic() + timeout
        while time.monotonic() < end:
            if self.cancelled():
                raise Cancelled
            if value := probe():
                return value
            time.sleep(0.25)
        raise Failed(f"waited {timeout} s for: {what}")

    def start(self, small_disk=False, **lftp):
        self.app.start(self.box, self.build, small_disk=small_disk, fresh=True,
                       settings={"Lftp": {"transfer_engine": self.engine, **lftp}})

    def make(self, name, size_mb=None, files=1):
        self.box.make(name, size_mb or self.size, files)
        self.note(f"made {name} ({size_mb or self.size} MB, {files} file{'s' * (files > 1)})")

    def queue(self, *names):
        self.sent_before = self.proxy.sent
        for name in names:
            self.wait(f"SeedSync to see {name}", lambda n=name: self.app.file(n))
            self.app.command(name, "queue")

    def until_sent(self, name, mb, timeout=300):
        """Waits until the seedbox has sent this much since queue(). Size and
        disk use of the local file say nothing: lftp reserves all of it at
        once. Also returns if the file is finished (then finish() checks it)."""
        self.wait(f"the seedbox to send {mb:.0f} MB for {name}", lambda:
                  self.proxy.sent - self.sent_before >= mb * MB
                  or (self.app.running() and (self.app.file(name) or {}).get("state") == "downloaded"), timeout)

    def sent(self):
        return f"{(self.proxy.sent - self.sent_before) / MB:.0f} MB sent so far"

    def slow(self, seconds=20):
        """A speed that makes the test file take about this long."""
        self.proxy.rate = self.size * MB / seconds

    def finish(self, *names, timeout=900):
        self.proxy.calm()
        for name in names:
            self.wait(f"{name} to be downloaded",
                      lambda n=name: (self.app.file(n) or {}).get("state") in ("downloaded", "extracted"), timeout)
            result = self.lab.compare(name)
            if not result["same"]:
                raise Failed(f"{name} is shown as downloaded but differs from the seedbox: {result}")
            self.note(f"ok: {name} matches the seedbox byte for byte")


@scenario
def basic(r):
    """A big file, a folder, an empty file and awkward names, all at once."""
    names = ["plain.bin", "a folder", "empty.bin", "it's $HOME & [50%] #1 ünï.bin", "-dash start.bin"]
    r.make(names[0])
    r.make(names[1], r.size, 9)
    r.box.run(': > "./$1"', names[2])
    r.make(names[3], 5)
    r.make(names[4], 5)
    r.start()
    r.queue(*names)
    r.finish(*names)


@scenario
def cut_connections(r):
    """Every connection is dropped five times during one download."""
    r.make("cut.bin")
    r.start()
    r.slow(20)
    r.queue("cut.bin")
    for i in range(1, 6):
        r.until_sent("cut.bin", r.size * i / 8)
        r.check(r.proxy.cut() > 0, f"cut {i} hit open connections")
    r.finish("cut.bin")


@scenario
def seedbox_reboot(r):
    """The seedbox drops everything and refuses connections for 45 seconds."""
    r.make("reboot.bin")
    r.start()
    r.slow(20)
    r.queue("reboot.bin")
    r.until_sent("reboot.bin", r.size / 4)
    r.proxy.refuse_until = time.monotonic() + 45
    r.proxy.cut()
    r.note("seedbox away for 45 s")
    time.sleep(46)
    r.finish("reboot.bin")


@scenario
def frozen_link(r):
    """Connections stay open but nothing gets through for 40 seconds."""
    r.make("frozen.bin")
    r.start()
    r.slow(20)
    r.queue("frozen.bin")
    r.until_sent("frozen.bin", r.size / 4)
    r.proxy.freeze_until = time.monotonic() + 40
    r.note("link frozen for 40 s")
    time.sleep(41)
    r.finish("frozen.bin")


@scenario
def early_stop(r):
    """Killed in the first seconds of a download, before lftp has noted what
    it has. Version 1.0.0 left gaps full of zeros this way."""
    r.make("early.bin")
    r.start()
    r.slow(40)
    r.queue("early.bin")
    for i in range(1, 4):
        r.until_sent("early.bin", r.size * i / 20)
        r.app.kill()
        r.note(f"killed early, try {i}, {r.sent()}")
        r.app.restart()
    r.finish("early.bin")


@scenario
def hard_kill(r):
    """Three power cuts spread over one download, one after lftp saved its
    progress."""
    r.make("kill.bin")
    r.make("kill folder", files=6)
    r.start()
    r.slow(60)
    r.queue("kill.bin", "kill folder")
    for wait in (3, 14, 6):
        time.sleep(wait)
        r.app.kill()
        r.note(f"killed, {r.sent()}")
        r.app.restart()
        # The file being downloaded and the one waiting must both come back.
        r.wait("both to be queued again", lambda: {q["name"] for q in r.app.snapshot()["queue"]}
               >= {"kill.bin", "kill folder"}, 60)
    r.finish("kill.bin", "kill folder")


@scenario
def stop_and_resume(r):
    """Stopped and queued again three times from the web page."""
    r.make("resume.bin")
    r.start()
    r.slow(30)
    r.queue("resume.bin")
    for i in range(1, 4):
        r.until_sent("resume.bin", r.size * i / 5)
        r.app.command("resume.bin", "stop")
        r.wait("the download to stop", lambda: not r.app.snapshot()["queue"], 30)
        r.note(f"stopped, {r.sent()}")
        r.app.command("resume.bin", "queue")
    r.finish("resume.bin")


@scenario
def switch_engine(r):
    """Stopped halfway, then finished by the other download engine."""
    r.make("switch.bin")
    r.start()
    r.slow(30)
    r.queue("switch.bin")
    r.until_sent("switch.bin", r.size / 3)
    r.app.command("switch.bin", "stop")
    r.wait("the download to stop", lambda: not r.app.snapshot()["queue"], 30)
    other = "native" if r.engine == "lftp" else "lftp"
    r.app.api("/api/settings", {"Lftp": {"transfer_engine": other}}, "PUT")
    r.note(f"switched from {r.engine} to {other}")
    r.app.command("switch.bin", "queue")
    r.finish("switch.bin")


@scenario
def changed_on_seedbox(r):
    """The file gets new content of the same size halfway. The copy must end
    up as the new file, or SeedSync must say there is a problem. A mixed copy
    shown as finished is the failure."""
    r.make("changed.bin")
    r.start()
    r.slow(30)
    r.queue("changed.bin")
    r.until_sent("changed.bin", r.size / 2)
    r.box.overwrite("changed.bin")
    r.note("replaced the content on the seedbox")
    r.proxy.calm()

    def settled():
        snap = r.app.snapshot()
        f = r.app.file("changed.bin")
        return snap if snap["problems"] or (f and f["state"] == "downloaded") else None

    snap = r.wait("the download to finish or a problem to show", settled, 600)
    if snap["problems"]:
        r.note("ok: SeedSync shows a problem instead of a finished file")
        return
    # Give a later scan the chance to notice and fetch it again.
    time.sleep(10)
    r.finish("changed.bin")


@scenario
def full_disk(r):
    """The disk fills up. SeedSync must say so, and carry on after room is
    made. Uses the 64 MB test disk, never the real one."""
    r.make("too big.bin", 90)
    r.make("fits.bin", 20)
    r.start(small_disk=True)
    r.queue("too big.bin")
    r.wait("a problem about the full disk", lambda: r.app.snapshot()["problems"], 180)
    text = str(r.app.snapshot()["problems"])
    r.check("space" in text.lower() or "full" in text.lower(), "the problem names the full disk")
    r.check((r.app.file("too big.bin") or {}).get("state") != "downloaded", "it is not shown as downloaded")
    if r.app.snapshot()["queue"]:
        r.app.command("too big.bin", "stop")
        r.wait("it to stop", lambda: not r.app.snapshot()["queue"], 30)
    if (r.app.downloads / "too big.bin").exists():
        r.app.command("too big.bin", "delete-local")
        r.wait("its local copy to go", lambda: not (r.app.downloads / "too big.bin").exists(), 60)
    # Now the disk fills up while a file that did fit is on its way.
    r.proxy.rate = 2 * MB
    r.queue("fits.bin")
    r.until_sent("fits.bin", 5)
    ballast = r.app.downloads / ".ballast"
    try:
        with open(ballast, "wb", buffering=0) as f:
            while f.write(bytes(65536)) == 65536:
                pass
    except OSError:
        pass
    r.note(f"another program filled the disk, {r.sent()}")
    r.proxy.calm()
    time.sleep(15)
    done = (r.app.file("fits.bin") or {}).get("state") == "downloaded"
    r.check(done or r.app.snapshot()["problems"] or r.app.snapshot()["queue"],
            "it either still finished or is known to be unfinished")
    ballast.unlink()
    r.note("room again")
    r.finish("fits.bin")


@scenario
def extract(r):
    """A 7z archive is downloaded and extracted."""
    with tempfile.TemporaryDirectory(dir=r.lab.base) as d:
        inside = Path(d) / "inside.bin"
        subprocess.run(["head", "-c", str(20 * MB), "/dev/urandom"], stdout=open(inside, "wb"), check=True)
        subprocess.run(["7z", "a", "-bd", "-y", f"{d}/pack.7z", inside], check=True, capture_output=True)
        want = inside.read_bytes()
        r.box.upload("pack.7z", f"{d}/pack.7z")
    r.start()
    r.queue("pack.7z")
    r.finish("pack.7z")
    r.app.command("pack.7z", "extract")
    r.wait("the archive to be extracted", lambda: r.app.file("pack.7z")["state"] == "extracted", 120)
    found = [p for p in r.app.downloads.rglob("inside.bin") if p.read_bytes() == want]
    r.check(found, "the extracted file is right")


def run(lab, name, target, build, engine, size_mb, note, cancelled=lambda: False):
    """Runs one scenario and returns its verdict. Always cleans up."""
    if name not in SCENARIOS:
        raise LabError("no such scenario; there are: " + ", ".join(SCENARIOS))
    if engine not in ("lftp", "native"):
        raise LabError("engine must be lftp or native")
    if not 20 <= size_mb <= 2000:
        raise LabError("size_mb must be 20 to 2000")
    if lab.app.running():
        raise LabError("SeedSync is running; stop_seedsync first, scenarios start their own")
    box = lab.box(target)
    lab.disk_room(size_mb * 3 * MB)
    lab.proxy.calm()
    box.wipe()
    r = Run(lab, box, build, engine, size_mb, note, cancelled)
    started = time.monotonic()
    result = {"scenario": name, "target": target, "build": build, "engine": engine}
    try:
        SCENARIOS[name](r)
        result["passed"] = True
    except Failed as e:
        result.update(passed=False, why=str(e))
    except Cancelled:
        result.update(passed=None, why="cancelled")
    except LabError as e:
        # Not a verdict on SeedSync: the lab itself could not do its part.
        result.update(passed=None, why=f"the lab could not finish the test: {e}")
    finally:
        if result.get("passed") is not True and lab.app.running():
            try:
                snap = lab.app.snapshot()
                result["state"] = {k: snap[k] for k in ("remote", "problems", "queue")}
            except LabError:
                pass
        if result.get("passed") is not True and lab.app.log.is_file():
            result["log"] = lab.app.log.read_text(errors="replace").splitlines()[-40:]
        lab.proxy.calm()
        if lab.app.running():
            how = lab.app.stop()
            if how != "clean" and result.get("passed"):
                result.update(passed=False, why=f"shutting down: {how}")
        box.wipe()
    result["seconds"] = round(time.monotonic() - started)
    return result
