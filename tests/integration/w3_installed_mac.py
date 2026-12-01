#!/usr/bin/env python3
"""Capture and grade build-bound evidence from a disposable logged-in Mac."""
import argparse
import copy
import ctypes
import hashlib
import json
import os
from pathlib import Path
import plistlib
import pwd
import re
import socket
import sqlite3
import stat
import subprocess
import sys
import tempfile
import time
import uuid
from contextlib import closing
from unittest.mock import patch

sys.dont_write_bytecode = True
sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "scripts"))
from build_installed_mac import (APP, IDENTIFIER, bundle_identity, command, private_path,
                                 sha256, write_private)
from runtime_lab import W1Record


APP_PATH = Path("/Applications") / APP
LABELS = [IDENTIFIER + ".host-agent", IDENTIFIER + ".tmux"]
PROVIDERS = ("claude_code", "codex")
EVENTS = (
    "w1_launch", "setup", "w1_before_open", "w1_open", "w1_refusal", "w1_resumed",
    "claude_code_create", "codex_create", "view_reopen", "before_quit", "relaunch",
    "fresh_control", "claude_code_open", "codex_open", "repair_unavailable", "repair",
    "rename", "rename_relaunch", "stop", "natural_exit",
)
REPAIR_EVENTS = ("repair_unavailable", "repair")
CONTROL_EVENTS = {"w1_open", "relaunch", "fresh_control"}
W1_EVENTS = {"w1_launch", "setup", "w1_before_open", "w1_open", "w1_refusal", "w1_resumed"}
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


def field(record, key):
    if key not in record or record[key] is None:
        raise Hold(f"Missing observation field {key}")
    return record[key]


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
    for name in ("macos_version", "macos_build", "rustc", "cargo", "node", "npm", "host_agent"):
        version = field(field(record, "versions"), name)
        require(isinstance(version, str) and bool(version.strip()), "Invalid producer version")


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
    actual = bundle_identity(APP_PATH)
    require(actual == record["bundle"], "Observed bundle differs from producer")
    require(process(matches[0]["pid"]) == (binary, matches[0])
            and executable_witness(binary, matches[0]) == executable,
            "Installed app process or executable changed during capture")
    return {"location": str(APP_PATH), "process": matches[0], "bundle": actual}


def ipc(endpoint, request):
    metadata = endpoint.lstat()
    require(stat.S_ISSOCK(metadata.st_mode) and metadata.st_uid == os.getuid(),
            "Unexpected local socket identity")
    with socket.socket(socket.AF_UNIX) as stream:
        stream.settimeout(4)
        stream.connect(str(endpoint))
        pid = stream.getsockopt(0, 2)
        stream.sendall(json.dumps(request).encode() + b"\n")
        with stream.makefile("rb") as response:
            line = response.readline(1_048_577)
        if not line.endswith(b"\n") or len(line) > 1_048_576:
            raise Hold("Typed agent response unavailable")
    return pid, json.loads(line)


def health(run):
    pid, reply = ipc(run / "agent.sock", {"op": "health"})
    require(reply == {"result": "health", "agent_pid": pid, "remote_execution_enabled": False}
            and pid > 0, "Typed health disagrees with the OS peer")
    return pid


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


def agent_sample(run, record):
    pid = health(run)
    path, identity, plist = definition(LABELS[0], pid)
    expected = record["bundle"]["helper_sha256"]
    executable = executable_witness(path, identity)
    require(path == run.parent / "helpers" / f"host-agent-{expected}"
            and sha256(path) == expected, "Loaded helper differs from the packaged helper")
    request = {"installed": {"op": "identify"}}
    peer, reply = ipc(run / "agent.sock", request)
    installed = reply["installed"]
    require(installed["result"] == "identity" and installed["identity"]["pid"] == pid
            and peer == pid, "Installed identity disagrees with typed health")
    proof = installed["identity"]
    endpoint = run / ("p" + uuid.UUID(proof["registration"]).hex[:20])
    _, checked = ipc(endpoint, request)
    require(checked == reply and proof["birth"] == identity["birth"]
            and process(pid) == (path, identity)
            and executable_witness(path, identity) == executable, "Live registration changed")
    for name, file in (("support", run.parent), ("run", run), ("helper", path)):
        metadata = file.stat()
        require(proof[name] == {"device": metadata.st_dev, "inode": metadata.st_ino},
                "Registration file identity changed")
    return {**identity, "birth": proof["birth"], "registration": proof["registration"],
            "instance": proof["instance"], "helper_sha256": expected,
            "tmux_file": proof["tmux"]}, plist["EnvironmentVariables"]


def tmux_command(tmux, run, *args):
    return command(tmux, "-N", "-S", run / "tmux.sock", *args)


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


def operation_rows(catalog):
    db = catalog / "catalog.sqlite3"
    metadata = db.lstat()
    require(stat.S_ISREG(metadata.st_mode) and metadata.st_uid == os.getuid()
            and stat.S_IMODE(metadata.st_mode) == 0o600, "Unexpected catalog identity")
    with closing(sqlite3.connect(db.as_uri() + "?mode=ro", uri=True, timeout=4)) as connection:
        return connection.execute(
            "SELECT o.key, o.id, o.stage, o.profile, s.workspace_id, s.id, a.id, "
            "a.policy, a.generation, o.outcome, a.nonce FROM create_operations o JOIN runtime_attempts a "
            "ON o.runtime_id=a.id JOIN sessions s ON s.id=a.session_id ORDER BY o.key"
        ).fetchall()


