#!/usr/bin/env python3
"""Collect and grade one build-bound installed Mac acceptance run."""

import argparse
import ctypes
import hashlib
import json
import os
from pathlib import Path
import plistlib
import re
import shutil
import socket
import sqlite3
import stat
import struct
import subprocess
import sys
import time
import uuid
from contextlib import closing

sys.dont_write_bytecode = True
sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "scripts"))
from build_installed_mac import (APP, IDENTIFIER, artifacts, output, private_path,
                                 sha256, write_private)

APP_PATH = Path("/Applications") / APP
AGENT_LABEL = IDENTIFIER + ".host-agent"
TMUX_LABEL = IDENTIFIER + ".tmux"
PROVIDERS = {"claude_code": "claude", "codex": "codex"}
DIAGNOSTICS = ["agent", "tmux", "providers", "session", "control"]
STEPS = {
    "w1_launch": "Before W3 setup, settle one real W1 Create and record original view.",
    "setup": "Open from Finder, perform one-time Setup, check diagnostics and enroll the original W1 record.",
    "w1_before_open": "Quit and relaunch normally from Finder. Before Open, capture W1 again.",
    "w1_open": "Use durable history Open on W1. Capture the fresh read-only View through the original host.",
    "w1_refusal": "Close the View, suspend only the verified disposable W1 agent, recheck history and attempt Open.",
    "before_quit": "Resume W1. Create both W3 providers in different workspaces, close/reopen a View, and record saved tabs before quit.",
    "relaunch": "Quit and relaunch normally. Capture ordered tabs, active selection, selected-only attachment and read-only status.",
    "control": "Capture a fresh host-confirmed grant for that restored View.",
    "claude_open": "Close restored tabs as needed and use durable history Open for Claude Code.",
    "codex_open": "Use durable history Open for Codex.",
    "repair": "Use Repair Agent, observe temporary unavailability, and check independent tmux control.",
    "rename": "Rename one Session, quit and reopen normally, and check persisted title.",
    "stop": "Confirm Stop on that Session and confirm history retained and the other Runtime still live.",
    "exit": "Exit the other provider naturally and check its completed history row.",
}
FIELDS = {
    "w1_launch": "view",
    "setup": "finder, no_lab_overrides, first_setup, enrolled, diagnostics, zero_model_prompts",
    "w1_before_open": "finder, ordinary_quit",
    "w1_open": "entry (history), session, runtime, view, read_only, original_host, extra_starts (0)",
    "w1_refusal": "history_retained, unavailable, attach_requests (0), view (null)",
    "before_quit": "tabs (ordered Runtime IDs), selected (Runtime ID), views (provider -> last View ID), closed_view, reopened_view, reopened_runtime",
    "relaunch": "finder, ordinary_quit, tabs, selected, attached (array of Runtime IDs), view, read_only",
    "control": "view, fresh_grant",
    "claude_open": "entry (history), session, runtime, view, extra_starts (0)",
    "codex_open": "entry (history), session, runtime, view, extra_starts (0)",
    "repair": "unavailable_during_repair, unrelated_tmux_control",
    "rename": "session, title_digest (SHA-256 of disposable title), finder, ordinary_quit",
    "stop": "session, runtime, confirmed, history_retained, other_live",
    "exit": "session, runtime, natural, history_retained, zero_model_prompts",
}


class Hold(ValueError):
    """A required observation was unavailable."""


def require(condition, message):
    if not condition:
        raise ValueError(message)


def field(data, key):
    if key not in data or data[key] is None:
        raise Hold(f"Missing observation: {key}")
    return data[key]


def identifier(value):
    require(isinstance(value, str) and str(uuid.UUID(value)) == value
            and uuid.UUID(value).int != 0, "Invalid stable identifier")
    return value


def digest_text(value):
    return hashlib.sha256(value.encode()).hexdigest()


def producer(path, expected):
    raw = private_path(path, existing=True).read_bytes()
    require(hashlib.sha256(raw).hexdigest() == expected, "Producer digest mismatch")
    record = json.loads(raw)
    require(record["schema"] == 1, "Unsupported producer record")
    identifier(record["run_id"])
    require(0 < time.time_ns() - record["produced_at"] < 7 * 86400 * 10**9,
            "Producer record is stale or future-dated")
    for key in ("revision", "tree"):
        require(re.fullmatch(r"[a-f0-9]{40}", record["source"][key]), "Invalid Git identity")
    require(record["artifacts"]["bundle_id"] == IDENTIFIER, "Wrong producer bundle ID")
    for key in ("bundle_sha256", "binary_sha256", "resources_sha256", "helper_sha256"):
        require(re.fullmatch(r"[a-f0-9]{64}", record["artifacts"][key]), "Invalid artifact digest")
    for key in ("macos", "macos_build", "rustc", "cargo", "node", "npm", "tauri", "host_agent"):
        require(bool(record["versions"][key]), "Missing producer version")
    return record


def process(pid):
    require(type(pid) is int and pid > 0, "Invalid process ID")
    libproc = ctypes.CDLL("/usr/lib/libproc.dylib", use_errno=True)
    def birth():
        layout = struct.Struct("@12I48s6I2Q")
        info = ctypes.create_string_buffer(layout.size)
        if libproc.proc_pidinfo(pid, 3, 0, info, len(info)) != len(info):
            raise Hold("Process birth unavailable")
        values = layout.unpack(info.raw)
        require(values[3] == pid and values[5] == os.getuid(), "Process ownership changed")
        return values[-2] * 1_000_000 + values[-1]

    started = birth()
    buf = ctypes.create_string_buffer(4096)
    if not libproc.proc_pidpath(pid, buf, len(buf)):
        raise Hold("Process executable unavailable")
    require(started == birth(), "Process changed during observation")
    return Path(os.fsdecode(buf.value)), {"pid": pid, "birth": started}


