#!/usr/bin/env python3
"""Capture and grade build-bound evidence from a disposable logged-in Mac."""
import argparse
import copy
import ctypes
import hashlib
import io
import json
import os
from pathlib import Path
import plistlib
import pwd
import re
import shutil
import socket
import sqlite3
import stat
import subprocess
import sys
import tempfile
import time
import uuid
from contextlib import closing, redirect_stdout
from unittest.mock import Mock, patch

sys.dont_write_bytecode = True
sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "scripts"))
from build_installed_mac import (APP, IDENTIFIER, bundle_executable, bundle_identity, command,
                                 macho_uuid, observer_path, private_path, sha256, write_private)
from runtime_lab import W1Record


APP_PATH = Path("/Applications") / APP
LABELS = [IDENTIFIER + ".host-agent", IDENTIFIER + ".tmux"]
PROVIDERS = ("claude_code", "codex")
VERSION_NUMBER = r"\d+\.\d+\.\d+(?:-[\w.-]+)?(?:\+[\w.-]+)?"
PROVIDER_VERSION = {
    "claude_code": re.compile(rf"({VERSION_NUMBER}) \(Claude Code\)"),
    "codex": re.compile(rf"codex-cli ({VERSION_NUMBER})"),
}
MACHO_MAGIC = {bytes.fromhex(magic) for magic in (
    "feedface", "feedfacf", "cefaedfe", "cffaedfe", "cafebabe", "cafebabf", "bebafeca", "bfbafeca",
)}
EVENTS = (
    "w1_launch", "setup", "w1_before_open", "w1_open", "w1_refusal", "w1_resumed",
    "claude_code_create", "codex_create", "view_reopen", "before_quit", "relaunch",
    "fresh_control", "claude_code_open", "codex_open", "repair_unavailable", "repair",
    "rename", "rename_relaunch", "stop", "natural_exit",
)
REPAIR_EVENTS = ("repair_unavailable", "repair")
CATALOG_CUSTODY_EVENTS = ("codex_open", *REPAIR_EVENTS)
REPAIR_WINDOW_SECONDS = 30
REPAIR_POLL_SECONDS = 0.005
EXPECTED_WRITABLE = {"w1_open": False, "relaunch": False, "fresh_control": True}
REGISTRY_METHOD = "lldb-native-read-v1"
AGENT_IDENTIFY = {"installed": {"op": "identify"}}
MAX_SNAPSHOT_BYTES = 8192
LEASE_TTL_US = 15_000_000
W1_EVENTS = {"w1_launch", "setup", "w1_before_open", "w1_open", "w1_refusal", "w1_resumed"}
W1_CATALOG_SCHEMA = 3
GUI_FIELDS = {
    "w1_launch": ("view",),
    "setup": ("ordinary", "setup_completed", "enrolled"),
    "w1_before_open": ("ordinary",),
    "w1_open": ("view", "history_open", "read_only", "non_model", "diagnostics"),
    "w1_refusal": ("history_retained", "unavailable", "attach_refused", "attached_views"),
    "claude_code_create": ("view", "non_model"),
    "codex_create": ("view", "non_model"),
    "view_reopen": ("provider", "previous_view", "view", "closed"),
    "before_quit": ("order", "selected", "views", "ordinary_quit"),
    "relaunch": ("ordinary", "order", "selected", "attached", "view", "read_only"),
    "fresh_control": ("previous_view", "view", "host_granted"),
    "claude_code_open": ("view", "history_open"),
    "codex_open": ("view", "history_open"),
    "repair_unavailable": ("unavailable", "unrelated_tmux"),
    "repair": ("registration_verified", "unrelated_tmux"),
    "rename": ("provider", "title_digest"),
    "rename_relaunch": ("ordinary", "title_digest"),
    "stop": ("confirmed", "history_retained"),
    "natural_exit": ("confirmed", "history_retained"),
}
DIAGNOSTICS = {
    "agent": "ready", "tmux": "3.8", "claude_code": "ready", "codex": "ready",
    "runtime": "running", "control": "read_only",
}


class Hold(ValueError):
    """Required observation is unavailable."""


class Fail(ValueError):
    """Available evidence contradicts the acceptance contract."""


def require(condition, reason):
    if not condition:
        raise Fail(reason)


def field(record, key, *, nullable=False, kind=None):
    if not isinstance(record, dict) or key not in record or (record[key] is None and not nullable):
        raise Hold(f"Missing observation field {key}")
    value = record[key]
    if kind is not None and value is not None and not isinstance(value, kind):
        raise Hold(f"Invalid observation field {key}")
    return value


def positive_int(record, key):
    value = field(record, key)
    if type(value) is not int or value <= 0:
        raise Hold(f"Invalid observation field {key}")
    return value


def text_field(record, key):
    value = field(record, key, kind=str)
    if not value.strip():
        raise Hold(f"Invalid observation field {key}")
    return value


def digest_field(record, key):
    value = field(record, key)
    if not hex_id(value):
        raise Hold(f"Invalid observation field {key}")
    return value


def token(value):
    data = json.dumps(value, sort_keys=True).encode()
    return hashlib.sha256(data).hexdigest()


def hex_id(value, size=64):
    return isinstance(value, str) and re.fullmatch(rf"[0-9a-f]{{{size}}}", value)


def identifier(value):
    try:
        return isinstance(value, str) and str(uuid.UUID(value)) == value
    except ValueError:
        return False


def load(path):
    return json.loads(private_path(path, existing=True).read_bytes())


def producer(path, expected):
    path = private_path(path, existing=True)
    data = path.read_bytes()
    require(hex_id(expected) and hashlib.sha256(data).hexdigest() == expected,
            "Producer digest mismatch")
    record = json.loads(data)
    validate_producer(record)
    return record


def validate_producer(record):
    require(field(record, "schema") == 1 and identifier(field(record, "run_id"))
            and type(field(record, "completed_ns")) is int
            and 0 < record["completed_ns"] <= time.time_ns(), "Invalid producer record")
    for value in (field(field(record, "source"), name) for name in ("revision", "tree")):
        require(hex_id(value, 40) or hex_id(value), "Invalid clean source identity")
    bundle = field(record, "bundle")
    require(field(bundle, "bundle_id") == IDENTIFIER, "Unexpected producer bundle ID")
    executable = field(bundle, "executable")
    require(isinstance(executable, str) and executable not in {"", ".", ".."}
            and Path(executable).name == executable, "Invalid producer bundle executable")
    for name in ("app_sha256", "binary_sha256", "resources_sha256", "helper_sha256"):
        require(hex_id(field(bundle, name)), "Invalid producer artifact digest")
    app = build_observer(record, "app")
    require(app["binary_sha256"] == bundle["binary_sha256"],
            "Observer executable differs from the producer bundle")
    if "w1" in record["observers"]:
        build_observer(record, "w1")
    for name in ("macos_version", "macos_build", "rustc", "cargo", "node", "npm", "host_agent"):
        version = field(field(record, "versions"), name)
        require(isinstance(version, str) and bool(version.strip()), "Invalid producer version")


def build_observer(record, leg):
    observed = field(field(record, "observers"), leg)
    require(identifier(field(observed, "macho_uuid"))
            and all(hex_id(field(observed, key)) for key in ("binary_sha256", "symbols_sha256")),
            "Invalid producer observer identity")
    return observed


class ProcBsdInfo(ctypes.Structure):
    """Darwin proc_bsdinfo layout used by the native installed-service probe."""

    _fields_ = [
        ("flags", ctypes.c_uint32), ("status", ctypes.c_uint32),
        ("xstatus", ctypes.c_uint32), ("pid", ctypes.c_uint32), ("ppid", ctypes.c_uint32),
        ("uid", ctypes.c_uint32), ("other_ids", ctypes.c_uint32 * 6),
        ("comm", ctypes.c_char * 16), ("name", ctypes.c_char * 32),
        ("tty_and_groups", ctypes.c_uint32 * 6),
        ("start_seconds", ctypes.c_uint64), ("start_microseconds", ctypes.c_uint64),
    ]


def process(pid):
    """Get the executable from the kernel and check process birth around the lookup."""
    library = ctypes.CDLL("/usr/lib/libproc.dylib", use_errno=True)
    library.proc_pidinfo.argtypes = [ctypes.c_int, ctypes.c_int, ctypes.c_uint64,
                                    ctypes.c_void_p, ctypes.c_int]
    library.proc_pidpath.argtypes = [ctypes.c_int, ctypes.c_void_p, ctypes.c_uint32]

    def birth():
        info = ProcBsdInfo()
        size = ctypes.sizeof(info)
        if library.proc_pidinfo(pid, 3, 0, ctypes.byref(info), size) != size:
            raise Hold("OS did not provide the process birth")
        require(info.pid == pid and info.uid == os.getuid()
                and info.start_seconds > 0, "Process identity changed")
        return info.start_seconds * 1_000_000 + info.start_microseconds, info.ppid

    before = birth()
    started, parent = before
    buffer = ctypes.create_string_buffer(4096)
    if library.proc_pidpath(pid, buffer, len(buffer)) <= 0:
        raise Hold("OS did not provide the live executable path")
    path = Path(os.fsdecode(buffer.value))
    require(path.is_absolute() and birth() == before, "Process identity changed")
    return path, {"pid": pid, "birth": started, "ppid": parent, "path_digest": token(str(path))}


def executable_witness(path, identity):
    metadata = path.lstat()
    require(stat.S_ISREG(metadata.st_mode), "Expected a regular executable at the OS path")
    require(metadata.st_ctime_ns <= identity["birth"] * 1000,
            "Executable changed after the observed process started")
    return metadata.st_dev, metadata.st_ino, metadata.st_ctime_ns


def installed_bundle(record):
    actual = bundle_identity(APP_PATH)
    require(actual == record["bundle"], "Observed bundle differs from producer")
    return actual


def app_sample(record):
    binary = APP_PATH / "Contents/MacOS" / field(record["bundle"], "executable")
    require(binary.parent == APP_PATH / "Contents/MacOS", "Invalid bundle executable")
    candidates = command("/bin/ps", "-axww", "-o", "pid=,comm=").splitlines()
    matches = []
    for candidate in candidates:
        fields = candidate.strip().split(maxsplit=1)
        if len(fields) != 2 or Path(fields[1]).name != binary.name:
            continue
        pid = fields[0]
        if not pid.isdecimal():
            continue
        try:
            path, identity = process(int(pid))
        except Hold:
            continue
        if path == binary:
            matches.append(identity)
    if len(matches) != 1:
        raise Hold("Expected one live process from the installed bundle")
    executable = executable_witness(binary, matches[0])
    actual = installed_bundle(record)
    require(process(matches[0]["pid"]) == (binary, matches[0])
            and executable_witness(binary, matches[0]) == executable,
            "Installed app process or executable changed during capture")
    return {"location": str(APP_PATH), "process": matches[0], "bundle": actual}


def ipc(endpoint, request, *, observe_process=False, expected_peer_uid=None):
    metadata = endpoint.lstat()
    require(stat.S_ISSOCK(metadata.st_mode) and metadata.st_uid == os.getuid(),
            "Unexpected local socket identity")
    with socket.socket(socket.AF_UNIX) as stream:
        stream.settimeout(4)
        stream.connect(str(endpoint))
        if expected_peer_uid is not None:
            libc = ctypes.CDLL(None, use_errno=True)
            libc.getpeereid.argtypes = [ctypes.c_int, ctypes.POINTER(ctypes.c_uint),
                                       ctypes.POINTER(ctypes.c_uint)]
            uid, gid = ctypes.c_uint(), ctypes.c_uint()
            if (libc.getpeereid(stream.fileno(), ctypes.byref(uid), ctypes.byref(gid)) != 0
                    or uid.value != expected_peer_uid):
                raise Hold("Registration socket was not opened by launchd")
        pid = stream.getsockopt(0, 2)
        if observe_process:
            if pid <= 0:
                raise Hold("OS did not provide the installed agent peer PID")
            peer = (pid, process(pid))
        else:
            peer = pid
        stream.sendall(json.dumps(request).encode() + b"\n")
        with stream.makefile("rb") as response:
            line = response.readline(1_048_577)
        if not line.endswith(b"\n") or len(line) > 1_048_576:
            raise Hold("Typed agent response unavailable")
    return peer, json.loads(line)


def health(run):
    pid, reply = ipc(run / "agent.sock", {"op": "health"})
    check_health(pid, reply)
    return pid


def check_health(pid, reply):
    require(reply == {"result": "health", "agent_pid": pid, "remote_execution_enabled": False}
            and pid > 0, "Typed health disagrees with the OS peer")


def launch_job(label, pid):
    output = command("/bin/launchctl", "print", f"gui/{os.getuid()}/{label}")
    require(re.findall(r"^\s*pid = (\d+)\s*$", output, re.MULTILINE) == [str(pid)],
            "Loaded job PID disagrees with the process witness")


def definition(label, pid):
    launch_job(label, pid)
    path, identity = process(pid)
    home = Path(pwd.getpwuid(os.getuid()).pw_dir)
    with (home / "Library/LaunchAgents" / f"{label}.plist").open("rb") as stream:
        plist = plistlib.load(stream)
    require(plist["Label"] == label and plist["ProgramArguments"][0] == str(path),
            "Loaded process disagrees with the service definition")
    return path, identity, plist


def registration_job(run, agent, name, endpoint):
    path, identity, plist = definition(LABELS[0], agent["pid"])
    expected = run.parent / "helpers" / f"host-agent-{agent['helper_sha256']}"
    if path != expected or any(identity[key] != agent[key]
                               for key in ("pid", "birth", "ppid", "path_digest")):
        raise Hold("Installed agent process or registration changed during capture")
    if field(field(field(plist, "Sockets"), name), "SockPathName") != str(endpoint):
        raise Hold("LaunchAgent registration socket mapping changed")
    return executable_witness(path, identity)


def registration_reply(run, agent):
    registration = uuid.UUID(agent["registration"]).hex
    name = "rs-" + registration
    endpoint = run / ("p" + registration[:20])
    try:
        before = registration_job(run, agent, name, endpoint)
        peer, reply = ipc(endpoint, AGENT_IDENTIFY, expected_peer_uid=0)
        after = registration_job(run, agent, name, endpoint)
    except (OSError, Fail, subprocess.SubprocessError, plistlib.InvalidFileException) as error:
        raise Hold("Pinned installed agent binding became unavailable") from error
    if peer not in (1, agent["pid"]):
        raise Hold("Registration socket peer is neither launchd nor the pinned agent")
    if before != after:
        raise Hold("Installed agent process or registration changed during capture")
    installed = field(reply, "installed")
    proof = field(installed, "identity")
    if (field(installed, "result") != "identity"
            or any(field(proof, key) != agent[key] for key in ("pid", "birth", "registration", "instance"))):
        raise Hold("Installed agent process or registration changed during capture")
    return reply


def agent_process(agent):
    pid, birth = process_birth(agent)
    instance = history_identifier(agent, "instance")
    require(uuid.UUID(instance).int != 0, "Invalid installed agent process identity")
    return {"pid": pid, "birth": birth, "instance": instance}


def process_birth(observed):
    return positive_int(observed, "pid"), positive_int(observed, "birth")


def process_identity(observed):
    process_birth(observed)
    positive_int(observed, "ppid")
    digest_field(observed, "path_digest")
    return observed


def app_process(sample):
    return process_identity(field(field(sample, "app"), "process", kind=dict))


def agent_sample(run, record):
    endpoint = run / "agent.sock"
    try:
        (pid, health_process), health_reply = ipc(endpoint, {"op": "health"}, observe_process=True)
        path, identity, plist = definition(LABELS[0], pid)
        if (path, identity) != health_process:
            raise Hold("Installed agent process changed after typed health")
        peer, reply = ipc(endpoint, AGENT_IDENTIFY, observe_process=True)
        if peer != (pid, health_process):
            raise Hold("Installed agent peer changed during initial capture")
        if definition(LABELS[0], pid) != (path, identity, plist):
            raise Hold("Installed agent job changed during initial capture")
    except (OSError, Fail, subprocess.SubprocessError, plistlib.InvalidFileException) as error:
        raise Hold("Pinned installed agent binding became unavailable") from error

    for key in ("result", "agent_pid", "remote_execution_enabled"):
        field(health_reply, key)
    installed = field(reply, "installed")
    result = field(installed, "result")
    proof = field(installed, "identity")
    for key in ("pid", "birth", "registration", "instance", "support", "run", "helper", "tmux"):
        field(proof, key)
    check_health(pid, health_reply)
    expected = record["bundle"]["helper_sha256"]
    executable = executable_witness(path, identity)
    require(path == run.parent / "helpers" / f"host-agent-{expected}"
            and sha256(path) == expected, "Loaded helper differs from the packaged helper")
    require(result == "identity", "Installed identity disagrees with typed health")
    require(proof["pid"] == pid and proof["birth"] == identity["birth"],
            "Installed identity disagrees with the authenticated process")
    agent = {**identity, "registration": proof["registration"], "instance": proof["instance"],
             "helper_sha256": expected, "tmux_file": proof["tmux"]}
    agent_process(agent)
    checked = registration_reply(run, agent)
    if checked != reply or executable_witness(path, identity) != executable:
        raise Hold("Live registration changed")
    for name, file in (("support", run.parent), ("run", run), ("helper", path)):
        metadata = file.stat()
        require(proof[name] == {"device": metadata.st_dev, "inode": metadata.st_ino},
                "Registration file identity changed")
    return agent, plist["EnvironmentVariables"]


def installed_ipc(run, agent, request):
    try:
        peer, reply = ipc(run / "agent.sock", request)
        if peer != agent["pid"]:
            raise Hold("Installed agent peer changed during capture")
        checked = registration_reply(run, agent)
    except (OSError, Fail) as error:
        raise Hold("Pinned installed agent binding became unavailable") from error
    if request == AGENT_IDENTIFY and reply != checked:
        raise Hold("Installed agent process or registration changed during capture")
    return reply


def tmux_command(tmux, run, *args):
    return command(tmux, "-N", "-S", run / "tmux.sock", *args)


def tmux_clients(tmux, run):
    if not tmux_command(tmux, run, "list-sessions", "-F", "#{session_id}"):
        return []
    return tmux_command(tmux, run, "list-clients", "-F", "#{session_id}|#{client_pid}").splitlines()


def tmux_sample(tmux, run, *, resolve_launch=False):
    binary = tmux.resolve(strict=True) if resolve_launch else tmux
    endpoint = run / "tmux.sock"
    metadata = endpoint.lstat()
    require(stat.S_ISSOCK(metadata.st_mode) and metadata.st_uid == os.getuid()
            and stat.S_IMODE(metadata.st_mode) in (0o600, 0o700),
            "Dedicated tmux socket is outside the private service scope")
    with socket.socket(socket.AF_UNIX) as stream:
        stream.settimeout(4)
        stream.connect(str(endpoint))
        peer = stream.getsockopt(0, 2)
    if peer <= 0:
        raise Hold("OS did not provide the dedicated tmux peer PID")
    path, identity = process(peer)
    require(path == binary, "Dedicated tmux peer does not use the qualified executable")
    executable = executable_witness(path, identity)
    identity_format = "#{pid}|#{start_time}|#{@rs_create_generation}|#{version}"
    server = tmux_command(tmux, run, "display-message", "-p", identity_format)
    pid, started, generation, version = server.split("|")
    require(pid.isdecimal() and started.isdecimal(), "Missing dedicated tmux server identity")
    require(int(pid) == peer, "Dedicated tmux reported a different server PID")
    executable_version = command(tmux, "-V")
    require(executable_version == "tmux 3.8" and version == "3.8",
            "Dedicated tmux executable or private server differs from 3.8")
    digest = sha256(path)
    require(tmux_command(tmux, run, "display-message", "-p", identity_format) == server,
            "Dedicated tmux server generation changed during capture")
    after = endpoint.lstat()
    require((not resolve_launch or tmux.resolve(strict=True) == binary)
            and (after.st_dev, after.st_ino) == (metadata.st_dev, metadata.st_ino)
            and process(peer) == (path, identity) and executable_witness(path, identity) == executable,
            "Dedicated tmux socket, process or executable changed during capture")
    return {"pid": peer, "process": identity, "socket_digest": token([after.st_dev, after.st_ino]),
            "generation": token([peer, int(started), generation]),
            "executable_version": executable_version, "server_version": version,
            "executable_sha256": digest}


def tmux_identity(observed):
    positive_int(observed, "pid")
    process_identity(field(observed, "process"))
    for key in ("generation", "socket_digest", "executable_sha256"):
        digest_field(observed, key)
    for key in ("executable_version", "server_version"):
        text_field(observed, key)
    return observed


def lifecycle_panes(tmux, run, server):
    """Enumerate panes directly, including those omitted by agent inventory."""
    panes = []
    if tmux_command(tmux, run, "list-sessions", "-F", "#{session_id}"):
        listing = tmux_command(tmux, run, "list-panes", "-a", "-F",
                               "#{session_id}|#{window_id}|#{pane_id}|#{pane_pid}|#{pane_dead}")
        if not listing:
            raise Hold("Dedicated tmux pane enumeration unavailable")
        for line in listing.splitlines():
            match = re.fullmatch(r"(\$\d+)\|(@\d+)\|(%\d+)\|([1-9]\d*)?\|([01])", line)
            if not match:
                raise Hold("Incomplete dedicated tmux pane metadata")
            session, window, pane, pid, dead = match.groups()
            if not pid and dead != "1":
                raise Hold("Missing PID for a live dedicated tmux pane")
            panes.append({"session": session, "window": window, "pane": pane,
                          "pid": int(pid) if pid else None, "dead": dead == "1"})
    require(tmux_sample(tmux, run) == server, "Dedicated tmux changed during pane enumeration")
    return sorted(panes, key=lambda pane: (pane["pane"], pane["session"]))


def catalog_identity(db):
    metadata = db.lstat()
    require(stat.S_ISREG(metadata.st_mode) and metadata.st_uid == os.getuid()
            and stat.S_IMODE(metadata.st_mode) == 0o600, "Unexpected catalog identity")
    return (metadata.st_dev, metadata.st_ino, metadata.st_size,
            metadata.st_mtime_ns, metadata.st_ctime_ns)


def w1_catalog_sample(catalog):
    db = catalog / "catalog.sqlite3"
    try:
        identity = catalog_identity(db)
        with closing(sqlite3.connect(db.as_uri() + "?mode=ro", uri=True, timeout=4)) as connection:
            version, = connection.execute("PRAGMA user_version").fetchone()
        digest = sha256(db)
        if catalog_identity(db) != identity:
            raise Hold("Original W1 catalog changed while reading its schema and bytes")
    except (OSError, sqlite3.Error) as error:
        raise Hold("Original W1 catalog schema or bytes unavailable") from error
    require(version == W1_CATALOG_SCHEMA, f"Original W1 catalog must use schema 3 (observed {version})")
    return {"catalog_schema": version, "catalog_sha256": digest}


def operation_rows(catalog):
    db = catalog / "catalog.sqlite3"
    catalog_identity(db)
    with closing(sqlite3.connect(db.as_uri() + "?mode=ro", uri=True, timeout=4)) as connection:
        return connection.execute(
            "SELECT o.key, o.id, o.stage, o.profile, s.workspace_id, s.id, a.id, "
            "a.policy, a.generation, o.outcome, a.nonce FROM create_operations o JOIN runtime_attempts a "
            "ON o.runtime_id=a.id JOIN sessions s ON s.id=a.session_id ORDER BY o.key"
        ).fetchall()


def w3_catalog_file(metadata):
    if (not stat.S_ISREG(metadata.st_mode) or metadata.st_uid != os.geteuid()
            or stat.S_IMODE(metadata.st_mode) != 0o600 or metadata.st_nlink != 1):
        raise Hold("Private W3 catalog identity unavailable")
    return (metadata.st_dev, metadata.st_ino, metadata.st_size,
            metadata.st_mtime_ns, metadata.st_ctime_ns)


def w3_catalog_snapshot(catalog):
    directory = catalog.lstat()
    if (not stat.S_ISDIR(directory.st_mode) or directory.st_uid != os.geteuid()
            or stat.S_IMODE(directory.st_mode) != 0o700 or catalog.resolve(strict=True) != catalog):
        raise Hold("Private W3 catalog identity unavailable")
    database = w3_catalog_file((catalog / "catalog.sqlite3").lstat())
    provision = catalog / "catalog.provision"
    record = w3_catalog_file(provision.lstat())
    with os.fdopen(os.open(provision, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK), "rb") as stream:
        if w3_catalog_file(os.fstat(stream.fileno())) != record:
            raise Hold("Private W3 catalog changed during sampling")
        raw = stream.read(37)
        if w3_catalog_file(os.fstat(stream.fileno())) != record:
            raise Hold("Private W3 catalog changed during sampling")
    if not re.fullmatch(rb"(?:[a-fA-F0-9]{32}|[a-fA-F0-9]{8}(?:-[a-fA-F0-9]{4}){3}-[a-fA-F0-9]{12})", raw):
        raise Hold("Private W3 catalog identity unavailable")
    directory_sample = (directory.st_dev, directory.st_ino, directory.st_mtime_ns, directory.st_ctime_ns)
    return directory_sample, database, record, uuid.UUID(raw.decode("ascii")).hex


def w3_operation_sample(catalog):
    """Bind the read-only rows to a stable, private catalog witness."""
    try:
        before = w3_catalog_snapshot(catalog)
        rows = operation_rows(catalog)
        if w3_catalog_snapshot(catalog) != before:
            raise Hold("Private W3 catalog changed during sampling")
    except (OSError, sqlite3.Error, Fail):
        raise Hold("Private W3 catalog identity or operation sample unavailable") from None
    directory, database, record, provision = before
    return rows, token([directory[:2], database[:2], record[:2], provision])


def provider_version(path, environment):
    displayed = subprocess.check_output(
        [path, "--version"], env=environment, cwd="/", text=True, timeout=10,
    ).strip()
    for provider, pattern in PROVIDER_VERSION.items():
        match = pattern.fullmatch(displayed)
        if match:
            return provider, match[1]
    raise Hold("Provider-branded version unavailable in the recorded service environment")


def wrapper_script(pid):
    """Return only the exact script argument from Darwin KERN_PROCARGS2."""
    libc = ctypes.CDLL(None, use_errno=True)
    libc.sysctl.argtypes = [ctypes.POINTER(ctypes.c_int), ctypes.c_uint, ctypes.c_void_p,
                           ctypes.POINTER(ctypes.c_size_t), ctypes.c_void_p, ctypes.c_size_t]
    mib = (ctypes.c_int * 3)(1, 49, pid)  # CTL_KERN, KERN_PROCARGS2, PID
    data = ctypes.create_string_buffer(256 * 1024)
    size = ctypes.c_size_t(len(data))
    if libc.sysctl(mib, len(mib), data, ctypes.byref(size), None, 0) != 0:
        raise Hold("OS did not provide the provider interpreter arguments")
    argc_size = ctypes.sizeof(ctypes.c_int)
    raw = data[:size.value]
    argc = int.from_bytes(raw[:argc_size], sys.byteorder, signed=True)
    _, separator, args = raw[argc_size:].partition(b"\0")
    argv = args.lstrip(b"\0").split(b"\0", 2)
    if argc < 2 or not separator or len(argv) < 3 or not all(argv[:2]):
        raise Hold("Provider interpreter script argument unavailable")
    return Path(os.fsdecode(argv[1]))


def provider_wrapper(executable, header, path, pane, environment):
    """Resolve supported Node entrypoints and the native payload of the Codex npm launcher."""
    if not header.startswith(b"#!") or not header.endswith(b"\n"):
        raise Hold("Provider launcher format is unavailable or unsupported")
    words = header[2:].split()
    if words in ([b"/usr/bin/env", b"node"], [b"/usr/bin/env", b"-S", b"node"]):
        node = shutil.which("node", path=environment["PATH"])
    elif len(words) == 1 and Path(os.fsdecode(words[0])).name == "node":
        node = os.fsdecode(words[0])
    else:
        raise Hold("Provider launcher interpreter is unsupported")
    if not node or not Path(node).is_absolute():
        raise Hold("Provider launcher interpreter unavailable in the recorded service environment")
    interpreter = Path(node).resolve(strict=True)

    if executable.name == "cli.js" and executable.parent.name == "claude-code":
        package = executable.parent
        expected_package = "@anthropic-ai/claude-code"
    elif executable.name == "codex.js" and executable.parent.name == "bin":
        package = executable.parent.parent
        expected_package = "@openai/codex"
    else:
        raise Hold("Provider launcher package is unsupported")
    manifest = json.loads((package / "package.json").read_bytes())
    if field(manifest, "name", kind=str) != expected_package:
        raise Hold("Provider launcher package identity is unavailable")

    if path == interpreter:
        script = wrapper_script(pane["pid"])
        require(script == executable, "Provider interpreter is running a different script")
    if expected_package == "@anthropic-ai/claude-code":
        require(path == interpreter, "Provider pane is not running the prepared interpreter")
        return executable, pane

    # Codex either execs its platform binary or keeps Node and spawns it directly.
    candidates = set()
    for arch, target in (("arm64", "aarch64-apple-darwin"), ("x64", "x86_64-apple-darwin")):
        dependency = f"codex-darwin-{arch}"
        for root in (package, package.parent / dependency, package / "node_modules/@openai" / dependency):
            for subdir in ("bin", "codex"):
                candidate = root / "vendor" / target / subdir / "codex"
                if candidate.is_file():
                    candidates.add(candidate.resolve(strict=True))
    if not candidates:
        raise Hold("Codex launcher payload unavailable")
    if path != interpreter:
        require(path in candidates, "Provider pane is not running the prepared Codex payload")
        return path, pane

    children = []
    for line in command("/bin/ps", "-axww", "-o", "pid=,ppid=").splitlines():
        pid, parent = map(int, line.split())
        if parent == pane["pid"]:
            child, identity = process(pid)
            child = child.resolve(strict=True)
            if identity["ppid"] == pane["pid"] and child in candidates:
                children.append((child, identity))
    if len(children) != 1:
        raise Hold("Expected one live native Codex child of the prepared launcher")
    return children[0]


