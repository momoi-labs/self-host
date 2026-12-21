import importlib
import unittest

ci = importlib.import_module("scripts.ci-rust-test" if __name__ != "__main__" else "ci-rust-test")


class Tests(unittest.TestCase):
    def test_collects_all_doctest_summaries(self):
        result = "test result: ok. 3 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out\n"
        self.assertEqual(ci.summarize(result * 2), (6, 0, 2, True))
        failed = "test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out"
        self.assertEqual(ci.summarize(result + failed), (3, 1, 1, False))

    def test_rejects_missing_summary(self):
        with self.assertRaises(ValueError):
            ci.summarize("running 10 tests")

    def test_verifies_normal_and_test_targets_separately(self):
        packages = {"root": {"targets": [
            {"kind": ["lib"], "name": "self_host", "test": True},
            {"kind": ["bin"], "name": "self-host", "test": True},
            {"kind": ["test"], "name": "cli_tls", "test": True},
            {"kind": ["example"], "name": "native_reboot", "test": False},
        ]}}
        self.assertEqual(ci.expected_targets(packages), {
            ("root", "self_host", "lib", False),
            ("root", "self_host", "lib", True),
            ("root", "self-host", "bin", False),
            ("root", "self-host", "bin", True),
            ("root", "cli_tls", "test", True),
            ("root", "native_reboot", "example", False),
        })

    def test_only_integration_tests_wait_for_the_binary(self):
        package = {"name": "self-host", "version": "1.0.0", "manifest_path": "Cargo.toml",
                   "targets": [{"kind": ["bin"], "name": "self-host"}]}
        self.assertIsNotNone(ci.test_environment(package, {}, "lib"))
        self.assertIsNone(ci.test_environment(package, {}, "test"))
        env = ci.test_environment(package, {"self-host": "target/debug/self-host"}, "test")
        self.assertEqual(env["CARGO_BIN_EXE_self-host"], "target/debug/self-host")


if __name__ == "__main__":
    unittest.main()