def ipc(endpoint, payload, peer=True, timeout=3):
    meta = endpoint.lstat()
    require(stat.S_ISSOCK(meta.st_mode) and meta.st_uid == os.getuid()
            and not meta.st_mode & 0o077, "Expected a private owned socket")
    with socket.socket(socket.AF_UNIX) as connection:
        connection.settimeout(timeout)
        connection.connect(str(endpoint))
        libsystem = ctypes.CDLL(None, use_errno=True)
        uid, gid = ctypes.c_uint(), ctypes.c_uint()
        require(libsystem.getpeereid(connection.fileno(), ctypes.byref(uid), ctypes.byref(gid)) == 0
                and uid.value == (os.getuid() if peer else 0), "Unexpected socket peer owner")
        pid = connection.getsockopt(0, 2) if peer else None
        connection.sendall(json.dumps(payload).encode() + b"\n")
        with connection.makefile("rb") as stream:
            return pid, json.loads(stream.readline(1024 * 1024))


def health(run):
    peer, reply = ipc(run / "agent.sock", {"op": "health"})
    require(reply == {"result": "health", "agent_pid": peer, "remote_execution_enabled": False},
            "Health did not match the private socket peer")
    return peer


def job_pid(label):
    detail = output("/bin/launchctl", "print", f"gui/{os.getuid()}/{label}")
    match = re.search(r"^\s*pid = ([0-9]+)$", detail, re.MULTILINE)
    if not match:
        raise Hold("Loaded launchd PID unavailable")
    return int(match[1])


def identity(path):
    info = path.stat()
    return {"device": info.st_dev, "inode": info.st_ino}


def installed(record, app_pid):
    executable, app_process = process(app_pid)
    require(app_process["birth"] * 1000 > record["produced_at"],
            "App instance must have started after producer completion")
    require(executable == APP_PATH / record["artifacts"]["executable"],
            "Live app was not launched from the expected installed bundle")
    observed = artifacts(APP_PATH)
    require(observed == record["artifacts"], "Installed bundle differs from producer")
    support = Path.home() / "Library/Application Support" / IDENTIFIER
    run = support / "run"
    for path in (support, run):
        meta = path.lstat()
        require(stat.S_ISDIR(meta.st_mode) and meta.st_uid == os.getuid()
                and stat.S_IMODE(meta.st_mode) == 0o700 and path.resolve() == path,
                "Unexpected installed state layout or permissions")
    length = len(os.fsencode(run))
    require(length <= 80, "Installed run directory exceeds 80 bytes")
    pid = health(run)
    tmux_pid = job_pid(TMUX_LABEL)
    require(job_pid(AGENT_LABEL) == pid, "Health PID differs from installed launchd job")
    helper, agent_process = process(pid)
    helper_digest = observed["helper_sha256"]
    require(helper == support / "helpers" / f"host-agent-{helper_digest}" and not helper.is_symlink()
            and sha256(helper) == helper_digest, "Loaded staged helper differs from producer")
    tmux, _ = process(tmux_pid)
    definition = Path.home() / "Library/LaunchAgents" / f"{TMUX_LABEL}.plist"
    job = plistlib.loads(definition.read_bytes())
    require(job["Label"] == TMUX_LABEL
            and job["ProgramArguments"][:4] == [str(tmux), "-D", "-S", str(run / "tmux.sock")],
            "Dedicated tmux job does not match its executable and socket")
    binary_version = output(tmux, "-V")
    server_version, server_pid = tmux_read(tmux, run, "display-message", "-p", "#{version}|#{pid}").split("|")
    require(binary_version == "tmux 3.8" and server_version == "3.8" and int(server_pid) == tmux_pid,
            "Private tmux server or executable is not the qualified instance")
    agent_job = plistlib.loads((definition.parent / f"{AGENT_LABEL}.plist").read_bytes())
    require(agent_job["Label"] == AGENT_LABEL and agent_job["ProgramArguments"][0] == str(helper),
            "Installed agent definition differs from the running helper")
    address, = [item["SockPathName"] for item in agent_job["Sockets"].values()]
    address = Path(address)
    require(address.parent == run, "Registration socket escaped the private run directory")
    identify = {"installed": {"op": "identify"}}
    proof = ipc(address, identify, peer=False)[1]["installed"]
    proof_peer, reply = ipc(run / "agent.sock", identify)
    verified = reply["installed"]["identity"]
    require(proof == reply["installed"] and proof["result"] == "identity"
            and proof_peer == verified["pid"] == pid
            and verified["birth"] == agent_process["birth"]
            and all(verified[key] == identity(path)
                    for key, path in [("support", support), ("run", run), ("helper", helper), ("tmux", tmux)]),
            "Verified registration does not match installed agent and scope")
    macos = output("sw_vers", "-productVersion")
    build = output("sw_vers", "-buildVersion")
    require((macos, build) == (record["versions"]["macos"], record["versions"]["macos_build"]),
            "Observed macOS changed since the producer build")
    service_env = {"HOME": str(Path.home()), "PATH": agent_job["EnvironmentVariables"]["PATH"]}
    versions = {}
    for profile, command in PROVIDERS.items():
        provider = shutil.which(command, path=service_env["PATH"])
        if not provider:
            raise Hold(f"Provider unavailable from installed service PATH: {profile}")
        version = output(provider, "--version", env=service_env)
        require(re.fullmatch(r"[A-Za-z0-9 .()+_-]{1,100}", version), "Unexpected provider version output")
        versions[profile] = {"version": version, "executable_sha256": sha256(Path(provider))}
    return {
        "app_location": str(APP_PATH), "app_process": app_process, "artifacts": observed,
        "agent_label": AGENT_LABEL, "tmux_label": TMUX_LABEL,
        "agent": {**agent_process, **{key: verified[key] for key in ("registration", "instance")},
                  "registration_birth": verified["birth"]},
        "loaded_helper_sha256": sha256(helper), "packaged_helper": "Contents/Resources/host-agent",
        "support": f"~/Library/Application Support/{IDENTIFIER}", "run": f"~/Library/Application Support/{IDENTIFIER}/run",
        "run_mode": "0700", "run_length_bytes": length,
        "tmux_executable_sha256": sha256(tmux), "tmux_binary_version": binary_version,
        "tmux_server_version": server_version, "tmux_generation": generation(tmux, run),
        "macos": macos, "macos_build": build, "providers": versions,
    }, (tmux, run, support / "catalog")