def observe_provider(policy, environment, pane_path, pane):
    pane_process = {key: pane[key] for key in ("pid", "ppid", "birth", "path_digest")}
    prepared_path = Path(field(policy, "executable", kind=str))
    service_path = field(policy, "path", kind=str)
    recorded = field(policy, "executable_identity", kind=list)
    if (not prepared_path.is_absolute() or len(recorded) != 2
            or any(type(value) is not int or value < 0 for value in recorded)):
        raise Hold("Prepared provider file identity unavailable")
    executable = prepared_path.resolve(strict=True)
    prepared = executable_witness(executable, pane)
    require(list(prepared[:2]) == recorded, "Provider executable changed since launch")
    with executable.open("rb") as stream:
        header = stream.readline(512)
    path = pane_path.resolve(strict=True)
    live = executable_witness(path, pane)
    service = {**environment, "PATH": service_path}
    native = header[:4] in MACHO_MAGIC
    if native:
        require(live[:2] == prepared[:2], "Provider pane is not running the prepared executable")
        effective, process_identity = path, pane
    else:
        effective, process_identity = provider_wrapper(executable, header, path, pane, service)
    payload = executable_witness(effective, process_identity)
    identity, version = provider_version(executable, service)
    if effective != executable and payload[:2] != prepared[:2]:
        require(provider_version(effective, service) == (identity, version),
                "Provider launcher and live payload disagree on CLI identity or version")
    prepared_sha256 = sha256(executable)
    effective_sha256 = prepared_sha256 if payload[:2] == prepared[:2] else sha256(effective)

    # Bracket the version probes and content reads with the same live process and file witnesses.
    require(prepared_path.resolve(strict=True) == executable
            and executable_witness(executable, pane) == prepared
            and process(pane["pid"]) == (pane_path, pane_process)
            and executable_witness(path, pane) == live
            and executable_witness(effective, process_identity) == payload,
            "Provider process or executable changed during capture")
    if not native:
        require(provider_wrapper(executable, header, path, pane, service) == (effective, process_identity),
                "Provider launcher or payload changed during capture")
    return {"provider": identity, "version": version,
            "prepared_file": token(prepared[:2]), "executable_file": token(payload[:2]),
            "prepared_sha256": prepared_sha256, "executable_sha256": effective_sha256,
            "pane_process": token([pane[key] for key in ("pid", "birth", "path_digest")])}


def managed_pane(tmux, run, server, claim):
    """Corroborate a managed claim independently of the catalog and inventory."""
    try:
        session = history_identifier(claim, "session_id")
        runtime = history_identifier(claim, "runtime_id")
        name = f"rs_{uuid.UUID(session).hex}_{uuid.UUID(runtime).hex}"
        pane_id = text_field(claim, "pane_id")
        pid = positive_int(claim, "pane_pid")
        if not re.fullmatch(r"%\d+", pane_id):
            return None
        args = ("display-message", "-p", "-t", pane_id,
                "#{pid}|#{start_time}|#{@rs_create_generation}|#{session_id}|#{window_id}|"
                "#{pane_id}|#{pane_pid}|#{pane_dead}|#{@rs_create_nonce}|#{session_name}")
        listing = tmux_command(tmux, run, *args)
        server_pid, start, generation, sid, wid, pane, pane_pid, dead, stamp, target = listing.split("|")
        nonce = stamp.split(":", 1)[0]
        if not (server_pid == str(server["pid"]) and start.isdecimal()
                and identifier(generation) and uuid.UUID(generation).int != 0
                and token([int(server_pid), int(start), generation]) == server["generation"]
                and re.fullmatch(r"\$\d+", sid) and re.fullmatch(r"@\d+", wid)
                and pane == pane_id and pane_pid == str(pid) and dead == "0" and target == name
                and identifier(nonce) and uuid.UUID(nonce).int != 0
                and stamp.split(":") == [nonce, sid, wid, pane, pane_pid]):
            return None
        path, witness = process(pid)
        if positive_int(witness, "pid") != pid or tmux_command(tmux, run, *args) != listing:
            return None
        process_identity(witness)
    except (OSError, ValueError, subprocess.SubprocessError):
        return None
    return path, {"runtime_id": runtime, "session_id": session,
                  "pane": {**witness, "session": sid, "window": wid, "pane": pane},
                  "generation": server["generation"], "nonce": nonce}


def reconcile_managed_inventory(sample):
    launches = field(sample, "operations", kind=dict)
    claims = field(sample, "managed_inventory", kind=list)
    matched = set()
    uncertain = False
    for claim in claims:
        try:
            runtime = history_identifier(claim, "runtime_id")
            proof = field(claim, "proof", kind=dict)
            pane = field(proof, "pane", kind=dict)
            process_identity(pane)
            target = {key: text_field(pane, key) for key in ("session", "window", "pane")}
            target["pid"] = pane["pid"]
            generation = digest_field(proof, "generation")
            nonce = history_identifier(proof, "nonce")
            session = history_identifier(claim, "session_id")
            if (generation != digest_field(field(sample, "tmux"), "generation")
                    or history_identifier(proof, "runtime_id") != runtime
                    or history_identifier(proof, "session_id") != session
                    or target["pane"] != text_field(claim, "pane_id")
                    or target["pid"] != positive_int(claim, "pane_pid")):
                raise Hold("Managed inventory lacks its own live pane proof")
            require(runtime in launches, "Independently verified extra live managed Runtime")
            launch = launches[runtime]
            identity = runtime_identity(launch)
            catalog_pane = field(launch, "catalog_pane", kind=dict)
            catalog_target = {key: text_field(catalog_pane, key) for key in ("session", "window", "pane")}
            catalog_target["pid"] = positive_int(catalog_pane, "pid")
            operation = history_identifier(claim, "operation_id")
            workspace = history_identifier(claim, "workspace_id")
            catalog_nonce = history_identifier(launch, "nonce")
            require((operation, session, runtime, workspace) ==
                    (identity["operation"], identity["session"], identity["runtime"], identity["workspace"])
                    and generation == identity["generation"] and target == catalog_target
                    and nonce == catalog_nonce,
                    "Live managed inventory disagrees with the exact catalog launch")
            if "pane" in launch:
                require(field(launch, "pane", kind=dict) == pane,
                        "Managed launch and inventory show different live panes")
            if runtime in matched:
                raise Hold("Duplicate live managed inventory claim")
            matched.add(runtime)
        except Hold:
            uncertain = True
    if uncertain or any("pane" in launch and runtime not in matched for runtime, launch in launches.items()):
        raise Hold("Live managed inventory could not be reconciled to exact catalog launches")


def operations(catalog, run, tmux, server, environment=None, *, agent=None, catalog_custody=False):
    """Read the complete managed operation set and reconcile all live managed claims."""
    evidence = {}
    if catalog_custody:
        rows, evidence["catalog_custody_digest"] = w3_operation_sample(catalog)
    else:
        rows = operation_rows(catalog)
    request = {"op": "list"}
    if agent is None:
        peer, inventory = ipc(run / "agent.sock", request)
        require(peer == health(run), "Inventory peer changed")
    else:
        inventory = installed_ipc(run, agent, request)
    require(field(inventory, "result") == "runtimes", "Unexpected typed inventory result")
    claims = []
    paths = {}
    for row in field(inventory, "runtimes", kind=list):
        exited = field(row, "exited", kind=bool)
        origin = field(row, "origin", kind=str)
        if origin not in ("managed", "legacy"):
            raise Hold("Live Runtime inventory origin unavailable")
        if not exited and origin == "managed":
            claim = {key: row.get(key) for key in (
                "runtime_id", "session_id", "operation_id", "workspace_id", "pane_id", "pane_pid",
            )}
            observed_pane = managed_pane(tmux, run, server, claim)
            if observed_pane is not None:
                paths[claim["runtime_id"]], claim["proof"] = observed_pane
            claims.append(claim)
    observed = {}
    for key, op, stage, profile, workspace, session, runtime, policy, generation, outcome, nonce in rows:
        if stage != "finished":
            continue
        launch = json.loads(outcome).get("Launched")
        if launch is None:
            continue
        profile = json.loads(profile)
        identities = [key, op, workspace, session, runtime]
        require(all(map(identifier, identities)) and profile in PROVIDERS, "Invalid managed launch identity")
        require(runtime not in observed, "Duplicate catalog launch for a managed Runtime")
        item = observed[runtime] = dict(zip(
            ("key", "operation", "workspace", "session", "runtime"), identities))
        generation = json.loads(generation)
        item.update(provider=profile, generation=token([generation["pid"], generation["start"], generation["token"]]),
                    target_generation=generation["token"], nonce=nonce, catalog_pane=field(launch, "identity"))
    if catalog_custody:
        checked_rows, checked_custody = w3_operation_sample(catalog)
        if checked_custody != evidence["catalog_custody_digest"]:
            raise Hold("Private W3 catalog changed during inventory sampling")
    else:
        checked_rows = operation_rows(catalog)
    if rows != checked_rows:
        raise Hold("Managed launch records changed during inventory sampling")
    reconcile_managed_inventory({"operations": observed, "managed_inventory": claims, "tmux": server})

    clients = {}
    for line in tmux_clients(tmux, run):
        target, pid = line.split("|")
        _, client = process(int(pid))
        clients.setdefault(target, []).append(client)
    versions = {}
    policies = {row[6]: row[7] for row in rows}
    for claim in claims:
        runtime = claim["runtime_id"]
        item = observed[runtime]
        pane = item["pane"] = claim["proof"]["pane"]
        item["clients"] = sorted(clients.get(pane["session"], []), key=lambda client: client["pid"])
        if environment is not None:
            item["provider_cli"] = observe_provider(json.loads(policies[runtime]), environment, paths[runtime], pane)
            versions[item["provider"]] = item["provider_cli"]["version"]
    return {**evidence, "operation_set": token(rows), "operations": observed, "managed_inventory": claims,
            "provider_versions": versions, "client_count": sum(map(len, clients.values()))}


def desktop(run, agent, request):
    reply = installed_ipc(run, agent, {
        "product": {"op": "desktop_session", "request": request},
    })
    require(reply["product"]["result"] == "desktop_session", "Unexpected typed desktop response")
    return reply["product"]["response"]


def history_identifier(row, key, *, nullable=False):
    value = field(row, key, nullable=nullable, kind=str)
    if value is not None and not identifier(value):
        raise Hold(f"Invalid observation field {key}")
    return value


def history_stop(row):
    stop = field(row, "stop_operation", nullable=True, kind=dict)
    if stop is None:
        return None
    operation = field(stop, "operation", kind=dict)
    status = field(stop, "status", kind=str)
    identity = {
        key: history_identifier(operation, key) for key in ("session_id", "runtime_id", "mutation_id")
    }
    return {"status": status, "operation": identity}


def history(run, agent):
    rows = {}
    conflicting_session = False
    cursors = set()
    cursor = None
    for _ in range(8):
        result = desktop(run, agent, {"op": "history", "cursor": cursor})
        result_kind = field(result, "result", kind=str)
        if result_kind == "blocked":
            raise Hold("Typed History page unavailable")
        require(result_kind == "history", "Unexpected typed history result")
        cursor = field(result, "next_cursor", nullable=True, kind=str)
        page = field(result, "rows", kind=list)
        if cursor is not None:
            if not cursor or not page or cursor in cursors:
                raise Hold("History pagination did not advance")
            cursors.add(cursor)
        for row in page:
            session = field(row, "session_id", kind=str)
            require(identifier(session), "Invalid typed History Session ID")
            evidence = {
                name: field(row, name, nullable=True) for name in (
                    "operation_id", "title_revision",
                    "source_id", "original_owner", "workspace_id", "provider",
                )
            }
            evidence["runtime_id"] = history_identifier(row, "runtime_id", nullable=True)
            evidence.update({name: field(row, name, kind=str) for name in ("origin", "observation")})
            evidence["title_digest"] = token(field(row, "display_name", nullable=True))
            evidence["stop_operation"] = history_stop(row)
            if session in rows and rows[session] != evidence:
                conflicting_session = True
            rows[session] = evidence
        if cursor is None:
            require(not conflicting_session, "Conflicting duplicate typed History Session")
            return rows
    raise Hold("History exceeds the disposable acceptance scope")


def installed_run():
    home = Path(pwd.getpwuid(os.getuid()).pw_dir)
    return home / "Library/Application Support" / IDENTIFIER / "run"


def repair_health_peer(run):
    try:
        return health(run)
    except (FileNotFoundError, ConnectionRefusedError):
        return None
    except (OSError, ValueError) as error:
        raise Hold("Agent Health could not establish the catalog outage") from error


def repair_identity(agent):
    registration = history_identifier(agent, "registration")
    if uuid.UUID(registration).int == 0:
        raise Hold("Repair agent registration unavailable")
    return {**agent_process(agent), "registration": registration}


def repair_outage(run, record, arm_repair):
    deadline = None
    armed = None
    armed_process = None
    if arm_repair is not None:
        if repair_health_peer(run) is None:
            raise Hold("Agent was already unavailable before Repair observation")
        armed_process, _ = agent_sample(run, record)
        armed = repair_identity(armed_process)
        deadline = time.monotonic() + REPAIR_WINDOW_SECONDS
        arm_repair()

    def check_reachable_agent(pid):
        if armed is not None:
            if time.monotonic() >= deadline:
                raise Hold("Missed the verified agent outage bracket")
            failure = "Armed agent changed before the catalog outage was verified"
            require(pid == armed["pid"], failure)
            try:
                _, current = process(pid)
            except Hold as unavailable:
                try:
                    os.kill(pid, 0)
                except ProcessLookupError:
                    return
                except OSError as liveness_error:
                    raise unavailable from liveness_error
                raise
            require(all(current[key] == armed_process[key] for key in ("pid", "birth", "ppid", "path_digest")),
                    failure)

    while (peer := repair_health_peer(run)) is not None:
        remaining = 0 if deadline is None else deadline - time.monotonic()
        if remaining <= 0:
            raise Hold("Missed the verified agent outage bracket")
        check_reachable_agent(peer)
        time.sleep(min(REPAIR_POLL_SECONDS, max(0, deadline - time.monotonic())))
    if deadline is not None and time.monotonic() >= deadline:
        raise Hold("Missed the verified agent outage bracket")

    rows, custody = w3_operation_sample(run.parent / "catalog")
    if (peer := repair_health_peer(run)) is not None:
        check_reachable_agent(peer)
        raise Hold("Agent recovered during catalog custody sampling")
    if deadline is not None and time.monotonic() >= deadline:
        raise Hold("Missed the verified agent outage bracket")
    return {"operation_set": token(rows), "catalog_custody_digest": custody,
            "catalog_outage_verified": True, "armed_agent": armed}


def installed_sample(event, record, *, arm_repair=None):
    run = installed_run()
    home = Path(pwd.getpwuid(os.getuid()).pw_dir)
    metadata = run.lstat()
    length = len(os.fsencode(run.resolve(strict=True)))
    require(stat.S_ISDIR(metadata.st_mode) and metadata.st_uid == os.getuid()
            and stat.S_IMODE(metadata.st_mode) == 0o700 and length <= 80,
            "Installed run path violates the private layout")
    with (home / "Library/LaunchAgents" / f"{LABELS[1]}.plist").open("rb") as stream:
        tmux = Path(plistlib.load(stream)["ProgramArguments"][0])
    server = tmux_sample(tmux, run)
    loaded_tmux, _, tmux_definition = definition(LABELS[1], server["pid"])
    require(loaded_tmux == tmux
            and tmux_definition["ProgramArguments"][1:4] == ["-D", "-S", str(run / "tmux.sock")],
            "Loaded tmux does not match the dedicated executable and socket")
    observed = {
        "app": app_sample(record), "labels": LABELS, "run_mode": "0700",
        "run_length": length, "support_digest": token(str(run.parent.resolve())),
        "run_digest": token(str(run.resolve())), "tmux": server,
        "macos_version": command("/usr/bin/sw_vers", "-productVersion"),
        "macos_build": command("/usr/bin/sw_vers", "-buildVersion"),
    }
    if event == "repair_unavailable":
        outage = repair_outage(run, record, arm_repair)
        require(tmux_identity(tmux_sample(tmux, run)) == tmux_identity(server),
                "Dedicated tmux changed during the Repair outage capture")
        return {**observed, **outage}
    agent, environment = agent_sample(run, record)
    tmux_meta = tmux.stat()
    require(agent["tmux_file"] == {"device": tmux_meta.st_dev, "inode": tmux_meta.st_ino},
            "Dedicated tmux differs from the registered executable")
    sample = {**observed, "agent": agent, "history": history(run, agent),
              "readiness": desktop(run, agent, {"op": "provider_readiness"}),
              **operations(run.parent / "catalog", run, tmux, server, environment, agent=agent,
                           catalog_custody=event in CATALOG_CUSTODY_EVENTS)}
    if event in ("rename_relaunch", "stop", "natural_exit"):
        sample["lifecycle_panes"] = lifecycle_panes(tmux, run, server)
    installed_ipc(run, agent, AGENT_IDENTIFY)
    return sample


def w1_sample(manifest, event):
    lab = W1Record(private_path(manifest, existing=True))
    catalog = w1_catalog_sample(lab.catalog) if event in W1_EVENTS else {}
    tmux = Path(lab.tmux)
    pid = lab.loaded_pid("agent")
    path, identity = process(pid)
    require(path == lab.host, "W1 peer executable changed")
    loaded = executable_witness(path, identity)
    digest = sha256(path)
    require(process(pid) == (path, identity) and executable_witness(path, identity) == loaded,
            "W1 peer changed during executable capture")
    result = {**catalog, "source_digest": sha256(lab.manifest), "peer": {**identity, "executable_sha256": digest}}
    result["tmux"] = tmux_sample(tmux, lab.state, resolve_launch=True)
    result["run_digest"] = token(str(lab.state.resolve(strict=True)))
    require(result["tmux"]["pid"] == lab.loaded_pid("tmux"), "W1 dedicated tmux changed")
    if event == "w1_refusal":
        try:
            health(lab.state)
        except (ConnectionError, TimeoutError):
            result["client_count"] = len(tmux_clients(tmux, lab.state))
            return result
        raise Fail("W1 peer remained reachable during refusal")
    require(health(lab.state) == pid, "W1 health peer changed")
    return {**result, **operations(lab.catalog, lab.state, tmux, result["tmux"])}


def selects_native_snapshot(snapshot, selected, app_pid, client_pid, check_control):
    if not isinstance(snapshot, dict):
        return False
    if not all(type(snapshot.get(key)) is int and snapshot[key] > 0
               for key in ("schema", "app_pid", "client_pid")):
        return False
    terminal = snapshot.get("terminal")
    if (snapshot["app_pid"] != app_pid or snapshot["client_pid"] != client_pid
            or not isinstance(terminal, dict)):
        return False
    directory = snapshot.get("owner_directory")
    if not isinstance(directory, str) or not Path(directory).is_absolute():
        return False
    try:
        native_terminal(snapshot)
    except Hold:
        return False
    if check_control and terminal == selected:
        control = snapshot.get("control")
        return isinstance(control, dict) and type(control.get("writable")) is bool
    return True


def lldb_snapshot(debugger, request):
    """Observe the native read marker by address, without evaluating code in the app."""
    import lldb

    def command_checked(command, reason):
        result = lldb.SBCommandReturnObject()
        debugger.GetCommandInterpreter().HandleCommand(command, result)
        if not result.Succeeded():
            raise Hold(reason)

    binary = Path(request["binary"])
    owner = request["owner"]
    expected_uuid = request["macho_uuid"]
    selected = request["terminal"]
    error = lldb.SBError()
    target = debugger.CreateTarget(str(binary), None, None, False, error)
    if not error.Success() or not target.IsValid():
        raise Hold("LLDB could not open the recorded app executable")
    file_spec = lldb.SBFileSpec(str(binary))
    module = target.FindModule(file_spec)
    if not module.IsValid() or not module.GetUUIDString():
        raise Hold("LLDB could not read the app module UUID")
    require(module.GetUUIDString().lower() == expected_uuid, "LLDB app module UUID differs from producer")
    symbols = request["symbols"]
    command_checked("target symbols add " + json.dumps(symbols, ensure_ascii=False),
                    "LLDB could not load the matching private symbols")
    if module.GetSymbolFileSpec().fullpath != symbols:
        raise Hold("LLDB did not load the independently retained symbol artifact")
    symbol = module.FindSymbol("w3_installed_view_witness", lldb.eSymbolTypeCode)
    if not symbol.IsValid():
        raise Hold("Exact-build symbols do not expose the native read witness")
    command_checked("settings set target.require-hardware-breakpoint true",
                    "LLDB hardware breakpoints are unavailable")
    breakpoint = target.BreakpointCreateBySBAddress(symbol.GetStartAddress())
    if not breakpoint.IsValid() or breakpoint.GetNumLocations() != 1:
        raise Hold("LLDB could not locate the native read witness")
    architecture = target.GetTriple().split("-", 1)[0]
    register = {"arm64": "x0", "arm64e": "x0", "aarch64": "x0", "x86_64": "rdi"}.get(architecture)
    if register is None:
        raise Hold("Unsupported native observer architecture")

    debugger.SetAsync(False)
    listener = debugger.GetListener()
    require(process(owner["pid"]) == (binary, owner), "App birth changed before debugger attach")
    live = target.AttachToProcessWithID(listener, owner["pid"], error)
    try:
        if not error.Success() or not live.IsValid():
            raise Hold("LLDB could not attach to the same-user app")
        require(live.GetProcessID() == owner["pid"], "LLDB attached to a different process")
        loaded = target.FindModule(file_spec)
        if (not loaded.IsValid() or not loaded.GetUUIDString()
                or loaded.GetObjectFileHeaderAddress().GetLoadAddress(target) == lldb.LLDB_INVALID_ADDRESS):
            raise Hold("LLDB could not establish the running executable image")
        require(loaded.GetUUIDString().lower() == expected_uuid, "Running app UUID differs from producer")
        address = breakpoint.GetLocationAtIndex(0).GetAddress().GetLoadAddress(target)
        if address == lldb.LLDB_INVALID_ADDRESS or breakpoint.GetNumResolvedLocations() != 1:
            raise Hold("LLDB could not resolve the hardware breakpoint in the running app")
        event = lldb.SBEvent()
        while listener.GetNextEvent(event):
            pass
        debugger.SetAsync(True)
        deadline = time.monotonic() + 4
        while time.monotonic() < deadline:
            if not live.Continue().Success():
                raise Hold("LLDB could not resume the app during observation")
            while time.monotonic() < deadline:
                listener.WaitForEvent(1, event)
                state = live.GetState()
                if state == lldb.eStateStopped:
                    break
                if state in (lldb.eStateCrashed, lldb.eStateExited, lldb.eStateDetached):
                    raise Hold("App became unavailable during native observation")
            else:
                break
            for thread in live:
                frame = thread.GetFrameAtIndex(0)
                if thread.GetStopReason() != lldb.eStopReasonBreakpoint or frame.GetPC() != address:
                    continue
                pointer = frame.FindRegister(register).GetValueAsUnsigned()
                payload = live.ReadCStringFromMemory(pointer, MAX_SNAPSHOT_BYTES, error)
                if not error.Success() or not payload or len(payload) >= MAX_SNAPSHOT_BYTES - 1:
                    raise Hold("Native read witness payload is unavailable")
                sampled_ns, snapshot = json.loads(payload)
                if not selects_native_snapshot(snapshot, selected, owner["pid"], request["client_pid"],
                                               request["check_control"]):
                    break
                return {"macho_uuid": loaded.GetUUIDString().lower(), "sampled_ns": sampled_ns,
                        "snapshot": snapshot}
        raise Hold("Timed out waiting for a settled selected native View")
    finally:
        if (live.IsValid() and live.GetProcessID() == owner["pid"]
                and live.GetState() not in (lldb.eStateDetached, lldb.eStateExited, lldb.eStateInvalid)):
            if not live.Detach(False).Success():
                if not live.Detach(False).Success():
                    raise Hold("LLDB could not confirm detach from the selected app")


def lldb_worker(config):
    """Entry point for the system LLDB's embedded Python interpreter."""
    import lldb

    request = load(Path(config))
    try:
        response = {"observed": lldb_snapshot(lldb.debugger, request)}
    except Fail as error:
        response = {"fail": str(error)}
    except Hold as error:
        response = {"hold": str(error)}
    except (OSError, KeyError, ValueError, TypeError, AttributeError):
        response = {"hold": "Native debugger witness is unavailable"}
    write_private(Path(config).with_name("result.json"), response)


def observe_native(record_path, expected, leg, binary, owner, terminal, client_pid, check_control):
    symbols = private_path(observer_path(record_path, leg), existing=True)

    def symbol_identity():
        file = symbols.lstat()
        return (file.st_dev, file.st_ino, file.st_uid, file.st_mode, file.st_nlink,
                file.st_size, file.st_mtime_ns, file.st_ctime_ns)

    symbol_file = symbol_identity()
    actual = {"binary_sha256": sha256(binary), "macho_uuid": macho_uuid(binary)}
    require(all(expected[key] == value for key, value in actual.items()),
            "Running app executable digest or UUID differs from producer")
    actual["symbols_sha256"] = sha256(symbols)
    require(actual["symbols_sha256"] == expected["symbols_sha256"]
            and macho_uuid(symbols) == actual["macho_uuid"],
            "Private observer symbols differ from producer")
    with tempfile.TemporaryDirectory(prefix="native-view-", dir=symbols.parent) as scratch:
        config = Path(scratch) / "request.json"
        write_private(config, {
            "binary": str(binary), "symbols": str(symbols), "owner": owner,
            "macho_uuid": expected["macho_uuid"], "terminal": terminal,
            "client_pid": client_pid, "check_control": check_control,
        })
        script = f"script __import__('runpy').run_path({str(Path(__file__).resolve())!r})['lldb_worker']({str(config)!r})"
        try:
            subprocess.run(
                ["/usr/bin/xcrun", "lldb", "--no-lldbinit", "--batch", "-o", script],
                stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                timeout=15, check=True,
            )
        except subprocess.TimeoutExpired as error:
            raise Hold("Native debugger exceeded its attach/observe/detach deadline") from error
        response = load(config.with_name("result.json"))
    if "fail" in response:
        raise Fail(response["fail"])
    if "hold" in response:
        raise Hold(response["hold"])
    require(symbol_identity() == symbol_file, "Observer symbol artifact changed during capture")
    witness = field(response, "observed")
    return {**witness, "observer": actual}


def grid_geometry(record, name):
    grid = field(record, name, kind=dict)
    size = field(grid, "size", kind=dict)
    for axis in ("cols", "rows"):
        if positive_int(size, axis) > 65535:
            raise Hold(f"Invalid observation field {axis}")
    revision = field(grid, "revision")
    if type(revision) is not int or not 0 <= revision < 2**64:
        raise Hold("Invalid observation field revision")
    return grid


def native_control(read, status, current, observed, *, expected_writable):
    if (field(read, "closed") is not False
            or any(read.get(name) is not None for name in ("geometry", "paste_admission", "paste_completion"))):
        raise Hold("Native View control has not settled")
    terminal = native_terminal(status)
    supplied = [status, current]
    writable = field(read, "writable")
    acknowledgement = field(read, "acknowledgement") if "acknowledgement" in read else None
    if acknowledgement is not None:
        supplied.append(acknowledgement)
    if expected_writable or writable is True:
        for observation in (*supplied, observed):
            grid_geometry(observation, "committed")
        if field(observed, "writable") is True:
            grid_geometry(observed, "acknowledged_grid")
    if acknowledgement is not None:
        require(native_terminal(acknowledgement) == terminal,
                "Native control sample belongs to another View")
    if any(name not in observation for observation in supplied
           for name in ("epoch", "committed")):
        raise Hold("Missing native control authority metadata")
    require(all(observation[name] == current[name] for observation in supplied
                for name in ("epoch", "committed")), "Native control claim is stale")
    if writable is True and "paste_incarnation" not in read:
        raise Hold("Missing native renderer incarnation")
    incarnation = read.get("paste_incarnation")
    epoch = current["epoch"]
    require((writable is True and identifier(incarnation) and isinstance(epoch, dict)
             and epoch.get("agent") == terminal["agent_epoch"] and identifier(epoch.get("owner")))
            or (writable is False and incarnation is None), "Invalid native control sample")
    return {"terminal": terminal, "writable": writable, "epoch": current["epoch"],
            "committed": current["committed"], "incarnation": incarnation}


