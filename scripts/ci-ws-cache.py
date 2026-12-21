import argparse
import hashlib
import json
import os
import shutil
import subprocess
import time
from pathlib import Path

MANIFESTS = ("Cargo.toml", "Cargo.lock", ".cargo/config.toml", "crates/console-assets/Cargo.toml")
ASSETS = "crates/console-assets/src/lib.rs"
BINARY = "crates/console-assets/bin.rs"


def sha256(path):
    digest = hashlib.sha256()
    with path.open("rb") as source:
        for chunk in iter(lambda: source.read(65536), b""):
            digest.update(chunk)
    return digest.hexdigest()


def inputs(profile):
    paths = [Path(name) for name in (*MANIFESTS, "assets/source-build-guard.c")]
    roots = ["src", "crates/console-assets", "console/dist"]
    if profile == "debug":
        roots.extend(["tests", "examples"])
    for root in roots:
        paths.extend(Path(root).rglob("*"))
    return {str(p): sha256(p) for p in sorted(set(paths)) if p.is_file() and not p.is_symlink()}


def keys(profile, target):
    names = [*MANIFESTS, "scripts/ci-ws-cache.py"]
    if profile == "debug":
        names.extend(["scripts/ci-rust-test.py", "scripts/ci-clippy-rustc.sh", "clippy.toml", ".clippy.toml"])
    settings = ("CARGO_PROFILE_", "CARGO_TARGET_", "CARGO_ENCODED_RUSTFLAGS", "CARGO_INCREMENTAL",
                "RUSTFLAGS", "RUSTC_", "CC", "CXX", "CFLAGS", "CMAKE", "MACOSX_DEPLOYMENT_TARGET")
    env = {k: v for k, v in os.environ.items() if k.startswith(settings)}
    config = [profile, target, str(Path.cwd()), subprocess.check_output(["rustc", "-vV"], text=True), env,
              {name: sha256(Path(name)) for name in names if Path(name).is_file()}]
    lock = hashlib.sha256(json.dumps(config, sort_keys=True).encode()).hexdigest()[:16]
    content = hashlib.sha256(json.dumps(inputs(profile), sort_keys=True).encode()).hexdigest()[:16]
    return lock, content


def key(profile, target):
    lock, content = keys(profile, target)
    temp = os.environ.get("RUNNER_TEMP") or os.environ["TMPDIR"]
    cache = Path(temp) / f"self-host-ws-{profile}-{target or 'host'}"
    if "GITHUB_ENV" in os.environ:
        with open(os.environ["GITHUB_ENV"], "a") as output:
            print(f"WS_CACHE_DIR={cache}", file=output)
    if "GITHUB_OUTPUT" in os.environ:
        with open(os.environ["GITHUB_OUTPUT"], "a") as output:
            print(f"env_lock_hash={lock}\nws_input_hash={content}", file=output)
    print(f"env_lock_hash={lock} ws_input_hash={content} ws_cache_dir={cache}")


def stage(src, dst):
    dst.parent.mkdir(parents=True, exist_ok=True)
    dst.unlink(missing_ok=True)
    try:
        os.link(src, dst)
    except OSError:
        shutil.copy2(src, dst)


def artifacts(root, profile):
    names = {"self_host", "self_host_console_assets"}
    if profile == "debug":
        names.update(p.stem.replace("-", "_") for p in Path("tests").glob("*.rs"))
        yield from (root / "examples").glob("*")
    for folder in (root / ".fingerprint").glob("self-host-*"):
        yield from folder.glob("*")
    for path in (root / "deps").glob("*"):
        name = path.name.split("-", 1)[0]
        if name in names or name.removeprefix("lib") in names:
            yield path