def tmux_read(tmux, run, *args):
    return output(tmux, "-N", "-S", str(run / "tmux.sock"), *args)


def generation(tmux, run):
    pid, start, token = tmux_read(tmux, run, "display-message", "-p",
                                 "#{pid}|#{start_time}|#{@rs_create_generation}").split("|")
    return {"pid": int(pid), "start": int(start), "token": token}


def managed_snapshot(tmux, run, catalog):
    peer, reply = ipc(run / "agent.sock", {"op": "list"})
    require(peer == health(run) and reply["result"] == "runtimes", "Invalid live inventory")
    runtimes = {row["runtime_id"]: row for row in reply["runtimes"]}
    target_generation = generation(tmux, run)
    db = catalog / "catalog.sqlite3"
    require(db.is_file(), "Catalog unavailable")
    metadata = db.lstat()
    require(stat.S_ISREG(metadata.st_mode) and metadata.st_uid == os.getuid()
            and not metadata.st_mode & 0o077, "Expected a private owned catalog")
    with closing(sqlite3.connect(db.as_uri() + "?mode=ro", uri=True, timeout=3)) as conn:
        rows = conn.execute("""
            SELECT o.key, o.id, o.profile, o.stage, o.outcome, s.id, a.id,
                   s.workspace_id, a.target, a.nonce, a.generation, a.policy
            FROM create_operations o JOIN runtime_attempts a ON o.runtime_id=a.id
            JOIN sessions s ON s.id=a.session_id ORDER BY o.key
        """).fetchall()
        stops = []
        if conn.execute("SELECT 1 FROM sqlite_schema WHERE name='stop_operations'").fetchone():
            stops = [{"mutation": mutation, "session": session, "runtime": runtime, "state": state}
                     for mutation, session, runtime, state in conn.execute(
                         "SELECT mutation_id, session_id, runtime_id, state FROM stop_operations ORDER BY mutation_id")]
        titles = {}
        if "display_name" in {row[1] for row in conn.execute("PRAGMA table_info(sessions)")}:
            titles = {session: digest_text(title) for session, title in
                      conn.execute("SELECT id, display_name FROM sessions WHERE display_name IS NOT NULL")}
    operations = []
    for key, op, profile, stage, outcome, session, runtime, workspace, target, nonce, gen, policy in rows:
        item = {"key": key, "operation": op, "provider": json.loads(profile), "stage": stage,
                "session": session, "runtime": runtime, "workspace": workspace}
        launched = json.loads(outcome).get("Launched") if stage == "finished" and outcome else None
        item["launched"] = launched is not None
        item["live"] = None
        live = runtimes.get(runtime)
        if launched and live and not live["exited"]:
            require(live["session_id"] == session and live["operation_id"] == op
                    and live["tmux_name"] == target and json.loads(gen) == target_generation,
                    "Managed inventory disagrees with the durable operation")
            pane = live["pane_id"]
            fmt = "#{session_id}|#{window_id}|#{pane_id}|#{pane_pid}|#{pane_dead}|#{@rs_create_nonce}"
            sid, wid, got_pane, pid, dead, stamp = tmux_read(
                tmux, run, "display-message", "-p", "-t", pane, fmt).split("|")
            require(got_pane == pane and dead == "0" and int(pid) == live["pane_pid"]
                    and stamp == f"{nonce}:{sid}:{wid}:{pane}:{pid}"
                    and launched["identity"] == {"session": sid, "window": wid, "pane": pane, "pid": int(pid)},
                    "Managed launch stamp disagrees with the live target")
            _, witness = process(int(pid))
            item["live"] = {"generation": target_generation, "session": sid, "window": wid,
                            "pane": pane, **witness}
            item["provider_executable_sha256"] = sha256(Path(json.loads(policy)["executable"]))
        operations.append(item)
    require(generation(tmux, run) == target_generation, "Tmux changed during observation")
    return {"operations": operations, "title_digests": titles, "stops": stops}


def history(run):
    rows = []
    cursor = None
    for _ in range(16):
        _, reply = ipc(run / "agent.sock", {"product": {
            "op": "desktop_session", "request": {"op": "history", "cursor": cursor},
        }}, timeout=10)
        page = reply["product"]["reply"]
        require(page["result"] == "history", "Typed history unavailable")
        for row in page["rows"]:
            rows.append({**{key: row[key] for key in ("session_id", "runtime_id", "operation_id",
                                                     "origin", "observation")},
                         "owner_pid": (row["original_owner"] or {}).get("agent_pid")})
        cursor = page["next_cursor"]
        if cursor is None:
            return rows
    raise Hold("Disposable history exceeds capture limit")


def history_row(event, pair, state, origin, owner=None):
    found = [row for row in field(event, "history") if row["session_id"] == pair["session"]]
    require(found == [{"session_id": pair["session"], "runtime_id": pair["runtime"],
                       "operation_id": pair["operation"], "observation": state,
                       "origin": origin, "owner_pid": owner}], "Typed history witness disagrees")


def app_clients(tmux, run, app_pid):
    clients = []
    for line in tmux_read(tmux, run, "list-clients", "-F", "#{client_pid}|#{session_id}|#{pane_id}").splitlines():
        pid, session, pane = line.split("|")
        parent = output("/bin/ps", "-p", pid, "-o", "ppid=")
        if parent == str(app_pid):
            executable, witness = process(int(pid))
            require(executable == tmux, "Attached client executable changed")
            clients.append({**witness, "session": session, "pane": pane})
    return sorted(clients, key=lambda item: item["pid"])


def attachment(event, pair):
    live = pair["live"]
    found = [client for client in field(event, "clients")
             if (client["session"], client["pane"]) == (live["session"], live["pane"])]
    require(len(found) == 1, "Exact app-owned tmux attachment was not observed")
    return found[0]


