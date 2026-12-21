import importlib
import json
import os
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

cache = importlib.import_module("ci-ws-cache")


class Tests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.addCleanup(os.chdir, Path.cwd())
        os.chdir(tmp.name)
        env = patch.dict(os.environ, RUNNER_TEMP=tmp.name, GITHUB_ENV="env", GITHUB_OUTPUT="output",
                         CARGO_TARGET_DIR="build", WS_CACHE_DIR="cache", ENV_LOCK_HASH="lock")
        env.start()
        self.addCleanup(env.stop)
        self.files = ["Cargo.toml", "Cargo.lock", "src/lib.rs", "src/main.rs", "src/other.rs",
                      cache.ASSETS, "crates/console-assets/embedded.rs", "console/dist/index.html",
                      "tests/a.rs", "tests/b.rs"]
        for name in self.files:
            path = Path(name)
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(name)
            os.utime(path, (100, 100))

    def pack(self, profile="debug", target=""):
        path = Path("build") / target / profile / "deps/libself_host-123.rlib"
        path.parent.mkdir(parents=True)
        path.write_bytes(b"artifact")
        os.utime(path, (200, 200))
        cache.pack(profile, target)
        staged = Path("cache/files") / path.relative_to("build")
        self.assertTrue(path.samefile(staged))
        path.unlink()
        for name in self.files:
            Path(name).touch()
        return path

    def test_key_tracks_content_separately_from_settings(self):
        cache.key("debug", "")
        self.assertIn("WS_CACHE_DIR=", Path("env").read_text())
        lock, content = cache.keys("debug", "")
        self.assertIn(f"env_lock_hash={lock}", Path("output").read_text())
        Path("src/lib.rs").touch()
        self.assertEqual(cache.keys("debug", ""), (lock, content))
        Path("src/main.rs").write_text("changed")
        new_lock, new_content = cache.keys("debug", "")
        self.assertEqual(new_lock, lock)
        self.assertNotEqual(new_content, content)
        self.assertNotEqual(cache.keys("release", "x86_64-apple-darwin")[0], lock)
        Path("Cargo.lock").write_text("changed")
        self.assertNotEqual(cache.keys("debug", "")[0], lock)

    def test_console_content_only_changes_the_release_key(self):
        debug = cache.keys("debug", "")
        release = cache.keys("release", "")
        Path("console/dist/index.html").write_text("changed")
        self.assertEqual(cache.keys("debug", ""), debug)
        self.assertNotEqual(cache.keys("release", "")[1], release[1])

    def test_noop_restores_hardlinks_and_source_times(self):
        path = self.pack()
        cache.reconcile("debug", "")
        self.assertTrue(path.samefile(Path("cache/files") / path.relative_to("build")))
        for name in self.files:
            if name == "console/dist/index.html":
                self.assertGreater(Path(name).stat().st_mtime, 200)
                continue
            self.assertEqual(Path(name).stat().st_mtime, 100)

    def test_console_edit_only_invalidates_the_release_binary(self):
        target = "x86_64-apple-darwin"
        path = self.pack("release", target)
        Path("console/dist/index.html").write_text("changed")
        cache.reconcile("release", target)
        self.assertTrue(path.is_file())
        self.assertGreater(Path("src/main.rs").stat().st_mtime, 200)
        for name in ("src/lib.rs", cache.ASSETS):
            self.assertEqual(Path(name).stat().st_mtime, 100)

    def test_single_integration_test_edit(self):
        self.pack()
        Path("tests/a.rs").write_text("changed")
        cache.reconcile("debug", "")
        self.assertGreater(Path("tests/a.rs").stat().st_mtime, 200)
        for name in ("tests/b.rs", "src/lib.rs", cache.ASSETS):
            self.assertEqual(Path(name).stat().st_mtime, 100)

    def test_deletion_dirties_the_owner(self):
        self.pack()
        Path("src/other.rs").unlink()
        cache.reconcile("debug", "")
        self.assertGreater(Path("src/lib.rs").stat().st_mtime, 200)
        self.assertEqual(Path(cache.ASSETS).stat().st_mtime, 100)

    def test_manifest_mismatch_leaves_checkout_untouched(self):
        path = self.pack()
        manifest = Path("cache/manifest.json")
        original = json.loads(manifest.read_text())
        self.assertEqual(original["version"], 2)
        before = Path("src/lib.rs").stat().st_mtime_ns
        for key, value in (("version", 1), ("profile", "release"), ("target", "other"),
                           ("env_lock_hash", "other")):
            manifest.write_text(json.dumps({**original, key: value}))
            cache.reconcile("debug", "")
            self.assertFalse(path.exists())
            self.assertEqual(Path("src/lib.rs").stat().st_mtime_ns, before)


if __name__ == "__main__":
    unittest.main()