def operations(catalog, run, tmux, environment=None):
    """Read the complete managed operation set and corroborate live managed panes."""
    rows = operation_rows(catalog)
    peer, inventory = ipc(run / "agent.sock", {"op": "list"})
    require(inventory["result"] == "runtimes" and peer == health(run), "Inventory peer changed")
    live = {row["runtime_id"]: row for row in inventory["runtimes"] if not row["exited"]}
    clients = {}
    for line in tmux_command(tmux, run, "list-clients", "-F",
                             "#{session_id}|#{client_pid}").splitlines():
        target, pid = line.split("|")
        _, client = process(int(pid))
        clients.setdefault(target, []).append(client)
    observed = {}
    versions = {}
    for key, op, stage, profile, workspace, session, runtime, policy, generation, outcome, nonce in rows:
        profile = json.loads(profile)
        if stage != "finished" or "Launched" not in json.loads(outcome):
            continue
        identities = [key, op, workspace, session, runtime]
        require(all(map(identifier, identities)) and profile in PROVIDERS, "Invalid managed launch identity")
        item = observed[runtime] = dict(zip(
            ("key", "operation", "workspace", "session", "runtime"), identities))
        server = json.loads(generation)
        item.update(provider=profile, generation=token([server["pid"], server["start"], server["token"]]),
                    target_generation=server["token"])
        pane = live.get(runtime)
        if pane:
            require(pane["origin"] == "managed" and pane["operation_id"] == op
                    and pane["session_id"] == session, "Inventory disagrees with managed operation")
            server_pid, server_start, generation_id, sid, wid, pane_id, pid, dead, stamp = tmux_command(
                tmux, run, "display-message", "-p", "-t", pane["pane_id"],
                "#{pid}|#{start_time}|#{@rs_create_generation}|#{session_id}|#{window_id}|"
                "#{pane_id}|#{pane_pid}|#{pane_dead}|#{@rs_create_nonce}"
            ).split("|")
            require(pid.isdecimal() and int(pid) == pane["pane_pid"] and dead == "0"
                    and pane_id == pane["pane_id"]
                    and [int(server_pid), int(server_start), generation_id]
                    == [server["pid"], server["start"], server["token"]]
                    and stamp.split(":") == [nonce, sid, wid, pane_id, pid],
                    "Live tmux pane disagrees with managed inventory")
            _, witness = process(int(pid))
            item["pane"] = {**witness, "session": sid, "window": wid, "pane": pane_id}
            item["clients"] = sorted(clients.get(sid, []), key=lambda client: client["pid"])
            if environment is not None and profile not in versions:
                prepared = json.loads(policy)
                executable = Path(prepared["executable"])
                meta = executable.stat()
                require([meta.st_dev, meta.st_ino] == prepared["executable_identity"],
                        "Provider executable changed since launch")
                displayed = subprocess.check_output(
                    [executable, "--version"], env={**environment, "PATH": prepared["path"]},
                    cwd="/", text=True, timeout=10,
                ).strip()
                version = re.fullmatch(r"(?:codex-cli )?(\d+\.\d+\.\d+(?:[-+][\w.-]+)?)(?: \(Claude Code\))?", displayed)
                if not version:
                    raise Hold("Provider version unavailable in the recorded service environment")
                versions[profile] = version[1]
    return {"operation_set": token(rows), "operations": observed, "provider_versions": versions,
            "client_count": sum(map(len, clients.values()))}


def desktop(run, request):
    peer, reply = ipc(run / "agent.sock", {
        "product": {"op": "desktop_session", "request": request},
    })
    require(peer == health(run) and reply["product"]["result"] == "desktop_session",
            "Desktop response did not come from the installed agent")
    return reply["product"]["response"]


def history(run):
    rows = {}
    cursor = None
    for _ in range(8):
        result = desktop(run, {"op": "history", "cursor": cursor})
        require(result["result"] == "history", "Unexpected typed history result")
        for row in result["rows"]:
            rows[row["session_id"]] = {
                name: row[name] for name in (
                    "runtime_id", "origin", "operation_id", "observation", "title_revision",
                    "source_id", "original_owner",
                )
            }
            rows[row["session_id"]]["title_digest"] = token(row["display_name"])
            stop = row["stop_operation"]
            rows[row["session_id"]]["stop_status"] = stop["status"] if stop else None
        cursor = result["next_cursor"]
        if cursor is None:
            return rows
    raise Hold("History exceeds the disposable acceptance scope")


def installed_run():
    home = Path(pwd.getpwuid(os.getuid()).pw_dir)
    return home / "Library/Application Support" / IDENTIFIER / "run"


def installed_sample(event, record):
    run = installed_run()
    home = Path(pwd.getpwuid(os.getuid()).pw_dir)
    if event == "repair_unavailable":
        try:
            health(run)
        except (FileNotFoundError, ConnectionError, TimeoutError):
            pass
        else:
            raise Fail("Agent remained reachable during the unavailable sample")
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
        return {**observed, "operation_set": token(operation_rows(run.parent / "catalog"))}
    agent, environment = agent_sample(run, record)
    tmux_meta = tmux.stat()
    require(agent["tmux_file"] == {"device": tmux_meta.st_dev, "inode": tmux_meta.st_ino},
            "Dedicated tmux differs from the registered executable")
    return {**observed, "agent": agent, "history": history(run),
            "readiness": desktop(run, {"op": "provider_readiness"}),
            **operations(run.parent / "catalog", run, tmux, environment)}


def w1_sample(manifest, event):
    lab = W1Record(private_path(manifest, existing=True))
    tmux = Path(lab.tmux)
    pid = lab.loaded_pid("agent")
    path, identity = process(pid)
    require(path == lab.host, "W1 peer executable changed")
    loaded = executable_witness(path, identity)
    digest = sha256(path)
    require(process(pid) == (path, identity) and executable_witness(path, identity) == loaded,
            "W1 peer changed during executable capture")
    result = {"source_digest": sha256(lab.manifest), "peer": {**identity, "executable_sha256": digest}}
    result["tmux"] = tmux_sample(tmux, lab.state, resolve_launch=True)
    require(result["tmux"]["pid"] == lab.loaded_pid("tmux"), "W1 dedicated tmux changed")
    if event == "w1_refusal":
        try:
            health(lab.state)
        except (ConnectionError, TimeoutError):
            clients = tmux_command(tmux, lab.state, "list-clients", "-F", "#{client_pid}")
            result["client_count"] = len(clients.splitlines())
            return result
        raise Fail("W1 peer remained reachable during refusal")
    require(health(lab.state) == pid, "W1 health peer changed")
    return {**result, **operations(lab.catalog, lab.state, tmux)}