def w1_snapshot(source, *, unavailable=False, app_pid=None):
    from runtime_lab import W1Record

    route = W1Record(source)
    pid = job_pid(route.prefix + ".agent")
    helper, process_id = process(pid)
    require(helper == route.host, "W1 loaded helper does not match the original source")
    evidence = {"source_sha256": sha256(source), "peer": {**process_id, "helper_sha256": sha256(helper)}}
    if app_pid is not None:
        evidence["clients"] = app_clients(Path(route.tmux), route.state, app_pid)
    if unavailable:
        try:
            health(route.state)
        except TimeoutError:
            return evidence
        raise ValueError("W1 agent still answers health during unavailable check")
    require(health(route.state) == pid, "W1 live peer differs from its original job")
    return {**evidence, **managed_snapshot(Path(route.tmux), route.state, route.catalog)}


def capture(record, expected, destination, source):
    if sys.platform != "darwin" or not sys.stdin.isatty():
        raise Hold("An interactive logged-in Mac is required for native collection")
    private_path(destination)
    if (Path.home() / "Library/Application Support" / IDENTIFIER).exists():
        raise Hold("A fresh, isolated installed support directory is required before W1 launch capture")
    events = []
    for name, instructions in STEPS.items():
        print(f"{name} — {instructions}\nFields: {FIELDS[name]}", flush=True)
        gui = json.loads(input("Operator JSON (include app_pid): "))
        event = {"step": name, "gui": gui, "at": time.time_ns()}
        if name == "w1_launch":
            executable, _ = process(field(gui, "app_pid"))
            require(executable.parents[2].name == APP and executable.parents[2] != APP_PATH,
                    "The original W1 View must be captured from the separate W1 app")
        else:
            event["installed"], scope = installed(record, field(gui, "app_pid"))
            event["w3"] = managed_snapshot(*scope)
            event["history"] = history(scope[1])
            event["clients"] = app_clients(*scope[:2], gui["app_pid"])
        if name in ("w1_launch", "setup", "w1_before_open", "w1_open", "w1_refusal", "before_quit"):
            event["w1"] = w1_snapshot(source, unavailable=name == "w1_refusal",
                                     app_pid=field(gui, "app_pid") if name in
                                     ("w1_launch", "w1_open", "w1_refusal") else None)
        events.append(event)
    write_private(destination, {"schema": 1, "run_id": record["run_id"], "producer_sha256": expected,
                                "source_record": str(source), "events": events})


def zero(data, key):
    value = field(data, key)
    require(type(value) is int and value == 0, f"Expected zero: {key}")


def yes(data, *keys):
    for key in keys:
        require(field(data, key) is True, f"Observation did not pass: {key}")


def same_operations(first, last):
    stable = ("key", "operation", "provider", "stage", "session", "runtime", "workspace", "launched")
    require([[field(row, key) for key in stable] for row in first]
            == [[field(row, key) for key in stable] for row in last],
            "Managed operation set or launch outcome changed")


def live_pair(operations, provider):
    found = [row for row in operations if row["provider"] == provider]
    require(len(found) == 1, "Expected exactly one managed operation for the provider")
    row = found[0]
    yes(row, "launched")
    for key in ("key", "operation", "session", "runtime", "workspace"):
        identifier(field(row, key))
    live = field(row, "live")
    identifier(field(field(live, "generation"), "token"))
    for key, prefix in (("session", "$"), ("window", "@"), ("pane", "%")):
        require(re.fullmatch(re.escape(prefix) + r"[0-9]+", field(live, key)), "Invalid tmux target")
    require(type(field(live, "pid")) is int and live["pid"] > 0 and bool(field(live, "birth")),
            "Invalid pane process witness")
    return row


