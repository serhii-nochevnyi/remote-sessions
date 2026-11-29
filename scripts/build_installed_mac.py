#!/usr/bin/env python3
"""Build the macOS app with the release host agent and dedicated tmux config."""

import argparse
import json
import os
from pathlib import Path
import plistlib
import shutil
import stat
import subprocess
import sys
import tempfile


ROOT = Path(__file__).resolve().parents[1]
APP = "Remote Sessions.app"
IDENTIFIER = "dev.remotesessions.app"
MARKER = "installed-services-v1"
MARKER_CONTENT = b"remote-sessions installed services v1\n"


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
            plistlib.dump({"CFBundleIdentifier": IDENTIFIER}, info)
        for source, name in json.loads(overlay.read_text(encoding="utf-8"))["bundle"]["resources"].items():
            shutil.copy2(source, resources / name)
        validate_bundle(app, overlay)
        assert (resources / "host-agent").read_bytes() == helper.read_bytes()
        assert (resources / "tmux.conf").read_bytes() == (ROOT / "config/tmux.conf").read_bytes()
        assert (resources / MARKER).read_bytes() == MARKER_CONTENT
    print("W3 installed builder self-test: PASS")


def build() -> None:
    if sys.platform != "darwin":
        raise ValueError("The installed macOS build requires a Mac")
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
    print(app)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--self-test", action="store_true", help="Validate resource staging without building")
    args = parser.parse_args()
    if args.self_test:
        self_test()
    else:
        build()