def native_control(read, status, current):
    if (field(read, "closed") is not False
            or any(read.get(name) is not None for name in ("geometry", "paste_admission", "paste_completion"))):
        raise Hold("Native View control has not settled")
    acknowledgement = field(read, "acknowledgement")
    terminal = field(status, "terminal")
    require(field(acknowledgement, "terminal") == terminal,
            "Native control sample belongs to another View")
    if any(name not in observation for observation in (acknowledgement, status, current)
           for name in ("epoch", "committed")):
        raise Hold("Missing native control authority metadata")
    require(all(acknowledgement[name] == status[name] == current[name]
                for name in ("epoch", "committed")), "Native control acknowledgement is stale")
    writable = field(read, "writable")
    incarnation = read.get("paste_incarnation")
    epoch = current["epoch"]
    require((writable is True and identifier(incarnation) and isinstance(epoch, dict)
             and epoch.get("agent") == terminal["agent_epoch"] and identifier(epoch.get("owner")))
            or (writable is False and incarnation is None), "Invalid native control sample")
    return {"terminal": terminal, "writable": writable, "epoch": current["epoch"],
            "committed": current["committed"], "incarnation": incarnation}


def native_target(row):
    pane = field(row, "pane")
    return {"runtime_id": row["runtime"], "generation": field(row, "target_generation"),
            **{name: field(pane, name) for name in ("session", "window", "pane", "pid")},
            "process_start": field(pane, "birth")}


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


def terminal_samples(run, sample, status_path, *, app=None, check_control, pre_quit=False):
    entries = load(status_path)
    if not isinstance(entries, list) or not entries:
        raise Hold("Missing native View binding")
    require(len(entries) == 1, "Expected one selected native View")
    entry = entries[0]
    status = field(entry, "status")
    terminal = field(status, "terminal")
    runtime = field(field(terminal, "target"), "runtime_id")
    row = field(sample["operations"], runtime)
    require(identifier(field(terminal, "view_id")) and identifier(field(terminal, "agent_epoch"))
            and terminal["target"] == native_target(row), "Native View target did not match the live managed pane")
    owner = field(entry, "app")
    pid = field(owner, "pid")
    app_path, app_identity = process(pid)
    require(owner == app_identity, "Native View owner did not match the live app process")
    executable = executable_witness(app_path, owner)
    if app is None:
        bundle = app_path.parents[2]
        require(bundle.name == APP and app_path.parent == bundle / "Contents/MacOS",
                "W1 View owner is outside the W1 app bundle")
        with (bundle / "Contents/Info.plist").open("rb") as stream:
            info = plistlib.load(stream)
        require(info["CFBundleIdentifier"] == IDENTIFIER and info["CFBundleExecutable"] == app_path.name,
                "Unexpected W1 app executable")
        binary_digest = sha256(app_path)
    else:
        require(owner == field(app, "process"), "Native View belongs to another app process")
        binary_digest = field(field(app, "bundle"), "binary_sha256")
    require(field(entry, "binary_sha256") == binary_digest, "Native View build did not match the app")
    client = field(entry, "client")
    client_path, client_identity = process(field(client, "pid"))
    require(client == client_identity == one_view(row) and client["ppid"] == pid
            and field(sample["tmux"]["process"], "path_digest") == token(str(client_path)),
            "Native View did not own the observed tmux client")
    peer, reply = ipc(run / "agent.sock", {"op": "terminal_status", "terminal": terminal})
    require(peer == health(run) and reply["result"] == "terminal_status"
            and reply["status"]["terminal"] == terminal,
            "The original host did not corroborate the native View target")
    verified = {"terminal": terminal, "client": client, "app": owner, "binary_sha256": binary_digest}
    if pre_quit:
        verified["saved_tabs"] = saved_tabs(field(entry, "saved_tabs"), sample["operations"], runtime)
    if check_control:
        verified["authority"] = {name: reply["status"].get(name) for name in ("epoch", "committed")}
        verified["control"] = native_control(field(entry, "read"), status, reply["status"])
    require(process(pid) == (app_path, owner) and executable_witness(app_path, owner) == executable
            and process(client["pid"]) == (client_path, client),
            "Native View app or tmux client changed during capture")
    return {runtime: verified}


def capture(event, record, digest, manifest, status_path=None):
    if sys.platform != "darwin" or os.getuid() == 0:
        raise Hold("Requires a logged-in macOS user")
    if Path("/dev/console").stat().st_uid != os.getuid():
        raise Hold("User does not own the active macOS console")
    if event == "w1_launch":
        require(not os.path.lexists(installed_run()), "W3 run state already exists before the W1 launch")
    sample = {"event": event, "run_id": record["run_id"], "producer_sha256": digest}
    if event == "repair_unavailable":
        sample["installed"] = installed_sample(event, record)
    if event in W1_EVENTS or event in REPAIR_EVENTS:
        if manifest is None:
            raise Hold("Missing private W1 source record")
        original = w1_sample(manifest, event)
        if event in REPAIR_EVENTS:
            sample["unrelated_tmux"] = original["tmux"]
        else:
            sample["w1"] = original
    if event not in ("w1_launch", "repair_unavailable"):
        sample["installed"] = installed_sample(event, record)
    if "view" in GUI_FIELDS.get(event, ()) or event == "before_quit":
        if status_path is None:
            raise Hold(f"Missing native View status for {event}")
        if event in ("w1_launch", "w1_open"):
            selected = sample["w1"]
            run = W1Record(private_path(manifest, existing=True)).state
        else:
            selected = sample["installed"]
            run = installed_run()
        app = sample["installed"]["app"] if event != "w1_launch" else None
        sample["views"] = terminal_samples(run, selected, status_path, app=app,
                                           check_control=event in CONTROL_EVENTS, pre_quit=event == "before_quit")
    return {**sample, "captured_ns": time.time_ns()}


def live_provider(sample, provider=None):
    rows = [row for row in field(sample, "operations").values()
            if provider is None or row["provider"] == provider]
    require(len(rows) == 1, "Expected exactly one managed launch in the provider leg")
    field(rows[0], "pane")
    return rows[0]


def pair(row):
    return [row["session"], row["runtime"]]


def managed_launch_set(sample):
    observed = field(sample, "operation_set")
    require(hex_id(observed), "Invalid managed launch-set digest")
    return observed


def same_runtime(before, after):
    require({k: v for k, v in before.items() if k != "clients"}
            == {k: v for k, v in after.items() if k != "clients"},
            "Managed operation or live Runtime witness changed")


def one_view(row):
    clients = field(row, "clients")
    require(len(clients) == 1, "Expected exactly one live tmux client for this View")
    return clients[0]


def fresh_view(gui, seen):
    view = field(gui, "view")
    require(identifier(view) and view not in seen, "View ID is invalid or reused")
    seen.add(view)
    return view