def validate(record, expected, observations):
    require(field(observations, "schema") == 1, "Unsupported observations schema")
    require(field(observations, "run_id") == record["run_id"]
            and field(observations, "producer_sha256") == expected, "Run or build digest mismatch")
    events = field(observations, "events")
    names = [field(event, "step") for event in events]
    if any(step not in names for step in STEPS):
        raise Hold("Missing ordered observations: " + ", ".join(step for step in STEPS if step not in names))
    require(names == list(STEPS), "Events are duplicated or out of order")
    timestamps = [record["produced_at"], *[field(event, "at") for event in events], time.time_ns()]
    require(all(before < after for before, after in zip(timestamps, timestamps[1:])),
            "Observations are stale or out of order")
    by_step = dict(zip(names, events))
    gui = {name: field(event, "gui") for name, event in by_step.items()}
    native = {name: field(event, "installed") for name, event in by_step.items() if name != "w1_launch"}
    for sample in native.values():
        require(field(sample, "artifacts") == record["artifacts"]
                and field(sample, "loaded_helper_sha256") == record["artifacts"]["helper_sha256"],
                "Observed app or loaded helper differs from producer")
        for key in ("tmux_executable_sha256", "macos", "macos_build", "providers"):
            require(field(sample, key) == field(native["setup"], key), "Installed prerequisites changed")
    require(native["setup"]["app_process"] != native["w1_before_open"]["app_process"]
            and native["before_quit"]["app_process"] != native["relaunch"]["app_process"]
            and native["repair"]["app_process"] != native["rename"]["app_process"],
            "Ordinary relaunch requires a fresh app process")
    for name, anchor in (("w1_open", "w1_before_open"), ("w1_refusal", "w1_before_open"),
                         ("control", "relaunch"), ("claude_open", "relaunch"),
                         ("codex_open", "relaunch"), ("repair", "relaunch"),
                         ("stop", "rename"), ("exit", "rename")):
        require(native[name]["app_process"] == native[anchor]["app_process"], "Unexpected app restart")
    yes(gui["setup"], "finder", "no_lab_overrides", "first_setup", "enrolled")
    require(field(gui["setup"], "diagnostics") == DIAGNOSTICS, "Five diagnostic classes required")
    zero(gui["setup"], "zero_model_prompts")
    yes(gui["w1_before_open"], "finder", "ordinary_quit")
    w1_steps = ("w1_launch", "setup", "w1_before_open", "w1_open", "w1_refusal", "before_quit")
    w1 = {name: field(by_step[name], "w1") for name in w1_steps}
    original = w1["w1_launch"]
    original_ops = field(original, "operations")
    require(len(original_ops) == 1 and original_ops[0]["provider"] in PROVIDERS,
            "Expected a separately seeded, settled W1 provider launch")
    w1_provider = original_ops[0]["provider"]
    original_pair = live_pair(original_ops, w1_provider)
    require(original_pair["live"]["birth"] * 1000 < by_step["w1_launch"]["at"],
            "Original W1 process did not exist at the pre-setup launch checkpoint")
    for sample in w1.values():
        for key in ("source_sha256", "peer"):
            require(field(sample, key) == field(original, key), "W1 source or original peer changed")
    for name in ("setup", "w1_before_open", "w1_open", "before_quit"):
        ops = field(w1[name], "operations")
        same_operations(original_ops, ops)
        require(live_pair(ops, w1_provider) == original_pair, "W1 Runtime witness changed")
    history_row(by_step["w1_open"], original_pair, "running", "enrolled_w1", original["peer"]["pid"])
    history_row(by_step["w1_refusal"], original_pair, "unavailable", "enrolled_w1")
    require(attachment(w1["w1_launch"], original_pair) != attachment(w1["w1_open"], original_pair)
            and field(w1["w1_refusal"], "clients") == [], "W1 attachment or refusal disagrees with tmux")
    old_view = identifier(field(gui["w1_launch"], "view"))
    w1_open = gui["w1_open"]
    require(field(w1_open, "entry") == "history"
            and field(w1_open, "session") == original_pair["session"]
            and field(w1_open, "runtime") == original_pair["runtime"]
            and identifier(field(w1_open, "view")) != old_view,
            "W1 history Open did not create a fresh View on the original pair")
    yes(w1_open, "read_only", "original_host")
    zero(w1_open, "extra_starts")
    refusal = gui["w1_refusal"]
    yes(refusal, "history_retained", "unavailable")
    zero(refusal, "attach_requests")
    if "view" not in refusal:
        raise Hold("Missing refused View observation")
    require(refusal["view"] is None, "Unavailable W1 source attached a View")

    w3 = {name: field(field(by_step[name], "w3"), "operations") for name in native}
    for name in ("setup", "w1_before_open", "w1_open", "w1_refusal"):
        require(w3[name] == [], "W1 continuity interval must have zero W3 managed launches")
    saved = w3["before_quit"]
    require(len(saved) == 2, "Expected two W3 managed provider launches")
    pairs = {provider: live_pair(saved, provider) for provider in PROVIDERS}
    pre_setup = by_step["setup"]["at"]
    before_quit = by_step["before_quit"]["at"]
    for pair in pairs.values():
        require(pre_setup < pair["live"]["birth"] * 1000 < before_quit,
                "W3 provider process was not started between setup and the pre-quit capture")
    for key in ("session", "runtime", "workspace", "operation"):
        require(len({pair[key] for pair in pairs.values()}) == 2, "W3 launches must have distinct identities")
    for name in ("relaunch", "control", "claude_open", "codex_open", "repair", "rename"):
        same_operations(saved, w3[name])
        for provider, pair in pairs.items():
            require(live_pair(w3[name], provider) == pair, "W3 managed Runtime changed")
    for provider, pair in pairs.items():
        version_witness = native["before_quit"]["providers"][provider]
        require(version_witness["executable_sha256"] == pair["provider_executable_sha256"],
                "Measured provider version did not come from the managed executable")

    before = gui["before_quit"]
    relaunch = gui["relaunch"]
    tabs = field(before, "tabs")
    selected = field(before, "selected")
    views = field(before, "views")
    require(len(tabs) == 2 and set(tabs) == {row["runtime"] for row in pairs.values()} and selected in tabs,
            "Saved tab order must contain both W3 runtimes")
    prior_views = {identifier(field(views, provider)) for provider in PROVIDERS}
    require(len(prior_views) == 2, "Saved views must be distinct")
    prior_views.update((old_view, w1_open["view"]))
    closed = identifier(field(before, "closed_view"))
    reopened = identifier(field(before, "reopened_view"))
    reopened_pair = [pair for pair in pairs.values() if pair["runtime"] == field(before, "reopened_runtime")]
    require(len(reopened_pair) == 1 and views[reopened_pair[0]["provider"]] == reopened
            and closed not in prior_views, "Missing fresh close/reopen witness")
    prior_views.add(closed)
    yes(relaunch, "finder", "ordinary_quit", "read_only")
    require(field(relaunch, "tabs") == tabs and field(relaunch, "selected") == selected
            and field(relaunch, "attached") == [selected], "Tab selection or lazy attachment changed")
    selected_pair = next(pair for pair in pairs.values() if pair["runtime"] == selected)
    restored_client = attachment(by_step["relaunch"], selected_pair)
    require(len(by_step["relaunch"]["clients"]) == 1
            and attachment(by_step["control"], selected_pair) == restored_client,
            "Selected-only attachment or restored control client changed")
    clients = [restored_client]
    restored = identifier(field(relaunch, "view"))
    require(restored not in prior_views, "Restored View was reused")
    prior_views.add(restored)
    yes(gui["control"], "fresh_grant")
    require(field(gui["control"], "view") == restored, "Grant was not for the restored View")
    for provider, name in (("claude_code", "claude_open"), ("codex", "codex_open")):
        event = gui[name]
        pair = pairs[provider]
        require(field(event, "entry") == "history" and field(event, "session") == pair["session"]
                and field(event, "runtime") == pair["runtime"], "History Open did not use the original pair")
        history_row(by_step[name], pair, "running", "managed")
        client = attachment(by_step[name], pair)
        require(client not in clients, "History Open reused a prior tmux client")
        clients.append(client)
        view = identifier(field(event, "view"))
        require(view not in prior_views, "History Open must attach a fresh View")
        prior_views.add(view)
        zero(event, "extra_starts")

    pre_repair = native["codex_open"]
    original_tmux = native["setup"]["tmux_generation"]
    for sample in native.values():
        current_tmux = field(sample, "tmux_generation")
        require(all(field(current_tmux, key) == field(original_tmux, key) for key in ("pid", "start")),
                "Dedicated tmux process changed during the installed run")
    for name in ("before_quit", "relaunch", "control", "claude_open", "codex_open", "repair", "rename",
                 "stop", "exit"):
        require(all(pair["live"]["generation"] == native[name]["tmux_generation"]
                    for pair in pairs.values()), "Installed tmux generation differs from the managed launches")
    for name in ("w1_before_open", "w1_open", "w1_refusal", "before_quit", "relaunch", "control", "claude_open"):
        require(native[name]["agent"] == native["setup"]["agent"] == pre_repair["agent"],
                "Agent changed before the explicit repair")
    repair = native["repair"]
    yes(gui["repair"], "unavailable_during_repair", "unrelated_tmux_control")
    require(repair["agent"]["registration"] == pre_repair["agent"]["registration"]
            and repair["agent"]["instance"] != pre_repair["agent"]["instance"]
            and repair["agent"]["registration_birth"] != pre_repair["agent"]["registration_birth"]
            and repair["tmux_generation"] == pre_repair["tmux_generation"],
            "Repair did not prove a fresh agent birth on the same registration and tmux")
    for name in ("rename", "stop", "exit"):
        require(native[name]["agent"] == repair["agent"]
                and native[name]["tmux_generation"] == repair["tmux_generation"], "Service changed after repair")
    rename, stop, exit_event = (gui[name] for name in ("rename", "stop", "exit"))
    yes(rename, "finder", "ordinary_quit")
    titles = field(by_step["rename"]["w3"], "title_digests")
    renamed = field(rename, "session")
    require(renamed in {pair["session"] for pair in pairs.values()}
            and field(titles, renamed) == field(rename, "title_digest"), "Renamed title did not persist")
    yes(stop, "confirmed", "history_retained", "other_live")
    yes(exit_event, "natural", "history_retained")
    zero(exit_event, "zero_model_prompts")
    for name in ("stop", "exit"):
        same_operations(saved, w3[name])
    stopped = next(pair for pair in pairs.values() if pair["session"] == renamed)
    other = next(pair for pair in pairs.values() if pair != stopped)
    for event, pair in ((stop, stopped), (exit_event, other)):
        require(field(event, "session") == pair["session"] and field(event, "runtime") == pair["runtime"],
                "Stop or natural exit targeted the wrong Runtime")
    history_row(by_step["stop"], stopped, "confirmed_exited", "managed")
    history_row(by_step["stop"], other, "running", "managed")
    for pair in (stopped, other):
        history_row(by_step["exit"], pair, "confirmed_exited", "managed")
    for name in ("stop", "exit"):
        stops = field(by_step[name]["w3"], "stops")
        require(len(stops) == 1, "Expected one durable Stop")
        mark = stops[0]
        identifier(field(mark, "mutation"))
        require(mark["session"] == stopped["session"] and mark["runtime"] == stopped["runtime"]
                and mark["state"] == "stopped", "Durable Stop witness did not target the renamed Runtime")
    stop_rows = {row["session"]: row for row in w3["stop"]}
    require(stop_rows[renamed]["live"] is None and stop_rows[other["session"]] == other
            and all(row["live"] is None for row in w3["exit"]), "Stop or exit live witnesses disagree")
    return events


