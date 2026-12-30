"""The lab's safety rules and sign-in, without Docker:
    pip install -r tests/lab/requirements.txt && python -m unittest discover tests/lab
"""

import asyncio
import gzip
import hashlib
import io
import json
import os
import platform
import subprocess
import tarfile
import tempfile
import time
import unittest
from pathlib import Path
from unittest import mock

import lab
import server
from lab import LabError
from mcp.server.auth.provider import RegistrationError
from mcp.shared.auth import OAuthClientInformationFull


class Names(unittest.TestCase):
    def test_only_single_names(self):
        for bad in ("", ".", "..", "../x", "a/b", "/etc", ".hidden", "a\nb", "a\0b", "a\\b", "x" * 201, None, 5):
            with self.assertRaises(LabError, msg=repr(bad)):
                lab.check_name(bad)
        for good in ("a", "it's $HOME", "-rf", "ünï [1].bin"):
            self.assertEqual(lab.check_name(good), good)

    def test_builds_only_by_known_names(self):
        for bad in ("", "https://x", "../edge", "main", "1.1.0/../x", "edge\n", "sha-xyz"):
            with self.assertRaises(LabError, msg=repr(bad)):
                lab.Builds.install(mock.Mock(), bad)

    def test_settings_keep_the_seedbox_and_folders_fixed(self):
        for section, key in (("Lftp", "remote_address"), ("Lftp", "remote_path"), ("Lftp", "local_path"),
                             ("Lftp", "remote_password"), ("Lftp", "remote_username"), ("Lftp", "remote_port"),
                             ("Controller", "extract_path"), ("Web", "port"), ("Nope", "x")):
            with self.assertRaises(LabError, msg=key):
                lab.check_settings({section: {key: "1"}})
        for v in (0, 65, "0"):
            with self.assertRaises(LabError):
                lab.check_settings({"Lftp": {"num_max_total_connections": v}})
        self.assertEqual(lab.check_settings({"AutoQueue": {"enabled": True}}), {"AutoQueue": {"enabled": "true"}})