def native_target(row):
    pane = field(row, "pane", kind=dict)
    return {"runtime_id": history_identifier(row, "runtime"),
            "generation": history_identifier(row, "target_generation"),
            **{name: text_field(pane, name) for name in ("session", "window", "pane")},
            "pid": positive_int(pane, "pid"), "process_start": positive_int(pane, "birth")}


def native_terminal(observation):
    terminal = field(observation, "terminal", kind=dict)
    target = field(terminal, "target", kind=dict)
    for key in ("view_id", "agent_epoch"):
        history_identifier(terminal, key)
    for key in ("runtime_id", "generation"):
        history_identifier(target, key)
    for key in ("session", "window", "pane"):
        text_field(target, key)
    for key in ("pid", "process_start"):
        positive_int(target, key)
    return terminal


def saved_tabs(snapshot, operations, selected_runtime):
    tabs = field(snapshot, "open")
    active = field(snapshot, "active")
    require(isinstance(tabs, list) and len(tabs) == len(PROVIDERS),
            "Expected both persisted provider tabs")
    observed = [(field(tab, "sessionId"), field(tab, "runtimeId")) for tab in tabs]
    require(sorted(observed) == sorted((row["session"], row["runtime"]) for row in operations.values())
            and active == field(operations[selected_runtime], "session"),
            "Persisted tabs or selection did not match the live Runtime identities")
    return {"open": [{"sessionId": session, "runtimeId": runtime} for session, runtime in observed],
            "active": active}


def native_host(sample):
    peer = process_identity(field(sample, "peer" if "peer" in sample else "agent"))
    return {name: peer[name] for name in ("pid", "birth", "ppid", "path_digest")}


def validate_registry(verified, expected, sample, *, expected_writable):
    registry = field(verified, "registry")
    require(field(registry, "method") == REGISTRY_METHOD and field(registry, "schema") == 1
            and field(registry, "observer") == expected
            and field(registry, "macho_uuid") == expected["macho_uuid"]
            and field(verified, "binary_sha256") == expected["binary_sha256"],
            "Native View observer does not match the recorded build")
    terminal = native_terminal(registry)
    app, client, host = (process_identity(field(registry, name)) for name in ("app", "client", "host"))
    require(terminal == native_terminal(verified)
            and app == process_identity(field(verified, "app"))
            and client == process_identity(field(verified, "client"))
            and field(registry, "owner_run_digest") == field(sample, "run_digest")
            and host == native_host(sample),
            "Native registry disagrees with the selected View, attachment or original host")
    sampled = field(registry, "sampled_ns")
    host_checked = field(registry, "host_checked_ns")
    require(type(sampled) is int and type(host_checked) is int and 0 < sampled <= host_checked,
            "Invalid native registry sample timing")
    if expected_writable is None:
        return
    observed = field(registry, "control")
    claim = field(verified, "control")
    authority = field(verified, "authority")
    if any("epoch" not in entry for entry in (observed, claim, authority)):
        raise Hold("Missing native control epoch")
    writable = field(observed, "writable")
    if expected_writable or writable is True:
        for entry in (observed, claim, authority):
            grid_geometry(entry, "committed")
    acknowledged = grid_geometry(observed, "acknowledged_grid") if writable is True else None
    require(type(writable) is bool and writable is field(claim, "writable")
            and native_terminal(claim) == terminal
            and observed["epoch"] == claim["epoch"] == authority["epoch"]
            and field(observed, "committed") == field(claim, "committed") == field(authority, "committed"),
            "Settled native control contradicts the selected View or original host")
    if not writable:
        if "lease" not in observed or "incarnation" not in claim:
            raise Hold("Missing native lease state")
        require(observed["lease"] is None and claim["incarnation"] is None,
                "Read-only native View reports a writer lease")
        require(not expected_writable, "Lifecycle event requires confirmed writable control")
        return
    require(field(observed, "restored_writer") is True, "Writable View lacks confirmed restored control")
    require(acknowledged == observed["committed"],
            "Native grid acknowledgement is stale")
    lease = field(observed, "lease")
    epoch = field(lease, "epoch")
    incarnation = field(lease, "incarnation")
    require(isinstance(epoch, dict) and epoch.get("agent") == registry["terminal"]["agent_epoch"]
            and identifier(epoch.get("owner")) and epoch == observed["epoch"]
            and identifier(incarnation) and incarnation == field(claim, "incarnation"),
            "Native writer lease epoch or incarnation is stale")
    remaining = field(lease, "remaining_us")
    require(type(remaining) is int and 0 < remaining <= LEASE_TTL_US, "Invalid native lease lifetime")
    require(expected_writable, "Lifecycle event requires read-only control")
    ownership = field(registry, "ownership")
    require(agent_process(field(ownership, "host")) == agent_process(field(sample, "agent"))
            and ownership_terminal(ownership) == registry["terminal"]
            and ownership_epoch(ownership) == epoch
            and field(ownership, "incarnation") == incarnation,
            "Original-host ownership binding contradicts the native writer")
    held = field(ownership, "held")
    require(type(held) is bool and held, "Original host no longer holds the native writer lease")
    if host_checked >= sampled + remaining * 1000:
        raise Hold("Native writer lease expired before original-host corroboration")


def ownership_terminal(observation):
    terminal = native_terminal(observation)
    return {"view_id": terminal["view_id"], "agent_epoch": terminal["agent_epoch"],
            "target": {key: terminal["target"][key] for key in (
                "runtime_id", "generation", "session", "window", "pane", "pid", "process_start",
            )}}


def ownership_epoch(observation):
    epoch = field(observation, "epoch")
    return {key: field(epoch, key) for key in ("agent", "owner")}


def observe_ownership(run, agent, terminal, control):
    epoch = field(control, "epoch")
    reply = installed_ipc(run, agent, {"op": "terminal_ownership", "terminal": terminal, "epoch": epoch})
    result = field(reply, "result")
    if result == "terminal_changed":
        raise Fail("Original host reported a changed ownership target")
    if result != "terminal_ownership":
        raise Hold("Original-host ownership observation unavailable")
    return {
        "terminal": ownership_terminal(reply), "epoch": ownership_epoch(reply), "held": field(reply, "held"),
        "host": agent_process(agent), "incarnation": field(control, "incarnation"),
    }


def terminal_samples(run, sample, status_path, *, app, record, record_path, expected_writable, pre_quit=False):
    entries = load(status_path)
    if not isinstance(entries, list) or not entries:
        raise Hold("Missing native View binding")
    require(len(entries) == 1, "Expected one selected native View")
    entry = entries[0]
    status = field(entry, "status")
    terminal = native_terminal(status)
    runtime = terminal["target"]["runtime_id"]
    row = field(sample["operations"], runtime)
    require(terminal["target"] == native_target(row), "Native View target did not match the live managed pane")
    owner = process_identity(field(entry, "app"))
    pid = owner["pid"]
    app_path, app_identity = process(pid)
    require(owner == process_identity(app_identity), "Native View owner did not match the live app process")
    executable = executable_witness(app_path, owner)
    leg = "w1" if app is None else "app"
    expected = build_observer(record, leg)
    if app is None:
        bundle = app_path.parents[2]
        require(bundle.name == APP and app_path.parent == bundle / "Contents/MacOS",
                "W1 View owner is outside the W1 app bundle")
        binary, info = bundle_executable(bundle)
        require(info["CFBundleIdentifier"] == IDENTIFIER and binary == app_path,
                "Unexpected W1 app executable")
    else:
        bundle = field(app, "bundle")
        require(owner == process_identity(field(app, "process"))
                and app_path == APP_PATH / "Contents/MacOS" / bundle["executable"]
                and expected["binary_sha256"] == field(bundle, "binary_sha256"),
                "Native View belongs to another app process or build")
    binary_digest = expected["binary_sha256"]
    require(field(entry, "binary_sha256") == binary_digest, "Native View build did not match the app")
    client = process_identity(field(entry, "client"))
    client_path, client_identity = process(client["pid"])
    live_client = one_view(row)
    require(client == process_identity(client_identity) == live_client and client["ppid"] == pid
            and digest_field(sample["tmux"]["process"], "path_digest") == token(str(client_path)),
            "Native View did not own the observed tmux client")
    observed = observe_native(record_path, expected, leg, app_path, app_identity, terminal,
                              client_identity["pid"], expected_writable is not None)
    snapshot = field(observed, "snapshot")
    observed_terminal = native_terminal(snapshot)
    require(positive_int(snapshot, "schema") == 1 and positive_int(snapshot, "app_pid") == pid
            and positive_int(snapshot, "client_pid") == client_identity["pid"]
            and observed_terminal == terminal,
            "Selected View is contradicted by the live native registration")
    owner_run = Path(field(snapshot, "owner_directory")).resolve(strict=True)
    require(owner_run == run.resolve(strict=True), "Native View is registered to another host directory")

    request = {"op": "terminal_status", "terminal": observed_terminal}
    if "agent" in sample:
        reply = installed_ipc(run, sample["agent"], request)
        checked = time.time_ns()
        host = native_host(sample)
    else:
        peer, reply = ipc(run / "agent.sock", request)
        checked = time.time_ns()
        _, host = process(peer)
        require(peer == health(run) and host == native_host(sample),
                "Native View did not reach the originally observed host process")
    if field(reply, "result") == "terminal_changed":
        raise Fail("Original host reported a changed native target")
    if reply["result"] != "terminal_status":
        raise Hold("Original host target sample is unavailable")
    current = field(reply, "status")
    require(native_terminal(current) == observed_terminal, "Original host echoed a different native View")
    registry = {
        "method": REGISTRY_METHOD, "schema": snapshot["schema"], "observer": field(observed, "observer"),
        "macho_uuid": field(observed, "macho_uuid"), "sampled_ns": field(observed, "sampled_ns"),
        "host_checked_ns": checked, "terminal": observed_terminal, "app": app_identity,
        "client": client_identity, "owner_run_digest": token(str(owner_run)), "host": host,
    }
    verified = {"terminal": terminal, "client": client, "app": owner,
                "binary_sha256": binary_digest, "registry": registry}
    if pre_quit:
        verified["saved_tabs"] = saved_tabs(field(entry, "saved_tabs"), sample["operations"], runtime)
    if expected_writable is not None:
        registry["control"] = field(snapshot, "control")
        verified["control"] = native_control(field(entry, "read"), status, current, registry["control"],
                                             expected_writable=expected_writable)
        verified["authority"] = {name: current[name] for name in ("epoch", "committed")}
        if expected_writable and verified["control"]["writable"]:
            registry["ownership"] = observe_ownership(
                run, field(sample, "agent"), observed_terminal, verified["control"])
            registry["host_checked_ns"] = time.time_ns()
    validate_registry(verified, expected, sample, expected_writable=expected_writable)
    require(process(pid) == (app_path, owner) and executable_witness(app_path, owner) == executable
            and process(client["pid"]) == (client_path, client),
            "Native View app or tmux client changed during capture")
    return {runtime: verified}


def require_mac_console():
    if sys.platform != "darwin" or os.getuid() == 0:
        raise Hold("Requires a logged-in macOS user")
    if Path("/dev/console").stat().st_uid != os.getuid():
        raise Hold("User does not own the active macOS console")


def capture(event, record, digest, manifest, status_path=None, *, record_path=None, arm_repair=None):
    require_mac_console()
    if event == "w1_launch":
        require(not os.path.lexists(installed_run()), "W3 run state already exists before the W1 launch")
    needs_w1 = event in W1_EVENTS or event in REPAIR_EVENTS
    if needs_w1 and manifest is None:
        raise Hold("Missing private W1 source record")
    sample = {"event": event, "run_id": record["run_id"], "producer_sha256": digest}
    if event == "repair_unavailable":
        sample["installed"] = installed_sample(event, record, arm_repair=arm_repair)
    if needs_w1:
        original = w1_sample(manifest, event)
        if event in REPAIR_EVENTS:
            sample["unrelated_tmux"] = original["tmux"]
        else:
            sample["w1"] = original
    if event not in ("w1_launch", "repair_unavailable"):
        sample["installed"] = installed_sample(event, record)
    if "view" in GUI_FIELDS.get(event, ()) or event == "before_quit":
        if status_path is None or record_path is None:
            raise Hold(f"Missing selected View status or producer path for {event}")
        if event in ("w1_launch", "w1_open"):
            selected = sample["w1"]
            run = W1Record(private_path(manifest, existing=True)).state
        else:
            selected = sample["installed"]
            run = installed_run()
        app = sample["installed"]["app"] if event != "w1_launch" else None
        sample["views"] = terminal_samples(run, selected, status_path, app=app,
                                           record=record, record_path=record_path,
                                           expected_writable=EXPECTED_WRITABLE.get(event),
                                           pre_quit=event == "before_quit")
        if "agent" in sample.get("installed", {}):
            installed_ipc(installed_run(), sample["installed"]["agent"], AGENT_IDENTIFY)
    if event in CATALOG_CUSTODY_EVENTS:
        before = process_birth(app_process(sample["installed"]))
        after = process_birth(app_process({"app": app_sample(record)}))
        require(before == after,
                f"Installed app process changed while capturing {event}")
    return {**sample, "captured_ns": time.time_ns()}


def collect_events(record, digest, record_path):
    def unique_fields(pairs):
        request = dict(pairs)
        if len(request) != len(pairs):
            raise ValueError("Duplicate request field")
        return request

    def arm_repair():
        print(f"Repair observation armed for {REPAIR_WINDOW_SECONDS} seconds. "
              "Click Repair in the app now.", file=sys.stderr, flush=True)

    collector_run_id = str(uuid.uuid4())
    print(f"W3 collector run {collector_run_id}", file=sys.stderr, flush=True)
    captures = {}
    for event in EVENTS:
        print(f"Next event: {event}", file=sys.stderr, flush=True)
        if event == "repair_unavailable":
            print("Submit the W1 source capture request before clicking Repair.", file=sys.stderr, flush=True)
        line = sys.stdin.readline()
        if not line.endswith("\n"):
            raise Hold(f"Collection interrupted before {event}")
        try:
            request = json.loads(line, object_pairs_hook=unique_fields)
        except (ValueError, RecursionError):
            raise Hold(f"Invalid JSON capture request for {event}") from None
        if (not isinstance(request, dict) or request.get("event") != event
                or request.keys() - {"event", "w1_source", "terminal_status"}):
            raise Hold(f"Expected a capture request for {event} with only optional expectation paths")
        paths = {}
        for key in request.keys() - {"event"}:
            path = request[key]
            if not isinstance(path, str) or not Path(path).is_absolute():
                raise Hold(f"Expected an absolute private {key} path for {event}")
            paths[key] = Path(path)
        options = {"arm_repair": arm_repair} if event == "repair_unavailable" else {}
        captures[event] = capture(event, record, digest, paths.get("w1_source"),
                                  paths.get("terminal_status"), record_path=record_path, **options)
    print("All events captured. Close stdin to grade while the app and services are still live.",
          file=sys.stderr, flush=True)
    if sys.stdin.readline():
        raise Hold("Unexpected request after natural_exit")
    return collector_run_id, captures


def live_provider(sample, provider=None):
    rows = [row for row in field(sample, "operations").values()
            if provider is None or row["provider"] == provider]
    require(len(rows) == 1, "Expected exactly one managed launch in the provider leg")
    field(rows[0], "pane")
    return rows[0]


def provider_readiness(sample):
    readiness = field(sample, "readiness", kind=dict)
    for key in ("result", *PROVIDERS):
        if not field(readiness, key, kind=str).strip():
            raise Hold(f"Typed provider readiness unavailable for {key}")
    return readiness


def provider_versions(sample, providers=PROVIDERS):
    versions = field(sample, "provider_versions", kind=dict)
    for provider in dict.fromkeys((*providers, *versions)):
        if not re.fullmatch(VERSION_NUMBER, field(versions, provider, kind=str)):
            raise Hold(f"Provider version witness unavailable for {provider}")
    return versions


def provider_launches(sample, providers):
    versions = provider_versions(sample, providers)
    observed = {}
    for provider in providers:
        row = live_provider(sample, provider)
        cli = field(row, "provider_cli", kind=dict)
        if not all(hex_id(field(cli, key)) for key in (
            "prepared_file", "executable_file", "prepared_sha256", "executable_sha256", "pane_process",
        )):
            raise Hold("Provider executable or pane identity unavailable")
        if (field(cli, "provider", kind=str) not in PROVIDERS
                or not re.fullmatch(VERSION_NUMBER, field(cli, "version", kind=str))):
            raise Hold("Provider CLI identity or version unavailable")
        pane = field(row, "pane", kind=dict)
        pid, birth, path = (field(pane, key) for key in ("pid", "birth", "path_digest"))
        if any(type(value) is not int or value <= 0 for value in (pid, birth)) or not hex_id(path):
            raise Hold("Provider pane process identity unavailable")
        observed[provider] = cli, token([pid, birth, path])

    for provider, (cli, pane_identity) in observed.items():
        require(cli["pane_process"] == pane_identity, "Provider CLI witness belongs to a different pane process")
        require(cli["provider"] == provider, f"Live CLI identity disagrees with the {provider} launch profile")
        require(cli["version"] == versions[provider], f"CLI version witness disagrees with the {provider} launch")
    if len(observed) == len(PROVIDERS):
        claude, codex = (observed[provider][0] for provider in PROVIDERS)
        for suffix in ("file", "sha256"):
            require({claude[f"prepared_{suffix}"], claude[f"executable_{suffix}"]}.isdisjoint(
                {codex[f"prepared_{suffix}"], codex[f"executable_{suffix}"]}),
                "Provider profiles resolved to the same executable")
    return {provider: cli for provider, (cli, _) in observed.items()}


def w1_catalog_digest(sample):
    schema = field(sample, "catalog_schema")
    require(type(schema) is int and schema == W1_CATALOG_SCHEMA, "Original W1 catalog must use schema 3")
    digest = field(sample, "catalog_sha256")
    require(hex_id(digest), "Invalid original W1 catalog digest")
    return digest


def pair(row):
    return [row["session"], row["runtime"]]


def managed_launch_set(sample):
    observed = field(sample, "operation_set")
    require(hex_id(observed), "Invalid managed launch-set digest")
    return observed


def runtime_identity(row):
    return {
        **{key: history_identifier(row, key)
           for key in ("key", "operation", "workspace", "session", "runtime", "target_generation")},
        "provider": text_field(row, "provider"), "generation": digest_field(row, "generation"),
    }


def same_runtime(before, after):
    for row in (before, after):
        runtime_identity(row)
        native_target(row)
        process_identity(row["pane"])
    require({k: v for k, v in before.items() if k not in ("clients", "provider_cli")}
            == {k: v for k, v in after.items() if k not in ("clients", "provider_cli")},
            "Managed operation or live Runtime witness changed")


def one_view(row):
    clients = field(row, "clients", kind=list)
    require(len(clients) == 1, "Expected exactly one live tmux client for this View")
    return process_identity(clients[0])


def fresh_view(gui, seen):
    view = field(gui, "view")
    require(identifier(view) and view not in seen, "View ID is invalid or reused")
    seen.add(view)
    return view


def checked_view(record, capture, row, expected):
    views = field(capture, "views")
    event = capture["event"]
    sample = field(capture, "w1" if event in ("w1_launch", "w1_open") else "installed")
    runtime = row["runtime"]
    actual = row
    if event == "before_quit" and len(views) == 1:
        runtime = next(iter(views))
        actual = field(field(sample, "operations"), runtime)
    observed = field(views, runtime)
    terminal = native_terminal(observed)
    app = process_identity(field(observed, "app"))
    client = process_identity(field(observed, "client"))
    expected_target = native_target(actual)
    live_client = one_view(actual)
    view_id = terminal["view_id"]
    require(len(views) == 1 and terminal["target"] == expected_target
            and client == live_client and client["ppid"] == app["pid"],
            "GUI View ID did not match the native target, app and client")
    binary_digest = field(observed, "binary_sha256")
    require(hex_id(binary_digest), "Invalid native View build identity")
    build = build_observer(record, "w1" if event == "w1_launch" else "app")
    validate_registry(observed, build, sample, expected_writable=EXPECTED_WRITABLE.get(event))
    if event != "w1_launch":
        installed = field(capture["installed"], "app")
        require(app == app_process(capture["installed"])
                and binary_digest == field(installed["bundle"], "binary_sha256"),
                "Native View owner or build differs from the installed app")
        for other in field(capture["installed"], "operations").values():
            if other["runtime"] != runtime:
                require(not field(other, "clients"), "Unselected Runtime has a live attachment")
    if event == "before_quit" and runtime != row["runtime"]:
        saved_tabs(field(observed, "saved_tabs"), sample["operations"], runtime)
        raise Fail("Pre-quit native View witnessed a different Runtime")
    require(view_id == expected, "GUI View ID did not match the native target, app and client")
    return observed


def history_rows(sample, *launches, managed_launch=False):
    rows = field(sample, "history", kind=dict)
    claims = {session: history_identifier(candidate, "runtime_id", nullable=True)
              for session, candidate in rows.items()}
    # Qualify the original identities before judging claims against the sample.
    originals = [rows[launch["session"]] for launch in launches if launch["session"] in rows]
    for observed in originals:
        field(observed, "runtime_id", kind=str)
        history_identifier(observed, "operation_id")
        if managed_launch:
            history_identifier(observed, "workspace_id")
            field(observed, "provider", kind=str)
            field(observed, "origin", kind=str)
    require(len(originals) == len(launches), "Durable Session history row is absent")
    for launch, observed in zip(launches, originals):
        session, runtime = launch["session"], launch["runtime"]
        require((runtime, launch["operation"]) == (observed["runtime_id"], observed["operation_id"]),
                "History points to a different Runtime or operation")
        require(not any(other != session and claimed == runtime for other, claimed in claims.items()),
                "Competing Session claims the original History Runtime")
        if managed_launch:
            require(observed["provider"] == field(launch, "provider"),
                    "History provider differs from the original launch")
            require(observed["workspace_id"] == field(launch, "workspace"),
                    "History workspace differs from the original launch")
            require(observed["origin"] == "managed", "History origin differs from the original managed launch")
    return originals


def history_row(sample, row, *, managed_launch=False):
    return history_rows(sample, row, managed_launch=managed_launch)[0]


def history_title(row):
    return field(row, "title_digest"), field(row, "title_revision")


def history_liveness(row):
    observation = field(row, "observation", kind=str)
    if observation == "unavailable":
        raise Hold("Required History liveness unavailable")
    return observation


def check_w1_history(samples, launch, peer):
    states = {"setup": "running", "w1_open": "running", "w1_refusal": "unavailable"}
    expected_owner = {
        **{f"{name}_id": history_identifier(launch, name)
           for name in ("session", "runtime", "operation", "workspace")},
        "agent_pid": positive_int(peer, "pid"),
        "pane_id": text_field(field(launch, "pane"), "pane"),
        "pane_pid": positive_int(launch["pane"], "pid"),
    }

    def owner_identity(owner):
        return {
            **{name: history_identifier(owner, name)
               for name in ("source_id", "session_id", "runtime_id", "operation_id", "workspace_id")},
            "agent_pid": positive_int(owner, "agent_pid"),
            "pane_id": text_field(owner, "pane_id"),
            "pane_pid": positive_int(owner, "pane_pid"),
        }

    observed = {}
    for event, state in states.items():
        rows = field(samples[event], "history", kind=dict)
        row = field(rows, launch["session"], kind=dict)
        owner = field(row, "original_owner", nullable=state == "unavailable", kind=dict)
        observed[event] = (
            text_field(row, "origin"), text_field(row, "provider"), history_identifier(row, "workspace_id"),
            history_identifier(row, "source_id"),
            history_liveness(row) if state == "running" else text_field(row, "observation"),
            owner_identity(owner) if owner is not None else None,
        )

    # Enrollment assigns the source UUID. Bind it to the independent launch
    # through Setup's live owner before accepting later History observations.
    source_id = observed["setup"][3]
    for event, state in states.items():
        history_row(samples[event], launch)
        origin, provider, workspace, source, liveness, owner = observed[event]
        require((origin, provider, workspace, source) == (
            "enrolled_w1", launch["provider"], launch["workspace"], source_id
        ) and uuid.UUID(source).int != 0, "W1 History provider, workspace or source differs from the enrolled launch")
        require(liveness == state, "W1 history did not corroborate the original peer and refusal")
        if state == "unavailable":
            require(owner is None, "Unavailable W1 History retained an original owner")
        else:
            require(owner == {**expected_owner, "source_id": source_id},
                    "Original W1 owner differs from the observed source, operation or pane")


def stopped_operation(stop, row):
    require(stop is not None, "Typed History has no Stop operation")
    operation = stop["operation"]
    mutation = operation["mutation_id"]
    require(stop["status"] == "stopped" and operation["session_id"] == row["session"]
            and operation["runtime_id"] == row["runtime"]
            and identifier(mutation) and uuid.UUID(mutation).int != 0,
            "Typed Stop does not identify the exact Session, Runtime and mutation")
    return operation


def check_original_pane(sample, original, *, running):
    generation = digest_field(original, "generation")
    require(generation == digest_field(field(sample, "tmux"), "generation"),
            "Lifecycle evidence came from a different tmux generation")
    original_pane = field(original, "pane")
    identity = {**{key: text_field(original_pane, key) for key in ("session", "window", "pane")},
                "pid": positive_int(original_pane, "pid")}
    current = field(field(sample, "operations"), original["runtime"])
    if running:
        # A retained pane needs a process birth to distinguish an incomplete
        # observation from a replacement process.
        native_target(original)
        native_target(current)
    matches = [pane for pane in field(sample, "lifecycle_panes", kind=list)
               if text_field(pane, "pane") == identity["pane"]]
    for pane in matches:
        for key in ("session", "window", "pane"):
            require(text_field(pane, key) == identity[key], "Original tmux pane identity changed")
        dead = field(pane, "dead", kind=bool)
        pid = field(pane, "pid", nullable=True)
        if not dead or pid is not None:
            require(positive_int(pane, "pid") == identity["pid"], "Original tmux pane identity changed")
    if not running:
        require(all(pane["dead"] for pane in matches), "Exited Runtime still has a live managed pane")
    require(runtime_identity(original) == runtime_identity(current), "Managed lifecycle identity changed")
    if running:
        require(bool(matches) and all(not pane["dead"] for pane in matches),
                "Original managed pane was no longer running")
        same_runtime(original, current)
    else:
        require(current.get("pane") is None, "Exited Runtime still has a live managed pane")


def true_fields(data, *names):
    for name in names:
        require(field(data, name) is True, f"Observed {name} did not meet acceptance")