def self_test():
    import tempfile

    def uid():
        return str(uuid.uuid4())

    def pair(provider, target=1):
        return {**{key: uid() for key in ("key", "operation", "session", "runtime", "workspace")},
                "provider": provider, "stage": "finished", "launched": True,
                "provider_executable_sha256": provider,
                "live": {"pid": 20, "birth": 1, "session": f"${target}", "window": f"@{target}", "pane": f"%{target}",
                         "generation": {"pid": 11, "start": 1, "token": uid()}}}

    w1, claude, codex = pair("claude_code"), pair("claude_code"), pair("codex", 2)
    codex["live"]["generation"] = claude["live"]["generation"]
    earlier, reopened, closed, restored = uid(), uid(), uid(), uid()
    tabs = [claude["runtime"], codex["runtime"]]
    fixture = {
        "schema": 1, "run_id": uid(), "produced_at": time.time_ns() - 10**9,
        "source": dict.fromkeys(("tree", "revision"), "a" * 40),
        "artifacts": {"bundle_id": IDENTIFIER, **dict.fromkeys(
            ("bundle_sha256", "binary_sha256", "resources_sha256", "helper_sha256"), "b" * 64)},
        "versions": dict.fromkeys(("macos", "macos_build", "rustc", "cargo", "node", "npm", "tauri", "host_agent"), "fixture"),
    }
    for row in (claude, codex):
        row["live"]["birth"] = fixture["produced_at"] // 1000 + 30
    w1_view = uid()
    w1_peer = {"pid": 21, "birth": 1}
    prior_agent = {"registration": uid(), "instance": uid(), "registration_birth": 1}
    post_agent = {**prior_agent, "instance": uid(), "registration_birth": 2}

    def target(row):
        return {key: row[key] for key in ("session", "runtime")}

    gui = {
        "w1_launch": {"view": w1_view},
        "setup": {"finder": True, "no_lab_overrides": True, "first_setup": True, "enrolled": True,
                  "diagnostics": DIAGNOSTICS, "zero_model_prompts": 0},
        "w1_before_open": {"finder": True, "ordinary_quit": True},
        "w1_open": {**target(w1), "entry": "history", "view": uid(), "read_only": True,
                    "original_host": True, "extra_starts": 0},
        "w1_refusal": {"history_retained": True, "unavailable": True, "attach_requests": 0, "view": None},
        "before_quit": {"tabs": tabs, "selected": tabs[1], "views": {"claude_code": earlier, "codex": reopened},
                        "closed_view": closed, "reopened_view": reopened, "reopened_runtime": tabs[1]},
        "relaunch": {"finder": True, "ordinary_quit": True, "tabs": tabs, "selected": tabs[1],
                     "attached": tabs[1:], "view": restored, "read_only": True},
        "control": {"fresh_grant": True, "view": restored},
        "claude_open": {**target(claude), "view": uid(), "entry": "history", "extra_starts": 0},
        "codex_open": {**target(codex), "view": uid(), "entry": "history", "extra_starts": 0},
        "repair": {"unavailable_during_repair": True, "unrelated_tmux_control": True},
        "rename": {"session": claude["session"], "title_digest": "c" * 64, "finder": True, "ordinary_quit": True},
        "stop": {**target(claude), "confirmed": True, "history_retained": True, "other_live": True},
        "exit": {**target(codex), "natural": True, "history_retained": True, "zero_model_prompts": 0},
    }

    def row(operation, state, origin="managed", owner=None):
        return {**{key + "_id": operation[key] for key in ("session", "runtime", "operation")},
                "observation": state, "origin": origin, "owner_pid": owner}

    histories = {
        "w1_open": [row(w1, "running", "enrolled_w1", w1_peer["pid"])],
        "w1_refusal": [row(w1, "unavailable", "enrolled_w1")],
        "claude_open": [row(claude, "running")],
        "codex_open": [row(codex, "running")],
        "stop": [row(claude, "confirmed_exited"), row(codex, "running")],
        "exit": [row(claude, "confirmed_exited"), row(codex, "confirmed_exited")],
    }
    def client(row, pid):
        return {"pid": pid, "birth": pid, "session": row["live"]["session"], "pane": row["live"]["pane"]}

    clients = {"relaunch": [client(codex, 81)], "control": [client(codex, 81)],
               "claude_open": [client(claude, 82)], "codex_open": [client(codex, 83)]}
    durable_stop = {**target(claude), "mutation": uid(), "state": "stopped"}
    events = []
    app_instance = 0
    for index, name in enumerate(STEPS):
        event = {"step": name, "at": fixture["produced_at"] + 10_000 * (index + 1), "gui": gui[name]}
        if name != "w1_launch":
            if name in ("setup", "w1_before_open", "relaunch", "rename"):
                app_instance += 1
            event["installed"] = {
                "app_process": {"pid": app_instance}, "agent": post_agent if index >= 10 else prior_agent,
                "artifacts": fixture["artifacts"], "loaded_helper_sha256": "b" * 64,
                "tmux_generation": claude["live"]["generation"], "tmux_executable_sha256": "fixture",
                "macos": "fixture", "macos_build": "fixture",
                "providers": {provider: {"executable_sha256": provider} for provider in PROVIDERS},
            }
            operations = [] if index < 5 else [
                {**claude, "live": None} if index >= 12 else claude,
                {**codex, "live": None} if index >= 13 else codex,
            ]
            event["w3"] = {"operations": operations, "title_digests": {claude["session"]: "c" * 64},
                           "stops": [durable_stop] if name in ("stop", "exit") else []}
            event["history"] = histories.get(name, [])
            event["clients"] = clients.get(name, [])
        if index <= 5:
            event["w1"] = {"source_sha256": "d" * 64, "peer": w1_peer, "operations": [w1]}
        if name in ("w1_launch", "w1_open", "w1_refusal"):
            event["w1"]["clients"] = [] if name == "w1_refusal" else [client(w1, 70 + index)]
        events.append(event)

    with tempfile.TemporaryDirectory() as scratch:
        path = Path(scratch).resolve() / "producer.json"
        expected = write_private(path, fixture)
        assert producer(path, expected) == fixture
        try:
            producer(path, "0" * 64)
        except ValueError:
            pass
        else:
            raise AssertionError("Mismatched producer digest accepted")

    observations = {"schema": 1, "run_id": fixture["run_id"], "producer_sha256": expected,
                    "events": events}
    assert validate(fixture, expected, observations) == events

    def rejected(edit, error):
        sample = json.loads(json.dumps(observations))
        edit(sample, sample["events"])
        try:
            validate(fixture, expected, sample)
        except ValueError as exc:
            assert type(exc) is error
        else:
            raise AssertionError("Invalid fixture was accepted")

    rejected(lambda data, _: data.update(run_id=uid()), ValueError)
    rejected(lambda _, ev: ev.pop(0), Hold)
    rejected(lambda _, ev: ev.reverse(), ValueError)
    rejected(lambda _, ev: ev[3]["w1"]["operations"][0]["live"].update(birth=2), ValueError)
    rejected(lambda _, ev: ev[3]["gui"].update(extra_starts=1), ValueError)
    rejected(lambda _, ev: ev[4]["gui"].update(view=uid()), ValueError)
    rejected(lambda _, ev: ev[1]["installed"].update(loaded_helper_sha256="0" * 64), ValueError)
    rejected(lambda _, ev: ev[1]["installed"].update(
        tmux_generation={**ev[1]["installed"]["tmux_generation"], "pid": 99}), ValueError)
    rejected(lambda _, ev: ev[-1]["installed"].update(
        tmux_generation={**ev[-1]["installed"]["tmux_generation"], "token": uid()}), ValueError)
    rejected(lambda _, ev: ev[5]["w3"]["operations"][0]["live"].update(birth=1), ValueError)
    for index in (8, 9):
        rejected(lambda _, ev: ev.pop(index), Hold)
        rejected(lambda _, ev: ev[index]["gui"].update(extra_starts=None), Hold)
        rejected(lambda _, ev: ev[index]["gui"].update(extra_starts=1), ValueError)
        rejected(lambda _, ev: ev[index]["gui"].update(runtime=uid()), ValueError)
        rejected(lambda _, ev: ev[index]["gui"].update(session=uid()), ValueError)
        rejected(lambda _, ev: ev[index]["gui"].update(view=restored), ValueError)
        rejected(lambda _, ev: ev[index]["gui"].update(entry="restore"), ValueError)
    rejected(lambda _, ev: ev.clear(), Hold)
    print("W3 installed evidence self-test: PASS")


