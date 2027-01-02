#!/usr/bin/env python3
"""Stage and verify the review-bound installed Wi-Fi trial."""

import argparse
import base64
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager, ExitStack
from copy import deepcopy
import ctypes
from datetime import datetime, timedelta, timezone
import errno
import fcntl
import hashlib
import io
import json
import os
from pathlib import Path
import plistlib
import pwd
import re
import select
import shutil
import socket
import stat
import struct
import subprocess
import sys
import tarfile
import tempfile
import time
import unittest
from unittest.mock import Mock, patch
from urllib.parse import unquote, urlsplit
import uuid

if __package__:
    from .build_installed_mac import (APP, bundle_executable, package_reviewed_assets, private_path,
                                      reviewed_entries, sha256, stage, validate_bundle, write_private)
else:
# @contract: isolated Python omits the script directory; the release kit owns this sibling.
    if sys.flags.isolated:
        sys.path.append(str(Path(__file__).absolute().parent))
    from build_installed_mac import (APP, bundle_executable, package_reviewed_assets, private_path,
                                     reviewed_entries, sha256, stage, validate_bundle, write_private)


ROOT = Path(__file__).resolve().parents[1]
RELEASE_KIT = Path("/Library/RemoteSessionsW4ReleaseKit")
BUILD_NUMBER_LEDGER = Path("Library/Application Support/Remote Sessions W4 Release/iphone-build-numbers")
REPO = "serhii-nochevnyi/remote-sessions"
EPIC = "feat/direct-wi-fi-session-trial"
W3_EPIC = "feat/reliable-local-mac-product-release-clean"
BUNDLE = "dev.remotesessions.app"
SERVICE = BUNDLE + ".host-agent"
HELPER = "dev.remotesessions.w4-review-helper"
AGENT = "dev.remotesessions.w4-host-agent"
INSTALLED_APP = Path("/Applications") / APP
PURPOSE = "Connect to your Mac over Wi-Fi to view and control your existing Remote Sessions."
PROVIDERS = ("claude", "codex")
PHONE_STAGES = ("claude", "after_relaunch", "codex")
PHONE_MAC_WINDOWS = {
    "claude": ("keychain_denied", "claude_before"),
    "after_relaunch": ("after_restart", "claude_resumed"),
    "codex": ("codex_before", "codex_enabled"),
}
MAC_PHONE_CHECKS = {after: (stage, before) for stage, (before, after) in PHONE_MAC_WINDOWS.items()}
ATTACHMENT_STAGES = {
    "claude_initial": ("claude", "claude_enabled"),
    "claude_reconnected": ("claude", "claude_enabled"),
    "claude_resumed": ("after_relaunch", "claude_resumed"),
    "codex_initial": ("codex", "codex_enabled"),
    "codex_reconnected": ("codex", "codex_enabled"),
}
ATTACHMENT_SEALS = {
    "after_restart": ("claude_initial", "claude_reconnected"),
    "claude_disabled": ("claude_resumed",),
    "codex_disabled": ("codex_initial", "codex_reconnected"),
}
ATTACHMENT_IDS = ("session_id", "runtime_id", "view_id", "attachment_epoch")
ATTACHMENT_EVENT_PREFIX = "Wi-Fi trial native View "
ATTACHMENT_NATIVE_FIELDS = {*ATTACHMENT_IDS, "trial_connection_id", "native_listener_generation",
                            "endpoint", "socket_descriptor", "peer_port", "socket_generation"}
HOST_TRUST_PREFIX = "Wi-Fi trial native host trust "
PHONE_TRUST_PREFIX = "Wi-Fi trial native phone trust "
HOST_TRUST_FIELDS = {"trial_connection_id", "approved_phone_id", "pin_status", "decision"}
PHONE_TRUST_FIELDS = {*ATTACHMENT_IDS, "trial_connection_id", "host_pin_sha256", "pin_status", "decision"}
REVOCATION_PREFIX = "Wi-Fi trial native revocation "
REVOCATION_SOURCE = "installed_mac_native_peer_revocation"
REVOCATION_FIELDS = {"approved_phone_id", "disposition", "owner_generation", "listener_closure"}
PHONE_OBSERVATIONS = {"apps.json": ("info.apps", "inventory_sha256"),
                      "launch.json": ("process.launch", "launch_sha256"),
                      "processes.json": ("info.processes", "processes_sha256")}
PHONE_COLLECTOR = "remote-sessions.w4-phone-collector.v2"
PHONE_LLDB_COLLECTOR = "remote-sessions.w4-phone-collector.v3"
PHONE_EXPORT_SCHEMA = "remote-sessions.w4-phone-live-lldb-export.v1"
PHONE_EXPORT_METHOD = "NSBundle.mainBundle.executableURL + SBProcess.ReadMemory"
PHONE_EXECUTABLE_LIMIT = 128 * 1024 * 1024
MAC_STAGES = ("before_restart", "after_restart")
SOURCE_LIFECYCLE_CHECKS = (
    "private IPC, single-agent lock and bounded/unknown-request rejection",
    "real process created through agent; duplicate create rejected",
    "two ordinary read-only PTY attachments render live output without input/resize authority",
    "normal detach and SIGKILL client loss preserve process identity and progress",
    "SIGTERM agent shutdown and launchd restart preserve tmux/runtime identity",
    "forced launchctl kickstart -k recovers stale IPC and inventory without respawning runtime",
    "fresh PTY reattachment after service restart displays current output",
    "stop precondition rejects stale target; explicit stop leaves unrelated runtime alive",
    "natural CLI exit is retained as exited and never resurrected",
    "missing tmux service fails closed; agent never starts its own replacement",
)
SOURCE_LIFECYCLE_CLEANUP = "Both temporary launchd jobs unloaded; private test directory removed."
SOURCE_KEYS = ("repository", "pr", "base_ref", "base", "head_ref", "head", "tree", "archive_sha256")
REVIEW_KEYS = (*SOURCE_KEYS, "artifact_ref", "artifact_sha256")
TAURI_SOURCE = Path("apps/client/src-tauri")
TAURI_CONFIG_SOURCE = TAURI_SOURCE / "tauri.conf.json"
NPM_INPUTS = (Path("node_modules"), Path("apps/client/node_modules"))
FRONTEND_INPUT = Path("apps/client/dist")
IOS_PROJECT = TAURI_SOURCE / "gen/apple"
IOS_SIGNING_PROJECT = TAURI_SOURCE / "gen/apple-signing"
GENERATED_SOURCE_DIRS = {*NPM_INPUTS, FRONTEND_INPUT, TAURI_SOURCE / "gen/schemas", IOS_PROJECT, IOS_SIGNING_PROJECT}
GENERATED_SOURCE_FILE = Path("apps/client/tsconfig.node.tsbuildinfo")
RELEASE_AUTHORIZATION_SCHEMA = "remote-sessions.w4-release-authorization.v1"
RELEASE_AUTHORIZATION_KEYS = {"schema", "review", "reviewer_id", "approval_id", "approval_body_sha256", "expires_at"}
RELEASE_AUTHORIZATION_LIMIT = 16 * 1024
HOST_GUARD_LIFETIME = 30
CANDIDATE_BINDING_FILE = "candidate-binding.json"
CANDIDATE_BINDING_SCHEMA = "remote-sessions.w4-candidate-binding.v1"
CANDIDATE_PAYLOAD_LIMIT = 16 * 1024
CANDIDATE_BINDING_LIMIT = 32 * 1024
EVIDENCE_LIMIT = 16 * 1024 * 1024
APP_FIELDS = ("bundle_id", "bundle_version", "team", "cdhash")
GIT = "/usr/bin/git"


class Hold(ValueError):
    """Admission or evidence is incomplete."""


def require(condition, reason):
    if not condition:
        raise Hold(reason)


def field(record, key):
    require(isinstance(record, dict) and key in record, f"Missing {key}")
    return record[key]


def string(value, label, pattern=r"[^\x00-\x1f\x7f]{1,2048}"):
    require(type(value) is str and re.fullmatch(pattern, value) is not None, f"Invalid {label}")
    return value


def positive(value, label):
    require(type(value) is int and value > 0, f"Invalid {label}")
    return value


def hexadecimal(value, count, label):
    return bytes.fromhex(string(value, label, f"[0-9a-fA-F]{{{count * 2}}}"))


def match_hash(actual, expected, count, label):
    require(hexadecimal(actual, count, label) == hexadecimal(expected, count, label),
            f"{label} mismatch")


def passed(record, *keys):
    for key in keys:
        require(field(record, key) is True, f"Missing observed {key}")


def exact(record, key, expected):
    require(type(field(record, key)) is type(expected) and record[key] == expected, f"{key} mismatch")


def unique_records(items, names):
    require(type(items) is list and len(items) == len(names), "Missing or duplicate observations")
    records = {string(field(item, "stage"), "observation stage"): item for item in items}
    require(set(records) == set(names), "Missing or duplicate observation stages")
    return records


def no_duplicate_keys(pairs):
    data = {}
    for key, value in pairs:
        require(key not in data, "Duplicate JSON field")
        data[key] = value
    return data


def decode(data):
    return json.loads(data, object_pairs_hook=no_duplicate_keys)


def load(path):
    return decode(read_evidence(path))


def read_evidence(path):
    require(path.is_file(), "Evidence file unavailable")
    with path.open("rb") as stream:
        data = stream.read(EVIDENCE_LIMIT + 1)
    require(len(data) <= EVIDENCE_LIMIT, "Evidence file exceeds its limit")
    return data


def load_retained(path, expected, label):
    data = read_evidence(path)
    match_hash(hashlib.sha256(data).hexdigest(), expected, 32, label)
    return decode(data)


def reviewed_tuple(review):
    require(isinstance(review, dict) and set(review) == set(REVIEW_KEYS), "Incomplete reviewed tuple")
    exact(review, "repository", REPO)
    exact(review, "head_ref", EPIC)
    positive(review["pr"], "integration PR")
    string(review["base_ref"], "base ref", r"[A-Za-z0-9][A-Za-z0-9._/-]*")
    for key in ("head", "base", "tree"):
        hexadecimal(review[key], 20, key)
    hexadecimal(review["archive_sha256"], 32, "archive digest")
    require(Path(string(review["artifact_ref"], "sealed review reference")).is_absolute(),
            "Invalid sealed review reference")
    hexadecimal(review["artifact_sha256"], 32, "sealed review digest")


def validate_live_authorization(authorization, source, reviewer_id):
    require(isinstance(authorization, dict) and authorization.keys() == RELEASE_AUTHORIZATION_KEYS,
            "Missing external live review authorization")
    exact(authorization, "schema", RELEASE_AUTHORIZATION_SCHEMA)
    exact(authorization, "reviewer_id", reviewer_id)
    positive(authorization["approval_id"], "current independent approval ID")
    hexadecimal(authorization["approval_body_sha256"], 32, "independent approval body digest")
    review = authorization["review"]
    reviewed_tuple(review)
    require(source == {key: review[key] for key in SOURCE_KEYS}, "External verifier approved different source")


def require_current_approval(authorization):
    require(positive(authorization["expires_at"], "independent approval expiry") > time.time() + HOST_GUARD_LIFETIME,
            "External independent approval is stale")


def reviewed_stage(snapshot, authorize, prepare_preflight, stage_effect, reviewer_id):
    """Authenticate outside the candidate before preflight, signing or publication."""
    source = snapshot()

    def authenticate():
        authorization = authorize(source)
        validate_live_authorization(authorization, source, reviewer_id)
        require(snapshot() == source, "Source or live PR changed during authentication")
        require_current_approval(authorization)
        return authorization

    authorization = authenticate()

    def recheck():
        require(authenticate() == authorization, "External live review or independent approval changed")

    review = authorization["review"]
    preflight = prepare_preflight(review)

    def check_preflight():
        candidate_review = preflight()
        reviewed_tuple(candidate_review)
        require(candidate_review == review, "Candidate preflight disagrees with the authenticated review")

    recheck()
    check_preflight()
    recheck()
    result = stage_effect(review, recheck)
    recheck()
    check_preflight()
    recheck()
    return result, authorization, recheck


def output(*argv, cwd=None, env=None, timeout=30):
    return subprocess.check_output(argv, cwd=cwd, env=env, stderr=subprocess.PIPE, timeout=timeout)


def run(*argv, cwd=None, env=None, timeout=3600):
    subprocess.run(argv, cwd=cwd, env=env, check=True, timeout=timeout)


def sign_info(path):
    executable = path
    if path.is_dir():
        if (path / "Contents").is_dir():
            executable, _ = bundle_executable(path)
        else:
            with (path / "Info.plist").open("rb") as stream:
                info = plistlib.load(stream)
            executable = path / string(info["CFBundleExecutable"], "bundle executable", r"[^/]+")
            require(executable.is_file() and executable.resolve(strict=True) == executable,
                    "Unexpected physical app executable")
    require("arm64" in output("/usr/bin/lipo", "-archs", executable).decode().split(),
            "Signed executable has no arm64 slice")
    result = subprocess.run(
        ["/usr/bin/codesign", "--display", "--verbose=4", "--arch", "arm64", path],
        check=True, capture_output=True, text=True, timeout=30,
    )
    fields = {}
    for key, label in (("identifier", "Identifier"), ("team", "TeamIdentifier"), ("cdhash", "CDHash")):
        values = re.findall(rf"^{label}=(.+)$", result.stderr, re.MULTILINE)
        require(len(values) == 1, f"Missing or ambiguous arm64 {label}")
        fields[key] = values[0]
    string(fields["identifier"], "code identifier", r"[A-Za-z0-9.-]+")
    string(fields["team"], "signing team", r"[A-Z0-9]{10}")
    hexadecimal(fields["cdhash"], 20, "arm64 CDHash")
    return fields


def verify_code(path, *, deep=False, requirement=None):
    flags = ["--deep"] if deep else []
    if requirement is not None:
        flags.append(f"-R={requirement}")
    output("/usr/bin/codesign", "--verify", "--strict", *flags, path)


def apple_requirement(identifier, team, cdhash=None):
    string(team, "signing team", r"[A-Z0-9]{10}")
    requirement = f'anchor apple generic and identifier "{identifier}" and certificate leaf[subject.OU] = "{team}"'
    if cdhash is not None:
        requirement += f' and cdhash H"{hexadecimal(cdhash, 20, "arm64 CDHash").hex()}"'
    return requirement


def home_directory():
    return Path(pwd.getpwuid(os.geteuid()).pw_dir)


def private_directory(path):
    path = path.resolve(strict=True)
    metadata = path.stat()
    require(path.is_dir() and metadata.st_uid == os.geteuid() and stat.S_IMODE(metadata.st_mode) == 0o700
            and path != ROOT and ROOT not in path.parents, "Use a private 0700 directory outside the source checkout")
    return path


def env_for(tools):
    home = home_directory()
    return {
        "HOME": str(home), "PATH": f"{tools / 'bin'}:/usr/bin:/bin",
        "GIT_CONFIG_NOSYSTEM": "1", "GIT_CONFIG_GLOBAL": "/dev/null", "GIT_NO_REPLACE_OBJECTS": "1",
        "GIT_OPTIONAL_LOCKS": "0", "GIT_TERMINAL_PROMPT": "0", "LC_ALL": "C",
        "GIT_CONFIG_COUNT": "2", "GIT_CONFIG_KEY_0": "core.fsmonitor", "GIT_CONFIG_VALUE_0": "false",
        "GIT_CONFIG_KEY_1": "core.hooksPath", "GIT_CONFIG_VALUE_1": "/dev/null",
        "GH_HOST": "github.com", "GH_PROMPT_DISABLED": "1", "GH_NO_UPDATE_NOTIFIER": "1",
    }


def git(worktree, env, *args, **kwargs):
    return output(GIT, "-c", "core.attributesFile=/dev/null", *args, cwd=worktree, env=env, **kwargs)


def api(tools, resource):
    return decode(output(tools / "bin/gh", "api", "--hostname", "github.com", resource,
                         cwd=tools, env=env_for(tools)))


def retained_entry(path, *, directory, writable_parent=False):
    """Check one component after proving custody of its parent."""
    metadata = path.lstat()
    kind = stat.S_ISDIR if directory else stat.S_ISREG
    require(metadata.st_uid == 0 and kind(metadata.st_mode)
            and (writable_parent or not metadata.st_mode & 0o022)
            and (directory or metadata.st_nlink == 1),
            f"Verifier custody requires an administrator-owned installation: {path}")
    lib = ctypes.CDLL(None, use_errno=True)
    lib.acl_get_link_np.argtypes = [ctypes.c_char_p, ctypes.c_int]
    lib.acl_get_link_np.restype = ctypes.c_void_p
    lib.acl_free.argtypes = [ctypes.c_void_p]
    acl = lib.acl_get_link_np(os.fsencode(path), 0x100)  # ACL_TYPE_EXTENDED
    if acl:
        lib.acl_free(acl)
        raise Hold(f"Extended ACL prevents proving verifier custody: {path}")
    require(ctypes.get_errno() == errno.ENOENT, f"Could not inspect verifier custody ACL: {path}")
    return metadata


def retained_helper(app):
    retained_entry(Path("/"), directory=True)
    parent = retained_entry(app.parent, directory=True, writable_parent=True)
    bundle = retained_entry(app, directory=True)
    require(not parent.st_mode & 0o022 or bundle.st_flags & stat.SF_IMMUTABLE,
            "An administrator must protect the staged app directory with chflags schg in writable /Applications")
    contents = app / "Contents"
    retained_entry(contents, directory=True)
    retained_entry(contents / "Info.plist", directory=False)
    retained_entry(contents / "MacOS", directory=True)
    executable, _ = bundle_executable(app)
    retained_entry(executable, directory=False)
    for path in (contents / "Helpers/w4-review-helper", contents / "Resources/host-agent"):
        retained_entry(path.parent, directory=True)
        retained_entry(path, directory=False)
    return contents / "Helpers/w4-review-helper"


def verifier_bundle_digests(codex, expected_digest):
    install = codex / "shipyard"
    install_record = codex / "agents/.shipyard-manifest.json"
    manifest = load_retained(install_record, expected_digest, "release-authorized verifier installation")
    exact(manifest, "scriptsRoot", str(install.resolve(strict=True)))
    exact(manifest, "codexHome", str(codex.resolve(strict=True)))
    exact(manifest, "capabilities_file", "codex-capabilities.json")
    match_hash(sha256(install / "codex-capabilities.json"), field(manifest, "capabilities_digest"),
               32, "installed verifier capabilities")
    bundle_digests = field(manifest, "bundle_digests")
    require(isinstance(bundle_digests, dict), "Missing installed verifier bundle digests")
    digests = {}
    for name in field(manifest, "bundle_files"):
        relative = Path(string(name, "installed verifier file"))
        require(relative.parts and not relative.is_absolute() and ".." not in relative.parts,
                "Invalid installed verifier file")
        if relative.parts[0] not in ("scripts", "references"):
            continue
        require(name == relative.as_posix() and name not in digests, "Invalid installed verifier bundle entry")
        digests[name] = hexadecimal(field(bundle_digests, name), 32, "installed verifier file").hex()
    require({"scripts/gate-trailer.cjs", "scripts/phase-code-review.cjs"} <= digests.keys(),
            "Canonical review scripts unavailable")
    return digests


def stage_verifier_bundle(codex, tools, expected_digest):
    install = codex / "shipyard"
    digests = verifier_bundle_digests(codex, expected_digest)
    for relative, digest in digests.items():
        origin = install / relative
        target = tools / relative
        require(origin.is_file() and origin.resolve(strict=True) == origin and not target.exists(),
                "Invalid installed verifier bundle entry")
        target.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(origin, target)
        match_hash(sha256(target), digest, 32, "installed verifier file")
    return digests


def retained_release_tools(tools, expected_digest):
    digests = verifier_bundle_digests(home_directory() / ".codex", expected_digest)
    binaries = ("bin/gh", "bin/node")
    files = set()
    for path, mode in reviewed_entries(tools):
        directory = path == tools or stat.S_ISDIR(mode)
        retained_entry(path, directory=directory)
        if not directory:
            files.add(path.relative_to(tools).as_posix())
    require(files == digests.keys() | set(binaries), "Administrator's verifier tool tree differs from the release kit")
    for name, digest in digests.items():
        match_hash(sha256(tools / name), digest, 32, "retained verifier file")
    for name in binaries:
        binary = tools / name
        linked = output("/usr/bin/otool", "-arch", "arm64", "-L", binary).decode().splitlines()
        require(len(linked) > 1 and all(line.strip().startswith(("/usr/lib/", "/System/Library/"))
                    for line in linked[1:]), "Release verifier executable has external library dependencies")
        verify_code(binary)
        digests[name] = sha256(binary)
    require(output(tools / "bin/node", "--version", env=env_for(tools)).startswith(b"v24."),
            "Use administrator-managed Node 24 for the review verifier")
    return digests


def require_landed_w3(landed, base, head, git_effect):
    for label, oid in (("live base", base), ("candidate head", head)):
        try:
            git_effect("merge-base", "--is-ancestor", landed, oid)
        except subprocess.CalledProcessError as error:
            if error.returncode == 1:
                raise Hold(f"Landed W3 integration is missing from the {label}") from error
            raise


def require_wifi_epic(graph):
    epics = field(graph, "epics")
    require(isinstance(epics, dict), "Invalid canonical epic map")
    phase = "04-direct-wi-fi-session-trial"
    rows = [epics[key] for key in ("04", phase) if key in epics]
    require(len(rows) == 1, "Expected exactly one canonical Phase 4 epic row")
    exact(rows[0], "phaseDir", phase)
    exact(rows[0], "branch", EPIC)


def live_source(worktree, tools):
    env = env_for(tools)
    graph = Path(git(worktree, env, "rev-parse", "--path-format=absolute", "--git-common-dir").decode().strip())
    graph = graph.parent / ".planning/graph"
    require_wifi_epic(load(graph / "tickets.json"))
    repo = api(tools, f"repos/{REPO}")
    exact(repo, "full_name", REPO)
    base_ref = string(field(repo, "default_branch"), "integration branch", r"[A-Za-z0-9][A-Za-z0-9._/-]*")
    pulls = api(tools, f"repos/{REPO}/pulls?state=open&head={REPO.split('/')[0]}:{EPIC}&base={base_ref}")
    require(isinstance(pulls, list) and len(pulls) == 1, "Expected the exact open Phase 4 integration PR")
    pull = pulls[0]
    exact(pull, "state", "open")
    exact(pull["head"], "ref", EPIC)
    exact(pull["base"], "ref", base_ref)
    for leg in ("head", "base"):
        exact(pull[leg]["repo"], "full_name", REPO)
        hexadecimal(pull[leg]["sha"], 20, f"{leg} OID")
    head, base = pull["head"]["sha"], pull["base"]["sha"]
    require(git(worktree, env, "symbolic-ref", "--short", "HEAD").decode().strip() == EPIC
            and git(worktree, env, "rev-parse", "HEAD").decode().strip() == head
            and not git(worktree, env, "status", "--porcelain", "--untracked-files=all"),
            "Expected a clean checkout of the live integration head")
    origin = git(worktree, env, "remote", "get-url", "origin").decode().strip()
    require(origin in {f"git@github.com:{REPO}.git", f"https://github.com/{REPO}.git",
                       f"https://github.com/{REPO}"}, "Unexpected canonical Git remote")
    for key, number, branch in (("w3", 190, W3_EPIC), ("service", 184, "feat/persistent-mac-services-clean"),
                                ("acceptance", 189, "feat/installed-mac-lifecycle-clean")):
        landed = api(tools, f"repos/{REPO}/pulls/{number}")
        exact(landed, "merged", True)
        exact(landed["head"], "ref", branch)
        for leg in ("head", "base"):
            exact(landed[leg]["repo"], "full_name", REPO)
        hexadecimal(landed["merge_commit_sha"], 20, "landed W3 OID")
        if key == "w3":
            exact(landed["base"], "ref", base_ref)
            w3_commit = landed["merge_commit_sha"]
            require_landed_w3(w3_commit, base, head, lambda *args: git(worktree, env, *args))
        else:
            exact(landed["base"], "ref", W3_EPIC)
    archive = git(worktree, env, "archive", "--format=tar", head, timeout=60)
    source = {"repository": REPO, "pr": positive(pull["number"], "integration PR"),
              "head_ref": EPIC, "head": head, "base_ref": base_ref, "base": base,
              "tree": git(worktree, env, "rev-parse", f"{head}^{{tree}}").decode().strip(),
              "archive_sha256": hashlib.sha256(archive).hexdigest()}
    return source, graph, archive, w3_commit


def single_regular_file(metadata):
    return stat.S_ISREG(metadata.st_mode) and metadata.st_nlink == 1


def set_input_flags(path, flags):
    os.chflags(path, flags, follow_symlinks=False)


def input_identity(metadata):
    return (metadata.st_dev, metadata.st_ino, metadata.st_mode, metadata.st_nlink, metadata.st_size,
            metadata.st_mtime_ns, metadata.st_ctime_ns, getattr(metadata, "st_flags", 0))


class ReleaseInputs:
    def __init__(self, cleanup, *, label="Build input"):
        self.cleanup = cleanup
        self.label = label
        self.entries = {}

    def retain(self, path, before, *, immutable=True, allow_immutable=False):
        require(path not in self.entries, f"{self.label} already sealed: {path}")
        metadata = path.lstat()
        require(input_identity(metadata) == input_identity(before), f"{self.label} changed while sealing: {path}")
        if immutable:
            flags = metadata.st_flags
            if flags & stat.UF_IMMUTABLE:
                require(allow_immutable, f"Unexpected immutable {self.label.lower()}: {path}")
            else:
                set_input_flags(path, flags | stat.UF_IMMUTABLE)
                self.cleanup.callback(self.restore_flags, path, input_identity(metadata)[:2], flags)
                sealed = path.lstat()
                require(input_identity(sealed)[:6] == input_identity(metadata)[:6]
                        and sealed.st_flags & stat.UF_IMMUTABLE, f"Could not protect {self.label.lower()}: {path}")
                metadata = sealed
        self.entries[path] = input_identity(metadata)
        return metadata

    def seal(self, root, *, writable=(), link_roots=(), link_destinations=(), immutable_contents=True):
        records = []

        def visit(path):
            if path in writable:
                return
            metadata = path.lstat()
            mode = metadata.st_mode
            value = None
            require(metadata.st_uid == os.geteuid(), f"Unexpected build input owner: {path}")
            if stat.S_ISDIR(mode):
                for child in sorted(path.iterdir()):
                    visit(child)
            elif stat.S_ISLNK(mode):
                target = path.resolve(strict=True)
                require(target in link_destinations or any(target.is_relative_to(allowed) for allowed in link_roots),
                        f"Unexpected build input link: {path}")
                value = os.readlink(path)
            else:
                require(single_regular_file(metadata), f"Invalid build input: {path}")
                value = sha256(path)
            records.append((path, metadata, value))

        visit(root)
        digest = hashlib.sha256()
        for path, before, value in records:
            metadata = self.retain(path, before, immutable=immutable_contents or path == root)
            digest.update(json.dumps([path.relative_to(root).as_posix(), metadata.st_mode, value]).encode())
            digest.update(b"\n")
        self.verify()
        return digest.hexdigest()

    @staticmethod
    def restore_flags(path, identity, flags):
        try:
            metadata = path.lstat()
        except FileNotFoundError:
            return
        if input_identity(metadata)[:2] == identity and getattr(metadata, "st_flags", 0) != flags:
            set_input_flags(path, flags)

    def verify(self):
        for path, identity in self.entries.items():
            try:
                unchanged = input_identity(path.lstat()) == identity
            except FileNotFoundError:
                unchanged = False
            require(unchanged, f"{self.label} custody changed: {path}")

    def use(self, effect, *args, **kwargs):
        self.verify()
        try:
            return effect(*args, **kwargs)
        finally:
            self.verify()


class ReleaseSource:
    def __init__(self, scratch, archive, archive_sha256):
        self.root = scratch / "source"
        self.archive = scratch / "source.tar"
        self.outputs = scratch / "outputs"
        self.archive_sha256 = archive_sha256
        self.phone_config_sha256 = None
        self._files = {}
        self._directories = {Path(".")}
        match_hash(hashlib.sha256(archive).hexdigest(), archive_sha256, 32, "reviewed source archive")
        self.archive.write_bytes(archive)
        self.root.mkdir(mode=0o700)
        with tarfile.open(fileobj=io.BytesIO(archive), mode="r:") as tar:
            for entry in tar.getmembers():
                path = Path(entry.name)
                require(path.parts and path.as_posix() == entry.name and not path.is_absolute()
                        and ".." not in path.parts and path not in self._files and path not in self._directories,
                        f"Invalid reviewed source path: {entry.name}")
                require(path != GENERATED_SOURCE_FILE
                        and not any(directory == path or directory in path.parents for directory in GENERATED_SOURCE_DIRS),
                        f"Reviewed archive contains a generated build path: {path}")
                if entry.isdir():
                    self._directories.add(path)
                else:
                    require(entry.isfile(), f"Unsupported reviewed source entry: {path}")
                    with tar.extractfile(entry) as stream:
                        digest = hashlib.file_digest(stream, "sha256").hexdigest()
                    self._files[path] = (bool(entry.mode & stat.S_IXUSR), digest)
            tar.extractall(self.root, filter="data")
        self.verify()

    def verify(self):
        require(single_regular_file(self.archive.lstat()), "Invalid staged source archive")
        match_hash(sha256(self.archive), self.archive_sha256, 32, "staged source archive")
        files = self._files.copy()
        directories = self._directories.copy()
        if self.phone_config_sha256 is not None:
            executable, _ = files[TAURI_CONFIG_SOURCE]
            files[TAURI_CONFIG_SOURCE] = (executable, self.phone_config_sha256)

        def verify_entry(path):
            relative = path.relative_to(self.root)
            metadata = path.lstat()
            if relative in GENERATED_SOURCE_DIRS:
                require(stat.S_ISDIR(metadata.st_mode), f"Invalid generated build directory: {relative}")
            elif relative == GENERATED_SOURCE_FILE:
                require(single_regular_file(metadata), f"Invalid generated build file: {relative}")
            elif relative in directories or relative == TAURI_SOURCE / "gen":
                require(stat.S_ISDIR(metadata.st_mode), f"Staged source changed: {relative}")
                directories.discard(relative)
                for child in path.iterdir():
                    verify_entry(child)
            else:
                require(relative in files and single_regular_file(metadata), f"Staged source changed: {relative}")
                executable, digest = files.pop(relative)
                require(bool(metadata.st_mode & stat.S_IXUSR) == executable and sha256(path) == digest,
                        f"Staged source changed: {relative}")

        verify_entry(self.root)
        missing = sorted(files.keys() | directories)
        require(not missing, f"Staged source missing: {', '.join(map(str, missing))}")

    def configure_phone(self, version, team):
        self.verify()
        path = self.root / TAURI_CONFIG_SOURCE
        data = read_evidence(path)
        _, digest = self._files[TAURI_CONFIG_SOURCE]
        match_hash(hashlib.sha256(data).hexdigest(), digest, 32, "reviewed Tauri configuration")
        config = decode(data)
        config["bundle"].setdefault("iOS", {}).update(bundleVersion=version, developmentTeam=team)
        data = json.dumps(config, sort_keys=True).encode("utf-8")
        path.write_bytes(data)
        self.phone_config_sha256 = hashlib.sha256(data).hexdigest()

    def protect(self, inputs):
        self.verify()
        self.outputs.mkdir(mode=0o700)
        for directory in sorted(GENERATED_SOURCE_DIRS):
            (self.root / directory).mkdir(mode=0o700, parents=True, exist_ok=True)
        inputs.seal(self.root.parent, writable=(self.outputs, *(self.root / path for path in GENERATED_SOURCE_DIRS)))
        self.verify()


def reserve_build_number(path, expected_digest):
    require(path.parent.is_dir() and not path.parent.is_symlink(), "Missing or invalid build number ledger directory")
    path = private_directory(path.parent) / path.name
    try:
        descriptor = os.open(path, os.O_APPEND | os.O_NOFOLLOW | os.O_NONBLOCK | os.O_RDWR)
    except OSError as error:
        raise Hold("Cannot open the retained build number ledger") from error
    with os.fdopen(descriptor, "r+b") as stream:
        metadata = os.fstat(stream.fileno())
        require(single_regular_file(metadata) and metadata.st_uid == os.geteuid()
                and stat.S_IMODE(metadata.st_mode) == 0o600,
                "Invalid exclusive build number ledger")
        fcntl.flock(stream, fcntl.LOCK_EX)
        require(os.path.samestat(path.lstat(), os.fstat(stream.fileno())), "Build number ledger was replaced")
        data = stream.read()
        digest = hashlib.sha256(data)
        match_hash(digest.hexdigest(), expected_digest, 32, "Retained build number ledger SHA-256")
        entries = data.split(b"\n")
        require(entries.pop() == b"" and all(entry == str(index).encode("ascii")
                                             for index, entry in enumerate(entries, start=1)),
                "Damaged build number ledger")
        number = len(entries) + 1
        require(number < 90000000, "Build number ledger exhausted")
        entry = f"{number}\n".encode("ascii")
        stream.write(entry)
        stream.flush()
        os.fsync(stream.fileno())
        digest.update(entry)
    return f"{1000 + number // 10000}.{number // 100 % 100}.{number % 100}", digest.hexdigest()


def build_swift(source, scratch, name, settings=None, *, mode=None, inputs=None):
    compiled = scratch / name
    sources = [source / "scripts/w4_review_helper.swift"]
    flags = ["-D", mode] if mode else []
    if settings is not None:
        config = scratch / f"{name}-settings.swift"
        encoded = base64.b64encode(json.dumps(settings, sort_keys=True).encode()).decode("ascii")
        config.write_text(f'let reviewSettingsBase64 = "{encoded}"\n', encoding="utf-8")
        flags.extend(("-D", "W4_RELEASE_SETTINGS"))
        sources.append(config)
        if inputs is not None:
            inputs.seal(config)
    argv = ("/usr/bin/xcrun", "swiftc", "-parse-as-library", "-O", "-target", "arm64-apple-macos13.0",
            "-module-cache-path", scratch / "swift-cache", *flags, *sources, "-o", compiled)
    if inputs is not None:
        inputs.use(run, *argv)
    else:
        run(*argv)
    return compiled


def candidate_binding_payload(review, mac):
    outer = mac["outer_app"]
    # Keep the versioned arrays in the order decoded by Swift's CandidatePayload.
    return json.dumps([
        CANDIDATE_BINDING_SCHEMA, [review[key] for key in REVIEW_KEYS],
        [outer["identifier"], outer["team"], outer["cdhash"].lower(), outer["executable_sha256"].lower()],
        mac["artifact_sha256"].lower(),
    ], separators=(",", ":")).encode()


def validate_candidate_binding(record, payload):
    exact(record, "payload", base64.b64encode(payload).decode("ascii"))
    string(field(record, "signature"), "candidate binding signature", r"[A-Za-z0-9+/]{86}==")
    require(record.keys() == {"payload", "signature"}, "Unexpected candidate binding fields")


def load_candidate_binding(path, digest):
    try:
        descriptor = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    except OSError as error:
        raise Hold("Retained candidate binding file unavailable") from error
    try:
        info = os.fstat(descriptor)
        require(stat.S_ISREG(info.st_mode) and 0 < info.st_size <= CANDIDATE_BINDING_LIMIT,
                "Invalid retained candidate binding file")
        data = os.read(descriptor, CANDIDATE_BINDING_LIMIT + 1)
    finally:
        os.close(descriptor)
    require(len(data) == info.st_size, "Retained candidate binding file size changed")
    match_hash(hashlib.sha256(data).hexdigest(), digest, 32, "retained candidate binding SHA-256")
    return decode(data)


@contextmanager
def candidate_signer(executable):
    with subprocess.Popen([executable], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                          env={"PATH": "/usr/bin:/bin"}) as child:
        try:
            require(select.select([child.stdout], [], [], 30)[0], "Candidate signing public key timed out")
            public_key = child.stdout.readline(64).decode("ascii")
            require(re.fullmatch(r"[A-Za-z0-9+/]{43}=\n", public_key) is not None,
                    "Candidate signing public key unavailable")

            def sign(payload):
                require(0 < len(payload) <= CANDIDATE_PAYLOAD_LIMIT, "Invalid candidate signing input")
                record, _ = child.communicate(input=payload, timeout=30)
                require(child.returncode == 0, "Candidate binding signing failed")
                signed = decode(record)
                validate_candidate_binding(signed, payload)
                return signed

            yield public_key.rstrip("\n"), sign
        finally:
            if child.poll() is None:
                child.kill()


def bundle_identity(app, *, phone=False):
    if phone:
        with (app / "Info.plist").open("rb") as stream:
            info = plistlib.load(stream)
    else:
        _, info = bundle_executable(app)
    identity = {"bundle_id": string(info["CFBundleIdentifier"], "bundle ID"),
                "bundle_version": string(info["CFBundleVersion"], "build number", r"[0-9]+(?:\.[0-9]+){0,2}")}
    if phone:
        identity["executable"] = phone_executable_name(info["CFBundleExecutable"])
    return identity


def signed_mac_app(app, team):
    verify_code(app, deep=True, requirement=apple_requirement(BUNDLE, team))
    signature = sign_info(app)
    exact(signature, "identifier", BUNDLE)
    exact(signature, "team", team)
    executable, _ = bundle_executable(app)
    return {**bundle_identity(app), "outer_app": {**signature, "executable_sha256": sha256(executable)}}


def validate_mac_app(record, mac):
    for key in ("bundle_id", "bundle_version"):
        exact(record, key, mac[key])
    actual, expected = field(record, "outer_app"), field(mac, "outer_app")
    for key in ("identifier", "team"):
        exact(actual, key, expected[key])
    match_hash(field(actual, "cdhash"), expected["cdhash"], 20, "outer Mac app arm64 CDHash")
    match_hash(field(actual, "executable_sha256"), expected["executable_sha256"], 32,
               "outer Mac app signed executable SHA-256")


def verified_mac_app(app, mac):
    identity = signed_mac_app(app, mac["outer_app"]["team"])
    validate_mac_app(identity, mac)
    return identity


def archive_mac_app(app, archive, team):
    identity = signed_mac_app(app, team)
    run("/usr/bin/ditto", "-c", "-k", "--keepParent", app, archive)
    digest = sha256(archive)
    payload = archive.parent / "mac-payload"
    payload.mkdir()
    run("/usr/bin/ditto", "-x", "-k", archive, payload)
    staged = payload / APP
    archived_identity = verified_mac_app(staged, identity)
    match_hash(sha256(archive), digest, 32, "staged Mac artifact")
    return staged, {**archived_identity, "artifact_sha256": digest}


def release_build_environment(tools, target):
    env = {**os.environ, "CARGO_TARGET_DIR": str(target),
           "PATH": f"{tools / 'bin'}:{os.environ.get('PATH', os.defpath)}"}
    for key in ("RS_W4_REVIEW_STAMP", "RS_W4_HELPER_REQUIREMENT", "APPLE_SIGNING_IDENTITY",
                "APPLE_CERTIFICATE", "APPLE_CERTIFICATE_PASSWORD", "TAURI_CONFIG", "NODE_OPTIONS", "NODE_PATH",
                "XCODE_XCCONFIG_FILE"):
        env.pop(key, None)
    return env


def build_frontend(source, inputs, tools):
    env = release_build_environment(tools, source.outputs / "mac-target")
    client = source.root / "apps/client"
    modules = source.root / NPM_INPUTS[0]
    tsc = modules / "typescript/bin/tsc"
    inputs.use(run, "node", tsc, "--noEmit", cwd=client, env=env)
    inputs.use(run, "node", tsc, "--noEmit", "-p", "tsconfig.node.json",
               "--tsBuildInfoFile", source.outputs / "frontend.tsbuildinfo", cwd=client, env=env)
    inputs.use(run, "node", modules / "vite/bin/vite.js", "build", "--configLoader", "runner", cwd=client, env=env)
    return inputs.seal(source.root / FRONTEND_INPUT)


def build_mac(source, inputs, review, helper, tools, requirement, custody, recheck):
    target = source.outputs / "mac-target"
    env = release_build_environment(tools, target)
    host_env = {**env, "RS_W4_REVIEW_STAMP": json.dumps(review, separators=(",", ":"), sort_keys=True),
                "RS_W4_HELPER_REQUIREMENT": requirement}
    inputs.use(run, "cargo", "build", "--locked", "--release", "-p", "remote-sessions-host", "--bin", "host-agent",
               "--target", "aarch64-apple-darwin", cwd=source.root, env=host_env)
    agent = target / "aarch64-apple-darwin/release/host-agent"
    require(stat.S_ISREG(agent.lstat().st_mode), "Invalid Mac host build output")
    agent_digest = sha256(agent)
    directory = source.outputs / "mac-inputs"
    directory.mkdir()
    overlay = inputs.use(stage, directory, agent, source.root / "config/tmux.conf")
    match_hash(sha256(directory / "resources/host-agent"), agent_digest, 32, "staged Mac host agent")
    config = load(overlay)
    config["build"] = {"beforeBuildCommand": None}
    overlay.write_text(json.dumps(config), encoding="utf-8")
    custody["mac_bundle_inputs_sha256"] = inputs.seal(directory)
    recheck()
    cli = source.root / NPM_INPUTS[0] / "@tauri-apps/cli/tauri.js"
    inputs.use(run, "node", cli, "build", "--no-sign", "--bundles", "app", "--config", str(overlay), "--", "--locked",
               cwd=source.root / "apps/client", env=env)
    app = target / "release/bundle/macos" / APP
    inputs.use(validate_bundle, app, overlay)
    built_payload = mac_payload_entries(app)
    for path, _ in reviewed_entries(app):
        flags = path.lstat().st_flags
        if flags & stat.UF_IMMUTABLE:
            set_input_flags(path, flags & ~stat.UF_IMMUTABLE)
    package_helper = source.outputs / "package-helper"
    shutil.copy(helper, package_helper)
    inputs.use(package_reviewed_assets, app, package_helper, tools)
    payload = mac_payload_entries(app)
    require(all(entry in payload and payload[entry][1] == digest for entry, (_, digest) in built_payload.items()),
            "Mac build payload changed during packaging")
    match_hash(payload[Path("Contents/Helpers/w4-review-helper")][1], sha256(helper), 32, "packaged review helper")
    match_hash(payload[Path("Contents/Resources/host-agent")][1], agent_digest, 32, "packaged Mac host agent")
    return app, payload


def mac_payload_entries(root):
    return {entry.relative_to(root): (mode, sha256(entry) if stat.S_ISREG(mode) else None)
            for entry, mode in reviewed_entries(root)}


def mac_signature_extent(signed):
    invalid = "Invalid embedded Mac signature extent"
    require(len(signed) >= 32, invalid)
    magic, cpu, _, kind, count, size, _, _ = struct.unpack_from("<8I", signed)
    require((magic, cpu, kind) == (0xfeedfacf, 0x0100000c, 2), "Expected a thin arm64 Mac executable")
    end = 32 + size
    require(end <= len(signed) and count <= size // 8, invalid)
    offset = 32
    signature = None
    for _ in range(count):
        require(offset + 8 <= end, invalid)
        command, length = struct.unpack_from("<2I", signed, offset)
        require(8 <= length <= end - offset and length % 8 == 0, invalid)
        if command == 0x1d:
            require(length == 16 and signature is None, invalid)
            signature = struct.unpack_from("<2I", signed, offset + 8)
        offset += length
    require(offset == end and signature is not None, invalid)
    start, length = signature
    require(end <= start and length > 0 and length % 16 == 0 and start + length == len(signed), invalid)
    return start, length


def verify_mac_signing_payload(unsigned, signed, inputs):
    start, length = mac_signature_extent(signed)
    with tempfile.TemporaryDirectory(prefix="w4-mac-signing-payload-") as directory, ExitStack() as cleanup:
        comparison = ReleaseInputs(cleanup)
        original = Path(directory) / "original"
        channel = Path(directory) / "producer" / "output"
        allocated = Path(directory) / "allocated"
        original.write_bytes(unsigned)
        comparison.seal(original)
        channel.parent.mkdir(mode=0o700)
        os.mkfifo(channel, 0o600)
        comparison.retain(channel.parent, channel.parent.lstat())
        require(comparison.use(original.read_bytes) == unsigned, "Mac allocator input differs from verified executable")

        def allocate_and_retain():
            flags = os.O_NOFOLLOW | os.O_NONBLOCK
            with (os.fdopen(os.open(channel, os.O_RDONLY | flags), "rb") as reader,
                  ThreadPoolExecutor(max_workers=1) as drain):
                os.set_blocking(reader.fileno(), True)
                with os.fdopen(os.open(channel, os.O_WRONLY | flags), "wb"):
                    captured = drain.submit(reader.read)
                    run("/usr/bin/codesign_allocate", "-i", original, "-a", "arm64", str(length), "-o", channel)
                produced = captured.result()
            digest = hashlib.sha256(produced).digest()
            with allocated.open("xb") as retained:
                retained.write(produced)
                retained.flush()
                metadata = os.fstat(retained.fileno())
                require(single_regular_file(metadata) and metadata.st_uid == os.geteuid(),
                        f"Invalid Mac allocator output: {allocated}")
                comparison.retain(allocated, metadata)
            return digest

        produced_digest = inputs.use(comparison.use, allocate_and_retain)
        expected = comparison.use(allocated.read_bytes)
        require(hashlib.sha256(expected).digest() == produced_digest, f"Build input custody changed: {allocated}")
    require(mac_signature_extent(expected) == (start, length) and expected[:start] == signed[:start],
            "Mac executable payload changed during signing")


def sign_mac_release(path, signing_identity, inputs, recheck, *, identifier=None, bundle=None, expected=None):
    flags = ["--identifier", identifier] if identifier is not None else []
    root = bundle or path
    before = mac_payload_entries(root)
    require(expected is None or before == expected, "Mac payload changed before signing")
    executable = bundle_executable(path)[0] if identifier is None else path
    relative = executable.relative_to(root)
    unsigned = executable.read_bytes()
    match_hash(hashlib.sha256(unsigned).hexdigest(), before[relative][1], 32, "Mac signing input")
    identities = {entry: input_identity(entry.lstat()) for entry, _ in reviewed_entries(root)}
    recheck()
    require(identities == {entry: input_identity(entry.lstat()) for entry, _ in reviewed_entries(root)}
            and before == mac_payload_entries(root),
            "Mac signing input changed during authorization")
    inputs.use(subprocess.run, ["/usr/bin/codesign", "--force", "--options", "runtime", "--timestamp",
                                *flags, "--sign", signing_identity, path], check=True, umask=0o022, timeout=3600)
    after = mac_payload_entries(root)
    require(relative in after and before[relative][0] == after[relative][0],
            "Mac executable mode changed during signing")
    allowed = {relative}
    if identifier is None:
        signature = Path("Contents/_CodeSignature")
        resources = signature / "CodeResources"
        require(stat.S_ISDIR(after.get(signature, (0, None))[0])
                and stat.S_ISREG(after.get(resources, (0, None))[0]), "Missing Mac bundle resource seal")
        allowed.update((signature, resources))
    require({entry: record for entry, record in before.items() if entry not in allowed}
            == {entry: record for entry, record in after.items() if entry not in allowed},
            "Mac bundle payload changed during signing")
    signed = executable.read_bytes()
    match_hash(hashlib.sha256(signed).hexdigest(), after[relative][1], 32, "Mac signing output")
    verify_mac_signing_payload(unsigned, signed, inputs)
    return after


def phone_signing_project(generated, project, info_override, version, inputs):
    require(not any(project.iterdir()), "Expected a fresh iOS signing project")
    for path, mode in reviewed_entries(generated):
        destination = project / path.relative_to(generated)
        if path == generated:
            continue
        if stat.S_ISDIR(mode):
            destination.mkdir()
        else:
            shutil.copy(path, destination)
    inputs.verify()

    projects = list(project.glob("*.xcodeproj"))
    require(len(projects) == 1, "Expected one generated Xcode project")
    xcodeproj = projects[0]
    scheme = xcodeproj.stem + "_iOS"
    require(single_regular_file((xcodeproj / "xcshareddata/xcschemes" / f"{scheme}.xcscheme").lstat()),
            "Expected the generated iOS scheme")
    project_file = xcodeproj / "project.pbxproj"
    config = project_file.read_text(encoding="utf-8")
    phase = (r'(?m)^([ \t]*name = "Build Rust Code";\n'
             r'(?:(?![ \t]*\};$)[^\n]*\n)*?[ \t]*shellScript = )("(?:[^"\\\n]|\\.)*");$')
    matches = list(re.finditer(phase, config))
    require(len(matches) == 1 and "ios xcode-script" in matches[0][2], "Unexpected generated iOS Rust build phase")
    require("libapp.a" in config, "Unexpected generated iOS static library reference")
    command = '/bin/test -s "$SRCROOT/Externals/arm64/release/libapp.a"'
    project_file.write_text(re.sub(phase, lambda match: match[1] + json.dumps(command) + ";", config), encoding="utf-8")

    info_path = project / scheme / "Info.plist"
    info = plistlib.loads(info_path.read_bytes())
    info.update(plistlib.loads(info_override.read_bytes()))
    info["CFBundleVersion"] = version
    info_path.write_bytes(plistlib.dumps(info))
    return xcodeproj, scheme


def run_xcode(inputs, *args, readonly, cwd, env):
    paths = " ".join(f"(subpath {json.dumps(str(path), ensure_ascii=False)})" for path in readonly)
    profile = f"(version 1) (allow default) (deny file-write* {paths})"
    inputs.use(run, "/usr/bin/sandbox-exec", "-p", profile, "/usr/bin/xcodebuild", *args, cwd=cwd, env=env)


def build_phone(source, inputs, version, team, tools, custody, recheck):
    ios = source.root / TAURI_SOURCE
    project = source.root / IOS_PROJECT
    require(not any(project.iterdir()), "Expected a fresh generated iOS project")
    target = source.outputs / "ios-target"
    env = release_build_environment(tools, target)
    env["APPLE_DEVELOPMENT_TEAM"] = team
    cli = source.root / NPM_INPUTS[0] / "@tauri-apps/cli/tauri.js"
    inputs.use(run, "node", cli, "ios", "init", "--skip-targets-install", "--ci", cwd=ios, env=env)
    custody["ios_generated_project_sha256"] = inputs.seal(project)
    recheck()

    sdk = inputs.use(output, "/usr/bin/xcrun", "--sdk", "iphoneos", "--show-sdk-path").decode().strip()
    config = load(source.root / TAURI_CONFIG_SOURCE)
    env.update(SDKROOT=sdk, IPHONEOS_DEPLOYMENT_TARGET=config["bundle"]["iOS"].get("minimumSystemVersion", "15.0"),
               TAURI_IOS_PROJECT_PATH=str(project))
    features = ["tauri/custom-protocol", *(config.get("build", {}).get("features") or ())]
    inputs.use(run, "cargo", "build", "--locked", "--release", "--lib", "-p", "remote-sessions-client",
               "--target", "aarch64-apple-ios", "--features", ",".join(features), cwd=ios, env=env)
    library = target / "aarch64-apple-ios/release/libremote_sessions_client.a"
    signing_project = source.root / IOS_SIGNING_PROJECT
    staged_library = signing_project / "Externals/arm64/release/libapp.a"
    with os.fdopen(os.open(library, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK), "rb") as built:
        metadata = os.fstat(built.fileno())
        require(stat.S_ISREG(metadata.st_mode) and metadata.st_uid == os.geteuid() and metadata.st_size > 0,
                "Invalid iOS static library build output")
        print(f"W4_IPHONE_CARGO_ARCHIVE_LINK_COUNT={metadata.st_nlink}", flush=True)
        print(f"W4_IPHONE_CARGO_ARCHIVE_SIZE_BYTES={metadata.st_size}", flush=True)
        library_digest = hashlib.file_digest(built, "sha256").hexdigest()
        built.seek(0)
        xcodeproj, scheme = phone_signing_project(project, signing_project, ios / "Info.ios.plist", version, inputs)
        staged_library.parent.mkdir(parents=True, exist_ok=True)
        with os.fdopen(os.open(staged_library, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600), "wb") as staged:
            shutil.copyfileobj(built, staged)
        require(input_identity(library.lstat()) == input_identity(metadata), "iOS static library build output changed")
    custody["ios_signing_project_sha256"] = inputs.seal(signing_project)
    match_hash(sha256(staged_library), library_digest, 32, "Staged iOS static library SHA-256")

    xcode = inputs.use(output, "/usr/bin/xcodebuild", "-version").decode()
    release = re.match(r"Xcode (\d+)\.(\d+)", xcode)
    require(release is not None, "Could not determine the Xcode version")
    method = "debugging" if tuple(map(int, release.groups())) >= (15, 4) else "development"
    options = source.outputs / "ExportOptions.plist"
    options.write_bytes(plistlib.dumps({"method": method, "signingStyle": "automatic", "teamID": team}))
    inputs.seal(options)
    custody["ios_export_options_sha256"] = sha256(options)
    xcarchive = source.outputs / "phone.xcarchive"
    recheck()
    run_xcode(inputs, "archive", "-project", xcodeproj, "-scheme", scheme, "-configuration", "release",
              "-destination", "generic/platform=iOS", "-derivedDataPath", source.outputs / "ios-derived-data",
              "-archivePath", xcarchive, "-allowProvisioningUpdates", f"DEVELOPMENT_TEAM={team}",
              readonly=(source.root,), cwd=signing_project, env=env)
    custody["ios_archive_sha256"] = inputs.seal(xcarchive, link_roots=(xcarchive,), immutable_contents=False)
    exported = source.outputs / "ios-export"
    recheck()
    run_xcode(inputs, "-exportArchive", "-archivePath", xcarchive, "-exportOptionsPlist", options,
              "-exportPath", exported, "-allowProvisioningUpdates", readonly=(source.root, xcarchive, options),
              cwd=source.outputs, env=env)
    archives = list(exported.glob("*.ipa"))
    require(len(archives) == 1, "Expected one signed physical-device IPA")
    archive = archives[0]
    require(single_regular_file(archive.lstat()) and archive.resolve(strict=True) == archive, "Invalid signed iPhone IPA")
    digest = sha256(archive)
    payload = source.outputs / "phone-payload"
    payload.mkdir()
    run("/usr/bin/ditto", "-x", "-k", archive, payload)
    apps = list((payload / "Payload").glob("*.app"))
    require(len(apps) == 1, "Expected one signed iPhone app in the staged IPA")
    app = apps[0]
    verify_code(app, deep=True, requirement=apple_requirement(BUNDLE, team))
    identity = {**bundle_identity(app, phone=True), **sign_info(app)}
    exact(identity, "bundle_id", BUNDLE)
    exact(identity, "bundle_version", version)
    exact(identity, "team", team)
    require(output("/usr/libexec/PlistBuddy", "-c", "Print :NSLocalNetworkUsageDescription",
                   app / "Info.plist").decode().strip() == PURPOSE,
            "Signed iPhone app has the wrong local network purpose")
    match_hash(sha256(archive), digest, 32, "verified iPhone IPA")
    return archive, {**identity, "artifact_sha256": digest}


def retained_release_authority():
    script = RELEASE_KIT / "scripts/w4_wifi_trial.py"
    require(Path(__file__).absolute() == script and sys.flags.isolated and sys.flags.no_site,
            "Run from the administrator's release kit with isolated Python (-I -S)")
    authority = RELEASE_KIT / "w4-release-authority"
    for path in reversed(script.parents):
        retained_entry(path, directory=True)
    for path in (script, script.with_name("build_installed_mac.py"), authority):
        retained_entry(path, directory=False)
    return authority


def release_staging_directory(path):
    require(path.is_absolute() and path.resolve(strict=True) == path,
            "Use a canonical absolute release staging directory")
    for ancestor in reversed(path.parents):
        retained_entry(ancestor, directory=True)
    return private_directory(path)


def authorize_live_review(authority, settings):
    kit = authority.parent
    result = subprocess.run([authority], input=json.dumps(settings).encode(), cwd=kit,
                            env=env_for(kit / "W4Verifier"), stdout=subprocess.PIPE, timeout=90)
    require(result.returncode == 0, "External live review authority rejected the request")
    require(len(result.stdout) <= RELEASE_AUTHORIZATION_LIMIT, "External live review authorization exceeds its bound")
    try:
        return decode(result.stdout)
    except ValueError as error:
        raise Hold("Invalid external live review authorization") from error


def stage_release(args):
    require(sys.platform == "darwin" and os.uname().machine == "arm64", "Use the arm64 Mac release host")
    authority = retained_release_authority()
    team = string(args.team, "release team", r"[A-Z0-9]{10}")
    verifier_install_sha256 = hexadecimal(args.expected_verifier_install_sha256, 32,
                                          "release-authorized verifier installation SHA-256").hex()
    expected_ledger_digest = hexadecimal(args.expected_build_number_ledger_sha256, 32,
                                         "release-authorized build number ledger SHA-256").hex()
    positive(args.reviewer_id, "authorized independent reviewer user ID")
    staging = release_staging_directory(args.staging_dir)
    ledger = home_directory() / BUILD_NUMBER_LEDGER
    worktree = args.release_worktree.resolve(strict=True)
    require(staging != worktree and worktree not in staging.parents,
            "Use a private staging directory outside the candidate checkout")
    tools = authority.parent / "W4Verifier"
    tool_digests = retained_release_tools(tools, verifier_install_sha256)

    with tempfile.TemporaryDirectory(prefix="w4-release-", dir=staging) as temporary, ExitStack() as cleanup:
        scratch = Path(temporary)
        inputs = ReleaseInputs(cleanup)
        source, graph, archive, w3_commit = live_source(worktree, tools)
        w3 = validated_w3(args.w3_evidence, args.w3_evidence_sha256, args.w3_build_record)
        require(git(worktree, env_for(tools), "rev-parse", f"{w3['revision']}^{{tree}}").decode().strip()
                == w3["tree"], "W3 evidence tree does not match the observed revision")
        git(worktree, env_for(tools), "merge-base", "--is-ancestor", w3_commit, w3["revision"])
        git(worktree, env_for(tools), "merge-base", "--is-ancestor", w3["revision"], source["base"])

        release_source = None
        build = None
        ledger_digest = None
        custody = {}
        settings = {"source": source, "review": None, "team": team, "reviewer_id": args.reviewer_id,
                    "worktree": str(worktree), "graph": str(graph), "tools": tool_digests,
                    "expected_verifier_install_sha256": verifier_install_sha256}

        def snapshot():
            actual, actual_graph, _, actual_w3 = live_source(worktree, tools)
            require(actual_graph == graph and actual_w3 == w3_commit, "Canonical graph or landed service base changed")
            if release_source is not None:
                release_source.verify()
                inputs.verify()
            return actual

        def authenticate(actual):
            require(actual == source, "The reviewed archive became stale")
            return authorize_live_review(authority, settings)

        def prepare_preflight(review):
            nonlocal release_source, build, ledger_digest
            release_source = ReleaseSource(scratch, archive, review["archive_sha256"])
            build, ledger_digest = reserve_build_number(ledger, expected_ledger_digest)
            print(f"W4_RESERVED_IPHONE_BUILD_NUMBER={build}", flush=True)
            print(f"W4_IPHONE_BUILD_NUMBER_LEDGER_SHA256={ledger_digest}", flush=True)
            release_source.configure_phone(build, team)
            preflight_tools = release_source.outputs.with_name("W4Verifier")
            shutil.copytree(tools, preflight_tools)
            require({path.relative_to(preflight_tools).as_posix(): sha256(path)
                     for path, mode in reviewed_entries(preflight_tools) if stat.S_ISREG(mode)} == tool_digests,
                    "Candidate preflight tool copy differs from the release kit")
            release_source.protect(inputs)
            preflight = build_swift(release_source.root, release_source.outputs, "preflight",
                                    {**settings, "review": review}, mode="W4_PREFLIGHT", inputs=inputs)
            inputs.seal(preflight)
            return lambda: decode(inputs.use(output, preflight, cwd=scratch, env=env_for(preflight_tools), timeout=90))

        def candidates(review, recheck):
            extracted = release_source.root
            run("/usr/bin/xcodebuild", "-version")
            run("/usr/bin/xcrun", "--sdk", "iphoneos", "--show-sdk-path")
            installed = output("rustup", "target", "list", "--installed", cwd=extracted).decode().splitlines()
            require("aarch64-apple-ios" in installed, "Missing Apple iOS arm64 Rust target")
            require(output("node", "--version").startswith(b"v24."), "Use Node 24 for the locked product build")
            recheck()
            signer = build_swift(extracted, release_source.outputs, "candidate-signer", mode="W4_BINDING_SIGNER",
                                 inputs=inputs)
            inputs.seal(signer)
            recheck()
            with candidate_signer(signer) as (public_key, sign):
                helper = build_swift(extracted, release_source.outputs, "w4-review-helper", {
                    **settings, "review": review, "candidate_binding_public_key": public_key,
                }, inputs=inputs)
                signed_helper = sign_mac_release(helper, args.mac_signing_identity, inputs, recheck, identifier=HELPER)
                inputs.seal(helper)
                require(mac_payload_entries(helper) == signed_helper, "Signed Mac review helper changed")
                helper_signature = sign_info(helper)
                exact(helper_signature, "team", team)
                exact(helper_signature, "identifier", HELPER)
                requirement = apple_requirement(HELPER, team, helper_signature["cdhash"])
                verify_code(helper, requirement=requirement)

                recheck()
                npm_env = release_build_environment(tools, release_source.outputs / "mac-target")
                inputs.use(run, "npm", "ci", cwd=extracted, env=npm_env)
                modules = tuple(extracted / path for path in NPM_INPUTS)
                custody["npm_dependencies_sha256"] = {
                    path.as_posix(): inputs.seal(root, link_roots=modules, link_destinations=(extracted / "apps/client",))
                    for path, root in zip(NPM_INPUTS, modules, strict=True)
                }
                custody["frontend_sha256"] = build_frontend(release_source, inputs, tools)
                recheck()
                app, payload = build_mac(release_source, inputs, review, helper, tools, requirement, custody, recheck)
                agent = app / "Contents/Resources/host-agent"
                payload = sign_mac_release(agent, args.mac_signing_identity, inputs, recheck,
                                           identifier=AGENT, bundle=app, expected=payload)
                payload = sign_mac_release(app, args.mac_signing_identity, inputs, recheck, expected=payload)
                mac_archive = release_source.outputs / "mac.zip"
                staged_app, mac_identity = archive_mac_app(app, mac_archive, team)
                require(mac_payload_entries(staged_app) == payload, "Archived Mac bundle differs from signing output")
                host = staged_app / "Contents/Resources/host-agent"
                verify_code(host, requirement=apple_requirement(AGENT, team))
                verify_code(staged_app / "Contents/Helpers/w4-review-helper", requirement=requirement)
                host_identity = {**sign_info(host), "executable_sha256": sha256(host)}
                exact(host_identity, "team", team)
                exact(host_identity, "identifier", AGENT)
                recheck()
                binding = inputs.use(sign, candidate_binding_payload(review, mac_identity))
            recheck()
            ipa, phone_identity = build_phone(release_source, inputs, build, team, tools, custody, recheck)
            phone_archive = release_source.outputs / "phone.ipa"
            shutil.copyfile(ipa, phone_archive)
            manifest = {"schema": 1, "review": review, "w3": {**w3, "integration_commit": w3_commit},
                        "installed_review_context": {key: settings[key] for key in (
                            "worktree", "graph", "reviewer_id", "tools", "expected_verifier_install_sha256")},
                        "mac": {**mac_identity, "host_agent": host_identity, "review_helper": helper_signature},
                        "phone": phone_identity}
            return manifest, binding

        (manifest, binding), authorization, recheck = reviewed_stage(
            snapshot, authenticate, prepare_preflight, candidates, args.reviewer_id)
        validate_manifest(manifest)
        destination = staging / ("candidate-" + manifest["phone"]["bundle_version"])
        pending = release_source.outputs / "candidate"
        pending.mkdir(mode=0o700)
        artifacts = {"mac.zip": manifest["mac"]["artifact_sha256"], "phone.ipa": manifest["phone"]["artifact_sha256"],
                     "source.tar": release_source.archive_sha256}
        for filename in artifacts:
            retained = pending / filename
            if filename == "source.tar":
                origin = release_source.archive
                shutil.copyfile(origin, retained)
            else:
                (release_source.outputs / filename).rename(retained)
            retained.chmod(0o600)
        mac = manifest["mac"]
        mac["candidate_binding_sha256"] = write_private(pending / CANDIDATE_BINDING_FILE, binding)
        digest = write_private(pending / "candidate.json", manifest)
        write_private(pending / "release-record.json", {
            "candidate_manifest_sha256": digest, "mac_artifact_sha256": mac["artifact_sha256"],
            "outer_app": mac["outer_app"],
            "candidate_binding_sha256": mac["candidate_binding_sha256"],
            "verifier_install_sha256": verifier_install_sha256,
            "iphone_build_number_reservation": {"bundle_version": build, "ledger_sha256": ledger_digest},
            "live_review_authorization": authorization,
            "source_custody": {"archive_sha256": release_source.archive_sha256,
                               "ios_config_sha256": release_source.phone_config_sha256, **custody},
        })
        require(not os.path.lexists(destination), "Candidate destination already exists")
        recheck()
        for filename, expected in artifacts.items():
            retained = pending / filename
            require(single_regular_file(retained.lstat()), f"Invalid retained {filename}")
            match_hash(sha256(retained), expected, 32, f"retained {filename}")
        inputs.verify()
        pending.rename(destination)
        print(f"W4_CANDIDATE={destination}")
        print(f"W4_CANDIDATE_MANIFEST_SHA256={digest}")


def validated_w3(report_path, digest, build_path):
    report = load_retained(report_path, digest, "retained W3 evidence")
    exact(report, "schema", 1)
    exact(report, "outcome", "PASS")
    exact(report, "hold", [])
    exact(report, "fail", [])
    events = field(report, "events")
    require(type(events) is list and type(field(report, "lifecycle")) is dict and report["lifecycle"],
            "Missing actual W3 installed events and lifecycle")
    names = [string(field(event, "event"), "W3 installed event") for event in events]
    require(len(names) == len(set(names)) and {"setup", "w1_open", "relaunch", "claude_code_open", "codex_open"}
            <= set(names), "Incomplete or ambiguous W3 installed events")
    tested = field(report, "tested_build")
    producer_digest = field(tested, "producer_sha256")
    build = load_retained(build_path, producer_digest, "W3 build record SHA-256")
    require(tested == {**build, "producer_sha256": producer_digest}, "W3 report and build record differ")
    source = field(build, "source")
    bundle = field(build, "bundle")
    exact(bundle, "bundle_id", BUNDLE)
    hexadecimal(field(bundle, "helper_sha256"), 32, "W3 packaged agent hash")
    hexadecimal(field(tested, "producer_sha256"), 32, "W3 producer digest")
    hexadecimal(field(source, "revision"), 20, "W3 tested revision")
    hexadecimal(field(source, "tree"), 20, "W3 tested tree")
    hexadecimal(digest, 32, "W3 installed report digest")
    return {"revision": source["revision"], "tree": source["tree"],
            "producer_sha256": tested["producer_sha256"], "evidence_sha256": digest}


def validate_app(record, expected):
    for key in APP_FIELDS[:3]:
        exact(record, key, string(field(expected, key), key))
    match_hash(field(record, "cdhash"), field(expected, "cdhash"), 20, "arm64 CDHash")


def validated_signing(signature, identifier):
    exact(signature, "identifier", identifier)
    string(field(signature, "team"), "Apple signing team", r"[A-Z0-9]{10}")
    hexadecimal(field(signature, "cdhash"), 20, "arm64 CDHash")


def validate_manifest(manifest):
    exact(manifest, "schema", 1)
    reviewed_tuple(field(manifest, "review"))
    w3 = field(manifest, "w3")
    for key in ("revision", "tree", "integration_commit"):
        hexadecimal(field(w3, key), 20, key)
    for key in ("producer_sha256", "evidence_sha256"):
        hexadecimal(field(w3, key), 32, key)
    mac = field(manifest, "mac")
    phone = field(manifest, "phone")
    for item in (mac, phone):
        exact(item, "bundle_id", BUNDLE)
        string(field(item, "bundle_version"), "bundle version", r"[0-9]+(?:\.[0-9]+){0,2}")
        hexadecimal(field(item, "artifact_sha256"), 32, "staged artifact SHA-256")
    validated_signing(phone, BUNDLE)
    phone_executable_name(field(phone, "executable"))
    outer = field(mac, "outer_app")
    validated_signing(outer, BUNDLE)
    hexadecimal(field(outer, "executable_sha256"), 32, "outer Mac app signed executable SHA-256")
    host = field(mac, "host_agent")
    validated_signing(host, AGENT)
    hexadecimal(field(host, "executable_sha256"), 32, "staged agent executable SHA-256")
    helper = field(mac, "review_helper")
    validated_signing(helper, HELPER)
    exact(phone, "team", host["team"])
    exact(helper, "team", host["team"])
    exact(outer, "team", host["team"])


def load_candidate_manifest(path, expected):
    manifest = load_retained(path, expected, "retained manifest SHA-256")
    validate_manifest(manifest)
    return manifest


def retained_manifest(path, expected, mac_candidate):
    manifest = load_candidate_manifest(path, expected)
    match_hash(sha256(mac_candidate), manifest["mac"]["artifact_sha256"], 32, "staged Mac artifact SHA-256")
    return manifest


def verify_handoff(args):
    require(hasattr(os, "chflags"), "Handoff requires macOS immutable file flags")
    directory = private_directory(args.candidate_manifest.parent)
    string(str(directory), "canonical candidate directory")
    path = directory / args.candidate_manifest.name
    with ExitStack() as cleanup:
        inputs = ReleaseInputs(cleanup, label="Received candidate")
        metadata = directory.lstat()
        require(stat.S_ISDIR(metadata.st_mode) and metadata.st_uid == os.geteuid()
                and stat.S_IMODE(metadata.st_mode) == 0o700, "Invalid received candidate directory")
        inputs.retain(directory, metadata, allow_immutable=True)

        def protect_file(artifact):
            metadata = artifact.lstat()
            require(single_regular_file(metadata) and metadata.st_uid == os.geteuid()
                    and not metadata.st_mode & 0o022, f"Invalid received {artifact.name}")
            inputs.retain(artifact, metadata, allow_immutable=True)

        protect_file(path)
        manifest = load_candidate_manifest(path, args.expected_candidate_manifest_sha256)
        review = manifest["review"]
        artifacts = (
            ("source.tar", review["archive_sha256"], "reviewed source archive"),
            ("mac.zip", manifest["mac"]["artifact_sha256"], "staged Mac artifact"),
            ("phone.ipa", manifest["phone"]["artifact_sha256"], "staged iPhone artifact"),
        )
        for filename, digest, label in artifacts:
            artifact = directory / filename
            protect_file(artifact)
            match_hash(sha256(artifact), digest, 32, f"{label} SHA-256")
        protect_file(directory / CANDIDATE_BINDING_FILE)
        load_manifest_binding(path, manifest)

        context = field(manifest, "installed_review_context")
        worktree = Path(string(field(context, "worktree"), "signed release worktree"))
        graph = Path(string(field(context, "graph"), "signed review graph"))
        require(worktree.is_absolute() and graph.is_absolute(), "Invalid signed review paths")
        require(args.release_worktree.resolve(strict=True) == worktree,
                "Destination checkout differs from the signed review worktree")
        reviewer_id = positive(field(context, "reviewer_id"), "authorized independent reviewer user ID")
        source = {key: review[key] for key in SOURCE_KEYS}
        settings = {"source": source, "review": review, "team": manifest["mac"]["outer_app"]["team"],
                    "worktree": str(worktree), "graph": str(graph), "reviewer_id": reviewer_id,
                    "tools": field(context, "tools"),
                    "expected_verifier_install_sha256": field(context, "expected_verifier_install_sha256")}
        authority = retained_release_authority()
        authorization = inputs.use(authorize_live_review, authority, settings)
        validate_live_authorization(authorization, source, reviewer_id)
        exact(authorization, "review", review)
        require_current_approval(authorization)
        inputs.verify()
        cleanup.pop_all()
    print("W4 Wi-Fi trial handoff: PASS")
    print(f"W4_VERIFIED_CANDIDATE={directory}")
    print(f"W4_SOURCE_ARCHIVE_SHA256={review['archive_sha256']}")
    print(f"W4_IPHONE_BUNDLE_VERSION={manifest['phone']['bundle_version']}")


PID_SOURCE = f"launchctl print gui/<uid>/{SERVICE}"
PROCESS_PROVENANCE = {
    "pid_method": PID_SOURCE,
    "start_method": "proc_pidinfo PROC_PIDTBSDINFO",
    "executable_method": "proc_pidpath",
    "kernel_method": "csops CS_OPS_CDHASH",
    "signature_method": "codesign --verify --strict; codesign --display --verbose=4 --arch arm64",
    "bundle_signature_method": "codesign --verify --deep --strict",
    "outer_app_identity_method": "codesign --display --verbose=4 --arch arm64; SHA-256 of signed main executable",
}


def process_key(record):
    return (positive(field(record, "pid"), "installed PID"),
            positive(field(record, "process_start"), "installed process start"))


def validate_mac_identity(record, mac):
    host = mac["host_agent"]
    exact(record, "source", "installed_launchd")
    exact(record, "service_label", SERVICE)
    validate_mac_app(record, mac)
    exact(record, "identifier", host["identifier"])
    exact(record, "team", host["team"])
    exact(record, "architecture", "arm64")
    exact(record, "executable_locator", f"helpers/host-agent-{host['executable_sha256']}")
    exact(record, "provenance", PROCESS_PROVENANCE)
    passed(record, "bundle_signature_verified", "agent_signature_verified", "stable_process")
    match_hash(field(record, "kernel_cdhash"), host["cdhash"], 20, "running service kernel CDHash")
    match_hash(field(record, "cdhash"), host["cdhash"], 20, "installed executable arm64 CDHash")
    for key in ("executable_sha256", "packaged_executable_sha256"):
        match_hash(field(record, key), host["executable_sha256"], 32, key)
    match_hash(field(record, "mac_artifact_sha256"), mac["artifact_sha256"], 32, "staged Mac artifact")
    key = process_key(record)
    recheck = field(record, "recheck")
    require(process_key(recheck) == key, "Process changed during bind and identity capture")
    match_hash(field(recheck, "kernel_cdhash"), record["kernel_cdhash"], 20, "rechecked kernel CDHash")
    exact(recheck, "executable_locator", record["executable_locator"])
    return key


BEFORE_RESTART_BINDS = ("helper_enabled", "helper_terminated", "keychain_denied", "claude_before", "claude_enabled")
AFTER_RESTART_BINDS = ("claude_resumed", "claude_disabled", "codex_before", "codex_enabled", "codex_disabled")
BIND_STAGES = BEFORE_RESTART_BINDS + AFTER_RESTART_BINDS
ENABLED = {"helper_enabled", "claude_enabled", "claude_resumed", "codex_enabled"}
MAC_CAPTURE_ORDER = ("before_restart", *BEFORE_RESTART_BINDS, "after_restart", *AFTER_RESTART_BINDS)
MAC_EVENTS = {
    "before_restart": "initial_off",
    "helper_enabled": "enable",
    "helper_terminated": "helper_termination",
    "keychain_denied": "keychain_denial",
    "claude_before": "listener_off",
    "claude_enabled": "enable",
    "after_restart": "restart",
    "claude_resumed": "enable",
    "claude_disabled": "disable",
    "codex_before": "guard_replaced",
    "codex_enabled": "enable",
    "codex_disabled": "disable",
}
PRIVATE_IPV4 = re.compile(r"(?:10\.[0-9.]+|172\.(?:1[6-9]|2[0-9]|3[01])\.[0-9.]+|192\.168\.[0-9.]+)")
SOCKET_ID = re.compile(r"0x[0-9a-fA-F]{1,16}")
TCP_STATES = frozenset(("CLOSED", "LISTEN", "SYN_SENT", "SYN_RCVD", "ESTABLISHED", "CLOSE_WAIT",
                        "FIN_WAIT_1", "CLOSING", "LAST_ACK", "FIN_WAIT_2", "TIME_WAIT"))
OWNER_SOCKET_SUFFIX = f"/Library/Application Support/{BUNDLE}/run/agent.sock"
MAC_SAMPLE_ORDER = ("owner_status", "guard_output", "tcp_output", "collector_output",
                    "collector_recheck", "tcp_recheck", "guard_recheck", "owner_status_recheck")
GUARD_DENIAL_REPLY = {"result": "error", "message": "Review helper denied"}
GUARD_REFRESH_PREFIX = "Wi-Fi trial review guard refreshed for host PID "
KEYCHAIN_OBSERVATION_FILE = "keychain-denial.json"
KEYCHAIN_SOURCE = "installed_mac_native_host_static"
KEYCHAIN_EVENT_PREFIX = "Wi-Fi trial host-static native Keychain read: AccessDenied"
KEYCHAIN_EVENT = f"{KEYCHAIN_EVENT_PREFIX} (catalog=no_approved_phone)"


def endpoint(value):
    import ipaddress

    address, separator, port = string(value, "private IPv4 listener").partition(":")
    require(separator and PRIVATE_IPV4.fullmatch(address) and re.fullmatch(r"[1-9][0-9]{0,4}", port)
            and int(port) <= 65535, "Expected the selected private Wi-Fi address and port")
    return str(ipaddress.IPv4Address(address)) + ":" + port


def observer_id(record, key):
    identifier = string(field(record, key), key, r"[0-9a-f]{32}")
    require(identifier != "0" * 32, f"Invalid {key}")
    return identifier


def mac_capture_path(directory, stage):
    return directory / f"mac-{stage}.json"


def retained_mac_capture(directory, stage):
    try:
        path = private_path(mac_capture_path(directory.resolve(strict=True), stage), existing=True)
        data = read_evidence(path)
    except (OSError, ValueError) as error:
        raise Hold(f"Retained Mac collector output unavailable for {stage}") from error
    return decode(data), hashlib.sha256(data).hexdigest()


def retained_mac_prefix(directory):
    stages = tuple(stage for stage in MAC_CAPTURE_ORDER if os.path.lexists(mac_capture_path(directory, stage)))
    require(stages == MAC_CAPTURE_ORDER[:len(stages)], "Retained Mac collector sequence has a gap")
    return [retained_mac_capture(directory, stage) for stage in stages]


def mac_listener_state(record, mac):
    pid, start = process_key(record)
    listener_sample, listener_recheck = (field(record, key) for key in ("collector_output", "collector_recheck"))
    sockets = listeners_from_capture(listener_sample, pid)
    require(len(sockets) <= 1 and listeners_from_capture(listener_recheck, pid) == sockets,
            "Installed listener generation changed during capture")
    listener = sockets[0] if sockets else None
    tcp_generations = set()
    for key in ("tcp_output", "tcp_recheck"):
        tcp = tcp_sockets_from_capture(field(record, key), pid)
        require(tcp_listeners(tcp) == sockets,
                f"Installed TCP listening state does not match the filtered listener ({key})")
        tcp_generations.update(item["generation"] for item in tcp)
    exact(record, "listeners", [listener["endpoint"]] if listener else [])
    before, after = (field(record, key) for key in ("owner_status", "owner_status_recheck"))
    owner_socket = string(field(before, "socket_path"), "installed owner socket path")
    require(Path(owner_socket).is_absolute() and owner_socket.endswith(OWNER_SOCKET_SUFFIX),
            "Invalid installed owner socket path")
    for status in (before, after):
        exact(status, "peer_pid", pid)
        exact(status, "socket_path", owner_socket)
        exact(status, "endpoint", listener["endpoint"] if listener else None)
        issue = field(status, "issue")
        require(issue is None or type(issue) is str, "Invalid installed listener status")
    exact(after, "issue", before["issue"])
    helper = field(record, "helper_process")
    exact(record, "helper_recheck", helper)
    if helper is not None:
        helper_pid, helper_start = process_key(helper)
        require(helper_pid != pid and helper_start <= record["capture_end_unix_us"],
                "Invalid installed review helper process")
        match_hash(field(helper, "kernel_cdhash"), mac["review_helper"]["cdhash"], 20,
                   "running review helper kernel CDHash")
    guard_sample, guard_recheck = (field(record, key) for key in ("guard_output", "guard_recheck"))
    times = [record["capture_begin_ns"], *(
        positive(field(field(record, key), "observed_ns"), "Mac observation time") for key in MAC_SAMPLE_ORDER
    ), record["capture_end_ns"]]
    require(all(first < last for first, last in zip(times, times[1:])),
            "Native observations are out of order or outside the collector interval")
    guard, agent_sockets = review_channel_from_capture(guard_sample, pid, helper, owner_socket)
    rechecked_guard, rechecked_sockets = review_channel_from_capture(guard_recheck, pid, helper, owner_socket)
    require(guard == rechecked_guard, "Installed review guard channel changed during capture")
    state = {"pid": pid, "process_start": start, "kernel_cdhash": record["kernel_cdhash"],
             "capture_id": record["capture_id"], "listener": listener, "issue": after["issue"],
             "helper": helper, "guard": guard, "owner_socket": owner_socket, "observed_ns": after["observed_ns"]}
    return state, agent_sockets | rechecked_sockets, tcp_generations


def observed_mac_event(before, after, helper_exit, agent_sockets):
    listener, issue, guard = (after[key] for key in ("listener", "issue", "guard"))
    if before is None:
        if listener is None and issue is None and guard is None:
            return "initial_off"
    elif process_key(before) != process_key(after):
        if before["listener"] and listener is None and issue is None and guard is None:
            return "restart"
    elif (before["listener"] is None and listener and issue is None and guard
          and (before["guard"] is None or (before["guard"] == guard and before["helper"] == after["helper"]))):
        return "enable"
    elif before["listener"] and listener is None:
        if (issue == "pairing_unavailable" and before["guard"] and after["helper"] is None
                and before["guard"]["agent_socket"] not in agent_sockets
                and helper_exit == before["helper"]):
            return "helper_termination"
        if issue is None and guard and guard == before["guard"] and after["helper"] == before["helper"]:
            return "disable"
    elif before["listener"] is None and listener is None and guard:
        if issue == "key_store_unavailable" and before["issue"] != issue:
            return "keychain_denial"
        if (issue is None and before["issue"] is None and before["guard"] and before["guard"] != guard
                and process_key(before["helper"]) != process_key(after["helper"])
                and before["guard"]["agent_socket"] not in agent_sockets):
            return "guard_replaced"
        if (before["issue"] == "key_store_unavailable" and issue in (None, before["issue"])
                and before["guard"] == guard and before["helper"] == after["helper"]):
            return "listener_off"
    raise Hold("Missing or inconsistent installed listener or review helper transition")


def mac_event_anchor(record, previous, previous_digest, mac):
    before, _, previous_tcp = mac_listener_state(previous, mac) if previous is not None else (None, None, set())
    after, agent_sockets, tcp_generations = mac_listener_state(record, mac)
    if before is not None:
        exact(after, "owner_socket", before["owner_socket"])
    exit_sample = field(record, "helper_exit")
    exited_helper = None
    if exit_sample is not None:
        observed = positive(field(exit_sample, "observed_ns"), "helper exit observation time")
        require(after["observed_ns"] < observed < record["capture_end_ns"],
                "Helper exit observation is outside the collector interval")
        exited_helper = field(exit_sample, "process")
        require(before is not None and before["helper"] is not None and after["helper"] is None
                and exited_helper == before["helper"], "Helper exit belongs to a different process")
    event = observed_mac_event(before, after, exited_helper, agent_sockets)
    if event == "enable":
        require(after["listener"]["generation"] not in previous_tcp,
                "Installed process already owned the enabled listener generation")
    if event in ("disable", "helper_termination"):
        require(before["listener"]["generation"] not in tcp_generations,
                "Installed process still owns the preceding listener generation")
    if before is not None and after["guard"] and after["guard"] != before["guard"]:
        require(process_key(after["helper"])[1] >= previous["capture_end_unix_us"],
                "Observed review guard helper predates the preceding capture")
    return {"event": event, "capture_id": record["capture_id"], "previous_capture_sha256": previous_digest,
            "boot_session": record["boot_session"], "before": before, "after": after}


def guard_outcome_binding(record):
    return {"capture_id": record["capture_id"], "boot_session": record["boot_session"],
            "host_process": {key: record[key] for key in ("pid", "process_start", "kernel_cdhash")}}


def guard_refresh_window(record, previous):
    helper = field(record, "helper_process")
    require(previous is not None and previous["stage"] == "before_restart" and helper is not None,
            "Missing initial Mac capture or probe helper for the guard refresh")
    return (max(previous["capture_end_unix_us"], process_key(record)[1], process_key(helper)[1]),
            record["capture_begin_unix_us"])


def validate_guard_outcome(record, stage, previous, state):
    if stage == "before_restart":
        outcome = field(record, "guard_denial")
    elif stage == "helper_enabled":
        outcome = field(record, "guard_refresh")
    else:
        return
    for key, value in guard_outcome_binding(record).items():
        exact(outcome, key, value)
    observed = positive(field(outcome, "observed_ns"), "guard outcome observation time")
    first = record["collector_output"]["observed_ns"]
    require(first < observed < record["collector_recheck"]["observed_ns"],
            "Guard outcome was not collected between the installed Mac listener samples")
    if stage == "before_restart":
        require(state["helper"] is None, "A review helper was present during the denial probe")
        begin = positive(field(outcome, "begin_ns"), "guard denial probe start")
        require(first < begin < observed, "Guard denial request is outside the probe window")
        probe_pid = positive(field(outcome, "probe_pid"), "same-UID guard probe PID")
        require(probe_pid != record["pid"], "Guard denial probe belongs to the installed host")
        exact(outcome, "reply", GUARD_DENIAL_REPLY)
    else:
        exact(outcome, "helper_process", state["helper"])
        exact(outcome, "guard_channel", state["guard"])
        exact(outcome, "outcome", "refreshed")
        lower, upper = guard_refresh_window(record, previous)
        event_us = positive(field(outcome, "event_unix_us"), "guard refresh event time")
        require(lower < event_us < upper, "Native guard refresh is outside the probe helper window")


def validate_mac_capture(record, stage, index, previous, previous_digest, mac):
    require("transition_error" not in record, "Mac collector retained a failed transition observation")
    exact(record, "collector_sequence", index + 1)
    capture = observer_id(record, "capture_id")
    observer_id(record, "boot_session")
    begin = positive(field(record, "capture_begin_ns"), "collector monotonic start")
    end = positive(field(record, "capture_end_ns"), "collector monotonic finish")
    wall_begin = positive(field(record, "capture_begin_unix_us"), "collector wall start")
    wall_end = positive(field(record, "capture_end_unix_us"), "collector wall finish")
    require(begin < end and process_key(record)[1] <= wall_begin <= wall_end,
            "Collector capture interval does not cover the installed process")
    if previous is not None:
        exact(record, "boot_session", previous["boot_session"])
        require(previous["capture_end_ns"] < begin and previous["capture_end_unix_us"] <= wall_begin,
                "Collector observations overlap or are out of order")
    anchor = mac_event_anchor(record, previous, previous_digest, mac)
    if stage in MAC_PHONE_CHECKS:
        check = field(record, "phone_check")
        phone_begin = positive(field(check, "begin_ns"), "Mac iPhone process observation start")
        phone_end = positive(field(check, "end_ns"), "Mac iPhone process observation end")
        require(begin < phone_begin < phone_end < field(field(record, "owner_status"), "observed_ns"),
                "Mac iPhone process observation is outside its stage")
    if anchor["event"] == "restart":
        require(previous["pid"] != record["pid"] and previous["capture_end_unix_us"] < record["process_start"],
                "Installed service restart did not follow the preceding bind")
    require(json.dumps(field(record, "event_anchor"), sort_keys=True) == json.dumps(anchor, sort_keys=True),
            "Retained Mac event anchor mismatch")
    require(anchor["event"] == MAC_EVENTS[stage], f"Observed {anchor['event']} for {stage}")
    require(field(record, "stage") == stage, f"Observed {anchor['event']} at {stage}, received a different stage")
    validate_guard_outcome(record, stage, previous, anchor["after"])
    if stage == "claude_disabled":
        validate_listener_closure(record, previous, "Claude")
    return capture, anchor["after"]


def validate_mac_capture_chain(captures, mac):
    require(len(captures) <= len(MAC_CAPTURE_ORDER), "Too many retained Mac collector observations")
    seen, generations, guard_channels = set(), set(), set()
    previous, digest, previous_guard = None, None, None
    for index, (record, retained_digest) in enumerate(captures):
        stage = MAC_CAPTURE_ORDER[index]
        capture, state = validate_mac_capture(record, stage, index, previous, digest, mac)
        key = validate_mac_identity(record, mac)
        require(capture not in seen, "Reused Mac collector capture identity")
        seen.add(capture)
        listener = state["listener"]
        if listener:
            generation = (*key, listener["generation"])
            require(generation not in generations, "Reused installed listener generation")
            generations.add(generation)
        guard = state["guard"]
        channel = (*key, guard["agent_socket"], guard["helper_socket"]) if guard else None
        if channel and channel != previous_guard:
            require(channel not in guard_channels, "Reused retired review guard channel")
            guard_channels.add(channel)
        previous_guard = channel
        previous, digest = record, retained_digest


def validate_mac_samples(observations, mac, report, capture_directory, *, final_capture_digest):
    services = unique_records(field(observations, "services"), MAC_STAGES)
    pre, post = (process_key(services[stage]) for stage in MAC_STAGES)
    require(pre[0] != post[0] and pre[1] < post[1], "Installed Mac agent restart was not observed")
    exact(report, "mac_service_restart", {"before_pid": pre[0], "before_start": pre[1],
                                         "after_pid": post[0], "after_start": post[1]})
    for stage in MAC_STAGES:
        exact(services[stage], "listeners", [])
        exact(services[stage], "bind_method", "lsof installed PID TCP LISTEN")

    bindings = unique_records(field(observations, "binds"), BIND_STAGES)
    require([entry["stage"] for entry in observations["services"]] == list(MAC_STAGES)
            and [entry["stage"] for entry in observations["binds"]] == list(BIND_STAGES),
            "Mac observations are out of collector order")
    endpoints = field(report, "endpoints")
    require(isinstance(endpoints, dict) and set(endpoints) == ENABLED, "Incomplete owner bind record")
    for stage, bind in bindings.items():
        key = process_key(bind)
        require(key == (pre if stage in BEFORE_RESTART_BINDS else post),
                "Bind sampled a different service process")
        exact(bind, "bind_method", "lsof installed PID TCP LISTEN")
        exact(bind, "listeners", [endpoint(endpoints[stage])] if stage in ENABLED else [])
    entries = {**services, **bindings}
    captures = [retained_mac_capture(capture_directory, stage) for stage in MAC_CAPTURE_ORDER]
    for stage, (record, _) in zip(MAC_CAPTURE_ORDER, captures):
        require(json.dumps(record, sort_keys=True) == json.dumps(entries[stage], sort_keys=True),
                "Assembled observation differs from the retained collector output")
    validate_mac_capture_chain(captures, mac)
    match_hash(captures[-1][1], final_capture_digest, 32, "Independently retained final Mac capture SHA-256")
    return dict(zip(MAC_CAPTURE_ORDER, captures))


def keychain_event_window(bind, previous):
    exact(previous, "stage", "helper_terminated")
    exact(previous, "boot_session", bind["boot_session"])
    require(process_key(previous) == process_key(bind), "Installed process changed before Keychain denial")
    lower = max(previous["capture_end_unix_us"], process_key(bind["helper_process"])[1])
    upper = bind["capture_begin_unix_us"]
    require(lower < upper, "Missing native Keychain denial transition window")
    return lower, upper


def validate_keychain_observation(observation, bind, previous):
    require(type(observation) is dict and set(observation) == {
        "source", "native_error", "event_message", "pid", "process_start", "boot_session", "capture_id",
        "event_unix_us", "observed_ns",
    }, "Invalid redacted native Keychain observation")
    exact(observation, "source", KEYCHAIN_SOURCE)
    exact(observation, "native_error", "AccessDenied")
    exact(observation, "event_message", KEYCHAIN_EVENT)
    exact(observation, "boot_session", bind["boot_session"])
    exact(observation, "capture_id", bind["capture_id"])
    require(process_key(observation) == process_key(bind),
            "Native Keychain observation belongs to a different installed process")
    lower, upper = keychain_event_window(bind, previous)
    event_time = positive(field(observation, "event_unix_us"), "native Keychain event time")
    require(lower < event_time < upper, "Native Keychain event is outside the denial transition")
    observed = positive(field(observation, "observed_ns"), "native Keychain observation time")
    require(bind["collector_output"]["observed_ns"] < observed < bind["collector_recheck"]["observed_ns"],
            "Native Keychain event was not collected between the installed Mac listener samples")


def keychain_receipt_identity(path):
    metadata = path.lstat()
    return {"inode": metadata.st_ino, "mtime_ns": metadata.st_mtime_ns}


def validate_keychain_preapproval(bind):
    before, after = (field(bind, key) for key in ("owner_status", "owner_status_recheck"))
    require(owner_generation(before) == owner_generation(after), "Keychain denial owner generation changed")
    for status in (before, after):
        exact(status, "paired_phone_present", False)
        exact(status, "pairing_unconfirmed", False)
        exact(status, "pairing_catalog_confirmed", True)


def validate_keychain_denial(denial, observation_path, macs, capture_directory):
    bind, _ = macs["keychain_denied"]
    validate_keychain_preapproval(bind)
    exact(denial, "source", KEYCHAIN_SOURCE)
    exact(denial, "native_error", "AccessDenied")
    exact(denial, "before_trusted_approval", True)
    exact(denial, "metadata_rows", 0)
    exact(denial, "views", 0)
    exact(denial, "grants", 0)
    exact(denial, "listener_bound", False)
    require(observation_path is not None, "Missing retained native Keychain observation")
    digest = field(bind, "keychain_observation_sha256")
    match_hash(field(denial, "log_sha256"), digest, 32, "Mac-bound Keychain observation SHA-256")
    try:
        path = private_path(observation_path.absolute(), existing=True)
        require(path == capture_directory.resolve(strict=True) / KEYCHAIN_OBSERVATION_FILE,
                "Use the original Keychain observation in the Mac capture directory")
        observation = load_retained(path, digest, "redacted native Keychain observation SHA-256")
        file_identity = keychain_receipt_identity(path)
    except (OSError, ValueError) as error:
        raise Hold("Missing or invalid retained native Keychain observation") from error
    require(field(bind, "keychain_observation_file") == file_identity,
            "Retained native Keychain observation file was replaced or modified")
    require(process_key(denial) == process_key(bind), "Keychain denial report belongs to a different installed process")
    validate_keychain_observation(observation, bind, macs["helper_terminated"][0])


def validate_phone_samples(observations, phone, report, capture_directory, macs, expected_digest, phone_candidate,
                           *, mac_capture_directory=None):
    device = field(report, "phone")
    exact(device, "physical", True)
    for key in ("model", "ios_version"):
        string(field(device, key), key)
    alias = string(field(device, "device"), "redacted device alias", r"iphone-[0-9a-f]{24}")
    observations = unique_records(observations, PHONE_STAGES)
    directory = private_directory(capture_directory)
    mac_directory = private_directory(mac_capture_directory) if mac_capture_directory is not None else directory
    validated = {}
    for stage in reversed(PHONE_STAGES):
        retained, digest = load_phone_receipt(directory, stage, expected_digest)
        require(json.dumps(retained, sort_keys=True) == json.dumps(observations[stage], sort_keys=True),
                "Assembled iPhone observation differs from the original collector receipt")
        provenance = field(retained, "provenance")
        record = derive_phone_observation(directory, stage, phone, phone_candidate,
                                          field(retained, "xcode"), provenance,
                                          lambda suffix: read_phone_capture(directory, stage, suffix, retained),
                                          retained=retained)
        require(json.dumps(record, sort_keys=True) == json.dumps(retained, sort_keys=True),
                "Original iPhone collector receipt differs from the retained raw observations")
        exact(record, "device", alias)
        predecessor, successor = PHONE_MAC_WINDOWS[stage]
        validate_phone_event(record, macs[predecessor], macs[successor][0])
        validate_mac_phone_check(directory, macs[successor][0], record, digest, mac_directory=mac_directory)
        validated[stage] = record, digest, provenance["completed_unix_us"]
        expected_digest = provenance["previous_receipt_sha256"]
    require(expected_digest is None, "Unexpected iPhone receipt before the Claude stage")
    require(len({record["launch_identity"] for record, _, _ in validated.values()}) == len(PHONE_STAGES),
            "Reused iPhone collector event")
    for earlier, later in zip(PHONE_STAGES, PHONE_STAGES[1:]):
        require(validated[earlier][2] < phone_inventory_start(validated[later][0]),
                f"iPhone observations for {later} overlap or precede the previous stage")
    first = validated["claude"][0]
    after = validated["after_relaunch"][0]
    require(after["launch_pid"] != first["launch_pid"], "Phone app relaunch was not independently observed")
    exact(report, "iphone_app_restart", {"before": first["launch_identity"], "after": after["launch_identity"]})
    return validated


def attachment_path(directory, stage):
    return directory / f"attachment-{stage}.json"


def retained_attachment(directory, stage):
    try:
        path = private_path(attachment_path(directory, stage), existing=True)
        data = read_evidence(path)
    except (OSError, ValueError) as error:
        raise Hold(f"Missing or non-private attachment observation for {stage}") from error
    return decode(data), hashlib.sha256(data).hexdigest(), path.stat().st_mtime_ns // 1000


def seal_attachment_observations(directory, mac_capture):
    stage = mac_capture["stage"]
    boundary = attachment_cutoff(mac_capture)
    digests = {}
    for attachment_stage in ATTACHMENT_SEALS[stage]:
        _, digests[attachment_stage], written = retained_attachment(directory, attachment_stage)
        require(written < boundary, f"Late attachment observation for {attachment_stage}")
    return digests


def attachment_cutoff(capture):
    return capture["process_start"] if capture["stage"] == "after_restart" else capture["capture_begin_unix_us"]


def attachment_binding(phone_capture, mac_capture):
    phone, phone_digest, _ = phone_capture
    bind, bind_digest = mac_capture
    listener = bind["event_anchor"]["after"]["listener"]
    return {"phone_launch_identity": phone["launch_identity"], "phone_launch_pid": phone["launch_pid"],
            "phone_receipt_sha256": phone_digest, "mac_capture_sha256": bind_digest,
            "mac_pid": bind["pid"], "mac_process_start": bind["process_start"],
            "listener_generation": listener["generation"], "endpoint": listener["endpoint"]}


def validate_attachment_continuity(record, earlier):
    for previous, written in earlier:
        require(written < record["observed_unix_us"], "Attachment observations are out of order")
        for key in ("session_id", "runtime_id"):
            exact(record, key, observer_id(previous, key))
        for key in ("view_id", "attachment_epoch"):
            require(record[key] != observer_id(previous, key), f"Attachment reused {key}")


def validate_attachment_target(record, earlier):
    target = field(record, "mac_target")
    operation = observer_id(target, "operation_id")
    provider, _ = record["stage"].split("_", 1)
    exact(record, "mac_target", {"session_id": record["session_id"], "runtime_id": record["runtime_id"],
                                 "provider": provider, "operation_id": operation})
    for previous, _ in earlier:
        exact(previous, "mac_target", target)


def attachment_window(phone_time, bind, earlier):
    return max(phone_time, bind["capture_end_unix_us"], *(written for _, written in earlier))


def native_trial_connection_id(record):
    return string(field(record, "trial_connection_id"), "native trial connection ID",
                  r"[0-9a-f]{12}4[0-9a-f]{3}[89ab][0-9a-f]{15}")


def validate_native_attachment(record, bind, lower, earlier):
    native = field(record, "native_attachment")
    connection = field(record, "tcp_connection")
    require(type(native) is dict and set(native) == ATTACHMENT_NATIVE_FIELDS | {"boot_session", "event_unix_us", "pid"}
            and type(connection) is dict and set(connection) == {"socket_descriptor", "peer_port", "socket_generation"},
            "Invalid redacted native View observation")
    for key in (*ATTACHMENT_IDS, "endpoint"):
        exact(native, key, field(record, key))
    exact(native, "pid", bind["pid"])
    exact(native, "boot_session", bind["boot_session"])
    socket_generation = string(field(connection, "socket_generation"), "TCP connection generation", r"[0-9a-f]{16}")
    exact(native, "socket_generation", socket_generation)
    pid = bind["pid"]
    bind_samples = (tcp_sockets_from_capture(bind[key], pid)
                    for key in ("tcp_output", "tcp_recheck"))
    bind_generations = {item["generation"] for sample in bind_samples for item in sample}
    require(socket_generation not in {"0" * 16, *bind_generations},
            "Invalid TCP connection generation")
    for key in ("socket_descriptor", "peer_port"):
        exact(native, key, positive(field(connection, key), key))
    require(native["socket_descriptor"] != bind["event_anchor"]["after"]["listener"]["descriptor"]
            and native["peer_port"] <= 65535, "Native View does not belong to an accepted TCP connection")
    native_trial_connection_id(native)
    observer_id(native, "native_listener_generation")
    require(lower < positive(field(native, "event_unix_us"), "native View event time") <= record["observed_unix_us"],
            "Native View event is out of order with the signed launch, listener or attachment observations")
    validate_attachment_connections(record, earlier)


def validate_attachment_connections(record, earlier):
    native = record["native_attachment"]
    for previous, _ in earlier:
        old_native = previous["native_attachment"]
        require(native["trial_connection_id"] != old_native["trial_connection_id"],
                "Attachment reused the native connection")
        same_listener = previous["mac_capture_sha256"] == record["mac_capture_sha256"]
        require((native["native_listener_generation"] == old_native["native_listener_generation"]) == same_listener,
                "Native View belongs to a different listener generation")
        if same_listener:
            require(native["socket_generation"] != old_native["socket_generation"],
                    "Attachment reused the accepted TCP socket generation")


def validate_attachment_trust(record, lower, earlier):
    trust = field(record, "native_trust")
    require(type(trust) is dict and set(trust) == {"host", "phone"}, "Missing or unexpected native trust observations")
    host, phone = trust["host"], trust["phone"]
    require(type(host) is dict and set(host) == HOST_TRUST_FIELDS | {"pid", "event_unix_us", "boot_session"}
            and type(phone) is dict and set(phone) == PHONE_TRUST_FIELDS | {"pid", "event_unix_us"},
            "Invalid redacted native trust observation")
    view = record["native_attachment"]
    for event, pid, upper in ((host, record["mac_pid"], view["event_unix_us"]),
                              (phone, record["phone_launch_pid"], record["observed_unix_us"])):
        exact(event, "trial_connection_id", view["trial_connection_id"])
        exact(event, "pid", pid)
        require(lower < positive(field(event, "event_unix_us"), "native trust event time") <= upper,
                "Native trust event is outside its connection window")
    exact(host, "boot_session", view["boot_session"])
    for key in ATTACHMENT_IDS:
        exact(phone, key, record[key])
    approved_id = observer_id(host, "approved_phone_id")
    pin_id = string(phone["host_pin_sha256"], "redacted host pin SHA-256", r"[0-9a-f]{64}")
    require(pin_id != "0" * 64, "Invalid redacted host pin SHA-256")
    exact(host, "pin_status", phone["pin_status"])
    if record["stage"] in ("claude_initial", "codex_initial"):
        exact(host, "decision", "fresh_approval")
        exact(phone, "decision", "fresh_pairing")
        if record["stage"] == "codex_initial":
            exact(phone, "pin_status", "needs_host_pin")
        else:
            require(phone["pin_status"] in ("needs_host_pin", "pinned_match"), "Invalid original native pin status")
    else:
        exact(host, "decision", "existing_approval")
        exact(phone, "decision", "existing_pin")
        exact(phone, "pin_status", "pinned_match")
        original = field(next(iter(earlier))[0], "native_trust")
        exact(original["host"], "approved_phone_id", approved_id)
        exact(original["phone"], "host_pin_sha256", pin_id)


def validate_attachment_receipt(stage, record, written, phone, mac, earlier, ends_before):
    binding = attachment_binding(phone, mac)
    require(type(record) is dict and set(record) == {
        "stage", "observed_unix_us", "mac_target", "native_attachment", "native_trust",
        "tcp_connection", *ATTACHMENT_IDS, *binding,
    }, f"Unexpected fields in attachment observation for {stage}")
    for key in ATTACHMENT_IDS:
        observer_id(record, key)
    for key, value in {"stage": stage, **binding}.items():
        exact(record, key, value)
    observed = positive(record["observed_unix_us"], "attachment observation time")
    bind = mac[0]
    lower = attachment_window(phone[2], bind, earlier)
    require(lower < observed <= written < ends_before,
            f"Attachment observation for {stage} is out of order")
    validate_attachment_continuity(record, earlier)
    validate_attachment_target(record, earlier)
    validate_native_attachment(record, bind, lower, earlier)
    validate_attachment_trust(record, lower, earlier)


def load_attachment_sequence(directory, stages, phones, macs, observations, ends_before):
    digests = {}
    for stage in stages:
        phone_stage, bind_stage = ATTACHMENT_STAGES[stage]
        record, digests[stage], written = retained_attachment(directory, stage)
        validate_attachment_receipt(stage, record, written, phones[phone_stage], macs[bind_stage],
                                    observations.values(), ends_before)
        observations[stage] = record, written
    return digests


def validate_provider_attachments(journey, initial, reconnected):
    for key in ("session_id", "runtime_id"):
        exact(journey, key, initial[key])
        exact(journey, f"reconnected_{key}", reconnected[key])
    for key, suffix in (("view_id", "view"), ("attachment_epoch", "epoch")):
        exact(journey, f"initial_{suffix}", initial[key])
        exact(journey, f"reconnected_{suffix}", reconnected[key])


def validate_post_restart_attachment(attachment, claude, phones, macs, directory):
    observations = {}
    for seal_stage in ("after_restart", "claude_disabled"):
        seal = macs[seal_stage][0]
        digests = load_attachment_sequence(directory, ATTACHMENT_SEALS[seal_stage], phones, macs,
                                           observations, attachment_cutoff(seal))
        exact(seal, "attachment_sha256", digests)
    initial, _ = observations["claude_initial"]
    reconnected, _ = observations["claude_reconnected"]
    resumed, resumed_written = observations["claude_resumed"]
    require(resumed_written < phone_inventory_start(phones["codex"][0]),
            "Claude attachment and Codex inventory are out of order")
    validate_provider_attachments(claude, initial, reconnected)
    report_keys = (*ATTACHMENT_IDS, "phone_launch_identity", "mac_pid", "mac_process_start", "endpoint")
    require(type(attachment) is dict and set(attachment) == set(report_keys),
            "Unexpected or missing post-restart report fields")
    for key in report_keys:
        exact(attachment, key, resumed[key])
    return observations


def revocation_context(attachments):
    initial, _ = attachments["codex_initial"]
    reconnected, written = attachments["codex_reconnected"]
    peer = initial["native_trust"]["host"]["approved_phone_id"]
    exact(reconnected["native_trust"]["host"], "approved_phone_id", peer)
    return peer, written


def owner_generation(record, key="owner_generation"):
    generation = field(record, key)
    require(type(generation) is dict and set(generation) == {"instance", "revision"},
            "Invalid installed owner generation")
    instance = string(field(generation, "instance"), "owner instance",
                      r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}")
    revision = field(generation, "revision")
    require(uuid.UUID(instance).int != 0 and type(revision) is int and 0 <= revision < 2**64,
            "Invalid installed owner generation")
    return generation


def listener_closure(record):
    closure = field(record, "listener_closure")
    require(type(closure) is dict and set(closure) == {"listener_generation", "closed_generation"},
            "Invalid listener closure witness")
    for key in closure:
        owner_generation(closure, key)
    return closure


def validate_listener_closure(disabled, enabled, provider):
    prior_generation = owner_generation(enabled["owner_status"])
    require(owner_generation(enabled["owner_status_recheck"]) == prior_generation,
            "Enabled owner generation changed during capture")
    before, after = disabled["owner_status"], disabled["owner_status_recheck"]
    closure = listener_closure(before)
    require(closure["listener_generation"] == prior_generation,
            f"Listener closure does not match the enabled {provider} listener generation")
    closed_generation = closure["closed_generation"]
    exact(closed_generation, "instance", prior_generation["instance"])
    exact(closed_generation, "revision", prior_generation["revision"] + 1)
    current_generation = owner_generation(before)
    exact(current_generation, "instance", closed_generation["instance"])
    require(current_generation["revision"] >= closed_generation["revision"],
            "Closed owner revision predates the listener closure")
    require(owner_generation(after) == current_generation, "Closed owner generation changed during capture")
    require(listener_closure(after) == closure, "Listener closure changed during capture")
    for status in (before, after):
        exact(status, "endpoint", None)
    return closure


def validate_final_revocation(observation, final, enabled, attachments):
    require(type(observation) is dict and set(observation) == REVOCATION_FIELDS | {
        "source", "pid", "process_start", "boot_session", "capture_id", "event_unix_us", "observed_ns",
    }, "Invalid redacted native revocation observation")
    exact(observation, "source", REVOCATION_SOURCE)
    exact(observation, "disposition", "revoked")
    peer, lower = revocation_context(attachments)
    exact(observation, "approved_phone_id", peer)
    for key in ("pid", "process_start", "boot_session", "capture_id"):
        exact(observation, key, final[key])
    exact(final["event_anchor"], "event", "disable")
    exact(final["event_anchor"]["after"], "listener", None)
    closure = validate_listener_closure(final, enabled, "Codex")
    require(owner_generation(observation) == closure["closed_generation"], "Revocation owner_generation mismatch")
    require(listener_closure(observation) == closure, "Revocation listener closure mismatch")
    for status in (final["owner_status"], final["owner_status_recheck"]):
        exact(status, "pairing_unconfirmed", False)
        exact(status, "paired_phone_present", False)
    event_time = positive(field(observation, "event_unix_us"), "native revocation event time")
    require(lower < event_time < final["capture_begin_unix_us"],
            "Native revocation is outside the final Disable transition")
    observed = positive(field(observation, "observed_ns"), "native revocation observation time")
    require(final["collector_output"]["observed_ns"] < observed < final["collector_recheck"]["observed_ns"],
            "Native revocation was not collected between the installed Mac listener samples")


def codex_peer_retirement(final, attachments):
    pid = final["pid"]
    samples = {key: tcp_sockets_from_capture(field(final, key), pid)
               for key in ("tcp_output", "tcp_recheck")}
    retirement = {}
    for stage in ATTACHMENT_SEALS["codex_disabled"]:
        receipt, _ = field(attachments, stage)
        connection = field(receipt, "tcp_connection")
        for key, sockets in samples.items():
            for item in sockets:
                if item["generation"] != connection["socket_generation"]:
                    continue
                require(item["descriptor"] == connection["socket_descriptor"]
                        and item["local_endpoint"] == receipt["endpoint"]
                        and item["peer_port"] == connection["peer_port"] and item["state"] != "LISTEN",
                        f"Contradictory Codex TCP socket identity for {stage} in {key}")
                raise Hold(f"Codex TCP peer still present for {stage} in {key}")
        retirement[stage] = {"tcp_connection": connection, "samples": dict.fromkeys(samples, "absent")}
    return retirement


def validate_codex_attachments(journey, phones, macs, directory, claude_attachments):
    final = macs["codex_disabled"][0]
    observations = {}
    digests = load_attachment_sequence(directory, ATTACHMENT_SEALS["codex_disabled"], phones, macs,
                                       observations, attachment_cutoff(final))
    exact(final, "attachment_sha256", digests)
    for record, _ in observations.values():
        validate_attachment_connections(record, claude_attachments.values())
    validate_provider_attachments(journey, observations["codex_initial"][0], observations["codex_reconnected"][0])
    validate_final_revocation(field(final, "revocation"), final, macs["codex_enabled"][0], observations)
    retirement = codex_peer_retirement(final, observations)
    require(json.dumps(field(final, "codex_peer_retirement"), sort_keys=True) == json.dumps(retirement, sort_keys=True),
            "Retained Codex peer retirement comparison mismatch")


def source_lifecycle_binding(archive_digest, evidence_digest):
    archive = hexadecimal(archive_digest, 32, "reviewed source archive").hex()
    evidence = hexadecimal(evidence_digest, 32, "source lifecycle report").hex()
    binding = f"remote-sessions.w4-source-lifecycle.v1\n{archive}\n{evidence}\n"
    return hashlib.sha256(binding.encode("ascii")).hexdigest()


def validate_source_lifecycle(summary, archive_digest, path, expected_binding_digest):
    require(path is not None and expected_binding_digest, "Missing retained source lifecycle result or binding digest")
    exact(summary, "source", "disposable_archive_launchd_tmux")
    exact(summary, "command", "make check-runtime")
    exact(summary, "exit", 0)
    match_hash(field(summary, "archive_sha256"), archive_digest, 32, "source lifecycle archive")
    try:
        path = private_path(path, existing=True)
    except (OSError, ValueError) as error:
        raise Hold("Missing or non-private retained source lifecycle result") from error
    data = read_evidence(path)
    evidence_digest = hashlib.sha256(data).hexdigest()
    match_hash(source_lifecycle_binding(archive_digest, evidence_digest), expected_binding_digest, 32,
               "retained source lifecycle binding SHA-256")
    match_hash(field(summary, "evidence_sha256"), evidence_digest, 32, "source lifecycle report SHA-256")
    result = decode(data)
    exact(result, "platform", "darwin")
    string(field(result, "tmux"), "source lifecycle tmux version", r"tmux (?:next-)?[0-9][0-9A-Za-z.+_-]{0,63}")
    exact(result, "checks", list(SOURCE_LIFECYCLE_CHECKS))
    exact(result, "cleanup", SOURCE_LIFECYCLE_CLEANUP)


def validate_evidence(report, manifest, device_observations, mac_observations, keychain_observation,
                      mac_capture_directory, phone_capture_directory, phone_candidate, *, phone_receipt_digest,
                      final_mac_capture_digest, source_lifecycle_report, source_lifecycle_binding_digest):
    verify_phone_candidate(phone_candidate, manifest["phone"])
    exact(report, "schema", 1)
    exact(report, "review", manifest["review"])
    exact(report, "w3", manifest["w3"])
    exact(report, "artifacts", {"mac": manifest["mac"]["artifact_sha256"],
                               "phone": manifest["phone"]["artifact_sha256"]})
    exact(report, "local_network_purpose", PURPOSE)
    passed(report, "foreground_privacy_permission", "listener_disabled_after_each_run",
           "trial_pairing_revoked", "mac_local_use_after_revoke")
    validate_source_lifecycle(field(report, "source_lifecycle"), manifest["review"]["archive_sha256"],
                              source_lifecycle_report, source_lifecycle_binding_digest)
    helper = field(report, "signed_helper")
    validated_signing(helper, HELPER)
    exact(helper, "team", manifest["mac"]["review_helper"]["team"])
    match_hash(helper["cdhash"], manifest["mac"]["review_helper"]["cdhash"], 20, "installed helper arm64 CDHash")
    passed(helper, "same_uid_non_helper_denied", "fresh_activation", "refreshed", "termination_retired_guard",
           "termination_closed_listener", "termination_preserved_mac_view")
    recovery = field(report, "keychain_recovery")
    passed(recovery, "control_unclaimed")

    journeys = unique_records(field(report, "providers"), PROVIDERS)
    for key in ("session_id", "runtime_id"):
        require(len({observer_id(journey, key) for journey in journeys.values()})
                == len(PROVIDERS), f"Both providers used the same {key}")
    for provider, journey in journeys.items():
        exact(journey, "reconnected_session_id", journey["session_id"])
        exact(journey, "reconnected_runtime_id", journey["runtime_id"])
        require(observer_id(journey, "reconnected_view") != observer_id(journey, "initial_view")
                and observer_id(journey, "reconnected_epoch") != observer_id(journey, "initial_epoch"),
                "Reconnect did not create a fresh View and attachment epoch")
        exact(journey, "preapproval_metadata_rows", 0)
        exact(journey, "non_submitting_marker", "x")
        exact(journey, "marker_deliveries", 1)
        passed(journey, "selected_private_wifi", "reachable", "fingerprints_matched",
               "exact_connection_approved", "read_only_redraw", "deliberately_acquired_control",
               "mac_edit_after_disconnect", "mac_tmux_continued", "reconnect_redraw",
               "no_second_runtime", "no_input_replay", "no_automatic_control")
        if provider == "codex":
            passed(journey, "explicit_phone_repair")
    macs = validate_mac_samples(mac_observations, manifest["mac"], report, mac_capture_directory,
                                final_capture_digest=final_mac_capture_digest)
    validate_keychain_denial(field(report, "keychain_denial"), keychain_observation, macs, mac_capture_directory)
    phones = validate_phone_samples(device_observations, manifest["phone"], report,
                                    phone_capture_directory, macs, phone_receipt_digest, phone_candidate,
                                    mac_capture_directory=mac_capture_directory)
    claude_attachments = validate_post_restart_attachment(
        field(recovery, "post_restart_attachment"), journeys["claude"], phones, macs, mac_capture_directory)
    validate_codex_attachments(journeys["codex"], phones, macs, mac_capture_directory, claude_attachments)


class ProcBSDInfo(ctypes.Structure):
    _fields_ = [(name, ctypes.c_uint32) for name in (
        "flags", "status", "xstatus", "pid", "ppid", "uid", "gid", "ruid", "rgid", "svuid", "svgid", "rfu",
    )] + [("comm", ctypes.c_char * 16), ("name", ctypes.c_char * 32)] + [
        (name, ctypes.c_uint32) for name in ("nfiles", "pgid", "pjobc", "tdev", "tpgid", "nice")
    ] + [("start_sec", ctypes.c_uint64), ("start_usec", ctypes.c_uint64)]


def launchd_pid():
    job = output("/bin/launchctl", "print", f"gui/{os.getuid()}/{SERVICE}").decode()
    values = re.findall(r"^\s*pid = ([1-9][0-9]*)$", job, re.MULTILINE)
    require(len(values) == 1, "The installed launchd job has no unambiguous live PID")
    return int(values[0])


def process_identity(pid):
    lib = ctypes.CDLL("/usr/lib/libSystem.B.dylib", use_errno=True)
    lib.proc_pidinfo.argtypes = [ctypes.c_int, ctypes.c_int, ctypes.c_uint64, ctypes.c_void_p, ctypes.c_int]
    lib.proc_pidpath.argtypes = [ctypes.c_int, ctypes.c_void_p, ctypes.c_uint32]
    lib.csops.argtypes = [ctypes.c_int, ctypes.c_uint, ctypes.c_void_p, ctypes.c_size_t]
    info = ProcBSDInfo()
    size = ctypes.sizeof(info)
    require(lib.proc_pidinfo(pid, 3, 0, ctypes.byref(info), size) == size
            and info.pid == pid and info.uid == os.geteuid()
            and info.start_sec > 0 and info.start_usec < 1_000_000, "Live process start unavailable")
    path = ctypes.create_string_buffer(4096)
    require(lib.proc_pidpath(pid, path, len(path)) > 0, "Live process executable unavailable")
    cdhash = ctypes.create_string_buffer(20)
    require(lib.csops(pid, 5, cdhash, len(cdhash)) == 0, "Live kernel CDHash unavailable")
    return pid, info.start_sec * 1_000_000 + info.start_usec, Path(os.fsdecode(path.value)), cdhash.raw.hex()


def collect_sockets(pids, *selection, tcp_state=False):
    fields = ("-Ts", "-FpfdnT") if tcp_state else ("-Fpfdn",)
    result = subprocess.run(["/usr/sbin/lsof", "-nP", "-a", "-p", ",".join(map(str, pids)),
                             *selection, *fields], text=True, capture_output=True, timeout=15)
    return {"exit": result.returncode, "stdout": result.stdout, "stderr": result.stderr,
            "observed_ns": time.monotonic_ns()}


def sockets_from_capture(capture, pids, *, tcp_state=False):
    exact(capture, "stderr", "")
    status = field(capture, "exit")
    stdout = field(capture, "stdout")
    require(type(status) is int and status in (0, 1)
            and type(stdout) is str and len(stdout) <= 64 * 1024, "Invalid retained lsof output")
    if status == 1:
        require(not stdout, "Failed lsof observation reported sockets")
        return {}
    sections = re.split(r"^p([1-9][0-9]{0,9})\n", stdout, flags=re.MULTILINE)
    require(len(sections) > 1 and not sections[0], "Retained lsof output lacks process records")
    sockets = {}
    required_fields = {"d", "n", "T"} if tcp_state else {"d", "n"}
    stride = len(required_fields) + 1
    for pid_text, payload in zip(sections[1::2], sections[2::2]):
        pid = int(pid_text)
        require(pid in pids and pid not in sockets, "Unexpected or duplicate PID in retained lsof output")
        lines = payload.splitlines()
        require(lines and len(lines) % stride == 0, "Incomplete retained lsof socket record")
        descriptors = {}
        for offset in range(0, len(lines), stride):
            descriptor, *values = lines[offset:offset + stride]
            fields = {value[:1]: value[1:] for value in values}
            require(re.fullmatch(r"f[0-9]{1,10}", descriptor) and fields.keys() == required_fields,
                    "Invalid retained lsof socket fields")
            device = fields["d"]
            require(SOCKET_ID.fullmatch(device) and int(device, 16) != 0, "Invalid retained lsof socket identity")
            state = fields.get("T")
            if tcp_state:
                require(state.startswith("ST=") and state[3:] in TCP_STATES,
                        "Invalid retained lsof TCP state")
                state = state[3:]
            fd = int(descriptor[1:])
            require(fd not in descriptors, "Duplicate descriptor in retained lsof output")
            descriptors[fd] = (int(device, 16), fields["n"], state)
        sockets[pid] = descriptors
    return sockets


def observed_trial_endpoint(value):
    try:
        return endpoint(value)
    except ValueError:
        return None


def collect_tcp_sockets(pid, *, listeners_only=False):
    if listeners_only:
        raw = collect_sockets((pid,), "-iTCP", "-sTCP:LISTEN")
    else:
        raw = collect_sockets((pid,), "-iTCP", tcp_state=True)
    sockets = sockets_from_capture(raw, (pid,), tcp_state=not listeners_only).get(pid, {})
    redacted = []
    for descriptor, (device, name, state) in sockets.items():
        state = state or "LISTEN"
        local, peer_port = name, None
        if state != "LISTEN":
            local, _, peer = name.partition("->")
            peer_endpoint = observed_trial_endpoint(peer)
            if peer_endpoint is not None:
                peer_port = int(peer_endpoint.rsplit(":", 1)[1])
        redacted.append({"descriptor": descriptor, "generation": f"{device:016x}", "state": state,
                         "local_endpoint": observed_trial_endpoint(local), "peer_port": peer_port})
    return {"pid": pid, "observed_ns": raw["observed_ns"], "sockets": redacted}


def tcp_sockets_from_capture(capture, pid):
    require(type(capture) is dict and capture.keys() == {"pid", "observed_ns", "sockets"},
            "Invalid retained TCP observation fields")
    exact(capture, "pid", pid)
    positive(capture["observed_ns"], "TCP observation time")
    sockets = capture["sockets"]
    require(type(sockets) is list, "Invalid retained TCP socket list")
    descriptors = set()
    for item in sockets:
        require(type(item) is dict and item.keys() == {"descriptor", "generation", "state",
                                                       "local_endpoint", "peer_port"},
                "Invalid retained TCP socket fields")
        descriptor = item["descriptor"]
        require(type(descriptor) is int and 0 <= descriptor <= 9_999_999_999 and descriptor not in descriptors,
                "Invalid or duplicate retained TCP descriptor")
        descriptors.add(descriptor)
        require(string(item["generation"], "retained TCP generation", r"[0-9a-f]{16}") != "0" * 16,
                "Invalid retained TCP generation")
        state, local, port = (item[key] for key in ("state", "local_endpoint", "peer_port"))
        require(type(state) is str and state in TCP_STATES, "Invalid retained TCP state")
        require(local is None or (type(local) is str and observed_trial_endpoint(local) == local),
                "Invalid retained TCP local endpoint")
        require(port is None or (state != "LISTEN" and type(port) is int and 0 < port <= 65535),
                "Invalid retained TCP peer port")
    return sorted(sockets, key=lambda item: item["descriptor"])


def tcp_listeners(sockets):
    return [{"endpoint": item["local_endpoint"], "generation": item["generation"], "descriptor": item["descriptor"]}
            for item in sockets if item["state"] == "LISTEN"]


def listeners_from_capture(capture, pid):
    sockets = tcp_sockets_from_capture(capture, pid)
    listeners = tcp_listeners(sockets)
    require(len(listeners) == len(sockets) and all(item["endpoint"] is not None for item in listeners),
            "Invalid filtered TCP listener observation")
    return listeners


def review_channel_from_capture(capture, pid, helper, owner_socket):
    pids = (pid, helper["pid"]) if helper is not None else (pid,)
    sockets = sockets_from_capture(capture, pids)
    agent_sockets = sockets.get(pid, {}).values()
    agent = [device for device, name, _ in agent_sockets if name == owner_socket]
    require(agent, "Installed agent Unix socket observation is missing")
    channels = []
    if helper is not None:
        for device, name, _ in sockets.get(helper["pid"], {}).values():
            if name.startswith("->") and SOCKET_ID.fullmatch(name[2:]):
                peer = int(name[2:], 16)
                if device != peer and agent.count(peer) == 2 and any(item != peer for item in agent):
                    channels.append({"helper_socket": f"{device:016x}", "agent_socket": f"{peer:016x}"})
    require(len(channels) <= 1, "Ambiguous installed review guard channel")
    return channels[0] if channels else None, {f"{device:016x}" for device, _, _ in agent_sockets}


def owner_socket_request(pid, request):
    path = home_directory() / OWNER_SOCKET_SUFFIX.lstrip("/")
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as connection:
        connection.settimeout(4)
        connection.connect(os.fspath(path))
        peer = connection.getsockopt(0, 0x002)
        require(peer == pid, "Owner IPC came from a different installed process")
        connection.sendall(request)
        with connection.makefile("rb") as stream:
            reply = stream.readline(1024 * 1024)
    require(reply.endswith(b"\n"), "Incomplete installed owner IPC response")
    return decode(reply)


def collect_owner_status(pid):
    status = field(owner_socket_request(pid, b'{"wifi_owner":{"op":"status"}}\n'), "wifi_owner")
    path = home_directory() / OWNER_SOCKET_SUFFIX.lstrip("/")
    observation = {"peer_pid": pid, "socket_path": os.fspath(path), "endpoint": field(status, "endpoint"),
                   "issue": field(status, "issue"), "owner_generation": owner_generation(status),
                   "pairing_unconfirmed": field(status, "pairing_unconfirmed"),
                   "pairing_catalog_confirmed": status.get("pairing_catalog_confirmed") is True,
                   "paired_phone_present": status.get("paired_phone") is not None,
                   "observed_ns": time.monotonic_ns()}
    if "listener_closure" in status:
        observation["listener_closure"] = listener_closure(status)
    return observation


def collect_managed_target(pid, ids, provider):
    inventory = owner_socket_request(pid, b'{"op":"list"}\n')
    exact(inventory, "result", "runtimes")
    rows = field(inventory, "runtimes")
    require(type(rows) is list and all(type(row) is dict for row in rows), "Invalid installed Runtime inventory")
    targets = [row for row in rows if uuid.UUID(string(field(row, "runtime_id"), "Mac Runtime ID")).hex
               == ids["runtime_id"]]
    require(len(targets) == 1, "Phone Runtime is absent or ambiguous in installed Mac inventory")
    target = targets[0]
    exact(target, "command", provider)
    exact(target, "origin", "managed")
    exact(target, "exited", False)
    operation = uuid.UUID(string(field(target, "operation_id"), "managed operation ID"))
    require(operation.int != 0, "Runtime is missing its managed operation")
    result = {key: uuid.UUID(string(field(target, key), f"Mac {key}")).hex
              for key in ("session_id", "runtime_id")}
    require(all(ids[key] == value for key, value in result.items()), "Mac and phone attachment targets differ")
    return {**result, "provider": provider, "operation_id": operation.hex}


def collect_helper_process(app):
    helper = app / "Contents/Helpers/w4-review-helper"
    pattern = re.escape(os.fspath(helper)).replace(r"\ ", " ")
    result = subprocess.run(["/usr/bin/pgrep", "-u", str(os.geteuid()), "-fx", pattern],
                            text=True, capture_output=True, timeout=4)
    if result.returncode == 1 and not result.stdout and not result.stderr:
        return None
    require(result.returncode == 0 and not result.stderr and re.fullmatch(r"[1-9][0-9]*\n", result.stdout),
            "The installed review helper does not have an unambiguous live PID")
    pid, start, path, kernel = process_identity(int(result.stdout))
    require(path == helper, "Live review helper executable does not match the installed helper")
    return {"pid": pid, "process_start": start, "kernel_cdhash": kernel}


def collect_helper_exit(previous_helper, current_helper):
    if previous_helper is not None and current_helper is None:
        pid, _ = process_key(previous_helper)
        try:
            os.kill(pid, 0)
        except ProcessLookupError:
            return {"process": previous_helper, "observed_ns": time.monotonic_ns()}
    return None


def installed_app(path):
    require(path.resolve(strict=True) == INSTALLED_APP, "Use the app installed at /Applications/Remote Sessions.app")
    return INSTALLED_APP


def installed_mac_identity(app, mac, process, artifact):
    pid, start, live_path, kernel = process
    host = mac["host_agent"]
    retained_helper(app)
    identity = verified_mac_app(app, mac)
    helpers = home_directory() / f"Library/Application Support/{BUNDLE}/helpers"
    require(live_path == helpers / f"host-agent-{host['executable_sha256']}"
            and live_path.resolve(strict=True) == live_path
            and live_path.stat().st_uid == os.geteuid()
            and stat.S_IMODE(live_path.stat().st_mode) == 0o500,
            "The live executable is not the installed content-addressed service")
    with live_path.open("rb") as stream:
        require(stream.read(4) == bytes.fromhex("cffaedfe")
                and int.from_bytes(stream.read(4), "little") == 0x0100000C,
                "The installed service is not a thin arm64 executable")
    verify_code(live_path, requirement=apple_requirement(AGENT, host["team"]))
    packaged = app / "Contents/Resources/host-agent"
    verify_code(packaged, requirement=apple_requirement(AGENT, host["team"]))
    live_signature = sign_info(live_path)
    live_digest, bundled_digest = sha256(live_path), sha256(packaged)
    return {**identity, **live_signature, "service_label": SERVICE, "architecture": "arm64",
            "pid": pid, "process_start": start, "kernel_cdhash": kernel, "executable_sha256": live_digest,
            "packaged_executable_sha256": bundled_digest, "executable_locator": "helpers/" + live_path.name,
            "mac_artifact_sha256": sha256(artifact), "provenance": PROCESS_PROVENANCE,
            "bundle_signature_verified": True, "agent_signature_verified": True}


def collect_guard_denial(sample):
    require(sample["helper_process"] is None and not listeners_from_capture(sample["collector_output"], sample["pid"]),
            "Stop the review helper and disable Wi-Fi before the guard denial probe")
    begin = time.monotonic_ns()
    reply = owner_socket_request(sample["pid"], b'{"w4_review":{"op":"guard"}}\n')
    require(reply == GUARD_DENIAL_REPLY, "Installed host did not return the exact guard denial")
    return {**guard_outcome_binding(sample), "reply": GUARD_DENIAL_REPLY, "probe_pid": os.getpid(),
            "begin_ns": begin, "observed_ns": time.monotonic_ns()}


def collect_guard_refresh(sample, previous, app):
    lower, upper = guard_refresh_window(sample, previous)
    require(lower < upper, "Missing probe helper window for native guard refresh")
    helper = sample["helper_process"]
    guard, _ = review_channel_from_capture(sample["guard_output"], sample["pid"], helper,
                                           sample["owner_status"]["socket_path"])
    require(guard is not None, "Probe helper has no installed guard channel")
    predicate = f'eventType == "logEvent" AND eventMessage BEGINSWITH "{GUARD_REFRESH_PREFIX}"'
    data = output("/usr/bin/log", "show", "--style", "json", "--no-pager", "--process", str(helper["pid"]),
                  "--start", log_time(lower // 1_000_000), "--end", log_time(upper // 1_000_000 + 1),
                  "--predicate", predicate)
    observed_ns = time.monotonic_ns()
    events = decode(data)
    require(type(events) is list, "Invalid native guard refresh log output")
    times = []
    for event in events:
        event_us = log_event_time(event)
        if not lower < event_us < upper:
            continue
        exact(event, "eventType", "logEvent")
        exact(event, "processID", helper["pid"])
        exact(event, "processImagePath", str(app / "Contents/Helpers/w4-review-helper"))
        require(uuid.UUID(field(event, "bootUUID")).hex == sample["boot_session"],
                "Native guard refresh belongs to a different Mac boot")
        exact(event, "eventMessage", f"{GUARD_REFRESH_PREFIX}{sample['pid']}")
        times.append(event_us)
    require(len(times) == 1, "Missing or ambiguous native guard refresh in the probe helper window")
    return {**guard_outcome_binding(sample), "outcome": "refreshed", "helper_process": helper,
            "guard_channel": guard, "event_unix_us": times[0], "observed_ns": observed_ns}


def collect_keychain_observation(bind, previous, executable):
    lower, upper = keychain_event_window(bind, previous)
    predicate = f'eventType == "logEvent" AND eventMessage BEGINSWITH "{KEYCHAIN_EVENT_PREFIX}"'
    data = output("/usr/bin/log", "show", "--style", "json", "--no-pager", "--process", str(bind["pid"]),
                  "--start", log_time(lower // 1_000_000), "--end", log_time(upper // 1_000_000 + 1),
                  "--predicate", predicate)
    observed_ns = time.monotonic_ns()
    events = decode(data)
    require(type(events) is list, "Invalid native Keychain log output")
    candidates = []
    for event in events:
        event_us = log_event_time(event)
        if not lower < event_us < upper:
            continue
        exact(event, "eventType", "logEvent")
        exact(event, "processID", bind["pid"])
        exact(event, "processImagePath", str(executable))
        require(uuid.UUID(field(event, "bootUUID")).hex == bind["boot_session"],
                "Native Keychain event belongs to a different Mac boot")
        candidates.append((event_us, event))
    require(len(candidates) == 1, "Missing or ambiguous native Keychain AccessDenied event in the denial transition")
    event_us, event = candidates[0]
    require(field(event, "eventMessage") == KEYCHAIN_EVENT,
            "Native Keychain event did not confirm an empty approved-phone catalog at denial")
    return {"source": KEYCHAIN_SOURCE, "native_error": "AccessDenied", "event_message": KEYCHAIN_EVENT,
            "pid": bind["pid"], "process_start": bind["process_start"], "boot_session": bind["boot_session"],
            "capture_id": bind["capture_id"], "event_unix_us": event_us, "observed_ns": observed_ns}


def collect_final_revocation(sample, executable, attachments):
    _, lower = revocation_context(attachments)
    upper = sample["capture_begin_unix_us"]
    require(lower < upper, "Missing final Disable transition window")
    predicate = f'eventType == "logEvent" AND eventMessage BEGINSWITH "{REVOCATION_PREFIX}"'
    data = output("/usr/bin/log", "show", "--style", "json", "--no-pager", "--process", str(sample["pid"]),
                  "--start", log_time(lower // 1_000_000), "--end", log_time(upper // 1_000_000 + 1),
                  "--predicate", predicate)
    observed_ns = time.monotonic_ns()
    events = decode(data)
    require(type(events) is list, "Invalid native revocation log output")
    candidates = []
    for event in events:
        event_us = log_event_time(event)
        if not lower < event_us < upper:
            continue
        exact(event, "eventType", "logEvent")
        exact(event, "processID", sample["pid"])
        exact(event, "processImagePath", str(executable))
        require(uuid.UUID(field(event, "bootUUID")).hex == sample["boot_session"],
                "Native revocation belongs to a different Mac boot")
        message = string(field(event, "eventMessage"), "native revocation event")
        require(message.startswith(REVOCATION_PREFIX), "Invalid native revocation event prefix")
        native = decode(message[len(REVOCATION_PREFIX):])
        require(type(native) is dict and set(native) == REVOCATION_FIELDS, "Invalid native revocation event fields")
        candidates.append({**native, "event_unix_us": event_us})
    require(len(candidates) == 1, "Missing or ambiguous native revocation after the Codex Views")
    return {**candidates[0], "source": REVOCATION_SOURCE, "pid": sample["pid"],
            "process_start": sample["process_start"], "boot_session": sample["boot_session"],
            "capture_id": sample["capture_id"], "observed_ns": observed_ns}


def collect_mac(args, manifest):
    mac = manifest["mac"]
    stage = args.capture_mac
    capture_path = private_path(args.observation_output)
    require(capture_path == mac_capture_path(capture_path.parent, stage),
            "Use mac-<stage>.json in one private directory for all Mac captures")
    sample = {"stage": stage, "source": "installed_launchd", "capture_id": uuid.uuid4().hex,
              "capture_begin_ns": time.monotonic_ns(),
              "capture_begin_unix_us": time.time_ns() // 1000, "bind_method": "lsof installed PID TCP LISTEN"}
    capture_errors = (OSError, KeyError, TypeError, ValueError, subprocess.SubprocessError)
    stage_error = None
    try:
        captures = retained_mac_prefix(capture_path.parent)
        previous, digest = captures[-1] if captures else (None, None)
        sample["collector_sequence"] = len(captures) + 1
        boot = output("/usr/sbin/sysctl", "-n", "kern.bootsessionuuid").decode().strip()
        sample["boot_session"] = uuid.UUID(boot).hex
        if stage in MAC_PHONE_CHECKS:
            try:
                phone_stage, predecessor = MAC_PHONE_CHECKS[stage]
                require(previous is not None and previous["stage"] == predecessor,
                        f"Missing preceding Mac capture for {phone_stage} iPhone check")
                sample["phone_check"] = collect_mac_phone_check(
                    capture_path.parent, sample, (previous, digest), manifest["phone"],
                    args.expected_phone_receipt_sha256)
            except capture_errors as error:
                stage_error = error
        app = installed_app(args.installed_mac)
        process = process_identity(launchd_pid())
        pid, start, executable, kernel = process
        sample.update(installed_mac_identity(app, mac, process, args.mac_candidate))
        sample["helper_process"] = collect_helper_process(app)
        guard_pids = (pid, sample["helper_process"]["pid"]) if sample["helper_process"] else (pid,)
        sample["owner_status"] = collect_owner_status(pid)
        sample["guard_output"] = collect_sockets(guard_pids, "-U")
        sample["tcp_output"] = collect_tcp_sockets(pid)
        sample["collector_output"] = collect_tcp_sockets(pid, listeners_only=True)
        try:
            if stage == "before_restart":
                sample["guard_denial"] = collect_guard_denial(sample)
            elif stage == "helper_enabled":
                sample["guard_refresh"] = collect_guard_refresh(sample, previous, app)
            elif stage == "keychain_denied":
                observation = collect_keychain_observation(sample, previous, executable)
            elif stage == "codex_disabled":
                require(previous is not None and previous["stage"] == "codex_enabled",
                        "Missing installed Codex listener capture before final Disable")
                validate_mac_capture_chain(captures, mac)
                phone = attachment_phone_capture(capture_path.parent, "codex",
                                                 previous["phone_check"]["receipt_sha256"],
                                                 manifest["phone"], captures)
                attachments = {}
                attachment_digests = load_attachment_sequence(
                    capture_path.parent, ATTACHMENT_SEALS[stage], {"codex": phone}, {"codex_enabled": captures[-1]},
                    attachments, attachment_cutoff(sample))
                revocation = collect_final_revocation(sample, executable, attachments)
        except capture_errors as error:
            stage_error = error
        sample["collector_recheck"] = collect_tcp_sockets(pid, listeners_only=True)
        sample["tcp_recheck"] = collect_tcp_sockets(pid)
        sample["guard_recheck"] = collect_sockets(guard_pids, "-U")
        sample["owner_status_recheck"] = collect_owner_status(pid)
        sample["helper_recheck"] = collect_helper_process(app)
        require(process_identity(launchd_pid()) == process,
                "Installed agent changed during identity or bind capture")
        sample["stable_process"] = True
        sample["recheck"] = {"pid": pid, "process_start": start, "kernel_cdhash": kernel,
                             "executable_locator": sample["executable_locator"]}
        sample["listeners"] = [listener["endpoint"] for listener in
                               listeners_from_capture(sample["collector_output"], pid)]
        sample["helper_exit"] = collect_helper_exit(field(previous, "helper_process") if previous else None,
                                                   sample["helper_process"])
        sample["capture_end_ns"] = time.monotonic_ns()
        sample["capture_end_unix_us"] = time.time_ns() // 1000
        sample["event_anchor"] = mac_event_anchor(sample, previous, digest, mac)
        if stage_error is not None:
            raise stage_error
        if stage == "keychain_denied":
            validate_keychain_preapproval(sample)
            validate_keychain_observation(observation, sample, previous)
            require(sample["event_anchor"]["event"] == "keychain_denial", "Missing installed Keychain denial transition")
            receipt = capture_path.parent / KEYCHAIN_OBSERVATION_FILE
            sample["keychain_observation_sha256"] = write_private(receipt, observation)
            sample["keychain_observation_file"] = keychain_receipt_identity(receipt)
        if stage == "codex_disabled":
            validate_final_revocation(revocation, sample, previous, attachments)
            sample.update(attachment_sha256=attachment_digests, revocation=revocation)
            sample["codex_peer_retirement"] = codex_peer_retirement(sample, attachments)
        elif stage in ATTACHMENT_SEALS:
            sample["attachment_sha256"] = seal_attachment_observations(capture_path.parent, sample)
        validate_mac_capture_chain([*captures, (sample, None)], mac)
    except capture_errors as error:
        sample["transition_error"] = (str(error) if isinstance(error, Hold)
                                      else "Installed transition collector unavailable or invalid")
        if "capture_end_ns" not in sample:
            sample["capture_end_ns"] = time.monotonic_ns()
            sample["capture_end_unix_us"] = time.time_ns() // 1000
        write_private(capture_path, sample)
        raise
    digest = write_private(capture_path, sample)
    if stage == MAC_CAPTURE_ORDER[-1]:
        return digest
    return sample.get("keychain_observation_sha256")


def phone_capture_path(directory, stage, suffix):
    return directory / f"phone-{stage}-{suffix}"


def phone_executable_name(value):
    name = string(value, "iPhone executable name", r"[^/\x00-\x1f\x7f]{1,255}")
    require(name not in (".", ".."), "Invalid iPhone executable name")
    return name


def retained_phone_path(path):
    try:
        return private_path(path, existing=True)
    except (OSError, ValueError) as error:
        raise Hold(f"Missing or non-private retained iPhone file: {path.name}") from error


def phone_collector(record):
    return PHONE_LLDB_COLLECTOR if "lldb_receipt_sha256" in record else PHONE_COLLECTOR


def load_phone_receipt(directory, stage, expected_digest):
    path = retained_phone_path(directory / f"phone-{stage}.json")
    data = read_evidence(path)
    digest = hashlib.sha256(data).hexdigest()
    match_hash(digest, expected_digest, 32, f"Independently retained {stage} iPhone collector receipt SHA-256")
    record = decode(data)
    exact(record, "stage", stage)
    exact(field(record, "provenance"), "collector", phone_collector(record))
    return record, digest


def phone_device(value):
    return string(value, "CoreDevice iPhone UUID", r"[a-fA-F0-9]{8}(?:-[a-fA-F0-9]{4}){3}-[a-fA-F0-9]{12}")


def phone_tool_arguments(suffix, device, bundle, path):
    kind, _ = PHONE_OBSERVATIONS[suffix]
    arguments = ["devicectl", "device", *kind.split("."), "--device", device]
    if suffix == "apps.json":
        arguments += ["--bundle-id", bundle]
    arguments += ["--json-output", str(path)]
    if suffix == "launch.json":
        arguments.append(bundle)
    return arguments


def devicectl_result(capture, path, suffix, device, bundle):
    kind, _ = PHONE_OBSERVATIONS[suffix]
    info = field(capture, "info")
    exact(info, "commandType", f"devicectl.device.{kind}")
    exact(info, "outcome", "success")
    exact(info, "arguments", phone_tool_arguments(suffix, device, bundle, path))
    result = field(capture, "result")
    require(phone_device(field(result, "deviceIdentifier")).casefold() == device.casefold(),
            "devicectl result belongs to a different iPhone")
    return result


def read_phone_capture(directory, stage, suffix, retained):
    path = retained_phone_path(phone_capture_path(directory, stage, suffix))
    kind, key = PHONE_OBSERVATIONS[suffix]
    data = read_evidence(path)
    digest = hashlib.sha256(data).hexdigest()
    match_hash(digest, field(retained, key), 32, f"{stage} {kind} SHA-256")
    device = phone_device(field(field(retained, "provenance"), "device_identifier"))
    return devicectl_result(decode(data), path, suffix, device, field(retained, "bundle_id")), digest


def phone_inventory_start(record):
    commands = field(field(record, "provenance"), "commands")
    return positive(field(field(commands, "apps.json"), "begin_unix_us"), "phone inventory start")


def validate_phone_event(record, predecessor, successor=None):
    mac, mac_digest = predecessor
    provenance = field(record, "provenance")
    exact(provenance, "collector", phone_collector(record))
    exact(provenance, "mac_capture_sha256", mac_digest)
    exact(provenance, "boot_session", mac["boot_session"])
    stages = ("apps.json", "launch.json")
    if "lldb_receipt_sha256" in record:
        stages += ("lldb",)
    stages += ("processes.json",)
    commands = field(provenance, "commands")
    require(type(commands) is dict and set(commands) == set(stages), "Incomplete iPhone tool observations")
    previous_end = mac["capture_end_unix_us"]
    previous_ns = mac["capture_end_ns"]
    for suffix in stages:
        event = field(commands, suffix)
        begin = positive(field(event, "begin_unix_us"), "iPhone tool observation start")
        end = positive(field(event, "end_unix_us"), "iPhone tool observation end")
        begin_ns = positive(field(event, "begin_ns"), "iPhone tool monotonic start")
        end_ns = positive(field(event, "end_ns"), "iPhone tool monotonic finish")
        require(previous_end < begin <= end and previous_ns < begin_ns < end_ns,
                "iPhone tool observations are outside their stage or out of order")
        previous_end, previous_ns = end, end_ns
    completed = positive(field(provenance, "completed_unix_us"), "iPhone collector finish")
    completed_ns = positive(field(provenance, "completed_ns"), "iPhone collector monotonic finish")
    require(previous_end <= completed and previous_ns <= completed_ns,
            "iPhone collector finish is outside the Mac trial stage")
    if successor is not None:
        require(provenance["boot_session"] == successor["boot_session"]
                and completed < successor["capture_begin_unix_us"] and completed_ns < successor["capture_begin_ns"],
                "iPhone collector finish is outside the Mac trial stage")


def phone_file_url(value):
    parts = urlsplit(string(value, "device-reported file URL"))
    require(parts.scheme == "file" and not parts.netloc and not parts.query and not parts.fragment,
            "Invalid installed app URL")
    decoded = string(unquote(parts.path), "device-reported path")
    path = Path(decoded)
    require(path.is_absolute() and ".." not in path.parts, "Invalid installed app path")
    return path


def verify_phone_candidate(candidate, phone):
    require(candidate is not None and candidate.is_file(), "Missing retained signed iPhone IPA")
    match_hash(sha256(candidate), phone["artifact_sha256"], 32, "staged iPhone artifact SHA-256")


def verify_phone_executable(executable, executable_digest, device_path, phone, candidate):
    verify_phone_candidate(candidate, phone)
    with tempfile.TemporaryDirectory(prefix="w4-phone-signature-", dir=executable.parent) as scratch:
        payload = Path(scratch) / "payload"
        run("/usr/bin/ditto", "-x", "-k", candidate, payload)
        apps = list((payload / "Payload").glob("*.app"))
        require(len(apps) == 1 and apps[0].is_dir() and not apps[0].is_symlink(),
                "Expected one signed iPhone app in the staged IPA")
        app = apps[0]
        with (app / "Info.plist").open("rb") as stream:
            info = plistlib.load(stream)
        exact(info, "CFBundleIdentifier", phone["bundle_id"])
        exact(info, "CFBundleVersion", phone["bundle_version"])
        exact(info, "CFBundleExecutable", device_path.name)
        binary = app / device_path.name
        require(binary.is_file() and not binary.is_symlink(),
                "Expected the staged iPhone main executable")
        shutil.copyfile(executable, binary)
        match_hash(sha256(binary), executable_digest, 32, "iPhone executable bytes presented for signing verification")
        requirement = apple_requirement(phone["bundle_id"], phone["team"], phone["cdhash"])
        verify_code(app, deep=True, requirement=requirement)
        identity = sign_info(app)
    validated_signing(identity, phone["bundle_id"])
    return identity


PHONE_LLDB_EXPORT = """
import hashlib
import json
import lldb
import os

process = lldb.debugger.GetSelectedTarget().GetProcess()
if process.GetProcessID() != request["pid"] or process.GetState() != lldb.eStateStopped:
    raise RuntimeError("The installed app is not stopped at the observed PID")

def evaluate(expression):
    value = frame.EvaluateExpression(expression, options)
    if not value.GetError().Success():
        raise RuntimeError("Installed executable expression failed")
    return value

try:
    frame = process.GetSelectedThread().GetSelectedFrame()
    options = lldb.SBExpressionOptions()
    options.SetLanguage(lldb.eLanguageTypeObjC_plus_plus)
    options.SetTimeoutInMicroSeconds(5_000_000)
    path = evaluate("(id)[[[NSBundle mainBundle] executableURL] path]").GetObjectDescription()
    if path != request["executable_path"]:
        raise RuntimeError("Unexpected installed bundle executable")
    evaluate("id $w4Data = [[NSData alloc] initWithContentsOfURL:[[NSBundle mainBundle] executableURL]]")
    size = evaluate("(unsigned long long)[(NSData *)$w4Data length]").GetValueAsUnsigned()
    address = evaluate("(unsigned long long)[(NSData *)$w4Data bytes]").GetValueAsUnsigned()
    if not address or not 0 < size <= limit:
        raise RuntimeError("The installed executable buffer is absent or out of bounds")
    digest = hashlib.sha256()
    with os.fdopen(executable_fd, "wb") as stream:
        for offset in range(0, size, 65536):
            length = min(65536, size - offset)
            error = lldb.SBError()
            chunk = process.ReadMemory(address + offset, length, error)
            if not error.Success() or len(chunk) != length:
                raise RuntimeError("Short installed executable transfer")
            stream.write(chunk)
            digest.update(chunk)
finally:
    detached = process.Detach().Success()

if not detached:
    raise RuntimeError("Debugger did not detach")
with os.fdopen(receipt_fd, "w", encoding="utf-8") as stream:
    json.dump({**request, "detached": True, "size": size, "sha256": digest.hexdigest()}, stream)
"""


def collect_phone_export(directory, request):
    stage = request["stage"]
    environment = phone_tool_environment()
    with (tempfile.TemporaryDirectory(prefix="w4-phone-lldb-", dir=directory) as scratch,
          tempfile.TemporaryFile(dir=directory) as executable, tempfile.TemporaryFile(dir=directory) as receipt):
        udid = phone_hardware_udid(request["device_identifier"], Path(scratch) / "devices.json")
        try:
            debugger = Path(output("/usr/bin/xcrun", "--find", "lldb", env=environment).decode().strip())
            require(debugger.is_absolute(), "Missing selected Xcode LLDB")
            fds = (executable.fileno(), receipt.fileno())
            variables = {"request": request, "limit": PHONE_EXECUTABLE_LIMIT,
                         "executable_fd": fds[0], "receipt_fd": fds[1]}
            subprocess.run(
                [debugger, "--batch", "--no-lldbinit",
                 "-o", "settings set target.load-script-from-symbol-file false",
                 "-o", f"device select {udid}",
                 "-o", "script lldb.debugger.SetAsync(False)",
                 "-o", 'script lldb.debugger.CreateTarget("")',
                 "-o", f"device process attach --pid {request['pid']}",
                 "-o", f"script exec({PHONE_LLDB_EXPORT!r}, {variables!r})"],
                cwd=scratch, env=environment, pass_fds=fds, stdin=subprocess.DEVNULL,
                stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, check=True, timeout=120,
            )
        except subprocess.SubprocessError as error:
            raise Hold("Missing live LLDB export and detach") from error
        receipt.seek(0)
        data = receipt.read(EVIDENCE_LIMIT + 1)
        require(0 < len(data) <= EVIDENCE_LIMIT, "Missing or invalid live LLDB export and detach")
        observation = decode(data)
        size = positive(field(observation, "size"), "device executable capture size")
        require(size <= PHONE_EXECUTABLE_LIMIT and os.fstat(executable.fileno()).st_size == size,
                "Device executable transfer was incomplete or out of bounds")
        path = private_path(phone_capture_path(directory, stage, "lldb.arm64"))
        executable.seek(0)
        with os.fdopen(os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600), "wb") as stream:
            shutil.copyfileobj(executable, stream)
        return write_private(phone_capture_path(directory, stage, "lldb.json"), observation)


def phone_signing_evidence(directory, stage, app, phone, candidate, device, pid, launch_path, launch_digest,
                           capture_id, retained, observe_export):
    team, cdhash = app.get("teamIdentifier"), app.get("cdHash")
    arm64 = app.get("architecture") == "arm64"
    if arm64 and team is not None and cdhash is not None:
        return {"team": team, "cdhash": cdhash, "signature_method": "devicectl device info apps arm64"}

    request = {"schema": PHONE_EXPORT_SCHEMA, "stage": stage, "capture_id": capture_id, "pid": pid,
               "device_identifier": device, "executable_path": str(launch_path),
               "launch_sha256": launch_digest, "method": PHONE_EXPORT_METHOD}
    if observe_export is not None:
        require(candidate is not None, "LLDB verification requires the retained signed iPhone IPA")
        expected_receipt = observe_export(request)
    else:
        expected_receipt = field(retained, "lldb_receipt_sha256")
    receipt_path = retained_phone_path(phone_capture_path(directory, stage, "lldb.json"))
    executable = retained_phone_path(phone_capture_path(directory, stage, "lldb.arm64"))
    receipt_bytes = read_evidence(receipt_path)
    receipt_digest = hashlib.sha256(receipt_bytes).hexdigest()
    match_hash(receipt_digest, expected_receipt, 32, "LLDB receipt SHA-256")
    receipt = decode(receipt_bytes)
    for key, value in request.items():
        exact(receipt, key, value)
    exact(receipt, "detached", True)
    size = positive(field(receipt, "size"), "device executable capture size")
    require(size <= PHONE_EXECUTABLE_LIMIT and size == executable.stat().st_size,
            "Device executable transfer was incomplete or out of bounds")
    digest = sha256(executable)
    match_hash(digest, field(receipt, "sha256"), 32, "device executable transfer")
    if retained is not None:
        match_hash(digest, field(retained, "device_executable_sha256"), 32, "retained iPhone executable SHA-256")
    try:
        signature = verify_phone_executable(executable, digest, launch_path, phone, candidate)
    except subprocess.SubprocessError as error:
        raise Hold("LLDB executable signature could not be verified against the staged iPhone app") from error
    if team is not None:
        require(team == signature["team"], "Device inventory and LLDB signing team differ")
    if arm64 and cdhash is not None:
        match_hash(cdhash, signature["cdhash"], 20, "device inventory and LLDB arm64 CDHash")
    return {"team": signature["team"], "cdhash": signature["cdhash"],
            "signature_method": "LLDB SBProcess.ReadMemory + codesign arm64",
            "device_executable_sha256": digest, "lldb_receipt_sha256": receipt_digest,
            "detached_before_trial": True}


def check_running_phone(live, device, pid, launch_path):
    exact(live, "deviceIdentifier", device)
    processes = field(live, "runningProcesses")
    require(type(processes) is list and all(isinstance(item, dict) for item in processes),
            "Invalid running-process sample")
    running = [item for item in processes if item.get("processIdentifier") == pid]
    require(len(running) == 1 and positive(field(running[0], "processIdentifier"), "running PID") == pid
            and phone_file_url(field(running[0], "executable")) == launch_path,
            "The installed app launch changed during observation")


def phone_tool_environment():
    return {"HOME": str(home_directory()), "PATH": "/usr/bin:/bin", "LC_ALL": "C"}


def run_phone_command(path, suffix, device, bundle):
    arguments = phone_tool_arguments(suffix, device, bundle, path)
    os.close(os.open(private_path(path), os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600))
    output("/usr/bin/xcrun", *arguments, env=phone_tool_environment())
    data = read_evidence(retained_phone_path(path))
    return devicectl_result(decode(data), path, suffix, device, bundle), hashlib.sha256(data).hexdigest()


def derive_phone_observation(directory, stage, phone, candidate, xcode, provenance, read_capture, *, retained=None,
                             observe_export=None):
    listing, inventory_digest = read_capture("apps.json")
    device = phone_device(field(listing, "deviceIdentifier"))
    exact(provenance, "phone_artifact_sha256", phone["artifact_sha256"])
    capture_id = observer_id(provenance, "capture_id")
    apps = field(listing, "apps")
    require(type(apps) is list and len(apps) == 1, "Missing or ambiguous installed app")
    app = apps[0]
    exact(app, "bundleIdentifier", phone["bundle_id"])
    exact(app, "bundleVersion", phone["bundle_version"])
    launch, launch_digest = read_capture("launch.json")
    exact(launch, "deviceIdentifier", device)
    process = field(launch, "process")
    pid = positive(field(process, "processIdentifier"), "device launch PID")
    app_path = phone_file_url(field(app, "url"))
    launch_path = phone_file_url(field(process, "executable"))
    require(launch_path.parent == app_path and app_path.suffix == ".app"
            and launch_path.name == phone_executable_name(field(phone, "executable"))
            and str(app_path).startswith("/private/var/containers/Bundle/Application/"),
            "The launch did not name the reported installed iPhone app")
    signature = phone_signing_evidence(directory, stage, app, phone, candidate, device, pid, launch_path,
                                       launch_digest, capture_id, retained, observe_export)
    live, processes_digest = read_capture("processes.json")
    check_running_phone(live, device, pid, launch_path)

    record = {
        "stage": stage, "bundle_id": app["bundleIdentifier"], "bundle_version": app["bundleVersion"],
        "device": "iphone-" + hashlib.sha256(device.casefold().encode()).hexdigest()[:24],
        "physical": True, "xcode": string(xcode, "Xcode version"),
        "launch_pid": pid, "launch_identity": capture_id, "launch_sha256": launch_digest,
        "inventory_sha256": inventory_digest, "processes_sha256": processes_digest,
        "provenance": provenance,
        "inventory_method": "devicectl device info apps",
        "launch_method": "devicectl device process launch + device info processes",
        **signature,
    }
    validate_app(record, phone)
    return record


def collect_phone(args, manifest):
    stage = args.capture_phone
    receipt = private_path(args.observation_output)
    directory = receipt.parent
    require(receipt == directory / f"phone-{stage}.json",
            "Use phone-<stage>.json for the original iPhone collector receipt")
    require(not any(os.path.lexists(phone_capture_path(directory, stage, suffix))
                    for suffix in (*PHONE_OBSERVATIONS, "lldb.arm64", "lldb.json")),
            "iPhone tool outputs must start at fresh paths")
    phone = manifest["phone"]
    device = phone_device(args.device)
    captures = retained_mac_prefix(directory)
    validate_mac_capture_chain(captures, manifest["mac"])
    predecessor, _ = PHONE_MAC_WINDOWS[stage]
    require(captures and captures[-1][0]["stage"] == predecessor,
            f"Collect {stage} between its assigned Mac stages")
    mac_stage, mac_digest = captures[-1]
    boot = uuid.UUID(output("/usr/sbin/sysctl", "-n", "kern.bootsessionuuid").decode().strip()).hex
    exact(mac_stage, "boot_session", boot)

    previous, previous_digest = None, None
    index = PHONE_STAGES.index(stage)
    if index:
        previous_stage = PHONE_STAGES[index - 1]
        previous, previous_digest = load_phone_receipt(directory, previous_stage,
                                                       args.expected_phone_receipt_sha256)
        previous_provenance = field(previous, "provenance")
        exact(previous_provenance, "phone_artifact_sha256", phone["artifact_sha256"])
        require(phone_device(field(previous_provenance, "device_identifier")).casefold() == device.casefold(),
                "The iPhone capture chain belongs to a different device")
        before, after = PHONE_MAC_WINDOWS[previous_stage]
        previous_mac, next_mac = (captures[MAC_CAPTURE_ORDER.index(name)] for name in (before, after))
        validate_phone_event(previous, previous_mac, next_mac[0])
        validate_mac_phone_check(directory, next_mac[0], previous, previous_digest)
    else:
        require(args.expected_phone_receipt_sha256 is None, "Claude must start a fresh iPhone capture chain")

    provenance = {"capture_id": uuid.uuid4().hex,
                  "device_identifier": device, "phone_artifact_sha256": phone["artifact_sha256"],
                  "previous_receipt_sha256": previous_digest, "mac_capture_sha256": mac_digest,
                  "boot_session": boot, "commands": {}}

    def observe(suffix, action):
        begin_ns = time.monotonic_ns()
        begin = time.time_ns() // 1000
        result = action()
        provenance["commands"][suffix] = {
            "begin_unix_us": begin, "end_unix_us": time.time_ns() // 1000,
            "begin_ns": begin_ns, "end_ns": time.monotonic_ns(),
        }
        return result

    def capture(suffix):
        path = phone_capture_path(directory, stage, suffix)
        return observe(suffix, lambda: run_phone_command(path, suffix, device, phone["bundle_id"]))

    xcode = "; ".join(output("/usr/bin/xcodebuild", "-version", env=phone_tool_environment()).decode().splitlines())
    record = derive_phone_observation(directory, stage, phone, args.phone_candidate, xcode, provenance, capture,
                                      observe_export=lambda request: observe(
                                          "lldb", lambda: collect_phone_export(directory, request)))
    provenance["collector"] = phone_collector(record)
    provenance["completed_unix_us"] = time.time_ns() // 1000
    provenance["completed_ns"] = time.monotonic_ns()
    validate_phone_event(record, captures[-1])
    require(retained_mac_prefix(directory) == captures, "Mac trial advanced during iPhone collection")
    if previous is not None:
        require(previous_provenance["completed_unix_us"] < phone_inventory_start(record),
                "iPhone observations overlap or precede the previous stage")
    if stage == "after_relaunch":
        require(record["launch_pid"] != previous["launch_pid"], "Phone app relaunch was not independently observed")
    return write_private(receipt, record)


def phone_launch_target(directory, phone):
    launch, _ = read_phone_capture(directory, phone["stage"], "launch.json", phone)
    process = field(launch, "process")
    exact(process, "processIdentifier", phone["launch_pid"])
    path = phone_file_url(field(process, "executable"))
    device = phone_device(field(launch, "deviceIdentifier"))
    exact(phone, "device", "iphone-" + hashlib.sha256(device.casefold().encode()).hexdigest()[:24])
    return device, path


def mac_phone_check_path(directory, mac):
    return directory / f"mac-{mac['stage']}-phone-processes.json"


def collect_mac_phone_check(directory, mac, predecessor, signed_phone, expected_digest):
    stage, _ = MAC_PHONE_CHECKS[mac["stage"]]
    phone, digest = load_phone_receipt(directory, stage, expected_digest)
    validate_app(phone, signed_phone)
    exact(phone["provenance"], "phone_artifact_sha256", signed_phone["artifact_sha256"])
    validate_phone_event(phone, predecessor, mac)
    device, executable = phone_launch_target(directory, phone)
    begin_ns = time.monotonic_ns()
    live, processes_digest = run_phone_command(mac_phone_check_path(directory, mac), "processes.json",
                                               device, phone["bundle_id"])
    end_ns = time.monotonic_ns()
    check_running_phone(live, device, phone["launch_pid"], executable)
    return {"receipt_sha256": digest, "launch_identity": phone["launch_identity"],
            "processes_sha256": processes_digest, "begin_ns": begin_ns, "end_ns": end_ns}


def validate_mac_phone_check(directory, mac, phone, receipt_digest, *, mac_directory=None):
    check = field(mac, "phone_check")
    match_hash(field(check, "receipt_sha256"), receipt_digest, 32, "Mac-observed iPhone receipt SHA-256")
    exact(check, "launch_identity", phone["launch_identity"])
    device, executable = phone_launch_target(directory, phone)
    path = retained_phone_path(mac_phone_check_path(mac_directory or directory, mac))
    capture = load_retained(path, field(check, "processes_sha256"), "Mac-observed iPhone processes SHA-256")
    live = devicectl_result(capture, path, "processes.json", device, phone["bundle_id"])
    check_running_phone(live, device, phone["launch_pid"], executable)


def observe_attachment_phone(directory, stage, phone):
    exact(phone, "stage", stage)
    device, path = phone_launch_target(directory, phone)
    with tempfile.TemporaryDirectory(prefix="attachment-process-", dir=directory) as scratch:
        sample = Path(scratch) / "processes.json"
        live, _ = run_phone_command(sample, "processes.json", device, phone["bundle_id"])
        check_running_phone(live, device, phone["launch_pid"], path)


def sample_attachment_tcp(pid, listener):
    sockets = tcp_sockets_from_capture(collect_tcp_sockets(pid), pid)
    require(tcp_listeners(sockets) == [listener],
            "Installed listener generation changed during attachment capture")
    peers = [item for item in sockets if item["state"] == "ESTABLISHED"
             and item["local_endpoint"] == listener["endpoint"]]
    require(len(peers) == 1 and peers[0]["peer_port"] is not None,
            "Missing or ambiguous live TCP connection to the captured listener")
    peer = peers[0]
    return {"socket_descriptor": peer["descriptor"], "peer_port": peer["peer_port"],
            "socket_generation": peer["generation"]}


def log_time(second):
    return datetime.fromtimestamp(second, timezone.utc).strftime("%Y-%m-%d %H:%M:%S%z")


def log_event_time(event):
    timestamp = datetime.strptime(field(event, "timestamp"), "%Y-%m-%d %H:%M:%S.%f%z")
    return (timestamp - datetime(1970, 1, 1, tzinfo=timezone.utc)) // timedelta(microseconds=1)


def collect_native_attachment(bind, executable, lower, upper):
    predicate = f'eventType == "logEvent" AND eventMessage BEGINSWITH "{ATTACHMENT_EVENT_PREFIX}"'
    data = output("/usr/bin/log", "show", "--style", "json", "--no-pager", "--process", str(bind["pid"]),
                  "--start", log_time(lower // 1_000_000), "--end", log_time(upper // 1_000_000 + 1),
                  "--predicate", predicate)
    events = decode(data)
    require(type(events) is list, "Invalid native View log output")
    candidates = []
    for event in events:
        exact(event, "eventType", "logEvent")
        exact(event, "processID", bind["pid"])
        exact(event, "processImagePath", str(executable))
        require(uuid.UUID(field(event, "bootUUID")).hex == bind["boot_session"],
                "Native View event belongs to a different Mac boot")
        event_us = log_event_time(event)
        if lower < event_us <= upper:
            message = string(field(event, "eventMessage"), "native View event")
            require(message.startswith(ATTACHMENT_EVENT_PREFIX), "Invalid native View event prefix")
            action, _, encoded = message[len(ATTACHMENT_EVENT_PREFIX):].partition(" ")
            native = decode(encoded)
            require(action in ("attached", "retired") and type(native) is dict and set(native) == ATTACHMENT_NATIVE_FIELDS,
                    "Invalid native View event")
            candidates.append((event_us, action, native))
    live = {}
    for event_us, action, native in sorted(candidates, key=lambda event: event[0]):
        trial_connection_id = native_trial_connection_id(native)
        if action == "attached":
            require(trial_connection_id not in live, "Conflicting native View observations on one connection")
            live[trial_connection_id] = (native, event_us)
        elif trial_connection_id in live:
            require(live[trial_connection_id][0] == native and live[trial_connection_id][1] < event_us,
                    "Conflicting native View retirement")
            del live[trial_connection_id]
    require(len(live) == 1, "Missing or conflicting live native View observations")
    native, event_us = next(iter(live.values()))
    return {**native, "pid": bind["pid"], "boot_session": bind["boot_session"], "event_unix_us": event_us}


def matching_native_trust(data, prefix, fields, attachment, pid, executable, lower, *, boot_session=None):
    events = decode(data)
    require(type(events) is list, "Invalid native trust log output")
    candidates = []
    for event in events:
        event_us = log_event_time(event)
        if event_us <= lower:
            continue
        exact(event, "eventType", "logEvent")
        exact(event, "processID", pid)
        image = string(field(event, "processImagePath"), "native trust process image")
        if prefix == PHONE_TRUST_PREFIX and image.startswith("/var/containers/Bundle/Application/"):
            image = "/private" + image
        require(image == str(executable), "Native trust observation belongs to a different executable")
        message = string(field(event, "eventMessage"), "native trust event")
        require(message.startswith(prefix), "Invalid native trust event prefix")
        trust = decode(message[len(prefix):])
        require(type(trust) is dict and set(trust) == fields, "Invalid native trust event fields")
        if native_trial_connection_id(trust) != attachment["trial_connection_id"]:
            continue
        if prefix == PHONE_TRUST_PREFIX and any(trust[key] != attachment[key] for key in ATTACHMENT_IDS):
            continue
        observation = {**trust, "pid": pid, "event_unix_us": event_us}
        if boot_session is not None:
            require(uuid.UUID(field(event, "bootUUID")).hex == boot_session,
                    "Native host trust event belongs to a different Mac boot")
            observation["boot_session"] = boot_session
        candidates.append(observation)
    require(len(candidates) == 1, f"Missing or conflicting {prefix.strip()} observations for the View connection")
    return candidates[0]


def collect_host_trust(bind, executable, attachment, lower):
    predicate = f'eventType == "logEvent" AND eventMessage BEGINSWITH "{HOST_TRUST_PREFIX}"'
    data = output("/usr/bin/log", "show", "--style", "json", "--no-pager", "--process", str(bind["pid"]),
                  "--start", log_time(lower // 1_000_000),
                  "--end", log_time(attachment["event_unix_us"] // 1_000_000 + 1), "--predicate", predicate)
    return matching_native_trust(data, HOST_TRUST_PREFIX, HOST_TRUST_FIELDS, attachment,
                                 bind["pid"], executable, lower, boot_session=bind["boot_session"])


def phone_hardware_udid(device, path):
    arguments = ["devicectl", "list", "devices", "--json-output", str(path)]
    os.close(os.open(private_path(path), os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600))
    output("/usr/bin/xcrun", *arguments, env=phone_tool_environment())
    listing = load(retained_phone_path(path))
    info = field(listing, "info")
    exact(info, "commandType", "devicectl.list.devices")
    exact(info, "arguments", arguments)
    exact(info, "outcome", "success")
    devices = field(field(listing, "result"), "devices")
    require(type(devices) is list, "Invalid CoreDevice list")
    matches = [row for row in devices if phone_device(field(row, "identifier")).casefold() == device.casefold()]
    require(len(matches) == 1, "Missing or ambiguous iPhone in the CoreDevice list")
    match = matches[0]
    hardware = field(field(match, "properties"), "hardware") if "properties" in match else field(match, "hardwareProperties")
    exact(hardware, "deviceType", "iPhone")
    return string(field(hardware, "udid"), "iPhone hardware UDID",
                  r"(?:[a-fA-F0-9]{40}|[a-fA-F0-9]{8}-[a-fA-F0-9]{16})")


def collect_phone_trust(directory, phone, attachment, lower):
    device, executable = phone_launch_target(directory, phone)
    pid = phone["launch_pid"]
    predicate = f'eventType == "logEvent" AND eventMessage BEGINSWITH "{PHONE_TRUST_PREFIX}"'
    start = log_time(lower // 1_000_000)
    with tempfile.TemporaryDirectory(prefix="attachment-log-", dir=directory) as scratch:
        udid = phone_hardware_udid(device, Path(scratch) / "devices.json")
        archive = Path(scratch) / "phone.logarchive"
        output("/usr/bin/log", "collect", "--device-udid", udid, "--start", start, "--predicate", predicate,
               "--output", str(archive), timeout=90)
        data = output("/usr/bin/log", "show", "--style", "json", "--no-pager", "--archive", str(archive),
                      "--process", str(pid), "--start", start, "--predicate", predicate)
    return matching_native_trust(data, PHONE_TRUST_PREFIX, PHONE_TRUST_FIELDS, attachment, pid, executable, lower)


def attachment_phone_capture(directory, stage, expected_digest, signed_phone, captures):
    phone, digest = load_phone_receipt(directory, stage, expected_digest)
    validate_app(phone, signed_phone)
    provenance = field(phone, "provenance")
    exact(provenance, "phone_artifact_sha256", signed_phone["artifact_sha256"])
    before, after = PHONE_MAC_WINDOWS[stage]
    predecessor, successor = (captures[MAC_CAPTURE_ORDER.index(name)] for name in (before, after))
    validate_phone_event(phone, predecessor, successor[0])
    validate_mac_phone_check(directory, successor[0], phone, digest)
    return phone, digest, provenance["completed_unix_us"]


def collect_attachment(args, manifest):
    stage = args.capture_attachment
    provider, _ = stage.split("_", 1)
    phone_stage, bind_stage = ATTACHMENT_STAGES[stage]
    path = private_path(args.observation_output)
    directory = path.parent
    require(path == attachment_path(directory, stage), "Use attachment-<stage>.json with the Mac and iPhone captures")
    captures = retained_mac_prefix(directory)
    validate_mac_capture_chain(captures, manifest["mac"])
    require(captures and captures[-1][0]["stage"] == bind_stage,
            f"Collect {stage} while the {bind_stage} listener generation is active")
    bind, _ = captures[-1]
    phone_capture = attachment_phone_capture(directory, phone_stage, args.expected_phone_receipt_sha256,
                                             manifest["phone"], captures)
    phone, _, phone_time = phone_capture
    earlier = []
    ends_before = time.time_ns() // 1000
    original_phone = phone_capture
    if stage == "claude_resumed":
        restart = captures[MAC_CAPTURE_ORDER.index("after_restart")][0]
        ends_before = restart["process_start"]
        claude_before = captures[MAC_CAPTURE_ORDER.index("claude_before")][0]
        original_phone = attachment_phone_capture(directory, "claude", claude_before["phone_check"]["receipt_sha256"],
                                                  manifest["phone"], captures)
        claude_phone, claude_digest, _ = original_phone
        exact(phone["provenance"], "previous_receipt_sha256", claude_digest)
        exact(phone, "device", claude_phone["device"])
        require(phone["launch_pid"] != claude_phone["launch_pid"]
                and phone["launch_identity"] != claude_phone["launch_identity"],
                "Phone app relaunch was not independently observed")
    earlier_digests = {}
    for earlier_stage, (_, earlier_bind) in ATTACHMENT_STAGES.items():
        if earlier_stage == stage:
            break
        if not earlier_stage.startswith(provider + "_"):
            continue
        previous, earlier_digests[earlier_stage], written = retained_attachment(directory, earlier_stage)
        validate_attachment_receipt(earlier_stage, previous, written, original_phone,
                                    captures[MAC_CAPTURE_ORDER.index(earlier_bind)], earlier, ends_before)
        earlier.append((previous, written))
    if stage == "claude_resumed":
        exact(restart, "attachment_sha256", earlier_digests)
    binding = attachment_binding(phone_capture, captures[-1])

    try:
        ids = {key: observer_id({key: input(f"Live iPhone View {key}: ")}, key) for key in ATTACHMENT_IDS}
        connected_endpoint = endpoint(input("Endpoint used by the live iPhone View: "))
    except EOFError as error:
        raise Hold("Missing live iPhone attachment identifiers") from error
    exact(binding, "endpoint", connected_endpoint)
    lower = attachment_window(phone_time, bind, earlier)
    begin = time.time_ns() // 1000
    require(lower < begin, "Attachment capture precedes its bind or launch")
    observation = {"stage": stage, "observed_unix_us": begin, **ids, **binding}
    validate_attachment_continuity(observation, earlier)

    process = process_identity(launchd_pid())
    pid, start, executable, cdhash = process
    require((pid, start, cdhash) == (bind["pid"], bind["process_start"], bind["kernel_cdhash"]),
            "Installed agent changed before the attachment capture")
    listener = bind["event_anchor"]["after"]["listener"]
    observe_attachment_phone(directory, phone_stage, phone)
    connection = sample_attachment_tcp(pid, listener)
    target = collect_managed_target(pid, ids, provider)
    require(sample_attachment_tcp(pid, listener) == connection, "Live TCP connection changed during attachment capture")
    observed = time.time_ns() // 1000
    native = collect_native_attachment(bind, executable, lower, observed)
    observation.update(observed_unix_us=observed, mac_target=target, native_attachment=native, tcp_connection=connection)
    validate_attachment_target(observation, earlier)
    validate_native_attachment(observation, bind, lower, earlier)
    trust = {"host": collect_host_trust(bind, executable, native, lower),
             "phone": collect_phone_trust(directory, phone, native, lower)}
    observe_attachment_phone(directory, phone_stage, phone)
    require(sample_attachment_tcp(pid, listener) == connection and process_identity(launchd_pid()) == process,
            "Live TCP connection or installed agent changed during attachment capture")
    rechecked_at = time.time_ns() // 1000
    require(rechecked_at >= observed and collect_native_attachment(bind, executable, lower, rechecked_at) == native,
            "Live native View changed during trust collection")
    observation.update(observed_unix_us=rechecked_at, native_trust=trust)
    validate_attachment_trust(observation, lower, earlier)
    write_private(path, observation)


def load_manifest_binding(manifest_path, manifest):
    mac = manifest["mac"]
    binding_path = manifest_path.absolute().with_name(CANDIDATE_BINDING_FILE)
    binding_digest = hexadecimal(field(mac, "candidate_binding_sha256"), 32, "candidate binding SHA-256").hex()
    binding = load_candidate_binding(binding_path, binding_digest)
    validate_candidate_binding(binding, candidate_binding_payload(manifest["review"], mac))
    return binding_path, binding_digest


def start_installed(args, manifest):
    mac = manifest["mac"]
    binding_path, binding_digest = load_manifest_binding(args.candidate_manifest, manifest)
    helper = mac["review_helper"]
    app = installed_app(args.installed_mac)
    executable = retained_helper(app)
    verified_mac_app(app, mac)
    host = app / "Contents/Resources/host-agent"
    match_hash(sha256(host), mac["host_agent"]["executable_sha256"], 32, "installed packaged host agent")
    verify_code(executable, requirement=apple_requirement(HELPER, helper["team"], helper["cdhash"]))
    os.execve(executable, [str(executable)], {
        "PATH": "/usr/bin:/bin", "HOME": str(home_directory()),
        "W4_CANDIDATE_BINDING": str(binding_path), "W4_CANDIDATE_BINDING_SHA256": binding_digest,
    })


def fixture_mac_executable(payload, signature=bytes(16)):
    header = struct.pack("<8I", 0xfeedfacf, 0x0100000c, 0, 2, 1, 16, 0, 0)
    padding = (-len(payload)) % 16
    command = struct.pack("<4I", 0x1d, 16, 48 + len(payload) + padding, len(signature))
    return header + command + payload + bytes(padding) + signature


def fixture_mac_bundle(app):
    executable = app / "Contents/MacOS/fixture"
    executable.parent.mkdir(parents=True)
    (app / "Contents/Info.plist").write_bytes(plistlib.dumps({"CFBundleExecutable": executable.name}))
    executable.write_bytes(fixture_mac_executable(b"fixture app"))
    executable.chmod(0o755)


def fixture_mac_allocate(argv):
    _, input_flag, original, arch_flag, arch, size, output_flag, channel = argv
    assert (input_flag, arch_flag, arch, output_flag) == ("-i", "-a", "arm64", "-o")
    assert stat.S_ISFIFO(channel.lstat().st_mode)
    signed = original.read_bytes()
    start = struct.unpack_from("<I", signed, 40)[0]
    channel.write_bytes(signed[:44] + struct.pack("<I", int(size)) + signed[48:start] + bytes(int(size)))


def fixture_mac_sign(path, *, change_payload=False):
    if path.is_dir():
        resources = path / "Contents/_CodeSignature/CodeResources"
        resources.parent.mkdir()
        resources.write_bytes(b"fixture resource seal")
        path, _ = bundle_executable(path)
    original = path.read_bytes()
    start = struct.unpack_from("<I", original, 40)[0]
    payload = original[48:start]
    if change_payload:
        payload = b"X" + payload[1:]
    path.write_bytes(fixture_mac_executable(payload, b"S" * 32))


def staging_fixture():
    source = {"repository": REPO, "pr": 123, "base_ref": "main", "base": "a" * 40,
              "head_ref": EPIC, "head": "b" * 40, "tree": "c" * 40, "archive_sha256": "d" * 64}
    review = {**source, "artifact_ref": "/sealed/code-review.json", "artifact_sha256": "e" * 64}
    return source, review


def authorization_fixture(review, expiry):
    return {"schema": RELEASE_AUTHORIZATION_SCHEMA, "review": review, "reviewer_id": 987,
            "approval_id": 456, "approval_body_sha256": "f" * 64, "expires_at": expiry}


def source_archive_fixture(*, helper_source=b"fixture helper source"):
    contents = io.BytesIO()
    with tarfile.open(fileobj=contents, mode="w") as archive:
        for directory in ("apps", "apps/client", str(TAURI_SOURCE), "config", "scripts"):
            entry = tarfile.TarInfo(directory)
            entry.type = tarfile.DIRTYPE
            archive.addfile(entry)
        for name, data in ((TAURI_CONFIG_SOURCE, b'{"bundle": {}}'),
                           (TAURI_SOURCE / "Info.ios.plist", plistlib.dumps({
                               "NSLocalNetworkUsageDescription": PURPOSE})),
                           (Path("config/tmux.conf"), b"fixture tmux configuration"),
                           (Path("apps/client/vite.config.ts"), b"fixture frontend configuration"),
                           (Path("scripts/w4_review_helper.swift"), helper_source)):
            entry = tarfile.TarInfo(str(name))
            entry.size = len(data)
            archive.addfile(entry, io.BytesIO(data))
    return contents.getvalue()


def self_test():
    phase = "04-direct-wi-fi-session-trial"
    epic = {"phaseDir": phase, "branch": EPIC}
    for key in ("04", phase):
        require_wifi_epic({"epics": {key: epic}})
        for field_name in ("phaseDir", "branch"):
            assert_holds(lambda: require_wifi_epic({"epics": {
                key: {**epic, field_name: "incorrect"}}}))
            assert_holds(lambda: require_wifi_epic({"epics": {
                key: {name: value for name, value in epic.items() if name != field_name}}}))
        assert_holds(lambda: require_wifi_epic({"epics": {key: None}}))
    for rows in ({}, {"unrelated": epic}, {"04": epic, phase: epic},
                 {"04": epic, phase: {**epic, "branch": "conflicting"}}):
        assert_holds(lambda: require_wifi_epic({"epics": rows}))
    assert_holds(lambda: require_wifi_epic({}))
    assert_holds(lambda: require_wifi_epic({"epics": []}))
    source, review = staging_fixture()
    landed = "1" * 40
    ancestry = {source["base"], source["head"]}

    def ancestry_git(*argv):
        assert argv[:3] == ("merge-base", "--is-ancestor", landed)
        if argv[3] not in ancestry:
            raise subprocess.CalledProcessError(1, argv)

    def snapshot_with_ancestry():
        require_landed_w3(landed, source["base"], source["head"], ancestry_git)
        return source.copy()

    def stage_with_ancestry():
        authorization = authorization_fixture(review, int(time.time()) + 600)
        return reviewed_stage(snapshot_with_ancestry, lambda _: authorization, lambda passing: lambda: passing,
                              lambda _, _recheck: "candidate", authorization["reviewer_id"])

    assert stage_with_ancestry()[0] == "candidate"
    for key in ("head", "base"):
        ancestry.remove(source[key])
        assert_holds(stage_with_ancestry)
        ancestry.add(source[key])

    with tempfile.TemporaryDirectory(prefix="w4-verifier-test-") as directory:
        root = Path(directory).resolve()
        codex = root / ".codex"
        install = codex / "shipyard"
        capabilities = install / "codex-capabilities.json"
        scripts = ("scripts/gate-trailer.cjs", "scripts/phase-code-review.cjs")
        (install / "scripts").mkdir(parents=True)
        for name in scripts:
            (install / name).write_bytes(b"fixture verifier")
        capabilities.write_bytes(b"{}")
        path = codex / "agents/.shipyard-manifest.json"
        path.parent.mkdir(mode=0o700)
        manifest = {"scriptsRoot": str(install), "codexHome": str(codex),
                    "capabilities_file": capabilities.name, "capabilities_digest": sha256(capabilities),
                    "bundle_files": list(scripts), "bundle_digests": {name: sha256(install / name) for name in scripts}}
        trusted = write_private(path, manifest)
        stage_verifier_bundle(codex, root / "trusted", trusted)
        entry = install / scripts[0]
        entry.write_bytes(b"substituted verifier")
        assert_holds(lambda: stage_verifier_bundle(codex, root / "modified", trusted))
        manifest["bundle_digests"][scripts[0]] = sha256(entry)
        path.write_text(json.dumps(manifest), encoding="utf-8")
        rejected = root / "substituted"
        assert_holds(lambda: stage_verifier_bundle(codex, rejected, trusted))
        assert not rejected.exists(), "Expectations were derived from an unauthenticated verifier manifest"

    with tempfile.TemporaryDirectory(prefix="w4-build-ledger-test-") as directory:
        ledger = Path(directory) / BUILD_NUMBER_LEDGER.name
        ledger.touch(mode=0o600)
        first, digest = reserve_build_number(ledger, hashlib.sha256(b"").hexdigest())
        second, digest = reserve_build_number(ledger, digest)
        assert (first, second) == ("1000.0.1", "1000.0.2")
        assert ledger.read_bytes() == b"1\n2\n" and digest == sha256(ledger)
    with tempfile.TemporaryDirectory(prefix="w4-baseline-test-") as directory:
        root = Path(directory)
        build_path = root / "build.json"
        report_path = root / "report.json"
        baseline = {"source": {"revision": "1" * 40, "tree": "2" * 40},
                    "bundle": {"bundle_id": BUNDLE, "helper_sha256": "3" * 64}}
        producer = write_private(build_path, baseline)
        report_digest = write_private(report_path, {
            "schema": 1, "outcome": "PASS", "hold": [], "fail": [],
            "events": [{"event": name} for name in ("setup", "w1_open", "relaunch", "claude_code_open", "codex_open")],
            "lifecycle": {"fixture": True}, "tested_build": {**baseline, "producer_sha256": producer},
        })
        assert validated_w3(report_path, report_digest, build_path)["producer_sha256"] == producer
        build_path.write_text(json.dumps({**baseline, "source": {**baseline["source"], "tree": "4" * 40}}))
        assert_holds(lambda: validated_w3(report_path, report_digest, build_path))
    print("W4 Wi-Fi trial self-test: PASS")


def assert_holds(operation):
    try:
        operation()
    except Hold:
        return
    raise AssertionError("Invalid trial input was accepted")


def evidence_fixture(artifact, *, phone_candidate=None):
    _, review = staging_fixture()
    team = "TEAMID0001"
    w3 = {"revision": "1" * 40, "tree": "2" * 40, "integration_commit": "3" * 40,
          "producer_sha256": "4" * 64, "evidence_sha256": "5" * 64}
    mac = {"bundle_id": BUNDLE, "bundle_version": "0.1.0", "artifact_sha256": sha256(artifact),
           "outer_app": {"team": team, "identifier": BUNDLE, "cdhash": "5a" * 20,
                         "executable_sha256": "6" * 64},
           "host_agent": {"team": team, "identifier": AGENT, "cdhash": "6a" * 20,
                          "executable_sha256": "7" * 64},
           "review_helper": {"team": team, "identifier": HELPER, "cdhash": "8" * 40}}
    phone = {"bundle_id": BUNDLE, "bundle_version": "1000.0.1", "executable": "RemoteSessions",
             "team": team, "identifier": BUNDLE,
             "cdhash": "9a" * 20, "artifact_sha256": "b" * 64}
    if phone_candidate is not None:
        phone_candidate.write_bytes(b"fixture iPhone candidate")
        phone["artifact_sha256"] = sha256(phone_candidate)
    manifest = {"schema": 1, "review": review, "w3": w3, "mac": mac, "phone": phone}
    binds = dict.fromkeys(ENABLED, "192.168.42.8:49152")
    def mac_sample(name, pid):
        host = mac["host_agent"]
        locator = "helpers/host-agent-" + host["executable_sha256"]
        sequence = MAC_CAPTURE_ORDER.index(name) + 1
        begin = pid * 100 + sequence * 2
        wall_begin = (begin + (20 if sequence >= 5 else 0)) if pid == 20 else 2100 + sequence * 20
        if name in ("helper_enabled", "keychain_denied"):
            wall_begin += 1
        if name == "codex_disabled":
            wall_begin += 20
        wall_end = wall_begin + (1 if pid == 20 else 10)
        tcp = {"pid": pid, "sockets": [
            {"descriptor": 11, "generation": f"{sequence:016x}", "state": "LISTEN",
             "local_endpoint": binds[name], "peer_port": None}
        ] if name in ENABLED else []}
        issue = {"helper_terminated": "pairing_unavailable", "keychain_denied": "key_store_unavailable",
                 "claude_before": "key_store_unavailable"}.get(name)
        path = "/Users/fixture" + OWNER_SOCKET_SUFFIX
        revision = {"claude_disabled": 3, "codex_before": 3, "codex_enabled": 4, "codex_disabled": 5}.get(name, 2)
        owner = {"peer_pid": pid, "socket_path": path, "endpoint": binds.get(name), "issue": issue,
                 "owner_generation": {"instance": str(uuid.UUID(int=pid)), "revision": revision},
                 "pairing_unconfirmed": False, "paired_phone_present": name == "claude_disabled",
                 "pairing_catalog_confirmed": name == "keychain_denied",
                 "observed_ns": begin * 1000 + 100}
        if name in ("claude_disabled", "codex_disabled"):
            owner["listener_closure"] = {"listener_generation": owner["owner_generation"] | {"revision": revision - 1},
                                         "closed_generation": owner["owner_generation"].copy()}
        terminating = {"pid": 30, "process_start": 2003, "kernel_cdhash": mac["review_helper"]["cdhash"]}
        next_helper = {"pid": 31, "process_start": 2007, "kernel_cdhash": mac["review_helper"]["cdhash"]}
        resumed = {"pid": 32, "process_start": 2250, "kernel_cdhash": mac["review_helper"]["cdhash"]}
        codex = {"pid": 33, "process_start": 2290, "kernel_cdhash": mac["review_helper"]["cdhash"]}
        helper = {"helper_enabled": terminating, "keychain_denied": next_helper, "claude_before": next_helper,
                  "claude_enabled": next_helper, "claude_resumed": resumed, "claude_disabled": resumed,
                  "codex_before": codex, "codex_enabled": codex, "codex_disabled": codex}.get(name)
        guard_output = f"p{pid}\nf7\nd0x100\nn{path}\n"
        if helper:
            helper_pid = helper["pid"]
            agent_socket = f"0x{helper_pid + 0x100:x}"
            guard_output += (f"f8\nd{agent_socket}\nn{path}\nf9\nd{agent_socket}\nn{path}\n"
                             f"p{helper_pid}\nf3\nd0x{helper_pid + 0x200:x}\nn->{agent_socket}\n")
        guard = {"exit": 0, "stdout": guard_output, "stderr": ""}
        return {**host, "stage": name, "source": "installed_launchd", "service_label": SERVICE,
                "bundle_id": BUNDLE, "bundle_version": mac["bundle_version"],
                "outer_app": mac["outer_app"].copy(),
                "architecture": "arm64", "pid": pid, "process_start": pid * 100,
                "kernel_cdhash": host["cdhash"], "packaged_executable_sha256": host["executable_sha256"],
                "executable_locator": locator, "mac_artifact_sha256": mac["artifact_sha256"],
                "provenance": PROCESS_PROVENANCE.copy(), "bundle_signature_verified": True,
                "agent_signature_verified": True, "stable_process": True,
                "capture_id": f"{sequence:032x}", "boot_session": "b" * 32,
                "collector_sequence": sequence,
                "tcp_output": {**deepcopy(tcp), "observed_ns": begin * 1000 + 250},
                "collector_output": {**deepcopy(tcp), "observed_ns": begin * 1000 + 300},
                "collector_recheck": {**deepcopy(tcp), "observed_ns": begin * 1000 + 500},
                "tcp_recheck": {**deepcopy(tcp), "observed_ns": begin * 1000 + 600},
                "guard_output": {**guard, "observed_ns": begin * 1000 + 200},
                "guard_recheck": {**guard, "observed_ns": begin * 1000 + 700},
                "owner_status": owner, "owner_status_recheck": {**deepcopy(owner), "observed_ns": begin * 1000 + 900},
                "helper_process": helper, "helper_recheck": deepcopy(helper),
                "helper_exit": {"process": terminating, "observed_ns": begin * 1000 + 950}
                if name == "helper_terminated" else None,
                "capture_begin_ns": begin * 1000, "capture_end_ns": (begin + 1) * 1000,
                "capture_begin_unix_us": wall_begin, "capture_end_unix_us": wall_end,
                "bind_method": "lsof installed PID TCP LISTEN", "listeners": [binds[name]] if name in ENABLED else [],
                "recheck": {"pid": pid, "process_start": pid * 100,
                            "kernel_cdhash": host["cdhash"], "executable_locator": locator}}

    mac_observations = {
        "services": [mac_sample(name, pid) for name, pid in zip(MAC_STAGES, (20, 21))],
        "binds": [mac_sample(name, 20 if name in BEFORE_RESTART_BINDS else 21)
                  for name in BIND_STAGES],
    }
    samples = {record["stage"]: record for record in mac_observations["services"] + mac_observations["binds"]}
    previous = None
    for name in MAC_CAPTURE_ORDER:
        record = samples[name]
        record["event_anchor"] = mac_event_anchor(record, previous, None, mac)
        previous = record
    initial = samples["before_restart"]
    enabled = samples["helper_enabled"]
    initial["guard_denial"] = {**guard_outcome_binding(initial), "reply": GUARD_DENIAL_REPLY.copy(),
                               "probe_pid": 40, "begin_ns": initial["capture_begin_ns"] + 350,
                               "observed_ns": initial["capture_begin_ns"] + 400}
    enabled["guard_refresh"] = {**guard_outcome_binding(enabled), "outcome": "refreshed",
                                 "helper_process": deepcopy(enabled["helper_process"]),
                                 "guard_channel": enabled["event_anchor"]["after"]["guard"].copy(),
                                 "event_unix_us": 2004, "observed_ns": enabled["capture_begin_ns"] + 400}
    journeys = [
        {"stage": name, "session_id": f"{i * 10 + 1:032x}", "runtime_id": f"{i * 10 + 2:032x}",
         "reconnected_session_id": f"{i * 10 + 1:032x}", "reconnected_runtime_id": f"{i * 10 + 2:032x}",
         "initial_view": f"{i * 10 + 3:032x}", "initial_epoch": f"{i * 10 + 4:032x}",
         "reconnected_view": f"{i * 10 + 5:032x}", "reconnected_epoch": f"{i * 10 + 6:032x}",
         "preapproval_metadata_rows": 0,
         "non_submitting_marker": "x", "marker_deliveries": 1,
         **dict.fromkeys(("selected_private_wifi", "reachable", "fingerprints_matched",
                          "exact_connection_approved", "read_only_redraw", "deliberately_acquired_control",
                          "mac_edit_after_disconnect", "mac_tmux_continued", "reconnect_redraw",
                          "no_second_runtime", "no_input_replay", "no_automatic_control",
                          "explicit_phone_repair"), True)} for i, name in enumerate(PROVIDERS)
    ]
    report = {
        "schema": 1, "review": review.copy(), "w3": w3.copy(),
        "artifacts": {"mac": mac["artifact_sha256"], "phone": phone["artifact_sha256"]},
        "local_network_purpose": PURPOSE, "foreground_privacy_permission": True, "endpoints": binds,
        "listener_disabled_after_each_run": True, "trial_pairing_revoked": True, "mac_local_use_after_revoke": True,
        "source_lifecycle": {"source": "disposable_archive_launchd_tmux", "command": "make check-runtime",
                             "exit": 0, "archive_sha256": review["archive_sha256"], "evidence_sha256": "1" * 64},
        "phone": {"physical": True, "model": "iPhone fixture", "ios_version": "26"},
        "mac_service_restart": {"before_pid": 20, "before_start": 2000, "after_pid": 21, "after_start": 2100},
        "signed_helper": {**mac["review_helper"], **dict.fromkeys(
            ("same_uid_non_helper_denied", "fresh_activation", "refreshed", "termination_retired_guard",
             "termination_closed_listener", "termination_preserved_mac_view"), True)},
        "keychain_denial": {"source": KEYCHAIN_SOURCE, "native_error": "AccessDenied",
                            "before_trusted_approval": True, "metadata_rows": 0, "views": 0, "grants": 0,
                            "listener_bound": False, "pid": 20, "process_start": 2000},
        "keychain_recovery": {"control_unclaimed": True,
                              "post_restart_attachment": {
                                  "session_id": journeys[0]["session_id"], "runtime_id": journeys[0]["runtime_id"],
                                  "view_id": "d" * 32, "attachment_epoch": "e" * 32,
                                  "mac_pid": 21, "mac_process_start": 2100, "endpoint": binds["claude_resumed"],
                              }},
        "providers": journeys,
    }
    return manifest, report, mac_observations


def retain_fixture_source_lifecycle(root, manifest, report):
    path = root.resolve() / "source-lifecycle.json"
    digest = write_private(path, {"platform": "darwin", "tmux": "tmux 3.8",
                                  "checks": list(SOURCE_LIFECYCLE_CHECKS), "cleanup": SOURCE_LIFECYCLE_CLEANUP})
    report["source_lifecycle"]["evidence_sha256"] = digest
    return {"source_lifecycle_report": path,
            "source_lifecycle_binding_digest": source_lifecycle_binding(manifest["review"]["archive_sha256"], digest)}


def retain_fixture_mac_captures(directory, observations, stages=MAC_CAPTURE_ORDER, *, before_seal=None,
                                before_capture=None, after_capture=None):
    directory.mkdir(mode=0o700, exist_ok=True)
    entries = {item["stage"]: item for item in observations["services"] + observations["binds"]}
    previous_digest = None
    for stage in stages:
        record = entries[stage]
        if "event_anchor" in record:
            record["event_anchor"]["previous_capture_sha256"] = previous_digest
        if before_capture:
            before_capture(record)
        if before_seal and stage in ATTACHMENT_SEALS:
            for attachment_stage in ATTACHMENT_SEALS[stage]:
                before_seal(attachment_stage)
            record["attachment_sha256"] = seal_attachment_observations(directory, record)
        previous_digest = write_private(mac_capture_path(directory, stage), record)
        if after_capture:
            after_capture(stage)
    return previous_digest


FIXTURE_PHONE_DEVICE = "12345678-9ABC-0123-4567-89ABCDEF0123"
FIXTURE_PHONE_ADDRESS = "192.168.42.9"


def fixture_socket_probe(sample, key):
    observed = sample[key]
    if key in ("guard_output", "guard_recheck"):
        return observed
    sockets = observed["sockets"]
    lines = [f'p{observed["pid"]}\n'] if sockets else []
    for item in sockets:
        name = item["local_endpoint"] or "*:*"
        if item["peer_port"] is not None:
            name += f'->{FIXTURE_PHONE_ADDRESS}:{item["peer_port"]}'
        lines.append(f'f{item["descriptor"]}\nd0x{item["generation"]}\nn{name}\n')
        if key in ("tcp_output", "tcp_recheck"):
            lines.append(f'TST={item["state"]}\n')
    return {"exit": 0 if sockets else 1, "stdout": "".join(lines), "stderr": "",
            "observed_ns": observed["observed_ns"]}


def collect_fixture_phone(directory, stage, manifest, previous_digest, *, lldb=False, candidate=None, pid=None,
                          live_export=True):
    device = FIXTURE_PHONE_DEVICE
    udid = "01234567-89abcdef01234567"
    debugger = Path("/fixture/Xcode/usr/bin/lldb")
    exported = b"fixture signed iPhone executable"
    phone = manifest["phone"]
    executable = "/private/var/containers/Bundle/Application/fixture/RemoteSessions.app/" + phone["executable"]
    receipt = directory / f"phone-{stage}.json"
    app = {"url": "file://" + str(Path(executable).parent), "bundleIdentifier": phone["bundle_id"],
           "bundleVersion": phone["bundle_version"], "architecture": "arm64"}
    if not lldb:
        app.update(teamIdentifier=phone["team"], cdHash=phone["cdhash"].upper())
    process = {"processIdentifier": pid if pid is not None else (11 if stage == "claude" else 12),
               "executable": "file://" + executable}
    stages = iter(PHONE_OBSERVATIONS)

    def capture_tool(*argv, **kwargs):
        if argv == ("/usr/bin/xcodebuild", "-version"):
            return b"Xcode fixture\nBuild version fixture\n"
        if argv == ("/usr/sbin/sysctl", "-n", "kern.bootsessionuuid"):
            return str(uuid.UUID("b" * 32)).encode()
        if argv == ("/usr/bin/xcrun", "--find", "lldb"):
            return str(debugger).encode()
        if argv[:5] == ("/usr/bin/xcrun", "devicectl", "list", "devices", "--json-output"):
            Path(argv[-1]).write_text(json.dumps({
                "info": {"commandType": "devicectl.list.devices", "outcome": "success", "arguments": argv[1:]},
                "result": {"devices": [{"identifier": device,
                                        "hardwareProperties": {"deviceType": "iPhone", "udid": udid}}]},
            }), encoding="utf-8")
            return b""
        suffix = next(stages)
        kind, _ = PHONE_OBSERVATIONS[suffix]
        path = phone_capture_path(directory, stage, suffix)
        arguments = phone_tool_arguments(suffix, device, phone["bundle_id"], path)
        assert argv == ("/usr/bin/xcrun", *arguments)
        result = {"apps.json": {"apps": [app]}, "launch.json": {"process": process},
                  "processes.json": {"runningProcesses": [process]}}[suffix]
        path.write_text(json.dumps({"info": {"commandType": f"devicectl.device.{kind}", "outcome": "success",
                                             "arguments": arguments},
                                    "result": {"deviceIdentifier": device, **result}}), encoding="utf-8")
        return b""

    capture_id = uuid.uuid4()

    def export(argv, *, pass_fds, **kwargs):
        assert argv[0] == debugger and "--no-lldbinit" in argv and f"device select {udid}" in argv
        assert f"device process attach --pid {process['processIdentifier']}" in argv
        assert kwargs["stdout"] == subprocess.DEVNULL and kwargs["check"] is True
        if live_export:
            api = Mock()
            stopped = api.debugger.GetSelectedTarget().GetProcess()
            stopped.GetState.return_value = api.eStateStopped
            stopped.GetProcessID.return_value = process["processIdentifier"]
            frame = stopped.GetSelectedThread().GetSelectedFrame()
            frame.EvaluateExpression.side_effect = [
                Mock(**{"GetObjectDescription.return_value": executable}), Mock(),
                Mock(**{"GetValueAsUnsigned.return_value": len(exported)}),
                Mock(**{"GetValueAsUnsigned.return_value": 1}),
            ]
            stopped.ReadMemory.return_value = exported
            stopped.Detach.return_value.Success.return_value = True
            fdopen = os.fdopen

            def inherit(fd, *args, **kwargs):
                assert fd in pass_fds
                return fdopen(os.dup(fd), *args, **kwargs)

            with patch.dict(sys.modules, {"lldb": api}), patch.object(os, "fdopen", side_effect=inherit):
                exec(argv[-1].removeprefix("script "), {})
            stopped.Detach.assert_called_once_with()
            return subprocess.CompletedProcess(argv, 0)
        observation = {
            "schema": PHONE_EXPORT_SCHEMA,
            "stage": stage, "capture_id": capture_id.hex, "device_identifier": device,
            "pid": process["processIdentifier"], "executable_path": executable,
            "launch_sha256": sha256(phone_capture_path(directory, stage, "launch.json")),
            "size": len(exported), "sha256": hashlib.sha256(exported).hexdigest(),
            "method": PHONE_EXPORT_METHOD, "detached": True,
        }
        binary = phone_capture_path(directory, stage, "lldb.arm64")
        binary.touch(mode=0o600)
        binary.write_bytes(exported)
        write_private(phone_capture_path(directory, stage, "lldb.json"), observation)
        return subprocess.CompletedProcess(argv, 0)

    args = argparse.Namespace(capture_phone=stage, observation_output=receipt, device=device,
                              expected_phone_receipt_sha256=previous_digest, phone_candidate=candidate)
    first_us = {"claude": 2011, "after_relaunch": 2251, "codex": 2311}[stage]
    predecessor, _ = retained_mac_capture(directory, PHONE_MAC_WINDOWS[stage][0])
    start_ns = predecessor["capture_end_ns"]
    with (patch(f"{__name__}.output", side_effect=capture_tool), patch.object(subprocess, "run", side_effect=export),
          patch("builtins.input", side_effect=AssertionError("iPhone collector must run LLDB directly")),
          patch.object(uuid, "uuid4", return_value=capture_id),
          patch.object(time, "time_ns", side_effect=iter(range(first_us * 1000, (first_us + 9) * 1000, 1000))),
          patch.object(time, "monotonic_ns", side_effect=iter(range(start_ns + 1, start_ns + 10))),
          patch("builtins.print")):
        digest = collect_phone(args, manifest)
    assert next(stages, None) is None
    return load(receipt), digest


def collect_fixture_disable(directory, manifest, sample, *, edit_events=None):
    stage = sample["stage"]
    args = argparse.Namespace(capture_mac=stage, installed_mac=directory / "fixture.app",
                              mac_candidate=directory / "mac.zip", observation_output=mac_capture_path(directory, stage))
    pid, start = process_key(sample)
    executable = directory / "agent"
    process = (pid, start, executable, sample["kernel_cdhash"])
    boot = str(uuid.UUID(sample["boot_session"]))
    samples = iter(MAC_SAMPLE_ORDER[1:-1])
    statuses = iter(sample[key] for key in ("owner_status", "owner_status_recheck"))
    ticks = [sample["capture_begin_ns"], sample["owner_status"]["observed_ns"],
             sample["owner_status_recheck"]["observed_ns"], sample["capture_end_ns"]]

    def owner_request(peer_pid, request):
        assert peer_pid == pid and request == b'{"wifi_owner":{"op":"status"}}\n'
        status = next(statuses)
        reply = {key: status[key] for key in ("endpoint", "issue", "owner_generation", "pairing_unconfirmed",
                                             "pairing_catalog_confirmed")}
        if "listener_closure" in status:
            reply["listener_closure"] = status["listener_closure"]
        if status["paired_phone_present"]:
            reply["paired_phone"] = str(uuid.UUID(hex="a" * 32))
        return {"wifi_owner": reply}

    def tool(*argv):
        if argv == ("/usr/sbin/sysctl", "-n", "kern.bootsessionuuid"):
            return boot.encode()
        assert stage == "codex_disabled" and argv[:3] == ("/usr/bin/log", "show", "--style")
        assert argv[argv.index("--process") + 1] == str(pid)
        assert REVOCATION_PREFIX in argv[argv.index("--predicate") + 1]
        if "revocation" in sample:
            native = {key: value for key, value in sample["revocation"].items() if key in REVOCATION_FIELDS}
        else:
            closure = sample["owner_status"]["listener_closure"]
            native = {"approved_phone_id": "a" * 32, "disposition": "revoked",
                      "owner_generation": closure["closed_generation"], "listener_closure": closure}
        event_time = sample["capture_begin_unix_us"] - 8
        event = {"eventType": "logEvent", "processID": pid, "processImagePath": str(executable), "bootUUID": boot,
                 "timestamp": f"1970-01-01 00:00:00.{event_time:06d}+0000",
                 "eventMessage": REVOCATION_PREFIX + json.dumps(native), "formatString": "private fixture data"}
        ticks.insert(0, sample["collector_output"]["observed_ns"] + 1)
        return json.dumps(edit_events(event, native) if edit_events else [event]).encode()

    identity = {key: sample[key] for key in (*APP_FIELDS, "outer_app", "identifier", "pid", "process_start",
                "kernel_cdhash", "service_label", "architecture", "executable_locator", "provenance",
                "executable_sha256", "packaged_executable_sha256", "mac_artifact_sha256",
                "bundle_signature_verified", "agent_signature_verified")}
    with (patch.multiple(sys.modules[__name__], output=tool, installed_app=lambda path: path,
                         launchd_pid=lambda: pid, process_identity=lambda _: process,
                         installed_mac_identity=lambda *_: identity, home_directory=lambda: Path("/Users/fixture"),
                         collect_helper_process=lambda _: sample["helper_process"], owner_socket_request=owner_request,
                         collect_sockets=lambda *_args, **_kwargs: fixture_socket_probe(sample, next(samples))),
          patch.object(uuid, "uuid4", return_value=uuid.UUID(sample["capture_id"])),
          patch.object(time, "monotonic_ns", side_effect=lambda: ticks.pop(0)),
          patch.object(time, "time_ns", side_effect=(
              sample["capture_begin_unix_us"] * 1000, sample["capture_end_unix_us"] * 1000))):
        return collect_mac(args, manifest)


def fixture_trial_connection_id(connection):
    return f"00000000000040008000{connection:012x}"


def retain_fixture_attachment_trial(directory, manifest, report, mac_samples, *, lldb_stages=(), candidate=None,
                                    edit_native_events=None, edit_trust_events=None, edit_inventory=None):
    directory = directory.resolve()
    phones, phone_digests = [], {}

    def collect_phone_at(mac_stage):
        for index, (phone_stage, (before, _)) in enumerate(PHONE_MAC_WINDOWS.items()):
            if mac_stage != before:
                continue
            previous = phone_digests[PHONE_STAGES[index - 1]] if index else None
            phone, phone_digests[phone_stage] = collect_fixture_phone(
                directory, phone_stage, manifest, previous, lldb=phone_stage in lldb_stages, candidate=candidate)
            phones.append(phone)

    def collect_mac_phone(mac):
        if mac["stage"] == "keychain_denied":
            observation = {"source": KEYCHAIN_SOURCE, "native_error": "AccessDenied", "event_message": KEYCHAIN_EVENT,
                           "pid": mac["pid"], "process_start": mac["process_start"], "boot_session": mac["boot_session"],
                           "capture_id": mac["capture_id"], "event_unix_us": 2008,
                           "observed_ns": mac["collector_output"]["observed_ns"] + 1}
            receipt = directory / KEYCHAIN_OBSERVATION_FILE
            digest = write_private(receipt, observation)
            mac["keychain_observation_sha256"] = report["keychain_denial"]["log_sha256"] = digest
            mac["keychain_observation_file"] = keychain_receipt_identity(receipt)
        if mac["stage"] not in MAC_PHONE_CHECKS:
            return
        stage, before = MAC_PHONE_CHECKS[mac["stage"]]
        predecessor = retained_mac_capture(directory, before)

        def capture_tool(*argv, **kwargs):
            path = mac_phone_check_path(directory, mac)
            arguments = phone_tool_arguments("processes.json", FIXTURE_PHONE_DEVICE,
                                             manifest["phone"]["bundle_id"], path)
            assert argv == ("/usr/bin/xcrun", *arguments)
            live = load(phone_capture_path(directory, stage, "processes.json"))
            live["info"]["arguments"] = arguments
            path.write_text(json.dumps(live), encoding="utf-8")
            return b""

        begin = mac["capture_begin_ns"]
        with (patch(f"{__name__}.output", side_effect=capture_tool),
              patch.object(time, "monotonic_ns", side_effect=(begin + 10, begin + 20))):
            mac["phone_check"] = collect_mac_phone_check(directory, mac, predecessor, manifest["phone"],
                                                         phone_digests[stage])

    journeys = unique_records(report["providers"], PROVIDERS)

    def collect(stage):
        phone_stage, bind_stage = ATTACHMENT_STAGES[stage]
        provider, prefix = stage.split("_", 1)
        bind, _ = retained_mac_capture(directory, bind_stage)
        if stage == "claude_resumed":
            ids = report["keychain_recovery"]["post_restart_attachment"]
        else:
            journey = journeys[provider]
            ids = {"session_id": journey["session_id"], "runtime_id": journey["runtime_id"],
                   "view_id": journey[f"{prefix}_view"], "attachment_epoch": journey[f"{prefix}_epoch"]}
        observation = attachment_path(directory, stage)
        args = argparse.Namespace(capture_attachment=stage, observation_output=observation,
                                  expected_phone_receipt_sha256=phone_digests[phone_stage])
        process = (*process_key(bind), directory / "agent", bind["kernel_cdhash"])
        target = {key: str(uuid.UUID(ids[key])) for key in ("session_id", "runtime_id")}
        row = {**target, "command": provider, "origin": "managed", "exited": False,
               "operation_id": ("1" if provider == "claude" else "2") * 32}
        inventory = {"result": "runtimes", "runtimes": [edit_inventory(stage, row) if edit_inventory else row]}
        observed = {"claude_initial": 2060, "claude_reconnected": 2070, "claude_resumed": 2274,
                    "codex_initial": 2334, "codex_reconnected": 2344}[stage]
        capture_times = (observed, observed, observed, observed + 2)
        connection = tuple(ATTACHMENT_STAGES).index(stage) + 1
        generation = {"claude_enabled": 1, "claude_resumed": 2, "codex_enabled": 3}[bind_stage]
        native = {key: ids[key] for key in ATTACHMENT_IDS}
        native.update(trial_connection_id=fixture_trial_connection_id(connection),
                      native_listener_generation=f"{generation:032x}",
                      endpoint=bind["listeners"][0], socket_descriptor=12, peer_port=49153,
                      socket_generation=f"{0x80 + connection:016x}")
        event = {"eventType": "logEvent", "processID": bind["pid"], "processImagePath": str(process[2]),
                 "bootUUID": str(uuid.UUID(bind["boot_session"])),
                 "timestamp": f"1970-01-01 00:00:00.{observed - 1:06d}+0000",
                 "eventMessage": ATTACHMENT_EVENT_PREFIX + "attached " + json.dumps(native)}
        phone = next(phone for phone in phones if phone["stage"] == phone_stage)
        _, phone_executable = phone_launch_target(directory, phone)
        initial = prefix == "initial"
        pin = "needs_host_pin" if initial else "pinned_match"
        host_trust = {"trial_connection_id": native["trial_connection_id"], "approved_phone_id": "a" * 32,
                      "pin_status": pin, "decision": "fresh_approval" if initial else "existing_approval"}
        phone_trust = {**{key: ids[key] for key in ATTACHMENT_IDS}, "trial_connection_id": native["trial_connection_id"],
                       "host_pin_sha256": "b" * 64, "pin_status": pin,
                       "decision": "fresh_pairing" if initial else "existing_pin"}
        host_event = {**event, "timestamp": f"1970-01-01 00:00:00.{observed - 2:06d}+0000",
                      "eventMessage": HOST_TRUST_PREFIX + json.dumps(host_trust)}
        phone_event = {**event, "processID": phone["launch_pid"], "processImagePath": str(phone_executable),
                       "eventMessage": PHONE_TRUST_PREFIX + json.dumps(phone_trust)}
        tcp = deepcopy(bind["tcp_output"])
        tcp["sockets"].append({"descriptor": native["socket_descriptor"], "generation": native["socket_generation"],
                               "state": "ESTABLISHED", "local_endpoint": native["endpoint"],
                               "peer_port": native["peer_port"]})
        raw_tcp = fixture_socket_probe({"tcp_output": tcp}, "tcp_output")

        def capture_log(*argv, **kwargs):
            udid = "00008003-012301230123ABCD"
            if argv[:4] == ("/usr/bin/xcrun", "devicectl", "list", "devices"):
                assert argv[4] == "--json-output"
                hardware = {"deviceType": "iPhone", "udid": udid}
                properties = ({"hardwareProperties": hardware} if initial
                              else {"properties": {"hardware": hardware}})
                Path(argv[5]).write_text(json.dumps({
                    "info": {"commandType": "devicectl.list.devices", "arguments": argv[1:], "outcome": "success"},
                    "result": {"devices": [{"identifier": FIXTURE_PHONE_DEVICE, **properties}]},
                }), encoding="utf-8")
                return b""
            if argv[:3] == ("/usr/bin/log", "collect", "--device-udid"):
                assert argv[3] == udid and PHONE_TRUST_PREFIX in argv[argv.index("--predicate") + 1]
                Path(argv[argv.index("--output") + 1]).mkdir()
                return b""
            assert argv[:3] == ("/usr/bin/log", "show", "--style")
            predicate = argv[argv.index("--predicate") + 1]
            for role, prefix, trust_event, trust in (
                ("host", HOST_TRUST_PREFIX, host_event, host_trust),
                ("phone", PHONE_TRUST_PREFIX, phone_event, phone_trust),
            ):
                if prefix in predicate:
                    assert ("--archive" in argv) == (role == "phone")
                    assert argv[argv.index("--process") + 1] == str(trust_event["processID"])
                    events = edit_trust_events(stage, role, trust_event, trust) if edit_trust_events else [trust_event]
                    return json.dumps(events).encode()
            events = edit_native_events(stage, event, native) if edit_native_events else [event]
            return json.dumps(events).encode()

        def capture_processes(path, suffix, device, bundle):
            assert suffix == "processes.json" and bundle == manifest["phone"]["bundle_id"]
            raw = load(phone_capture_path(directory, phone_stage, "processes.json"))
            assert raw["result"]["deviceIdentifier"] == device
            return raw["result"], None

        def capture_inventory(pid, request):
            assert pid == bind["pid"] and request == b'{"op":"list"}\n'
            return inventory

        with (patch("builtins.input", side_effect=[*(ids[key] for key in ATTACHMENT_IDS), bind["listeners"][0]]),
              patch(f"{__name__}.launchd_pid", return_value=bind["pid"]),
              patch(f"{__name__}.process_identity", return_value=process),
              patch(f"{__name__}.collect_sockets", return_value=raw_tcp),
              patch(f"{__name__}.owner_socket_request", side_effect=capture_inventory),
              patch(f"{__name__}.output", side_effect=capture_log),
              patch(f"{__name__}.run_phone_command", side_effect=capture_processes),
              patch.object(time, "time_ns", side_effect=(tick * 1000 for tick in capture_times))):
            collect_attachment(args, manifest)
        os.utime(observation, ns=((observed + 3) * 1000,) * 2)

    retain_fixture_mac_captures(directory, mac_samples, MAC_CAPTURE_ORDER[:-1], before_seal=collect,
                                before_capture=collect_mac_phone, after_capture=collect_phone_at)
    for stage in ATTACHMENT_SEALS["codex_disabled"]:
        collect(stage)
    final_mac_digest = collect_fixture_disable(directory, manifest, mac_samples["binds"][-1])
    mac_samples["binds"][-1], _ = retained_mac_capture(directory, "codex_disabled")
    first, after, _ = phones
    report["phone"]["device"] = first["device"]
    report["iphone_app_restart"] = {"before": first["launch_identity"], "after": after["launch_identity"]}
    report["keychain_recovery"]["post_restart_attachment"]["phone_launch_identity"] = after["launch_identity"]
    return phones, phone_digests, final_mac_digest


@contextmanager
def replace_fixture_evidence(path, replacement, *, mtime_ns=None):
    original = path.with_name(path.name + ".original")
    path.rename(original)
    try:
        if isinstance(replacement, Path):
            path.symlink_to(replacement)
        elif replacement is not None:
            path.touch(mode=0o600)
            path.write_bytes(replacement)
            timestamp = original.stat().st_mtime_ns if mtime_ns is None else mtime_ns
            os.utime(path, ns=(timestamp, timestamp))
        yield
    finally:
        path.unlink(missing_ok=True)
        original.rename(path)


def self_test_evidence():
    with tempfile.TemporaryDirectory(prefix="w4-evidence-test-") as scratch:
        root = Path(scratch)
        artifact = root / "mac.zip"
        artifact.write_bytes(b"fixture signed Mac artifact")
        phone_candidate = root / "phone.ipa"
        manifest, report, mac_samples = evidence_fixture(artifact, phone_candidate=phone_candidate)
        path = root / "candidate.json"
        path.write_text(json.dumps(manifest), encoding="utf-8")
        digest = sha256(path)
        retained = retained_manifest(path, digest, artifact)
        assert retained["mac"]["outer_app"] == manifest["mac"]["outer_app"]
        for key in manifest["mac"]["outer_app"]:
            changed = deepcopy(manifest)
            changed["mac"]["outer_app"].pop(key)
            assert_holds(lambda: validate_manifest(changed))
        captures = root / "captures"
        observation_path = captures / KEYCHAIN_OBSERVATION_FILE
        phone_captures = captures
        devices, phone_digests, final_mac_digest = retain_fixture_attachment_trial(
            captures, manifest, report, mac_samples)
        lifecycle = retain_fixture_source_lifecycle(root, manifest, report)

        def validate(owner_report, candidate, phone, mac, observation=observation_path, directory=captures):
            validate_evidence(owner_report, candidate, phone, mac, observation, directory, phone_captures,
                              phone_candidate, phone_receipt_digest=phone_digests["codex"],
                              final_mac_capture_digest=final_mac_digest, **lifecycle)

        validate(report, retained, devices, mac_samples)
        assert_holds(lambda: validate(report, retained, devices, mac_samples, directory=root))
        relabeled = deepcopy(mac_samples)
        relabeled["binds"][2] = {**relabeled["binds"][1], "stage": "keychain_denied"}
        assert_holds(lambda: validate(report, retained, devices, relabeled))
        reversed_binds = {**mac_samples, "binds": list(reversed(mac_samples["binds"]))}
        assert_holds(lambda: validate(report, retained, devices, reversed_binds))
        # A malformed collector output still holds if the same bytes appear in
        # the aggregate and the subsequent capture receipts use its new digest.
        claude_enabled_listener = next(entry["collector_output"] for entry in mac_samples["binds"]
                                       if entry["stage"] == "claude_enabled")
        bad_cases = (
            ("before_restart", {"outer_app": {}}),
            ("helper_enabled", {"outer_app": {**retained["mac"]["outer_app"], "cdhash": "0" * 40}}),
            ("codex_enabled", {"outer_app": {**retained["mac"]["outer_app"], "executable_sha256": "0" * 64}}),
            ("keychain_denied", {"capture_id": mac_samples["binds"][1]["capture_id"]}),
            ("keychain_denied", {"collector_sequence": mac_samples["binds"][1]["collector_sequence"]}),
            ("keychain_denied", {"event_anchor": {**mac_samples["binds"][2]["event_anchor"],
                                                  "event": MAC_EVENTS["helper_terminated"]}}),
            ("claude_before", {"capture_begin_ns": mac_samples["binds"][2]["capture_begin_ns"]}),
            ("claude_enabled", {"collector_output": {**claude_enabled_listener, "pid": 21}}),
            ("claude_enabled", {"collector_output": {**claude_enabled_listener, "sockets": []}}),
            ("helper_terminated", {"transition_error": "fixture collector failure"}),
            ("claude_enabled", {"capture_end_unix_us": 2101}),
            ("after_restart", {"boot_session": "c" * 32}),
            ("after_restart", {"capture_begin_unix_us": 2099}),
        )
        for index, (stage, update) in enumerate(bad_cases):
            changed = deepcopy(mac_samples)
            next(item for item in changed["services"] + changed["binds"] if item["stage"] == stage).update(update)
            directory = root / f"bad-capture-{index}"
            retain_fixture_mac_captures(directory, changed)
            assert_holds(lambda: validate(report, retained, devices, changed, directory=directory))
        # Identical parsed content with changed retained bytes breaks the
        # following capture's predecessor anchor.
        capture_file = mac_capture_path(captures, "claude_before")
        original = capture_file.read_bytes()
        capture_file.write_bytes(original + b"\n")
        assert_holds(lambda: validate(report, retained, devices, mac_samples))
        capture_file.write_bytes(original)
        for index, (stage, key) in enumerate((("helper_enabled", "event_anchor"),
                                              ("helper_enabled", "guard_output"),
                                              ("helper_terminated", "helper_exit"),
                                              ("claude_disabled", "owner_status"),
                                              ("codex_disabled", "tcp_output"))):
            missing = deepcopy(mac_samples)
            bind = next(item for item in missing["binds"] if item["stage"] == stage)
            del bind[key]
            directory = root / f"missing-transition-{index}"
            retain_fixture_mac_captures(directory, missing)
            assert_holds(lambda: validate(report, retained, devices, missing, directory=directory))

        replay = deepcopy(mac_samples)
        helper_enabled = next(item for item in replay["binds"] if item["stage"] == "helper_enabled")
        claude_enabled = next(item for item in replay["binds"] if item["stage"] == "claude_enabled")
        for key in MAC_SAMPLE_ORDER:
            claude_enabled[key] = helper_enabled[key]
        directory = root / "replayed-observation"
        retain_fixture_mac_captures(directory, replay)
        assert_holds(lambda: validate(report, retained, devices, replay, directory=directory))

        guard_cases = (
            ("helper_enabled", lambda sample: sample.replace("n->0x11e\n", "n->(none)\n")),
            ("helper_enabled", lambda sample: sample.replace("/Users/fixture", "/Users/other")),
            ("helper_enabled", lambda sample: sample.replace("d0x21e\nn->0x11e", "d0x11e\nn->0x11e")),
            ("helper_enabled", lambda sample: re.sub(r"^f7\nd0x100\nn[^\n]+\n", "", sample, flags=re.MULTILINE)),
            ("claude_disabled", lambda sample: sample.replace("0x120", "0x172").replace("0x220", "0x272")),
            ("helper_terminated", lambda sample: sample + "f8\nd0x11e\nn->(none)\n"),
        )
        for index, (stage, change) in enumerate(guard_cases):
            changed = deepcopy(mac_samples)
            bind = next(item for item in changed["binds"] if item["stage"] == stage)
            for key in ("guard_output", "guard_recheck"):
                original = bind[key]["stdout"]
                bind[key]["stdout"] = change(original)
                require(bind[key]["stdout"] != original, "Guard fixture did not change the retained sample")
            directory = root / f"wrong-guard-{index}"
            retain_fixture_mac_captures(directory, changed)
            with unittest.TestCase().assertRaisesRegex(Hold, "installed listener|Installed agent Unix socket"):
                validate(report, retained, devices, changed, directory=directory)

        unchanged_guard = deepcopy(mac_samples)
        previous, current = unchanged_guard["binds"][6:8]
        for key in ("helper_process", "helper_recheck"):
            current[key] = previous[key]
        for key in ("guard_output", "guard_recheck"):
            current[key]["stdout"] = previous[key]["stdout"]
        directory = root / "replayed-off-guard"
        retain_fixture_mac_captures(directory, unchanged_guard)
        with unittest.TestCase().assertRaisesRegex(Hold, "Missing or inconsistent installed listener"):
            validate(report, retained, devices, unchanged_guard, directory=directory)

        stale_helper = deepcopy(mac_samples)
        previous, current = stale_helper["binds"][6:8]
        for key in ("helper_process", "helper_recheck"):
            current[key]["process_start"] = previous["capture_end_unix_us"] - 1
        directory = root / "stale-guard-helper"
        retain_fixture_mac_captures(directory, stale_helper)
        with unittest.TestCase().assertRaisesRegex(Hold, "helper predates the preceding capture"):
            validate(report, retained, devices, stale_helper, directory=directory)

        relabeled_disable = deepcopy(mac_samples)
        enabled, termination = relabeled_disable["binds"][:2]
        for key in ("helper_process", "helper_recheck"):
            termination[key] = enabled[key]
        for key in ("guard_output", "guard_recheck"):
            termination[key]["stdout"] = enabled[key]["stdout"]
        for key in ("owner_status", "owner_status_recheck"):
            termination[key]["issue"] = None
        termination["helper_exit"] = None
        termination["event_anchor"] = mac_event_anchor(termination, enabled, None, manifest["mac"])
        directory = root / "disable-relabeled-as-helper-exit"
        retain_fixture_mac_captures(directory, relabeled_disable)
        with unittest.TestCase().assertRaisesRegex(Hold, "Observed disable for helper_terminated"):
            validate(report, retained, devices, relabeled_disable, directory=directory)

        replayed_guard = deepcopy(mac_samples)
        enabled, terminated, denied = replayed_guard["binds"][:3]
        for key in ("guard_output", "guard_recheck"):
            denied[key]["stdout"] = enabled[key]["stdout"].replace("p30\n", "p31\n")
        denied["event_anchor"] = mac_event_anchor(denied, terminated, None, manifest["mac"])
        directory = root / "replayed-retired-guard"
        retain_fixture_mac_captures(directory, replayed_guard)
        with unittest.TestCase().assertRaisesRegex(Hold, "Reused retired review guard channel"):
            validate(report, retained, devices, replayed_guard, directory=directory)

        mixed = deepcopy(mac_samples)
        resumed, codex_enabled = mixed["binds"][5], mixed["binds"][8]
        codex_enabled["collector_recheck"]["sockets"] = resumed["collector_recheck"]["sockets"]
        directory = root / "mixed-listener-generations"
        retain_fixture_mac_captures(directory, mixed)
        with unittest.TestCase().assertRaisesRegex(Hold, "Installed listener generation changed"):
            validate(report, retained, devices, mixed, directory=directory)

        mixed = deepcopy(mac_samples)
        resumed, codex_enabled = mixed["binds"][5], mixed["binds"][8]
        codex_enabled["tcp_recheck"]["sockets"] = resumed["tcp_recheck"]["sockets"]
        directory = root / "mixed-tcp-generations"
        retain_fixture_mac_captures(directory, mixed)
        with unittest.TestCase().assertRaisesRegex(Hold, "TCP listening state does not match"):
            validate(report, retained, devices, mixed, directory=directory)

        for stage, probe, generation, state in (
            ("helper_enabled", "tcp_output", 2, "CLOSED"),
            ("claude_disabled", "tcp_recheck", 0xaa, "LISTEN"),
            ("helper_terminated", "tcp_output", 0xbb, "LISTEN"),
        ):
            changed = deepcopy(mac_samples)
            bind = next(item for item in changed["binds"] if item["stage"] == stage)
            bind[probe]["sockets"] = [{"descriptor": 11, "generation": f"{generation:016x}", "state": state,
                                       "local_endpoint": "192.168.42.8:49152", "peer_port": None}]
            directory = root / f"contradictory-tcp-{stage}"
            retain_fixture_mac_captures(directory, changed)
            with unittest.TestCase().assertRaisesRegex(Hold, "TCP listening state does not match"):
                validate(report, retained, devices, changed, directory=directory)

        missing_state = deepcopy(mac_samples)
        tcp = missing_state["binds"][0]["tcp_output"]
        del tcp["sockets"][0]["state"]
        directory = root / "missing-tcp-state"
        retain_fixture_mac_captures(directory, missing_state)
        with unittest.TestCase().assertRaisesRegex(Hold, "Invalid retained TCP socket fields"):
            validate(report, retained, devices, missing_state, directory=directory)

        changed = deepcopy(mac_samples)
        before, enabled = changed["binds"][7:9]
        existing_socket = {**enabled["tcp_recheck"]["sockets"][0], "state": "ESTABLISHED", "peer_port": 49153}
        before["tcp_recheck"]["sockets"] = [existing_socket]
        directory = root / "preexisting-listener-generation"
        retain_fixture_mac_captures(directory, changed)
        with unittest.TestCase().assertRaisesRegex(Hold, "already owned the enabled listener generation"):
            validate(report, retained, devices, changed, directory=directory)

        for before_index, after_index, probe in ((0, 1, "tcp_output"), (5, 6, "tcp_recheck")):
            changed = deepcopy(mac_samples)
            enabled, retired = changed["binds"][before_index], changed["binds"][after_index]
            old_socket = {**enabled["collector_output"]["sockets"][0], "descriptor": 12,
                          "state": "ESTABLISHED", "peer_port": 49153}
            retired[probe]["sockets"] = [old_socket]
            directory = root / f"unretired-listener-{after_index}"
            retain_fixture_mac_captures(directory, changed)
            with unittest.TestCase().assertRaisesRegex(Hold, "still owns the preceding listener generation"):
                validate(report, retained, devices, changed, directory=directory)

        reused = deepcopy(mac_samples)
        entries = {item["stage"]: item for item in reused["services"] + reused["binds"]}
        for key in ("tcp_output", "collector_output", "collector_recheck", "tcp_recheck"):
            entries["codex_enabled"][key]["sockets"] = entries["claude_resumed"][key]["sockets"]
        previous = None
        for stage in MAC_CAPTURE_ORDER:
            entry = entries[stage]
            entry["event_anchor"] = mac_event_anchor(entry, previous, None, manifest["mac"])
            previous = entry
        directory = root / "reused-generation"
        retain_fixture_mac_captures(directory, reused)
        with unittest.TestCase().assertRaisesRegex(Hold, "Reused installed listener generation"):
            validate(report, retained, devices, reused, directory=directory)

        for index, (stage, issue) in enumerate((("helper_terminated", None),
                                                 ("claude_disabled", "interface_lost"),
                                                 ("codex_enabled", "key_store_unavailable"))):
            changed = deepcopy(mac_samples)
            bind = next(item for item in changed["binds"] if item["stage"] == stage)
            for key in ("owner_status", "owner_status_recheck"):
                bind[key]["issue"] = issue
            directory = root / f"wrong-native-transition-{index}"
            retain_fixture_mac_captures(directory, changed)
            assert_holds(lambda: validate(report, retained, devices, changed, directory=directory))

        crossed = deepcopy(mac_samples)
        disabled = next(item for item in crossed["binds"] if item["stage"] == "codex_disabled")
        other = next(item for item in crossed["binds"] if item["stage"] == "claude_resumed")
        disabled["event_anchor"]["before"]["listener"] = other["event_anchor"]["after"]["listener"]
        directory = root / "crossed-generation"
        retain_fixture_mac_captures(directory, crossed)
        assert_holds(lambda: validate(report, retained, devices, crossed, directory=directory))
        with replace_fixture_evidence(observation_path, None):
            assert_holds(lambda: validate(report, retained, devices, mac_samples))

        alternate = root / "alternate.zip"
        alternate.write_bytes(b"another fixture signed Mac artifact")
        assert_holds(lambda: retained_manifest(path, digest, alternate))
        substitute = deepcopy(manifest)
        substitute["mac"]["artifact_sha256"] = sha256(alternate)
        substitute["mac"]["host_agent"]["cdhash"] = "2" * 40
        path.write_text(json.dumps(substitute), encoding="utf-8")
        assert_holds(lambda: retained_manifest(path, digest, alternate))

        mismatches = dict(bundle_id="dev.other.app", bundle_version="1000.0.2",
                          team="OTHER00001", cdhash="e" * 40)
        for stage in range(len(PHONE_STAGES)):
            for key, wrong in mismatches.items():
                changed = deepcopy(devices)
                changed[stage].pop(key)
                assert_holds(lambda: validate(report, manifest, changed, mac_samples))
                changed[stage][key] = wrong
                assert_holds(lambda: validate(report, manifest, changed, mac_samples))
                changed[stage][key] = []
                assert_holds(lambda: validate(report, manifest, changed, mac_samples))
        for key in (*APP_FIELDS, "executable"):
            changed = deepcopy(manifest)
            changed["phone"].pop(key)
            assert_holds(lambda: validate_manifest(changed))
            changed["phone"][key] = []
            assert_holds(lambda: validate_manifest(changed))

        mismatches.update(kernel_cdhash="a" * 40, executable_sha256="b" * 64, identifier="other.host",
                          pid=99, process_start=9999, provenance={"executable_method": "proc_pidpath"},
                          architecture="x86_64", packaged_executable_sha256="b" * 64)
        for stage in range(len(MAC_STAGES)):
            for key, wrong in mismatches.items():
                changed = deepcopy(mac_samples)
                changed["services"][stage].pop(key)
                assert_holds(lambda: validate(report, manifest, devices, changed))
                changed["services"][stage][key] = wrong
                assert_holds(lambda: validate(report, manifest, devices, changed))
        for field_name in ("binds", "services"):
            changed = deepcopy(mac_samples)
            changed[field_name].pop()
            assert_holds(lambda: validate(report, manifest, devices, changed))
            changed[field_name].append(changed[field_name][0])
            assert_holds(lambda: validate(report, manifest, devices, changed))
        changed = deepcopy(mac_samples)
        for name in ("pid", "process_start", "recheck"):
            changed["binds"][0][name] = changed["services"][1][name]
        assert_holds(lambda: validate(report, manifest, devices, changed))
        changed = deepcopy(mac_samples)
        changed["services"][0]["source"] = report["source_lifecycle"]["source"]
        assert_holds(lambda: validate(report, manifest, devices, changed))
        changed = deepcopy(devices)
        changed[2]["device"] = "iphone-" + "2" * 24
        assert_holds(lambda: validate(report, manifest, changed, mac_samples))
        changed[2] = deepcopy(changed[0])
        assert_holds(lambda: validate(report, manifest, changed, mac_samples))
        assert_holds(lambda: validate(report, manifest, changed[:2], mac_samples))
        for key in ("keychain_denial", "keychain_recovery", "iphone_app_restart", "mac_service_restart"):
            changed_report = deepcopy(report)
            changed_report.pop(key)
            assert_holds(lambda: validate(changed_report, manifest, devices, mac_samples))
        changed_report = deepcopy(report)
        recovery = changed_report["keychain_recovery"]
        recovery.pop("post_restart_attachment")
        recovery["fresh_view"] = True
        assert_holds(lambda: validate(changed_report, manifest, devices, mac_samples))
        wrong_restart = {"session_id": "9" * 32, "runtime_id": "9" * 32, "view_id": "0" * 32,
                         "attachment_epoch": "0" * 32, "mac_pid": 20, "mac_process_start": 2000,
                         "phone_launch_identity": devices[0]["launch_identity"], "endpoint": "10.0.0.1:49152"}
        for key, wrong in wrong_restart.items():
            changed_report = deepcopy(report)
            attachment = changed_report["keychain_recovery"]["post_restart_attachment"]
            attachment.pop(key)
            assert_holds(lambda: validate(changed_report, manifest, devices, mac_samples))
            attachment[key] = wrong
            assert_holds(lambda: validate(changed_report, manifest, devices, mac_samples))
        for stage in ("initial", "reconnected"):
            for key, suffix in (("view_id", "view"), ("attachment_epoch", "epoch")):
                changed_report = deepcopy(report)
                attachment = changed_report["keychain_recovery"]["post_restart_attachment"]
                attachment[key] = report["providers"][0][f"{stage}_{suffix}"]
                assert_holds(lambda: validate(changed_report, manifest, devices, mac_samples))
        changed_report = deepcopy(report)
        changed_report["providers"].pop()
        assert_holds(lambda: validate(changed_report, manifest, devices, mac_samples))
        changed_report = deepcopy(report)
        changed_report["providers"][1]["runtime_id"] = changed_report["providers"][0]["runtime_id"]
        changed_report["providers"][1]["reconnected_runtime_id"] = changed_report["providers"][1]["runtime_id"]
        assert_holds(lambda: validate(changed_report, manifest, devices, mac_samples))
        changed = deepcopy(mac_samples)
        next(bind for bind in changed["binds"] if bind["stage"] == "keychain_denied")["listeners"] = ["10.0.0.1:49152"]
        assert_holds(lambda: validate(report, manifest, devices, changed))
    print("W4 Wi-Fi trial evidence self-test: PASS")


def fixture_grader_args(root, mac, manifest, report, phones, mac_samples, directory, phone_digest, final_mac_digest):
    manifest_path = root / "candidate.json"
    manifest_digest = write_private(manifest_path, manifest)
    report_path = root / "report.json"
    phones_path = root / "phones.json"
    macs_path = root / "macs.json"
    write_private(report_path, report)
    write_private(phones_path, phones)
    write_private(macs_path, mac_samples)
    return ["w4_wifi_trial.py", "--validate-evidence", str(report_path),
            "--candidate-manifest", str(manifest_path), "--mac-candidate", str(mac),
            "--expected-candidate-manifest-sha256", manifest_digest,
            "--device-observations", str(phones_path), "--phone-capture-dir", str(directory),
            "--expected-phone-receipt-sha256", phone_digest,
            "--mac-service-observations", str(macs_path), "--mac-capture-dir", str(directory),
            "--expected-final-mac-capture-sha256", final_mac_digest,
            "--keychain-denial-observation", str(directory / KEYCHAIN_OBSERVATION_FILE)]


class TrialTests(unittest.TestCase):
    @unittest.skipUnless(hasattr(os, "chflags"), "handoff protection uses macOS file flags")
    def test_transferred_candidate_handoff(self):
        with tempfile.TemporaryDirectory(prefix="w4-handoff-") as directory, ExitStack() as cleanup:
            scratch = Path(directory).resolve()
            root = scratch / "received"
            root.mkdir(mode=0o700)
            checkout = scratch / "destination/review"
            checkout.mkdir(parents=True)
            source = root / "source.tar"
            mac = root / "mac.zip"
            phone = root / "phone.ipa"
            source.write_bytes(b"source archive")
            mac.write_bytes(b"signed Mac ZIP")
            manifest, _, _ = evidence_fixture(mac, phone_candidate=phone)
            review = manifest["review"]
            review["archive_sha256"] = sha256(source)
            context = {"worktree": str(checkout), "graph": str(checkout.parent / "graph"),
                       "reviewer_id": 987, "tools": {"bin/gh": "a" * 64},
                       "expected_verifier_install_sha256": "b" * 64}
            manifest["installed_review_context"] = context
            binding = root / CANDIDATE_BINDING_FILE
            manifest["mac"]["candidate_binding_sha256"] = write_private(binding, {
                "payload": base64.b64encode(candidate_binding_payload(review, manifest["mac"])).decode(),
                "signature": base64.b64encode(bytes(64)).decode(),
            })
            path = root / "candidate.json"
            digest = write_private(path, manifest)
            manifest_bytes = path.read_bytes()
            response = authorization_fixture(review, int(time.time()) + 600)
            authority = RELEASE_KIT / "w4-release-authority"
            argv = ["w4_wifi_trial.py", "--verify-handoff", "--candidate-manifest", str(path),
                    "--release-worktree", str(checkout)]
            received = (path, binding, source, mac, phone)

            def clear_protection():
                for entry in (root, *received):
                    if entry.exists():
                        flags = entry.lstat().st_flags
                        if flags & stat.UF_IMMUTABLE:
                            set_input_flags(entry, flags & ~stat.UF_IMMUTABLE)

            cleanup.callback(clear_protection)

            def invoke(expected=digest, *, hold=None, command=argv):
                args = command + (["--expected-candidate-manifest-sha256", expected] if expected else [])
                with (patch.object(sys, "argv", args), patch.object(sys, "stderr", io.StringIO()) as errors,
                      patch.object(sys, "stdout", io.StringIO()) as printed):
                    self.assertEqual(main(), 2 if hold else 0, errors.getvalue())
                    if hold:
                        self.assertIn(hold, errors.getvalue())
                        self.assertEqual(printed.getvalue(), "")
                    else:
                        self.assertIn("handoff: PASS", printed.getvalue())
                        self.assertIn(f"W4_VERIFIED_CANDIDATE={root}\n", printed.getvalue())
                        self.assertIn(f"W4_SOURCE_ARCHIVE_SHA256={review['archive_sha256']}", printed.getvalue())
                        self.assertIn(f"W4_IPHONE_BUNDLE_VERSION={manifest['phone']['bundle_version']}",
                                      printed.getvalue())

            with (patch(f"{__name__}.retained_release_authority", return_value=authority) as retained,
                  patch.object(subprocess, "run") as process,
                  patch(f"{__name__}.validate_manifest", wraps=validate_manifest) as validate,
                  patch(f"{__name__}.sha256", wraps=sha256) as hash_artifact):
                invoke(None, hold="independently retained digest")
                invoke("0" * 64, hold="retained manifest SHA-256 mismatch")
                path.write_bytes(b"not JSON")
                invoke(hold="retained manifest SHA-256 mismatch")
                path.unlink()
                invoke(hold="required artifact")
                path.write_bytes(manifest_bytes)
                validate.assert_not_called()
                hash_artifact.assert_not_called()

                for artifact, mismatch in (
                    (source, "reviewed source archive"), (mac, "staged Mac artifact"),
                    (phone, "staged iPhone artifact"),
                ):
                    with self.subTest(artifact=artifact.name):
                        original = artifact.read_bytes()
                        artifact.unlink()
                        invoke(hold="required artifact")
                        artifact.write_bytes(b"changed")
                        invoke(hold=mismatch)
                        artifact.write_bytes(original)

                moved_phone = phone.rename(root / "copied.ipa")
                phone.symlink_to(moved_phone)
                invoke(hold="Invalid received phone.ipa")
                phone.unlink()
                moved_phone.rename(phone)

                other_checkout = scratch / "other/review"
                other_checkout.mkdir(parents=True)
                invoke(command=argv[:-1] + [str(other_checkout)], hold="Destination checkout differs")
                retained.assert_not_called()
                process.assert_not_called()

                retained.side_effect = Hold("Release authority unavailable")
                invoke(hold="Release authority unavailable")
                process.assert_not_called()
                retained.side_effect = None

                process.return_value = subprocess.CompletedProcess([authority], 2, b"")
                invoke(hold="External live review authority rejected")
                for current_review in ({**review, "artifact_ref": "/other/sealed.json"},
                                       {**review, "artifact_sha256": "0" * 64}):
                    process.return_value = subprocess.CompletedProcess(
                        [authority], 0, json.dumps({**response, "review": current_review}).encode())
                    invoke(hold="review mismatch")
                process.return_value = subprocess.CompletedProcess(
                    [authority], 0, json.dumps({**response, "reviewer_id": 988}).encode())
                invoke(hold="reviewer_id mismatch")
                process.return_value = subprocess.CompletedProcess(
                    [authority], 0, json.dumps({**response, "expires_at": int(time.time())}).encode())
                invoke(hold="independent approval is stale")
                process.return_value = subprocess.CompletedProcess([authority], 0, json.dumps(response).encode())
                for artifact in received:
                    with self.subTest(replaced_during_authorization=artifact.name):
                        original = artifact.read_bytes()
                        replacement = scratch / "replacement"
                        replacement.write_bytes(b"replaced while live approval was pending")

                        def replace_pending(*_args, **_kwargs):
                            for entry in (root, *received):
                                self.assertTrue(entry.lstat().st_flags & stat.UF_IMMUTABLE, entry)
                            with self.assertRaises(PermissionError):
                                replacement.replace(artifact)
                            set_input_flags(root, root.lstat().st_flags & ~stat.UF_IMMUTABLE)
                            set_input_flags(artifact, artifact.lstat().st_flags & ~stat.UF_IMMUTABLE)
                            replacement.replace(artifact)
                            return process.return_value

                        process.side_effect = replace_pending
                        invoke(hold="Received candidate custody changed")
                        for entry in (root, *received):
                            self.assertFalse(entry.lstat().st_flags & stat.UF_IMMUTABLE, entry)
                        artifact.write_bytes(original)

                process.side_effect = None
                invoke()
                for entry in (root, *received):
                    self.assertTrue(entry.lstat().st_flags & stat.UF_IMMUTABLE, entry)
                invoke()
                self.assertEqual(process.call_args.args, ([authority],))
                self.assertEqual(decode(process.call_args.kwargs["input"]), {
                    **context, "source": {key: review[key] for key in SOURCE_KEYS}, "review": review,
                    "team": manifest["mac"]["outer_app"]["team"],
                })

    def test_retained_guard_outcomes(self):
        with tempfile.TemporaryDirectory(prefix="w4-retained-guard-") as scratch:
            root = Path(scratch).resolve()
            artifact = root / "mac.zip"
            artifact.write_bytes(b"fixture Mac candidate")
            manifest, report, observations = evidence_fixture(artifact)
            initial, enabled = observations["services"][0], observations["binds"][0]
            denial, refresh = initial["guard_denial"], enabled["guard_refresh"]
            app = root / APP
            native = {"eventType": "logEvent", "processID": refresh["helper_process"]["pid"],
                      "processImagePath": str(app / "Contents/Helpers/w4-review-helper"),
                      "bootUUID": str(uuid.UUID(enabled["boot_session"])),
                      "eventMessage": GUARD_REFRESH_PREFIX + str(enabled["pid"]),
                      "timestamp": "1970-01-01 00:00:00.002004+0000", "ignored": "private log data"}
            with (patch(f"{__name__}.owner_socket_request", return_value=GUARD_DENIAL_REPLY) as request,
                  patch.object(os, "getpid", return_value=denial["probe_pid"]),
                  patch.object(time, "monotonic_ns", side_effect=[denial["begin_ns"], denial["observed_ns"]])):
                self.assertEqual(collect_guard_denial(initial), denial)
                request.assert_called_once_with(initial["pid"], b'{"w4_review":{"op":"guard"}}\n')
            for reply in ({"op": "challenge"}, GUARD_DENIAL_REPLY | {"challenge": "unexpected"}):
                with patch(f"{__name__}.owner_socket_request", return_value=reply):
                    with self.assertRaisesRegex(Hold, "exact guard denial"):
                        collect_guard_denial(initial)
            with (patch(f"{__name__}.output", return_value=json.dumps([native]).encode()),
                  patch.object(time, "monotonic_ns", return_value=refresh["observed_ns"])):
                self.assertEqual(collect_guard_refresh(enabled, initial, app), refresh)
            for events, reason in (
                ([], "Missing or ambiguous native guard refresh"),
                ([native, native], "Missing or ambiguous native guard refresh"),
                ([native | {"eventMessage": GUARD_REFRESH_PREFIX + "999"}], "eventMessage mismatch"),
                ([native | {"processID": initial["pid"]}], "processID mismatch"),
                ([native | {"processImagePath": "/different/helper"}], "processImagePath mismatch"),
                ([native | {"bootUUID": str(uuid.uuid4())}], "different Mac boot"),
                ([native | {"timestamp": "1970-01-01 00:00:00.002003+0000"}], "Missing or ambiguous native guard refresh"),
            ):
                with (self.subTest(events=events),
                      patch(f"{__name__}.output", return_value=json.dumps(events).encode()),
                      self.assertRaisesRegex(Hold, reason)):
                    collect_guard_refresh(enabled, initial, app)

            def grade(samples, directory):
                digest = retain_fixture_mac_captures(directory, samples)
                validate_mac_samples(samples, manifest["mac"], report, directory, final_capture_digest=digest)

            directory = root / "valid"
            _, _, digest = retain_fixture_attachment_trial(directory, manifest, report, observations)
            validate_mac_samples(observations, manifest["mac"], report, directory, final_capture_digest=digest)
            for number, (group, field_name, replacement, reason) in enumerate((
                ("services", "guard_denial", None, "Missing guard_denial"),
                ("binds", "guard_refresh", None, "Missing guard_refresh"),
                ("services", "guard_denial", refresh, "capture_id mismatch"),
                ("binds", "guard_refresh", denial, "capture_id mismatch"),
                ("services", "guard_denial", denial | {"boot_session": "c" * 32}, "boot_session mismatch"),
                ("binds", "guard_refresh", refresh | {"host_process": {"pid": 21}}, "host_process mismatch"),
                ("binds", "guard_refresh", refresh | {"helper_process": {"pid": 31}}, "helper_process mismatch"),
                ("binds", "guard_refresh", refresh | {"guard_channel": {}}, "guard_channel mismatch"),
                ("binds", "guard_refresh", refresh | {"event_unix_us": 2003}, "outside the probe helper window"),
                ("services", "guard_denial", denial | {"begin_ns": 1}, "outside the probe window"),
                ("binds", "guard_refresh", refresh | {"observed_ns": 1}, "between the installed Mac listener samples"),
            )):
                samples = deepcopy(observations)
                record = samples[group][0]
                if replacement is None:
                    del record[field_name]
                else:
                    record[field_name] = replacement
                with self.subTest(case=number), self.assertRaisesRegex(Hold, reason):
                    grade(samples, root / f"guard-{number}")

    def test_retained_source_lifecycle_requires_authenticated_result(self):
        with tempfile.TemporaryDirectory(prefix="w4-retained-source-lifecycle-") as scratch:
            root = Path(scratch).resolve()
            mac = root / "mac.zip"
            mac.write_bytes(b"fixture Mac candidate")
            candidate = root / "phone.ipa"
            manifest, report, mac_samples = evidence_fixture(mac, phone_candidate=candidate)
            directory = root / "captures"
            phones, digests, final_mac_digest = retain_fixture_attachment_trial(directory, manifest, report, mac_samples)
            lifecycle = retain_fixture_source_lifecycle(root, manifest, report)
            path = lifecycle["source_lifecycle_report"]
            archive = manifest["review"]["archive_sha256"]
            digest = report["source_lifecycle"]["evidence_sha256"]
            pin = lifecycle["source_lifecycle_binding_digest"]
            argv = fixture_grader_args(root, mac, manifest, report, phones, mac_samples, directory,
                                       digests["codex"], final_mac_digest)
            argv += ["--phone-candidate", str(candidate)]
            report_path = root / "report.json"
            report_arg = ("--source-lifecycle-report", str(path))
            pin_arg = ("--expected-source-lifecycle-binding-sha256", pin)

            def grade(*args):
                with patch.object(sys, "argv", [*argv, *args]), patch("builtins.print") as message:
                    result = main()
                return result, message.call_args.args[0]

            self.assertEqual(grade(*report_arg, *pin_arg), (0, "W4 Wi-Fi trial evidence: PASS"))
            for args in (report_arg, pin_arg):
                with self.subTest(args=args):
                    self.assertEqual(grade(*args),
                                     (2, "W4 Wi-Fi trial HOLD (Missing retained source lifecycle result or binding digest)"))
            for replacement in (None, path.with_name(path.name + ".original")):
                with self.subTest(replacement=replacement), replace_fixture_evidence(path, replacement):
                    self.assertEqual(grade(*report_arg, *pin_arg),
                                     (2, "W4 Wi-Fi trial HOLD (Missing or non-private retained source lifecycle result)"))
            stale = source_lifecycle_binding("0" * 64, digest)
            mismatch = (2, "W4 Wi-Fi trial HOLD (retained source lifecycle binding SHA-256 mismatch)")
            self.assertEqual(grade(*report_arg, pin_arg[0], stale), mismatch)

            for key, wrong, message in (("archive_sha256", "0" * 64, "source lifecycle archive mismatch"),
                                        ("evidence_sha256", "0" * 64, "source lifecycle report SHA-256 mismatch"),
                                        ("exit", 1, "exit mismatch")):
                changed = {**report, "source_lifecycle": {**report["source_lifecycle"], key: wrong}}
                with (self.subTest(summary_field=key),
                      replace_fixture_evidence(report_path, json.dumps(changed).encode())):
                    self.assertEqual(grade(*report_arg, *pin_arg), (2, f"W4 Wi-Fi trial HOLD ({message})"))

            edited = path.read_bytes() + b"\n"
            changed = {**report, "source_lifecycle": {**report["source_lifecycle"],
                                                     "evidence_sha256": hashlib.sha256(edited).hexdigest()}}
            with (replace_fixture_evidence(path, edited),
                  replace_fixture_evidence(report_path, json.dumps(changed).encode())):
                self.assertEqual(grade(*report_arg, *pin_arg), mismatch)

            outcome = load(path)
            for key, wrong, message in (("platform", "linux", "platform mismatch"),
                                        ("tmux", "tmux unavailable", "Invalid source lifecycle tmux version"),
                                        ("checks", outcome["checks"][:-1], "checks mismatch"),
                                        ("cleanup", "Cleanup failed", "cleanup mismatch")):
                edited = json.dumps({**outcome, key: wrong}).encode()
                edited_digest = hashlib.sha256(edited).hexdigest()
                changed = {**report, "source_lifecycle": {**report["source_lifecycle"], "evidence_sha256": edited_digest}}
                with (self.subTest(result_field=key), replace_fixture_evidence(path, edited),
                      replace_fixture_evidence(report_path, json.dumps(changed).encode())):
                    self.assertEqual(grade(*report_arg, pin_arg[0], source_lifecycle_binding(archive, edited_digest)),
                                     (2, f"W4 Wi-Fi trial HOLD ({message})"))
            self.assertEqual(grade(*report_arg, *pin_arg), (0, "W4 Wi-Fi trial evidence: PASS"))

    def test_physical_grading_requires_retained_ipa(self):
        branches = (((), "devicectl device info apps arm64"),
                    (PHONE_STAGES, "LLDB SBProcess.ReadMemory + codesign arm64"))
        for lldb_stages, method in branches:
            with self.subTest(method=method), tempfile.TemporaryDirectory(prefix="w4-retained-ipa-") as scratch:
                root = Path(scratch).resolve()
                mac = root / "mac.zip"
                mac.write_bytes(b"fixture Mac candidate")
                candidate = root / "phone.ipa"
                manifest, report, mac_samples = evidence_fixture(mac, phone_candidate=candidate)
                directory = root / "captures"
                phone = manifest["phone"]
                signature = {key: phone[key] for key in ("identifier", "team", "cdhash")}
                with patch(f"{__name__}.verify_phone_executable", return_value=signature) as verify:
                    phones, digests, final_mac_digest = retain_fixture_attachment_trial(
                        directory, manifest, report, mac_samples, lldb_stages=lldb_stages, candidate=candidate)
                    self.assertEqual([capture["signature_method"] for capture in phones],
                                     [method] * len(PHONE_STAGES))
                    lifecycle = retain_fixture_source_lifecycle(root, manifest, report)
                    argv = fixture_grader_args(root, mac, manifest, report, phones, mac_samples, directory,
                                               digests["codex"], final_mac_digest)
                    argv += ["--source-lifecycle-report", str(lifecycle["source_lifecycle_report"]),
                             "--expected-source-lifecycle-binding-sha256", lifecycle["source_lifecycle_binding_digest"]]

                    def grade(*ipa_args):
                        with patch.object(sys, "argv", [*argv, *ipa_args]), patch("builtins.print") as message:
                            result = main()
                        return result, message.call_args.args[0]

                    ipa_args = ("--phone-candidate", str(candidate))
                    verify.reset_mock()
                    self.assertEqual(grade(*ipa_args), (0, "W4 Wi-Fi trial evidence: PASS"))
                    self.assertEqual(verify.call_count, len(lldb_stages))
                    verify.reset_mock()
                    missing = (2, "W4 Wi-Fi trial HOLD (Missing retained signed iPhone IPA)")
                    self.assertEqual(grade(), missing)
                    with replace_fixture_evidence(candidate, None):
                        self.assertEqual(grade(*ipa_args), missing)
                    with replace_fixture_evidence(candidate, b"different iPhone candidate"):
                        self.assertEqual(grade(*ipa_args),
                                         (2, "W4 Wi-Fi trial HOLD (staged iPhone artifact SHA-256 mismatch)"))
                    verify.assert_not_called()

    def test_codex_native_attachment_evidence(self):
        with tempfile.TemporaryDirectory(prefix="w4-codex-attachments-") as scratch:
            root = Path(scratch).resolve()
            artifact = root / "mac.zip"
            artifact.write_bytes(b"fixture Mac candidate")
            phone_candidate = root / "phone.ipa"
            manifest, report, mac_samples = evidence_fixture(artifact, phone_candidate=phone_candidate)
            directory = root / "captures"
            phones, digests, final_digest = retain_fixture_attachment_trial(directory, manifest, report, mac_samples)
            lifecycle = retain_fixture_source_lifecycle(root, manifest, report)

            def grade(samples=mac_samples, anchor=final_digest, owner_report=report):
                validate_evidence(owner_report, manifest, phones, samples, directory / KEYCHAIN_OBSERVATION_FILE,
                                  directory, directory, phone_candidate, phone_receipt_digest=digests["codex"],
                                  final_mac_capture_digest=anchor, **lifecycle)

            grade()
            initial_path, reconnect_path = (attachment_path(directory, stage)
                                            for stage in ATTACHMENT_SEALS["codex_disabled"])
            initial, reconnect = load(initial_path), load(reconnect_path)
            self.assertEqual(initial["mac_target"], reconnect["mac_target"])
            self.assertEqual(reconnect["mac_target"]["provider"], "codex")
            self.assertEqual(initial["phone_receipt_sha256"], digests["codex"])

            reconnect_event_ns = reconnect["native_attachment"]["event_unix_us"] * 1000
            with (replace_fixture_evidence(initial_path, initial_path.read_bytes(), mtime_ns=reconnect_event_ns),
                  self.assertRaisesRegex(Hold, "out of order")):
                grade()

            for path, swapped in ((initial_path, reconnect_path), (reconnect_path, initial_path)):
                for replacement in (None, swapped.read_bytes(), path.read_bytes() + b"\n"):
                    with (self.subTest(receipt=path.name, replacement=replacement is not None),
                          replace_fixture_evidence(path, replacement), self.assertRaises(Hold)):
                        grade()

            for key in ("session_id", "runtime_id", "initial_view", "initial_epoch",
                        "reconnected_view", "reconnected_epoch"):
                changed = deepcopy(report)
                journey = changed["providers"][1]
                journey[key] = "f" * 32
                if key in ("session_id", "runtime_id"):
                    journey[f"reconnected_{key}"] = journey[key]
                with self.subTest(report_identifier=key), self.assertRaisesRegex(Hold, key):
                    grade(owner_report=changed)

            claude = load(attachment_path(directory, "claude_resumed"))
            rewrites = [
                ({"mac_target": {**reconnect["mac_target"], "provider": "claude"}}, "mac_target mismatch"),
                ({"mac_target": {**reconnect["mac_target"], "operation_id": "f" * 32}}, "mac_target mismatch"),
                ({"phone_launch_identity": claude["phone_launch_identity"]}, "phone_launch_identity mismatch"),
                ({"phone_receipt_sha256": digests["after_relaunch"]}, "phone_receipt_sha256 mismatch"),
                ({"mac_capture_sha256": claude["mac_capture_sha256"]}, "mac_capture_sha256 mismatch"),
                ({"listener_generation": claude["listener_generation"]}, "listener_generation mismatch"),
                ({"observed_unix_us": initial["observed_unix_us"]}, "out of order"),
                ({"native_attachment": {**reconnect["native_attachment"], "trial_connection_id": "a" * 64}},
                 "Invalid native trial connection ID"),
            ]
            for section, key, message in (
                ("native_attachment", "native_listener_generation", "different listener generation"),
                ("native_attachment", "trial_connection_id", "reused the native connection"),
                ("tcp_connection", "socket_generation", "reused the accepted TCP socket generation"),
                (None, "view_id", "reused view_id"),
                (None, "attachment_epoch", "reused attachment_epoch"),
            ):
                if section is None:
                    update = {key: initial[key]}
                else:
                    source = claude if key == "native_listener_generation" else initial
                    value = source[section][key]
                    update = {section: {**reconnect[section], key: value}}
                    if section == "tcp_connection":
                        update["native_attachment"] = {**reconnect["native_attachment"], key: value}
                rewrites.append((update, message))

            final_path = mac_capture_path(directory, "codex_disabled")
            for update, message in rewrites:
                replacement = json.dumps({**reconnect, **update}).encode()
                samples = deepcopy(mac_samples)
                final = samples["binds"][-1]
                final["attachment_sha256"]["codex_reconnected"] = hashlib.sha256(replacement).hexdigest()
                final_bytes = json.dumps(final).encode()
                with (self.subTest(receipt_fields=tuple(update), rejected=message),
                      replace_fixture_evidence(reconnect_path, replacement),
                      replace_fixture_evidence(final_path, final_bytes), self.assertRaisesRegex(Hold, message)):
                    grade(samples, hashlib.sha256(final_bytes).hexdigest())

            samples = deepcopy(mac_samples)
            final = samples["binds"][-1]
            with ExitStack() as crossed:
                for path, record in ((initial_path, initial), (reconnect_path, reconnect)):
                    record = deepcopy(record)
                    record["native_attachment"]["native_listener_generation"] = (
                        claude["native_attachment"]["native_listener_generation"])
                    replacement = json.dumps(record).encode()
                    crossed.enter_context(replace_fixture_evidence(path, replacement))
                    final["attachment_sha256"][record["stage"]] = hashlib.sha256(replacement).hexdigest()
                final_bytes = json.dumps(final).encode()
                crossed.enter_context(replace_fixture_evidence(final_path, final_bytes))
                with self.assertRaisesRegex(Hold, "different listener generation"):
                    grade(samples, hashlib.sha256(final_bytes).hexdigest())

            for key, value, message in (("command", "claude", "command mismatch"),
                                        ("session_id", str(uuid.UUID(int=42)), "attachment targets differ"),
                                        ("origin", "other", "origin mismatch"),
                                        ("exited", True, "exited mismatch"),
                                        ("operation_id", "0" * 32, "missing its managed operation")):
                def edit_inventory(stage, row):
                    return {**row, key: value} if stage == "codex_initial" else row

                with self.subTest(installed_inventory=key), self.assertRaisesRegex(Hold, message):
                    retain_fixture_attachment_trial(root / f"bad-target-{key}", manifest, deepcopy(report),
                                                    deepcopy(mac_samples), edit_inventory=edit_inventory)

            for stage, role, updates, message in (
                ("codex_initial", "host", {"decision": "existing_approval"}, "decision mismatch"),
                ("codex_initial", "phone", {"decision": "existing_pin"}, "decision mismatch"),
                ("codex_reconnected", "host", {"approved_phone_id": "c" * 32}, "approved_phone_id mismatch"),
                ("codex_reconnected", "phone", {"host_pin_sha256": "c" * 64}, "host_pin_sha256 mismatch"),
            ):
                def edit_trust(event_stage, event_role, event, trust):
                    if (event_stage, event_role) != (stage, role):
                        return [event]
                    prefix = HOST_TRUST_PREFIX if role == "host" else PHONE_TRUST_PREFIX
                    return [{**event, "eventMessage": prefix + json.dumps({**trust, **updates})}]

                with self.subTest(native_trust=updates), self.assertRaisesRegex(Hold, message):
                    retain_fixture_attachment_trial(root / f"bad-trust-{stage}-{role}", manifest, deepcopy(report),
                                                    deepcopy(mac_samples), edit_trust_events=edit_trust)
            grade()

    def test_final_pairing_revocation_evidence(self):
        with tempfile.TemporaryDirectory(prefix="w4-final-revocation-") as scratch:
            root = Path(scratch).resolve()
            artifact = root / "mac.zip"
            artifact.write_bytes(b"fixture Mac candidate")
            phone_candidate = root / "phone.ipa"
            manifest, report, mac_samples = evidence_fixture(artifact, phone_candidate=phone_candidate)
            directory = root / "captures"
            phones, digests, final_digest = retain_fixture_attachment_trial(directory, manifest, report, mac_samples)
            lifecycle = retain_fixture_source_lifecycle(root, manifest, report)
            final_path = mac_capture_path(directory, "codex_disabled")
            final = mac_samples["binds"][-1]
            revocation = final["revocation"]

            def grade(samples=mac_samples, anchor=final_digest):
                validate_evidence(report, manifest, phones, samples, directory / KEYCHAIN_OBSERVATION_FILE,
                                  directory, directory, phone_candidate, phone_receipt_digest=digests["codex"],
                                  final_mac_capture_digest=anchor, **lifecycle)

            grade()
            self.assertEqual(revocation["approved_phone_id"], "a" * 32)
            self.assertEqual(revocation["disposition"], "revoked")
            self.assertNotIn("private fixture data", final_path.read_text(encoding="utf-8"))
            self.assertNotIn(os.fspath(directory / "agent"), final_path.read_text(encoding="utf-8"))

            reconnect = load(attachment_path(directory, "codex_reconnected"))
            for updates, message in (
                (None, "Missing revocation"),
                ({"disposition": "unconfirmed"}, "disposition mismatch"),
                ({"approved_phone_id": "f" * 32}, "approved_phone_id mismatch"),
                ({"pid": final["pid"] + 1}, "pid mismatch"),
                ({"process_start": final["process_start"] + 1}, "process_start mismatch"),
                ({"boot_session": "c" * 32}, "boot_session mismatch"),
                ({"capture_id": mac_samples["binds"][-2]["capture_id"]}, "capture_id mismatch"),
                ({"owner_generation": revocation["owner_generation"] | {
                    "revision": revocation["owner_generation"]["revision"] + 1}},
                 "owner_generation mismatch"),
                ({"event_unix_us": reconnect["observed_unix_us"]}, "outside the final Disable transition"),
                ({"event_unix_us": final["capture_begin_unix_us"]}, "outside the final Disable transition"),
                ({"observed_ns": final["collector_recheck"]["observed_ns"]},
                 "between the installed Mac listener samples"),
            ):
                samples = deepcopy(mac_samples)
                changed = samples["binds"][-1]
                if updates is None:
                    del changed["revocation"]
                else:
                    changed["revocation"] = {**revocation, **updates}
                replacement = json.dumps(changed).encode()
                with self.subTest(observation=updates), replace_fixture_evidence(final_path, replacement):
                    with self.assertRaisesRegex(Hold, "Independently retained final Mac capture SHA-256"):
                        grade(samples)
                    with self.assertRaisesRegex(Hold, message):
                        grade(samples, hashlib.sha256(replacement).hexdigest())

            for changes, message in (
                ({"count": 0}, "Missing or ambiguous native revocation"),
                ({"count": 2}, "Missing or ambiguous native revocation"),
                ({"processImagePath": "/different/agent"}, "processImagePath mismatch"),
                ({"processID": final["pid"] + 1}, "processID mismatch"),
                ({"bootUUID": str(uuid.UUID(int=15))}, "different Mac boot"),
                ({"approved_phone_id": "f" * 32}, "approved_phone_id mismatch"),
                ({"disposition": "pending"}, "disposition mismatch"),
            ):
                def edit_events(event, native):
                    if "count" in changes:
                        return [event] * changes["count"]
                    if changes.keys() <= REVOCATION_FIELDS:
                        return [{**event, "eventMessage": REVOCATION_PREFIX + json.dumps({**native, **changes})}]
                    return [{**event, **changes}]

                with (self.subTest(native_log=changes), replace_fixture_evidence(final_path, None),
                      self.assertRaisesRegex(Hold, message)):
                    collect_fixture_disable(directory, manifest, final, edit_events=edit_events)

            lingering = deepcopy(final)
            enabled = mac_samples["binds"][-2]
            for key in ("collector_output", "collector_recheck", "tcp_output", "tcp_recheck"):
                lingering[key]["sockets"] = deepcopy(enabled[key]["sockets"])
            for key in ("owner_status", "owner_status_recheck"):
                lingering[key]["endpoint"] = enabled[key]["endpoint"]
            unconfirmed = deepcopy(final)
            unconfirmed["owner_status_recheck"]["pairing_unconfirmed"] = True
            advanced = deepcopy(final)
            for key in ("revocation", "owner_status", "owner_status_recheck"):
                advanced[key]["owner_generation"]["revision"] += 1
            for sample, collector_message, grader_message in (
                (lingering, "inconsistent installed listener or review helper transition", "listeners mismatch"),
                ({**final, "owner_status_recheck": {**final["owner_status_recheck"], "paired_phone_present": True}},
                 "paired_phone_present mismatch", "paired_phone_present mismatch"),
                (unconfirmed, "pairing_unconfirmed mismatch", "pairing_unconfirmed mismatch"),
                (advanced, "owner_generation mismatch", "owner_generation mismatch"),
            ):
                with replace_fixture_evidence(final_path, None), self.assertRaisesRegex(Hold, collector_message):
                    collect_fixture_disable(directory, manifest, sample)
                samples = deepcopy(mac_samples)
                samples["binds"][-1] = sample
                replacement = json.dumps(sample).encode()
                with replace_fixture_evidence(final_path, replacement), self.assertRaisesRegex(Hold, grader_message):
                    grade(samples, hashlib.sha256(replacement).hexdigest())
            grade()

    def test_final_disable_capture_retires_codex_peers(self):
        with tempfile.TemporaryDirectory(prefix="w4-codex-peer-retirement-") as scratch:
            root = Path(scratch).resolve()
            artifact = root / "mac.zip"
            artifact.write_bytes(b"fixture Mac candidate")
            phone_candidate = root / "phone.ipa"
            manifest, report, mac_samples = evidence_fixture(artifact, phone_candidate=phone_candidate)
            directory = root / "captures"
            phones, digests, final_digest = retain_fixture_attachment_trial(directory, manifest, report, mac_samples)
            lifecycle = retain_fixture_source_lifecycle(root, manifest, report)
            final_path = mac_capture_path(directory, "codex_disabled")
            final = mac_samples["binds"][-1]
            sample_keys = ("tcp_output", "tcp_recheck")
            receipts = {stage: load(attachment_path(directory, stage)) for stage in ATTACHMENT_SEALS["codex_disabled"]}

            def grade(sample=final, digest=final_digest):
                samples = {**mac_samples, "binds": [*mac_samples["binds"][:-1], sample]}
                validate_evidence(report, manifest, phones, samples, directory / KEYCHAIN_OBSERVATION_FILE,
                                  directory, directory, phone_candidate, phone_receipt_digest=digests["codex"],
                                  final_mac_capture_digest=digest, **lifecycle)

            def tcp(receipt, *, change=None, state="ESTABLISHED"):
                connection = receipt["tcp_connection"]
                return {"descriptor": connection["socket_descriptor"], "generation": connection["socket_generation"],
                        "local_endpoint": receipt["endpoint"], "peer_port": connection["peer_port"],
                        "state": state, **(change or {})}

            grade()
            self.assertEqual(final_digest, sha256(final_path))
            self.assertEqual(final["codex_peer_retirement"], {
                stage: {"tcp_connection": receipt["tcp_connection"], "samples": dict.fromkeys(sample_keys, "absent")}
                for stage, receipt in receipts.items()
            })

            reused = deepcopy(final)
            for key, receipt in zip(sample_keys, receipts.values()):
                unrelated = {**receipt, "endpoint": "192.168.42.8:49154"}
                reused[key]["sockets"] = [tcp(unrelated, change={"generation": "f" * 16})]
            with replace_fixture_evidence(final_path, None):
                digest = collect_fixture_disable(directory, manifest, reused)
                self.assertNotIn(FIXTURE_PHONE_ADDRESS.encode(), final_path.read_bytes())
                healthy = load(final_path)
                for key in sample_keys:
                    self.assertEqual(healthy[key], reused[key])
                grade(healthy, digest)

            for stage, receipt in receipts.items():
                for key in sample_keys:
                    for label, change, state, message in (
                        ("live peer", None, "ESTABLISHED", "Codex TCP peer still present"),
                        ("closing peer", None, "CLOSE_WAIT", "Codex TCP peer still present"),
                        ("conflicting port", {"peer_port": 49154}, "ESTABLISHED", "Contradictory Codex TCP"),
                        ("conflicting descriptor", {"descriptor": 13}, "ESTABLISHED", "Contradictory Codex TCP"),
                        ("conflicting endpoint", {"local_endpoint": "192.168.42.8:49154"},
                         "ESTABLISHED", "Contradictory Codex TCP"),
                        ("missing peer port", {"peer_port": None}, "ESTABLISHED", "Contradictory Codex TCP"),
                    ):
                        sample = deepcopy(final)
                        sample[key]["sockets"] = [tcp(receipt, change=change, state=state)]
                        expected = f"{message}.*{stage} in {key}"
                        with self.subTest(stage=stage, sample=key, case=label):
                            with replace_fixture_evidence(final_path, None):
                                with self.assertRaisesRegex(Hold, expected):
                                    collect_fixture_disable(directory, manifest, sample)
                                self.assertNotIn(FIXTURE_PHONE_ADDRESS.encode(), final_path.read_bytes())
                                failed = load(final_path)
                                self.assertEqual(failed[key], sample[key])
                                self.assertEqual(failed["attachment_sha256"], final["attachment_sha256"])
                                self.assertRegex(failed["transition_error"], expected)
                            data = json.dumps(sample).encode()
                            with replace_fixture_evidence(final_path, data), self.assertRaisesRegex(Hold, expected):
                                grade(sample, hashlib.sha256(data).hexdigest())

                path = attachment_path(directory, stage)
                incomplete = {key: value for key, value in receipt.items() if key != "tcp_connection"}
                for replacement, message in ((None, "Missing or non-private attachment observation"),
                                             (json.dumps(incomplete).encode(), "Unexpected fields in attachment observation")):
                    with (self.subTest(stage=stage, missing_receipt=replacement is None),
                          replace_fixture_evidence(path, replacement)):
                        with replace_fixture_evidence(final_path, None):
                            with self.assertRaisesRegex(Hold, message):
                                collect_fixture_disable(directory, manifest, final)
                            failed = load(final_path)
                            self.assertEqual(failed["event_anchor"]["event"], "disable")
                            self.assertEqual(failed["tcp_recheck"], final["tcp_recheck"])
                            self.assertIn(message, failed["transition_error"])
                        with self.assertRaisesRegex(Hold, message):
                            grade()

            changed = deepcopy(final)
            changed["codex_peer_retirement"]["codex_initial"]["samples"]["tcp_recheck"] = "present"
            for sample, message in ((changed, "Retained Codex peer retirement comparison mismatch"),
                                    ({key: value for key, value in final.items() if key != "codex_peer_retirement"},
                                     "Missing codex_peer_retirement")):
                data = json.dumps(sample).encode()
                with replace_fixture_evidence(final_path, data), self.assertRaisesRegex(Hold, message):
                    grade(sample, hashlib.sha256(data).hexdigest())

            for key in (*sample_keys, "collector_output", "collector_recheck"):
                sample = deepcopy(final)
                sample[key]["stdout"] = FIXTURE_PHONE_ADDRESS
                data = json.dumps(sample).encode()
                with (self.subTest(legacy_tcp_field=key), replace_fixture_evidence(final_path, data),
                      self.assertRaisesRegex(Hold, "Invalid retained TCP observation fields")):
                    grade(sample, hashlib.sha256(data).hexdigest())

    def test_claude_disable_requires_native_listener_closure(self):
        with tempfile.TemporaryDirectory(prefix="w4-claude-closure-") as scratch:
            root = Path(scratch).resolve()
            artifact = root / "mac.zip"
            artifact.write_bytes(b"fixture Mac candidate")
            manifest, report, mac_samples = evidence_fixture(artifact)
            trial = root / "trial"
            retain_fixture_attachment_trial(trial, manifest, report, mac_samples)
            directory = root / "captures"
            directory.mkdir(mode=0o700)
            stage = "claude_disabled"
            for name in MAC_CAPTURE_ORDER[:MAC_CAPTURE_ORDER.index(stage)]:
                shutil.copy2(mac_capture_path(trial, name), directory)
            shutil.copy2(attachment_path(trial, "claude_resumed"), directory)
            path = mac_capture_path(directory, stage)
            sample = load(mac_capture_path(trial, stage))
            status_keys = ("owner_status", "owner_status_recheck")
            closure = sample["owner_status"]["listener_closure"]

            collect_fixture_disable(directory, manifest, sample)
            validate_mac_capture_chain(retained_mac_prefix(directory), manifest["mac"])

            retried = deepcopy(sample)
            for key in status_keys:
                retried[key]["owner_generation"]["revision"] += 1
            with replace_fixture_evidence(path, None):
                collect_fixture_disable(directory, manifest, retried)
                retained = load(path)
                for key in status_keys:
                    self.assertEqual(retained[key]["listener_closure"], closure)
                    self.assertEqual(retained[key]["owner_generation"], retried[key]["owner_generation"])
                validate_mac_capture_chain(retained_mac_prefix(directory), manifest["mac"])

            interface_lost = deepcopy(retried)
            crossed = deepcopy(retried)
            changed = deepcopy(retried)
            for key in status_keys:
                del interface_lost[key]["listener_closure"]
                crossed[key]["listener_closure"] = deepcopy(mac_samples["binds"][-1][key]["listener_closure"])
            changed["owner_status_recheck"]["listener_closure"]["closed_generation"]["revision"] += 1
            for name, invalid, message in (
                ("interface loss followed by Disable", interface_lost, "Missing listener_closure"),
                ("different listener", crossed, "does not match the enabled Claude listener generation"),
                ("changed witness", changed, "Listener closure changed during capture"),
            ):
                with self.subTest(case=name):
                    with replace_fixture_evidence(path, None), self.assertRaisesRegex(Hold, message):
                        collect_fixture_disable(directory, manifest, invalid)
                    with replace_fixture_evidence(path, None):
                        write_private(path, invalid)
                        with self.assertRaisesRegex(Hold, message):
                            validate_mac_capture_chain(retained_mac_prefix(directory), manifest["mac"])

    def test_listener_closure_identity_after_disable_retry(self):
        with tempfile.TemporaryDirectory(prefix="w4-listener-closure-") as scratch:
            root = Path(scratch).resolve()
            artifact = root / "mac.zip"
            artifact.write_bytes(b"fixture Mac candidate")
            phone_candidate = root / "phone.ipa"
            manifest, report, mac_samples = evidence_fixture(artifact, phone_candidate=phone_candidate)
            directory = root / "captures"
            phones, digests, _ = retain_fixture_attachment_trial(directory, manifest, report, mac_samples)
            lifecycle = retain_fixture_source_lifecycle(root, manifest, report)
            final_path = mac_capture_path(directory, "codex_disabled")
            status_keys = ("owner_status", "owner_status_recheck")
            retried = deepcopy(mac_samples["binds"][-1])
            for key in status_keys:
                retried[key]["owner_generation"]["revision"] += 2

            def grade(sample, digest):
                samples = {**mac_samples, "binds": [*mac_samples["binds"][:-1], sample]}
                validate_evidence(report, manifest, phones, samples, directory / KEYCHAIN_OBSERVATION_FILE,
                                  directory, directory, phone_candidate, phone_receipt_digest=digests["codex"],
                                  final_mac_capture_digest=digest, **lifecycle)

            with replace_fixture_evidence(final_path, None):
                digest = collect_fixture_disable(directory, manifest, retried)
                retained = load(final_path)
                self.assertEqual(retained["revocation"], retried["revocation"])
                for key in status_keys:
                    self.assertEqual(retained[key]["listener_closure"], retained["revocation"]["listener_closure"])
                grade(retained, digest)

            missing = deepcopy(retried)
            for key in status_keys:
                del missing[key]["listener_closure"]
            changed = deepcopy(retried)
            changed["owner_status_recheck"]["listener_closure"]["listener_generation"]["revision"] += 1
            lost_revocation_closure = deepcopy(retried)
            del lost_revocation_closure["revocation"]["listener_closure"]
            crossed_revocation = deepcopy(retried)
            crossed_revocation["revocation"]["listener_closure"]["listener_generation"]["revision"] += 1
            replacement = deepcopy(retried)
            for key in (*status_keys, "revocation"):
                for generation in replacement[key]["listener_closure"].values():
                    generation["revision"] += 2
            replacement["revocation"]["owner_generation"]["revision"] += 2
            replaced_guard = deepcopy(retried)
            for key in ("guard_output", "guard_recheck"):
                replaced_guard[key]["stdout"] = replaced_guard[key]["stdout"].replace("0x121", "0x171")

            for name, sample, collector_message, grader_message in (
                ("lost closure", missing, "Missing listener_closure", "Missing listener_closure"),
                ("changed closure", changed, "Listener closure changed", "Listener closure changed"),
                ("missing revocation closure", lost_revocation_closure, "Invalid native revocation event fields",
                 "Invalid redacted native revocation observation"),
                ("mismatched revocation closure", crossed_revocation, "Revocation listener closure mismatch",
                 "Revocation listener closure mismatch"),
                ("new listener", replacement, "does not match the enabled Codex listener generation",
                 "does not match the enabled Codex listener generation"),
                ("replaced guard", replaced_guard, "inconsistent installed listener or review helper transition",
                 "inconsistent installed listener or review helper transition"),
            ):
                with self.subTest(case=name):
                    with replace_fixture_evidence(final_path, None), self.assertRaisesRegex(Hold, collector_message):
                        collect_fixture_disable(directory, manifest, sample)
                    data = json.dumps(sample).encode()
                    with replace_fixture_evidence(final_path, data), self.assertRaisesRegex(Hold, grader_message):
                        grade(sample, hashlib.sha256(data).hexdigest())

    def test_final_mac_capture_requires_independent_anchor(self):
        with tempfile.TemporaryDirectory(prefix="w4-final-mac-capture-") as scratch:
            root = Path(scratch).resolve()
            artifact = root / "mac.zip"
            artifact.write_bytes(b"fixture Mac candidate")
            phone_candidate = root / "phone.ipa"
            manifest, report, mac_samples = evidence_fixture(artifact, phone_candidate=phone_candidate)
            directory = root / "captures"
            phones, phone_digests, final_mac_digest = retain_fixture_attachment_trial(
                directory, manifest, report, mac_samples)
            lifecycle = retain_fixture_source_lifecycle(root, manifest, report)
            denial = directory / KEYCHAIN_OBSERVATION_FILE
            final_path = mac_capture_path(directory, "codex_disabled")

            def grade(samples=mac_samples, expected=final_mac_digest):
                validate_evidence(report, manifest, phones, samples, denial, directory, directory,
                                  phone_candidate, phone_receipt_digest=phone_digests["codex"],
                                  final_mac_capture_digest=expected, **lifecycle)

            grade()
            digest_label = "Independently retained final Mac capture SHA-256"
            for expected in (None, phone_digests["codex"]):
                with self.subTest(expected=expected), self.assertRaisesRegex(Hold, digest_label):
                    grade(expected=expected)

            with (replace_fixture_evidence(final_path, None),
                  self.assertRaisesRegex(Hold, "Retained Mac collector output unavailable for codex_disabled")):
                grade()

            changed = deepcopy(mac_samples)
            changed["binds"][-1]["capture_end_ns"] += 1
            with (replace_fixture_evidence(final_path, json.dumps(changed["binds"][-1]).encode()),
                  self.assertRaisesRegex(Hold, digest_label)):
                grade(changed)

            changed = deepcopy(mac_samples)
            enabled, disabled = changed["binds"][-2:]
            processes = mac_phone_check_path(directory, enabled)
            process_bytes = processes.read_bytes() + b"\n"
            with (replace_fixture_evidence(processes, process_bytes),
                  self.assertRaisesRegex(Hold, "Mac-observed iPhone processes SHA-256 mismatch")):
                grade()

            enabled["phone_check"]["processes_sha256"] = hashlib.sha256(process_bytes).hexdigest()
            enabled_bytes = json.dumps(enabled).encode()
            disabled["event_anchor"]["previous_capture_sha256"] = hashlib.sha256(enabled_bytes).hexdigest()
            with (replace_fixture_evidence(processes, process_bytes),
                  replace_fixture_evidence(mac_capture_path(directory, "codex_enabled"), enabled_bytes),
                  replace_fixture_evidence(final_path, json.dumps(disabled).encode()),
                  self.assertRaisesRegex(Hold, digest_label)):
                grade(changed)

    def test_keychain_denial_requires_native_observation(self):
        with tempfile.TemporaryDirectory(prefix="w4-native-keychain-") as scratch:
            root = Path(scratch).resolve()
            artifact = root / "mac.zip"
            artifact.write_bytes(b"fixture Mac candidate")
            phone_candidate = root / "phone.ipa"
            manifest, report, mac_samples = evidence_fixture(artifact, phone_candidate=phone_candidate)
            sample = mac_samples["binds"][2]
            executable = root / "installed-agent"
            pid, start = process_key(sample)
            process = (pid, start, executable, sample["kernel_cdhash"])
            observed = sample["collector_output"]["observed_ns"] + 1
            native = {"eventType": "logEvent", "eventMessage": KEYCHAIN_EVENT, "processID": pid,
                      "processImagePath": str(executable), "bootUUID": str(uuid.UUID(sample["boot_session"])),
                      "timestamp": "1970-01-01 02:00:00.002008+0200", "formatString": "private fixture data"}

            status_keys = ("owner_status", "owner_status_recheck")

            def capture(directory, events, bind=sample):
                retain_fixture_mac_captures(directory, mac_samples, MAC_CAPTURE_ORDER[:3])
                args = argparse.Namespace(capture_mac="keychain_denied", installed_mac=root / "fixture.app",
                                          mac_candidate=artifact,
                                          observation_output=mac_capture_path(directory, "keychain_denied"))
                statuses = iter(bind[key] for key in status_keys)
                sockets = iter(MAC_SAMPLE_ORDER[1:-1])
                socket_samples = []

                def owner_request(peer_pid, request):
                    self.assertEqual(peer_pid, pid)
                    self.assertEqual(request, b'{"wifi_owner":{"op":"status"}}\n')
                    status = next(statuses)
                    reply = {key: status[key] for key in (
                        "endpoint", "issue", "owner_generation", "pairing_unconfirmed", "pairing_catalog_confirmed"
                    ) if key in status}
                    if status["paired_phone_present"]:
                        reply["paired_phone"] = str(uuid.UUID(hex="a" * 32))
                    return {"wifi_owner": reply}

                def collect_fixture_sockets(*_args, **_kwargs):
                    key = next(sockets)
                    socket_samples.append(key)
                    return fixture_socket_probe(sample, key)

                def tool(*argv):
                    if argv[0] == "/usr/sbin/sysctl":
                        return native["bootUUID"].encode()
                    self.assertEqual(socket_samples, list(MAC_SAMPLE_ORDER[1:4]))
                    self.assertEqual(argv, (
                        "/usr/bin/log", "show", "--style", "json", "--no-pager", "--process", str(pid),
                        "--start", "1970-01-01 00:00:00+0000", "--end", "1970-01-01 00:00:01+0000",
                        "--predicate", f'eventType == "logEvent" AND eventMessage BEGINSWITH "{KEYCHAIN_EVENT_PREFIX}"',
                    ))
                    return json.dumps(events).encode()

                identity = {key: sample[key] for key in (*APP_FIELDS, "outer_app", "identifier", "pid",
                            "process_start", "kernel_cdhash", "service_label", "architecture",
                            "executable_locator", "provenance", "executable_sha256", "packaged_executable_sha256",
                            "mac_artifact_sha256", "bundle_signature_verified", "agent_signature_verified")}
                with (patch.multiple(sys.modules[__name__], output=tool, installed_app=lambda path: path,
                                     launchd_pid=lambda: pid, process_identity=lambda _: process,
                                     installed_mac_identity=lambda *_: identity,
                                     collect_helper_process=lambda _: sample["helper_process"],
                                     owner_socket_request=owner_request, home_directory=lambda: Path("/Users/fixture"),
                                     collect_sockets=collect_fixture_sockets),
                      patch.object(time, "monotonic_ns", side_effect=(
                          sample["capture_begin_ns"], sample["owner_status"]["observed_ns"], observed,
                          sample["owner_status_recheck"]["observed_ns"], sample["capture_end_ns"])),
                      patch.object(time, "time_ns", side_effect=(sample["capture_begin_unix_us"] * 1000,
                                                               sample["capture_end_unix_us"] * 1000))):
                    return collect_mac(args, manifest)

            directory = root / "valid"
            denial = {**report["keychain_denial"], "log_sha256": capture(directory, [native])}
            captures = retained_mac_prefix(directory)
            validate_mac_capture_chain(captures, manifest["mac"])
            macs = dict(zip(MAC_CAPTURE_ORDER, captures))
            path = directory / KEYCHAIN_OBSERVATION_FILE
            validate_keychain_denial(denial, path, macs, directory)
            receipt = load(path)
            self.assertEqual(receipt, {
                "source": KEYCHAIN_SOURCE, "native_error": "AccessDenied", "event_message": KEYCHAIN_EVENT,
                "pid": pid, "process_start": start, "boot_session": sample["boot_session"],
                "capture_id": macs["keychain_denied"][0]["capture_id"], "event_unix_us": 2008, "observed_ns": observed,
            })

            approved = native | {"eventMessage": f"{KEYCHAIN_EVENT_PREFIX} (catalog=approved_phone_present)"}
            unconfirmed = native | {"eventMessage": f"{KEYCHAIN_EVENT_PREFIX} (catalog=unconfirmed)"}
            legacy = native | {"eventMessage": KEYCHAIN_EVENT_PREFIX}
            for name, event in (("revoked-before-sampling", approved), ("unconfirmed-at-denial", unconfirmed),
                                ("legacy-denial", legacy)):
                with self.subTest(catalog_at_denial=name):
                    failed = root / name
                    with self.assertRaisesRegex(Hold, "catalog at denial"):
                        capture(failed, [event])
                    self.assertFalse((failed / KEYCHAIN_OBSERVATION_FILE).exists())
                    retained = load(mac_capture_path(failed, "keychain_denied"))
                    validate_keychain_preapproval(retained)
                    replacement = json.dumps(receipt | {"event_message": event["eventMessage"]}).encode()
                    with replace_fixture_evidence(path, replacement):
                        digest = sha256(path)
                        changed = deepcopy(macs)
                        changed["keychain_denied"][0].update(
                            keychain_observation_sha256=digest, keychain_observation_file=keychain_receipt_identity(path))
                        with self.assertRaisesRegex(Hold, "event_message mismatch"):
                            validate_keychain_denial(denial | {"log_sha256": digest}, path, changed, directory)

            for status_key in status_keys:
                for name, key, value in (
                    ("existing approval", "paired_phone_present", True),
                    ("unconfirmed lookup", "pairing_unconfirmed", True),
                    ("delayed lookup", "pairing_catalog_confirmed", False),
                    ("missing lookup", "pairing_catalog_confirmed", None),
                    ("invalid confirmation", "pairing_catalog_confirmed", 1),
                ):
                    with self.subTest(status=status_key, catalog=name):
                        changed = deepcopy(macs)
                        bind = changed["keychain_denied"][0]
                        if value is None:
                            del bind[status_key][key]
                        else:
                            bind[status_key][key] = value
                        failed = root / f"{status_key}-{name}"
                        with self.assertRaisesRegex(Hold, key):
                            capture(failed, [native], bind)
                        self.assertFalse((failed / KEYCHAIN_OBSERVATION_FILE).exists())
                        retained = load(mac_capture_path(failed, "keychain_denied"))[status_key]
                        self.assertNotIn("paired_phone", retained)
                        with self.assertRaisesRegex(Hold, key):
                            validate_keychain_denial(denial, path, changed, directory)

            changed = deepcopy(macs)
            bind = changed["keychain_denied"][0]
            bind["owner_status_recheck"]["owner_generation"]["revision"] += 1
            with self.assertRaisesRegex(Hold, "owner generation changed"):
                capture(root / "changed-generation", [native], bind)
            with self.assertRaisesRegex(Hold, "owner generation changed"):
                validate_keychain_denial(denial, path, changed, directory)

            for name, events in (
                ("absent", []),
                ("stale", [{**native, "timestamp": "1970-01-01 02:00:00.002007+0200"}]),
                ("generic", [{**native, "eventMessage": "key_store_unavailable"}]),
                ("wrong-pid", [{**native, "processID": pid + 1}]),
                ("wrong-image", [{**native, "processImagePath": "/other/agent"}]),
                ("wrong-boot", [{**native, "bootUUID": str(uuid.UUID(hex="a" * 32))}]),
                ("ambiguous", [native, native]),
                ("mixed-catalog-results", [approved, native]),
            ):
                failed = root / name
                with self.subTest(collector=name):
                    with self.assertRaises(Hold):
                        capture(failed, events)
                    self.assertFalse((failed / KEYCHAIN_OBSERVATION_FILE).exists())
                    with self.assertRaisesRegex(Hold, "retained a failed transition observation"):
                        validate_mac_capture_chain(retained_mac_prefix(failed), manifest["mac"])

            with self.assertRaises(Hold):
                validate_keychain_denial(denial, None, macs, directory)
            for key in ("keychain_observation_sha256", "keychain_observation_file"):
                unsealed = deepcopy(macs)
                del unsealed["keychain_denied"][0][key]
                with self.assertRaisesRegex(Hold, f"Missing {key}"):
                    validate_keychain_denial(denial, path, unsealed, directory)
            for replacement in (None, path.with_name(path.name + ".original"), path.read_bytes() + b"\n"):
                with replace_fixture_evidence(path, replacement), self.assertRaises(Hold):
                    validate_keychain_denial(denial, path, macs, directory)
            with (replace_fixture_evidence(path, path.read_bytes()),
                  self.assertRaisesRegex(Hold, "file was replaced or modified")):
                validate_keychain_denial(denial, path, macs, directory)

            for update in ({"event_unix_us": 2007}, {"event_unix_us": 2009}, {"observed_ns": observed - 1},
                           {"observed_ns": sample["collector_recheck"]["observed_ns"]},
                           {"event_message": "key_store_unavailable"}, {"process_start": start + 1},
                           {"pid": pid + 1}, {"capture_id": "a" * 32}, {"boot_session": "a" * 32},
                           {"unrelated_data": "private fixture data"}):
                replacement = json.dumps({**receipt, **update}).encode()
                with self.subTest(receipt=update), replace_fixture_evidence(path, replacement):
                    digest = sha256(path)
                    with self.assertRaisesRegex(Hold, "Mac-bound Keychain observation"):
                        validate_keychain_denial({**denial, "log_sha256": digest}, path, macs, directory)
                    changed_macs = deepcopy(macs)
                    changed_macs["keychain_denied"][0]["keychain_observation_sha256"] = digest
                    changed_macs["keychain_denied"][0]["keychain_observation_file"] = keychain_receipt_identity(path)
                    with self.assertRaises(Hold):
                        validate_keychain_denial({**denial, "log_sha256": digest}, path, changed_macs, directory)

            trial = root / "trial"
            devices, phone_digests, final_mac_digest = retain_fixture_attachment_trial(
                trial, manifest, report, mac_samples)
            lifecycle = retain_fixture_source_lifecycle(root, manifest, report)
            path = trial / KEYCHAIN_OBSERVATION_FILE

            def grade():
                validate_evidence(report, manifest, devices, mac_samples, path, trial, trial,
                                  phone_candidate, phone_receipt_digest=phone_digests["codex"],
                                  final_mac_capture_digest=final_mac_digest, **lifecycle)

            grade()
            with (replace_fixture_evidence(path, None),
                  self.assertRaisesRegex(Hold, "retained native Keychain observation")):
                grade()
            with (replace_fixture_evidence(path, path.read_bytes()),
                  self.assertRaisesRegex(Hold, "file was replaced or modified")):
                grade()

    def test_trust_recovery_requires_native_observation(self):
        with tempfile.TemporaryDirectory(prefix="w4-trust-") as scratch:
            root = Path(scratch).resolve()
            artifact = root / "mac.zip"
            artifact.write_bytes(b"fixture Mac candidate")
            phone_candidate = root / "phone.ipa"
            manifest, report, mac_samples = evidence_fixture(artifact, phone_candidate=phone_candidate)
            directory = root / "captures"
            phones, digests, final_mac_digest = retain_fixture_attachment_trial(directory, manifest, report, mac_samples)
            lifecycle = retain_fixture_source_lifecycle(root, manifest, report)
            validate_evidence(report, manifest, phones, mac_samples, directory / KEYCHAIN_OBSERVATION_FILE,
                              directory, directory, phone_candidate, phone_receipt_digest=digests["codex"],
                              final_mac_capture_digest=final_mac_digest, **lifecycle)

            macs = validate_mac_samples(mac_samples, manifest["mac"], report, directory,
                                        final_capture_digest=final_mac_digest)
            validated_phones = validate_phone_samples(phones, manifest["phone"], report, directory,
                                                      macs, digests["codex"], None)
            resumed = attachment_path(directory, "claude_resumed")
            original = load(resumed)
            before_path = attachment_path(directory, "claude_reconnected")
            before = load(before_path)
            recovery = report["keychain_recovery"]["post_restart_attachment"]
            for trust in ({}, before["native_trust"], {**original["native_trust"], "phone": {
                    **original["native_trust"]["phone"], "host_pin_sha256": "c" * 64}}):
                record = {**original, "native_trust": trust}
                replacement = json.dumps(record).encode()
                resealed = deepcopy(macs)
                resealed["claude_disabled"][0]["attachment_sha256"]["claude_resumed"] = hashlib.sha256(
                    replacement).hexdigest()
                with replace_fixture_evidence(resumed, replacement), self.assertRaises(Hold):
                    validate_post_restart_attachment(recovery, report["providers"][0], validated_phones, resealed,
                                                     directory)

            args = argparse.Namespace(capture_attachment="claude_resumed", observation_output=resumed,
                                      expected_phone_receipt_sha256=digests["after_relaunch"])
            capture_prefix = [macs[stage] for stage in MAC_CAPTURE_ORDER[:MAC_CAPTURE_ORDER.index("claude_disabled")]]
            original_processes = mac_phone_check_path(directory, macs["claude_before"][0])
            with (replace_fixture_evidence(original_processes, None),
                  replace_fixture_evidence(resumed, None),
                  patch(f"{__name__}.retained_mac_prefix", return_value=capture_prefix),
                  patch("builtins.input", side_effect=AssertionError("Unexpected live View prompt"))):
                with self.assertRaisesRegex(Hold, "Missing or non-private retained iPhone file"):
                    collect_attachment(args, manifest)
                self.assertFalse(resumed.exists())
            initial = load(attachment_path(directory, "claude_initial"))
            reused_view = deepcopy(before)
            reused_view["view_id"] = initial["view_id"]
            reused_view["native_attachment"]["view_id"] = initial["view_id"]
            reused_view["native_trust"]["phone"]["view_id"] = initial["view_id"]
            for record, mtime_ns, message in (
                (reused_view, None, "reused view_id"),
                ({**before, "mac_target": {**before["mac_target"], "runtime_id": "f" * 32}},
                 None, "mac_target mismatch"),
                (before, macs["after_restart"][0]["process_start"] * 1000, "out of order"),
            ):
                replacement = json.dumps(record).encode()
                resealed = deepcopy(macs)
                resealed["after_restart"][0]["attachment_sha256"]["claude_reconnected"] = hashlib.sha256(
                    replacement).hexdigest()
                prefix = [resealed[stage] for stage in MAC_CAPTURE_ORDER[:MAC_CAPTURE_ORDER.index("claude_disabled")]]
                with (self.subTest(earlier_receipt=message),
                      replace_fixture_evidence(before_path, replacement, mtime_ns=mtime_ns)):
                    with self.assertRaisesRegex(Hold, message):
                        validate_post_restart_attachment(recovery, report["providers"][0], validated_phones,
                                                         resealed, directory)
                    with (replace_fixture_evidence(resumed, None),
                          patch(f"{__name__}.retained_mac_prefix", return_value=prefix),
                          patch("builtins.input", side_effect=AssertionError("Unexpected live View prompt")),
                          self.assertRaisesRegex(Hold, message)):
                        collect_attachment(args, manifest)
            for role, key, value, message in (
                ("host", "approved_phone_id", "c" * 32, "approved_phone_id mismatch"),
                ("phone", "decision", "fresh_pairing", "decision mismatch"),
                ("phone", "host_pin_sha256", "c" * 64, "host_pin_sha256 mismatch"),
                ("phone", "trial_connection_id", original["native_attachment"]["trial_connection_id"],
                 "trial_connection_id mismatch"),
            ):
                changed = deepcopy(before)
                changed["native_trust"][role][key] = value
                replacement = json.dumps(changed).encode()
                prefix = deepcopy(capture_prefix)
                restart, _ = prefix[MAC_CAPTURE_ORDER.index("after_restart")]
                restart["attachment_sha256"]["claude_reconnected"] = hashlib.sha256(replacement).hexdigest()
                with (self.subTest(earlier_role=role, earlier_field=key),
                      replace_fixture_evidence(before_path, replacement), replace_fixture_evidence(resumed, None),
                      patch(f"{__name__}.retained_mac_prefix", return_value=prefix),
                      patch("builtins.input", side_effect=AssertionError("Unexpected live View prompt")),
                      self.assertRaisesRegex(Hold, message)):
                    collect_attachment(args, manifest)

            cases = (
                ("claude_reconnected", "host", None, "Missing or conflicting"),
                ("claude_reconnected", "phone", {"decision": "fresh_pairing"}, "decision mismatch"),
                ("claude_resumed", "phone", None, "Missing or conflicting"),
                ("claude_resumed", "host", {"decision": "fresh_approval"}, "decision mismatch"),
                ("claude_resumed", "phone", {"pin_status": "needs_host_pin"}, "pin_status mismatch"),
                ("claude_resumed", "host", {"approved_phone_id": "c" * 32}, "approved_phone_id mismatch"),
                ("claude_resumed", "phone", {"host_pin_sha256": "c" * 64}, "host_pin_sha256 mismatch"),
                ("claude_resumed", "phone", {"trial_connection_id": fixture_trial_connection_id(2)},
                 "Missing or conflicting"),
                ("claude_resumed", "host", {"trial_connection_id": fixture_trial_connection_id(2)},
                 "Missing or conflicting"),
                ("claude_resumed", "phone", {"trial_connection_id": "a" * 64}, "Invalid native trial connection ID"),
                ("claude_resumed", "host", {"trial_connection_id": "0" * 32}, "Invalid native trial connection ID"),
                ("claude_resumed", "phone", {"connection_id": "a" * 64}, "Invalid native trust event fields"),
                ("claude_resumed", "host", {"connection_id": "a" * 64}, "Invalid native trust event fields"),
                *(("claude_resumed", "phone", {key: "f" * 32}, "Missing or conflicting") for key in ATTACHMENT_IDS),
                ("claude_resumed", "host", {"terminal_output": "fixture"}, "Invalid native trust event fields"),
                ("claude_resumed", "phone", {"conflict": True}, "Missing or conflicting"),
                ("claude_resumed", "phone", {"wrong_launch": True}, "processID mismatch"),
            )
            for index, (stage, role, changes, message) in enumerate(cases):
                def edit(event_stage, event_role, event, trust):
                    if (event_stage, event_role) != (stage, role):
                        return [event]
                    if changes is None:
                        return []
                    if "wrong_launch" in changes:
                        return [{**event, "processID": phones[0]["launch_pid"]}]
                    prefix = HOST_TRUST_PREFIX if role == "host" else PHONE_TRUST_PREFIX
                    if "conflict" in changes:
                        return [event, {**event, "eventMessage": prefix + json.dumps(
                            {**trust, "host_pin_sha256": "c" * 64})}]
                    return [{**event, "eventMessage": prefix + json.dumps({**trust, **changes})}]

                with self.subTest(stage=stage, role=role, changes=changes), self.assertRaisesRegex(Hold, message):
                    retain_fixture_attachment_trial(root / f"hold-{index}", manifest, deepcopy(report), mac_samples,
                                                    edit_trust_events=edit)
                self.assertFalse(attachment_path(root / f"hold-{index}", stage).exists())

            for replaced in (False, True):
                def retire_resumed(stage, event, native):
                    if stage != "claude_resumed":
                        return [event]
                    retired = {**event, "timestamp": "1970-01-01 00:00:00.002275+0000",
                               "eventMessage": ATTACHMENT_EVENT_PREFIX + "retired " + json.dumps(native)}
                    if not replaced:
                        return [event, retired]
                    replacement = {**native, "view_id": "f" * 32, "attachment_epoch": "e" * 32}
                    attached = {**event, "timestamp": "1970-01-01 00:00:00.002276+0000",
                                "eventMessage": ATTACHMENT_EVENT_PREFIX + "attached " + json.dumps(replacement)}
                    return [event, retired, attached]

                directory = root / f"retired-{replaced}"
                message = "Live native View changed" if replaced else "Missing or conflicting live native View"
                with self.subTest(replaced=replaced), self.assertRaisesRegex(Hold, message):
                    retain_fixture_attachment_trial(directory, manifest, deepcopy(report), mac_samples,
                                                    edit_native_events=retire_resumed)
                self.assertFalse(attachment_path(directory, "claude_resumed").exists())

    def test_phone_trust_matches_live_view_on_same_connection(self):
        stage = "claude_resumed"
        retired_ids = {"view_id": "f" * 32, "attachment_epoch": "e" * 32}
        retired_at = "1970-01-01 00:00:00.002271+0000"

        def edit_native_events(event_stage, event, native):
            if event_stage != stage:
                return [event]
            retired = json.dumps({**native, **retired_ids})
            return [
                {**event, "timestamp": retired_at, "eventMessage": ATTACHMENT_EVENT_PREFIX + "attached " + retired},
                {**event, "timestamp": "1970-01-01 00:00:00.002272+0000",
                 "eventMessage": ATTACHMENT_EVENT_PREFIX + "retired " + retired},
                event,
            ]

        with tempfile.TemporaryDirectory(prefix="w4-live-view-trust-") as scratch:
            root = Path(scratch).resolve()
            artifact = root / "mac.zip"
            artifact.write_bytes(b"fixture Mac candidate")
            manifest, report, mac_samples = evidence_fixture(artifact)
            for live_count in (1, 2, 0):
                def edit_trust_events(event_stage, role, event, trust):
                    if (event_stage, role) != (stage, "phone"):
                        return [event]
                    retired = {**event, "timestamp": retired_at,
                               "eventMessage": PHONE_TRUST_PREFIX + json.dumps({**trust, **retired_ids})}
                    return [retired, *([event] * live_count)]

                directory = root / f"live-count-{live_count}"
                receipt = attachment_path(directory, stage)
                with self.subTest(live_count=live_count):
                    if live_count == 1:
                        retain_fixture_attachment_trial(directory, manifest, deepcopy(report), deepcopy(mac_samples),
                                                        edit_native_events=edit_native_events,
                                                        edit_trust_events=edit_trust_events)
                        record = load(receipt)
                        trust = record["native_trust"]["phone"]
                        for key in ("trial_connection_id", *ATTACHMENT_IDS):
                            self.assertEqual(trust[key], record["native_attachment"][key])
                    else:
                        with self.assertRaisesRegex(Hold, "Missing or conflicting.*phone trust"):
                            retain_fixture_attachment_trial(directory, manifest, deepcopy(report), deepcopy(mac_samples),
                                                            edit_native_events=edit_native_events,
                                                            edit_trust_events=edit_trust_events)
                        self.assertFalse(receipt.exists())

    def test_post_restart_attachment_observation(self):
        with tempfile.TemporaryDirectory(prefix="w4-attachments-") as scratch:
            root = Path(scratch).resolve()
            artifact = root / "mac.zip"
            artifact.write_bytes(b"fixture Mac candidate")
            phone_candidate = root / "phone.ipa"
            manifest, report, mac_samples = evidence_fixture(artifact, phone_candidate=phone_candidate)
            directory = root / "captures"
            phones, phone_digests, final_mac_digest = retain_fixture_attachment_trial(
                directory, manifest, report, mac_samples)
            lifecycle = retain_fixture_source_lifecycle(root, manifest, report)
            denial = directory / KEYCHAIN_OBSERVATION_FILE

            def validate(owner_report=report):
                validate_evidence(owner_report, manifest, phones, mac_samples, denial, directory, directory,
                                  phone_candidate, phone_receipt_digest=phone_digests["codex"],
                                  final_mac_capture_digest=final_mac_digest, **lifecycle)

            validate()
            for stage in ATTACHMENT_STAGES:
                path = attachment_path(directory, stage)
                for replacement in (None, path.with_name(path.name + ".original"), path.read_bytes() + b"\n"):
                    with (self.subTest(stage=stage, change=type(replacement).__name__),
                          replace_fixture_evidence(path, replacement), self.assertRaises(Hold)):
                        validate()
                record = load(path)
                self.assertEqual(set(record), {"stage", "observed_unix_us", "mac_target", "native_attachment",
                                               "native_trust", "tcp_connection", *ATTACHMENT_IDS,
                                               "phone_launch_identity", "phone_launch_pid", "phone_receipt_sha256",
                                               "mac_capture_sha256", "mac_pid", "mac_process_start",
                                               "listener_generation", "endpoint"})
                self.assertEqual(record["native_attachment"]["socket_generation"],
                                 record["tcp_connection"]["socket_generation"])

            for key in ATTACHMENT_IDS:
                changed = deepcopy(report)
                recovery = changed["keychain_recovery"]["post_restart_attachment"]
                recovery[key] = "f" * 32
                if key in ("session_id", "runtime_id"):
                    changed["providers"][0][key] = recovery[key]
                    changed["providers"][0][f"reconnected_{key}"] = recovery[key]
                with self.subTest(owner_claim=key), self.assertRaisesRegex(Hold, key):
                    validate(changed)

            for stage, too_late in (("claude_initial", 2071), ("claude_reconnected", 2100),
                                    ("claude_resumed", 2280)):
                path = attachment_path(directory, stage)
                with (self.subTest(stage=stage, late=too_late),
                      replace_fixture_evidence(path, path.read_bytes(), mtime_ns=too_late * 1000),
                      self.assertRaisesRegex(Hold, "out of order")):
                    validate()

            macs = validate_mac_samples(mac_samples, manifest["mac"], report, directory,
                                        final_capture_digest=final_mac_digest)
            validated_phones = validate_phone_samples(phones, manifest["phone"], report, directory,
                                                      macs, phone_digests["codex"], None)

            resumed = attachment_path(directory, "claude_resumed")
            initial = load(attachment_path(directory, "claude_initial"))
            recovery = report["keychain_recovery"]["post_restart_attachment"]
            original = load(resumed)
            args = argparse.Namespace(capture_attachment="claude_resumed", observation_output=resumed,
                                      expected_phone_receipt_sha256=phone_digests["after_relaunch"])
            prefix = [macs[stage] for stage in MAC_CAPTURE_ORDER[:MAC_CAPTURE_ORDER.index("claude_disabled")]]
            for key, value in (("runtime_id", "f" * 32), ("view_id", initial["view_id"]),
                               ("attachment_epoch", initial["attachment_epoch"])):
                entered = {**original, key: value}
                with (self.subTest(collector_conflict=key), replace_fixture_evidence(resumed, None),
                      patch(f"{__name__}.retained_mac_prefix", return_value=prefix),
                      patch(f"{__name__}.launchd_pid", side_effect=AssertionError("Unexpected live process lookup")),
                      patch("builtins.input", side_effect=[*(entered[k] for k in ATTACHMENT_IDS), entered["endpoint"]]),
                      patch.object(time, "time_ns", return_value=original["observed_unix_us"] * 1000)):
                    with self.assertRaisesRegex(Hold, key):
                        collect_attachment(args, manifest)
                    self.assertFalse(resumed.exists())

            changes = {
                "stage": initial["stage"],
                "phone_launch_identity": initial["phone_launch_identity"],
                "phone_launch_pid": initial["phone_launch_pid"],
                "mac_capture_sha256": initial["mac_capture_sha256"],
                "listener_generation": initial["listener_generation"],
                "mac_target": {"session_id": "f" * 32, "runtime_id": recovery["runtime_id"]},
                "endpoint": "192.168.42.8:49153",
                "view_id": initial["view_id"],
                "attachment_epoch": initial["attachment_epoch"],
                "native_attachment": initial["native_attachment"],
                "tcp_connection": {**original["tcp_connection"], "peer_port": 49154},
                "observed_unix_us": macs["claude_resumed"][0]["capture_end_unix_us"],
                "terminal_output": "fixture",
                "credential": "fixture",
                "key": "fixture",
            }
            for key, value in changes.items():
                replacement = json.dumps({**original, key: value}).encode()
                changed = deepcopy(macs)
                changed["claude_disabled"][0]["attachment_sha256"]["claude_resumed"] = hashlib.sha256(
                    replacement).hexdigest()
                with (self.subTest(retained_conflict=key), replace_fixture_evidence(resumed, replacement),
                      self.assertRaises(Hold)):
                    validate_post_restart_attachment(recovery, report["providers"][0],
                                                     validated_phones, changed, directory)
            without_native = original.copy()
            without_native.pop("native_attachment")
            with (replace_fixture_evidence(resumed, json.dumps(without_native).encode()),
                  self.assertRaisesRegex(Hold, "Unexpected fields in attachment observation")):
                validate_post_restart_attachment(recovery, report["providers"][0], validated_phones, macs, directory)
            crossed = deepcopy(original)
            crossed["tcp_connection"]["socket_generation"] = initial["tcp_connection"]["socket_generation"]
            replacement = json.dumps(crossed).encode()
            changed = deepcopy(macs)
            changed["claude_disabled"][0]["attachment_sha256"]["claude_resumed"] = hashlib.sha256(
                replacement).hexdigest()
            with (replace_fixture_evidence(resumed, replacement),
                  self.assertRaisesRegex(Hold, "socket_generation mismatch")):
                validate_post_restart_attachment(recovery, report["providers"][0], validated_phones,
                                                 changed, directory)
            validate()

    def test_post_restart_attachment_missing_or_conflicting_holds(self):
        stage_drops = {
            "missing": (lambda event, native: [], "Missing or conflicting live native View"),
            "stale": (lambda event, native: [{**event, "timestamp": "1970-01-01 00:00:00.002270+0000"}],
                      "Missing or conflicting live native View"),
            "other_process": (lambda event, native: [{**event, "processID": 20}], "processID mismatch"),
        }

        def native_event(event, native, action="attached", **changes):
            return {**event, "eventMessage": ATTACHMENT_EVENT_PREFIX + action + " " + json.dumps({**native, **changes})}

        stage_drops.update({
            "view": (lambda event, native: [native_event(event, native, view_id="f" * 32)], "view_id mismatch"),
            "epoch": (lambda event, native: [native_event(event, native, attachment_epoch="f" * 32)],
                      "attachment_epoch mismatch"),
            "connection": (lambda event, native: [native_event(event, native, socket_descriptor=13)],
                           "socket_descriptor mismatch"),
            "crossed_socket": (lambda event, native: [native_event(event, native, socket_generation=f"{0x82:016x}")],
                               "socket_generation mismatch"),
            "missing_socket": (lambda event, native: [
                native_event(event, {key: value for key, value in native.items() if key != "socket_generation"}),
            ], "Invalid native View event"),
            "legacy_connection": (lambda event, native: [native_event(event, {
                key: value for key, value in native.items() if key != "trial_connection_id"
            }, connection_id="a" * 64)], "Invalid native View event"),
            "transcript_as_connection": (lambda event, native: [
                native_event(event, native, trial_connection_id="a" * 64),
            ], "Invalid native trial connection ID"),
            "reused_connection": (lambda event, native: [
                native_event(event, native, trial_connection_id=fixture_trial_connection_id(2)),
            ], "reused the native connection"),
            "wrong_generation": (lambda event, native: [
                native_event(event, native, native_listener_generation=f"{1:032x}")], "different listener generation"),
            "retired": (lambda event, native: [event, {
                **native_event(event, native, action="retired"), "timestamp": "1970-01-01 00:00:00.002274+0000",
            }], "Missing or conflicting live native View"),
            "ambiguous": (lambda event, native: [
                event, native_event(event, native, trial_connection_id=fixture_trial_connection_id(15)),
            ], "Missing or conflicting live native View"),
        })
        for case, (edit_event, message) in stage_drops.items():
            with self.subTest(case=case), tempfile.TemporaryDirectory(prefix="w4-attachments-hold-") as scratch:
                root = Path(scratch).resolve()
                artifact = root / "mac.zip"
                artifact.write_bytes(b"fixture Mac candidate")
                manifest, report, mac_samples = evidence_fixture(artifact)
                directory = root / "captures"

                def edit_resumed(stage, event, native):
                    return edit_event(event, native) if stage == "claude_resumed" else [event]

                with self.assertRaisesRegex(Hold, message):
                    retain_fixture_attachment_trial(directory, manifest, report, mac_samples,
                                                    edit_native_events=edit_resumed)
                self.assertFalse(attachment_path(directory, "claude_resumed").exists())

    def test_authenticated_live_review_before_candidate(self):
        source, review = staging_fixture()
        now = 1_800_000_000
        authorization = authorization_fixture(review, now + 600)
        authority = RELEASE_KIT / "w4-release-authority"
        scratch = Path("/private/release-scratch")
        tools = RELEASE_KIT / "W4Verifier"

        def attempt(*receipts, snapshots=(), candidate_review=review, status=0, hold=None, expected):
            effects = []
            live = iter(snapshots)
            responses = iter(receipts)

            def release_process(argv, **kwargs):
                if argv[0] == "/usr/bin/codesign":
                    self.assertTrue(kwargs["check"])
                    self.assertEqual(argv[-3:-1], ["--sign", "fixture identity"])
                    if argv[-1] == agent:
                        self.assertEqual(argv[-5:-3], ["--identifier", AGENT])
                        effects.append("sign agent")
                    else:
                        self.assertEqual(argv[-1], app)
                        effects.append("sign app")
                    fixture_mac_sign(argv[-1])
                    return subprocess.CompletedProcess(argv, 0)
                self.assertEqual(argv, [authority])
                self.assertEqual(kwargs["cwd"], RELEASE_KIT)
                self.assertEqual(kwargs["env"]["PATH"], f"{tools / 'bin'}:/usr/bin:/bin")
                self.assertEqual(decode(kwargs["input"]), {"source": source})
                effects.append("external")
                receipt = next(responses, authorization)
                stdout = receipt if isinstance(receipt, bytes) else json.dumps(receipt).encode()
                return subprocess.CompletedProcess(argv, status, stdout)

            def prepare_preflight(expected_review):
                self.assertEqual(expected_review, review)
                effects.append("compile candidate preflight")

                def preflight():
                    effects.append("candidate preflight")
                    return candidate_review

                return preflight

            def stage(passing, recheck):
                self.assertEqual(passing, review)
                effects.append("candidate build")
                inputs = ReleaseInputs(ExitStack())
                payload = sign_mac_release(agent, "fixture identity", inputs, recheck, identifier=AGENT, bundle=app)
                sign_mac_release(app, "fixture identity", inputs, recheck, expected=payload)
                return "candidate"

            def release():
                candidate, receipt, recheck = reviewed_stage(
                    lambda: next(live, source),
                    lambda actual: authorize_live_review(authority, {"source": actual}),
                    prepare_preflight, stage, authorization["reviewer_id"],
                )
                recheck()
                effects.append("publish")
                return candidate, receipt

            with (tempfile.TemporaryDirectory(prefix="w4-review-signing-") as directory,
                  patch(f"{__name__}.time.time", return_value=now),
                  patch(f"{__name__}.verify_mac_signing_payload"),
                  patch(f"{__name__}.subprocess.run", side_effect=release_process)):
                app = Path(directory).resolve() / APP
                fixture_mac_bundle(app)
                agent = app / "Contents/Resources/host-agent"
                agent.parent.mkdir(parents=True)
                agent.write_bytes(fixture_mac_executable(b"fixture signing input"))
                if hold:
                    with self.assertRaisesRegex(Hold, hold):
                        release()
                else:
                    self.assertEqual(release(), ("candidate", authorization))
            self.assertEqual(effects, expected)

        external = ["external"]
        compiled = external + ["compile candidate preflight"]
        preflight = compiled + external + ["candidate preflight"]
        build = preflight + external + ["candidate build"]
        agent_signed = build + external + ["sign agent"]
        app_signed = agent_signed + external + ["sign app"]
        staged = app_signed + external + ["candidate preflight"] + external
        attempt(expected=staged + external + ["publish"])
        for field_name in ("base", "head"):
            with self.subTest(moved_ref=field_name):
                moved = {**source, field_name: "0" * 40}
                attempt(snapshots=(source, moved), hold="live PR changed", expected=external)
                attempt(snapshots=(source, source, moved), hold="live PR changed", expected=compiled + external)
                attempt(snapshots=(source, source, source, source, moved), hold="live PR changed",
                        expected=build + external)
                attempt(snapshots=(source,) * 5 + (moved,), hold="live PR changed",
                        expected=agent_signed + external)
                attempt(snapshots=(source,) * 6 + (moved,), hold="live PR changed", expected=app_signed + external)
                attempt(snapshots=(source,) * 8 + (moved,), hold="live PR changed", expected=staged + external)

        for field_name, wrong in (("pr", 124), ("base_ref", "other"), ("base", "0" * 40),
                                  ("head", "0" * 40), ("tree", "0" * 40), ("archive_sha256", "0" * 64)):
            with self.subTest(mismatched=field_name):
                attempt({**authorization, "review": {**review, field_name: wrong}},
                        hold="different source", expected=external)

        stale = {**authorization, "expires_at": now + HOST_GUARD_LIFETIME}
        attempt(stale, hold="approval is stale", expected=external)
        attempt(authorization, stale, hold="approval is stale", expected=compiled + external)
        attempt(authorization, authorization, authorization, stale,
                hold="approval is stale", expected=build + external)
        changed_review = {**review, "artifact_sha256": "0" * 64}
        attempt(authorization, authorization, {**authorization, "review": changed_review},
                hold="review or independent approval changed", expected=preflight + external)
        attempt(authorization, authorization, {**authorization, "review": {**review, "artifact_ref": "/other.json"}},
                hold="review or independent approval changed", expected=preflight + external)
        attempt(authorization, authorization, {**authorization, "approval_id": 457},
                hold="review or independent approval changed", expected=preflight + external)
        attempt(authorization, authorization, {**authorization, "approval_body_sha256": "0" * 64},
                hold="review or independent approval changed", expected=preflight + external)
        attempt({**authorization, "reviewer_id": 999}, hold="reviewer_id mismatch", expected=external)
        attempt({**authorization, "review": {**review, "artifact_sha256": ""}},
                hold="Invalid sealed review digest", expected=external)
        attempt(authorization, candidate_review=changed_review,
                hold="Candidate preflight disagrees", expected=preflight)

# @security: a self-verifier cannot substitute for external authority.
        for missing in (None, {}, review):
            attempt(missing, hold="Missing external live review authorization", expected=external)
        attempt(b"{", hold="Invalid external live review authorization", expected=external)
        attempt(b'{"review": {}, "review": {}}', hold="Invalid external live review authorization", expected=external)
        attempt(b" " * (RELEASE_AUTHORIZATION_LIMIT + 1), hold="authorization exceeds its bound", expected=external)
        attempt(status=2, hold="External live review authority rejected the request", expected=external)
        with self.assertRaisesRegex(Hold, "administrator's release kit"):
            retained_release_authority()

        with tempfile.TemporaryDirectory(prefix="w4-verifier-custody-") as temporary:
            writable = Path(temporary) / "W4Verifier"
            writable.mkdir()
            writable.chmod(0o777)
            with (patch(f"{__name__}.verifier_bundle_digests", return_value={}),
                  patch(f"{__name__}.output") as invoke):
                with self.assertRaisesRegex(Hold, "administrator-owned installation"):
                    retained_release_tools(writable, "0" * 64)
                invoke.assert_not_called()
            script = "scripts/phase-code-review.cjs"
            for name in (script, "bin/gh", "bin/node"):
                path = writable / name
                path.parent.mkdir(exist_ok=True)
                path.write_bytes(b"fixture verifier tool")
            pin = {script: sha256(writable / script)}
            tool_output = (b"fixture tool:\n\t/usr/lib/libSystem.B.dylib\n",) * 2 + (b"v24.0.0\n",)
            with (patch(f"{__name__}.verifier_bundle_digests", side_effect=lambda *_: pin.copy()),
                  patch(f"{__name__}.retained_entry"), patch(f"{__name__}.verify_code"),
                  patch(f"{__name__}.output", side_effect=tool_output) as invoke):
                self.assertEqual(retained_release_tools(writable, "0" * 64),
                                 {name: sha256(writable / name) for name in (script, "bin/gh", "bin/node")})
                invoke.reset_mock()
                (writable / script).write_bytes(b"different verifier tool")
                with self.assertRaisesRegex(Hold, "retained verifier file mismatch"):
                    retained_release_tools(writable, "0" * 64)
                invoke.assert_not_called()

        with tempfile.TemporaryDirectory(prefix="w4-mac-signing-") as temporary:
            root = Path(temporary)
            source_dir = argparse.Namespace(root=root / "source", outputs=root)
            agent = root / "mac-target/aarch64-apple-darwin/release/host-agent"
            agent.parent.mkdir(parents=True)
            agent.write_bytes(fixture_mac_executable(b"fixture Cargo output"))
            agent.chmod(0o755)
            config = source_dir.root / "config/tmux.conf"
            config.parent.mkdir(parents=True)
            config.write_text("set -g mouse on\n", encoding="utf-8")
            inputs = Mock()
            inputs.use.side_effect = lambda effect, *args, **kwargs: effect(*args, **kwargs)
            with patch(f"{__name__}.run") as invoke:
                def expired_after_agent_build():
                    invoke.assert_called_once()
                    self.assertEqual(invoke.call_args.args[:2], ("cargo", "build"))
                    raise Hold("External independent approval is stale")

                with self.assertRaisesRegex(Hold, "approval is stale"):
                    build_mac(source_dir, inputs, review, scratch / "helper", tools, "fixture requirement", {},
                              expired_after_agent_build)
                invoke.assert_called_once()

        with tempfile.TemporaryDirectory(prefix="w4-phone-signing-") as temporary:
            archive = source_archive_fixture()
            staged = ReleaseSource(Path(temporary), archive, hashlib.sha256(archive).hexdigest())
            project = staged.root / TAURI_SOURCE / "gen/apple"
            project.mkdir(parents=True)
            inputs = Mock()
            inputs.use.side_effect = lambda effect, *args, **kwargs: effect(*args, **kwargs)
            with patch(f"{__name__}.run") as invoke:
                def expired_after_init():
                    invoke.assert_called_once()
                    self.assertEqual(invoke.call_args.args[2:4], ("ios", "init"))
                    raise Hold("External independent approval is stale")

                with self.assertRaisesRegex(Hold, "approval is stale"):
                    build_phone(staged, inputs, "1000.0.1", "EXAMPLETEA", tools, {}, expired_after_init)
                invoke.assert_called_once()

    @unittest.skipUnless(sys.platform == "darwin" and os.uname().machine == "arm64", "requires native arm64 signing")
    def test_native_mac_signing_payload(self):
        with tempfile.TemporaryDirectory(prefix="w4-native-signing-") as directory, ExitStack() as cleanup:
            root = Path(directory)
            source = root / "main.c"
            source.write_text("int main(void) { return 0; }\n", encoding="utf-8")
            inputs = ReleaseInputs(cleanup)
            for linker_flag in ("-adhoc_codesign", "-no_adhoc_codesign"):
                with self.subTest(linker_flag=linker_flag):
                    executable = root / linker_flag[1:]
                    run("/usr/bin/clang", "-arch", "arm64", f"-Wl,{linker_flag}", source, "-o", executable)
                    unsigned = executable.read_bytes()
                    run("/usr/bin/codesign", "--force", "--options", "runtime", "--timestamp=none",
                        "--identifier", HELPER, "--sign", "-", executable)
                    verify_code(executable)
                    signed = executable.read_bytes()
                    self.assertNotEqual(unsigned, signed)
                    verify_mac_signing_payload(unsigned, signed, inputs)

    @unittest.skipUnless(hasattr(os, "chflags"), "release input protection uses macOS file flags")
    def test_mac_allocator_output_handoff(self):
        unsigned = fixture_mac_executable(b"original")
        fstat = os.fstat
        verify = ReleaseInputs.verify
        set_flags = set_input_flags
        cases = (("before registration", "replacement"), ("before registration", "mutation"),
                 ("allocator input", "replacement"), ("allocator input", "mutation"),
                 ("release inputs", "replacement"), ("release inputs", "mutation"), ("sealing", "mutation"))
        for checkpoint, change in cases:
            with self.subTest(checkpoint=checkpoint, change=change), ExitStack() as cleanup:
                inputs = ReleaseInputs(cleanup)
                payload = b"original" if change == "replacement" else b"modified"
                signed = fixture_mac_executable(payload, b"S" * 32)
                output_paths = []

                def allocate(*argv):
                    allocated = argv[2].with_name("allocated")
                    self.assertFalse(allocated.exists())
                    output_paths.append(allocated)
                    fixture_mac_allocate(argv)

                def change_output():
                    allocated = output_paths.pop()
                    metadata = allocated.lstat()
                    if metadata.st_flags & stat.UF_IMMUTABLE:
                        set_flags(allocated, metadata.st_flags & ~stat.UF_IMMUTABLE)
                    if change == "replacement":
                        replacement = allocated.with_name("replacement")
                        replacement.write_bytes(allocated.read_bytes())
                        replacement.replace(allocated)
                    else:
                        allocated.write_bytes(fixture_mac_executable(payload, bytes(32)))
                        os.utime(allocated, ns=(metadata.st_atime_ns, metadata.st_mtime_ns))

                def stat_with_change(descriptor):
                    metadata = fstat(descriptor)
                    if (checkpoint == "before registration" and output_paths
                            and os.path.samestat(metadata, output_paths[0].lstat())):
                        change_output()
                        return fstat(descriptor)
                    return metadata

                def verify_with_change(custody):
                    role = "release inputs" if custody is inputs else "allocator input"
                    if output_paths and checkpoint == role:
                        change_output()
                    verify(custody)

                def seal_with_change(path, flags):
                    if checkpoint == "sealing" and output_paths == [path]:
                        change_output()
                    set_flags(path, flags)

                error = ("Invalid Mac allocator output" if (checkpoint, change) == ("before registration", "replacement")
                         else "Build input custody changed")
                with (patch(f"{__name__}.run", side_effect=allocate) as allocator,
                      patch.object(os, "fstat", side_effect=stat_with_change),
                      patch.object(ReleaseInputs, "verify", verify_with_change),
                      patch(f"{__name__}.set_input_flags", side_effect=seal_with_change),
                      self.assertRaisesRegex(Hold, f"{error}: .*/allocated")):
                    verify_mac_signing_payload(unsigned, signed, inputs)
                allocator.assert_called_once()
                self.assertFalse(output_paths)

    @unittest.skipUnless(sys.platform == "darwin" and os.geteuid() != 0,
                         "staging custody fixture requires an unprivileged Mac process")
    def test_release_staging_path_custody(self):
        with tempfile.TemporaryDirectory(prefix="w4-staging-custody-") as temporary:
            root = Path(temporary).resolve()
            parent = root / "administrator"
            parent.mkdir(mode=0o755)
            staging = parent / "release"
            staging.mkdir(mode=0o700)
            alias = root / "alias"
            alias.symlink_to(parent, target_is_directory=True)
            linked_stage = parent / "linked-release"
            linked_stage.symlink_to(staging, target_is_directory=True)
            args = argparse.Namespace(
                staging_dir=staging, team="TEAMID0001", reviewer_id=123,
                expected_verifier_install_sha256="0" * 64, expected_build_number_ledger_sha256="0" * 64,
            )
            native_lstat = Path.lstat
            native_entry = retained_entry
            checked = []

            def provisioned_lstat(path, *args, **kwargs):
                metadata = native_lstat(path, *args, **kwargs)
                if path not in staging.parents:
                    return metadata
                values = list(metadata)
                values[stat.ST_UID] = os.geteuid() if case == "user-owned ancestor" and path == parent else 0
                values[stat.ST_MODE] = stat.S_IFDIR | 0o755
                if path == parent:
                    if case == "group-writable ancestor":
                        values[stat.ST_MODE] |= 0o020
                    elif case == "other-writable ancestor":
                        values[stat.ST_MODE] |= 0o002
                    elif case == "non-directory ancestor":
                        values[stat.ST_MODE] = stat.S_IFREG | 0o644
                return os.stat_result(values)

            def check_entry(path, **kwargs):
                checked.append(path)
                self.assertEqual(kwargs, {"directory": True})
                if path == parent and case in ("ancestor ACL", "unreadable ancestor ACL"):
                    lib = Mock()
                    lib.acl_get_link_np.return_value = 1 if case == "ancestor ACL" else None
                    with (patch(f"{__name__}.ctypes.CDLL", return_value=lib),
                          patch(f"{__name__}.ctypes.get_errno", return_value=errno.EACCES)):
                        return native_entry(path, **kwargs)
                return native_entry(path, **kwargs)

            cases = (
                ("healthy", staging, None),
                ("relative", Path("release"), "canonical absolute"),
                ("noncanonical", parent / ".." / parent.name / staging.name, "canonical absolute"),
                ("symlink ancestor", alias / staging.name, "canonical absolute"),
                ("symlink staging", linked_stage, "canonical absolute"),
                ("user-owned ancestor", staging, "administrator-owned"),
                ("group-writable ancestor", staging, "administrator-owned"),
                ("other-writable ancestor", staging, "administrator-owned"),
                ("non-directory ancestor", staging, "administrator-owned"),
                ("ancestor ACL", staging, "Extended ACL"),
                ("unreadable ancestor ACL", staging, "Could not inspect"),
                ("nonprivate staging", staging, "private 0700"),
            )
            for case, path, error in cases:
                checked.clear()
                staging.chmod(0o755 if case == "nonprivate staging" else 0o700)
                effects = {name: Mock(name=name) for name in (
                    "retained_release_tools", "live_source", "reserve_build_number", "build_swift",
                    "candidate_signer", "sign_mac_release", "run", "output",
                )}
                with (self.subTest(case=case), patch.object(Path, "lstat", provisioned_lstat),
                      patch(f"{__name__}.retained_entry", side_effect=check_entry),
                      patch(f"{__name__}.retained_release_authority", return_value=RELEASE_KIT / "w4-release-authority"),
                      patch.multiple(sys.modules[__name__], **effects)):
                    if error is None:
                        self.assertEqual(release_staging_directory(path), staging)
                        self.assertEqual(checked, list(reversed(staging.parents)))
                    else:
                        args.staging_dir = path
                        with self.assertRaisesRegex(Hold, error):
                            stage_release(args)
                        if error == "canonical absolute":
                            self.assertFalse(checked)
                        else:
                            self.assertIn(parent, checked)
                    for effect in effects.values():
                        effect.assert_not_called()

    @unittest.skipUnless(hasattr(os, "chflags"), "release input protection uses macOS file flags")
    def test_release_source_snapshot_custody(self):
        archive = source_archive_fixture(helper_source=(ROOT / "scripts/w4_review_helper.swift").read_bytes())
        archive_sha256 = hashlib.sha256(archive).hexdigest()
        source, review = ({**item, "archive_sha256": archive_sha256} for item in staging_fixture())
        authorization = authorization_fixture(review, int(time.time()) + 600)
        team = "TEAMID0001"
        signatures = {
            name: {"identifier": identifier, "team": team, "cdhash": "1" * 40}
            for name, identifier in (("w4-review-helper", HELPER), ("host-agent", AGENT), ("Phone.app", BUNDLE))
        }
        cases = (
            (None, None, [HELPER, AGENT, APP, "iOS"]),
            ("hard-linked iOS Cargo output", None, [HELPER, AGENT, APP, "iOS"]),
            ("fresh IPA in replacement environment", None, [HELPER, AGENT, APP, "iOS"]),
            ("preflight tool after verification", "Build input custody changed", []),
            ("helper source", "Staged source changed", []),
            ("helper source deletion", r"Staged source missing: scripts/w4_review_helper\.swift", []),
            ("helper code during signing", "Mac executable payload changed", [HELPER]),
            ("Mac allocator input replaced", "Build input custody changed: .*/original", [HELPER]),
            ("Mac allocator output mutated", "Build input custody changed: .*/allocated", [HELPER]),
            ("Mac source during bundling", "Build input custody changed", [HELPER]),
            ("Mac dependency during bundling", "Build input custody changed", [HELPER]),
            ("agent code during signing", "Mac executable payload changed", [HELPER, AGENT]),
            ("app code during signing", "Mac executable payload changed", [HELPER, AGENT, APP]),
            ("app resource during signing", "Mac bundle payload changed", [HELPER, AGENT, APP]),
            ("extra signature resource", "Mac bundle payload changed", [HELPER, AGENT, APP]),
            ("archived Mac resource", "Archived Mac bundle differs", [HELPER, AGENT, APP]),
            ("iOS source during init", "Build input custody changed", [HELPER, AGENT, APP]),
            ("iOS config during init", "Build input custody changed", [HELPER, AGENT, APP]),
            ("iOS project after init", "Build input custody changed", [HELPER, AGENT, APP]),
            ("iOS tool after init", "Build input custody changed", [HELPER, AGENT, APP]),
            ("iOS source during archive", "Build input custody changed", [HELPER, AGENT, APP, "iOS"]),
            ("iOS signing input during archive", "Build input custody changed", [HELPER, AGENT, APP, "iOS"]),
            ("iOS signing input restored during archive", "Build input custody changed", [HELPER, AGENT, APP, "iOS"]),
            ("iOS archive during export", "Build input custody changed", [HELPER, AGENT, APP, "iOS"]),
            ("iOS export options during signing", "Build input custody changed", [HELPER, AGENT, APP, "iOS"]),
            ("publication", "Staged source changed", [HELPER, AGENT, APP, "iOS"]),
            ("retained IPA", "retained phone.ipa mismatch", [HELPER, AGENT, APP, "iOS"]),
        )
        for mutation, hold, expected_signatures in cases:
            with self.subTest(mutation=mutation), tempfile.TemporaryDirectory(prefix="w4-release-custody-") as tmp:
                root = Path(tmp).resolve()
                worktree = root / "checkout"
                staging = root / "staging"
                kit = root / "kit"
                tools = kit / "W4Verifier"
                ledger = root / BUILD_NUMBER_LEDGER
                for directory in (worktree, staging, ledger.parent):
                    directory.mkdir(mode=0o700, parents=True)
                ledger.touch(mode=0o600)
                expected_ledger_digest = hashlib.sha256(b"").hexdigest()
                previous_entries = b""
                version = "1000.0.1"
                if mutation == "fresh IPA in replacement environment":
                    original = root / "original-home" / BUILD_NUMBER_LEDGER
                    original.parent.mkdir(mode=0o700, parents=True)
                    original.touch(mode=0o600)
                    first, expected_ledger_digest = reserve_build_number(original, expected_ledger_digest)
                    self.assertEqual(first, "1000.0.1")
                    previous_entries = original.read_bytes()
                    ledger.write_bytes(previous_entries)
                    version = "1000.0.2"
                tool_digests = {}
                for name in ("bin/gh", "bin/node", "scripts/gate-trailer.cjs", "scripts/phase-code-review.cjs"):
                    path = tools / name
                    path.parent.mkdir(parents=True, exist_ok=True)
                    path.write_bytes(name.encode())
                    tool_digests[name] = sha256(path)
                args = argparse.Namespace(
                    release_worktree=worktree, staging_dir=staging, team=team, reviewer_id=authorization["reviewer_id"],
                    expected_verifier_install_sha256="0" * 64, mac_signing_identity="fixture identity",
                    expected_build_number_ledger_sha256=expected_ledger_digest,
                    w3_evidence=None, w3_evidence_sha256=None, w3_build_record=None,
                )
                w3 = {"revision": "1" * 40, "tree": "2" * 40, "producer_sha256": "3" * 64, "evidence_sha256": "4" * 64}
                signed = []
                compiled = []
                archived_phone = []
                exported_phone = []
                preflight_runs = []
                real_preflight = mutation in (None, "preflight tool after verification")
                native_build_swift, native_run, native_output = build_swift, run, output
                native_process = subprocess.run
                native_read_bytes = Path.read_bytes

                def rewrite(path, payload):
                    flags = path.lstat().st_flags
                    self.assertTrue(flags & stat.UF_IMMUTABLE)
                    set_input_flags(path, flags & ~stat.UF_IMMUTABLE)
                    path.write_bytes(payload)
                    set_input_flags(path, flags)

                def read_bytes(path):
                    data = native_read_bytes(path)
                    if (mutation == "Mac allocator output mutated" and path.name == "allocated"
                            and path.parent.name.startswith("w4-mac-signing-payload-")):
                        rewrite(path, b"changed allocator output")
                    return data

                def compile_swift(extracted, scratch, name, settings=None, *, mode=None, inputs=None):
                    self.assertEqual(sha256(extracted.parent / "source.tar"), archive_sha256)
                    if settings is not None:
                        self.assertEqual(settings["source"], source)
                        self.assertEqual(settings["review"], review)
                    compiled.append(name)
                    if name == "preflight" and real_preflight:
                        self.assertEqual(mode, "W4_PREFLIGHT")
                        return native_build_swift(extracted, scratch, name, settings, mode=mode, inputs=inputs)
                    if name == "w4-review-helper":
                        helper_source = extracted / "scripts/w4_review_helper.swift"
                        if mutation == "helper source":
                            rewrite(helper_source, b"changed")
                        elif mutation == "helper source deletion":
                            set_input_flags(helper_source, 0)
                            set_input_flags(helper_source.parent, 0)
                            helper_source.unlink()
                    executable = scratch / name
                    executable.write_bytes(fixture_mac_executable(b"fixture Swift output"))
                    executable.chmod(0o755)
                    return executable

                def package_fixture(app, helper, _tools):
                    destination = app / "Contents/Helpers/w4-review-helper"
                    destination.parent.mkdir()
                    shutil.copy(helper, destination)

                def archive_mac(app, path, expected_team):
                    path.write_bytes(b"fixture Mac ZIP")
                    staged_app = path.parent / "mac-payload" / APP
                    shutil.copytree(app, staged_app)
                    if mutation == "archived Mac resource":
                        (staged_app / "Contents/Resources/tmux.conf").write_bytes(b"changed archived resource")
                    identity = {"identifier": BUNDLE, "team": expected_team, "cdhash": "2" * 40,
                                "executable_sha256": "3" * 64}
                    return staged_app, {"bundle_id": BUNDLE, "bundle_version": "0.1.0", "outer_app": identity,
                                        "artifact_sha256": sha256(path)}

                def run_tool(*argv, cwd=None, env=None):
                    if argv[:2] == ("/usr/bin/xcrun", "swiftc"):
                        native_run(*argv, "-D", "W4_PREFLIGHT_TEST", cwd=cwd, env=env)
                    elif argv[0] == "/usr/bin/codesign_allocate":
                        if mutation == "Mac allocator input replaced":
                            original = argv[2]
                            replacement = original.with_name("replacement")
                            replacement.write_bytes(original.read_bytes())
                            set_input_flags(original, original.lstat().st_flags & ~stat.UF_IMMUTABLE)
                            replacement.replace(original)
                        fixture_mac_allocate(argv)
                    elif argv[:2] == ("npm", "ci"):
                        tool = cwd / NPM_INPUTS[0] / "@tauri-apps/cli/tauri.js"
                        tool.parent.mkdir(parents=True)
                        tool.write_bytes(b"fixture locked CLI")
                        bins = cwd / NPM_INPUTS[0] / ".bin"
                        bins.mkdir()
                        (bins / "tauri").symlink_to("../@tauri-apps/cli/tauri.js")
                    elif argv[0] == "cargo":
                        self.assertIn("--locked", argv)
                        target = Path(env["CARGO_TARGET_DIR"])
                        phone = "aarch64-apple-ios" in argv
                        binary = target / ("aarch64-apple-ios/release/libremote_sessions_client.a" if phone
                                           else "aarch64-apple-darwin/release/host-agent")
                        binary.parent.mkdir(parents=True)
                        binary.write_bytes(b"fixture Cargo output" if phone else fixture_mac_executable(b"fixture host"))
                        binary.chmod(0o700)
                        if not phone:
                            os.link(binary, binary.with_name("linked-host-agent"))
                        elif mutation == "hard-linked iOS Cargo output":
                            deps = binary.parent / "deps"
                            deps.mkdir()
                            os.link(binary, deps / "libremote_sessions_client-fixture.a")
                    elif argv[0] == "node" and argv[2:4] == ("ios", "init"):
                        extracted = cwd.parents[2]
                        self.assertEqual(argv[1], extracted / "node_modules/@tauri-apps/cli/tauri.js")
                        self.assertEqual(env["CARGO_TARGET_DIR"], str(extracted.parent / "outputs/ios-target"))
                        self.assertEqual(load(cwd / "tauri.conf.json")["bundle"]["iOS"],
                                         {"bundleVersion": version, "developmentTeam": team})
                        project = cwd / "gen/apple"
                        xcodeproj = project / "phone.xcodeproj"
                        schemes = xcodeproj / "xcshareddata/xcschemes"
                        schemes.mkdir(parents=True)
                        (schemes / "phone_iOS.xcscheme").write_bytes(b"fixture scheme")
                        (xcodeproj / "project.pbxproj").write_text(
                            '\tname = "Build Rust Code";\n\toutputPaths = (libapp.a);\n'
                            '\tshellScript = "node tauri.js ios xcode-script";\n};\n', encoding="utf-8")
                        (project / "phone_iOS").mkdir()
                        (project / "phone_iOS/Info.plist").write_bytes(plistlib.dumps({"CFBundleVersion": "old"}))
                        if mutation == "iOS config during init":
                            rewrite(extracted / TAURI_CONFIG_SOURCE, b'{"bundle": {}}')
                        if mutation == "iOS source during init":
                            rewrite(extracted / "scripts/w4_review_helper.swift", b"changed")
                    elif argv[0] == "node" and argv[2] == "build":
                        if argv[1].name == "vite.js":
                            (cwd / "dist/index.html").write_bytes(b"fixture frontend")
                            return
                        self.assertEqual(argv[1], cwd.parents[1] / "node_modules/@tauri-apps/cli/tauri.js")
                        overlay = Path(argv[argv.index("--config") + 1])
                        self.assertIsNone(load(overlay)["build"]["beforeBuildCommand"])
                        self.assertTrue(overlay.lstat().st_flags & stat.UF_IMMUTABLE)
                        app = Path(env["CARGO_TARGET_DIR"]) / "release/bundle/macos" / APP
                        fixture_mac_bundle(app)
                        resources = app / "Contents/Resources"
                        resources.mkdir()
                        shutil.copy2(overlay.parent / "resources/host-agent", resources / "host-agent")
                        shutil.copyfile(overlay.parent / "resources/tmux.conf", resources / "tmux.conf")
                        if mutation == "Mac source during bundling":
                            rewrite(cwd / "vite.config.ts", b"changed")
                        if mutation == "Mac dependency during bundling":
                            rewrite(argv[1], b"changed")
                    elif argv[3:5] == ("/usr/bin/xcodebuild", "archive"):
                        signed.append("iOS")
                        archived_phone.append(True)
                        extracted = cwd.parents[4]
                        self.assertEqual(argv[:2], ("/usr/bin/sandbox-exec", "-p"))
                        self.assertIn(f'(deny file-write* (subpath "{extracted}"))', argv[2])
                        info = cwd / "phone_iOS/Info.plist"
                        project_file = cwd / "phone.xcodeproj/project.pbxproj"
                        phase_command = '/bin/test -s "$SRCROOT/Externals/arm64/release/libapp.a"'
                        self.assertIn(f"shellScript = {json.dumps(phase_command)};",
                                      project_file.read_text(encoding="utf-8"))
                        self.assertEqual(plistlib.loads(info.read_bytes())["CFBundleVersion"], version)
                        staged_library = cwd / "Externals/arm64/release/libapp.a"
                        cargo_library = (Path(env["CARGO_TARGET_DIR"])
                                         / "aarch64-apple-ios/release/libremote_sessions_client.a")
                        cargo_metadata = cargo_library.lstat()
                        staged_metadata = staged_library.lstat()
                        self.assertEqual(cargo_metadata.st_nlink, 2 if mutation == "hard-linked iOS Cargo output" else 1)
                        self.assertEqual(cargo_metadata.st_size, len(b"fixture Cargo output"))
                        staging_output.assert_any_call(f"W4_IPHONE_CARGO_ARCHIVE_LINK_COUNT={cargo_metadata.st_nlink}",
                                                       flush=True)
                        staging_output.assert_any_call(f"W4_IPHONE_CARGO_ARCHIVE_SIZE_BYTES={cargo_metadata.st_size}",
                                                       flush=True)
                        self.assertFalse(cargo_metadata.st_flags & stat.UF_IMMUTABLE)
                        self.assertTrue(single_regular_file(staged_metadata))
                        self.assertEqual(stat.S_IMODE(staged_metadata.st_mode), 0o600)
                        self.assertTrue(staged_metadata.st_flags & stat.UF_IMMUTABLE)
                        self.assertFalse(staged_library.samefile(cargo_library))
                        self.assertEqual(staged_library.read_bytes(), cargo_library.read_bytes())
                        with self.assertRaises(PermissionError):
                            project_file.write_bytes(b"changed")
                        xcarchive = argv[argv.index("-archivePath") + 1]
                        self.assertEqual(xcarchive.parent, extracted.parent / "outputs")
                        xcarchive.mkdir()
                        (xcarchive / "Info.plist").write_bytes(b"fixture archive")
                        if mutation == "iOS source during archive":
                            rewrite(extracted / "scripts/w4_review_helper.swift", b"changed")
                        if mutation == "iOS signing input during archive":
                            rewrite(info, b"changed")
                        if mutation == "iOS signing input restored during archive":
                            original = info.read_bytes()
                            rewrite(info, b"changed")
                            rewrite(info, original)
                    elif argv[:2] == ("/usr/bin/sandbox-exec", "-p"):
                        exported_phone.append(True)
                        self.assertEqual(argv[3:5], ("/usr/bin/xcodebuild", "-exportArchive"))
                        xcarchive = argv[argv.index("-archivePath") + 1]
                        self.assertIn(f'(subpath "{xcarchive}")', argv[2])
                        options = argv[argv.index("-exportOptionsPlist") + 1]
                        self.assertEqual(plistlib.loads(options.read_bytes())["method"], "debugging")
                        if mutation == "iOS export options during signing":
                            rewrite(options, b"changed")
                        if mutation == "iOS archive during export":
                            (xcarchive / "Info.plist").write_bytes(b"changed")
                        exported = argv[argv.index("-exportPath") + 1]
                        exported.mkdir()
                        (exported / "Phone.ipa").write_bytes(b"fixture IPA")
                    elif argv[0] == "/usr/bin/ditto":
                        (argv[-1] / "Payload/Phone.app").mkdir(parents=True)

                def tool_output(tool, *argv, **kwargs):
                    if tool == "rustup":
                        return b"aarch64-apple-ios\n"
                    if tool == "node":
                        return b"v24.0.0\n"
                    if tool == "/usr/bin/xcrun":
                        return b"/fixture/iPhoneOS.sdk\n"
                    if tool == "/usr/bin/xcodebuild":
                        return b"Xcode 26.0\n"
                    if tool == "/usr/libexec/PlistBuddy":
                        return PURPOSE.encode()
                    self.assertEqual(tool.name, "preflight")
                    if real_preflight:
                        result = native_output(tool, *argv, **kwargs)
                        preflight_runs.append(decode(result))
                        return result
                    return json.dumps(review).encode()

                def authorize(_authority, settings):
                    self.assertEqual(settings["source"], source)
                    for extracted in staging.glob("w4-release-*/source"):
                        if mutation == "preflight tool after verification" and preflight_runs:
                            rewrite(extracted.parent / "W4Verifier/bin/node", b"replaced verifier tool")
                        project_file = extracted / IOS_PROJECT / "phone.xcodeproj/project.pbxproj"
                        if project_file.is_file():
                            if mutation == "iOS project after init":
                                rewrite(project_file, b"changed after generation")
                            if mutation == "iOS tool after init":
                                rewrite(extracted / NPM_INPUTS[0] / "@tauri-apps/cli/tauri.js", b"changed after generation")
                        pending = extracted.parent / "outputs/candidate"
                        if (pending / "release-record.json").is_file():
                            if mutation == "publication":
                                rewrite(extracted / "scripts/w4_review_helper.swift", b"changed")
                            if mutation == "retained IPA":
                                (pending / "phone.ipa").write_bytes(b"changed signed artifact")
                    return authorization

                def release_process(argv, **kwargs):
                    if argv[:2] == ("/usr/bin/xcrun", "swiftc") or (
                        isinstance(argv[0], Path) and argv[0].name == "preflight"
                    ):
                        return native_process(argv, **kwargs)
                    self.assertEqual(argv[0], "/usr/bin/codesign")
                    if real_preflight:
                        self.assertEqual(preflight_runs, [review])
                    path = argv[-1]
                    target = APP if path.name == APP else signatures[path.name]["identifier"]
                    signed.append(target)
                    changed = {HELPER: "helper code during signing", AGENT: "agent code during signing",
                               APP: "app code during signing"}[target]
                    fixture_mac_sign(path, change_payload=mutation == changed)
                    if target == APP and mutation == "app resource during signing":
                        (path / "Contents/Resources/tmux.conf").write_bytes(b"changed resource")
                    if target == APP and mutation == "extra signature resource":
                        (path / "Contents/_CodeSignature/unexpected").write_bytes(b"extra resource")

                @contextmanager
                def signer(_path):
                    yield "fixture public key", lambda payload: {"payload": base64.b64encode(payload).decode(),
                                                                  "signature": base64.b64encode(bytes(64)).decode()}

                with (patch.object(sys, "platform", "darwin"),
                      patch.object(os, "uname", return_value=argparse.Namespace(machine="arm64")),
                      patch.object(Path, "read_bytes", read_bytes),
                      patch.object(subprocess, "run", side_effect=release_process),
                      patch.multiple(sys.modules[__name__], home_directory=lambda: root,
                                     retained_release_authority=lambda: kit / "w4-release-authority",
                                     retained_entry=lambda *_args, **_kwargs: None,
                                     retained_release_tools=lambda *_: tool_digests,
                                     live_source=lambda *_: (source, root / "graph", archive, "5" * 40),
                                     validated_w3=lambda *_: w3, git=lambda *_: w3["tree"].encode(),
                                     authorize_live_review=authorize, build_swift=compile_swift, output=tool_output,
                                     run=run_tool, validate_bundle=lambda *_: None, package_reviewed_assets=package_fixture,
                                     archive_mac_app=archive_mac,
                                     candidate_signer=signer, verify_code=lambda *_, **__: None,
                                     sign_info=lambda path: signatures[path.name],
                                     bundle_identity=lambda *_args, **_kwargs: {
                                         "bundle_id": BUNDLE, "bundle_version": version, "executable": "Phone"}),
                      patch("builtins.print") as staging_output):
                    if hold:
                        with self.assertRaisesRegex(Hold, hold):
                            stage_release(args)
                    else:
                        stage_release(args)
                entry = b"2\n" if previous_entries else b"1\n"
                self.assertEqual(ledger.read_bytes(), previous_entries + entry)
                staging_output.assert_any_call(f"W4_RESERVED_IPHONE_BUILD_NUMBER={version}", flush=True)
                staging_output.assert_any_call(f"W4_IPHONE_BUILD_NUMBER_LEDGER_SHA256={sha256(ledger)}", flush=True)
                if mutation == "preflight tool after verification":
                    self.assertEqual(compiled, ["preflight"])
                    self.assertEqual(preflight_runs, [review])
                else:
                    self.assertEqual(compiled, ["preflight", "candidate-signer", "w4-review-helper"])
                if mutation is None:
                    self.assertEqual(preflight_runs, [review, review])
                self.assertEqual(signed, expected_signatures)
                self.assertEqual(bool(archived_phone), "iOS" in expected_signatures)
                self.assertEqual(bool(exported_phone), "iOS" in expected_signatures and "during archive" not in (mutation or ""))
                candidate = staging / f"candidate-{version}"
                if hold:
                    self.assertFalse(candidate.exists())
                else:
                    record = load(candidate / "release-record.json")
                    self.assertEqual(record["iphone_build_number_reservation"],
                                     {"bundle_version": version, "ledger_sha256": sha256(ledger)})
                    manifest = load(candidate / "candidate.json")
                    self.assertEqual(manifest["phone"]["bundle_version"], version)
                    self.assertEqual(manifest["installed_review_context"], {
                        "worktree": str(worktree), "graph": str(root / "graph"), "reviewer_id": args.reviewer_id,
                        "tools": tool_digests,
                        "expected_verifier_install_sha256": args.expected_verifier_install_sha256,
                    })
                    self.assertEqual((candidate / "phone.ipa").read_bytes(), b"fixture IPA")
                    self.assertEqual(record["live_review_authorization"], authorization)
                    self.assertEqual(record["source_custody"]["archive_sha256"], archive_sha256)
                    self.assertEqual((candidate / "source.tar").read_bytes(), archive)
                    config = {"bundle": {"iOS": {"bundleVersion": version, "developmentTeam": team}}}
                    self.assertEqual(record["source_custody"]["ios_config_sha256"],
                                     hashlib.sha256(json.dumps(config, sort_keys=True).encode()).hexdigest())
                    self.assertEqual(set(record["source_custody"]["npm_dependencies_sha256"]),
                                     {path.as_posix() for path in NPM_INPUTS})
                    for field_name in ("frontend_sha256", "mac_bundle_inputs_sha256", "ios_generated_project_sha256",
                                       "ios_signing_project_sha256", "ios_export_options_sha256", "ios_archive_sha256"):
                        hexadecimal(record["source_custody"][field_name], 32, field_name)

    def test_build_number_retry_requires_retained_ledger(self):
        with tempfile.TemporaryDirectory(prefix="w4-allocator-retry-") as directory:
            ledger = Path(directory) / BUILD_NUMBER_LEDGER.name
            expected = hashlib.sha256(b"1\n2\n").hexdigest()
            with self.assertRaisesRegex(Hold, "Cannot open the retained build number ledger"):
                reserve_build_number(ledger, expected)
            self.assertFalse(ledger.exists())
            ledger.touch(mode=0o600)
            for contents in (b"", b"1\n"):
                with self.subTest(contents=contents):
                    ledger.write_bytes(contents)
                    with self.assertRaisesRegex(Hold, "Retained build number ledger SHA-256 mismatch"):
                        reserve_build_number(ledger, expected)
                    self.assertEqual(ledger.read_bytes(), contents)
            ledger.write_bytes(b"1\n2")
            with self.assertRaisesRegex(Hold, "Damaged build number ledger"):
                reserve_build_number(ledger, sha256(ledger))
            self.assertEqual(ledger.read_bytes(), b"1\n2")
            ledger.write_bytes(b"1\n2\n")
            version, digest = reserve_build_number(ledger, expected)
            self.assertEqual(version, "1000.0.3")
            self.assertEqual(digest, sha256(ledger))
            with self.assertRaisesRegex(Hold, "Retained build number ledger SHA-256 mismatch"):
                reserve_build_number(ledger, expected)
            self.assertEqual(ledger.read_bytes(), b"1\n2\n3\n")

            replacement = Path(directory) / "replacement" / BUILD_NUMBER_LEDGER
            replacement.parent.mkdir(parents=True, mode=0o700)
            with self.assertRaisesRegex(Hold, "Cannot open the retained build number ledger"):
                reserve_build_number(replacement, digest)
            shutil.copyfile(ledger, replacement)
            replacement.chmod(0o600)
            archived = ledger.rename(ledger.with_suffix(".retired"))
            with self.assertRaisesRegex(Hold, "Invalid Retained build number ledger SHA-256"):
                reserve_build_number(replacement, None)
            with self.assertRaisesRegex(Hold, "Retained build number ledger SHA-256 mismatch"):
                reserve_build_number(replacement, expected)
            self.assertEqual(replacement.read_bytes(), archived.read_bytes())
            version, next_digest = reserve_build_number(replacement, digest)
            self.assertEqual(version, "1000.0.4")
            self.assertEqual(replacement.read_bytes(), b"1\n2\n3\n4\n")
            self.assertEqual(next_digest, sha256(replacement))
            self.assertFalse(ledger.exists())
            self.assertEqual(sha256(archived), digest)

    def test_release_staging(self):
        self_test()

    def test_retained_evidence(self):
        self_test_evidence()

    def test_phone_capture_holds_without_live_debugger_output(self):
        with tempfile.TemporaryDirectory(prefix="w4-phone-live-export-") as scratch:
            root = Path(scratch).resolve()
            candidate = root / "phone.ipa"
            mac = root / "mac.zip"
            mac.write_bytes(b"fixture Mac candidate")
            manifest, _, mac_samples = evidence_fixture(mac, phone_candidate=candidate)
            directory = root / "captures"
            stage = "claude"
            preceding = MAC_CAPTURE_ORDER.index(PHONE_MAC_WINDOWS[stage][0]) + 1
            retain_fixture_mac_captures(directory, mac_samples, MAC_CAPTURE_ORDER[:preceding])
            phone = manifest["phone"]
            signature = {key: phone[key] for key in ("identifier", "team", "cdhash")}
            with (patch(f"{__name__}.verify_phone_executable", return_value=signature) as verify,
                  self.assertRaisesRegex(Hold, "Missing or invalid live LLDB export and detach")):
                collect_fixture_phone(directory, stage, manifest, None, lldb=True, candidate=candidate,
                                      live_export=False)
            binary = phone_capture_path(directory, stage, "lldb.arm64")
            receipt = load(phone_capture_path(directory, stage, "lldb.json"))
            self.assertEqual(receipt["sha256"], sha256(binary))
            self.assertTrue(receipt["detached"])
            verify.assert_not_called()
            self.assertFalse((directory / f"phone-{stage}.json").exists())
            self.assertFalse(phone_capture_path(directory, stage, "processes.json").exists())

    def test_retained_phone_observation_identity(self):
        with tempfile.TemporaryDirectory(prefix="w4-phone-identity-") as scratch:
            root = Path(scratch).resolve()
            mac = root / "mac.zip"
            mac.write_bytes(b"fixture Mac candidate")
            candidate = root / "phone.ipa"
            manifest, report, mac_samples = evidence_fixture(mac, phone_candidate=candidate)
            phone = manifest["phone"]
            directory = root / "captures"
            exported = b"fixture signed iPhone executable"
            signature = {"identifier": BUNDLE, "team": phone["team"], "cdhash": phone["cdhash"]}

            def expand_ipa(*argv):
                self.assertEqual(argv[:-1], ("/usr/bin/ditto", "-x", "-k", candidate))
                app = argv[-1] / "Payload" / "RemoteSessions.app"
                app.mkdir(parents=True)
                (app / "Info.plist").write_bytes(plistlib.dumps({"CFBundleIdentifier": BUNDLE,
                                                                "CFBundleVersion": phone["bundle_version"],
                                                                "CFBundleExecutable": "RemoteSessions"}))
                (app / "RemoteSessions").write_bytes(b"original staged executable")

            def verify_export(app, *, deep, requirement):
                self.assertTrue(deep)
                self.assertEqual(requirement, apple_requirement(BUNDLE, phone["team"], phone["cdhash"]))
                self.assertEqual((app / "RemoteSessions").read_bytes(), exported)

            with (patch(f"{__name__}.run", side_effect=expand_ipa),
                  patch(f"{__name__}.verify_code", side_effect=verify_export) as verification,
                  patch(f"{__name__}.sign_info", return_value=signature) as display):
                devices, digests, final_mac_digest = retain_fixture_attachment_trial(
                    directory, manifest, report, mac_samples, lldb_stages=("after_relaunch", "codex"),
                    candidate=candidate)
                macs = validate_mac_samples(mac_samples, manifest["mac"], report, directory,
                                            final_capture_digest=final_mac_digest)

                def validate():
                    return validate_phone_samples(devices, phone, report, directory, macs, digests["codex"], candidate)

                self.assertEqual(validate()["after_relaunch"][0], devices[1])
                self.assertEqual(verification.call_count, 4)
                self.assertEqual(devices[1]["device_executable_sha256"], devices[2]["device_executable_sha256"])
                self.assertNotEqual(devices[1]["lldb_receipt_sha256"], devices[2]["lldb_receipt_sha256"])
                old_receipt = deepcopy(devices[1])
                old_receipt["provenance"]["collector"] = PHONE_COLLECTOR
                old_bytes = json.dumps(old_receipt).encode()
                with (replace_fixture_evidence(directory / "phone-after_relaunch.json", old_bytes),
                      self.assertRaisesRegex(Hold, "collector mismatch")):
                    load_phone_receipt(directory, "after_relaunch", hashlib.sha256(old_bytes).hexdigest())

                for stage, suffix in (("claude", "apps.json"), ("claude", "launch.json"),
                                      ("after_relaunch", "processes.json"), ("after_relaunch", "lldb.json"),
                                      ("codex", "lldb.arm64")):
                    evidence = phone_capture_path(directory, stage, suffix)
                    for replacement in (None, evidence.with_name(evidence.name + ".original"),
                                        evidence.read_bytes() + b"\n"):
                        with (self.subTest(stage=stage, suffix=suffix, replacement=type(replacement).__name__),
                              replace_fixture_evidence(evidence, replacement), self.assertRaises(Hold)):
                            validate()

                receipt = phone_capture_path(directory, "after_relaunch", "lldb.json")
                for key, wrong in (("schema", None), ("stage", "claude"),
                                   ("capture_id", devices[2]["launch_identity"]),
                                   ("pid", 99), ("device_identifier", "0" * 36),
                                   ("executable_path", "/another/path"), ("launch_sha256", "0" * 64),
                                   ("size", 1), ("sha256", "0" * 64), ("detached", False)):
                    edited = load(receipt)
                    if key == "schema":
                        del edited[key]
                    else:
                        edited[key] = wrong
                    replacement = json.dumps(edited).encode()
                    changed = {**devices[1], "lldb_receipt_sha256": hashlib.sha256(replacement).hexdigest()}
                    with (self.subTest(lldb_receipt=key), replace_fixture_evidence(receipt, replacement),
                          self.assertRaises(Hold)):
                        derive_phone_observation(
                            directory, "after_relaunch", phone, candidate, changed["xcode"], changed["provenance"],
                            lambda suffix: read_phone_capture(directory, "after_relaunch", suffix, changed),
                            retained=changed)

                verification.side_effect = subprocess.CalledProcessError(1, "codesign")
                with self.assertRaisesRegex(Hold, "signature could not be verified"):
                    validate()
                verification.side_effect = verify_export
                for key, value in (("identifier", "dev.other.app"), ("team", "OTHER00001"), ("cdhash", "0" * 40)):
                    display.return_value = {**signature, key: value}
                    with self.subTest(signature=key), self.assertRaises(Hold):
                        validate()
                display.return_value = signature
                with (replace_fixture_evidence(candidate, b"different iPhone candidate"),
                      self.assertRaisesRegex(Hold, "staged iPhone artifact SHA-256 mismatch")):
                    validate()
                self.assertEqual(validate()["after_relaunch"][0], devices[1])

    def test_retained_phone_observation_relaunch(self):
        with tempfile.TemporaryDirectory(prefix="w4-phone-relaunch-") as scratch:
            root = Path(scratch).resolve()
            mac = root / "mac.zip"
            mac.write_bytes(b"fixture Mac candidate")
            candidate = root / "phone.ipa"
            manifest, report, mac_samples = evidence_fixture(mac, phone_candidate=candidate)
            directory = root / "captures"
            denial = directory / KEYCHAIN_OBSERVATION_FILE
            phone = manifest["phone"]
            signature = {key: phone[key] for key in ("identifier", "team", "cdhash")}
            with patch(f"{__name__}.verify_phone_executable", return_value=signature) as verify:
                devices, digests, final_mac_digest = retain_fixture_attachment_trial(
                    directory, manifest, report, mac_samples, lldb_stages=("after_relaunch", "codex"),
                    candidate=candidate)
                lifecycle = retain_fixture_source_lifecycle(root, manifest, report)

                def validate(observations=devices, expected=digests["codex"]):
                    validate_evidence(report, manifest, observations, mac_samples, denial, directory, directory,
                                      candidate, phone_receipt_digest=expected,
                                      final_mac_capture_digest=final_mac_digest, **lifecycle)

                validate()
                self.assertEqual(verify.call_count, 4)
                self.assertEqual(devices[1]["launch_pid"], devices[2]["launch_pid"])
                self.assertEqual(devices[0]["signature_method"], "devicectl device info apps arm64")
                self.assertEqual(devices[1]["signature_method"], "LLDB SBProcess.ReadMemory + codesign arm64")
                self.assertEqual(devices[1]["device_executable_sha256"], devices[2]["device_executable_sha256"])
                self.assertNotEqual(devices[1]["lldb_receipt_sha256"], devices[2]["lldb_receipt_sha256"])
                phone_files = [*directory.glob("phone-*"), *directory.glob("mac-*-phone-processes.json")]
                for timestamp, evidence in enumerate(phone_files, start=1):
                    os.utime(evidence, ns=(timestamp * 1000,) * 2)
                validate()

                for expected in (None, digests["claude"], "0" * 64):
                    with self.subTest(expected=expected), self.assertRaises(Hold):
                        validate(expected=expected)

                macs = validate_mac_samples(mac_samples, manifest["mac"], report, directory,
                                            final_capture_digest=final_mac_digest)

                @contextmanager
                def rewrap(observations, first):
                    with ExitStack() as stack:
                        digest = digests[PHONE_STAGES[first - 1]] if first else None
                        for changed in observations[first:]:
                            changed["provenance"]["previous_receipt_sha256"] = digest
                            payload = json.dumps(changed).encode()
                            receipt = directory / f"phone-{changed['stage']}.json"
                            stack.enter_context(replace_fixture_evidence(receipt, payload,
                                                                        mtime_ns=time.time_ns()))
                            digest = hashlib.sha256(payload).hexdigest()
                        yield digest

                for index, stage in enumerate(PHONE_STAGES):
                    for suffix, (_, key) in PHONE_OBSERVATIONS.items():
                        path = phone_capture_path(directory, stage, suffix)
                        with (self.subTest(stage=stage, missing=suffix),
                              replace_fixture_evidence(path, None), self.assertRaises(Hold)):
                            validate()
                        with (self.subTest(stage=stage, changed_bytes=suffix),
                              replace_fixture_evidence(path, path.read_bytes() + b"\n"),
                              self.assertRaisesRegex(Hold, "SHA-256 mismatch")):
                            validate()

                        other = PHONE_STAGES[(index + 2) % len(PHONE_STAGES)]
                        replay = load(phone_capture_path(directory, other, suffix))
                        replay["info"]["arguments"] = load(path)["info"]["arguments"]
                        payload = json.dumps(replay).encode() + b"\n"
                        changed = deepcopy(devices)
                        changed[index][key] = hashlib.sha256(payload).hexdigest()
                        with (self.subTest(stage=stage, replayed=suffix, from_stage=other),
                              replace_fixture_evidence(path, payload, mtime_ns=time.time_ns()),
                              rewrap(changed, index),
                              self.assertRaisesRegex(Hold, "Independently retained codex iPhone collector receipt")):
                            validate(changed)

                for field_name, value, reason in (
                        ("mac_capture_sha256", macs["after_restart"][1], "mac_capture_sha256 mismatch"),
                        ("boot_session", "c" * 32, "boot_session mismatch"),
                        ("commands", devices[1]["provenance"]["commands"], "observations are outside their stage"),
                        ("completed_unix_us", macs["codex_enabled"][0]["capture_begin_unix_us"],
                         "collector finish is outside the Mac trial stage"),
                        ("completed_ns", macs["codex_enabled"][0]["capture_begin_ns"],
                         "collector finish is outside the Mac trial stage")):
                    changed = deepcopy(devices)
                    changed[2]["provenance"][field_name] = value
                    with (self.subTest(provenance=field_name), rewrap(changed, 2) as digest,
                          self.assertRaisesRegex(Hold, reason)):
                        validate(changed, digest)

                running = phone_capture_path(directory, "codex", "processes.json")
                earlier = load(phone_capture_path(directory, "after_relaunch", "processes.json"))
                earlier["info"]["arguments"] = load(running)["info"]["arguments"]
                payload = json.dumps(earlier).encode() + b"\n"
                changed = deepcopy(devices)
                changed[2]["processes_sha256"] = hashlib.sha256(payload).hexdigest()
                with (replace_fixture_evidence(running, payload, mtime_ns=time.time_ns()),
                      rewrap(changed, 2) as digest, self.assertRaisesRegex(Hold, "Mac-observed iPhone receipt")):
                    validate(changed, digest)

                for key, value, reason in (
                        ("deviceIdentifier", "0" * 8 + "-0000-0000-0000-" + "0" * 12,
                         "different iPhone"),
                        ("runningProcesses", [{"processIdentifier": devices[2]["launch_pid"],
                                               "executable": "file:///wrong/path"}],
                         "installed app launch changed")):
                    sample = load(running)
                    sample["result"][key] = value
                    payload = json.dumps(sample).encode()
                    changed = deepcopy(devices)
                    changed[2]["processes_sha256"] = hashlib.sha256(payload).hexdigest()
                    with (self.subTest(process_sample=key), replace_fixture_evidence(running, payload),
                          rewrap(changed, 2) as digest, self.assertRaisesRegex(Hold, reason)):
                        validate(changed, digest)

                lldb_receipt = phone_capture_path(directory, "codex", "lldb.json")
                replay = load(phone_capture_path(directory, "after_relaunch", "lldb.json"))
                replay.update(stage="codex", launch_sha256=devices[2]["launch_sha256"])
                payload = json.dumps(replay).encode()
                changed = deepcopy(devices)
                changed[2]["lldb_receipt_sha256"] = hashlib.sha256(payload).hexdigest()
                with (replace_fixture_evidence(lldb_receipt, payload), rewrap(changed, 2) as digest,
                      self.assertRaisesRegex(Hold, "capture_id mismatch")):
                    validate(changed, digest)

                for stage, (_, mac_stage) in PHONE_MAC_WINDOWS.items():
                    mac_capture = macs[mac_stage][0]
                    witness = mac_phone_check_path(directory, mac_capture)
                    crossed = mac_phone_check_path(directory, macs["claude_resumed" if stage == "claude"
                                                                  else "claude_before"][0])
                    for replacement in (None, crossed.read_bytes()):
                        with (self.subTest(mac_phone_check=stage, missing=replacement is None),
                              replace_fixture_evidence(witness, replacement, mtime_ns=time.time_ns()),
                              self.assertRaisesRegex(Hold, "Mac-observed iPhone processes|retained iPhone file")):
                            validate()

                mac_capture = macs["codex_enabled"][0]
                witness = mac_phone_check_path(directory, mac_capture)
                stale = deepcopy(mac_capture)
                stale["phone_check"]["begin_ns"] = macs["codex_before"][0]["capture_end_ns"]
                with self.assertRaisesRegex(Hold, "Mac iPhone process observation is outside its stage"):
                    validate_mac_capture(stale, "codex_enabled", MAC_CAPTURE_ORDER.index("codex_enabled"),
                                         *macs["codex_before"], manifest["mac"])

                with patch(f"{__name__}.run_phone_command") as query:
                    with self.assertRaisesRegex(Hold, "Independently retained codex iPhone collector receipt"):
                        collect_mac_phone_check(directory, mac_capture, macs["codex_before"], phone,
                                                digests["after_relaunch"])
                    query.assert_not_called()
                incorrect = load(witness)["result"]
                incorrect["runningProcesses"][0]["processIdentifier"] += 1
                with patch(f"{__name__}.run_phone_command", return_value=(incorrect, "f" * 64)) as query:
                    with self.assertRaisesRegex(Hold, "installed app launch changed"):
                        collect_mac_phone_check(directory, mac_capture, macs["codex_before"], phone, digests["codex"])
                    query.assert_called_once_with(witness, "processes.json", FIXTURE_PHONE_DEVICE, phone["bundle_id"])

                stage = "after_relaunch"
                _, next_mac_stage = PHONE_MAC_WINDOWS[stage]
                with ExitStack() as stack:
                    for later in MAC_CAPTURE_ORDER[MAC_CAPTURE_ORDER.index(next_mac_stage):]:
                        stack.enter_context(replace_fixture_evidence(mac_capture_path(directory, later), None))
                    for suffix in ("launch.json", "processes.json", "lldb.arm64", "lldb.json"):
                        stack.enter_context(replace_fixture_evidence(phone_capture_path(directory, stage, suffix), None))
                    path = directory / f"phone-{stage}.json"
                    stack.enter_context(replace_fixture_evidence(path, None))
                    stale = phone_capture_path(directory, stage, "apps.json")
                    with self.assertRaisesRegex(Hold, "tool outputs must start at fresh paths"):
                        collect_fixture_phone(directory, stage, manifest, digests["claude"])
                    stack.enter_context(replace_fixture_evidence(stale, None))
                    with self.assertRaisesRegex(Hold, "Independently retained claude iPhone collector receipt"):
                        collect_fixture_phone(directory, stage, manifest, "0" * 64)
                    with self.assertRaisesRegex(Hold, "relaunch was not independently observed"):
                        collect_fixture_phone(directory, stage, manifest, digests["claude"], pid=devices[0]["launch_pid"])
                    self.assertFalse(path.exists())
                validate()

    def candidate_probe(self, root, manifest, public_key, name, **context):
        review = manifest["review"]
        return build_swift(ROOT, root, name, {
            "review": review, "source": {key: review[key] for key in SOURCE_KEYS},
            "team": manifest["mac"]["outer_app"]["team"], "candidate_binding_public_key": public_key,
            "reviewer_id": 1, "worktree": str(root), "graph": str(root), "tools": {},
            "expected_verifier_install_sha256": "0" * 64, **context,
        }, mode="W4_BINDING_TEST")

    def test_authenticated_candidate_binding(self):
        with tempfile.TemporaryDirectory(prefix="w4-binding-") as directory:
            root = Path(directory).resolve()
            archive = root / "mac.zip"
            archive.write_bytes(b"fixture signed Mac artifact")
            manifest, _, _ = evidence_fixture(archive)
            review, mac = manifest["review"], manifest["mac"]
            review["artifact_ref"] = "/sealed/r\u00e9view.json"
            payload = candidate_binding_payload(review, mac)
            signer = build_swift(ROOT, root, "candidate-signer", mode="W4_BINDING_SIGNER")
            binding_path = root / CANDIDATE_BINDING_FILE
            observation = {"installed": mac["outer_app"], "live": review}

            def retain(record):
                binding_path.unlink(missing_ok=True)
                return {"W4_CANDIDATE_BINDING": str(binding_path),
                        "W4_CANDIDATE_BINDING_SHA256": write_private(binding_path, record)}

            def check(probe, env, *, observed=observation, passes=False, reason=None):
                result = subprocess.run([probe], env=env, input=(json.dumps(observed) + "\n").encode(),
                                        capture_output=True, timeout=30)
                self.assertEqual(result.returncode, 0 if passes else 2, result.stderr.decode())
                self.assertEqual(result.stdout, b"PASS\n" if passes else b"")
                if reason:
                    self.assertIn(reason, result.stderr.decode())

            with candidate_signer(signer) as (key, sign):
                exact_binding = sign(payload)
            probe = self.candidate_probe(root, manifest, key, "binding-probe")
            environment = retain(exact_binding)
            check(probe, environment, passes=True)
            drifted_executable = {**observation["installed"], "executable_sha256": "0" * 64}
            check(probe, environment, observed={**observation, "installed": drifted_executable,
                                                "installed_after_review": observation["installed"]},
                  reason="Installed Mac app identity differs from the staged candidate")
            check(probe, environment, observed={**observation, "installed_after_review": drifted_executable},
                  reason="Installed Mac app identity differs from the staged candidate")
            different_path = {**review, "artifact_ref": "/sealed/re\u0301view.json"}
            check(probe, environment, observed={**observation, "live": different_path},
                  reason="Live review does not name this signed candidate")
            binding_path.unlink()
            check(probe, environment, reason="Verifier input unavailable")
            signature = bytearray(base64.b64decode(exact_binding["signature"]))
            signature[0] ^= 1
            tampered = {**exact_binding, "signature": base64.b64encode(signature).decode()}
            check(probe, retain(tampered), reason="Staged candidate signature invalid")
            with candidate_signer(signer) as (_, sign):
                wrong_key = sign(payload)
            check(probe, retain(wrong_key), reason="Staged candidate signature invalid")

            malformed = decode(payload)
            malformed[1].append("unexpected review field")
            with candidate_signer(signer) as (key, sign):
                malformed_binding = sign(json.dumps(malformed).encode())
            malformed_probe = self.candidate_probe(root, manifest, key, "malformed-probe")
            check(malformed_probe, retain(malformed_binding), reason="Invalid staged candidate payload")

            changed_review = {**review, "artifact_sha256": "f" * 64}
            with candidate_signer(signer) as (key, sign):
                changed_tuple = sign(candidate_binding_payload(changed_review, mac))
            changed_tuple_probe = self.candidate_probe(root, manifest, key, "changed-tuple-probe")
            check(changed_tuple_probe, retain(changed_tuple), reason="Staged candidate differs from the signed review")

            environment = retain(exact_binding)
            for field_name, replacement in (("identifier", "dev.other.app"), ("team", "OTHERTEAM1"),
                                            ("cdhash", "0" * 40), ("executable_sha256", "0" * 64)):
                with self.subTest(field=field_name):
                    installed = {**observation["installed"], field_name: replacement}
                    check(probe, environment, observed={**observation, "installed": installed},
                          reason="Installed Mac app identity differs from the staged candidate")

    def test_authenticated_candidate_guard_refresh(self):
        with tempfile.TemporaryDirectory(prefix="w4-binding-refresh-") as directory:
            root = Path(directory).resolve()
            origin_home = root / "origin"
            destination_home = root / "destination"
            destination_checkout = destination_home / "review-checkout"
            destination_graph = destination_home / "review-graph"
            for path in (origin_home, destination_checkout, destination_graph):
                path.mkdir(parents=True)
            origin_pin = origin_home / ".codex/agents/.shipyard-manifest.json"
            destination_pin = destination_home / ".codex/agents/.shipyard-manifest.json"
            for path, data in ((origin_pin, b"origin verifier manifest"), (destination_pin, b"destination verifier manifest")):
                path.parent.mkdir(parents=True)
                path.write_bytes(data)
            destination_pin_bytes = destination_pin.read_bytes()
            archive = root / "mac.zip"
            archive.write_bytes(b"fixture signed Mac artifact")
            manifest, _, _ = evidence_fixture(archive)
            review, mac = manifest["review"], manifest["mac"]
            app = root / APP
            helper = app / "Contents/Helpers/w4-review-helper"
            main_executable = app / "Contents/MacOS/client"
            main_executable.parent.mkdir(parents=True)
            main_executable.write_bytes(b"fixture signed Mac executable")
            (app / "Contents/Info.plist").write_bytes(plistlib.dumps({
                "CFBundleIdentifier": BUNDLE, "CFBundleVersion": mac["bundle_version"],
                "CFBundleExecutable": main_executable.name,
            }))
            mac["outer_app"]["executable_sha256"] = sha256(main_executable)
            signature = {key: mac["outer_app"][key] for key in ("identifier", "team", "cdhash")}
            host = app / "Contents/Resources/host-agent"
            host.parent.mkdir(parents=True)
            host.write_bytes(b"signed host agent")
            mac["host_agent"]["executable_sha256"] = sha256(host)
            signer = build_swift(ROOT, root, "candidate-signer", mode="W4_BINDING_SIGNER")
            with candidate_signer(signer) as (key, sign):
                binding = sign(candidate_binding_payload(review, mac))
            binding_path = root / CANDIDATE_BINDING_FILE
            mac["candidate_binding_sha256"] = write_private(binding_path, binding)
            binding_bytes = binding_path.read_bytes()
            manifest_path = root / "candidate.json"
            digest = write_private(manifest_path, manifest)

            def cli(candidate_manifest, artifact, expected_digest):
                return ["w4_wifi_trial.py", "--start-installed", "--installed-mac", str(app),
                        "--candidate-manifest", str(candidate_manifest), "--mac-candidate", str(artifact),
                        "--expected-candidate-manifest-sha256", expected_digest]

            with (patch.object(sys, "argv", cli(manifest_path, archive, digest)),
                  patch.multiple(sys.modules[__name__], installed_app=lambda path: path,
                                 retained_helper=lambda _: helper, sign_info=lambda _: signature,
                                 home_directory=lambda: destination_home),
                  patch(f"{__name__}.verify_code") as verify,
                  patch.object(os, "execve") as launch):
                self.assertEqual(main(), 0)
                executable, argv, environment = launch.call_args.args
                self.assertEqual((executable, argv), (helper, [str(helper)]))
                self.assertEqual(environment["HOME"], str(destination_home))
                verify.assert_any_call(app, deep=True, requirement=apple_requirement(BUNDLE, signature["team"]))
                verify.assert_any_call(helper, requirement=apple_requirement(
                    HELPER, mac["review_helper"]["team"], mac["review_helper"]["cdhash"]))
                self.assertEqual(environment["W4_CANDIDATE_BINDING"], str(binding_path))
                self.assertEqual(environment["W4_CANDIDATE_BINDING_SHA256"], mac["candidate_binding_sha256"])
                launch.reset_mock()
                binding_path.unlink()
                self.assertEqual(main(), 2)
                binding_path.write_bytes(binding_bytes + b"\n")
                self.assertEqual(main(), 2)
                launch.assert_not_called()

                binding_copy = root / "binding-copy.json"
                binding_copy.write_bytes(binding_bytes)
                binding_path.unlink()
                binding_path.symlink_to(binding_copy)
                self.assertEqual(main(), 2)
                launch.assert_not_called()
                binding_path.unlink()

                other_manifest = root / "other-candidate.json"
                other_archive = root / "other-mac.zip"
                other_archive.write_bytes(b"different staged Mac artifact")
                binding_path.write_bytes(binding_bytes)
                other_mac = {**mac, "artifact_sha256": sha256(other_archive)}
                other_digest = write_private(other_manifest, {**manifest, "mac": other_mac})
                with patch.object(sys, "argv", cli(other_manifest, other_archive, other_digest)):
                    self.assertEqual(main(), 2)
                launch.assert_not_called()

                binding_path.write_bytes(binding_bytes + b" " * (32 * 1024))
                oversized_manifest = root / "oversized-candidate.json"
                oversized_mac = {**mac, "candidate_binding_sha256": sha256(binding_path)}
                oversized_digest = write_private(oversized_manifest, {**manifest, "mac": oversized_mac})
                with patch.object(sys, "argv", cli(oversized_manifest, archive, oversized_digest)):
                    self.assertEqual(main(), 2)
                launch.assert_not_called()

            probe = self.candidate_probe(root, manifest, key, "refresh-probe",
                                         worktree=str(destination_checkout), graph=str(destination_graph),
                                         expected_verifier_install_sha256=sha256(destination_pin))
            startup = {"installed": mac["outer_app"], "live": review, "review_home": str(destination_home)}
            challenge = {"op": "challenge", "nonce": list(range(32)), "review": review}
            refresh = {**startup, "challenge": challenge}
            startup_line = (json.dumps(startup) + "\n").encode()
            raw_identity_env = {key: environment[key] for key in ("HOME", "PATH")}
            raw_identity_env.update(W4_STAGED_MAC_CDHASH=mac["outer_app"]["cdhash"],
                                    W4_STAGED_MAC_EXECUTABLE_SHA256=mac["outer_app"]["executable_sha256"])
            binding_path.unlink()
            changed_payload = decode(base64.b64decode(binding["payload"]))
            changed_payload[-1] = "0" * 64
            changed_payload_bytes = json.dumps(changed_payload, separators=(",", ":")).encode()
            altered_binding = {**binding, "payload": base64.b64encode(changed_payload_bytes).decode("ascii")}
            for kind, env, reason in (
                ("missing", environment, "Verifier input unavailable"),
                ("altered", environment, "Retained candidate binding digest changed"),
                ("raw identity", raw_identity_env, "retained signed candidate binding"),
                ("repinned archive digest", environment, "Staged candidate signature invalid"),
                ("oversized", environment, "Invalid verifier input file"),
            ):
                with self.subTest(startup=kind):
                    if kind == "altered":
                        binding_path.write_bytes(binding_bytes + b"\n")
                    elif kind == "repinned archive digest":
                        binding_path.unlink()
                        env = {**env, "W4_CANDIDATE_BINDING_SHA256": write_private(binding_path, altered_binding)}
                    elif kind == "oversized":
                        binding_path.write_bytes(binding_bytes + b" " * (32 * 1024))
                        env = {**env, "W4_CANDIDATE_BINDING_SHA256": sha256(binding_path)}
                    result = subprocess.run([probe], env=env, input=startup_line, capture_output=True, timeout=30)
                    self.assertEqual(result.returncode, 2, result.stderr.decode())
                    self.assertEqual(result.stdout, b"")
                    self.assertIn(reason, result.stderr.decode())

            binding_path.write_bytes(binding_bytes)
            result = subprocess.run(
                [probe], env=environment, input=(json.dumps({**startup, "review_home": str(origin_home)}) + "\n").encode(),
                capture_output=True, timeout=30)
            self.assertEqual(result.returncode, 2, result.stderr.decode())
            self.assertIn("Verifier installation differs", result.stderr.decode())
            for path, reason in ((destination_pin, "Verifier input unavailable"),
                                 (destination_checkout, "Signed review checkout unavailable"),
                                 (destination_graph, "Signed review graph unavailable")):
                with self.subTest(startup_missing=path.name):
                    moved = path.rename(path.with_suffix(".missing"))
                    result = subprocess.run([probe], env=environment, input=startup_line, capture_output=True, timeout=30)
                    moved.rename(path)
                    self.assertEqual(result.returncode, 2, result.stderr.decode())
                    self.assertEqual(result.stdout, b"")
                    self.assertIn(reason, result.stderr.decode())

            changed_identity = {**mac["outer_app"], "cdhash": "1" * 40}
            stale_review = {**review, "artifact_sha256": "1" * 64}
            for kind, observation, reason in (
                ("valid", refresh, None),
                ("missing", refresh, "Verifier input unavailable"),
                ("altered", refresh, "Retained candidate binding digest changed"),
                ("symlink", refresh, "Verifier input unavailable"),
                ("verifier manifest missing", refresh, "Verifier input unavailable"),
                ("verifier manifest changed", refresh, "Verifier installation differs"),
                ("checkout missing", refresh, "Signed review checkout unavailable"),
                ("identity drift", {**refresh, "installed": changed_identity},
                 "Installed Mac app identity differs from the staged candidate"),
                ("identity restored during review", {**refresh, "installed": changed_identity,
                                                     "installed_after_review": mac["outer_app"]},
                 "Installed Mac app identity differs from the staged candidate"),
                ("identity drift during review", {**refresh, "installed_after_review": changed_identity},
                 "Installed Mac app identity differs from the staged candidate"),
                ("stale review", {**refresh, "live": stale_review}, "Live review does not name this signed candidate"),
                ("wrong challenge", {**refresh, "challenge": {**challenge, "nonce": []}},
                 "Host challenge does not name this signed candidate"),
            ):
                with self.subTest(refresh=kind):
                    binding_path.unlink(missing_ok=True)
                    binding_path.write_bytes(binding_bytes)
                    moved_checkout = destination_checkout.with_suffix(".missing")
                    with subprocess.Popen([probe], env=environment, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                          stderr=subprocess.PIPE) as child:
                        try:
                            child.stdin.write(startup_line)
                            child.stdin.flush()
                            self.assertTrue(select.select([child.stdout], [], [], 30)[0])
                            self.assertEqual(child.stdout.readline(), b"PASS\n")
                            if kind == "missing":
                                binding_path.unlink()
                            elif kind == "altered":
                                binding_path.write_bytes(binding_bytes + b"\n")
                            elif kind == "symlink":
                                binding_path.unlink()
                                binding_path.symlink_to(binding_copy)
                            elif kind == "verifier manifest missing":
                                destination_pin.unlink()
                            elif kind == "verifier manifest changed":
                                destination_pin.write_bytes(origin_pin.read_bytes())
                            elif kind == "checkout missing":
                                destination_checkout.rename(moved_checkout)
                            response, stderr = child.communicate(input=(json.dumps(observation) + "\n").encode(),
                                                                 timeout=30)
                            self.assertEqual(child.returncode, 0 if kind == "valid" else 2, stderr.decode())
                            self.assertEqual(response, b"PASS\n" if kind == "valid" else b"")
                            if reason:
                                self.assertIn(reason, stderr.decode())
                        finally:
                            if child.poll() is None:
                                child.kill()
                            if kind in ("verifier manifest missing", "verifier manifest changed"):
                                destination_pin.write_bytes(destination_pin_bytes)
                            if moved_checkout.exists():
                                moved_checkout.rename(destination_checkout)

    def test_exact_outer_app_identity(self):
        with tempfile.TemporaryDirectory(prefix="w4-outer-app-") as directory:
            root = Path(directory).resolve()
            app = root / APP
            binary = app / "Contents/MacOS/client"
            binary.parent.mkdir(parents=True)
            (app / "Contents/Info.plist").write_bytes(plistlib.dumps({
                "CFBundleIdentifier": BUNDLE, "CFBundleVersion": "0.1.0", "CFBundleExecutable": binary.name,
            }))
            signed_bytes = b"staged signed executable"
            binary.write_bytes(signed_bytes)
            agent = app / "Contents/Resources/host-agent"
            agent.parent.mkdir()
            agent.write_bytes(bytes.fromhex("cffaedfe0c000001") + b"agent fixture")
            helper = app / "Contents/Helpers/w4-review-helper"
            archive = root / "mac.zip"
            archive.write_bytes(b"fixture signed Mac artifact")
            manifest, _, _ = evidence_fixture(archive)
            mac = manifest["mac"]
            signature = {"identifier": BUNDLE, "team": mac["host_agent"]["team"], "cdhash": "1" * 40}
            mac["host_agent"]["executable_sha256"] = sha256(agent)
            live = root / f"Library/Application Support/{BUNDLE}/helpers/host-agent-{sha256(agent)}"
            live.parent.mkdir(parents=True)
            shutil.copyfile(agent, live)
            live.chmod(0o500)
            process = (20, 2000, live, mac["host_agent"]["cdhash"])
            args = argparse.Namespace(installed_mac=app, candidate_manifest=root / "candidate.json")

            def sign(path):
                return signature if path.is_dir() else mac["host_agent"]

            with (patch.multiple(sys.modules[__name__], sign_info=sign, installed_app=lambda path: path,
                                 retained_helper=lambda _: helper, home_directory=lambda: root),
                  patch(f"{__name__}.verify_code") as verify,
                  patch.object(os, "execve") as launch):
                mac.update(signed_mac_app(app, signature["team"]))
                binding_path = root / CANDIDATE_BINDING_FILE
                binding = {
                    "payload": base64.b64encode(candidate_binding_payload(manifest["review"], mac)).decode(),
                }
                mac["candidate_binding_sha256"] = write_private(binding_path, binding)
                with self.assertRaisesRegex(Hold, "Missing signature"):
                    start_installed(args, manifest)
                launch.assert_not_called()
                binding_path.unlink()
                binding["signature"] = base64.b64encode(bytes(64)).decode("ascii")
                mac["candidate_binding_sha256"] = write_private(binding_path, binding)
                start_installed(args, manifest)
                self.assertEqual(launch.call_args.args[2], {
                    "PATH": "/usr/bin:/bin", "HOME": str(root), "W4_CANDIDATE_BINDING": str(binding_path),
                    "W4_CANDIDATE_BINDING_SHA256": mac["candidate_binding_sha256"],
                })
                self.assertEqual(installed_mac_identity(app, mac, process, archive)["outer_app"], mac["outer_app"])
                verify.assert_any_call(app, deep=True, requirement=apple_requirement(BUNDLE, signature["team"]))
                launch.reset_mock()

                for replacement, cdhash, error in (
                    (b"different signed executable", signature["cdhash"], "signed executable SHA-256 mismatch"),
                    (signed_bytes, "2" * 40, "CDHash mismatch"),
                ):
                    with self.subTest(error=error):
                        binary.write_bytes(replacement)
                        signature["cdhash"] = cdhash
                        with self.assertRaisesRegex(Hold, error):
                            start_installed(args, manifest)
                        with self.assertRaisesRegex(Hold, error):
                            installed_mac_identity(app, mac, process, archive)
                launch.assert_not_called()
                signature["cdhash"] = mac["outer_app"]["cdhash"]

                def unpack_archive(*argv):
                    if argv[1] == "-x":
                        shutil.copytree(app, argv[-1] / APP)

                with patch(f"{__name__}.run", side_effect=unpack_archive):
                    staged, staged_identity = archive_mac_app(app, archive, signature["team"])
                    self.assertEqual(staged_identity["outer_app"], mac["outer_app"])
                    self.assertEqual(staged_identity["artifact_sha256"], mac["artifact_sha256"])
                    shutil.rmtree(staged.parent)

                    def wrong_archive(*argv):
                        unpack_archive(*argv)
                        if argv[1] == "-x":
                            (argv[-1] / APP / binary.relative_to(app)).write_bytes(b"wrong staged executable")

                    with patch(f"{__name__}.run", side_effect=wrong_archive):
                        with self.assertRaisesRegex(Hold, "signed executable SHA-256 mismatch"):
                            archive_mac_app(app, archive, signature["team"])

                verify.side_effect = subprocess.CalledProcessError(1, ["codesign"])
                with self.assertRaises(subprocess.CalledProcessError):
                    start_installed(args, manifest)
                with self.assertRaises(subprocess.CalledProcessError):
                    installed_mac_identity(app, mac, process, archive)
                launch.assert_not_called()

    def test_collector_keeps_observed_transition_when_requested_stage_is_wrong(self):
        for stage, expected_error in (
            ("codex_before", "Observed helper_termination at helper_terminated"),
            ("claude_before", "Missing preceding Mac capture for claude iPhone check"),
            ("keychain_denied", "stage mismatch"),
            ("codex_disabled", "Missing installed Codex listener capture before final Disable"),
        ):
            with self.subTest(stage=stage):
                self.check_retained_transition(stage, expected_error)

    def test_collector_keeps_mac_observations_when_phone_receipt_is_missing(self):
        self.check_retained_transition("claude_before",
                                       r"Missing or non-private retained iPhone file: phone-claude\.json",
                                       observed_stage="claude_before")

    def test_collector_keeps_contradictory_socket_observation(self):
        unexpected_sockets = [
            {"descriptor": 11, "generation": "00000000000000bb", "local_endpoint": "192.168.42.8:49152",
             "state": "LISTEN", "peer_port": None},
            {"descriptor": 12, "generation": "00000000000000bc", "local_endpoint": "192.168.42.8:49152",
             "state": "ESTABLISHED", "peer_port": 49153},
        ]
        self.check_retained_transition("helper_terminated", "TCP listening state does not match",
                                       unexpected_sockets=unexpected_sockets)

    def check_retained_transition(self, stage, expected_error, *, observed_stage="helper_terminated",
                                  unexpected_sockets=None):
        with tempfile.TemporaryDirectory(prefix="w4-observed-transition-") as directory:
            root = Path(directory).resolve()
            artifact = root / "mac.zip"
            artifact.write_bytes(b"fixture signed Mac artifact")
            manifest, _, observations = evidence_fixture(artifact)
            captures = root / "captures"
            index = MAC_CAPTURE_ORDER.index(observed_stage)
            retain_fixture_mac_captures(captures, observations, MAC_CAPTURE_ORDER[:index])
            prefix = retained_mac_prefix(captures)
            previous, previous_digest = prefix[-1]
            sample = next(bind for bind in observations["binds"] if bind["stage"] == observed_stage)
            if unexpected_sockets is not None:
                sample["tcp_recheck"]["sockets"] = unexpected_sockets
            args = argparse.Namespace(capture_mac=stage, installed_mac=root / "fake.app", mac_candidate=artifact,
                                      observation_output=mac_capture_path(captures, stage),
                                      expected_phone_receipt_sha256=None)
            identity = {key: sample[key] for key in (*APP_FIELDS, "outer_app", "identifier", "pid", "process_start",
                        "kernel_cdhash", "service_label", "architecture", "executable_locator", "provenance",
                        "executable_sha256", "packaged_executable_sha256", "mac_artifact_sha256",
                        "bundle_signature_verified", "agent_signature_verified")}
            process = (sample["pid"], sample["process_start"], root / "agent", sample["kernel_cdhash"])
            helper = sample["helper_process"]
            statuses = iter(sample[key] for key in ("owner_status", "owner_status_recheck"))
            sockets = (fixture_socket_probe(sample, key) for key in MAC_SAMPLE_ORDER[1:-1])
            ticks = [sample["capture_begin_ns"]]
            if sample["helper_exit"] is not None:
                ticks.append(sample["helper_exit"]["observed_ns"])
            ticks.append(sample["capture_end_ns"])
            wall = (sample["capture_begin_unix_us"] * 1000, sample["capture_end_unix_us"] * 1000)
            with (patch.multiple(
                    sys.modules[__name__], output=lambda *_: str(uuid.UUID(sample["boot_session"])).encode(),
                    installed_app=lambda path: path, launchd_pid=lambda: sample["pid"],
                    process_identity=lambda _: process, installed_mac_identity=lambda *_: identity,
                    collect_helper_process=lambda _: helper, collect_owner_status=lambda _: next(statuses)),
                  patch(f"{__name__}.collect_sockets", side_effect=sockets) as socket_probe,
                  patch.object(os, "kill", side_effect=ProcessLookupError) as probe,
                  patch.object(time, "monotonic_ns", side_effect=ticks),
                  patch.object(time, "time_ns", side_effect=wall)):
                with self.assertRaisesRegex(Hold, expected_error):
                    collect_mac(args, manifest)
            if sample["helper_exit"] is not None:
                probe.assert_called_once_with(previous["helper_process"]["pid"], 0)
            else:
                probe.assert_not_called()
            pid = sample["pid"]
            guard_pids = (pid, helper["pid"]) if helper else (pid,)
            self.assertEqual([call.args for call in socket_probe.call_args_list], [
                (guard_pids, "-U"), ((pid,), "-iTCP"), ((pid,), "-iTCP", "-sTCP:LISTEN"),
                ((pid,), "-iTCP", "-sTCP:LISTEN"), ((pid,), "-iTCP"), (guard_pids, "-U"),
            ])
            self.assertEqual([call.kwargs for call in socket_probe.call_args_list],
                             [{}, {"tcp_state": True}, {}, {}, {"tcp_state": True}, {}])
            capture = retained_mac_capture(captures, stage)
            retained, _ = capture
            self.assertEqual(retained["collector_sequence"], index + 1)
            self.assertRegex(retained["transition_error"], expected_error)
            self.assertNotIn("phone_check", retained)
            for key in (*MAC_SAMPLE_ORDER, "stable_process", "recheck", "helper_process", "helper_recheck",
                        "helper_exit", "listeners"):
                self.assertEqual(retained[key], sample[key], key)
            with self.assertRaisesRegex(Hold, "retained a failed transition observation"):
                validate_mac_capture_chain([*prefix, capture], manifest["mac"])
            if unexpected_sockets is not None:
                self.assertNotIn(FIXTURE_PHONE_ADDRESS.encode(), args.observation_output.read_bytes())
                self.assertNotIn("event_anchor", retained)
            else:
                self.assertEqual(retained["event_anchor"]["event"], MAC_EVENTS[observed_stage])
                self.assertEqual(retained["event_anchor"]["previous_capture_sha256"], previous_digest)

    def test_failed_mac_capture_is_retained(self):
        with tempfile.TemporaryDirectory(prefix="w4-failed-capture-") as directory:
            root = Path(directory).resolve()
            args = argparse.Namespace(capture_mac="before_restart", installed_mac=root / "absent.app",
                                      observation_output=mac_capture_path(root, "before_restart"))
            with patch(f"{__name__}.output", return_value=b"aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa\n"):
                with self.assertRaises(FileNotFoundError):
                    collect_mac(args, {"mac": {}})
            capture = retained_mac_capture(root, "before_restart")
            self.assertEqual(capture[0]["transition_error"], "Installed transition collector unavailable or invalid")
            with self.assertRaisesRegex(Hold, "retained a failed transition observation"):
                validate_mac_capture_chain([capture], {})

    @unittest.skipUnless(sys.platform == "darwin" and os.geteuid() != 0,
                         "custody fixture requires an unprivileged Mac process")
    def test_verifier_custody(self):
        with tempfile.TemporaryDirectory(prefix="w4-custody-fixture-") as directory:
            root = Path(directory)
            executable = root / "custody-fixture"
            run("swiftc", "-parse-as-library", "-D", "W4_CUSTODY_TEST", "-module-cache-path", root / "module-cache",
                ROOT / "scripts/w4_review_helper.swift", "-o", executable, timeout=300)
            run(executable, timeout=30)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--self-test", action="store_true")
    mode.add_argument("--self-test-evidence", action="store_true")
    mode.add_argument("--stage", action="store_true")
    mode.add_argument("--verify-handoff", action="store_true")
    mode.add_argument("--validate-evidence", type=Path, metavar="REPORT")
    mode.add_argument("--capture-mac", choices=MAC_STAGES + BIND_STAGES)
    mode.add_argument("--capture-phone", choices=PHONE_STAGES)
    mode.add_argument("--capture-attachment", choices=ATTACHMENT_STAGES)
    mode.add_argument("--start-installed", action="store_true")
    parser.add_argument("--staging-dir", type=Path)
    parser.add_argument("--release-worktree", type=Path)
    parser.add_argument("--team")
    parser.add_argument("--reviewer-id", type=int)
    parser.add_argument("--mac-signing-identity")
    parser.add_argument("--w3-evidence", type=Path)
    parser.add_argument("--w3-evidence-sha256")
    parser.add_argument("--w3-build-record", type=Path)
    parser.add_argument("--expected-verifier-install-sha256")
    parser.add_argument("--expected-build-number-ledger-sha256",
                        help="independently retained SHA-256 of the current iPhone build number ledger")
    parser.add_argument("--candidate-manifest", type=Path)
    parser.add_argument("--expected-candidate-manifest-sha256")
    parser.add_argument("--mac-candidate", type=Path)
    parser.add_argument("--phone-candidate", type=Path,
                        help="retained signed iPhone IPA required for physical grading and LLDB verification")
    parser.add_argument("--source-lifecycle-report", type=Path,
                        help="original private JSON report produced by the reviewed archive's runtime check")
    parser.add_argument("--expected-source-lifecycle-binding-sha256",
                        help="independently retained digest binding the reviewed archive and its runtime report")
    parser.add_argument("--mac-service-observations", type=Path)
    parser.add_argument("--mac-capture-dir", type=Path,
                        help="private directory containing original mac-<stage>.json collector outputs")
    parser.add_argument("--expected-final-mac-capture-sha256",
                        help="independently retained digest printed for the final Mac capture")
    parser.add_argument("--device-observations", type=Path)
    parser.add_argument("--phone-capture-dir", type=Path,
                        help="original private directory containing the iPhone collector files")
    parser.add_argument("--keychain-denial-observation", type=Path, help="retained redacted native denial record")
    parser.add_argument("--installed-mac", type=Path)
    parser.add_argument("--observation-output", type=Path)
    parser.add_argument("--device", help="CoreDevice UUID of the physical trial iPhone")
    parser.add_argument("--expected-phone-receipt-sha256",
                        help="independently retained collector digest for the stage being linked or graded")
    args = parser.parse_args()
    try:
        if args.self_test:
            self_test()
        elif args.self_test_evidence:
            self_test_evidence()
        elif args.stage:
            require(all((args.staging_dir, args.release_worktree, args.team, args.reviewer_id, args.mac_signing_identity,
                         args.w3_evidence, args.w3_evidence_sha256, args.w3_build_record,
                         args.expected_verifier_install_sha256, args.expected_build_number_ledger_sha256)),
                    "Incomplete release staging inputs")
            stage_release(args)
        elif args.verify_handoff:
            require(all((args.candidate_manifest, args.expected_candidate_manifest_sha256, args.release_worktree)),
                    "Missing received manifest, independently retained digest or destination review checkout")
            verify_handoff(args)
        else:
            require(all((args.candidate_manifest, args.expected_candidate_manifest_sha256, args.mac_candidate)),
                    "Missing retained release manifest, expected digest or signed Mac artifact")
            manifest = retained_manifest(args.candidate_manifest, args.expected_candidate_manifest_sha256,
                                         args.mac_candidate)
            if args.validate_evidence:
                require(args.device_observations and args.phone_capture_dir and args.mac_service_observations,
                        "Missing independent device captures or Mac service observations")
                validate_evidence(load(args.validate_evidence), manifest, load(args.device_observations),
                                  load(args.mac_service_observations), args.keychain_denial_observation,
                                  args.mac_capture_dir or args.mac_service_observations.parent,
                                  args.phone_capture_dir, args.phone_candidate,
                                  phone_receipt_digest=args.expected_phone_receipt_sha256,
                                  final_mac_capture_digest=args.expected_final_mac_capture_sha256,
                                  source_lifecycle_report=args.source_lifecycle_report,
                                  source_lifecycle_binding_digest=args.expected_source_lifecycle_binding_sha256)
                print("W4 Wi-Fi trial evidence: PASS")
            elif args.capture_mac:
                require(args.installed_mac and args.observation_output, "Missing installed Mac or capture path")
                digest = collect_mac(args, manifest)
                if args.capture_mac == MAC_CAPTURE_ORDER[-1]:
                    print(f"Retain this final Mac capture SHA-256 separately: {digest}")
                elif digest is not None:
                    print(f"Retain this native Keychain observation SHA-256: {digest}")
            elif args.capture_phone:
                require(args.device and args.observation_output, "Missing CoreDevice UUID or capture path")
                digest = collect_phone(args, manifest)
                print(f"Retain this {args.capture_phone} iPhone collector receipt SHA-256 separately: {digest}")
            elif args.capture_attachment:
                require(args.observation_output, "Missing attachment capture path")
                collect_attachment(args, manifest)
            else:
                require(args.installed_mac, "Missing installed Mac bundle")
                start_installed(args, manifest)
    except Hold as error:
        print(f"W4 Wi-Fi trial HOLD ({error})", file=sys.stderr)
        return 2
    except (OSError, KeyError, TypeError, ValueError, tarfile.TarError, subprocess.SubprocessError):
        print("W4 Wi-Fi trial HOLD (required artifact, tool, or observation unavailable or invalid)", file=sys.stderr)
        return 2
    return 0


if __name__ == "__main__":
    sys.exit(main())