def validate_events(record, digest, captures, observations):
    require(field(observations, "run_id") == record["run_id"]
            and field(observations, "producer_sha256") == digest, "Stale observation run or producer digest")
    gui = field(observations, "events")
    previous = record["completed_ns"]
    for event in EVENTS:
        captured = field(captures, event)
        require(field(captured, "event") == event and field(captured, "run_id") == record["run_id"]
                and field(captured, "producer_sha256") == digest, f"Stale {event} capture")
        timestamp = field(captured, "captured_ns")
        require(type(timestamp) is int and previous < timestamp <= time.time_ns(),
                f"Out-of-order {event} capture")
        if "view" in GUI_FIELDS.get(event, ()) or event == "before_quit":
            views = field(captured, "views")
            if event == "before_quit" and not views:
                raise Hold("Missing native View binding")
            require(len(views) == 1, "Expected one selected native View")
            registry = field(next(iter(views.values())), "registry")
            sampled, checked = (field(registry, key) for key in ("sampled_ns", "host_checked_ns"))
            require(type(sampled) is int and type(checked) is int and previous < sampled <= checked <= timestamp,
                    f"Native registry sample is outside the {event} capture window")
        previous = timestamp
        if event in GUI_FIELDS:
            observation = field(gui, event)
            for name in GUI_FIELDS[event]:
                field(observation, name)
        if event != "w1_launch":
            sample = field(captured, "installed")
            app = field(sample, "app")
            require(field(app, "bundle") == record["bundle"] and field(app, "location") == str(APP_PATH)
                    and field(sample, "labels") == LABELS and field(sample, "run_mode") == "0700"
                    and 0 < field(sample, "run_length") <= 80,
                    f"Installed layout or artifact mismatch at {event}")
            for name in ("macos_version", "macos_build"):
                require(field(sample, name) == record["versions"][name], "macOS version changed")
            if event != "repair_unavailable":
                agent = field(sample, "agent")
                agent_process(agent)
                require(field(agent, "helper_sha256") == record["bundle"]["helper_sha256"]
                        and identifier(field(agent, "registration")), "Unverified agent registration")
    samples = {event: captures[event]["installed"] for event in EVENTS[1:]}
    if field(samples["repair_unavailable"], "catalog_outage_verified") is not True:
        raise Hold("Catalog custody outage window was not verified")
    armed = repair_identity(field(samples["repair_unavailable"], "armed_agent", kind=dict))
    apps = {event: process_birth(app_process(sample)) for event, sample in samples.items()}
    servers = {event: tmux_identity(field(sample, "tmux")) for event, sample in samples.items()}
    setup = samples["setup"]
    for name, sample in samples.items():
        for key in ("run_digest", "support_digest"):
            require(field(sample, key) == field(setup, key), "Installed support or run path changed")
        for key in ("process", "socket_digest", "executable_sha256", "executable_version", "server_version"):
            require(servers[name][key] == servers["setup"][key],
                    "Dedicated W3 tmux instance or executable changed")
        if name != "repair_unavailable":
            require(field(sample["agent"], "registration") == setup["agent"]["registration"],
                    "Installed registration changed")

    for anchor, events in (
        ("setup", ("w1_before_open", "w1_open", "w1_refusal", "w1_resumed")),
        ("before_quit", ("relaunch", "fresh_control", "claude_code_open", "codex_open")),
        ("rename", ("rename_relaunch",)),
    ):
        original_agent = agent_process(samples[anchor]["agent"])
        for event in events:
            require(agent_process(samples[event]["agent"]) == original_agent,
                    f"Installed agent changed across ordinary relaunch at {event}")

    true_fields(gui["setup"], "ordinary", "setup_completed", "enrolled")
    diagnostics = field(gui["w1_open"], "diagnostics", kind=dict)
    for key in DIAGNOSTICS:
        if not field(diagnostics, key, kind=str).strip():
            raise Hold(f"W1 GUI diagnostics unavailable for {key}")
    w1_readiness = provider_readiness(samples["w1_open"])
    require(diagnostics == DIAGNOSTICS, "W1 diagnostics did not match the observed session")
    require(w1_readiness == {"result": "provider_readiness", **{name: diagnostics[name] for name in PROVIDERS}},
            "Typed provider readiness disagrees with the W1 Open GUI diagnostics")
    ready = {"result": "provider_readiness", **dict.fromkeys(PROVIDERS, "ready")}
    for event in ("setup", "before_quit", "relaunch"):
        require(provider_readiness(samples[event]) == ready,
                "Typed provider readiness did not confirm both providers")
    true_fields(gui["w1_before_open"], "ordinary")
    w1_relaunch = apps["w1_before_open"]
    require(apps["setup"] != w1_relaunch,
            "W1 continuity did not cross an installed app relaunch")
    for event in ("w1_open", "w1_refusal", "w1_resumed"):
        require(apps[event] == w1_relaunch,
                "W1 continuity or refusal did not occur in the observed relaunch")

    seen = set()
    fresh_view(gui["w1_launch"], seen)
    w1 = field(captures["w1_launch"], "w1")
    catalog_digest = w1_catalog_digest(w1)
    original = live_provider(w1)
    original_client = one_view(original)
    checked_view(record, captures["w1_launch"], original, gui["w1_launch"]["view"])
    for event in ("setup", "w1_before_open", "w1_open", "w1_refusal", "w1_resumed"):
        current = field(captures[event], "w1")
        require(w1_catalog_digest(current) == catalog_digest, "Original W1 catalog bytes changed")
        require(field(current, "source_digest") == field(w1, "source_digest")
                and field(current, "peer") == field(w1, "peer")
                and field(current, "run_digest") == field(w1, "run_digest"), "Original W1 source or peer changed")
        require(field(current, "tmux") == field(w1, "tmux"), "W1 dedicated server changed")
        if event != "w1_refusal":
            same_runtime(original, live_provider(current))
            require(managed_launch_set(current) == managed_launch_set(w1),
                    "W1 operation set changed")
        else:
            require(field(current, "client_count") == 0, "Unavailable W1 Open attached a tmux client")
            require(field(samples[event], "client_count") == 0,
                    "Unavailable W1 Open attached a W3 tmux client")
        require(managed_launch_set(samples[event]) == managed_launch_set(setup)
                and not field(samples[event], "operations"),
                "W3 managed launch occurred during W1 continuity")
    require(not field(live_provider(captures["w1_before_open"]["w1"]), "clients"),
            "Old W1 View did not detach")
    require(one_view(live_provider(captures["w1_open"]["w1"])) != original_client
            and field(samples["w1_open"], "client_count") == 0,
            "W1 Open reused the original attachment or used the W3 service")
    check_w1_history(samples, original, field(w1, "peer"))
    true_fields(gui["w1_open"], "history_open", "read_only", "non_model")
    fresh_view(gui["w1_open"], seen)
    checked_view(record, captures["w1_open"], live_provider(captures["w1_open"]["w1"]),
                 gui["w1_open"]["view"])
    true_fields(gui["w1_refusal"], "history_retained", "unavailable", "attach_refused")
    require(gui["w1_refusal"]["attached_views"] == [], "Unavailable W1 Open attached a View")
    require(not field(live_provider(captures["w1_resumed"]["w1"]), "clients"),
            "A W1 attachment remained after the unavailable Open")

    before_quit = samples["before_quit"]
    open_events = ("claude_code_open", "codex_open")
    continuity_events = ("relaunch", "fresh_control", *open_events)
    versions = {event: provider_versions(samples[event]) for event in ("before_quit", *continuity_events)}
    launched = {}
    launched_clis = {}
    last_views = {}
    for provider_name in PROVIDERS:
        event = provider_name + "_create"
        launched_clis.update(provider_launches(samples[event], (provider_name,)))
        launched[provider_name] = live_provider(samples[event], provider_name)
        one_view(launched[provider_name])
        true_fields(gui[event], "non_model")
        fresh_view(gui[event], seen)
        require(apps[event] == apps["before_quit"] == w1_relaunch,
                "Provider selection did not occur in the pre-quit app lifetime")
        last_views[provider_name] = checked_view(record, captures[event], launched[provider_name], gui[event]["view"])
        same_runtime(launched[provider_name], live_provider(before_quit, provider_name))
    claude, codex = (launched[name] for name in PROVIDERS)
    require(claude["workspace"] != codex["workspace"] and claude["session"] != codex["session"]
            and claude["runtime"] != codex["runtime"], "Provider launches did not use distinct workspaces and identities")
    for event, expected in (("claude_code_create", {claude["runtime"]}),
                            ("codex_create", {claude["runtime"], codex["runtime"]})):
        require(set(field(samples[event], "operations")) == expected,
                "Unexpected managed launches during provider creation")
    for event in ("view_reopen", "before_quit"):
        require(managed_launch_set(samples[event]) == managed_launch_set(samples["codex_create"]),
                "Managed launch records changed before quit")

    reopened = gui["view_reopen"]
    require(reopened["provider"] in PROVIDERS, "Unknown reopened provider")
    require(reopened["previous_view"] == gui[reopened["provider"] + "_create"]["view"],
            "Close/reopen did not refer to the original View")
    true_fields(reopened, "closed")
    fresh_view(reopened, seen)
    reopened_runtime = live_provider(samples["view_reopen"], reopened["provider"])
    same_runtime(launched[reopened["provider"]], reopened_runtime)
    require(apps["view_reopen"] == apps["before_quit"],
            "Reopen did not occur in the pre-quit app lifetime")
    last_views[reopened["provider"]] = checked_view(record, captures["view_reopen"], reopened_runtime, reopened["view"])
    require(one_view(reopened_runtime) != one_view(launched[reopened["provider"]]),
            "Reopen did not attach a new client")

    saved, restored = gui["before_quit"], gui["relaunch"]
    true_fields(saved, "ordinary_quit")
    require(sorted(saved["order"]) == sorted(row["session"] for row in launched.values())
            and set(saved["views"]) == set(PROVIDERS), "Saved tab identities are incomplete")
    require(saved["views"] == {name: witness["terminal"]["view_id"] for name, witness in last_views.items()},
            "Saved Views did not match the last selected provider captures")
    require(saved["selected"] in saved["order"], "Saved selection is missing")
    selected = next(name for name, row in launched.items() if row["session"] == saved["selected"])
    selected_witness = checked_view(record, captures["before_quit"], live_provider(before_quit, selected),
                                    saved["views"][selected])
    persisted = saved_tabs(field(selected_witness, "saved_tabs"), before_quit["operations"],
                           launched[selected]["runtime"])
    require([tab["sessionId"] for tab in persisted["open"]] == saved["order"]
            and persisted["active"] == saved["selected"],
            "Observed tab order or selection differed from the saved preferences")
    require(all(field(selected_witness, key) == field(last_views[selected], key)
                for key in ("terminal", "client", "app", "binary_sha256")),
            "Selected View changed before the pre-quit snapshot")
    true_fields(restored, "ordinary", "read_only")
    require(restored["order"] == saved["order"] and restored["selected"] == saved["selected"]
            and saved["selected"] in saved["order"] and restored["attached"] == [saved["selected"]],
            "Tab order, selection or selected-only attachment changed")
    require(apps["before_quit"] != apps["relaunch"],
            "Installed app process did not change on relaunch")
    restored_view = fresh_view(restored, seen)
    selected_runtime = live_provider(samples["relaunch"], selected)
    selected_client = one_view(selected_runtime)
    checked_view(record, captures["relaunch"], selected_runtime, restored_view)
    other = next(name for name in PROVIDERS if name != selected)
    require(not field(live_provider(samples["relaunch"], other), "clients"),
            "Unselected restored tab attached")
    control = gui["fresh_control"]
    true_fields(control, "host_granted")
    require(control["previous_view"] == restored_view
            and one_view(live_provider(samples["fresh_control"], selected)) != selected_client,
            "Fresh control did not replace the selected read-only View")
    fresh_view(control, seen)
    checked_view(record, captures["fresh_control"], live_provider(samples["fresh_control"], selected),
                 control["view"])

    baseline_launches = managed_launch_set(before_quit)
    for event in EVENTS[EVENTS.index("relaunch"):]:
        require(managed_launch_set(samples[event]) == baseline_launches,
                f"Managed launch records changed at {event}")

    for event in continuity_events:
        sample = samples[event]
        require(apps[event] == apps["relaunch"],
                "Provider history Open did not occur in the observed relaunch")
        for name in PROVIDERS:
            same_runtime(live_provider(before_quit, name), live_provider(sample, name))
        require(servers[event] == servers["before_quit"]
                and versions[event] == versions["before_quit"],
                "Dedicated tmux or provider versions changed across relaunch and Open")
    for name, event in zip(PROVIDERS, open_events):
        true_fields(gui[event], "history_open")
        fresh_view(gui[event], seen)
        row = live_provider(samples[event], name)
        client = one_view(row)
        checked_view(record, captures[event], row, gui[event]["view"])
        prior_clients = [last_views[name]["client"]]
        for previous_event in ("before_quit", "relaunch", "fresh_control"):
            prior_clients.extend(process_identity(client) for client in
                                 field(live_provider(samples[previous_event], name), "clients", kind=list))
        require(client not in prior_clients,
                "Durable history Open reused a previous attachment")
        observed = history_rows(samples[event], claude, codex, managed_launch=True)
        states = [history_liveness(row) for row in observed]
        require(states == ["running", "running"], "Durable history Open did not confirm a running Runtime")

    true_fields(gui["repair_unavailable"], "unavailable", "unrelated_tmux")
    true_fields(gui["repair"], "registration_verified", "unrelated_tmux")
    require(len({apps[event] for event in CATALOG_CUSTODY_EVENTS}) == 1,
            "Installed app process changed during agent-only Repair")
    unrelated = [tmux_identity(field(captures[event], "unrelated_tmux")) for event in REPAIR_EVENTS]
    original_tmux = tmux_identity(field(w1, "tmux"))
    require(all(server == original_tmux for server in unrelated), "Unrelated W1 tmux control did not survive repair")
    prior = samples["codex_open"]
    repaired = samples["repair"]
    custody = [field(samples[event], "catalog_custody_digest") for event in CATALOG_CUSTODY_EVENTS]
    if not all(map(hex_id, custody)):
        raise Hold("Private W3 catalog identity unavailable")
    require(len(set(custody)) == 1, "Repair changed the original W3 catalog")
    recovered = repair_identity(repaired["agent"])
    require(armed["registration"] == recovered["registration"], "Repair changed the armed agent registration")
    require(armed["birth"] != recovered["birth"] and armed["instance"] != recovered["instance"],
            "Repair did not produce a new agent process birth and instance")
    require(servers["codex_open"] == servers["repair_unavailable"] == servers["repair"],
            "Repair changed the dedicated tmux generation")
    prior_history = history_rows(prior, claude, codex, managed_launch=True)
    repaired_history = history_rows(repaired, claude, codex, managed_launch=True)
    for name, before_history, after_history in zip(PROVIDERS, prior_history, repaired_history):
        same_runtime(live_provider(prior, name), live_provider(repaired, name))
        before_state = history_liveness(before_history)
        after_state = history_liveness(after_history)
        require(history_title(before_history) == history_title(after_history) and before_state == after_state == "running",
                f"Repair did not preserve the original running {name} History row")

    for event in ("codex_create", "view_reopen", "before_quit", *continuity_events, "repair"):
        require(provider_launches(samples[event], PROVIDERS) == launched_clis,
                f"Provider CLI identity or version changed since launch at {event}")

    rename = gui["rename"]
    title = field(rename, "title_digest")
    require(rename["provider"] in PROVIDERS and hex_id(title), "Invalid renamed Session witness")
    row = launched[rename["provider"]]
    peer = next(item for item in launched.values() if item != row)
    true_fields(gui["rename_relaunch"], "ordinary")
    require(apps["rename"] != apps["rename_relaunch"],
            "Rename persistence was not observed across app relaunch")
    require(field(history_row(repaired, row, managed_launch=True), "title_digest") != title,
            "Rename did not change the stored title")
    peer_title = history_title(history_row(repaired, peer, managed_launch=True))
    renamed_history = {}
    for event in ("rename", "rename_relaunch"):
        renamed_history[event], observed_peer = history_rows(samples[event], row, peer, managed_launch=True)
        require(field(renamed_history[event], "title_digest") == title
                == gui["rename_relaunch"]["title_digest"], "Renamed title did not persist")
        require(history_title(observed_peer) == peer_title,
                f"Peer title or revision changed from Repair at {event}")
    pre_stop = samples["rename_relaunch"]
    before_stop = renamed_history["rename_relaunch"]
    require(history_stop(before_stop) is None, "Renamed Runtime already had a Stop operation")
    require(history_liveness(before_stop) == "running",
            "Renamed Runtime was no longer running before Stop")
    check_original_pane(pre_stop, row, running=True)
    true_fields(gui["stop"], "confirmed", "history_retained")
    stopped, running_peer = history_rows(samples["stop"], row, peer, managed_launch=True)
    selected_stop, peer_stop = history_stop(stopped), history_stop(running_peer)
    stopped_state, peer_state = history_liveness(stopped), history_liveness(running_peer)
    require(field(stopped, "title_digest") == title, "Renamed title did not persist at stop")
    require(history_title(running_peer) == peer_title, "Peer title or revision changed from Repair at stop")
    require(stopped_state == "confirmed_exited", "Typed history did not confirm the exact stopped Runtime")
    operation = stopped_operation(selected_stop, row)
    check_original_pane(samples["stop"], row, running=False)
    check_original_pane(samples["stop"], peer, running=True)
    require(peer_state == "running", "Stop did not preserve the running peer in History")
    require(peer_stop is None, "Running peer had a Stop operation at the selected Stop")
    true_fields(gui["natural_exit"], "confirmed", "history_retained")
    retained, exited = history_rows(samples["natural_exit"], row, peer, managed_launch=True)
    retained_stop, exited_stop = history_stop(retained), history_stop(exited)
    require(field(retained, "title_digest") == title, "Renamed title did not persist at natural_exit")
    require(history_title(exited) == peer_title, "Peer title or revision changed from Repair at natural_exit")
    exited_state = history_liveness(exited)
    retained_state = history_liveness(retained)
    require(exited_state == retained_state == "confirmed_exited" and exited_stop is None,
            "Natural exit or retained Stop history was not confirmed")
    require(stopped_operation(retained_stop, row) == operation, "Retained Stop mutation changed")
    for item in launched.values():
        check_original_pane(samples["natural_exit"], item, running=False)

    for event in EVENTS:
        if event in W1_EVENTS and event != "w1_refusal":
            reconcile_managed_inventory(field(captures[event], "w1"))
        if event not in ("w1_launch", "repair_unavailable"):
            reconcile_managed_inventory(samples[event])

    return {"w1_pair": pair(original), "w1_additional_provider_starts": 0,
            "w3_pairs": {name: pair(row) for name, row in launched.items()},
            "w3_additional_provider_starts": dict.fromkeys(PROVIDERS, 0)}


def fixture():
    """Synthetic positives exist only to exercise the grader."""
    record = {
        "schema": 1, "completed_ns": time.time_ns() - 10_000_000_000, "run_id": str(uuid.uuid4()),
        "source": dict.fromkeys(("revision", "tree"), "a" * 40),
        "bundle": {"bundle_id": IDENTIFIER, "executable": "client", **dict.fromkeys(
            ("app_sha256", "binary_sha256", "resources_sha256", "helper_sha256"), "a" * 64)},
        "observers": {leg: {"macho_uuid": str(uuid.uuid4()), "binary_sha256": binary_digest * 64,
                            "symbols_sha256": symbols_digest * 64}
                      for leg, binary_digest, symbols_digest in (("app", "a", "b"), ("w1", "c", "d"))},
        "versions": dict.fromkeys(("macos_version", "macos_build", "rustc", "cargo",
                                    "node", "npm", "host_agent"), "fixture"),
    }
    digest = hashlib.sha256((json.dumps(record, sort_keys=True, indent=2) + "\n").encode()).hexdigest()

    def uid():
        return str(uuid.uuid4())

    def identity(pid, parent=1):
        return {"pid": pid, "ppid": parent, "birth": 1, "path_digest": token("fixture binary")}

    generation = token("installed tmux generation")
    target_generation = uid()

    def runtime(provider, index):
        pane = {"session": f"${index}", "window": f"@{index}", "pane": f"%{index}", "pid": 50 + index}
        return {**{field: uid() for field in ("key", "operation", "workspace", "session", "runtime")},
                "provider": provider, "generation": generation, "target_generation": target_generation,
                "nonce": uid(), "catalog_pane": pane, "pane": {**identity(pane["pid"]), **pane}, "clients": []}

    def claim(item):
        ids = {f"{key}_id": item[key] for key in ("runtime", "session")}
        return {**ids, "operation_id": item["operation"], "workspace_id": item["workspace"],
                "pane_id": item["pane"]["pane"], "pane_pid": item["pane"]["pid"],
                "proof": {**ids, **{key: copy.deepcopy(item[key]) for key in ("pane", "generation", "nonce")}}}

    def row(runtime, **overrides):
        return {"runtime_id": runtime["runtime"], "operation_id": runtime["operation"],
                "provider": runtime["provider"], "workspace_id": runtime["workspace"],
                "origin": "managed", "observation": "running", "title_digest": token(None),
                "title_revision": 0, "stop_operation": None, **overrides}

    w1, claude, codex = runtime("codex", 0), runtime("claude_code", 1), runtime("codex", 2)
    runtimes = {item["runtime"]: item for item in (claude, codex)}
    agent = {**identity(42), "registration": uid(), "instance": uid(), "helper_sha256": "a" * 64}
    layout = {
        "app": {"location": str(APP_PATH), "bundle": record["bundle"], "process": identity(10)},
        "labels": LABELS, "run_mode": "0700", "run_length": 70, "run_digest": token("run"),
        "support_digest": token("support"), "tmux": {
            "generation": generation, "pid": 42, "process": identity(42),
            "socket_digest": token("socket"), "executable_sha256": token("tmux"),
            "executable_version": "tmux 3.8", "server_version": "3.8",
        },
        "macos_version": "fixture", "macos_build": "fixture", "agent": agent,
        "readiness": {"result": "provider_readiness", **dict.fromkeys(PROVIDERS, "ready")},
    }
    w1["clients"] = [identity(70, 9)]
    w1["generation"] = token("original W1 tmux")
    w1_layout = {"source_digest": token("source"), "run_digest": token("w1 run"),
                 "catalog_schema": 3, "catalog_sha256": token("w1 catalog bytes"),
                 "peer": identity(42),
                 "tmux": {**layout["tmux"], "generation": w1["generation"]},
                 "managed_inventory": [claim(w1)],
                 "operation_set": token("w1 operations"), "operations": {w1["runtime"]: w1}}
    captures = {}
    gui = {}
    for index, event in enumerate(EVENTS):
        capture = {"event": event, "run_id": record["run_id"], "producer_sha256": digest,
                   "captured_ns": record["completed_ns"] + 4 * (index + 1)}
        if event in W1_EVENTS:
            capture["w1"] = copy.deepcopy(w1_layout)
        if event != "w1_launch":
            sample = capture["installed"] = copy.deepcopy(layout)
            sample["app"]["process"] = identity(10 if event == "setup" else 11)
            active = ({} if event in W1_EVENTS else {claude["runtime"]: claude}
                      if event == "claude_code_create" else runtimes)
            sample["operations"] = copy.deepcopy(active)
            for operation in sample["operations"].values():
                provider = operation["provider"]
                operation["provider_cli"] = {
                    "provider": provider, "version": "1.2.3",
                    **{key: token([provider, key]) for key in
                       ("prepared_file", "executable_file", "prepared_sha256", "executable_sha256")},
                    "pane_process": token([operation["pane"][key] for key in ("pid", "birth", "path_digest")]),
                }
            sample["client_count"] = 0
            sample["operation_set"] = token(list(active))
            sample["provider_versions"] = dict.fromkeys(PROVIDERS, "1.2.3")
            sample["history"] = {item["session"]: row(item) for item in active.values()}
            if event in CATALOG_CUSTODY_EVENTS:
                sample["catalog_custody_digest"] = token("original W3 catalog")
            if event == "repair_unavailable":
                sample["catalog_outage_verified"] = True
                sample["armed_agent"] = repair_identity(agent)
        if event in GUI_FIELDS:
            gui[event] = dict.fromkeys(GUI_FIELDS[event], True)
            if "view" in gui[event]:
                gui[event]["view"] = uid()
        captures[event] = capture

    def sample(event):
        return captures[event]["installed"]

    def clients(event, item, values):
        sample(event)["operations"][item["runtime"]]["clients"] = values

    for event in ("w1_before_open", "w1_resumed"):
        captures[event]["w1"]["operations"][w1["runtime"]]["clients"] = []
    captures["w1_refusal"]["w1"]["client_count"] = 0
    captures["w1_open"]["w1"]["operations"][w1["runtime"]]["clients"] = [identity(71, 11)]
    source_id = uid()
    for event, status in (("setup", "running"), ("w1_open", "running"), ("w1_refusal", "unavailable")):
        sample(event)["history"][w1["session"]] = row(
            w1, origin="enrolled_w1", source_id=source_id, observation=status, original_owner={
                "source_id": source_id, "agent_pid": 42, "session_id": w1["session"], "runtime_id": w1["runtime"],
                "operation_id": w1["operation"], "workspace_id": w1["workspace"],
                "pane_id": w1["pane"]["pane"], "pane_pid": w1["pane"]["pid"],
            } if status == "running" else None)
    gui["w1_open"]["diagnostics"] = dict(DIAGNOSTICS)
    gui["w1_refusal"]["attached_views"] = []
    gui["view_reopen"].update(provider="codex", previous_view=gui["codex_create"]["view"])
    clients("claude_code_create", claude, [identity(72, 11)])
    clients("codex_create", codex, [identity(73, 11)])
    reopened_client = [identity(74, 11)]
    clients("view_reopen", codex, reopened_client)
    clients("before_quit", codex, reopened_client)
    order = [claude["session"], codex["session"]]
    gui["before_quit"].update(order=order, selected=order[1],
                              views={"claude_code": gui["claude_code_create"]["view"],
                                     "codex": gui["view_reopen"]["view"]})
    gui["relaunch"].update(order=order, selected=order[1], attached=[order[1]])
    gui["fresh_control"]["previous_view"] = gui["relaunch"]["view"]
    for event in EVENTS[EVENTS.index("relaunch"):]:
        sample(event)["app"]["process"] = identity(12)
    clients("relaunch", codex, [identity(75, 12)])
    clients("fresh_control", codex, [identity(76, 12)])
    clients("claude_code_open", claude, [identity(77, 12)])
    clients("codex_open", codex, [identity(78, 12)])
    for event in EVENTS[EVENTS.index("repair"):]:
        sample(event)["agent"].update(birth=2, instance=record["run_id"])
    title = token("sample title")
    gui["rename"].update(provider="claude_code", title_digest=title)
    gui["rename_relaunch"]["title_digest"] = title
    for event in ("rename", "rename_relaunch", "stop", "natural_exit"):
        sample(event)["history"][claude["session"]].update(title_digest=title, title_revision=1)
    sample("rename_relaunch")["app"]["process"] = identity(13)
    stop = {"status": "stopped", "operation": {
        "session_id": claude["session"], "runtime_id": claude["runtime"], "mutation_id": uid(),
    }}
    for event in ("stop", "natural_exit"):
        sample(event)["operations"][claude["runtime"]].pop("pane")
        sample(event)["operations"][claude["runtime"]].pop("provider_cli")
        sample(event)["history"][claude["session"]].update(
            observation="confirmed_exited", stop_operation=copy.deepcopy(stop))
    sample("natural_exit")["operations"][codex["runtime"]].pop("pane")
    sample("natural_exit")["operations"][codex["runtime"]].pop("provider_cli")
    sample("natural_exit")["provider_versions"] = {}
    sample("natural_exit")["history"][codex["session"]].update(
        observation="confirmed_exited", stop_operation=None)
    for event, live in (("rename_relaunch", (claude, codex)), ("stop", (codex,)), ("natural_exit", ())):
        sample(event)["lifecycle_panes"] = [
            {**{key: item["pane"][key] for key in ("session", "window", "pane", "pid")}, "dead": False}
            for item in live
        ]
    for event in EVENTS[1:]:
        if event != "repair_unavailable":
            sample(event)["managed_inventory"] = [
                claim(item) for item in sample(event)["operations"].values() if "pane" in item
            ]
    for event in REPAIR_EVENTS:
        captures[event]["unrelated_tmux"] = w1_layout["tmux"]
    view_targets = {
        "w1_launch": [(w1, gui["w1_launch"]["view"], False)],
        "w1_open": [(w1, gui["w1_open"]["view"], False)],
        "claude_code_create": [(claude, gui["claude_code_create"]["view"], False)],
        "codex_create": [(codex, gui["codex_create"]["view"], False)],
        "view_reopen": [(codex, gui["view_reopen"]["view"], False)],
        "before_quit": [(codex, gui["view_reopen"]["view"], False)],
        "relaunch": [(codex, gui["relaunch"]["view"], False)],
        "fresh_control": [(codex, gui["fresh_control"]["view"], True)],
        "claude_code_open": [(claude, gui["claude_code_open"]["view"], False)],
        "codex_open": [(codex, gui["codex_open"]["view"], False)],
    }
    agent_epoch = uid()
    for event, [(item, view, writable)] in view_targets.items():
        leg = "w1" if event in W1_EVENTS else "installed"
        row = captures[event][leg]["operations"][item["runtime"]]
        terminal = {"view_id": view, "agent_epoch": agent_epoch, "target": native_target(row)}
        app = identity(9) if event == "w1_launch" else sample(event)["app"]["process"]
        observer = record["observers"]["w1" if event == "w1_launch" else "app"]
        captured = captures[event]["captured_ns"]
        witness = {"terminal": terminal, "app": app, "client": one_view(row),
                   "binary_sha256": observer["binary_sha256"]}
        registry = witness["registry"] = {
            "method": REGISTRY_METHOD, "schema": 1, "observer": observer, "macho_uuid": observer["macho_uuid"],
            "sampled_ns": captured - 2, "host_checked_ns": captured - 1, "terminal": copy.deepcopy(terminal),
            "app": app, "client": one_view(row), "host": native_host(captures[event][leg]),
            "owner_run_digest": captures[event][leg]["run_digest"],
        }
        if event == "before_quit":
            witness["saved_tabs"] = {"open": [{"sessionId": tab["session"], "runtimeId": tab["runtime"]}
                                              for tab in (claude, codex)], "active": codex["session"]}
        if event in EXPECTED_WRITABLE:
            authority = {"epoch": {"agent": agent_epoch, "owner": uid()} if writable else None,
                         "committed": {"size": {"cols": 80, "rows": 24}, "revision": 1, "intent": None}}
            witness["authority"] = authority
            witness["control"] = {"terminal": terminal, **authority, "writable": writable,
                                  "incarnation": uid() if writable else None}
            registry["control"] = {
                **copy.deepcopy(authority), "writable": writable,
                "restored_writer": writable,
                "acknowledged_grid": copy.deepcopy(authority["committed"]) if writable else None,
                "lease": {"epoch": copy.deepcopy(authority["epoch"]), "remaining_us": LEASE_TTL_US,
                          "incarnation": witness["control"]["incarnation"]} if writable else None,
            }
        if writable:
            registry["ownership"] = {
                "terminal": copy.deepcopy(terminal), "epoch": copy.deepcopy(authority["epoch"]), "held": True,
                "host": agent_process(sample(event)["agent"]), "incarnation": witness["control"]["incarnation"],
            }
        captures[event]["views"] = {item["runtime"]: witness}
    return record, digest, captures, {"run_id": record["run_id"], "producer_sha256": digest, "events": gui}