def redact(value, salt):
    """Preserve correlations while withholding private identifiers and operator strings."""
    public = {*STEPS, *PROVIDERS, *DIAGNOSTICS, "history", "running", "confirmed_exited",
              "unavailable", "enrolled_w1", "managed", "finished", "stopped", "0700", IDENTIFIER,
              AGENT_LABEL, TMUX_LABEL, str(APP_PATH), "Contents/Resources/host-agent",
              f"~/Library/Application Support/{IDENTIFIER}", f"~/Library/Application Support/{IDENTIFIER}/run"}
    if isinstance(value, dict):
        return {
            key if not re.fullmatch(r"[a-f0-9-]{36}", key) else digest_text(salt + key):
            (digest_text(salt + str(item)) if key in ("pid", "owner_pid", "birth", "registration_birth")
             and item is not None else redact(item, salt))
            for key, item in value.items() if key not in ("app_pid",)
        }
    if isinstance(value, list):
        return [redact(item, salt) for item in value]
    if isinstance(value, str) and value not in public and not re.fullmatch(r"[a-f0-9]{64}", value):
        return digest_text(salt + value)
    return value


def report_events(events, salt):
    result = []
    for event in events:
        name = event["step"]
        gui_keys = re.findall(r"(?:^|, )([a-z_]+)", FIELDS[name])
        selected = {key: event["gui"][key] for key in gui_keys if key in event["gui"] and key != "views"}
        if name == "before_quit":
            selected["views"] = {key: event["gui"]["views"][key] for key in PROVIDERS}
        redacted = redact({**event, "gui": selected}, salt)
        if name != "w1_launch":
            for key in ("macos", "macos_build", "tmux_binary_version", "tmux_server_version", "providers", "artifacts"):
                redacted["installed"][key] = event["installed"][key]
        result.append(redacted)
    return result