def checked_view(capture, row, expected, *, owner=None):
    views = field(capture, "views")
    observed = field(views, row["runtime"])
    terminal = field(observed, "terminal")
    app = field(observed, "app")
    client = field(observed, "client")
    require(len(views) == 1 and field(terminal, "view_id") == expected
            and identifier(field(terminal, "agent_epoch")) and field(terminal, "target") == native_target(row)
            and client == one_view(row) and field(client, "ppid") == field(app, "pid"),
            "GUI View ID did not match the native target, app and client")
    binary_digest = field(observed, "binary_sha256")
    require(hex_id(binary_digest), "Invalid native View build identity")
    if capture["event"] != "w1_launch":
        installed = capture["installed"]["app"]
        require(app == field(installed, "process") and binary_digest == field(installed["bundle"], "binary_sha256"),
                "Native View owner or build differs from the installed app")
        for other in field(capture["installed"], "operations").values():
            if other["runtime"] != row["runtime"]:
                require(not field(other, "clients"), "Unselected Runtime has a live attachment")
    if owner is not None:
        control = field(observed, "control")
        authority = field(observed, "authority")
        require(field(control, "terminal") == terminal and field(control, "writable") is owner
                and "incarnation" in control and "epoch" in control and "epoch" in authority
                and control["epoch"] == authority["epoch"]
                and field(control, "committed") == field(authority, "committed")
                and ((owner and identifier(control["incarnation"]) and control["epoch"] is not None)
                     or (not owner and control["incarnation"] is None)),
                "Native control did not match the current View")
    return observed


