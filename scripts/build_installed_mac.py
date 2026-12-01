#!/usr/bin/env python3
"""Build the macOS app with the release host agent and dedicated tmux config."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import plistlib
import shutil
import stat
import subprocess
import sys
import tempfile
import time
import uuid


ROOT = Path(__file__).resolve().parents[1]
APP = "Remote Sessions.app"
IDENTIFIER = "dev.remotesessions.app"
MARKER = "installed-services-v1"
MARKER_CONTENT = b"remote-sessions installed services v1\n"


def command(*argv):
    return subprocess.check_output(argv, cwd=ROOT, text=True, timeout=15).strip()


def sha256(path):
    digest = hashlib.sha256()
    with path.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def tree_digest(directory):
    entries = []
    for path in sorted(directory.rglob("*")):
        mode = path.lstat().st_mode
        if stat.S_ISLNK(mode):
            value = os.readlink(path)
        elif stat.S_ISREG(mode):
            value = sha256(path)
        elif stat.S_ISDIR(mode):
            value = None
        else:
            raise ValueError("Unexpected bundle entry type")
        entries.append([path.relative_to(directory).as_posix(), mode, value])
    return hashlib.sha256(json.dumps(entries, ensure_ascii=True).encode()).hexdigest()


def bundle_identity(app):
    contents = app / "Contents"
    resources = contents / "Resources"
    for directory in (app, contents, contents / "MacOS", resources):
        if not directory.is_dir() or directory.is_symlink():
            raise ValueError("Expected real bundle directories")
    helper = resources / "host-agent"
    if not helper.is_file() or helper.is_symlink() or not os.access(helper, os.X_OK):
        raise ValueError("Expected a regular executable packaged helper")
    with (contents / "Info.plist").open("rb") as stream:
        info = plistlib.load(stream)
    executable = info["CFBundleExecutable"]
    if not executable or Path(executable).name != executable or executable in {".", ".."}:
        raise ValueError("Invalid bundle executable name")
    binary = contents / "MacOS" / executable
    if binary.resolve(strict=True) != binary or not binary.is_file():
        raise ValueError("Expected regular bundle executable")
    return {
        "bundle_id": info["CFBundleIdentifier"],
        "bundle_version": info["CFBundleVersion"],
        "executable": executable,
        "app_sha256": tree_digest(app),
        "resources_sha256": tree_digest(resources),
        "binary_sha256": sha256(binary),
        "helper_sha256": sha256(helper),
    }


def private_path(path, *, existing=False):
    if not path.is_absolute():
        raise ValueError("Use an absolute private evidence path")
    parent = path.parent.resolve(strict=True)
    metadata = parent.stat()
    if (parent == ROOT or ROOT in parent.parents or metadata.st_uid != os.getuid()
            or stat.S_IMODE(metadata.st_mode) != 0o700):
        raise ValueError("Evidence directory must be owned, mode 0700 and outside the checkout")
    path = parent / path.name
    if existing:
        metadata = path.lstat()
        if (not stat.S_ISREG(metadata.st_mode) or metadata.st_uid != os.getuid()
                or stat.S_IMODE(metadata.st_mode) != 0o600 or metadata.st_nlink != 1):
            raise ValueError("Expected an owned, private regular evidence file")
    elif os.path.lexists(path):
        raise ValueError("Evidence output must be a fresh path")
    return path


def write_private(path, record):
    path = private_path(path)
    payload = (json.dumps(record, sort_keys=True, indent=2) + "\n").encode()
    with os.fdopen(os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600), "wb") as stream:
        stream.write(payload)
    return hashlib.sha256(payload).hexdigest()


def source_identity():
    if command("git", "status", "--porcelain", "--untracked-files=all"):
        raise ValueError("An evidence build requires a clean product checkout")
    return {"revision": command("git", "rev-parse", "HEAD"),
            "tree": command("git", "rev-parse", "HEAD^{tree}")}


def stage(directory: Path, helper: Path, config: Path) -> Path:
    """Create the resource map consumed only by the installed app build."""
    if not helper.is_file() or helper.is_symlink() or not os.access(helper, os.X_OK):
        raise ValueError(f"Expected executable locked host build at {helper}")
    resources = directory / "resources"
    resources.mkdir(mode=0o700)
    staged_helper = resources / "host-agent"
    staged_config = resources / "tmux.conf"
    marker = resources / MARKER
    shutil.copyfile(helper, staged_helper)
    shutil.copyfile(config, staged_config)
    marker.write_bytes(MARKER_CONTENT)
    staged_helper.chmod(0o755)
    staged_config.chmod(0o644)
    marker.chmod(0o644)

    overlay = directory / "installed-tauri.json"
    overlay.write_text(json.dumps({
        "bundle": {
            "targets": ["app"],
            "resources": {str(item): item.name for item in (staged_helper, staged_config, marker)},
        },
    }, indent=2) + "\n", encoding="utf-8")
    return overlay


def validate_bundle(app: Path, overlay: Path) -> None:
    contents = app / "Contents"
    with (contents / "Info.plist").open("rb") as info:
        if plistlib.load(info)["CFBundleIdentifier"] != IDENTIFIER:
            raise ValueError("Unexpected installed macOS bundle identifier")
    bundle = json.loads(overlay.read_text(encoding="utf-8"))["bundle"]
    resources = bundle["resources"]
    if bundle["targets"] != ["app"] or set(resources.values()) != {"host-agent", "tmux.conf", MARKER}:
        raise ValueError("Unexpected installed bundle resource map")
    for source, name in resources.items():
        destination = contents / "Resources" / name
        if not destination.is_file() or destination.is_symlink():
            raise ValueError(f"Missing regular packaged resource {destination}")
        if destination.read_bytes() != Path(source).read_bytes():
            raise ValueError(f"Packaged resource differs from the staged input: {name}")
    if not os.access(contents / "Resources" / "host-agent", os.X_OK):
        raise ValueError("Packaged host-agent is not executable")


def self_test() -> None:
    with tempfile.TemporaryDirectory(prefix="rs-installed-self-test-") as scratch:
        directory = Path(scratch).resolve(strict=True)
        helper = directory / "compiled-host-agent"
        helper.write_bytes(b"locked host build fixture\n")
        helper.chmod(0o755)
        overlay = stage(directory, helper, ROOT / "config/tmux.conf")
        assert stat.S_IMODE(directory.stat().st_mode) == 0o700
        assert not json.loads((ROOT / "apps/client/src-tauri/tauri.conf.json").read_text(
            encoding="utf-8"
        ))["bundle"].get("resources")

        app = directory / APP
        resources = app / "Contents/Resources"
        resources.mkdir(parents=True)
        with (app / "Contents/Info.plist").open("wb") as info:
            plistlib.dump({"CFBundleIdentifier": IDENTIFIER, "CFBundleExecutable": "client",
                           "CFBundleVersion": "1"}, info)
        for source, name in json.loads(overlay.read_text(encoding="utf-8"))["bundle"]["resources"].items():
            shutil.copy2(source, resources / name)
        binary = app / "Contents/MacOS/client"
        binary.parent.mkdir()
        binary.write_bytes(b"fixture app")
        validate_bundle(app, overlay)
        before = bundle_identity(app)
        binary.write_bytes(b"replacement app")
        after = bundle_identity(app)
        assert before["app_sha256"] != after["app_sha256"]
        assert before["binary_sha256"] != after["binary_sha256"]
        assert before["resources_sha256"] == after["resources_sha256"]
        assert after["helper_sha256"] == sha256(helper)
        assert (resources / "host-agent").read_bytes() == helper.read_bytes()
        assert (resources / "tmux.conf").read_bytes() == (ROOT / "config/tmux.conf").read_bytes()
        assert (resources / MARKER).read_bytes() == MARKER_CONTENT
    print("W3 installed builder self-test: PASS")


def build(record_path=None) -> None:
    if sys.platform != "darwin":
        raise ValueError("The installed macOS build requires a Mac")
    if record_path is not None:
        record_path = private_path(record_path)
        source = source_identity()
    build_root = ROOT / ".cache/installed-mac"
    build_root.mkdir(mode=0o700, parents=True, exist_ok=True)
    if build_root.is_symlink() or build_root.stat().st_mode & 0o077:
        raise ValueError(f"Expected private build directory {build_root}")

    run_id = str(uuid.uuid4()) if record_path is not None else None
    target = build_root / run_id if run_id else ROOT / "target"
    env = {**os.environ, "CARGO_TARGET_DIR": str(target)}
    with tempfile.TemporaryDirectory(prefix="build-", dir=build_root) as scratch:
        subprocess.run(
            ["cargo", "build", "--locked", "--release", "-p", "remote-sessions-host", "--bin", "host-agent"],
            cwd=ROOT, env=env, check=True,
        )
        overlay = stage(Path(scratch), target / "release/host-agent", ROOT / "config/tmux.conf")
        subprocess.run(
            ["npm", "run", "tauri", "--", "build", "--bundles", "app", "--config", str(overlay), "--", "--locked"],
            cwd=ROOT, env=env, check=True,
        )
        app = target / "release/bundle/macos" / APP
        validate_bundle(app, overlay)
        if record_path is not None:
            if source_identity() != source:
                raise ValueError("Product source changed during the build")
            identity = bundle_identity(app)
            digest = write_private(record_path, {
                "schema": 1,
                "run_id": run_id,
                "completed_ns": time.time_ns(),
                "source": source,
                "bundle": identity,
                "versions": {
                    "macos_version": command("/usr/bin/sw_vers", "-productVersion"),
                    "macos_build": command("/usr/bin/sw_vers", "-buildVersion"),
                    "rustc": command("rustc", "--version"),
                    "cargo": command("cargo", "--version"),
                    "node": command("node", "--version"),
                    "npm": command("npm", "--version"),
                    "host_agent": command(app / "Contents/Resources/host-agent", "--version"),
                },
            })
            print(f"W3_BUILD_RECORD_SHA256={digest}")
    print(app)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--self-test", action="store_true", help="Validate resource staging without building")
    parser.add_argument("--build-record", type=Path, help="Write an exact-build record to a fresh private path")
    args = parser.parse_args()
    if args.self_test and args.build_record:
        parser.error("--self-test cannot produce a build record")
    if args.self_test:
        self_test()
    else:
        try:
            build(args.build_record)
        except (OSError, ValueError, subprocess.SubprocessError) as error:
            sys.exit(str(error))
