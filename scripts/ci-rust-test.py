import argparse
import json
import os
import re
import subprocess
import sys
import time
from concurrent.futures import ThreadPoolExecutor, as_completed
from pathlib import Path

SUMMARY = re.compile(
    r"test result: (\w+)\. (\d+) passed; (\d+) failed; (\d+) ignored; "
    r"\d+ measured; \d+ filtered out"
)


def summarize(output):
    matches = SUMMARY.findall(output)
    if not matches:
        raise ValueError("Missing test result summary")
    passed, failed, ignored = (sum(int(row[i]) for row in matches) for i in (1, 2, 3))
    return passed, failed, ignored, not failed and all(row[0] == "ok" for row in matches)


def expected_targets(packages):
    expected = set()
    for package_id, package in packages.items():
        for target in package["targets"]:
            kind = target["kind"][0]
            key = package_id, target["name"], kind
            if target["test"]:
                expected.add((*key, True))
            if kind in ("lib", "bin", "example"):
                expected.add((*key, False))
    return expected


def run(name, command, env=None, cwd=None):
    start = time.monotonic()
    result = subprocess.run(command, env=env, cwd=cwd, stdout=subprocess.PIPE,
                            stderr=subprocess.STDOUT, text=True)
    return name, result.returncode, time.monotonic() - start, result.stdout


def test_environment(package, binaries, kind):
    cwd = Path(package["manifest_path"]).parent
    env = dict(os.environ, CARGO_MANIFEST_DIR=str(cwd),
               CARGO_PKG_NAME=package["name"], CARGO_PKG_VERSION=package["version"])
    if kind == "test":
        for target in package["targets"]:
            if "bin" in target["kind"]:
                name = target["name"]
                if name not in binaries:
                    return None
                env[f"CARGO_BIN_EXE_{name}"] = binaries[name]
    return env


def compile_tests(packages, env, pool, futures):
    expected = expected_targets(packages)
    seen = set()
    pending = {}
    binaries = {pkg: {} for pkg in packages}
    command = ["cargo", "test", "--workspace", "--locked", "--no-run",
               "--no-fail-fast", "--message-format=json-render-diagnostics"]
    with subprocess.Popen(command, env=env, stdout=subprocess.PIPE, text=True) as cargo:
        for line in cargo.stdout:
            msg = json.loads(line)
            if msg["reason"] != "compiler-artifact" or msg["package_id"] not in packages:
                continue
            package_id = msg["package_id"]
            target = msg["target"]
            kind = target["kind"][0]
            name = target["name"]
            is_test = msg["profile"]["test"]
            key = package_id, name, kind, is_test
            if key not in expected or key in seen:
                continue
            exe = msg["executable"]
            if (is_test or kind == "bin") and not (exe and os.access(exe, os.X_OK)):
                continue
            seen.add(key)
            if is_test:
                pending[key] = exe
            elif kind == "bin":
                binaries[package_id][name] = exe
            for test_key, path in list(pending.items()):
                pkg, suite, test_kind, _ = test_key
                test_env = test_environment(packages[pkg], binaries[pkg], test_kind)
                if test_env is None:
                    continue
                cwd = test_env["CARGO_MANIFEST_DIR"]
                futures.append(pool.submit(run, suite, [path], test_env, cwd))
                del pending[test_key]
    missing = expected - seen
    for pkg, name, kind, is_test in sorted(missing):
        print(f"Missing Cargo target: {packages[pkg]['name']} {kind} {name} test={is_test}",
              file=sys.stderr)
    return not (cargo.returncode or missing or pending) and any(key[3] for key in seen)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--with-fmt", action="store_true")
    parser.add_argument("--with-clippy", action="store_true")
    args = parser.parse_args()
    metadata = json.loads(subprocess.check_output(
        ["cargo", "metadata", "--no-deps", "--format-version", "1", "--locked"]
    ))
    packages = {pkg["id"]: pkg for pkg in metadata["packages"]}
    env = os.environ.copy()
    if args.with_clippy:
        sysroot = subprocess.check_output(["rustc", "--print", "sysroot"], text=True).strip()
        env["CLIPPY_DRIVER"] = str(Path(sysroot) / "bin/clippy-driver")
        env["RUSTC_WORKSPACE_WRAPPER"] = "scripts/ci-clippy-rustc.sh"
    start = time.monotonic()
    futures = []
    passed = failed = ignored = 0
    with ThreadPoolExecutor(max_workers=4) as pool, ThreadPoolExecutor(max_workers=2) as checks:
        if args.with_fmt:
            futures.append(checks.submit(run, "fmt", ["cargo", "fmt", "--all", "--check"]))
            cli_fmt = ["rustfmt", "--edition", "2024", "--check", "src/main.rs"]
            futures.append(checks.submit(run, "fmt-cli", cli_fmt))
        ok = compile_tests(packages, env, pool, futures)
        if args.with_clippy and ok:
            print("  ok Clippy (workspace compilation)")
        built = time.monotonic() - start
        if ok:
            docs = ["cargo", "test", "--workspace", "--locked", "--doc", "--no-fail-fast"]
            futures.append(checks.submit(run, "doctests", docs, env))
        for future in as_completed(futures):
            name, status, elapsed, output = future.result()
            valid = True
            if name not in ("fmt", "fmt-cli"):
                try:
                    p, f, i, valid = summarize(output)
                    passed += p
                    failed += f
                    ignored += i
                except ValueError as error:
                    valid = False
                    output += f"\n{error}"
            if status or not valid:
                print(f"FAILED: {name} (exit {status})\n{output}", file=sys.stderr)
                ok = False
            else:
                print(f"  ok {name} ({elapsed:.2f}s)")
    print(f"Summary: compile={built:.2f}s total={time.monotonic() - start:.2f}s "
          f"{passed} passed, {failed} failed, {ignored} ignored")
    return 0 if ok else 1


def test():
    import runpy
    import unittest

    tests = runpy.run_path(str(Path(__file__).with_suffix(".test.py")))
    return unittest.defaultTestLoader.loadTestsFromTestCase(tests["Tests"])


if __name__ == "__main__":
    sys.exit(main())
