#!/usr/bin/env python3
"""Build the macOS app with the release host agent and dedicated tmux config."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import plistlib
import re
import shutil
import stat
import subprocess
import sys
import tempfile
import time
from unittest.mock import patch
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


def bundle_executable(app):
    contents = app / "Contents"
    for directory in (app, contents, contents / "MacOS"):
        if not directory.is_dir() or directory.is_symlink():
            raise ValueError("Expected real bundle directories")
    with (contents / "Info.plist").open("rb") as stream:
        info = plistlib.load(stream)
    executable = info["CFBundleExecutable"]
    if not executable or Path(executable).name != executable or executable in {".", ".."}:
        raise ValueError("Invalid bundle executable name")
    binary = contents / "MacOS" / executable
    if binary.resolve(strict=True) != binary or not binary.is_file():
        raise ValueError("Expected regular bundle executable")
    return binary, info


def bundle_identity(app):
    binary, info = bundle_executable(app)
    resources = app / "Contents/Resources"
    if not resources.is_dir() or resources.is_symlink():
        raise ValueError("Expected real bundle resources")
    helper = resources / "host-agent"
    if not helper.is_file() or helper.is_symlink() or not os.access(helper, os.X_OK):
        raise ValueError("Expected a regular executable packaged helper")
    return {
        "bundle_id": info["CFBundleIdentifier"],
        "bundle_version": info["CFBundleVersion"],
        "executable": binary.name,
        "app_sha256": tree_digest(app),
        "resources_sha256": tree_digest(resources),
        "binary_sha256": sha256(binary),
        "helper_sha256": sha256(helper),
    }


def macho_uuid(path):
    lines = command("/usr/bin/xcrun", "dwarfdump", "--uuid", path).splitlines()
    match = re.fullmatch(r"UUID: ([0-9a-fA-F-]{36}) \(\S+\) .+", lines[0]) if len(lines) == 1 else None
    if match is None:
        raise ValueError("Expected one native Mach-O build UUID")
    build_uuid = uuid.UUID(match[1])
    if not build_uuid.int:
        raise ValueError("Missing Mach-O build UUID")
    return str(build_uuid)


def observer_path(record_path, leg):
    return record_path.with_name(f"{record_path.name}.{leg}.dwarf")


def observer_identity(binary, symbols, *, binary_digest):
    actual = sha256(binary)
    if actual != binary_digest:
        raise ValueError("Observer executable digest differs from the packaged binary")
    build_uuid = macho_uuid(binary)
    if macho_uuid(symbols) != build_uuid:
        raise ValueError("Observer UUID differs from the packaged binary")
    return {"macho_uuid": build_uuid, "binary_sha256": actual, "symbols_sha256": sha256(symbols)}


def retain_observer(binary, profile, destination, *, binary_digest):
    destination = private_path(destination)
    build_uuid = macho_uuid(binary)
    for directory in (profile, profile / "deps"):
        matches = [path for path in directory.glob("*.dSYM/Contents/Resources/DWARF/*")
                   if path.is_file() and not path.is_symlink() and macho_uuid(path) == build_uuid]
        if matches:
            break
    if len(matches) != 1:
        raise ValueError("Expected one matching Cargo dSYM for the packaged app")
    with matches[0].open("rb") as source:
        fd = os.open(destination, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600)
        try:
            with os.fdopen(fd, "wb") as output:
                shutil.copyfileobj(source, output)
            return observer_identity(binary, private_path(destination, existing=True),
                                     binary_digest=binary_digest)
        except Exception:
            destination.unlink()
            raise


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


def reviewed_entries(path):
    metadata = path.lstat()
    mode = metadata.st_mode
    if not (stat.S_ISDIR(mode) or (stat.S_ISREG(mode) and metadata.st_nlink == 1)):
        raise ValueError(f"Unsafe reviewed bundle entry: {path}")
    yield path, mode
    if stat.S_ISDIR(mode):
        for child in path.iterdir():
            yield from reviewed_entries(child)


def package_reviewed_assets(app, helper_source, verifier_source):
    """Copy reviewed assets and set installed modes before sealing the outer app."""
    entries = dict(reviewed_entries(app))
    helper_metadata = helper_source.lstat()
    if not stat.S_ISREG(helper_metadata.st_mode) or helper_metadata.st_nlink != 1:
        raise ValueError(f"Unsafe reviewed helper: {helper_source}")
    # Validate the private snapshot before copying so links and special files are never followed.
    list(reviewed_entries(verifier_source))

    binary, _ = bundle_executable(app)
    contents = app / "Contents"
    resources = contents / "Resources"
    helper = contents / "Helpers/w4-review-helper"
    verifier = resources / "W4Verifier"
    helper.parent.mkdir()
    shutil.copy2(helper_source, helper)
    shutil.copytree(verifier_source, verifier, symlinks=True)
    entries.update(reviewed_entries(helper.parent))
    entries.update(reviewed_entries(verifier))

    programs = {binary, helper, resources / "host-agent", verifier / "bin/node", verifier / "bin/gh"}
    data = {contents / "Info.plist", resources / "tmux.conf", resources / MARKER,
            verifier / "scripts/gate-trailer.cjs", verifier / "scripts/phase-code-review.cjs"}
    for path in programs | data:
        if not stat.S_ISREG(entries.get(path, 0)):
            raise ValueError(f"Missing regular reviewed bundle file: {path}")
    for path, mode in entries.items():
        executable = path in programs or (path not in data and mode & 0o111)
        path.chmod(0o755 if stat.S_ISDIR(mode) or executable else 0o644)


def test_reviewed_assets(app, directory):
    contents = app / "Contents"
    resources = contents / "Resources"
    binary, _ = bundle_executable(app)
    for path in (app, contents, binary.parent, resources):
        path.chmod(0o700)
    (contents / "Info.plist").chmod(0o600)

    private = directory / "reviewed"
    helper = private / "w4-review-helper"
    verifier = private / "W4Verifier"
    programs = ("bin/node", "bin/gh", "scripts/nested/retained.cjs")
    data = ("scripts/gate-trailer.cjs", "scripts/phase-code-review.cjs",
            "scripts/nested/dependency.js", "references/nested/input.json")
    previous_umask = os.umask(0o077)
    try:
        private.mkdir()
        helper.write_bytes(b"signed helper fixture")
        helper.chmod(0o700)
        for name in (*programs, *data):
            path = verifier / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(name.encode())
            if name in programs:
                path.chmod(0o700)
        before = tree_digest(private)
        unsafe = verifier / "scripts/nested/unsafe"
        nested_data = verifier / "scripts/nested/dependency.js"
        for create in (lambda: unsafe.symlink_to(helper), lambda: os.link(nested_data, unsafe),
                       lambda: os.mkfifo(unsafe)):
            create()
            try:
                package_reviewed_assets(app, helper, verifier)
            except ValueError:
                assert not (contents / "Helpers").exists()
            else:
                raise AssertionError(f"Accepted unsafe verifier entry: {unsafe}")
            finally:
                unsafe.unlink()
        package_reviewed_assets(app, helper, verifier)
    finally:
        os.umask(previous_umask)

    installed = resources / "W4Verifier"
    for path in (app, contents, binary.parent, resources, contents / "Helpers",
                 installed, *(p for p in installed.rglob("*") if p.is_dir())):
        assert stat.S_IMODE(path.stat().st_mode) == 0o755, path
    for path in (binary, contents / "Helpers/w4-review-helper", resources / "host-agent",
                 *(installed / name for name in programs)):
        assert stat.S_IMODE(path.stat().st_mode) == 0o755, path
    for path in (contents / "Info.plist", resources / "tmux.conf", resources / MARKER,
                 *(installed / name for name in data)):
        assert stat.S_IMODE(path.stat().st_mode) == 0o644, path
    assert all(not path.stat().st_mode & 0o022 for path in app.rglob("*"))
    assert (contents / "Helpers/w4-review-helper").read_bytes() == helper.read_bytes()
    assert all((installed / name).read_bytes() == (verifier / name).read_bytes()
               for name in (*programs, *data))
    assert stat.S_IMODE(private.stat().st_mode) == 0o700
    assert stat.S_IMODE(nested_data.parent.stat().st_mode) == 0o700
    assert stat.S_IMODE(nested_data.stat().st_mode) == 0o600
    assert tree_digest(private) == before


def test_ordinary_build(app, directory):
    target = directory / "target"
    installed = target / "release/bundle/macos" / APP
    resources = app / "Contents/Resources"
    shutil.copytree(app, installed)
    shutil.copy2(resources / "host-agent", target / "release/host-agent")
    (directory / "config").mkdir()
    shutil.copy2(resources / "tmux.conf", directory / "config/tmux.conf")

    stage_resources = stage
    staged_overlays = []

    def record_overlay(scratch, helper, config):
        overlay = stage_resources(scratch, helper, config)
        staged_overlays.append(overlay)
        return overlay

    review_env = {"RS_W4_REVIEW_STAMP": "inherited stamp", "RS_W4_HELPER_REQUIREMENT": "inherited requirement"}
    with (patch(__name__ + ".ROOT", directory), patch.object(sys, "platform", "darwin"),
          patch.dict(os.environ, review_env), patch.object(subprocess, "run") as run,
          patch(__name__ + ".stage", side_effect=record_overlay) as staging,
          patch("builtins.print") as output):
        try:
            build(reviewed={})
        except TypeError as error:
            assert "unexpected keyword argument 'reviewed'" in str(error)
        else:
            raise AssertionError("The ordinary builder accepted reviewed signing input")
        run.assert_not_called()

        result = build()
        assert result == installed
        output.assert_called_once_with(installed)
        cargo, bundler = run.call_args_list
        assert cargo.args[0] == [
            "cargo", "build", "--locked", "--release", "-p", "remote-sessions-host", "--bin", "host-agent",
        ]
        overlay, = staged_overlays
        staging.assert_called_once_with(overlay.parent, target / "release/host-agent", directory / "config/tmux.conf")
        assert overlay.parent.parent == directory / ".cache/installed-mac"
        assert bundler.args[0] == [
            "npm", "run", "tauri", "--", "build", "--bundles", "app", "--config", str(overlay), "--", "--locked",
        ]
        for invocation in (cargo, bundler):
            assert invocation.kwargs["cwd"] == directory
            env = invocation.kwargs["env"]
            assert env["CARGO_TARGET_DIR"] == str(target)
            assert review_env.keys().isdisjoint(env)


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
        profile = directory / "release"
        dwarf = profile / "client.dSYM/Contents/Resources/DWARF/client"
        dwarf.parent.mkdir(parents=True)
        retained = observer_path(directory / "producer.json", "app")
        build_uuid = str(uuid.uuid4())
        wrong_uuid = str(uuid.uuid4())

        def dump_uuid(*argv):
            artifact = argv[-1]
            observed = wrong_uuid if artifact.read_bytes() == b"wrong symbols" else build_uuid
            return f"UUID: {observed.upper()} (arm64) {artifact}"

        with patch(__name__ + ".command", side_effect=dump_uuid):
            for contents, expected in ((None, after["binary_sha256"]),
                                       (b"wrong symbols", after["binary_sha256"]),
                                       (b"matching symbols", before["binary_sha256"])):
                if contents is not None:
                    dwarf.write_bytes(contents)
                try:
                    retain_observer(binary, profile, retained, binary_digest=expected)
                except ValueError:
                    assert not retained.exists()
                else:
                    raise AssertionError("Accepted missing or mismatched observer artifacts")
            observed = retain_observer(binary, profile, retained, binary_digest=after["binary_sha256"])
            assert observed == {"macho_uuid": build_uuid, "binary_sha256": after["binary_sha256"],
                                "symbols_sha256": sha256(dwarf)}
            assert observed == observer_identity(binary, private_path(retained, existing=True),
                                                 binary_digest=after["binary_sha256"])
        test_ordinary_build(app, directory / "ordinary")
        test_reviewed_assets(app, directory)
    print("W3 installed builder self-test: PASS")


def build(record_path=None, w1_debug_app=None) -> Path:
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
    for key in ("RS_W4_REVIEW_STAMP", "RS_W4_HELPER_REQUIREMENT"):
        env.pop(key, None)
    with tempfile.TemporaryDirectory(prefix="build-", dir=build_root) as scratch:
        subprocess.run(
            ["cargo", "build", "--locked", "--release", "-p", "remote-sessions-host", "--bin", "host-agent"],
            cwd=ROOT, env=env, check=True,
        )
        overlay = stage(Path(scratch), target / "release/host-agent", ROOT / "config/tmux.conf")
        app_env = env if record_path is None else {
            **env, "CARGO_PROFILE_RELEASE_DEBUG": "2", "CARGO_PROFILE_RELEASE_SPLIT_DEBUGINFO": "packed",
            "CARGO_PROFILE_RELEASE_STRIP": "none", "RS_INSTALLED_VIEW_WITNESS": "1",
        }
        subprocess.run(
            ["npm", "run", "tauri", "--", "build", "--bundles", "app", "--config", str(overlay), "--", "--locked"],
            cwd=ROOT, env=app_env, check=True,
        )
        app = target / "release/bundle/macos" / APP
        validate_bundle(app, overlay)
        if record_path is not None:
            if source_identity() != source:
                raise ValueError("Product source changed during the build")
            identity = bundle_identity(app)
            binary, _ = bundle_executable(app)
            observers = {"app": retain_observer(binary, target / "release",
                                                observer_path(record_path, "app"),
                                                binary_digest=identity["binary_sha256"])}
            if w1_debug_app is not None:
                w1_app = w1_debug_app.resolve(strict=True)
                binary, info = bundle_executable(w1_app)
                if (w1_app.name != APP or w1_app.parent.parent.name != "bundle"
                        or w1_app.parents[2].name != "debug" or info["CFBundleIdentifier"] != IDENTIFIER):
                    raise ValueError("Expected the W1 app under its Cargo debug/bundle/macos directory")
                observers["w1"] = retain_observer(binary, w1_app.parents[2],
                                                  observer_path(record_path, "w1"),
                                                  binary_digest=sha256(binary))
            digest = write_private(record_path, {
                "schema": 1,
                "run_id": run_id,
                "completed_ns": time.time_ns(),
                "source": source,
                "bundle": identity,
                "observers": observers,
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
    return app


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--self-test", action="store_true", help="Validate bundle and observer identities")
    parser.add_argument("--build-record", type=Path, help="Write an exact-build record to a fresh private path")
    parser.add_argument("--w1-debug-app", type=Path, help="Bind the original W1 debug app and its Cargo dSYM")
    args = parser.parse_args()
    if args.self_test and args.build_record:
        parser.error("--self-test cannot produce a build record")
    if args.w1_debug_app and not args.build_record:
        parser.error("--w1-debug-app requires --build-record")
    if args.self_test:
        self_test()
    else:
        try:
            build(args.build_record, args.w1_debug_app)
        except (OSError, ValueError, subprocess.SubprocessError) as error:
            sys.exit(str(error))