def pack(profile, target):
    cache = Path(os.environ["WS_CACHE_DIR"])
    directory = Path(os.environ.get("CARGO_TARGET_DIR", "target"))
    files = cache / "files"
    if files.exists():
        shutil.rmtree(files)
    entries = []
    size = 0
    for path in artifacts(directory / target / profile, profile):
        if path.is_file() and not path.is_symlink():
            rel = path.relative_to(directory)
            stage(path, files / rel)
            entries.append(str(rel))
            size += path.stat().st_size
    if not entries:
        raise SystemExit("No workspace artifacts to pack")
    manifest = {
        "version": 2,
        "profile": profile,
        "target": target,
        "env_lock_hash": os.environ["ENV_LOCK_HASH"],
        "entries": sorted(entries),
        "files": {name: {"sha256": digest, "mtime_ns": Path(name).stat().st_mtime_ns}
                  for name, digest in inputs(profile).items()},
    }
    (cache / "manifest.json").write_text(json.dumps(manifest))
    print(f"Packed {len(entries)} workspace files ({size / 1024**2:.1f} MiB)")


def markers(name, profile):
    if name.startswith("console/dist/"):
        return [BINARY] if profile == "release" else []
    if name in (BINARY, "crates/console-assets/embedded.rs"):
        return [BINARY]
    if name.startswith("crates/console-assets/"):
        return [ASSETS]
    if name.startswith(("tests/", "examples/")):
        path = Path(name)
        if len(path.parts) == 2:
            return [name]
        return [str(p) for p in Path(path.parts[0]).glob("*.rs")]
    if name in ("src/main.rs", "src/cli.rs") or name.startswith("src/cli/"):
        return [BINARY]
    return ["src/lib.rs"]


def reconcile(profile, target):
    cache = Path(os.environ["WS_CACHE_DIR"])
    manifest_path = cache / "manifest.json"
    if not manifest_path.is_file():
        print("No workspace cache to restore")
        return
    manifest = json.loads(manifest_path.read_text())
    identity = dict(version=2, profile=profile, target=target, env_lock_hash=os.environ["ENV_LOCK_HASH"])
    if any(manifest.get(k) != v for k, v in identity.items()):
        print("Workspace cache manifest mismatch, skipping restore")
        return
    directory = Path(os.environ.get("CARGO_TARGET_DIR", "target"))
    files = cache / "files"
    entries = [Path(rel) for rel in manifest["entries"]]
    root = Path(target) / profile
    if not entries or any(
        ".." in rel.parts or root not in rel.parents or (files / rel).is_symlink()
        or not (files / rel).is_file() for rel in entries
    ):
        print("Invalid workspace cache, skipping restore")
        return
    now = time.time_ns()
    newest = max((files / rel).stat().st_mtime_ns for rel in entries)
    shift = max(0, newest - now + 500_000_000)
    for rel in entries:
        dst = directory / rel
        stage(files / rel, dst)
        if shift:
            stamp = max(0, dst.stat().st_mtime_ns - shift)
            os.utime(dst, ns=(stamp, stamp))

    old = manifest["files"]
    current = inputs(profile)
    deleted = old.keys() - current.keys()
    changed = {name for name, digest in current.items() if old.get(name, {}).get("sha256") != digest}
    dirty = changed | {marker for name in changed | deleted for marker in markers(name, profile)}
    for name in current:
        stamp = now if name in dirty else max(0, old[name]["mtime_ns"] - shift)
        os.utime(name, ns=(stamp, stamp))
    print(f"Reconciled workspace: reused={len(current) - len(changed)} "
          f"dirty={len(changed)} deleted={len(deleted)}")


def main():
    actions = {"key": key, "pack": pack, "reconcile": reconcile}
    parser = argparse.ArgumentParser()
    parser.add_argument("action", choices=actions)
    parser.add_argument("--profile", choices=["debug", "release"], default="debug")
    parser.add_argument("--target", default="")
    args = parser.parse_args()
    actions[args.action](args.profile, args.target)


def test():
    import runpy
    import unittest

    tests = runpy.run_path(str(Path(__file__).with_suffix(".test.py")))
    return unittest.defaultTestLoader.loadTestsFromTestCase(tests["Tests"])


if __name__ == "__main__":
    main()