def create_w3_catalog_fixture(catalog):
    catalog.mkdir(mode=0o700)
    provision = catalog / "catalog.provision"
    provision.write_text(str(uuid.uuid4()), encoding="ascii")
    provision.chmod(0o600)
    db = catalog / "catalog.sqlite3"
    with closing(sqlite3.connect(db)) as connection:
        connection.executescript("""
            CREATE TABLE create_operations (key, id, stage, profile, runtime_id, outcome);
            CREATE TABLE runtime_attempts (id, session_id, policy, generation, nonce);
            CREATE TABLE sessions (id, workspace_id);
        """)
    db.chmod(0o600)
    return db, provision


def _test_w3_catalog_sampling(directory):
    catalog = directory / "w3-catalog"
    db, provision = create_w3_catalog_fixture(catalog)
    original_rows, original_custody = w3_operation_sample(catalog)
    assert original_rows == []
    with closing(sqlite3.connect(db)) as connection:
        with connection:
            connection.executescript("""
                INSERT INTO sessions VALUES ('session', 'workspace');
                INSERT INTO runtime_attempts VALUES ('runtime', 'session', 'policy', 'generation', 'nonce');
                INSERT INTO create_operations VALUES ('key', 'op', 'stage', 'profile', 'runtime', 'outcome');
            """)
    rows, custody = w3_operation_sample(catalog)
    assert len(rows) == 1 and custody == original_custody and hex_id(custody)

    def expect_hold(reason):
        try:
            w3_operation_sample(catalog)
        except Hold as error:
            assert str(error) == reason
        else:
            raise AssertionError("Accepted an unavailable or unstable W3 catalog")

    saved = catalog / "saved-provision"
    read_rows = operation_rows

    def replace_during_query(path):
        current_rows = read_rows(path)
        provision.rename(saved)
        provision.write_bytes(saved.read_bytes())
        provision.chmod(0o600)
        return current_rows

    with patch(__name__ + ".operation_rows", side_effect=replace_during_query):
        expect_hold("Private W3 catalog changed during sampling")
    recreated_custody = w3_operation_sample(catalog)[1]
    assert recreated_custody != custody
    provision.write_text(str(uuid.uuid4()), encoding="ascii")
    assert w3_operation_sample(catalog)[1] != recreated_custody
    provision.unlink()
    expect_hold("Private W3 catalog identity or operation sample unavailable")
    provision.symlink_to(saved)
    expect_hold("Private W3 catalog identity unavailable")
    provision.unlink()
    provision.write_bytes(saved.read_bytes() + b"x")
    provision.chmod(0o600)
    expect_hold("Private W3 catalog identity unavailable")


def history_fixture_pages():
    rows = [
        {"session_id": session, "runtime_id": str(uuid.uuid4()), "origin": "managed",
         "operation_id": str(uuid.uuid4()), "observation": "running", "title_revision": 0,
         "workspace_id": str(uuid.uuid4()), "provider": "codex",
         "source_id": None, "original_owner": None, "display_name": session, "stop_operation": None}
        for session in (str(uuid.uuid4()), str(uuid.uuid4()))
    ]
    return ({"result": "history", "rows": rows[:1], "next_cursor": "next"},
            {"result": "history", "rows": rows[1:], "next_cursor": None})


def _test_history_pagination(record, digest):
    first, last = history_fixture_pages()
    rows = first["rows"] + last["rows"]
    stop = {"status": "stopped", "operation": {
        "session_id": rows[1]["session_id"], "runtime_id": rows[1]["runtime_id"],
        "mutation_id": str(uuid.uuid4()),
    }}
    rows[1]["stop_operation"] = stop
    blocked = {"result": "blocked", "issue": "catalog_unavailable"}
    run = Path("/fixture")
    process_identity = {"pid": 123, "birth": 1, "ppid": 1, "path_digest": token("fixture")}
    proof = {"pid": 123, "birth": 1, "registration": str(uuid.uuid4()), "instance": str(uuid.uuid4())}
    agent = {**process_identity, **proof}
    registered = {"installed": {"result": "identity", "identity": proof}}

    def responses(pages, peer=123):
        return [reply for page in pages for reply in (
            (peer, {"product": {"result": "desktop_session", "response": page}}), (1, registered))]

    def read_history():
        with patch(__name__ + ".registration_job"):
            return history(run, agent)

    with patch(__name__ + ".ipc", side_effect=responses([first, last])) as transport:
        collected = read_history()
        assert list(collected) == [row["session_id"] for row in rows]
        assert collected[rows[0]["session_id"]]["stop_operation"] is None
        stopped = collected[rows[1]["session_id"]]
        assert stopped["title_digest"] == token(rows[1]["display_name"])
        assert stopped["stop_operation"] == stop and "display_name" not in stopped
        requests = [args[1]["product"]["request"] for args, _ in transport.call_args_list[::2]]
        assert requests == [{"op": "history", "cursor": None}, {"op": "history", "cursor": "next"}]

    for conflict in (
        {"runtime_id": str(uuid.uuid4())},
        {"workspace_id": str(uuid.uuid4())},
        {"provider": "claude_code"},
        {"display_name": "contradictory title"},
        {"title_revision": 9},
        {"stop_operation": None},
    ):
        contradictory = {**rows[1], **conflict}
        for pages in (
            [{**first, "rows": [rows[0], contradictory]}, last],
            [first, {**last, "rows": [contradictory, rows[1]]}],
        ):
            with patch(__name__ + ".ipc", side_effect=responses(pages)):
                try:
                    read_history()
                except Fail as error:
                    assert str(error) == "Conflicting duplicate typed History Session"
                else:
                    raise AssertionError("A matching History row masked a contradictory duplicate")

    for pages in ([blocked], [first, blocked]):
        with patch(__name__ + ".ipc", side_effect=responses(pages)):
            try:
                read_history()
            except Hold as error:
                assert str(error) == "Typed History page unavailable"
            else:
                raise AssertionError("Blocked History produced a complete enumeration")
        with patch(__name__ + ".ipc", side_effect=responses(pages)), \
                patch.object(sys, "argv", ["collector", "--capture-native", "natural_exit",
                                           "--report", "/fixture/report.json", "--build-record",
                                           "/fixture/producer.json", "--build-record-sha256", digest]), \
                patch(__name__ + ".private_path"), patch(__name__ + ".producer", return_value=record), \
                patch(__name__ + ".capture", side_effect=lambda *args, **kwargs: read_history()), \
                patch(__name__ + ".write_private") as write, patch("builtins.print") as output:
            assert main() == 2
            output.assert_any_call("W3 installed evidence: HOLD")
            write.assert_not_called()

    originals = [{"session": row["session_id"], "runtime": row["runtime_id"],
                  "operation": row["operation_id"], "provider": row["provider"],
                  "workspace": row["workspace_id"]} for row in rows]
    for target, peer in (rows, rows[::-1]):
        competing = {**target, "session_id": str(uuid.uuid4()), "origin": "legacy_managed", "stop_operation": None}
        for leading, trailing in ((target, competing), (competing, target)):
            head = {**first, "rows": [leading]}
            tail = {**last, "rows": [peer, trailing]}
            with patch(__name__ + ".ipc", side_effect=responses([head, tail])) as transport:
                try:
                    history_rows({"history": read_history()}, *originals, managed_launch=True)
                except Fail as error:
                    assert str(error) == "Competing Session claims the original History Runtime"
                    assert transport.call_count == 4
                else:
                    raise AssertionError("Accepted competing Runtime claims across complete History pages")
            with patch(__name__ + ".ipc", side_effect=responses([
                head, {**tail, "next_cursor": "last"}, blocked,
            ])):
                try:
                    history_rows({"history": read_history()}, *originals, managed_launch=True)
                except Hold as error:
                    assert str(error) == "Typed History page unavailable"
                else:
                    raise AssertionError("Accepted Runtime claims from incomplete History pages")

    for pages, peer, expected, reason in (
        ([{"result": "stop"}], 123, Fail, "Unexpected typed history result"),
        ([blocked], 124, Hold, "Installed agent peer changed during capture"),
        ([first, {**last, "rows": {}}], 123, Hold, "Invalid observation field rows"),
        ([first, {"result": "history", "rows": last["rows"]}], 123, Hold, "Missing observation field next_cursor"),
        ([first, first], 123, Hold, "History pagination did not advance"),
        ([{**first, "rows": []}, last], 123, Hold, "History pagination did not advance"),
        ([{**first, "next_cursor": str(page)} for page in range(8)], 123, Hold,
         "History exceeds the disposable acceptance scope"),
    ):
        with patch(__name__ + ".ipc", side_effect=responses(pages, peer)):
            try:
                read_history()
            except expected as error:
                assert str(error) == reason
            else:
                raise AssertionError(f"Expected {expected.__name__}: {reason}")


def _test_installed_agent_identity(directory, producer_path, record, digest, first_capture):
    first, last = history_fixture_pages()
    pages = {None: first, "next": last}
    readiness = {"result": "provider_readiness", **dict.fromkeys(PROVIDERS, "ready")}
    with tempfile.TemporaryDirectory(prefix="w3-agent-", dir="/tmp") as root:
        support = Path(root).resolve()
        run = support / "run"
        run.mkdir(mode=0o700)
        create_w3_catalog_fixture(support / "catalog")
        tmux = support / "tmux"
        tmux.touch()
        helper_digest = record["bundle"]["helper_sha256"]
        helper = support / "helpers" / f"host-agent-{helper_digest}"
        helper.parent.mkdir()
        helper.touch()
        launch_agents = support / "Library/LaunchAgents"
        launch_agents.mkdir(parents=True)
        tmux_args = [str(tmux), "-D", "-S", str(run / "tmux.sock")]

        birth = helper.stat().st_ctime_ns // 1000 + 1
        initial = {"pid": 42, "birth": birth, "ppid": 1, "path_digest": token(str(helper))}
        registration = uuid.uuid4()
        original = {**initial, "registration": str(registration), "instance": str(uuid.uuid4())}
        repaired = {**original, "pid": 43, "birth": birth + 1, "instance": str(uuid.uuid4())}
        endpoint = run / ("p" + registration.hex[:20])
        files = {}
        for name, path in (("support", support), ("run", run), ("helper", helper), ("tmux", tmux)):
            metadata = path.stat()
            files[name] = {"device": metadata.st_dev, "inode": metadata.st_ino}
        active = original
        switch_at = None
        replace_before_job = False
        replacement = repaired
        requests = []

        def process_agent(pid):
            if pid != 10 and (active is None or pid != active["pid"]):
                raise Hold("OS did not provide the process birth")
            if pid == 10:
                return tmux, {}
            return active.get("executable", helper), {key: active[key] for key in initial}

        agent_plist = launch_agents / f"{LABELS[0]}.plist"
        socket_name = "rs-" + registration.hex
        service = {"Label": LABELS[0], "ProgramArguments": [str(helper)], "EnvironmentVariables": {},
                   "Sockets": {socket_name: {"SockPathName": str(endpoint)}}}
        agent_plist.write_bytes(plistlib.dumps(service))
        (launch_agents / f"{LABELS[1]}.plist").write_bytes(
            plistlib.dumps({"Label": LABELS[1], "ProgramArguments": tmux_args}))

        def run_command(program, *args):
            nonlocal active, replace_before_job
            if program == "/bin/launchctl":
                label = args[-1].rsplit("/", 1)[-1]
                if label == LABELS[0] and replace_before_job:
                    active = replacement
                    replace_before_job = False
                pid = 10 if label == LABELS[1] else active.get("job_pid", active["pid"])
                return f"pid = {pid}"
            return "fixture"

        def respond(path, request, *, observe_process=False, expected_peer_uid=None):
            nonlocal active
            if request == AGENT_IDENTIFY:
                op = "registration" if path == endpoint else "identify"
                cursor = None
            else:
                assert path == run / "agent.sock"
                typed = request["product"]["request"] if "product" in request else request
                op, cursor = typed["op"], typed.get("cursor")
            requests.append((op, cursor))
            if (op, cursor, requests.count((op, cursor))) == switch_at:
                active = replacement
                if active and active.get("socket_path"):
                    agent_plist.write_bytes(plistlib.dumps({
                        **service, "Sockets": {socket_name: {"SockPathName": active["socket_path"]}},
                    }))
            if active is None:
                raise ConnectionRefusedError
            if path == endpoint:
                assert expected_peer_uid == 0
                if active.get("registration_uid", 0) != expected_peer_uid:
                    raise Hold("Registration socket was not opened by launchd")
            pid = active["pid"]
            peer = (pid, process_agent(pid)) if observe_process else pid
            if op in ("identify", "registration"):
                identity = {key: active[key] for key in ("pid", "birth", "registration", "instance")}
                identity["birth"] = active.get("reported_birth", identity["birth"])
                proof = {**identity, **files}
                if active.get("omit_identity_field"):
                    del proof[active["omit_identity_field"]]
                return (active.get("registration_peer", 1) if path == endpoint else peer,
                        {"installed": {"result": "identity", "identity": proof}})
            if op == "health":
                return peer, {"result": "health", "agent_pid": pid, "remote_execution_enabled": False}
            if op == "list":
                return pid, {"result": "runtimes", "runtimes": []}
            response = pages[cursor] if op == "history" else readiness
            assert op in ("history", "provider_readiness")
            return pid, {"product": {"result": "desktop_session", "response": response}}

        tmux_witness = {**first_capture["w1"]["tmux"], "pid": 10, "process": {**initial, "pid": 10}}
        app_witness = {"process": {**initial, "pid": 11}}
        with patch(__name__ + ".require_mac_console"), \
                patch(__name__ + ".pwd.getpwuid") as account, \
                patch(__name__ + ".installed_run", return_value=run), \
                patch(__name__ + ".process", side_effect=process_agent), \
                patch(__name__ + ".ipc", side_effect=respond), \
                patch(__name__ + ".sha256", return_value=helper_digest), \
                patch(__name__ + ".tmux_sample", return_value=tmux_witness), \
                patch(__name__ + ".app_sample", return_value=app_witness), \
                patch(__name__ + ".command", side_effect=run_command), \
                patch(__name__ + ".tmux_command", return_value=""), \
                patch(__name__ + ".w1_sample", return_value={"tmux": {"pid": 11}}):
            account.return_value.pw_dir = str(support)

            manifest = Path("/fixture/w1-source.json")
            capture_live = capture

            def grade(name, exit_code, reason, *, setup_accepted=False):
                report_path = directory / f"{name}-agent.json"
                argv = ["collector", "--collect-run", "--report", str(report_path),
                        "--observations", str(directory / "unused-expectations.json"),
                        "--build-record", str(producer_path), "--build-record-sha256", digest]
                lines = [json.dumps({"event": "w1_launch"}),
                         json.dumps({"event": "setup", "w1_source": str(manifest)})]

                def collect(event, *args, **kwargs):
                    return first_capture if event == "w1_launch" else capture_live(event, *args, **kwargs)

                with patch.object(sys, "argv", argv), patch.object(sys, "stdin", io.StringIO("\n".join(lines) + "\n")), \
                        patch.object(sys, "stderr", io.StringIO()) as progress, \
                        redirect_stdout(io.StringIO()) as output, \
                        patch(__name__ + ".capture", side_effect=collect):
                    assert main() == exit_code, (name, output.getvalue())
                report = load(report_path)
                outcome = "HOLD" if exit_code == 2 else "FAIL"
                assert report["outcome"] == outcome and report[outcome.lower()] == [reason], (name, report)
                assert report["events"] is None and report["lifecycle"] is None
                assert ("Next event: " + EVENTS[2] in progress.getvalue()) == setup_accepted

            peer_changed = "Installed agent peer changed during capture"
            proof_changed = "Installed agent process or registration changed during capture"
            binding_unavailable = "Pinned installed agent binding became unavailable"
            wrong_peer = {**original, "registration_peer": original["pid"] + 100}
            wrong_job = {**original, "job_pid": repaired["pid"]}
            wrong_path = {**original, "socket_path": str(run / "other")}
            for name, before_job, replacement, reason in (
                ("after-health", True, repaired, binding_unavailable),
                ("after-health-pid-reuse", True, {**repaired, "pid": original["pid"]},
                 "Installed agent process changed after typed health"),
                ("after-job", False, repaired, "Installed agent peer changed during initial capture"),
                ("after-job-pid-reuse", False, {**repaired, "pid": original["pid"]},
                 "Installed agent peer changed during initial capture"),
                ("identify-unavailable", False, None, binding_unavailable),
            ):
                active = original
                replace_before_job = before_job
                switch_at = None if before_job else ("identify", None, 1)
                requests.clear()
                grade(name, 2, reason)
                assert requests == ([("health", None)] if before_job
                                    else [("health", None), ("identify", None)]), name
                assert active is replacement, name

            active = {**original, "reported_birth": birth + 1}
            switch_at = None
            requests.clear()
            grade("stable-identity-contradiction", 1,
                  "Installed identity disagrees with the authenticated process")
            assert requests == [("health", None), ("identify", None)]

            active = {**active, "omit_identity_field": "instance"}
            requests.clear()
            grade("incomplete-identity-contradiction", 2, "Missing observation field instance")
            assert requests == [("health", None), ("identify", None)]

            for name, peer in (("launchd-peer", 1), ("pinned-agent-peer", original["pid"])):
                active = {**original, "registration_peer": peer}
                requests.clear()
                grade(name, 2, f"Collection interrupted before {EVENTS[2]}", setup_accepted=True)
                assert [cursor for op, cursor in requests if op == "history"] == [None, "next"]

            for name, op, cursor, count, replacement, reason in (
                ("before-first-page", "history", None, 1, repaired, peer_changed),
                ("between-pages", "history", "next", 1, repaired, peer_changed),
                ("pid-reuse", "history", "next", 1, {**repaired, "pid": original["pid"]}, proof_changed),
                ("os-birth", "history", "next", 1,
                 {**original, "birth": birth + 1, "reported_birth": birth}, proof_changed),
                ("instance", "history", "next", 1, {**original, "instance": repaired["instance"]}, proof_changed),
                ("unavailable-peer", "history", "next", 1, None, "Pinned installed agent binding became unavailable"),
                ("readiness", "provider_readiness", None, 1, repaired, peer_changed),
                ("inventory", "list", None, 1, repaired, peer_changed),
                ("event-recheck", "identify", None, 2, repaired, peer_changed),
                ("registration", "registration", None, 6, {**original, "registration": str(uuid.uuid4())}, proof_changed),
                ("initial-registration-peer", "registration", None, 1, wrong_peer,
                 "Registration socket peer is neither launchd nor the pinned agent"),
                ("final-registration-peer", "registration", None, 6, wrong_peer,
                 "Registration socket peer is neither launchd nor the pinned agent"),
                ("registration-owner", "registration", None, 1,
                 {**original, "registration_uid": os.getuid() or 501},
                 "Registration socket was not opened by launchd"),
                ("job-before-registration", "identify", None, 1, wrong_job, binding_unavailable),
                ("job-after-registration", "registration", None, 6, wrong_job, binding_unavailable),
                ("mapping-before-registration", "identify", None, 1, {**wrong_path, "reported_birth": birth + 1},
                 "Installed agent job changed during initial capture"),
                ("mapping-after-registration", "registration", None, 6, wrong_path,
                 "LaunchAgent registration socket mapping changed"),
                ("executable-after-registration", "registration", None, 6,
                 {**original, "executable": tmux}, binding_unavailable),
                ("birth-after-registration", "registration", None, 6,
                 {**original, "birth": birth + 1}, proof_changed),
            ):
                active = original
                agent_plist.write_bytes(plistlib.dumps(service))
                switch_at = (op, cursor, count)
                requests.clear()
                grade(name, 2, reason)
                assert requests.count((op, cursor)) == count, name
                assert next(request for request in reversed(requests) if request[0] != "registration") == (
                    "identify" if op == "registration" else op, cursor,
                )
                if cursor == "next":
                    assert ("history", None) in requests

            switch_at = None
            active = original
            requests.clear()
            stable = capture("natural_exit", record, digest, None)["installed"]
            assert stable["agent"]["instance"] == original["instance"]
            assert list(stable["history"]) == [page["rows"][0]["session_id"] for page in (first, last)]
            assert [cursor for op, cursor in requests if op == "history"] == [None, "next"]
            assert stable["readiness"] == readiness and stable["operations"] == {}
            with patch.dict(pages, {"next": {"result": "stop"}}):
                grade("complete-contradiction", 1, "Unexpected typed history result")
            for key in ("origin", "observation"):
                incomplete = copy.deepcopy(last)
                incomplete["rows"][0].pop(key)
                with patch.dict(pages, {"next": incomplete}):
                    grade(f"missing-history-{key}", 2, f"Missing observation field {key}")

            before = installed_sample("codex_open", record)
            custody = before["catalog_custody_digest"]
            assert hex_id(custody)
            active = None
            requests.clear()
            unavailable = capture("repair_unavailable", record, digest, manifest)
            assert requests == [("health", None), ("health", None)]
            assert unavailable["unrelated_tmux"] == {"pid": 11}
            assert unavailable["installed"]["operation_set"] == stable["operation_set"]
            assert unavailable["installed"]["catalog_custody_digest"] == custody
            assert unavailable["installed"]["catalog_outage_verified"] is True
            assert not {"agent", "history", "readiness", "operations"} & unavailable["installed"].keys()

            app = app_witness["process"]
            reparented = {**app, "ppid": app["ppid"] + 1}
            with patch(__name__ + ".app_sample", side_effect=[app_witness, {"process": reparented}]):
                same_process = capture("repair_unavailable", record, digest, manifest)
            assert same_process["installed"] == unavailable["installed"]

            sample_catalog = w3_operation_sample

            def arm():
                nonlocal active
                assert requests == [(op, None) for op in ("health", "health", "identify", "registration")]
                active = None

            active = original
            requests.clear()
            armed = capture("repair_unavailable", record, digest, manifest, arm_repair=arm)
            assert requests == [(op, None) for op in ("health", "health", "identify", "registration", "health", "health")]
            assert unavailable["installed"]["armed_agent"] is None
            assert armed["installed"] == {**unavailable["installed"], "armed_agent": repair_identity(original)}

            active = repaired
            requests.clear()
            armed = capture("repair_unavailable", record, digest, manifest, arm_repair=arm)
            assert armed["installed"]["armed_agent"] == repair_identity(repaired)

            def short_outage(interval):
                nonlocal active
                assert interval <= REPAIR_POLL_SECONDS
                active = None

            active = original
            requests.clear()
            with patch.object(time, "sleep", side_effect=short_outage) as pause:
                armed = capture("repair_unavailable", record, digest, manifest, arm_repair=lambda: None)
            pause.assert_called_once()
            assert armed["installed"]["catalog_custody_digest"] == custody
            assert requests == [(op, None) for op in
                                ("health", "health", "identify", "registration", "health", "health", "health")]

            active = original
            for unavailable_identity in ("OS did not provide the process birth",
                                         "OS did not provide the live executable path"):
                with patch(__name__ + ".agent_sample", return_value=(original, None)), \
                        patch(__name__ + ".process", side_effect=Hold(unavailable_identity)), \
                        patch.object(os, "kill", return_value=None) as liveness, \
                        patch(__name__ + ".w3_operation_sample") as acquire:
                    try:
                        repair_outage(run, record, lambda: None)
                    except Hold as error:
                        assert str(error) == unavailable_identity
                    else:
                        raise AssertionError("Unresolved identity received Repair outage credit")
                    liveness.assert_called_once_with(original["pid"], 0)
                    acquire.assert_not_called()

            peer = original["pid"]
            with patch(__name__ + ".agent_sample", return_value=(original, None)), \
                    patch(__name__ + ".repair_health_peer", side_effect=[peer, peer, None, None]), \
                    patch(__name__ + ".process", side_effect=Hold("OS did not provide the process birth")), \
                    patch.object(os, "kill", side_effect=ProcessLookupError) as liveness:
                completed = repair_outage(run, record, lambda: None)
            liveness.assert_called_once_with(peer, 0)
            assert completed["catalog_outage_verified"] and completed["catalog_custody_digest"] == custody

            def turn_over():
                nonlocal active
                active = repaired

            active = original
            with patch(__name__ + ".w3_operation_sample") as acquire:
                try:
                    capture("repair_unavailable", record, digest, manifest, arm_repair=turn_over)
                except Fail as error:
                    assert str(error) == "Armed agent changed before the catalog outage was verified"
                else:
                    raise AssertionError("A replacement agent received Repair outage credit")
                acquire.assert_not_called()

            for unavailable_agent, reason in (
                (None, "Agent was already unavailable before Repair observation"),
                ({**original, "omit_identity_field": "instance"}, "Missing observation field instance"),
            ):
                active = unavailable_agent
                alert = Mock()
                with patch(__name__ + ".w3_operation_sample") as acquire:
                    try:
                        capture("repair_unavailable", record, digest, manifest, arm_repair=alert)
                    except Hold as error:
                        assert str(error) == reason
                    else:
                        raise AssertionError("An unavailable agent armed the Repair observation")
                    acquire.assert_not_called()
                    alert.assert_not_called()

            active = repaired
            requests.clear()
            with patch.object(time, "monotonic", side_effect=[0, REPAIR_WINDOW_SECONDS]), \
                    patch(__name__ + ".w3_operation_sample") as acquire:
                try:
                    capture("repair_unavailable", record, digest, manifest, arm_repair=lambda: None)
                except Hold as error:
                    assert str(error) == "Missed the verified agent outage bracket"
                else:
                    raise AssertionError("A missed Repair outage bracket received custody credit")
            assert requests == [(op, None) for op in ("health", "health", "identify", "registration", "health")]
            acquire.assert_not_called()
            active = None

            def sample_during_recovery(catalog):
                nonlocal active
                assert requests == [("health", None)]
                active = repaired
                return sample_catalog(catalog)

            requests.clear()
            with patch(__name__ + ".w3_operation_sample", side_effect=sample_during_recovery):
                try:
                    capture("repair_unavailable", record, digest, manifest)
                except Hold as error:
                    assert str(error) == "Agent recovered during catalog custody sampling"
                else:
                    raise AssertionError("Recovery during sampling yielded outage custody")
            assert requests == [("health", None), ("health", None)]

            for incomplete in (Hold("Typed agent response unavailable"), TimeoutError(), ConnectionResetError(),
                               Fail("Typed health disagrees with the OS peer")):
                for probes in ([incomplete], [ConnectionRefusedError(), incomplete]):
                    with patch(__name__ + ".health", side_effect=probes) as probe, \
                            patch(__name__ + ".w3_operation_sample", wraps=sample_catalog) as acquire:
                        try:
                            capture("repair_unavailable", record, digest, manifest)
                        except Hold as error:
                            assert str(error) == "Agent Health could not establish the catalog outage"
                        else:
                            raise AssertionError("Incomplete Health yielded outage custody")
                    assert probe.call_count == len(probes) and acquire.call_count == len(probes) - 1

            active = repaired
            after = capture("repair", record, digest, manifest)["installed"]
            assert all(after["agent"][key] == repaired[key] for key in ("pid", "birth", "instance", "registration"))
            assert all(after[key] == stable[key] for key in ("history", "readiness", "operations", "operation_set"))
            assert after["catalog_custody_digest"] == custody
            catalog = support / "catalog"
            catalog.rename(support / "original-catalog")
            create_w3_catalog_fixture(catalog)
            active = None
            replacement_outage = capture("repair_unavailable", record, digest, manifest)["installed"]
            assert replacement_outage["catalog_outage_verified"] is True
            active = repaired
            replacement_sample = capture("repair", record, digest, manifest)["installed"]
            replacement_custody = replacement_sample["catalog_custody_digest"]
            assert replacement_custody == replacement_outage["catalog_custody_digest"] != custody
            assert all(replacement_sample[key] == after[key]
                       for key in ("history", "operations", "operation_set", "agent", "tmux"))
            return custody, replacement_custody