def history_row(sample, row):
    history_rows = field(sample, "history")
    require(row["session"] in history_rows, "Durable Session history row is absent")
    observed = history_rows[row["session"]]
    require([row["runtime"], row["operation"]] ==
            [field(observed, "runtime_id"), field(observed, "operation_id")],
            "History points to a different Runtime or operation")
    return observed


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
                require(field(agent, "helper_sha256") == record["bundle"]["helper_sha256"]
                        and identifier(field(agent, "registration"))
                        and identifier(field(agent, "instance")), "Unverified agent identity")
    samples = {event: captures[event]["installed"] for event in EVENTS[1:]}
    setup = samples["setup"]
    for name, sample in samples.items():
        for key in ("run_digest", "support_digest"):
            require(field(sample, key) == field(setup, key), "Installed support or run path changed")
        for key in ("process", "socket_digest", "executable_sha256", "executable_version", "server_version"):
            require(field(field(sample, "tmux"), key) == field(field(setup, "tmux"), key),
                    "Dedicated W3 tmux instance or executable changed")
        if name != "repair_unavailable":
            require(field(sample["agent"], "registration") == setup["agent"]["registration"],
                    "Installed registration changed")

    true_fields(gui["setup"], "ordinary", "setup_completed", "enrolled")
    require(gui["w1_open"]["diagnostics"] == DIAGNOSTICS, "Five diagnostic categories were not confirmed")
    for event in ("setup", "before_quit", "relaunch"):
        readiness = field(samples[event], "readiness")
        require(readiness == {"result": "provider_readiness", **dict.fromkeys(PROVIDERS, "ready")},
                "Typed provider readiness did not confirm both providers")
    true_fields(gui["w1_before_open"], "ordinary")
    w1_relaunch = field(samples["w1_before_open"]["app"], "process")
    require(field(setup["app"], "process") != w1_relaunch,
            "W1 continuity did not cross an installed app relaunch")
    for event in ("w1_open", "w1_refusal", "w1_resumed"):
        require(field(samples[event]["app"], "process") == w1_relaunch,
                "W1 continuity or refusal did not occur in the observed relaunch")

    seen = set()
    fresh_view(gui["w1_launch"], seen)
    w1 = field(captures["w1_launch"], "w1")
    original = live_provider(w1)
    original_client = one_view(original)
    checked_view(captures["w1_launch"], original, gui["w1_launch"]["view"])
    for event in ("setup", "w1_before_open", "w1_open", "w1_refusal", "w1_resumed"):
        current = field(captures[event], "w1")
        require(field(current, "source_digest") == field(w1, "source_digest")
                and field(current, "peer") == field(w1, "peer"), "Original W1 source or peer changed")
        require(field(current, "tmux") == field(w1, "tmux"), "W1 dedicated server changed")
        if event != "w1_refusal":
            same_runtime(original, live_provider(current))
            require(managed_launch_set(current) == managed_launch_set(w1),
                    "W1 operation set changed")
        else:
            require(field(current, "client_count") == 0, "Unavailable W1 Open attached a tmux client")
        require(managed_launch_set(samples[event]) == managed_launch_set(setup)
                and not field(samples[event], "operations"),
                "W3 managed launch occurred during W1 continuity")
    require(not field(live_provider(captures["w1_before_open"]["w1"]), "clients"),
            "Old W1 View did not detach")
    require(one_view(live_provider(captures["w1_open"]["w1"])) != original_client
            and field(samples["w1_open"], "client_count") == 0,
            "W1 Open reused the original attachment or used the W3 service")
    opened = history_row(samples["w1_open"], original)
    refused = history_row(samples["w1_refusal"], original)
    require(opened["origin"] == refused["origin"] == "enrolled_w1"
            and field(opened, "source_id") == field(refused, "source_id")
            and opened["observation"] == "running" and refused["observation"] == "unavailable"
            and field(field(opened, "original_owner"), "agent_pid") == w1["peer"]["pid"],
            "W1 history did not corroborate the original peer and refusal")
    owner = opened["original_owner"]
    require([owner[name] for name in ("session_id", "runtime_id", "operation_id", "workspace_id")]
            == [original[name] for name in ("session", "runtime", "operation", "workspace")],
            "Original W1 owner reported a different operation or Session")
    true_fields(gui["w1_open"], "history_open", "read_only", "non_model")
    fresh_view(gui["w1_open"], seen)
    checked_view(captures["w1_open"], live_provider(captures["w1_open"]["w1"]),
                 gui["w1_open"]["view"], owner=False)
    true_fields(gui["w1_refusal"], "history_retained", "unavailable", "attach_refused")
    require(gui["w1_refusal"]["attached_views"] == [], "Unavailable W1 Open attached a View")
    require(not field(live_provider(captures["w1_resumed"]["w1"]), "clients"),
            "A W1 attachment remained after the unavailable Open")

    before_quit = samples["before_quit"]
    launched = {}
    last_views = {}
    for provider_name in PROVIDERS:
        event = provider_name + "_create"
        launched[provider_name] = live_provider(samples[event], provider_name)
        one_view(launched[provider_name])
        true_fields(gui[event], "non_model")
        fresh_view(gui[event], seen)
        require(samples[event]["app"]["process"] == before_quit["app"]["process"] == w1_relaunch,
                "Provider selection did not occur in the pre-quit app lifetime")
        last_views[provider_name] = checked_view(captures[event], launched[provider_name], gui[event]["view"])
        same_runtime(launched[provider_name], live_provider(before_quit, provider_name))
        version = field(field(before_quit, "provider_versions"), provider_name)
        require(isinstance(version, str) and bool(version), "Invalid provider version witness")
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
    require(samples["view_reopen"]["app"]["process"] == before_quit["app"]["process"],
            "Reopen did not occur in the pre-quit app lifetime")
    last_views[reopened["provider"]] = checked_view(captures["view_reopen"], reopened_runtime, reopened["view"])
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
    selected_witness = checked_view(captures["before_quit"], live_provider(before_quit, selected),
                                    saved["views"][selected])
    persisted = saved_tabs(field(selected_witness, "saved_tabs"), before_quit["operations"],
                           launched[selected]["runtime"])
    require([tab["sessionId"] for tab in persisted["open"]] == saved["order"]
            and persisted["active"] == saved["selected"],
            "Observed tab order or selection differed from the saved preferences")
    require(all(field(selected_witness, key) == value for key, value in last_views[selected].items()),
            "Selected View changed before the pre-quit snapshot")
    true_fields(restored, "ordinary", "read_only")
    require(restored["order"] == saved["order"] and restored["selected"] == saved["selected"]
            and saved["selected"] in saved["order"] and restored["attached"] == [saved["selected"]],
            "Tab order, selection or selected-only attachment changed")
    require(before_quit["app"]["process"] != samples["relaunch"]["app"]["process"],
            "Installed app process did not change on relaunch")
    restored_view = fresh_view(restored, seen)
    selected_runtime = live_provider(samples["relaunch"], selected)
    selected_client = one_view(selected_runtime)
    checked_view(captures["relaunch"], selected_runtime, restored_view, owner=False)
    other = next(name for name in PROVIDERS if name != selected)
    require(not field(live_provider(samples["relaunch"], other), "clients"),
            "Unselected restored tab attached")
    control = gui["fresh_control"]
    true_fields(control, "host_granted")
    require(control["previous_view"] == restored_view
            and one_view(live_provider(samples["fresh_control"], selected)) != selected_client,
            "Fresh control did not replace the selected read-only View")
    fresh_view(control, seen)
    checked_view(captures["fresh_control"], live_provider(samples["fresh_control"], selected),
                 control["view"], owner=True)

    baseline_launches = managed_launch_set(before_quit)
    for event in EVENTS[EVENTS.index("relaunch"):]:
        require(managed_launch_set(samples[event]) == baseline_launches,
                f"Managed launch records changed at {event}")

    open_events = ("claude_code_open", "codex_open")
    for event in ("relaunch", "fresh_control", *open_events):
        sample = samples[event]
        require(field(sample["app"], "process") == field(samples["relaunch"]["app"], "process"),
                "Provider history Open did not occur in the observed relaunch")
        require(field(sample, "tmux") == field(before_quit, "tmux")
                and field(sample, "provider_versions") == field(before_quit, "provider_versions"),
                "Dedicated tmux or provider versions changed across relaunch and Open")
        for name in PROVIDERS:
            same_runtime(live_provider(before_quit, name), live_provider(sample, name))
    for name, event in zip(PROVIDERS, open_events):
        true_fields(gui[event], "history_open")
        fresh_view(gui[event], seen)
        row = live_provider(samples[event], name)
        client = one_view(row)
        checked_view(captures[event], row, gui[event]["view"])
        prior_clients = [last_views[name]["client"]]
        for previous_event in ("before_quit", "relaunch", "fresh_control"):
            prior_clients.extend(live_provider(samples[previous_event], name)["clients"])
        require(client not in prior_clients,
                "Durable history Open reused a previous attachment")
        require(history_row(samples[event], row)["observation"] == "running",
                "Durable history Open did not confirm a running Runtime")

    true_fields(gui["repair_unavailable"], "unavailable", "unrelated_tmux")
    true_fields(gui["repair"], "registration_verified", "unrelated_tmux")
    require(all(field(captures[event], "unrelated_tmux") == field(w1, "tmux")
                for event in REPAIR_EVENTS), "Unrelated W1 tmux control did not survive repair")
    prior = samples["codex_open"]
    repaired = samples["repair"]
    require(prior["agent"]["birth"] != repaired["agent"]["birth"]
            and prior["agent"]["instance"] != repaired["agent"]["instance"],
            "Repair did not produce a new agent process birth and instance")
    require(prior["tmux"] == samples["repair_unavailable"]["tmux"] == repaired["tmux"],
            "Repair changed the dedicated tmux generation")
    for name in PROVIDERS:
        same_runtime(live_provider(prior, name), live_provider(repaired, name))

    rename = gui["rename"]
    require(rename["provider"] in PROVIDERS and hex_id(rename["title_digest"]), "Invalid renamed Session witness")
    row = launched[rename["provider"]]
    peer = next(item for item in launched.values() if item != row)
    true_fields(gui["rename_relaunch"], "ordinary")
    require(samples["rename"]["app"]["process"] != samples["rename_relaunch"]["app"]["process"],
            "Rename persistence was not observed across app relaunch")
    require(history_row(repaired, row)["title_digest"] != rename["title_digest"],
            "Rename did not change the stored title")
    for event in ("rename", "rename_relaunch"):
        require(history_row(samples[event], row)["title_digest"] == rename["title_digest"]
                == gui["rename_relaunch"]["title_digest"], "Renamed title did not persist")
    true_fields(gui["stop"], "confirmed", "history_retained")
    stopped = history_row(samples["stop"], row)
    require(stopped["observation"] == "confirmed_exited" and stopped["stop_status"] == "stopped",
            "Typed history did not confirm the exact stopped Runtime")
    require("pane" not in field(field(samples["stop"], "operations"), row["runtime"]),
            "Stopped Runtime still has a live managed pane")
    same_runtime(peer, live_provider(samples["stop"], peer["provider"]))
    true_fields(gui["natural_exit"], "confirmed", "history_retained")
    exited = history_row(samples["natural_exit"], peer)
    require(exited["observation"] == "confirmed_exited" and exited["stop_status"] is None
            and history_row(samples["natural_exit"], row)["stop_status"] == "stopped",
            "Natural exit or retained Stop history was not confirmed")
    require(all("pane" not in field(field(samples["natural_exit"], "operations"), item["runtime"])
                for item in launched.values()), "A Runtime still has a live pane after Stop and natural exit")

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
        "versions": dict.fromkeys(("macos_version", "macos_build", "rustc", "cargo",
                                    "node", "npm", "host_agent"), "fixture"),
    }
    digest = hashlib.sha256((json.dumps(record, sort_keys=True, indent=2) + "\n").encode()).hexdigest()

    def uid():
        return str(uuid.uuid4())

    def identity(pid, parent=1):
        return {"pid": pid, "ppid": parent, "birth": 1, "path_digest": token("fixture binary")}

    def runtime(provider):
        return {**{field: uid() for field in ("key", "operation", "workspace", "session", "runtime")},
                "provider": provider, "target_generation": uid(),
                "pane": {**identity(42), "session": "$1", "window": "@1", "pane": "%1"}, "clients": []}

    def row(runtime, **overrides):
        return {"runtime_id": runtime["runtime"], "operation_id": runtime["operation"],
                "observation": "running", "title_digest": token(None), **overrides}

    w1, claude, codex = runtime("codex"), runtime("claude_code"), runtime("codex")
    runtimes = {item["runtime"]: item for item in (claude, codex)}
    agent = {"registration": uid(), "instance": uid(), "birth": 1, "helper_sha256": "a" * 64}
    layout = {
        "app": {"location": str(APP_PATH), "bundle": record["bundle"], "process": identity(10)},
        "labels": LABELS, "run_mode": "0700", "run_length": 70, "run_digest": token("run"),
        "support_digest": token("support"), "tmux": {
            "generation": "fixture", "process": {"pid": 42, "birth": 1},
            "socket_digest": token("socket"), "executable_sha256": token("tmux"),
            "executable_version": "tmux 3.8", "server_version": "3.8",
        },
        "macos_version": "fixture", "macos_build": "fixture", "agent": agent,
        "readiness": {"result": "provider_readiness", **dict.fromkeys(PROVIDERS, "ready")},
    }
    w1["clients"] = [identity(70, 9)]
    w1_layout = {"source_digest": token("source"), "peer": {"pid": 42},
                 "tmux": {"process": identity(42)},
                 "operation_set": token("w1 operations"), "operations": {w1["runtime"]: w1}}
    captures = {}
    gui = {}
    for index, event in enumerate(EVENTS):
        capture = {"event": event, "run_id": record["run_id"], "producer_sha256": digest,
                   "captured_ns": record["completed_ns"] + index + 1}
        if event in W1_EVENTS:
            capture["w1"] = copy.deepcopy(w1_layout)
        if event != "w1_launch":
            sample = capture["installed"] = copy.deepcopy(layout)
            sample["app"]["process"] = identity(10 if event == "setup" else 11)
            active = ({} if event in W1_EVENTS else {claude["runtime"]: claude}
                      if event == "claude_code_create" else runtimes)
            sample["operations"] = copy.deepcopy(active)
            sample["client_count"] = 0
            sample["operation_set"] = token(list(active))
            sample["provider_versions"] = dict.fromkeys(PROVIDERS, "1.2.3")
            sample["history"] = {item["session"]: row(item) for item in active.values()}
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
    for event, status in (("w1_open", "running"), ("w1_refusal", "unavailable")):
        sample(event)["history"][w1["session"]] = row(
            w1, origin="enrolled_w1", source_id=source_id, observation=status, original_owner={
                "agent_pid": 42, "session_id": w1["session"], "runtime_id": w1["runtime"],
                "operation_id": w1["operation"], "workspace_id": w1["workspace"],
            })
    gui["w1_open"]["diagnostics"] = DIAGNOSTICS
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
    for event in ("rename", "rename_relaunch"):
        sample(event)["history"][claude["session"]]["title_digest"] = title
    sample("rename_relaunch")["app"]["process"] = identity(13)
    for event in ("stop", "natural_exit"):
        sample(event)["operations"][claude["runtime"]].pop("pane")
        sample(event)["history"][claude["session"]].update(
            observation="confirmed_exited", stop_status="stopped")
    sample("natural_exit")["operations"][codex["runtime"]].pop("pane")
    sample("natural_exit")["history"][codex["session"]].update(
        observation="confirmed_exited", stop_status=None)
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
        witness = {"terminal": terminal, "app": app, "client": one_view(row),
                   "binary_sha256": record["bundle"]["binary_sha256"]}
        if event == "before_quit":
            witness["saved_tabs"] = {"open": [{"sessionId": tab["session"], "runtimeId": tab["runtime"]}
                                              for tab in (claude, codex)], "active": codex["session"]}
        if event in CONTROL_EVENTS:
            authority = {"epoch": {"agent": agent_epoch, "owner": uid()} if writable else None,
                         "committed": {"revision": 1}}
            witness["authority"] = authority
            witness["control"] = {"terminal": terminal, **authority, "writable": writable,
                                  "incarnation": uid() if writable else None}
        captures[event]["views"] = {item["runtime"]: witness}
    return record, digest, captures, {"run_id": record["run_id"], "producer_sha256": digest, "events": gui}


