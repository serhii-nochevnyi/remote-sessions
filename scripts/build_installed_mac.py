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


def output(*argv, env=None):
    return subprocess.check_output(argv, cwd=ROOT, env=env, text=True, timeout=15).strip()


def sha256(path):
    with path.open("rb") as source:
        digest = hashlib.sha256()
        for chunk in iter(lambda: source.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def directory_digest(directory):
    """Hash relative paths, file types, modes, and bytes independent of location."""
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


def artifacts(app):
    contents = app / "Contents"
    info = plistlib.loads((contents / "Info.plist").read_bytes())
    executable = info["CFBundleExecutable"]
    if Path(executable).name != executable or executable in {".", ".."}:
        raise ValueError("Invalid bundle executable")
    binary = contents / "MacOS" / executable
    resources = contents / "Resources"
    return {
        "bundle_id": info["CFBundleIdentifier"],
        "app_version": info["CFBundleShortVersionString"],
        "executable": binary.relative_to(app).as_posix(),
        "bundle_sha256": directory_digest(app),
        "binary_sha256": sha256(binary),
        "resources_sha256": directory_digest(resources),
        "helper_sha256": sha256(resources / "host-agent"),
    }


def private_path(path, *, existing=False):
    if not path.is_absolute():
        raise ValueError("Evidence paths must be absolute")
    parent = path.parent
    metadata = parent.stat()
    if parent.is_symlink() or metadata.st_uid != os.getuid() or stat.S_IMODE(metadata.st_mode) != 0o700:
        raise ValueError("Evidence requires an owned mode-0700 directory")
    if path.resolve().is_relative_to(ROOT):
        raise ValueError("Evidence must be outside the checkout")
    if existing:
        metadata = path.lstat()
        if (not stat.S_ISREG(metadata.st_mode) or metadata.st_uid != os.getuid()
                or stat.S_IMODE(metadata.st_mode) != 0o600):
            raise ValueError("Evidence input must be an owned mode-0600 regular file")
    elif os.path.lexists(path):
        raise FileExistsError("Evidence output must be fresh")
    return path


def write_private(path, data):
    private_path(path)
    encoded = (json.dumps(data, indent=2, sort_keys=True) + "\n").encode()
    with os.fdopen(os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600), "wb") as file:
        file.write(encoded)
    return hashlib.sha256(encoded).hexdigest()


def source_identity():
    if output("git", "status", "--porcelain", "--untracked-files=all"):
        raise ValueError("A build record requires a clean source checkout")
    revision = output("git", "rev-parse", "HEAD")
    return {"revision": revision, "tree": output("git", "rev-parse", revision + "^{tree}")}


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
        directory = Path(scratch)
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
                           "CFBundleShortVersionString": "0.1.0"}, info)
        for source, name in json.loads(overlay.read_text(encoding="utf-8"))["bundle"]["resources"].items():
            shutil.copy2(source, resources / name)
        validate_bundle(app, overlay)
        assert (resources / "host-agent").read_bytes() == helper.read_bytes()
        assert (resources / "tmux.conf").read_bytes() == (ROOT / "config/tmux.conf").read_bytes()
        assert (resources / MARKER).read_bytes() == MARKER_CONTENT
        executable = app / "Contents/MacOS/client"
        executable.parent.mkdir()
        executable.write_bytes(b"client fixture")
        executable.chmod(0o755)
        original = artifacts(app)
        assert original["helper_sha256"] == sha256(helper)
        relocated = directory / "Relocated.app"
        shutil.copytree(app, relocated)
        assert artifacts(relocated) == original
        (relocated / "Contents/MacOS/client").write_bytes(b"changed client")
        changed = artifacts(relocated)
        assert changed["bundle_sha256"] != original["bundle_sha256"]
        assert changed["binary_sha256"] != original["binary_sha256"]
        assert changed["resources_sha256"] == original["resources_sha256"]
        record = directory / "build.json"
        assert write_private(record, original) == sha256(record)
        assert private_path(record, existing=True) == record
    print("W3 installed builder self-test: PASS")


def build(record=None) -> None:
    if sys.platform != "darwin":
        raise ValueError("The installed macOS build requires a Mac")
    source = source_identity() if record else None
    if record:
        private_path(record)
    build_root = ROOT / ".cache/installed-mac"
    build_root.mkdir(mode=0o700, parents=True, exist_ok=True)
    if build_root.is_symlink() or build_root.stat().st_mode & 0o077:
        raise ValueError(f"Expected private build directory {build_root}")

    target = ROOT / "target"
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
        if record:
            versions = {
                name: output(*argv)
                for name, argv in {
                    "macos": ("sw_vers", "-productVersion"),
                    "macos_build": ("sw_vers", "-buildVersion"),
                    "rustc": ("rustc", "--version"),
                    "cargo": ("cargo", "--version"),
                    "node": ("node", "--version"),
                    "npm": ("npm", "--version"),
                    "tauri": ("npm", "run", "--silent", "tauri", "--", "--version"),
                    "host_agent": (app / "Contents/Resources/host-agent", "--version"),
                }.items()
            }
            if source_identity() != source:
                raise ValueError("Source changed during the build")
            digest = write_private(record, {
                "schema": 1, "run_id": str(uuid.uuid4()), "produced_at": time.time_ns(),
                "source": source, "artifacts": artifacts(app), "versions": versions,
            })
            print(f"W3_BUILD_RECORD_SHA256={digest}")
    print(app)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--self-test", action="store_true", help="Validate resource staging without building")
    parser.add_argument("--build-record", type=Path, help="Fresh private producer record")
    args = parser.parse_args()
    if args.self_test:
        self_test()
    else:
        build(args.build_record)