def _test_catalog_custody_grading(record, digest, captures, observations, original, replacement):
    captures = copy.deepcopy(captures)
    for event in CATALOG_CUSTODY_EVENTS:
        captures[event]["installed"]["catalog_custody_digest"] = original
    validate_events(record, digest, captures, observations)
    assert redact({"catalog_custody_digest": original}, digest) == {
        "catalog_custody_digest": token([digest, original]),
    }

    def rejects(changed, expected, reason):
        try:
            validate_events(record, digest, changed, observations)
        except expected as error:
            assert str(error) == reason
        else:
            raise AssertionError(f"Expected {expected.__name__}: {reason}")

    for event in CATALOG_CUSTODY_EVENTS:
        changed = copy.deepcopy(captures)
        sample = changed[event]["installed"]
        sample.pop("catalog_custody_digest")
        rejects(changed, Hold, "Missing observation field catalog_custody_digest")
        sample["catalog_custody_digest"] = "invalid"
        rejects(changed, Hold, "Private W3 catalog identity unavailable")

    changed = copy.deepcopy(captures)
    sample = changed["repair_unavailable"]["installed"]
    sample["catalog_custody_digest"] = replacement
    sample["app"]["process"]["birth"] += 1
    sample.pop("catalog_outage_verified")
    rejects(changed, Hold, "Missing observation field catalog_outage_verified")
    for incomplete in (False, 1):
        sample["catalog_outage_verified"] = incomplete
        rejects(changed, Hold, "Catalog custody outage window was not verified")

    for events in (("repair_unavailable",), ("repair",), REPAIR_EVENTS):
        changed = copy.deepcopy(captures)
        for event in events:
            changed[event]["installed"]["catalog_custody_digest"] = replacement
        rejects(changed, Fail, "Repair changed the original W3 catalog")


def _test_complete_grading(record, digest, captures, observations):
    def rejects(changed, expected, reason):
        try:
            validate_events(record, digest, changed, observations)
        except expected as error:
            assert reason in str(error), str(error)
        else:
            raise AssertionError(f"Expected {expected.__name__}: {reason}")

    def fresh_control(changed):
        return next(iter(changed["fresh_control"]["views"].values()))

    for location in ("authority", "control", "registry"):
        for key in ("cols", "rows", "revision"):
            changed = copy.deepcopy(captures)
            witness = fresh_control(changed)
            source = witness[location] if location != "registry" else witness["registry"]["control"]
            grid = source["committed"]
            (grid if key == "revision" else grid["size"]).pop(key)
            rejects(changed, Hold, f"Missing observation field {key}")
    for key in ("cols", "rows", "revision"):
        for missing in (True, False):
            changed = copy.deepcopy(captures)
            grid = fresh_control(changed)["registry"]["control"]["acknowledged_grid"]
            values = grid if key == "revision" else grid["size"]
            if missing:
                values.pop(key)
                rejects(changed, Hold, f"Missing observation field {key}")
            else:
                values[key] += 1
                rejects(changed, Fail, "Native grid acknowledgement is stale")
    changed = copy.deepcopy(captures)
    control = fresh_control(changed)["registry"]["control"]
    control["committed"]["size"]["rows"] += 1
    control["acknowledged_grid"] = {"revision": 1}
    rejects(changed, Hold, "Missing observation field size")

    changed = copy.deepcopy(captures)
    outage = changed["repair_unavailable"]["installed"]
    recovered = changed["repair"]["installed"]["agent"]
    outage["armed_agent"] = {**repair_identity(recovered), "birth": recovered["birth"] + 1,
                             "instance": str(uuid.uuid4())}
    validate_events(record, digest, changed, observations)
    outage["armed_agent"] = repair_identity(recovered)
    rejects(changed, Fail, "Repair did not produce a new agent process birth and instance")
    for key in ("registration", "pid", "birth", "instance"):
        outage["armed_agent"] = repair_identity(recovered)
        outage["armed_agent"].pop(key)
        rejects(changed, Hold, f"Missing observation field {key}")
    outage["armed_agent"] = None
    rejects(changed, Hold, "Missing observation field armed_agent")

    for event, leg in (("w1_open", "w1"), ("w1_open", "installed"),
                       ("claude_code_open", "installed"), ("codex_open", "installed")):
        changed = copy.deepcopy(captures)
        sample = changed[event][leg]
        original_claims = sample.pop("managed_inventory")
        rejects(changed, Hold, "Missing observation field managed_inventory")
        if original_claims:
            sample["managed_inventory"] = []
            rejects(changed, Hold, "Live managed inventory could not be reconciled")
        sample["managed_inventory"] = original_claims
        base = captures["w1_open"]["w1"]["managed_inventory"][0]
        extra = copy.deepcopy(base)
        extra.update(runtime_id=str(uuid.uuid4()), session_id=str(uuid.uuid4()),
                     operation_id=None, workspace_id=None, pane_id="%99", pane_pid=99)
        proof = extra.pop("proof")
        proof.update(generation=sample["tmux"]["generation"], session_id=extra["session_id"])
        proof["pane"].update(pane="%99", pid=99)
        original_claims.append(extra)
        rejects(changed, Hold, "Live managed inventory could not be reconciled")
        extra["proof"] = proof
        rejects(changed, Hold, "Live managed inventory could not be reconciled")
        proof["runtime_id"] = extra["runtime_id"]
        rejects(changed, Fail, "Independently verified extra live managed Runtime")
        if len(original_claims) > 1:
            # A known Runtime still needs the exact operation, Session and workspace.
            original_claims.pop()
            claim = original_claims[0]
            claim["operation_id"] = str(uuid.uuid4())
            rejects(changed, Fail, "Live managed inventory disagrees with the exact catalog launch")
            claim["operation_id"] = None
            rejects(changed, Hold, "Live managed inventory could not be reconciled")


def _test_managed_inventory_sampling(directory):
    catalog = directory / "inventory-catalog"
    db, _ = create_w3_catalog_fixture(catalog)
    key, op, workspace, session, runtime, nonce, generation = (str(uuid.uuid4()) for _ in range(7))
    server = {"pid": 42, "generation": token([42, 1, generation])}
    target = {"session": "$1", "window": "@1", "pane": "%1", "pid": 51}
    with closing(sqlite3.connect(db)) as connection, connection:
        connection.execute("INSERT INTO sessions VALUES (?, ?)", (session, workspace))
        connection.execute("INSERT INTO runtime_attempts VALUES (?, ?, ?, ?, ?)",
                           (runtime, session, "{}", json.dumps({"pid": 42, "start": 1, "token": generation}), nonce))
        connection.execute("INSERT INTO create_operations VALUES (?, ?, ?, ?, ?, ?)",
                           (key, op, "finished", json.dumps("codex"), runtime,
                            json.dumps({"Launched": {"identity": target}})))

    def inventory_row(runtime, session, pane, pid):
        return {"runtime_id": runtime, "session_id": session, "operation_id": op, "workspace_id": workspace,
                "pane_id": pane, "pane_pid": pid, "origin": "managed", "exited": False}

    def pane_listing(runtime, session, target, nonce):
        sid, wid, pane, pid = (target[name] for name in ("session", "window", "pane", "pid"))
        name = f"rs_{uuid.UUID(session).hex}_{uuid.UUID(runtime).hex}"
        return f"42|1|{generation}|{sid}|{wid}|{pane}|{pid}|0|{nonce}:{sid}:{wid}:{pane}:{pid}|{name}"

    original = inventory_row(runtime, session, "%1", 51)
    extra_runtime, extra_session = str(uuid.uuid4()), str(uuid.uuid4())
    extra = {**inventory_row(extra_runtime, extra_session, "%2", 52),
             "operation_id": None, "workspace_id": None}
    extra_target = {"session": "$2", "window": "@2", "pane": "%2", "pid": 52}
    panes = {"%1": pane_listing(runtime, session, target, nonce), "%2": ""}
    inventory = {"result": "runtimes", "runtimes": [original]}

    def tmux_reply(_, __, *args):
        return panes[args[3]] if args[0] == "display-message" else ""

    with patch(__name__ + ".installed_ipc", return_value=inventory), \
            patch(__name__ + ".tmux_command", side_effect=tmux_reply), \
            patch(__name__ + ".process", side_effect=lambda pid: (
                directory / "provider", {"pid": pid, "ppid": 42, "birth": 1, "path_digest": token(pid)},
            )):
        observed = operations(catalog, directory, directory / "tmux", server, agent={})
        assert observed["operations"][runtime]["catalog_pane"] == target
        assert observed["managed_inventory"][0]["proof"]["nonce"] == nonce
        inventory["runtimes"].append(extra)
        try:
            operations(catalog, directory, directory / "tmux", server, agent={})
        except Hold as error:
            assert str(error) == "Live managed inventory could not be reconciled to exact catalog launches"
        else:
            raise AssertionError("An uncorroborated extra claim disappeared from the inventory")
        panes["%2"] = pane_listing(extra_runtime, extra_session, extra_target, str(uuid.uuid4()))
        try:
            operations(catalog, directory, directory / "tmux", server, agent={})
        except Fail as error:
            assert str(error) == "Independently verified extra live managed Runtime"
        else:
            raise AssertionError("An independent extra Runtime received continuity credit")


def _test_history_grading(record, digest, captures, observations):
    def history_at(event):
        changed = copy.deepcopy(captures)
        return changed, changed[event]["installed"]

    def rejects(changed, expected, reason, gui_observations=observations):
        try:
            validate_events(record, digest, changed, gui_observations)
        except expected as error:
            assert str(error) == reason, str(error)
        else:
            raise AssertionError(f"Expected {expected.__name__}: {reason}")

    renamed = live_provider(captures["repair"]["installed"], "claude_code")["session"]
    peer = live_provider(captures["repair"]["installed"], "codex")["session"]
    validate_events(record, digest, captures, observations)
    for event, session in (("claude_code_open", peer), ("codex_open", renamed)):
        changed, sample = history_at(event)
        row = sample["history"][session]
        row["origin"] = "enrolled_w1"
        rejects(changed, Fail, "History origin differs from the original managed launch")
        for key in ("origin", "observation"):
            original = captures[event]["installed"]["history"][session][key]
            row.pop(key)
            rejects(changed, Hold, f"Missing observation field {key}")
            row[key] = original

    original_panes = captures["rename_relaunch"]["installed"]["lifecycle_panes"]
    changed, sample = history_at("rename_relaunch")
    sample["history"][renamed]["stop_operation"] = captures["stop"]["installed"]["history"][renamed]["stop_operation"]
    rejects(changed, Fail, "Renamed Runtime already had a Stop operation")
    sample["history"][renamed].update(stop_operation=None, observation="confirmed_exited")
    rejects(changed, Fail, "Renamed Runtime was no longer running before Stop")
    sample["history"][renamed]["observation"] = "running"
    live_provider(sample, "claude_code")["pane"].pop("birth")
    rejects(changed, Hold, "Missing observation field birth")

    for event, still_live in (("stop", original_panes[0]), ("natural_exit", original_panes[1])):
        changed, sample = history_at(event)
        sample["lifecycle_panes"].append(still_live)
        rejects(changed, Fail, "Exited Runtime still has a live managed pane")
        sample["lifecycle_panes"][-1] = {**still_live, "dead": True}
        validate_events(record, digest, changed, observations)
        sample["lifecycle_panes"][-1]["pid"] = None
        validate_events(record, digest, changed, observations)
        sample.pop("lifecycle_panes")
        rejects(changed, Hold, "Missing observation field lifecycle_panes")
        sample["tmux"].pop("generation")
        rejects(changed, Hold, "Missing observation field generation")

    for event in ("claude_code_open", "codex_open", "repair"):
        changed, sample = history_at(event)
        sample.pop("history")
        rejects(changed, Hold, "Missing observation field history")

    for event in ("claude_code_open", "codex_open", "repair", "natural_exit"):
        for session in (renamed, peer):
            changed, sample = history_at(event)
            competing = {**sample["history"][session], "origin": "legacy_managed"}
            sample["history"][str(uuid.uuid4())] = competing
            rejects(changed, Fail, "Competing Session claims the original History Runtime")
            competing["runtime_id"] = "unresolved"
            rejects(changed, Hold, "Invalid observation field runtime_id")
            competing.pop("runtime_id")
            rejects(changed, Hold, "Missing observation field runtime_id")
        changed, sample = history_at(event)
        rows = sample["history"]
        rows[str(uuid.uuid4())] = {**rows[renamed], "origin": "legacy_managed"}
        for key in ("operation_id", "workspace_id"):
            original = rows[peer].pop(key)
            rejects(changed, Hold, f"Missing observation field {key}")
            rows[peer][key] = "unresolved"
            rejects(changed, Hold, f"Invalid observation field {key}")
            rows[peer][key] = original

    for event, session in (("claude_code_open", peer), ("codex_open", renamed), ("repair", peer)):
        changed, sample = history_at(event)
        sample["history"].pop(session)
        rejects(changed, Fail, "Durable Session history row is absent")
    changed, sample = history_at("repair")
    sample["history"][str(uuid.uuid4())] = sample["history"].pop(peer)
    rejects(changed, Fail, "Durable Session history row is absent")
    for event, session in (("claude_code_open", renamed), ("claude_code_open", peer), ("codex_open", peer),
                           ("codex_open", renamed), ("repair", renamed), ("repair", peer)):
        for key, replacement, reason in (
            ("provider", "codex" if session == renamed else "claude_code",
             "History provider differs from the original launch"),
            ("workspace_id", str(uuid.uuid4()), "History workspace differs from the original launch"),
        ):
            changed, sample = history_at(event)
            observed = sample["history"][session]
            observed[key] = replacement
            rejects(changed, Fail, reason)
            observed[key] = None
            rejects(changed, Hold, f"Missing observation field {key}")
            observed.pop(key)
            rejects(changed, Hold, f"Missing observation field {key}")

    for event in ("rename", "rename_relaunch", "stop", "natural_exit"):
        for key, replacement in (("title_digest", token("collateral title")), ("title_revision", 1)):
            changed, sample = history_at(event)
            observed = sample["history"][peer]
            observed[key] = replacement
            rejects(changed, Fail, f"Peer title or revision changed from Repair at {event}")
            observed.pop(key)
            rejects(changed, Hold, f"Missing observation field {key}")

    for key, replacement in (("runtime_id", str(uuid.uuid4())), ("operation_id", str(uuid.uuid4())),
                             ("origin", "enrolled_w1"), ("title_digest", token("replacement")),
                             ("title_revision", 1), ("observation", "confirmed_exited")):
        changed, sample = history_at("repair")
        sample["history"][peer][key] = replacement
        reason = {
            "runtime_id": "History points to a different Runtime or operation",
            "operation_id": "History points to a different Runtime or operation",
            "origin": "History origin differs from the original managed launch",
        }.get(key, "Repair did not preserve the original running codex History row")
        rejects(changed, Fail, reason)
    changed, sample = history_at("repair")
    sample["history"][peer].pop("title_revision")
    rejects(changed, Hold, "Missing observation field title_revision")

    original = live_provider(captures["w1_open"]["w1"])["session"]
    for event, session, wrong_state, reason in (
        ("w1_open", original, "confirmed_exited",
         "W1 history did not corroborate the original peer and refusal"),
        ("claude_code_open", renamed, "confirmed_exited",
         "Durable history Open did not confirm a running Runtime"),
        ("claude_code_open", peer, "confirmed_exited", "Durable history Open did not confirm a running Runtime"),
        ("codex_open", peer, "confirmed_exited", "Durable history Open did not confirm a running Runtime"),
        ("codex_open", renamed, "confirmed_exited",
         "Durable history Open did not confirm a running Runtime"),
        ("repair", peer, "confirmed_exited", "Repair did not preserve the original running codex History row"),
        ("stop", renamed, "running", "Typed history did not confirm the exact stopped Runtime"),
        ("stop", peer, "confirmed_exited", "Stop did not preserve the running peer in History"),
        ("natural_exit", renamed, "running", "Natural exit or retained Stop history was not confirmed"),
        ("natural_exit", peer, "running", "Natural exit or retained Stop history was not confirmed"),
    ):
        changed, sample = history_at(event)
        sample["history"][session]["observation"] = "unavailable"
        rejects(changed, Hold, "Required History liveness unavailable")
        sample["history"][session]["observation"] = wrong_state
        rejects(changed, Fail, reason)

    for event in ("stop", "natural_exit"):
        for key in ("session_id", "runtime_id", "mutation_id"):
            changed, sample = history_at(event)
            operation = sample["history"][renamed]["stop_operation"]["operation"]
            operation[key] = (str(uuid.UUID(int=0)) if key == "mutation_id" and event == "stop"
                              else str(uuid.uuid4()))
            reason = ("Retained Stop mutation changed" if key == "mutation_id" and event == "natural_exit"
                      else "Typed Stop does not identify the exact Session, Runtime and mutation")
            rejects(changed, Fail, reason)
            operation.pop(key)
            rejects(changed, Hold, f"Missing observation field {key}")
        changed, sample = history_at(event)
        sample["history"][renamed].pop("stop_operation")
        rejects(changed, Hold, "Missing observation field stop_operation")
        sample["history"][renamed]["stop_operation"] = None
        rejects(changed, Fail, "Typed History has no Stop operation")

    changed, sample = history_at("stop")
    running_peer = sample["history"][peer]
    peer_stop = {"status": "stopped", "operation": {
        "session_id": peer, "runtime_id": running_peer["runtime_id"], "mutation_id": str(uuid.uuid4()),
    }}
    running_peer["stop_operation"] = peer_stop
    rejects(changed, Fail, "Running peer had a Stop operation at the selected Stop")
    peer_stop["status"] = "unconfirmed"
    rejects(changed, Fail, "Running peer had a Stop operation at the selected Stop")
    for journal, keys in ((peer_stop, ("status", "operation")),
                          (peer_stop["operation"], ("session_id", "runtime_id", "mutation_id"))):
        for key in keys:
            original_value = journal.pop(key)
            rejects(changed, Hold, f"Missing observation field {key}")
            journal[key] = False
            rejects(changed, Hold, f"Invalid observation field {key}")
            journal[key] = original_value
    peer_stop["operation"]["mutation_id"] = "unresolved"
    rejects(changed, Hold, "Invalid observation field mutation_id")
    running_peer.pop("stop_operation")
    rejects(changed, Hold, "Missing observation field stop_operation")

    changed, sample = history_at("w1_refusal")
    sample["history"][original]["observation"] = "running"
    rejects(changed, Fail, "W1 history did not corroborate the original peer and refusal")
    refusal = sample["history"][original]
    refusal["observation"] = "unavailable"
    refusal["original_owner"] = captures["w1_open"]["installed"]["history"][original]["original_owner"]
    rejects(changed, Fail, "Unavailable W1 History retained an original owner")
    refusal.pop("original_owner")
    rejects(changed, Hold, "Missing observation field original_owner")

    for event in ("setup", "w1_open", "w1_refusal"):
        changed, sample = history_at(event)
        row = sample["history"][original]
        for key, invalid, replacement in (
            ("provider", False, "claude_code"),
            ("workspace_id", "", str(uuid.uuid4())),
            ("source_id", "", str(uuid.uuid4())),
        ):
            expected = row.pop(key)
            rejects(changed, Hold, f"Missing observation field {key}")
            row[key] = invalid
            rejects(changed, Hold, f"Invalid observation field {key}")
            row[key] = replacement
            reason = ("Original W1 owner differs from the observed source, operation or pane"
                      if event == "setup" and key == "source_id"
                      else "W1 History provider, workspace or source differs from the enrolled launch")
            rejects(changed, Fail, reason)
            row[key] = expected

    changed, sample = history_at("w1_open")
    row = sample["history"][original]
    owner = row.pop("original_owner")
    rejects(changed, Hold, "Missing observation field original_owner")
    row["original_owner"] = None
    rejects(changed, Hold, "Missing observation field original_owner")
    row["original_owner"] = owner
    for key, expected in list(owner.items()):
        owner.pop(key)
        rejects(changed, Hold, f"Missing observation field {key}")
        owner[key] = False
        rejects(changed, Hold, f"Invalid observation field {key}")
        replacement = {"agent_pid": 43, "pane_pid": 999, "pane_id": "%999"}.get(key, str(uuid.uuid4()))
        owner[key] = replacement
        rejects(changed, Fail, "Original W1 owner differs from the observed source, operation or pane")
        owner[key] = expected
    validate_events(record, digest, changed, observations)
    substituted_source = str(uuid.uuid4())
    row["source_id"] = owner["source_id"] = substituted_source
    changed["w1_refusal"]["installed"]["history"][original]["source_id"] = substituted_source
    rejects(changed, Fail, "W1 History provider, workspace or source differs from the enrolled launch")

    for key in DIAGNOSTICS:
        incomplete = copy.deepcopy(observations)
        diagnostics = incomplete["events"]["w1_open"]["diagnostics"]
        diagnostics.pop(key)
        rejects(captures, Hold, f"Missing observation field {key}", incomplete)
        diagnostics[key] = False
        rejects(captures, Hold, f"Invalid observation field {key}", incomplete)
        diagnostics[key] = "contradictory"
        rejects(captures, Fail, "W1 diagnostics did not match the observed session", incomplete)
    incomplete = copy.deepcopy(observations)
    incomplete["events"]["w1_open"]["diagnostics"] = "unavailable"
    rejects(captures, Hold, "Invalid observation field diagnostics", incomplete)

    for event in ("setup", "before_quit", "relaunch"):
        for key in ("result", *PROVIDERS):
            changed, sample = history_at(event)
            readiness = sample["readiness"]
            readiness.pop(key)
            rejects(changed, Hold, f"Missing observation field {key}")
            readiness[key] = False
            rejects(changed, Hold, f"Invalid observation field {key}")
            readiness[key] = "blocked" if key == "result" else "missing"
            rejects(changed, Fail, "Typed provider readiness did not confirm both providers")

    for event in ("before_quit", "relaunch", "fresh_control", "claude_code_open", "codex_open"):
        changed, sample = history_at(event)
        versions = sample.pop("provider_versions")
        rejects(changed, Hold, "Missing observation field provider_versions")
        sample["provider_versions"] = versions
        for name in PROVIDERS:
            version = versions.pop(name)
            rejects(changed, Hold, f"Missing observation field {name}")
            versions[name] = False
            rejects(changed, Hold, f"Invalid observation field {name}")
            versions[name] = "unknown"
            rejects(changed, Hold, f"Provider version witness unavailable for {name}")
            versions[name] = version
        versions["codex"] = "9.9.9"
        rejects(changed, Fail, "Dedicated tmux or provider versions changed across relaunch and Open")

    changed, sample = history_at("claude_code_open")
    live_provider(sample, "codex").pop("pane")
    sample["provider_versions"].pop("codex")
    rejects(changed, Hold, "Missing observation field codex")

    for event in ("stop", "natural_exit"):
        changed, sample = history_at(event)
        sample["history"].pop(peer)
        rejects(changed, Fail, "Durable Session history row is absent")
        changed, sample = history_at(event)
        sample["history"][renamed].pop("title_digest")
        rejects(changed, Hold, "Missing observation field title_digest")
        for display_name in ("replacement title", None):
            changed, sample = history_at(event)
            sample["history"][renamed]["title_digest"] = token(display_name)
            rejects(changed, Fail, f"Renamed title did not persist at {event}")


def _test_provider_collection(directory):
    root = directory / "providers"
    package = root / "@openai/codex"
    wrapper = package / "bin/codex.js"
    codex = package / "vendor/aarch64-apple-darwin/bin/codex"
    claude_wrapper = root / "@anthropic-ai/claude-code/cli.js"
    claude, node = root / "claude", root / "node"
    for path in (wrapper, codex, claude_wrapper, claude, node):
        path.parent.mkdir(parents=True, exist_ok=True)
        header = b"#!/usr/bin/env node\n// " if path.suffix == ".js" else b"\xcf\xfa\xed\xfe"
        path.write_bytes(header + path.name.encode())
        path.chmod(0o700)
    (package / "package.json").write_text('{"name":"@openai/codex"}')
    claude_wrapper.with_name("package.json").write_text('{"name":"@anthropic-ai/claude-code"}')
    birth = time.time_ns() // 1000 + 1_000_000
    pane = {"pid": 51, "birth": birth, "ppid": 10, "path_digest": token("pane")}
    child = {**pane, "pid": 52, "ppid": 51, "path_digest": token("child")}
    versions = {claude: "1.2.3 (Claude Code)", codex: "codex-cli 1.2.3", wrapper: "codex-cli 1.2.3"}
    versions[claude_wrapper] = versions[claude]

    def policy(path):
        metadata = path.stat()
        return {"executable": str(path), "executable_identity": [metadata.st_dev, metadata.st_ino],
                "path": str(root)}

    def version(argv, *, env, cwd, text, timeout):
        assert argv[1:] == ["--version"] and env["PATH"] == str(root)
        return versions[argv[0]]

    processes = {51: (claude, pane), 52: (codex, child)}

    def observe(prepared):
        path, identity = processes[51]
        pane_witness = {**identity, "session": "$1", "window": "@2", "pane": "%3"}
        return observe_provider(policy(prepared), {}, path, pane_witness)

    with patch(__name__ + ".process", side_effect=processes.__getitem__), \
            patch(__name__ + ".subprocess.check_output", side_effect=version), \
            patch(__name__ + ".wrapper_script", return_value=wrapper) as script, \
            patch(__name__ + ".command", return_value="52 51") as children:
        native = observe(claude)
        assert (native["provider"], native["version"]) == ("claude_code", "1.2.3")
        processes[51] = node, pane
        script.return_value = claude_wrapper
        wrapped = observe(claude_wrapper)
        assert (wrapped["provider"], wrapped["version"]) == ("claude_code", "1.2.3")
        assert wrapped["executable_sha256"] == sha256(claude_wrapper)
        script.return_value = wrapper
        for observed in (codex, node):
            processes[51] = observed, pane
            wrapped = observe(wrapper)
            assert (wrapped["provider"], wrapped["version"]) == ("codex", "1.2.3")
            assert wrapped["prepared_sha256"] == sha256(wrapper)
            assert wrapped["executable_sha256"] == sha256(codex)
        for prepared, observed, argv, listing, displayed, expected in (
            (claude, codex, wrapper, "52 51", versions[wrapper], Fail),
            (wrapper, node, wrapper.with_name("other.js"), "52 51", versions[wrapper], Fail),
            (wrapper, node, wrapper, "", versions[wrapper], Hold),
            (wrapper, node, wrapper, "52 51", "1.2.3", Hold),
            (wrapper, node, wrapper, "52 51", "2.0.0 (Claude Code)", Fail),
        ):
            processes[51] = observed, pane
            script.return_value = argv
            children.return_value = listing
            versions[wrapper] = displayed
            try:
                observe(prepared)
            except expected:
                continue
            raise AssertionError(f"Expected {expected.__name__} for provider capture {prepared.name}")