def self_test():
    record, digest, captures, observations = fixture()
    validate_producer(record)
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
            lab.host = directory / "host-agent"
            lab.host.write_bytes(b"fixture W1 agent")
            host_identity = {"pid": 42, "birth": lab.host.stat().st_ctime_ns // 1000 + 1}
            lab.manifest = path
            lab.loaded_pid.return_value = 42
            connection.return_value.__enter__.return_value.getsockopt.return_value = 42
            tmux_identity = {"pid": 42, "birth": birth + 1}
            identities = [(lab.host, host_identity)] * 2 + [(tmux, tmux_identity)] * 2
            live_process.side_effect = identities
            assert w1_sample(path, "w1_launch")["tmux"]["executable_sha256"] == sha256(tmux)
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
        observations_path = directory / "observations.json"
        write_private(observations_path, observations)
        for event, evidence in captures.items():
            write_private(directory / f"{event}.json", evidence)
        report = directory / "report.json"
        with patch.object(sys, "argv", ["w3_installed_mac.py", "--build-record", str(path),
                                       "--build-record-sha256", expected, "--observations",
                                       str(observations_path), "--report", str(report)]), \
                patch.object(sys, "platform", "fixture"):
            assert main() == 2 and load(report)["outcome"] == "HOLD"
    assert validate_events(record, digest, captures, observations)["w3_additional_provider_starts"] == {
        "claude_code": 0, "codex": 0,
    }

    relaunch = copy.deepcopy(captures["fresh_control"]["installed"])
    runtime = live_provider(relaunch, "codex")
    witness = captures["fresh_control"]["views"][runtime["runtime"]]
    status = {"terminal": witness["terminal"], **witness["authority"]}
    read = {"closed": False, "writable": True, "acknowledgement": status,
            "paste_incarnation": witness["control"]["incarnation"]}
    owner = witness["app"]
    client = witness["client"]
    tmux_path = Path("/fixture/tmux")
    relaunch["tmux"]["process"]["path_digest"] = token(str(tmux_path))
    entry = {"status": status, "app": owner, "client": client, "read": read,
             "binary_sha256": witness["binary_sha256"]}
    unrelated = {**client, "ppid": 99}
    unmatched = {**client, "pid": 99}

    def observe(pid):
        if pid == owner["pid"]:
            return APP_PATH / "Contents/MacOS/client", owner
        return tmux_path, entry["client"]

    with patch(__name__ + ".load", return_value=[entry]), \
            patch(__name__ + ".process", side_effect=observe), \
            patch(__name__ + ".executable_witness"), \
            patch(__name__ + ".ipc", return_value=(42, {"result": "terminal_status", "status": status})), \
            patch(__name__ + ".health", return_value=42):
        def collect():
            return terminal_samples(Path("/fixture"), relaunch, None, app=relaunch["app"], check_control=True)

        assert collect()[runtime["runtime"]] == witness
        runtime["clients"] = [unmatched]
        try:
            collect()
        except Fail:
            pass
        else:
            raise AssertionError("Accepted a different client listed on the same pane")
        for expected_error, key, value in (
            (Fail, "read", {**read, "acknowledgement": {**status, "epoch": None}}),
            (Fail, "read", {**read, "paste_incarnation": None}),
            (Hold, "app", None),
            (Fail, "app", {**owner, "birth": owner["birth"] + 1}),
            (Fail, "client", unrelated),
        ):
            with patch.dict(entry, {key: value}):
                runtime["clients"] = [unrelated] if key == "client" else [client]
                try:
                    collect()
                except expected_error:
                    continue
                raise AssertionError(f"Accepted invalid native {key} evidence")

    changes = (
        (Fail, lambda c, o: o.update(run_id=str(uuid.uuid4()))),
        (Hold, lambda c, o: c.pop("w1_launch")),
        (Hold, lambda c, o: o["events"].pop("codex_open")),
        (Hold, lambda c, o: c.pop("claude_code_open")),
        (Fail, lambda c, o: c["w1_before_open"].update(captured_ns=c["setup"]["captured_ns"])),
        (Fail, lambda c, o: c["setup"]["installed"]["app"].update(bundle={})),
        (Fail, lambda c, o: c["setup"]["installed"]["agent"].update(helper_sha256="b" * 64)),
        (Fail, lambda c, o: c["codex_open"]["installed"]["tmux"].update(socket_digest=token("replacement"))),
        (Fail, lambda c, o: c["codex_open"]["installed"]["app"].update(process=5)),
        (Fail, lambda c, o: c["w1_open"]["w1"].update(operation_set=token("extra start"))),
        (Fail, lambda c, o: o["events"]["w1_refusal"].update(attached_views=["unexpected"])),
        (Fail, lambda c, o: o["events"]["claude_code_open"].update(view=o["events"]["relaunch"]["view"])),
        (Fail, lambda c, o: c["codex_open"]["installed"].update(operation_set=token("extra start"))),
        (Hold, lambda c, o: c["codex_open"]["installed"].pop("operation_set")),
        (Fail, lambda c, o: next(iter(c["fresh_control"]["views"].values()))["control"].update(writable=False)),
        (Fail, lambda c, o: next(iter(c["relaunch"]["views"].values()))["control"].update(writable=True)),
        (Hold, lambda c, o: next(iter(c["fresh_control"]["views"].values()))["control"].pop("writable")),
        (Hold, lambda c, o: next(iter(c["codex_create"]["views"].values())).pop("app")),
        (Fail, lambda c, o: next(iter(c["fresh_control"]["views"].values()))["control"].update(epoch=None)),
        (Fail, lambda c, o: live_provider(c["before_quit"]["installed"], "claude_code").update(
            clients=[next(iter(c["claude_code_create"]["views"].values()))["client"]])),
        (Fail, lambda c, o: o["events"]["before_quit"]["views"].update(claude_code=o["events"]["relaunch"]["view"])),
        (Fail, lambda c, o: next(iter(c["before_quit"]["views"].values()))["saved_tabs"]["open"].reverse()),
    )
    for event in EVENTS[EVENTS.index("repair_unavailable"):]:
        changed = copy.deepcopy(captures)
        changed[event]["installed"]["operation_set"] = token("late extra start")
        try:
            validate_events(record, digest, changed, observations)
        except Fail as error:
            assert str(error) == f"Managed launch records changed at {event}"
        else:
            raise AssertionError(f"Accepted a managed launch-set change at {event}")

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
            live_provider(changed[event][leg], provider)[field_name] = str(uuid.uuid4())
            try:
                validate_events(record, digest, changed, observations)
            except Fail:
                continue
            raise AssertionError(f"Accepted a changed {event} {field_name}")
    print("W3 installed evidence self-test: PASS")


def describe_native():
    print("""Use a clean checkout and a private evidence directory outside it (0700).
Retain the producer SHA-256 independently. Use a disposable logged-in macOS
account and application installation, tmux 3.8, and both real provider CLIs.
Open the app from Finder without lab overrides. Use non-model interaction only.

For each event, capture its live witnesses in order with:
  python3 tests/integration/w3_installed_mac.py --capture-native EVENT \\
    --build-record "$PRIVATE_DIR/w3-build.json" \\
    --build-record-sha256 "$W3_BUILD_RECORD_SHA256" \\
    --report "$PRIVATE_DIR/EVENT.json"

Add --w1-source "$PRIVATE_DIR/w1-source.json" to each event from w1_launch
through w1_resumed. Use the same copied original lab record for enrollment
and capture. Supply it again for repair_unavailable and repair so the
original W1 server serves as the unrelated tmux control. For events with a
View, including before_quit, also pass --terminal-status "$PRIVATE_DIR/status.json".
Use a private 0600 file with a one-entry JSON array. For the selected View, record:
  status          Native terminal_status result for the active View.
  app, client     Process identities from the native owner PID and that View's
                  native client PID. Each identity contains pid, ppid, birth
                  (Darwin proc_bsdinfo start time in microseconds), path_digest
                  (SHA-256 of the UTF-8 Python json.dumps of the OS executable
                  path). The capture rechecks both processes independently.
  binary_sha256   SHA-256 of the observed native owner's executable.
  saved_tabs      For before_quit only. From localStorage key
                  remote-sessions.presentation in the same app's WebView,
                  keep open (ordered sessionId/runtimeId pairs) and active
                  (selected Session ID).
  read            For w1_open, relaunch and fresh_control only. Record closed,
                  writable and any geometry, paste_admission, paste_completion
                  and paste_incarnation metadata from the settled read loop.
                  Include acknowledgement with terminal, epoch and committed
                  from that same read's native output state after grid ack.

Use a native debugger or equivalent observer with symbols or a verified address
map for the exact running executable. Check its digest against the producer for
W3. In the native bridge's live View registry, follow the selected command's
View ID to its registered View and capture its terminal and client_pid from
that same entry. For control, follow the same View's terminal_read through
read_chunk and record the control fields of its returned Chunk and the matching
Output.status. Observe the existing read loop before any control transition.
Resume normal execution for the collector's OS and host rechecks. Host echo or
a pane client listing alone cannot supply the native mapping. If the build or
observer cannot expose these fields, keep the run on HOLD. Do not copy data,
credentials, lease tokens, or raw debugger output into evidence.
Keep the managed catalog readable during Repair so the outage capture can
compare the operation digest without contacting the unavailable agent.
The captures read typed health, OS process paths and birth,
launchd registration, artifact digests, dedicated tmux and the managed
catalog and pane metadata. Each capture requires a fresh 0600 output file.
Capture the GUI fields below separately from observed app/native results.

w1_launch          In the W1 app create one real provider Session via Create.
                   Capture its settled operation with its original View alive.
                   Quit W1 normally and leave both original services running.
setup              In the installed app run normal Setup once and enroll the W1
                   record via Sessions > Add W1 sessions to history. Quit.
w1_before_open     Relaunch W3 from Finder. Capture before Open.
w1_open            Choose Open on the W1 history row. Observe a fresh read-only
                   View and the five diagnostic categories. Exercise only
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
                   dedicated server and independent tmux control still usable.
repair             Capture the verified new agent registration and both
                   original live Runtimes. Recheck unrelated tmux control.
rename             Rename one Session and capture its new title digest.
rename_relaunch    Quit, relaunch from Finder, and check its saved title.
stop               Confirm Stop of that Runtime and check its retained history
                   and the other original live Runtime.
natural_exit       Exit the other provider normally with no model request.
                   Capture its retained history. Leave the app/services up
                   for the intake to independently recheck the final state.

Save w3-observations.json with the producer's run_id and producer_sha256,
and an events object keyed by the event names below. Include only observed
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
Grade the run using the private observations plus same-directory event captures:
  python3 tests/integration/w3_installed_mac.py \\
    --build-record "$PRIVATE_DIR/w3-build.json" \\
    --build-record-sha256 "$W3_BUILD_RECORD_SHA256" \\
    --observations "$PRIVATE_DIR/w3-observations.json" \\
    --report "$PRIVATE_DIR/w3-report.json"
""")


def redact(value, salt, name=None):
    """Preserve correlations without publishing operational IDs or process metadata."""
    if isinstance(value, dict):
        return {token([salt, key]) if identifier(key) else key: redact(item, salt, key)
                for key, item in value.items()}
    if isinstance(value, list):
        return [redact(item, salt, name) for item in value]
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
    modes.add_argument("--capture-native", choices=EVENTS)
    parser.add_argument("--build-record", type=Path)
    parser.add_argument("--build-record-sha256")
    parser.add_argument("--observations", type=Path)
    parser.add_argument("--report", type=Path)
    parser.add_argument("--w1-source", type=Path)
    parser.add_argument("--terminal-status", type=Path)
    args = parser.parse_args()
    if args.self_test or args.describe_native:
        if any((args.build_record, args.build_record_sha256, args.observations, args.report, args.w1_source, args.terminal_status)):
            parser.error("Use --self-test or --describe-native on its own")
        (self_test if args.self_test else describe_native)()
        return 0
    if (not args.report or (args.capture_native and args.observations)
            or ((args.w1_source or args.terminal_status) and not args.capture_native)):
        parser.error("Specify a fresh --report and use --w1-source / --terminal-status only for capture")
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
                args.capture_native, record, digest, args.w1_source, args.terminal_status))
            print(f"W3 native capture recorded for {args.capture_native}")
            return 0
        if not args.observations:
            raise Hold("Missing private GUI observations")
        path = private_path(args.observations, existing=True)
        observations = load(path)
        captures = {}
        for event in EVENTS:
            try:
                captures[event] = load(path.parent / f"{event}.json")
            except FileNotFoundError:
                result["hold"].append(f"Missing native capture for {event}")
        if result["hold"]:
            raise Hold("Incomplete ordered installed lifecycle")
        lifecycle = validate_events(record, digest, captures, observations)
        live = capture("natural_exit", record, digest, None)["installed"]
        saved = captures["natural_exit"]["installed"]
        require(live == saved, "Current installed app, service or final history differs from the final capture")
        events = [{**captures[event], "gui": {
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