def describe():
    print("Use an isolated logged-in Mac, a disposable W1 lab, and an owned mode-0700 evidence directory.")
    print("Use --collect-native --w1-source PATH --build-record PATH --build-record-sha256 SHA --observations PATH.")
    print("Enter JSON for each step with the listed fields and the live app_pid, including the opening W1 checkpoint.")
    print("Retain exact View IDs from actual attachment replies. If the exact build lacks that capture, leave the run on HOLD.")
    for name, instructions in STEPS.items():
        print(f"\n{name} — {instructions}\nFields: {FIELDS[name]}")
    print("\nOS capture includes app executable, bundle/resource/helper digests, typed health and registered agent,")
    print("dedicated tmux versions and generation, provider versions, private paths/mode/length,")
    print("read-only catalog operation sets, typed history and live pane identity and process birth.")
    print("Arrange a cleanup trap before suspending W1. Revalidate its PID, birth and executable before suspend/resume.")
    print("Leave the installed app running for intake. Supply --report PATH instead of --collect-native and --w1-source.")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    modes = parser.add_mutually_exclusive_group()
    modes.add_argument("--self-test", action="store_true")
    modes.add_argument("--describe-native", action="store_true")
    modes.add_argument("--collect-native", action="store_true")
    parser.add_argument("--w1-source", type=Path)
    parser.add_argument("--build-record", type=Path)
    parser.add_argument("--build-record-sha256")
    parser.add_argument("--observations", type=Path)
    parser.add_argument("--report", type=Path)
    args = parser.parse_args()
    if args.self_test:
        self_test()
        return 0
    if args.describe_native:
        describe()
        return 0
    if not all((args.build_record, args.build_record_sha256, args.observations,
                args.w1_source if args.collect_native else args.report)):
        parser.error("Producer path, independent SHA-256, observations path and mode-specific path are required")
    report = {"schema": "w3-installed-mac-1", "installed_acceptance": "HOLD", "build": None,
              "publication_revision": None, "events": None, "holds": []}
    prerequisite = "The private producer record is unavailable"
    try:
        record = producer(args.build_record, args.build_record_sha256)
        report["build"] = {**record, "producer_sha256": args.build_record_sha256}
        if args.collect_native:
            prerequisite = "A live installed or original W1 collection probe is unavailable"
            capture(record, args.build_record_sha256, args.observations, args.w1_source)
            return 0
        prerequisite = "The private installed observations are unavailable"
        raw = private_path(args.observations, existing=True).read_bytes()
        observations = json.loads(raw)
        events = validate(record, args.build_record_sha256, observations)
        if sys.platform != "darwin":
            raise Hold("Native intake requires the logged-in Mac running the tested app")
        last = events[-1]
        prerequisite = "The exact installed app or W3 service could not be corroborated live"
        current, scope = installed(record, field(last["gui"], "app_pid"))
        require(current == last["installed"] and managed_snapshot(*scope) == last["w3"]
                and history(scope[1]) == last["history"]
                and app_clients(*scope[:2], last["gui"]["app_pid"]) == last["clients"], "Installed artifact or live service witness changed")
        source = Path(field(observations, "source_record"))
        prerequisite = "The resumed original W1 service could not be corroborated live"
        resumed = w1_snapshot(source)
        require(resumed == events[5]["w1"], "Original W1 host or live Runtime changed after resume")
        report["events"] = report_events(events, uuid.uuid4().hex)
        report["observations_sha256"] = hashlib.sha256(raw).hexdigest()
        report["installed_acceptance"] = "PASS"
    except (Hold, FileNotFoundError, PermissionError, TimeoutError, subprocess.SubprocessError,
            sqlite3.OperationalError, EOFError, ConnectionError, KeyError) as exc:
        report["holds"] = [
            str(exc) if isinstance(exc, Hold) else "A required observation field is absent"
            if isinstance(exc, KeyError) else prerequisite
        ]
    except (ValueError, TypeError, IndexError) as exc:
        report["installed_acceptance"] = "FAIL"
        report["failure"] = str(exc) if type(exc) is ValueError and str(exc) in (
            "Producer digest mismatch", "Installed bundle differs from producer",
            "Loaded staged helper differs from producer", "Run or build digest mismatch",
        ) else "Producer or lifecycle observation failed validation"
    outcome = report["installed_acceptance"]
    if not args.collect_native:
        write_private(args.report, report)
    print(f"W3 installed evidence: {outcome}")
    for issue in report["holds"]:
        print(issue)
    return {"PASS": 0, "FAIL": 1, "HOLD": 2}[outcome]


if __name__ == "__main__":
    sys.exit(main())