def _test_collector_provenance(directory, producer_path, record, digest, captures, observations):
    final = captures["natural_exit"]["installed"]
    load_private = load
    observations_path = directory / "observations.json"
    write_private(observations_path, observations)
    substituted = copy.deepcopy(captures)
    setup_process = captures["setup"]["installed"]["app"]["process"]
    substituted["setup"]["installed"]["app"]["process"]["pid"] = setup_process["pid"] + 1000
    validate_events(record, digest, substituted, observations)
    for event, evidence in substituted.items():
        write_private(directory / f"{event}.json", evidence)

    requests, paths = [], []
    for event in EVENTS:
        source = directory / "w1-source.json" if event in W1_EVENTS or event in REPAIR_EVENTS else None
        status = directory / f"{event}-status.json" if "views" in captures[event] else None
        paths.append((source, status))
        request = {"event": event}
        if source:
            request["w1_source"] = str(source)
        if status:
            request["terminal_status"] = str(status)
        requests.append(json.dumps(request) + "\n")

    def run(name, exit_code, *, lines=requests, samples=captures, live=final, controlled=True):
        report_path = directory / f"{name}-report.json"
        argv = ["collector", "--report", str(report_path), "--observations", str(observations_path),
                "--build-record", str(producer_path), "--build-record-sha256", digest]
        if controlled:
            argv.append("--collect-run")
        def capture_response(event, *args, arm_repair=None, **kwargs):
            if arm_repair is not None:
                assert event == "repair_unavailable"
                arm_repair()
            if capture_live.call_count > len(EVENTS):
                return {"installed": live}
            return samples[event]

        def read_expectations(path):
            assert capture_live.call_count == len(EVENTS)
            return load_private(path)

        with patch.object(sys, "argv", argv), patch.object(sys, "stdin", io.StringIO("".join(lines))), \
                patch.object(sys, "stderr", io.StringIO()) as prompts, redirect_stdout(io.StringIO()) as output, \
                patch(__name__ + ".load", side_effect=read_expectations) as read, \
                patch(__name__ + ".capture", side_effect=capture_response) as capture_live:
            assert main() == exit_code, name
        report = load(report_path)
        assert report["outcome"] == {0: "PASS", 1: "FAIL", 2: "HOLD"}[exit_code]
        assert f"W3 installed evidence: {report['outcome']}" in output.getvalue().splitlines()
        assert report_path.stat().st_mode & 0o777 == 0o600
        if exit_code:
            assert report["events"] is None and report["lifecycle"] is None
        return report, capture_live, read, prompts.getvalue()

    report, capture_live, read, _ = run("standalone", 2, controlled=False, samples=substituted)
    assert report["hold"] == ["Missing collector-owned lifecycle capture; start --collect-run"]
    capture_live.assert_not_called()
    read.assert_not_called()

    report, capture_live, read, prompts = run("ordered", 0)
    assert [entry["event"] for entry in report["events"]] == list(EVENTS)
    assert report["events"][1]["installed"]["app"]["process"]["pid"] == token([digest, setup_process["pid"]])
    run_id = prompts.splitlines()[0].split()[-1]
    assert identifier(run_id) and run_id != record["run_id"]
    assert {entry["collector_run_id"] for entry in report["events"]} == {token([digest, run_id])}
    assert [line for line in prompts.splitlines() if line.startswith("Next event:")] == [
        f"Next event: {event}" for event in EVENTS
    ]
    assert prompts.index("Next event: repair_unavailable") < prompts.index("Repair observation armed") < \
        prompts.index("Next event: repair\n")
    assert [call.args for call in capture_live.call_args_list] == [
        (event, record, digest, source, status) for event, (source, status) in zip(EVENTS, paths)
    ] + [("natural_exit", record, digest, None)]
    for call in capture_live.call_args_list:
        assert call.kwargs["record_path"] == producer_path
        assert ("arm_repair" in call.kwargs) == (call.args[0] == "repair_unavailable")
    read.assert_called_once_with(observations_path)

    changed = copy.deepcopy(captures)
    w1_open = changed["w1_open"]["installed"]
    readiness = w1_open.pop("readiness")
    report, _, _, _ = run("w1-open-missing-readiness", 2, samples=changed)
    assert report["hold"] == ["Missing observation field readiness"]
    w1_open["readiness"] = readiness
    for key in ("result", *PROVIDERS):
        original = readiness.pop(key)
        report, _, _, _ = run(f"w1-open-incomplete-readiness-{key}", 2, samples=changed)
        assert report["hold"] == [f"Missing observation field {key}"]
        readiness[key] = False
        report, _, _, _ = run(f"w1-open-invalid-readiness-{key}", 2, samples=changed)
        assert report["hold"] == [f"Invalid observation field {key}"]
        readiness[key] = "missing" if key != "result" else "history"
        report, _, _, _ = run(f"w1-open-contradictory-readiness-{key}", 1, samples=changed)
        assert report["fail"] == ["Typed provider readiness disagrees with the W1 Open GUI diagnostics"]
        readiness[key] = original

    changed = copy.deepcopy(captures)
    both = changed["codex_create"]["installed"]
    claude_cli, codex_cli = (live_provider(both, provider)["provider_cli"] for provider in PROVIDERS)
    claude_cli["provider"], codex_cli["provider"] = "codex", "claude_code"
    report, _, _, _ = run("swapped-providers", 1, samples=changed)
    assert report["fail"] == ["Live CLI identity disagrees with the codex launch profile"]
    claude_cli["provider"], codex_cli["provider"] = PROVIDERS
    for key in ("prepared_file", "executable_file", "executable_sha256"):
        original = codex_cli[key]
        codex_cli[key] = claude_cli[key]
        report, _, _, _ = run(f"shared-provider-{key}", 1, samples=changed)
        assert report["fail"] == ["Provider profiles resolved to the same executable"]
        codex_cli[key] = original
    for name in PROVIDERS:
        changed = copy.deepcopy(captures)
        provider = live_provider(changed[name + "_create"]["installed"], name)
        cli = provider.pop("provider_cli")
        report, _, _, _ = run(f"missing-cli-{name}", 2, samples=changed)
        assert report["hold"] == ["Missing observation field provider_cli"]
        provider["provider_cli"] = cli
        cli.pop("version")
        report, _, _, _ = run(f"missing-cli-version-{name}", 2, samples=changed)
        assert report["hold"] == ["Missing observation field version"]
        cli["version"] = "1.2.3"
        cli["pane_process"] = token("other pane process")
        report, _, _, _ = run(f"wrong-cli-pane-{name}", 1, samples=changed)
        assert report["fail"] == ["Provider CLI witness belongs to a different pane process"]
        for key in ("pid", "birth", "path_digest"):
            original = provider["pane"].pop(key)
            report, _, _, _ = run(f"missing-cli-pane-{name}-{key}", 2, samples=changed)
            assert report["hold"] == [f"Missing observation field {key}"]
            provider["pane"][key] = False
            report, _, _, _ = run(f"invalid-cli-pane-{name}-{key}", 2, samples=changed)
            assert report["hold"] == ["Provider pane process identity unavailable"]
            provider["pane"][key] = original

    for event in CATALOG_CUSTODY_EVENTS:
        for key in ("process", "pid", "birth"):
            changed = copy.deepcopy(captures)
            app = changed[event]["installed"]["app"]
            (app if key == "process" else app["process"]).pop(key)
            report, _, _, _ = run(f"{event}-missing-app-{key}", 2, samples=changed)
            assert report["hold"] == [f"Missing observation field {key}"]
    for fields in (("pid", "birth"), ("birth",), ("pid",)):
        for events in ((REPAIR_EVENTS[0],), (REPAIR_EVENTS[1],), REPAIR_EVENTS):
            changed = copy.deepcopy(captures)
            for event in events:
                app = changed[event]["installed"]["app"]["process"]
                for key in fields:
                    app[key] += 1000
            report, _, _, _ = run(f"app-turnover-{'-'.join((*fields, *events))}", 1, samples=changed)
            assert report["fail"] == ["Installed app process changed during agent-only Repair"]

    for event in ("relaunch", "repair"):
        changed = copy.deepcopy(captures)
        row = live_provider(changed[event]["installed"], "claude_code")
        for owner, key, successor in ((row, "target_generation", str(uuid.uuid4())),
                                      (row["pane"], "birth", row["pane"]["birth"] + 1)):
            original = owner.pop(key)
            report, _, _, _ = run(f"{event}-missing-runtime-{key}", 2, samples=changed)
            assert report["hold"] == [f"Missing observation field {key}"]
            owner[key] = False
            report, _, _, _ = run(f"{event}-invalid-runtime-{key}", 2, samples=changed)
            assert report["hold"] == [f"Invalid observation field {key}"]
            owner[key] = successor
            report, _, _, _ = run(f"{event}-changed-runtime-{key}", 1, samples=changed)
            assert report["fail"] == ["Managed operation or live Runtime witness changed"]
            owner[key] = original

    changed = copy.deepcopy(captures)
    app = changed["claude_code_open"]["installed"]["app"]["process"]
    original = app.pop("birth")
    report, _, _, _ = run("provider-open-missing-app-birth", 2, samples=changed)
    assert report["hold"] == ["Missing observation field birth"]
    app["birth"] = original + 1
    report, _, _, _ = run("provider-open-substituted-app-birth", 1, samples=changed)
    assert report["fail"] == ["Provider history Open did not occur in the observed relaunch"]

    for event, provider in (("claude_code_open", "codex"), ("codex_open", "claude_code")):
        changed = copy.deepcopy(captures)
        installed = changed[event]["installed"]
        session = live_provider(installed, provider)["session"]
        row = installed["history"][session]
        row["observation"] = "confirmed_exited"
        report, _, _, _ = run(f"{event}-peer-exited", 1, samples=changed)
        assert report["fail"] == ["Durable history Open did not confirm a running Runtime"]
        row["observation"] = "unavailable"
        report, _, _, _ = run(f"{event}-peer-unavailable", 2, samples=changed)
        assert report["hold"] == ["Required History liveness unavailable"]

    for name, lines, count in (
        ("interrupted", requests[:-1], len(EVENTS) - 1),
        ("reordered", [requests[1], requests[0]], 0),
        ("duplicated", [requests[0], requests[0]], 1),
        ("duplicate-field", [requests[0], '{"event":"w1_launch","event":"setup"}\n'], 1),
        ("trailing-duplicate", requests + [requests[-1]], len(EVENTS)),
        ("substituted", [requests[0], json.dumps(substituted["setup"]) + "\n"], 1),
    ):
        report, capture_live, read, _ = run(name, 2, lines=lines)
        assert report["hold"] and capture_live.call_count == count
        read.assert_not_called()

    changed = copy.deepcopy(captures)
    changed["setup"]["installed"]["run_length"] = 81
    report, capture_live, read, _ = run("contradiction", 1, samples=changed)
    assert report["fail"] == ["Installed layout or artifact mismatch at setup"]
    assert capture_live.call_count == len(EVENTS)
    read.assert_called_once_with(observations_path)

    changed = copy.deepcopy(captures)
    refusal = changed["w1_refusal"]["installed"]
    refusal["client_count"] = 1
    report, _, _, _ = run("w3-client-on-w1-refusal", 1, samples=changed)
    assert report["fail"] == ["Unavailable W1 Open attached a W3 tmux client"]
    refusal.pop("client_count")
    report, _, _, _ = run("missing-w3-client-count", 2, samples=changed)
    assert report["hold"] == ["Missing observation field client_count"]

    changed = copy.deepcopy(captures)
    pre_quit = changed["before_quit"]
    installed = pre_quit["installed"]
    selected = live_provider(installed, "codex")
    other = live_provider(installed, "claude_code")
    other["clients"] = selected["clients"]
    selected["clients"] = []
    witness = pre_quit["views"].pop(selected["runtime"])
    witness["terminal"].update(view_id=observations["events"]["before_quit"]["views"]["claude_code"],
                               target=native_target(other))
    witness["registry"]["terminal"] = copy.deepcopy(witness["terminal"])
    witness["saved_tabs"]["active"] = other["session"]
    pre_quit["views"][other["runtime"]] = witness
    report, _, _, _ = run("wrong-pre-quit-runtime", 1, samples=changed)
    assert report["fail"] == ["Pre-quit native View witnessed a different Runtime"]
    witness.pop("registry")
    report, _, _, _ = run("missing-pre-quit-registry", 2, samples=changed)
    assert report["hold"] == ["Missing observation field registry"]
    pre_quit["views"].clear()
    report, _, _, _ = run("missing-pre-quit-view", 2, samples=changed)
    assert report["hold"] == ["Missing native View binding"]

    peer = live_provider(captures["repair"]["installed"], "codex")["session"]
    changed = copy.deepcopy(captures)
    for event in ("rename", "rename_relaunch", "stop", "natural_exit"):
        changed[event]["installed"]["history"][peer].update(
            title_digest=token("collateral title"), title_revision=1)
    changed_final = changed["natural_exit"]["installed"]
    report, capture_live, _, _ = run("collateral-peer-rename", 1, samples=changed, live=changed_final)
    assert report["fail"] == ["Peer title or revision changed from Repair at rename"]
    assert capture_live.call_count == len(EVENTS)

    changed_live = copy.deepcopy(changed_final)
    report, capture_live, _, _ = run("changed-live-peer-title", 1, live=changed_live)
    assert report["fail"] == ["Live peer title or revision changed from Repair"]
    assert capture_live.call_count == len(EVENTS) + 1
    for key in ("title_digest", "title_revision", "provider", "workspace_id", "origin"):
        changed_live = copy.deepcopy(final)
        changed_live["history"][peer].pop(key)
        report, _, _, _ = run(f"missing-live-peer-{key}", 2, live=changed_live)
        assert report["hold"] == [f"Missing observation field {key}"]
    for key, value, reason in (
        ("provider", "claude_code", "History provider differs from the original launch"),
        ("workspace_id", str(uuid.uuid4()), "History workspace differs from the original launch"),
        ("origin", "enrolled_w1", "History origin differs from the original managed launch"),
    ):
        changed_live = copy.deepcopy(final)
        changed_live["history"][peer][key] = value
        report, _, _, _ = run(f"changed-live-peer-{key}", 1, live=changed_live)
        assert report["fail"] == [reason]

    for key in ("result", *PROVIDERS):
        changed_live = copy.deepcopy(final)
        changed_live["readiness"].pop(key)
        report, _, _, _ = run(f"live-missing-readiness-{key}", 2, live=changed_live)
        assert report["hold"] == [f"Missing observation field {key}"]
    for key in ("readiness", "provider_versions"):
        changed_live = copy.deepcopy(final)
        changed_live.pop(key)
        report, _, _, _ = run(f"live-missing-{key}", 2, live=changed_live)
        assert report["hold"] == [f"Missing observation field {key}"]
    changed_live = copy.deepcopy(final)
    changed_live["readiness"]["codex"] = "missing"
    report, _, _, _ = run("live-changed-readiness", 1, live=changed_live)
    assert report["fail"] == ["Current installed app, service or final history differs from the final capture"]

    for row in final["operations"].values():
        changed_live = copy.deepcopy(final)
        competing = {**changed_live["history"][row["session"]], "origin": "legacy_managed"}
        changed_live["history"][str(uuid.uuid4())] = competing
        report, _, _, _ = run(f"live-competing-{row['provider']}", 1, live=changed_live)
        assert report["fail"] == ["Competing Session claims the original History Runtime"]
        competing.pop("runtime_id")
        report, _, _, _ = run(f"live-incomplete-{row['provider']}", 2, live=changed_live)
        assert report["hold"] == ["Missing observation field runtime_id"]

    for row in final["operations"].values():
        for state, exit_code, outcome, reason in (
            ("unavailable", 2, "hold", "Required History liveness unavailable"),
            ("running", 1, "fail", "Current installed app, service or final history differs from the final capture"),
        ):
            changed = copy.deepcopy(final)
            changed["history"][row["session"]]["observation"] = state
            report, capture_live, _, _ = run(f"{row['session']}-{state}", exit_code, live=changed)
            assert report[outcome] == [reason]
            assert capture_live.call_count == len(EVENTS) + 1

    renamed = live_provider(captures["repair"]["installed"], "claude_code")["session"]
    changed = copy.deepcopy(final)
    operation = changed["history"][renamed]["stop_operation"]["operation"]
    operation["mutation_id"] = str(uuid.uuid4())
    report, _, _, _ = run("changed-live-stop", 1, live=changed)
    assert report["fail"] == ["Live Stop mutation changed"]
    operation.pop("mutation_id")
    report, _, _, _ = run("missing-live-stop", 2, live=changed)
    assert report["hold"] == ["Missing observation field mutation_id"]

    changed = copy.deepcopy(captures)
    running_peer = changed["stop"]["installed"]["history"][peer]
    running_peer["stop_operation"] = {"status": "unconfirmed", "operation": {
        "session_id": peer, "runtime_id": running_peer["runtime_id"], "mutation_id": str(uuid.uuid4()),
    }}
    report, capture_live, _, _ = run("peer-stop-only-at-selected-stop", 1, samples=changed)
    assert report["fail"] == ["Running peer had a Stop operation at the selected Stop"]
    assert capture_live.call_count == len(EVENTS)
    running_peer["stop_operation"]["operation"].pop("mutation_id")
    report, _, _, _ = run("incomplete-peer-stop-at-selected-stop", 2, samples=changed)
    assert report["hold"] == ["Missing observation field mutation_id"]

    changed_live = copy.deepcopy(final)
    changed_live["history"][renamed]["stop_operation"]["operation"]["mutation_id"] = str(uuid.uuid4())
    changed_live["history"][peer].pop("stop_operation")
    report, _, _, _ = run("incomplete-live-peer-stop", 2, live=changed_live)
    assert report["hold"] == ["Missing observation field stop_operation"]

    changed = copy.deepcopy(final)
    original_panes = captures["rename_relaunch"]["installed"]["lifecycle_panes"]
    changed["lifecycle_panes"] = [original_panes[1]]
    report, _, _, _ = run("live-pane-omitted-by-inventory", 1, live=changed)
    assert report["fail"] == ["Exited Runtime still has a live managed pane"]
    changed.pop("lifecycle_panes")
    report, _, _, _ = run("missing-live-pane-corroboration", 2, live=changed)
    assert report["hold"] == ["Missing observation field lifecycle_panes"]

    observations_path.unlink()
    report, capture_live, read, _ = run("missing-expectations", 2)
    assert report["hold"] == ["Private input or live macOS witness unavailable (intake)"]
    assert capture_live.call_count == len(EVENTS)
    read.assert_called_once_with(observations_path)