class Folders(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.dir = Path(tmp.name)

    def test_a_folder_with_someone_elses_files_is_refused(self):
        (self.dir / "holiday.mkv").write_text("precious")
        with self.assertRaises(LabError):
            lab.claim_folder(self.dir)
        self.assertEqual(sorted(os.listdir(self.dir)), ["holiday.mkv"])

    def test_an_empty_or_marked_folder_is_taken(self):
        lab.claim_folder(self.dir)
        (self.dir / "x").write_text("x")
        lab.claim_folder(self.dir)

    def test_the_second_disks_mount_point_is_fine_but_files_in_it_are_not(self):
        (self.dir / "seedbox").mkdir()
        (self.dir / "seedbox/movie.mkv").write_text("precious")
        with self.assertRaises(LabError):
            lab.claim_folder(self.dir)
        (self.dir / "seedbox/movie.mkv").unlink()
        lab.claim_folder(self.dir)

    def test_empty_does_not_follow_links(self):
        outside, inside = self.dir / "outside", self.dir / "inside"
        outside.mkdir(), inside.mkdir()
        (outside / "keep").write_text("x")
        (inside / "link").symlink_to(outside)
        lab.empty(inside)
        self.assertTrue((outside / "keep").exists())
        self.assertEqual(list(inside.iterdir()), [])


class LocalShell(lab.Seedbox):
    """Runs the seedbox scripts here instead of over SSH."""

    def ssh(self, script, *args, stdin=None, timeout=600):
        r = subprocess.run(["sh", "-c", script, "lab", *map(str, args)], capture_output=True,
                           stdin=stdin or subprocess.DEVNULL, env={"PATH": os.environ["PATH"], "HOME": self.home_dir})
        if r.returncode:
            raise LabError(r.stderr.decode())
        return r.stdout.decode()


class SeedboxFolder(unittest.TestCase):
    ENV = {"LAB_SEEDBOX_HOST": "box.example", "LAB_SEEDBOX_USER": "u", "LAB_SEEDBOX_PASSWORD": "pw"}

    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.dir = Path(tmp.name)
        (self.dir / "real.mkv").write_text("precious")

    def box(self, folder="seedsync-lab"):
        b = LocalShell("seedbox", {**self.ENV, "LAB_SEEDBOX_DIR": folder}, self.dir)
        b.home_dir = str(self.dir)
        return b

    def test_folder_name_is_checked(self):
        for bad in ("downloads", "/home/u/files", "seedsync-lab/../files", "../seedsync-lab", "/", "seedsync-lab/x"):
            with self.assertRaises(LabError, msg=bad):
                self.box(bad)

    def test_existing_files_are_refused_and_left_alone(self):
        (self.dir / "seedsync-lab").mkdir()
        (self.dir / "seedsync-lab/mine.txt").write_text("x")
        with self.assertRaises(LabError):
            self.box().prepare()
        self.assertEqual(os.listdir(self.dir / "seedsync-lab"), ["mine.txt"])

    def test_a_link_is_refused(self):
        (self.dir / "seedsync-lab").symlink_to(self.dir)
        with self.assertRaises(LabError):
            self.box().prepare()

    def test_nothing_happens_once_the_marker_is_gone(self):
        b = self.box()
        b.make("a", 0.1)
        (self.dir / "seedsync-lab" / lab.MARKER).unlink()
        for f in (b.wipe, b.remove_all, lambda: b.delete("a")):
            with self.assertRaises(LabError):
                f()
        self.assertTrue((self.dir / "seedsync-lab/data/a").exists())

    def test_the_whole_life_of_the_folder(self):
        b = self.box()
        b.make("one $(touch pwned) 'x'.bin", 0.1)
        b.make("-rf", 0.2, 4)
        self.assertEqual(len(b.files()), 5)
        self.assertEqual(len(b.sums("-rf")), 4)
        before = b.sums("one $(touch pwned) 'x'.bin")
        b.overwrite("one $(touch pwned) 'x'.bin")
        self.assertNotEqual(before, b.sums("one $(touch pwned) 'x'.bin"))
        self.assertEqual(b.files()["one $(touch pwned) 'x'.bin"], 100_000)
        b.delete("-rf")
        b.wipe()
        self.assertEqual(b.files(), {})
        b.remove_all()
        self.assertEqual(os.listdir(self.dir), ["real.mkv"])

    def test_size_limit(self):
        b = self.box()
        b.max_gb = 0.001
        with self.assertRaises(LabError):
            b.make("big", 5)


class Images(unittest.TestCase):
    """The registry download, against a made-up registry."""

    def registry(self, tamper=False):
        def layer(path, data):
            out = io.BytesIO()
            with tarfile.open(fileobj=out, mode="w") as t:
                i = tarfile.TarInfo(path)
                i.size = len(data)
                t.addfile(i, io.BytesIO(data))
            return gzip.compress(out.getvalue())

        sha = lambda b: "sha256:" + hashlib.sha256(b).hexdigest()
        layers = [layer("etc/x", b"x"), layer("usr/local/bin/seedsync", b"#!/bin/sh\necho SeedSync 9\n"),
                  layer("usr/local/bin/entrypoint.sh", b"y")]
        manifest = json.dumps({"layers": [{"digest": sha(x), "size": len(x),
                                           "mediaType": "application/vnd.oci.image.layer.v1.tar+gzip"}
                                          for x in layers]}).encode()
        arch = {"x86_64": "amd64", "aarch64": "arm64"}[platform.machine()]
        index = json.dumps({"manifests": [{"digest": sha(manifest), "platform": {"architecture": arch}}]}).encode()
        blobs = {sha(x): x for x in layers}

        def fetch(url, headers=None, limit=0):
            if "/token" in url:
                return b'{"token": "t"}'
            tail = url.rsplit("/", 1)[-1]
            if tail == "edge":
                return index
            data = manifest if tail == sha(manifest) else blobs[tail]
            return data + b"!" if tamper and "/blobs/" in url else data

        return fetch

    def test_finds_the_binary(self):
        with tempfile.TemporaryDirectory() as d:
            b = lab.Builds(Path(d) / "builds")
            b.fetch = self.registry()
            self.assertEqual(b.install("edge")["version"], "SeedSync 9")

    def test_refuses_a_changed_layer(self):
        with tempfile.TemporaryDirectory() as d:
            b = lab.Builds(Path(d) / "builds")
            b.fetch = self.registry(tamper=True)
            with self.assertRaisesRegex(LabError, "checksum"):
                b.install("edge")


class SignIn(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.file = Path(tmp.name) / "auth.json"
        self.auth = server.Auth("t" * 32, "https://lab.example", self.file)

    def client(self, uri):
        return OAuthClientInformationFull(client_id="c1", redirect_uris=[uri])

    def test_only_claude_and_this_computer_may_register(self):
        for bad in ("https://evil.example/cb", "http://evil.example/cb", "https://claude.ai.evil.example/api/mcp/auth_callback",
                    "https://claude.ai/other", "http://localhost.evil.example/cb"):
            with self.assertRaises(RegistrationError, msg=bad):
                asyncio.run(self.auth.register_client(self.client(bad)))
        asyncio.run(self.auth.register_client(self.client("https://claude.ai/api/mcp/auth_callback")))
        asyncio.run(self.auth.register_client(self.client("http://localhost:3118/callback")))

    def test_tokens(self):
        run = asyncio.run
        self.assertIsNone(run(self.auth.load_access_token("nope")))
        self.assertIsNotNone(run(self.auth.load_access_token("t" * 32)))
        t = self.auth._issue("c1")
        self.assertIsNotNone(run(self.auth.load_access_token(t.access_token)))
        self.assertNotIn(t.access_token, self.file.read_text())
        # Kept over a restart, gone when LAB_TOKEN changes.
        again = server.Auth("t" * 32, "https://lab.example", self.file)
        self.assertIsNotNone(run(again.load_access_token(t.access_token)))
        changed = server.Auth("u" * 32, "https://lab.example", self.file)
        self.assertIsNone(run(changed.load_access_token(t.access_token)))

    def test_five_wrong_tries_lock(self):
        self.auth.wrong = [time.time()] * 5
        self.assertTrue(self.auth.locked())
        self.auth.wrong = [time.time() - 1000] * 5
        self.assertFalse(self.auth.locked())


class OneAtATime(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.desk = server.Desk(mock.Mock(base=Path(tmp.name)), 14)

    def test_second_agent_waits(self):
        self.desk.claim("claude")
        self.desk.claim("claude")
        with self.assertRaisesRegex(LabError, "in use by 'claude'"):
            self.desk.claim("codex")
        self.desk.until = 0
        self.desk.claim("codex")

    def test_time_runs_out(self):
        self.desk.ends = time.time() - 1
        with self.assertRaisesRegex(LabError, "time is up"):
            self.desk.claim("claude")


if __name__ == "__main__":
    unittest.main()
