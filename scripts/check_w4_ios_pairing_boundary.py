#!/usr/bin/env python3
"""Check the iOS local-network purpose and the complete native invoke list."""

import plistlib
import re
import sys
from pathlib import Path


TAURI = Path(__file__).resolve().parents[1] / "apps/client/src-tauri"
PURPOSE = "Connect to your Mac over Wi-Fi to view and control your existing Remote Sessions."
PAIRING = {
    "wifi_phone_connect",
    "wifi_phone_confirm_fingerprint",
    "wifi_phone_status",
    "wifi_phone_disconnect",
    "wifi_phone_repair",
}
OBSERVATION = {
    "wifi_phone_inventory",
    "wifi_phone_attach",
    "wifi_phone_read",
    "wifi_phone_detach",
    "wifi_phone_reconnect",
}
CONTROL = {
    "wifi_phone_request_control",
    "wifi_phone_release_control",
    "wifi_phone_type",
}
PAIRING_INVOKES = {"scaffold_status"} | PAIRING
OBSERVATION_INVOKES = PAIRING_INVOKES | OBSERVATION
CONTROL_INVOKES = OBSERVATION_INVOKES | CONTROL
HANDLER = re.compile(r"\bgenerate_handler\s*!\s*(?:\[([^]]*)\]|\(([^)]*)\)|\{([^}]*)\})")
INVOKE = re.compile(r"\.invoke_handler\s*\(")
COMMAND = re.compile(
    r"#\[tauri::command(?:\([^]]*\))?\]\s*(?:#\[[^]]*\]\s*)*"
    r"(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?fn\s+(\w+)"
)
COMMENTS_OR_STRINGS = re.compile(
    r'(?P<string>"(?:\\.|[^"\\])*")|//[^\n]*|/\*.*?\*/', re.DOTALL
)


def require(condition, message):
    if not condition:
        raise ValueError(message)


def entries(handler):
    arguments = next(group for group in handler.groups() if group is not None)
    return [entry.strip() for entry in arguments.split(",") if entry.strip()]


def source_text(path):
    return COMMENTS_OR_STRINGS.sub(
        lambda match: match.group("string") or "\n" * match[0].count("\n") + " ",
        path.read_text(),
    )


def check():
    with (TAURI / "Info.ios.plist").open("rb") as source:
        plist = plistlib.load(source)
    require(isinstance(plist, dict) and plist.get("NSLocalNetworkUsageDescription") == PURPOSE,
            "iOS local-network purpose differs from the required string")

    module = TAURI / "src/wifi_trial.rs"
    trial = source_text(module)
    lib = source_text(TAURI / "src/lib.rs")
    cfg_ios = r'#\[cfg\(target_os\s*=\s*"ios"\)\]'
    require(re.search(cfg_ios + r"\s*mod wifi_trial\s*;", lib),
            "wifi_trial must be an iOS-only module")
    registration = r"let builder\s*=\s*wifi_trial::register_ios_handler\(builder\)\s*;"
    ios_registration = cfg_ios + r"\s*" + registration
    require(len(re.findall(r"\bregister_ios_handler\s*\(", lib)) == 1
            and re.search(ios_registration, lib),
            "register_ios_handler must be called only under the iOS cfg")
    require("scaffold_status" in COMMAND.findall(lib), "scaffold_status must be a Tauri command")
    scaffold_registration = (
        r'#\[cfg\(not\(target_os\s*=\s*"ios"\)\)\]\s*'
        r'#\[cfg\(not\(target_os\s*=\s*"macos"\)\)\]\s*'
        r"let builder\s*=\s*builder\.invoke_handler\(\s*"
        r"tauri::generate_handler!\[\s*scaffold_status\s*\]\s*\)\s*;"
    )
    require(re.search(scaffold_registration, lib),
            "the plain scaffold handler must be excluded on iOS and macOS")
    require(re.search(ios_registration + r"\s*" + scaffold_registration
                      + r"\s*builder\s*\.run\(tauri::generate_context!\(\)\)", lib),
            "the iOS builder must reach app startup with its handler intact")

    builder = re.search(r"^pub\(super\) fn register_ios_handler[^\n]*\{(.*?)^\}",
                        trial, re.MULTILINE | re.DOTALL)
    require(builder, "the iOS builder function is missing")
    body = builder.group(1)
    handlers = list(HANDLER.finditer(body))
    require(len(handlers) == 1 and len(INVOKE.findall(body)) == 1,
            "the iOS builder must install exactly one Tauri handler list")
    handler = handlers[0]
    require(re.search(INVOKE.pattern + r"\s*tauri::\s*$", body[:handler.start()])
            and re.fullmatch(r"\s*\)\s*", body[handler.end():]),
            "the iOS builder must return the installed Tauri handler list")

    commands = {name for name in COMMAND.findall(trial) if name.startswith("wifi_phone_")}
    require(PAIRING <= commands, "one or more pairing Tauri commands are missing")
    observation = commands & OBSERVATION
    control = commands & CONTROL
    require(not observation or observation == OBSERVATION, "the observation command group is incomplete")
    require(not control or (control == CONTROL and observation == OBSERVATION),
            "the control command group is incomplete or observation is missing")
    expected = CONTROL_INVOKES if control else OBSERVATION_INVOKES if observation else PAIRING_INVOKES
    require(commands == expected - {"scaffold_status"}, "unexpected phone Tauri command definition")

    registered = [
        "scaffold_status" if entry == "super::scaffold_status" else entry
        for entry in entries(handler)
    ]
    require(len(registered) == len(expected) and set(registered) == expected,
            f"unexpected iOS invoke list (missing {sorted(expected - set(registered))}, "
            f"extra {sorted(set(registered) - expected)})")

    for path in (TAURI / "src").rglob("*.rs"):
        source = source_text(path)
        for handler in HANDLER.finditer(source):
            if path == module and builder.start(1) <= handler.start() < builder.end(1):
                continue
            require(not any(re.search(r"\bwifi_phone_\w+", entry) for entry in entries(handler)),
                    f"phone command registered outside the iOS builder in {path.name}")


if __name__ == "__main__":
    try:
        check()
    except (OSError, ValueError, plistlib.InvalidFileException) as error:
        print(f"iOS pairing boundary check failed: {error}", file=sys.stderr)
        sys.exit(1)
    print("iOS pairing boundary verified")