def self_test():
    record, digest, captures, observations = fixture()
    validate_producer(record)
    legacy = {key: value for key, value in record.items() if key != "observers"}
    try:
        validate_producer(legacy)
    except Hold:
        pass
    else:
        raise AssertionError("Accepted a producer without an independent observer artifact")
    with tempfile.TemporaryDirectory(prefix="rs-w3-evidence-fixture-") as directory:
        directory = Path(directory).resolve()
        path = directory / "producer.json"
        expected = write_private(path, record)
        assert expected == digest and producer(path, expected) == record
        try:
            producer(path, "0" * 64)
        except Fail:
            pass
        else:
            raise AssertionError("Accepted an unbound producer record")
        with patch(__name__ + ".bundle_identity", return_value=record["bundle"]) as observe:
            assert installed_bundle(record) == record["bundle"]
            observe.assert_called_once_with(APP_PATH)
        changed_bundle = {**record["bundle"], "binary_sha256": "0" * 64}
        with patch(__name__ + ".bundle_identity", return_value=changed_bundle):
            try:
                installed_bundle(record)
            except Fail:
                pass
            else:
                raise AssertionError("Accepted a different installed bundle during preflight")
        tmux = directory / "tmux"
        tmux.write_bytes(b"fixture executable")
        birth = tmux.stat().st_ctime_ns // 1000
        assert executable_witness(tmux, {"birth": birth + 1})[:2] == (
            tmux.stat().st_dev, tmux.stat().st_ino,
        )
        try:
            executable_witness(tmux, {"birth": birth - 1})
        except Fail:
            pass
        else:
            raise AssertionError("Accepted an executable changed after process start")
        launcher = directory / "tmux-link"
        launcher.symlink_to(tmux)
        db = directory / "catalog.sqlite3"
        with closing(sqlite3.connect(db)) as connection:
            connection.execute("PRAGMA user_version = 3")
        db.chmod(0o600)
        original_bytes = db.read_bytes()
        replacement = directory / "replacement"
        replacement.write_bytes(b"replacement executable")
        endpoint = directory / "tmux.sock"
        socket_metadata = os.stat_result((stat.S_IFSOCK | 0o600, 1, 1, 1, os.getuid(), 0, 0, 0, 0, 0))
        lstat = Path.lstat
        with patch(__name__ + ".W1Record") as record_type, \
                patch(__name__ + ".process") as live_process, \
                patch(__name__ + ".socket.socket") as connection, \
                patch.object(Path, "lstat", lambda path: socket_metadata if path == endpoint else lstat(path)), \
                patch(__name__ + ".tmux_command", return_value="42|1|generation|3.8") as command_mock, \
                patch(__name__ + ".command", return_value="tmux 3.8"), \
                patch(__name__ + ".health", return_value=42), \
                patch(__name__ + ".operations", return_value={}):
            lab = record_type.return_value
            lab.tmux = str(launcher)
            lab.state = directory
            lab.catalog = directory
            lab.host = directory / "host-agent"
            lab.host.write_bytes(b"fixture W1 agent")
            host_identity = {"pid": 42, "birth": lab.host.stat().st_ctime_ns // 1000 + 1}
            lab.manifest = path
            lab.loaded_pid.return_value = 42
            connection.return_value.__enter__.return_value.getsockopt.return_value = 42
            tmux_identity = {"pid": 42, "birth": birth + 1}
            identities = [(lab.host, host_identity)] * 2 + [(tmux, tmux_identity)] * 2
            live_process.side_effect = identities
            sample = w1_sample(path, "w1_launch")
            assert sample["tmux"]["executable_sha256"] == sha256(tmux)
            assert sample["catalog_schema"] == 3
            assert sample["catalog_sha256"] == hashlib.sha256(original_bytes).hexdigest()
            assert db.read_bytes() == original_bytes
            with closing(sqlite3.connect(db)) as fixture_db:
                fixture_db.execute("PRAGMA user_version = 5")
            incompatible_bytes = db.read_bytes()
            for expected_error in (Fail, Hold):
                try:
                    w1_sample(path, "w1_launch")
                except expected_error as error:
                    assert "Original W1 catalog" in str(error)
                else:
                    raise AssertionError(f"Expected {expected_error.__name__} for the pre-Setup catalog")
                if expected_error is Fail:
                    assert db.read_bytes() == incompatible_bytes
                    db.unlink()
            assert lab.tmux == str(launcher)
            assert all(call.args[0] == launcher for call in command_mock.call_args_list)
            for resolution, server in (
                ([tmux, replacement], ["42|1|generation|3.8"] * 2),
                ([tmux, tmux], ["42|1|generation|3.8", "42|1|replacement|3.8"]),
            ):
                live_process.side_effect = identities
                with patch.object(Path, "resolve", side_effect=resolution), \
                        patch(__name__ + ".tmux_command", side_effect=server):
                    try:
                        tmux_sample(launcher, directory, resolve_launch=True)
                    except Fail:
                        pass
                    else:
                        raise AssertionError("Accepted a changed W1 executable or server generation")
        _test_collector_provenance(directory, path, record, digest, captures, observations)
        _test_provider_collection(directory)
        original_custody, replacement_custody = _test_installed_agent_identity(
            directory, path, record, digest, captures["w1_launch"],
        )
        _test_w3_catalog_sampling(directory)
        _test_managed_inventory_sampling(directory)
    assert validate_events(record, digest, captures, observations)["w3_additional_provider_starts"] == {
        "claude_code": 0, "codex": 0,
    }
    _test_history_pagination(record, digest)
    _test_history_grading(record, digest, captures, observations)
    _test_catalog_custody_grading(record, digest, captures, observations, original_custody, replacement_custody)
    _test_complete_grading(record, digest, captures, observations)

    for event in ("before_quit", "relaunch", "fresh_control"):
        captured = copy.deepcopy(captures[event])
        installed = captured["installed"]
        runtime = live_provider(installed, "codex")
        expected = captured["views"][runtime["runtime"]]
        registry = expected["registry"]
        status = {"terminal": expected["terminal"], **expected.get("authority", {})}
        control = expected.get("control", {})
        read = {"closed": False, "writable": control.get("writable"),
                "paste_incarnation": control.get("incarnation")}
        owner = expected["app"]
        client = expected["client"]
        tmux_path = Path("/fixture/tmux")
        run = Path(tempfile.gettempdir()).resolve(strict=True)
        installed["run_digest"] = registry["owner_run_digest"] = token(str(run))
        installed["tmux"]["process"]["path_digest"] = token(str(tmux_path))
        entry = {"status": status, "app": owner, "client": client, "read": read,
                 "binary_sha256": expected["binary_sha256"]}
        if event == "before_quit":
            entry["saved_tabs"] = expected["saved_tabs"]
        native = {
            "observer": registry["observer"], "macho_uuid": registry["macho_uuid"],
            "sampled_ns": time.time_ns(),
            "snapshot": {"schema": 1, "app_pid": owner["pid"], "client_pid": client["pid"],
                         "terminal": copy.deepcopy(status["terminal"]), "owner_directory": str(run),
                         "control": copy.deepcopy(registry.get("control"))},
        }
        snapshot = native["snapshot"]
        terminal = snapshot["terminal"]
        wrong_runtime = {**terminal, "target": {**terminal["target"], "runtime_id": str(uuid.uuid4())}}
        conflict = {**terminal, "view_id": str(uuid.uuid4())}
        unrelated_hits = [
            {**snapshot, "client_pid": client["pid"] + 1},
            {**snapshot, "app_pid": owner["pid"] + 1},
        ]
        incomplete_hits = [
            None,
            {**snapshot, "owner_directory": None},
            {**snapshot, "terminal": conflict, "app_pid": None, "control": None},
            {**snapshot, "terminal": conflict, "schema": True, "control": None},
            {**snapshot, "terminal": {**conflict, "view_id": "invalid"}},
            {**snapshot, "terminal": {**terminal, "target": {**terminal["target"], "runtime_id": "invalid"}}},
            {**snapshot, "terminal": None},
        ]
        if event in EXPECTED_WRITABLE:
            incomplete_hits.extend([
                {**snapshot, "control": None},
                {**snapshot, "control": {"writable": "unknown"}},
            ])
        for missing in native_target(runtime):
            incomplete_target = {key: value for key, value in terminal["target"].items()
                                 if key != missing}
            incomplete_hits.append({**snapshot, "terminal": {**conflict, "target": incomplete_target}})
        skipped_hits = unrelated_hits + incomplete_hits
        hits = [*skipped_hits, snapshot]

        def observe(_record_path, _expected, _leg, _binary, app_owner, selected, client_pid, check_control):
            for hit in hits:
                if selects_native_snapshot(hit, selected, app_owner["pid"], client_pid, check_control):
                    return {**native, "snapshot": hit}
            raise Hold("Timed out waiting for a settled selected native View")

        paths = {owner["pid"]: (APP_PATH / "Contents/MacOS/client", owner),
                 client["pid"]: (tmux_path, client), registry["host"]["pid"]: (run / "agent", registry["host"])}
        agent = installed["agent"]
        identified = {"installed": {"result": "identity", "identity": {
            key: agent[key] for key in ("pid", "birth", "registration", "instance")
        }}}

        ownership_request = {"op": "terminal_ownership", "terminal": terminal, "epoch": status.get("epoch")}
        ownership_reply = {"result": "terminal_ownership", "terminal": terminal,
                           "epoch": status.get("epoch"), "held": True}

        def reply(endpoint, request, *, expected_peer_uid=None):
            assert expected_peer_uid == (None if endpoint == run / "agent.sock" else 0)
            if request == ownership_request:
                return agent["pid"], ownership_reply
            if request == AGENT_IDENTIFY:
                return (agent["pid"] if endpoint == run / "agent.sock" else 1), identified
            return registry["host"]["pid"], {"result": "terminal_status",
                                              "status": {**status, "terminal": request["terminal"]}}

        with patch(__name__ + ".require_mac_console"), \
                patch(__name__ + ".installed_sample", return_value=installed), \
                patch(__name__ + ".installed_run", return_value=run), \
                patch(__name__ + ".load", return_value=[entry]), \
                patch(__name__ + ".process", side_effect=paths.__getitem__), \
                patch(__name__ + ".executable_witness"), \
                patch(__name__ + ".registration_job"), \
                patch(__name__ + ".observe_native", side_effect=observe) as observer, \
                patch(__name__ + ".ipc", side_effect=reply) as host_status:
            def collect():
                return capture(event, record, digest, None, Path("/expected-view.json"),
                               record_path=Path("/producer.json"))["views"][runtime["runtime"]]

            matched = collect()
            assert matched["registry"]["terminal"] == expected["terminal"]
            if event == "before_quit":
                assert matched["saved_tabs"] == expected["saved_tabs"]
                other_target = native_target(live_provider(installed, "claude_code"))
                wrong_hit = {**snapshot, "terminal": {**terminal, "target": other_target}}
                runtime_only_hit = {
                    **snapshot, "terminal": {**terminal, "target": {
                        **terminal["target"], "runtime_id": other_target["runtime_id"],
                    }},
                }
                incomplete_other_target = {key: value for key, value in other_target.items()
                                           if key != "generation"}
                incomplete_wrong_hit = {
                    **wrong_hit, "terminal": {**terminal, "target": incomplete_other_target},
                }
                request = json.dumps({"event": event, "terminal_status": "/expected-view.json"}) + "\n"
                for candidates, outcome, code, reason in (
                    ([*skipped_hits, wrong_hit], "FAIL", 1,
                     "Selected View is contradicted by the live native registration"),
                    ([runtime_only_hit], "FAIL", 1,
                     "Selected View is contradicted by the live native registration"),
                    (unrelated_hits, "HOLD", 2, "Timed out waiting for a settled selected native View"),
                    (incomplete_hits, "HOLD", 2, "Timed out waiting for a settled selected native View"),
                    ([incomplete_wrong_hit], "HOLD", 2,
                     "Timed out waiting for a settled selected native View"),
                ):
                    hits[:] = candidates
                    host_status.reset_mock()
                    with patch(__name__ + ".EVENTS", (event,)), \
                            patch.object(sys, "stdin", io.StringIO(request)), \
                            patch.object(sys, "argv", ["collector", "--collect-run",
                                                       "--report", "/report.json", "--build-record",
                                                       "/producer.json", "--build-record-sha256", digest,
                                                       "--observations", "/observations.json"]), \
                            patch(__name__ + ".private_path"), patch(__name__ + ".producer", return_value=record), \
                            patch(__name__ + ".write_private") as write, patch("builtins.print"):
                        assert main() == code
                    write.assert_called_once()
                    report = write.call_args.args[1]
                    assert report["outcome"] == outcome and report[outcome.lower()] == [reason]
                    assert report["events"] is None and report["lifecycle"] is None
                    host_status.assert_not_called()
                continue
            assert matched["registry"]["control"] == registry["control"]
            assert matched["registry"]["host"] == registry["host"]
            assert matched["authority"] == expected["authority"]
            expected_requests = [{"op": "terminal_status", "terminal": terminal}]
            if event == "fresh_control":
                expected_requests.append(ownership_request)
                assert matched["registry"]["ownership"] == registry["ownership"]
            assert [call.args for call in host_status.call_args_list if call.args[1] != AGENT_IDENTIFY] == [
                (run / "agent.sock", request) for request in expected_requests
            ]
            assert observer.call_args.args[5] == status["terminal"]
            assert observer.call_args.args[6] == client["pid"]

            def rejects(kind, reason):
                try:
                    collect()
                except kind as error:
                    assert reason in str(error), str(error)
                else:
                    raise AssertionError(f"Accepted invalid native evidence ({reason})")

            if event == "relaunch":
                for name, identity in (("app", owner), ("client", client)):
                    incomplete = {key: value for key, value in identity.items() if key != "birth"}
                    with patch.dict(entry, {name: incomplete}):
                        rejects(Hold, "Missing observation field birth")
                    with patch.dict(entry, {name: {**identity, "birth": False}}):
                        rejects(Hold, "Invalid observation field birth")
                    with patch.dict(entry, {name: {**identity, "birth": identity["birth"] + 1}}):
                        reason = ("owner did not match the live app process" if name == "app"
                                  else "did not own the observed tmux client")
                        rejects(Fail, reason)
                target = status["terminal"]["target"]
                incomplete = {key: value for key, value in target.items() if key != "generation"}
                for candidate, kind, reason in (
                    (incomplete, Hold, "Missing observation field generation"),
                    ({**target, "generation": False}, Hold, "Invalid observation field generation"),
                    ({**target, "generation": str(uuid.uuid4())}, Fail, "target did not match the live managed pane"),
                ):
                    with patch.dict(status, terminal={**status["terminal"], "target": candidate}):
                        rejects(kind, reason)

                for replaced_request in ({"op": "terminal_status", "terminal": terminal}, AGENT_IDENTIFY):
                    def replace_peer(endpoint, request, *, expected_peer_uid=None):
                        peer, result = reply(endpoint, request, expected_peer_uid=expected_peer_uid)
                        if endpoint == run / "agent.sock" and request == replaced_request:
                            peer += 1
                        return peer, result

                    host_status.side_effect = replace_peer
                    rejects(Hold, "Installed agent peer changed during capture")
                host_status.side_effect = reply

                epoch = {"agent": status["terminal"]["agent_epoch"], "owner": str(uuid.uuid4())}
                incarnation = str(uuid.uuid4())
                with patch.dict(status, epoch=epoch), \
                        patch.dict(read, writable=True, paste_incarnation=incarnation), \
                        patch.dict(snapshot["control"], epoch=epoch, writable=True, restored_writer=True,
                                   acknowledged_grid=status["committed"],
                                   lease={"epoch": epoch, "incarnation": incarnation,
                                          "remaining_us": LEASE_TTL_US}):
                    rejects(Fail, "Lifecycle event requires read-only control")
                continue

            for sampled_ns in (native["sampled_ns"], native["sampled_ns"] - 16_000_000_000):
                with patch.dict(native, sampled_ns=sampled_ns), patch.dict(ownership_reply, held=False):
                    rejects(Fail, "Original host no longer holds the native writer lease")
            for changes, kind, reason in (
                ({"result": "error"}, Hold, "ownership observation unavailable"),
                ({"result": "terminal_changed"}, Fail, "changed ownership target"),
                ({"terminal": conflict}, Fail, "ownership binding contradicts"),
                ({"terminal": wrong_runtime}, Fail, "ownership binding contradicts"),
                ({"epoch": {**status["epoch"], "owner": str(uuid.uuid4())}}, Fail, "ownership binding contradicts"),
                ({"held": None}, Hold, "Missing observation field held"),
            ):
                with patch.dict(ownership_reply, changes):
                    rejects(kind, reason)

            def substitute_ownership_peer(endpoint, request, *, expected_peer_uid=None):
                peer, response = reply(endpoint, request, expected_peer_uid=expected_peer_uid)
                return (peer + 1 if request == ownership_request else peer), response

            host_status.side_effect = substitute_ownership_peer
            rejects(Hold, "Installed agent peer changed during capture")
            host_status.side_effect = reply

            with patch.dict(read, writable=False, paste_incarnation=None), \
                    patch.dict(snapshot["control"], writable=False, lease=None):
                rejects(Fail, "Lifecycle event requires confirmed writable control")

            host_status.reset_mock()
            hits.clear()
            rejects(Hold, "Timed out waiting for a settled selected native View")
            hits[:] = skipped_hits
            rejects(Hold, "Timed out waiting for a settled selected native View")
            host_status.assert_not_called()
            hits.append({**snapshot, "terminal": conflict, "control": None})
            rejects(Fail, "contradicted by the live native registration")
            host_status.assert_not_called()
            hits[:] = [snapshot]
            for key, value, kind, reason in (
                ("macho_uuid", str(uuid.uuid4()), Fail, "does not match the recorded build"),
                ("observer", {**native["observer"], "symbols_sha256": "0" * 64}, Fail, "recorded build"),
                ("observer", None, Hold, "Missing observation field observer"),
                ("sampled_ns", native["sampled_ns"] - 16_000_000_000, Hold, "lease expired"),
            ):
                with patch.dict(native, {key: value}):
                    rejects(kind, reason)
            observer.side_effect = Hold("Native debugger unavailable")
            rejects(Hold, "Native debugger unavailable")
            observer.side_effect = observe
            with patch.dict(snapshot, app_pid=owner["pid"] + 1):
                rejects(Hold, "Timed out waiting for a settled selected native View")
            with patch.dict(snapshot, owner_directory=str(run.parent)):
                rejects(Fail, "registered to another host directory")
            with patch.dict(runtime, clients=[{**client, "pid": 99}]):
                rejects(Fail, "did not own the observed tmux client")
            with patch.dict(entry, read={**read, "acknowledgement": {**status, "epoch": None}}):
                rejects(Fail, "Native control claim is stale")
            stale = {**status, "committed": {**status["committed"], "revision": 0}}
            with patch.dict(entry, read={**read, "acknowledgement": stale}), \
                    patch.dict(snapshot["control"], acknowledged_grid={"revision": 1}):
                rejects(Hold, "Missing observation field size")
            with patch.dict(entry, read={**read, "paste_incarnation": None}):
                rejects(Fail, "Invalid native control sample")
            with patch.dict(entry, app={**owner, "birth": owner["birth"] + 1}):
                rejects(Fail, "owner did not match the live app process")
            with patch.dict(snapshot["control"], writable=False, lease=None):
                rejects(Fail, "control contradicts")
            for key, value, kind, reason in (
                ("acknowledged_grid", None, Hold, "Missing observation field acknowledged_grid"),
                ("acknowledged_grid", {"revision": 0}, Hold, "Missing observation field size"),
                ("acknowledged_grid", {**status["committed"], "revision": 0},
                 Fail, "grid acknowledgement is stale"),
                ("lease", None, Hold, "Missing observation field lease"),
                ("restored_writer", False, Fail, "lacks confirmed restored control"),
                ("lease", {**snapshot["control"]["lease"], "incarnation": str(uuid.uuid4())},
                 Fail, "epoch or incarnation is stale"),
                ("lease", {**snapshot["control"]["lease"], "epoch": None},
                 Hold, "Missing observation field epoch"),
                ("lease", {**snapshot["control"]["lease"],
                           "epoch": {**status["epoch"], "owner": str(uuid.uuid4())}},
                 Fail, "epoch or incarnation is stale"),
            ):
                with patch.dict(snapshot["control"], {key: value}):
                    rejects(kind, reason)

    changes = (
        (Fail, lambda c, o: c["repair"]["installed"].update(agent=c["codex_open"]["installed"]["agent"])),
        (Fail, lambda c, o: o.update(run_id=str(uuid.uuid4()))),
        (Hold, lambda c, o: c.pop("w1_launch")),
        (Hold, lambda c, o: o["events"].pop("codex_open")),
        (Hold, lambda c, o: c.pop("claude_code_open")),
        (Fail, lambda c, o: c["w1_before_open"].update(captured_ns=c["setup"]["captured_ns"])),
        (Fail, lambda c, o: c["setup"]["installed"]["app"].update(bundle={})),
        (Fail, lambda c, o: c["setup"]["installed"]["agent"].update(helper_sha256="b" * 64)),
        (Fail, lambda c, o: c["codex_open"]["installed"]["tmux"].update(socket_digest=token("replacement"))),
        (Hold, lambda c, o: c["codex_open"]["installed"]["app"].update(process=5)),
        (Fail, lambda c, o: c["w1_open"]["w1"].update(operation_set=token("extra start"))),
        (Fail, lambda c, o: c["w1_open"]["w1"].update(source_digest=token("different source"))),
        (Fail, lambda c, o: c["w1_refusal"]["w1"]["peer"].update(birth=2)),
        (Fail, lambda c, o: c["w1_open"]["installed"].update(operation_set=token("extra W3 start"))),
        (Fail, lambda c, o: o["events"]["w1_refusal"].update(attached_views=["unexpected"])),
        (Fail, lambda c, o: o["events"]["claude_code_open"].update(view=o["events"]["relaunch"]["view"])),
        (Fail, lambda c, o: o["events"]["fresh_control"].update(view=str(uuid.uuid4()))),
        (Fail, lambda c, o: c["codex_open"]["installed"].update(operation_set=token("extra start"))),
        (Hold, lambda c, o: c["codex_open"]["installed"].pop("operation_set")),
        (Fail, lambda c, o: next(iter(c["fresh_control"]["views"].values()))["control"].update(writable=False)),
        (Fail, lambda c, o: next(iter(c["relaunch"]["views"].values()))["control"].update(writable=True)),
        (Hold, lambda c, o: next(iter(c["fresh_control"]["views"].values()))["control"].pop("writable")),
        (Hold, lambda c, o: next(iter(c["w1_launch"]["views"].values())).pop("registry")),
        (Hold, lambda c, o: next(iter(c["codex_open"]["views"].values())).pop("registry")),
        (Hold, lambda c, o: next(iter(c["fresh_control"]["views"].values()))["registry"].pop("control")),
        (Hold, lambda c, o: next(iter(c["fresh_control"]["views"].values()))["registry"]["control"].update(
            acknowledged_grid=None)),
        (Fail, lambda c, o: next(iter(c["w1_launch"]["views"].values()))["registry"].update(
            observer=record["observers"]["app"])),
        (Fail, lambda c, o: next(iter(c["codex_open"]["views"].values()))["registry"]["terminal"].update(
            view_id=str(uuid.uuid4()))),
        (Hold, lambda c, o: next(iter(c["fresh_control"]["views"].values()))["registry"].pop("ownership")),
        (Fail, lambda c, o: next(iter(c["fresh_control"]["views"].values()))["registry"]["ownership"].update(
            incarnation=str(uuid.uuid4()))),
        (Fail, lambda c, o: next(iter(c["fresh_control"]["views"].values()))["registry"]["ownership"]["host"].update(
            instance=str(uuid.uuid4()))),
        (Fail, lambda c, o: next(iter(c["fresh_control"]["views"].values()))["registry"]["control"]["lease"].update(
            incarnation=str(uuid.uuid4()))),
        (Fail, lambda c, o: next(iter(c["fresh_control"]["views"].values()))["registry"]["control"].update(
            writable=False)),
        (Hold, lambda c, o: next(iter(c["codex_create"]["views"].values())).pop("app")),
        (Fail, lambda c, o: next(iter(c["fresh_control"]["views"].values()))["control"].update(epoch=None)),
        (Fail, lambda c, o: live_provider(c["before_quit"]["installed"], "claude_code").update(
            clients=[next(iter(c["claude_code_create"]["views"].values()))["client"]])),
        (Fail, lambda c, o: o["events"]["before_quit"]["views"].update(claude_code=o["events"]["relaunch"]["view"])),
        (Fail, lambda c, o: next(iter(c["before_quit"]["views"].values()))["saved_tabs"]["open"].reverse()),
    )
    for event in W1_EVENTS:
        for key in ("catalog_schema", "catalog_sha256"):
            changed = copy.deepcopy(captures)
            changed[event]["w1"].pop(key)
            try:
                validate_events(record, digest, changed, observations)
            except Hold:
                pass
            else:
                raise AssertionError(f"Accepted missing {key} at {event}")
        for key, value in (("catalog_schema", 5), ("catalog_sha256", token("different catalog bytes"))):
            changed = copy.deepcopy(captures)
            changed[event]["w1"][key] = value
            try:
                validate_events(record, digest, changed, observations)
            except Fail:
                pass
            else:
                raise AssertionError(f"Accepted changed {key} at {event}")
    for event in EVENTS[EVENTS.index("repair_unavailable"):]:
        changed = copy.deepcopy(captures)
        changed[event]["installed"]["operation_set"] = token("late extra start")
        try:
            validate_events(record, digest, changed, observations)
        except Fail as error:
            assert str(error) == f"Managed launch records changed at {event}"
        else:
            raise AssertionError(f"Accepted a managed launch-set change at {event}")

    for event in ("w1_before_open", "relaunch", "rename_relaunch"):
        for key in ("pid", "birth", "instance"):
            changed = copy.deepcopy(captures)
            agent = changed[event]["installed"]["agent"]
            agent[key] = str(uuid.uuid4()) if key == "instance" else agent[key] + 1
            try:
                validate_events(record, digest, changed, observations)
            except Fail as error:
                assert str(error) == f"Installed agent changed across ordinary relaunch at {event}"
            else:
                raise AssertionError(f"Accepted a changed agent {key} at {event}")
            agent.pop(key)
            try:
                validate_events(record, digest, changed, observations)
            except Hold as error:
                assert str(error) == f"Missing observation field {key}"
            else:
                raise AssertionError(f"Accepted missing agent {key} at {event}")

    for expected, mutate in changes:
        mutated_captures, mutated_observations = copy.deepcopy((captures, observations))
        mutate(mutated_captures, mutated_observations)
        try:
            validate_events(record, digest, mutated_captures, mutated_observations)
        except expected:
            continue
        raise AssertionError(f"Expected {expected.__name__} for negative fixture")

    for event, leg, provider in (("w1_open", "w1", "codex"), ("codex_open", "installed", "codex"),
                                 ("claude_code_open", "installed", "claude_code")):
        for field_name in ("session", "runtime", "pane"):
            changed = copy.deepcopy(captures)
            row = live_provider(changed[event][leg], provider)
            if field_name == "pane":
                row["pane"]["pane"] = "%999"
            else:
                row[field_name] = str(uuid.uuid4())
            try:
                validate_events(record, digest, changed, observations)
            except Fail:
                continue
            raise AssertionError(f"Accepted a changed {event} {field_name}")
    print("W3 installed evidence self-test: PASS")
    print("W3 installed collector provenance self-test: PASS")
    print("W3 installed agent identity self-test: PASS")


def test_installed_evidence_grader():
    self_test()


def describe_native():
    print("""Use a clean checkout and a private evidence directory outside it (0700).
Retain the producer digest independently and keep its private .app.dwarf and
.w1.dwarf sidecars beside the record. Use a disposable logged-in macOS
account and application installation, tmux 3.8, and both real provider CLIs.
Open the app from Finder without lab overrides. Use non-model interaction only.

Start one collector and leave it running for the whole lifecycle.
  python3 tests/integration/w3_installed_mac.py --collect-run \\
    --build-record "$PRIVATE_DIR/w3-build.json" \\
    --build-record-sha256 "$W3_BUILD_RECORD_SHA256" \\
    --observations "$PRIVATE_DIR/w3-observations.json" \\
    --report "$PRIVATE_DIR/w3-report.json"

Follow the next-event prompt on stderr. When the witness is settled, submit
one JSON object on stdin and wait for the next prompt before changing state.
  {"event":"w1_launch","w1_source":"/private/path/w1-source.json","terminal_status":"/private/path/w1_launch-status.json"}

Use the absolute w1_source path from w1_launch through w1_resumed and again
for repair_unavailable and repair. Use the same copied original lab record
for enrollment and capture. For each event with a View, including before_quit,
supply the absolute terminal_status path for that event.
Use a private 0600 file with a one-entry JSON array for the expected selection.
  status          Terminal status for the selected View, including terminal
                  (view_id, agent_epoch, target), epoch and committed grid
                  (size.cols, size.rows and revision).
  app, client     Expected app and attachment-client identities, each with
                  pid, ppid, birth (Darwin process start time in microseconds),
                  and path_digest (digest of the UTF-8 Python json.dumps of
                  the OS executable path).
  binary_sha256   Digest of the expected app executable.
  saved_tabs      For before_quit only. From localStorage key
                  remote-sessions.presentation in the same app's WebView,
                  keep open (ordered sessionId/runtimeId pairs) and active
                  (selected Session ID).
  read            For w1_open, relaunch and fresh_control only. Record closed,
                  writable and any geometry, paste_admission, paste_completion
                  and paste_incarnation metadata from the settled read loop.

The collector verifies the exact executable and symbol digests, Mach-O UUID
and app birth, then attaches system LLDB to that app. It takes one bounded
snapshot from the native read marker and detaches with the app resuming. Keep
the selection and control stable until capture returns. The collector reads
the live registration, verifies client birth and parentage, and checks its
target with the original host. Fresh control requires matching columns, rows
and revision in the committed and acknowledged grids, plus the same epoch and
lease incarnation from the confirmed restored writer. Missing geometry,
acknowledgement, debugger or registration evidence leaves HOLD. Complete
contradictory evidence returns FAIL. Keep terminal data, credentials,
lease tokens and raw debugger output out of evidence.
Keep the managed catalog readable during Repair so the outage capture can
compare the operation digest without contacting the unavailable agent.
The captures read typed health, OS process paths and birth,
launchd registration, artifact digests, dedicated tmux and the managed
catalog and pane metadata. Each live managed inventory claim must match an
exact catalog launch and the independently sampled dedicated tmux pane.
Uncorroborated claims leave HOLD. Independently verified extra managed
Runtimes return FAIL. The collector retains these samples in memory.
Record the GUI fields below as expectations in the private observations file.

w1_launch          In the W1 app create one real provider Session via Create.
                   Capture its settled operation with its original View alive.
                   Require a successful capture of the original schema-3
                   catalog and its byte digest before starting Finder Setup.
                   Quit W1 normally and leave both original services running.
setup              In the installed app run normal Setup once and enroll the W1
                   record via Sessions > Add W1 sessions to history. Quit.
w1_before_open     Relaunch W3 from Finder. Capture before Open.
w1_open            Choose Open on the W1 history row. Observe a fresh read-only
                   View and the diagnostics, including both providers. Exercise only
                   non-model interaction. Close that View.
w1_refusal         Verify the owned W1 agent PID, birth and executable against
                   w1_launch before suspending it. Keep a cleanup trap that
                   rechecks identity before resuming that same agent. Recheck
                   the saved row and try Open. Capture retained history,
                   unavailable status and refusal while the peer is suspended.
w1_resumed         Resume the same W1 agent and capture the detached Runtime.
claude_code_create Create a Claude Code Session and capture its selected View.
codex_create       Create a Codex Session in a different approved workspace.
                   Capture its selected View after Claude Code detaches.
view_reopen        Close and reopen one View and capture its selected replacement.
                   Keep that View selected for the pre-quit snapshot.
before_quit        Capture saved order, selection, both Runtime identities and the
                   launch set together, with only the selected View live. Quit normally.
relaunch           Relaunch from Finder and observe order, selection and
                   selected-only read-only attachment.
fresh_control      Request fresh control of the selected restored Session and
                   capture the granted replacement View.
claude_code_open   Close restored tabs, then choose Claude Code's durable
                   history Open. Capture the fresh View and unchanged Runtime.
codex_open         Choose Codex's durable history Open and capture separately.
repair_unavailable Capture the unavailable agent during Repair, with the
                   original app process, dedicated server and unrelated tmux still live.
                   Submit this request while the agent is reachable. Wait for
                   "Repair observation armed", then click ordinary Repair once.
                   The collector verifies registration, PID, birth and instance
                   before arming and allows 30 seconds for two outage probes
                   bracketing the catalog read. A missed or unbound bracket is
                   HOLD. Verified turnover before the bracket closes is FAIL.
repair             Capture the verified new agent registration and both
                   original live Runtimes after recovery. Keep the app running.
                   The collector compares the recovered agent to the armed
                   identity and rechecks the app identity and both tmux services.
rename             Rename one Session and capture its new title digest.
rename_relaunch    Quit, relaunch from Finder, and check its saved title.
stop               Confirm Stop of that Runtime and check its retained history
                   and the other original live Runtime.
natural_exit       Exit the other provider normally with no model request.
                   Capture its retained history. Leave the app/services up
                   for the collector to independently recheck the final state.

Save w3-observations.json with the producer's run_id and producer_sha256,
and an events object keyed by the events listed below. Include only observed
fields. A missing native View ID or an unavailable GUI/service witness is
HOLD. View fields are the UUIDs from the actual native attachment/status,
never UUIDs generated by the operator. 'order', 'selected' and 'attached'
refer to Session IDs; 'views' maps providers to their last verified selected View IDs.
'title_digest' is SHA-256 of the UTF-8 Python json.dumps(title, sort_keys=True)
representation. Keep titles, terminal contents, provider credentials and
workspace paths out of the report. Boolean fields represent observed results.
""")
    for event, fields in GUI_FIELDS.items():
        print(f"  {event:<19} {', '.join(fields)}")
    print(f"  diagnostics values: {json.dumps(DIAGNOSTICS, sort_keys=True)}")
    print("""
After natural_exit, save the private observations file and close stdin
(Control-D on an empty line in an interactive terminal). The same process
reads the GUI expectations once, grades its ordered live captures and takes
an independent final sample while the app and services remain live.
An interrupted or invalid sequence is HOLD. Restart from the initial
disposable state with a fresh report path. Standalone --capture-native
samples are diagnostics and cannot supply lifecycle evidence.
""")


def redact(value, salt, name=None):
    """Preserve correlations without publishing operational IDs or process metadata."""
    if isinstance(value, dict):
        return {token([salt, key]) if identifier(key) else key: redact(item, salt, key)
                for key, item in value.items()}
    if isinstance(value, list):
        return [redact(item, salt, name) for item in value]
    if name in {"catalog_sha256", "catalog_custody_digest", "prepared_file", "executable_file", "pane_process"}:
        return token([salt, value])
    if identifier(value) or name in {"pid", "ppid", "agent_pid", "pane_pid", "birth", "process_start", "inode", "device"}:
        return token([salt, value])
    if isinstance(value, str) and re.fullmatch(r"[$@%]\d+", value):
        return token([salt, value])
    return value


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    modes = parser.add_mutually_exclusive_group()
    modes.add_argument("--self-test", action="store_true")
    modes.add_argument("--describe-native", action="store_true")
    modes.add_argument("--check-installation", action="store_true",
                       help="Read installed bundle identity without launching the app or grading W3")
    modes.add_argument("--capture-native", choices=EVENTS, help="Record a standalone diagnostic sample")
    modes.add_argument("--collect-run", action="store_true", help="Capture and grade one live lifecycle")
    parser.add_argument("--build-record", type=Path)
    parser.add_argument("--build-record-sha256")
    parser.add_argument("--observations", type=Path, help="Private GUI expectations for --collect-run")
    parser.add_argument("--report", type=Path)
    parser.add_argument("--w1-source", type=Path)
    parser.add_argument("--terminal-status", type=Path)
    args = parser.parse_args()
    if args.self_test or args.describe_native:
        if any((args.build_record, args.build_record_sha256, args.observations, args.report, args.w1_source, args.terminal_status)):
            parser.error("Use --self-test or --describe-native on its own")
        (self_test if args.self_test else describe_native)()
        return 0
    if args.check_installation:
        if (not args.build_record or not args.build_record_sha256
                or any((args.observations, args.report, args.w1_source, args.terminal_status))):
            parser.error("--check-installation requires only the build record and its independently retained digest")
        try:
            installed_bundle(producer(args.build_record, args.build_record_sha256))
        except (Hold, Fail) as error:
            print(f"W3 installation preflight: HOLD ({error})")
            return 2
        except (OSError, KeyError, ValueError, TypeError):
            print("W3 installation preflight: HOLD (bundle or producer input unavailable)")
            return 2
        print("W3 installation preflight: exact bundle matches the producer record")
        return 0
    if (not args.report or (args.capture_native and args.observations)
            or ((args.w1_source or args.terminal_status) and not args.capture_native)):
        parser.error("Specify a fresh --report and use --w1-source / --terminal-status only with --capture-native")
    try:
        private_path(args.report)
    except (OSError, ValueError):
        print("W3 installed evidence: HOLD (fresh private report path unavailable)")
        return 2

    result = {"schema": 1, "outcome": "HOLD", "tested_build": None,
              "evidence_publication_revision": None, "events": None, "lifecycle": None,
              "hold": [], "fail": []}
    try:
        if not args.build_record or not args.build_record_sha256:
            raise Hold("Missing build record or independently retained producer digest")
        record = producer(args.build_record, args.build_record_sha256)
        digest = args.build_record_sha256
        result["tested_build"] = {"producer_sha256": digest, **record}
        if args.capture_native:
            write_private(args.report, capture(
                args.capture_native, record, digest, args.w1_source, args.terminal_status,
                record_path=args.build_record))
            print(f"W3 native capture recorded for {args.capture_native}")
            return 0
        if not args.collect_run:
            raise Hold("Missing collector-owned lifecycle capture; start --collect-run")
        if not args.observations:
            raise Hold("Missing private GUI expectation path")
        collector_run_id, captures = collect_events(record, digest, args.build_record)
        observations = load(args.observations)
        lifecycle = validate_events(record, digest, captures, observations)
        live = capture("natural_exit", record, digest, None, record_path=args.build_record)["installed"]
        saved = captures["natural_exit"]["installed"]
        agent_process(field(live, "agent"))
        before_quit = field(captures["before_quit"], "installed")
        originals = [live_provider(before_quit, provider) for provider in PROVIDERS]
        live_history = history_rows(live, *originals, managed_launch=True)
        saved_history = history_rows(saved, *originals, managed_launch=True)
        for sample in (saved, live):
            provider_readiness(sample)
            # Both original panes have exited, so no provider version is required here.
            provider_versions(sample, providers=())
        live_stops = [history_stop(row) for row in live_history]
        saved_stops = [history_stop(row) for row in saved_history]
        for row, observed, observed_stop, retained_stop in zip(originals, live_history, live_stops, saved_stops):
            check_original_pane(live, row, running=False)
            history_liveness(observed)
            observed_title = history_title(observed)
            if retained_stop is not None:
                require(stopped_operation(observed_stop, row) == stopped_operation(retained_stop, row),
                        "Live Stop mutation changed")
            else:
                repaired = field(captures["repair"], "installed")
                require(observed_title == history_title(history_row(repaired, row, managed_launch=True)),
                        "Live peer title or revision changed from Repair")
                require(observed_stop is None, "Live natural exit acquired a Stop operation")
        reconcile_managed_inventory(live)
        require(live == saved, "Current installed app, service or final history differs from the final capture")
        events = [{**captures[event], "collector_run_id": collector_run_id, "gui": {
            name: observations["events"][event][name] for name in GUI_FIELDS.get(event, ())
        }} for event in EVENTS]
        result["events"] = redact(events, digest)
        result["lifecycle"] = redact(lifecycle, digest)
        result["outcome"] = "PASS"
    except Fail as error:
        result["fail"].append(str(error))
        result["outcome"] = "FAIL"
    except Hold as error:
        result["hold"].append(str(error))
    except KeyboardInterrupt:
        result["hold"].append("Collection interrupted")
    except (OSError, subprocess.SubprocessError, sqlite3.Error):
        result["hold"].append(f"Private input or live macOS witness unavailable ({args.capture_native or 'intake'})")
    except (KeyError, ValueError, TypeError, AttributeError):
        result["hold"].append(f"Incomplete or invalid evidence record ({args.capture_native or 'intake'})")

    if not args.capture_native:
        try:
            write_private(args.report, result)
        except (OSError, ValueError):
            print("W3 installed evidence: HOLD (private report could not be written)")
            return 2
    print(f"W3 installed evidence: {result['outcome']}")
    for reason in result["hold"] + result["fail"]:
        print(reason)
    return {"PASS": 0, "FAIL": 1, "HOLD": 2}[result["outcome"]]


if __name__ == "__main__":
    sys.exit(main())
