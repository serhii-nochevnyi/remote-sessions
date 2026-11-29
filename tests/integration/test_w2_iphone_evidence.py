"""Synthetic controls for the W2 evidence gate. Device observations live in docs."""

from contextlib import redirect_stdout
import copy
from io import StringIO
import json
from pathlib import Path
import re
from tempfile import TemporaryDirectory
import unittest

import w2_iphone_evidence as evidence


MANIFEST = Path(__file__).resolve().parents[2] / "apps/client/w2-fixture/cases.json"


def payload_inventory(payload, inventory):
    payload.update(inventory=inventory, inventory_sha256=evidence.fingerprint(inventory))


def bound_cohort(revision_digit="1", bundle_digit="2"):
    source, bundle = revision_digit * 40, bundle_digit * 64
    data = {
        "shell": "tauri", "destination": "physical-iphone", "device_alias": "synthetic-phone",
        "device_model": "synthetic iPhone", "ios_version": "18.5", "ios_build": "synthetic OS build",
        "orientation": "portrait", "deployment_target": "16.0",
        "keyboard": {
            "languages": ["en", "uk"],
            "scenario_languages": dict.fromkeys(evidence.OBSERVATIONS, "en") | {"ukrainian-return": "uk"},
            "settings": {"stock": True, "hardware_keyboard": False, "autocorrection": False, "predictive": False},
        },
        "xcode": {"version": "synthetic Xcode version", "build": "synthetic Xcode build"},
        "sdk": {"version": "18.5", "build": "synthetic SDK build", "root": "iPhoneOS.sdk"},
        "source_revision": source, "bundle_sha256": bundle, "fixture_sha256": evidence.MANIFEST_SHA256,
        "app": {"identifier": "dev.remotesessions.w2fixture", "version": "0.1.0", "build": "1"},
        "locks": dict.fromkeys(evidence.LOCKS, "a" * 64),
        "tools": dict.fromkeys(evidence.TOOLS, "synthetic version") | {"cargo": "cargo 1.97.1", "rustc": "rustc 1.97.1"},
    }
    binding = {"source_revision": source, "bundle_sha256": bundle, "build_log_ref": "synthetic build log",
               "build_log_sha256": "b" * 64}
    payload = {key: binding[key] for key in ("source_revision", "build_log_ref", "build_log_sha256")}
    payload.update(review_ref="synthetic payload review", review_sha256="a" * 64,
                   inspected_bundle_sha256=bundle, installed_bundle_sha256=bundle)
    payload_inventory(payload, [{"path": "assets/terminal.js", "sha256": "c" * 64}])
    return {
        "tuple": data,
        "fingerprint": evidence.fingerprint(data),
        "pre_xcode": dict.fromkeys(evidence.PRE_XCODE, 0) | {"source_revision": source, "ref": "synthetic preflight"},
        "ci": {job: {"result": "pass", "source_revision": source, "ref": "synthetic CI"} for job in ("core", "native")},
        "build": {
            "installation": {"ref": "synthetic install", "signature_verified": True, "physical_install_verified": True,
                             "installed_bundle_sha256": bundle, "app": copy.deepcopy(data["app"])},
            "generated_settings": {"sdk": "iphoneos", "configuration": "Release", "sdkroot": data["sdk"]["root"],
                                   "deployment_target": "16.0", "minimum_os_version": "16.0.0",
                                   "ref": "synthetic settings", "source_revision": source, "bundle_sha256": bundle},
            "common_payload": payload,
            "entry_validation": {
                "source_revision": source, "build_log_ref": binding["build_log_ref"],
                "build_log_sha256": binding["build_log_sha256"], "archive_ref": "synthetic archive",
                "symbol": "_start_app", "inspected_bundle_sha256": bundle, "installed_bundle_sha256": bundle,
                "verified_before_install": True, "launcher_link_verified": True, "defined_global_symbol": True,
                "cli_start_app_validation": True, "cli_exit_status": 0,
            },
        },
        "boundary": {
            "binding": binding.copy(), "ref": "synthetic effective ACL", "config_sha256": "c" * 64,
            "capabilities_sha256": "d" * 64, "acl_sha256": "e" * 64,
            "capability": copy.deepcopy(evidence.CAPABILITY), "file_capabilities": {},
            "resolved_grants": copy.deepcopy(evidence.GRANTS), "handlers": list(evidence.COMMANDS),
            "window_labels": ["w2-fixture"], "plist_reviewed": True, "entitlements_reviewed": True,
            "no_extra_network_or_url_access": True, "ios_dependency_tree_reviewed": True,
            "no_host_provider_or_desktop_dependencies": True,
            "offline_launch": {
                "ref": "synthetic offline launch", "bundle_sha256": bundle, "airplane_mode": True,
                "wifi_off": True, "cellular_off": True, "bundled_screen_visible": True,
                "startup_hex": "", "tracer_hex": "d1970d", "operations": list(evidence.COMMANDS),
            },
            "desktop": {"binding": binding.copy(), "ref": "synthetic Mac", "inventory": "empty",
                        "scaffold_status": True, "local_inventory": True, "fixture_commands_absent": True},
        },
        "recipes": {},
        "launches": [],
        "attempts": [],
    }


def native_cohort():
    cohort = bound_cohort("5", "6")
    data = cohort["tuple"]
    data.update(shell="native-wkwebview", app={"identifier": "dev.synthetic.comparison", "version": "0.1", "build": "1"})
    del data["locks"], data["tools"], cohort["pre_xcode"]
    cohort["fingerprint"] = evidence.fingerprint(data)
    build, boundary = cohort["build"], cohort["boundary"]
    build["installation"]["app"] = copy.deepcopy(data["app"])
    entry = build["entry_validation"]
    build["entry_validation"] = {key: entry[key] for key in (
        "source_revision", "build_log_ref", "build_log_sha256", "inspected_bundle_sha256",
        "installed_bundle_sha256", "verified_before_install",
    )} | {
        "entry_ref": "synthetic native app entry", "entry_sha256": "a" * 64, "entry_verified": True,
        "registration_ref": "synthetic native registration", "registration_sha256": "d" * 64,
        "registration_verified": True,
    }
    for key in ("config_sha256", "capabilities_sha256", "acl_sha256", "capability", "file_capabilities",
                "resolved_grants", "handlers", "window_labels", "desktop"):
        del boundary[key]
    boundary.update(
        ref="synthetic effective native boundary", package_review_ref="synthetic signed package review",
        dependencies={"ref": "synthetic native dependencies", "sha256": "e" * 64},
        webview={"ref": "synthetic effective WebView configuration", "sha256": "c" * 64,
                 "bundled_origin": "fixture://local", "allowed_origins": ["fixture://local"],
                 "bundled_assets_only": True, "main_frame_only": True},
        registration={"ref": "synthetic native registration", "sha256": "d" * 64,
                      "handlers": {"beginCase": "begin", "submitInput": "append", "readCase": "read"}},
    )
    boundary["binding"].update(registration_ref=boundary["registration"]["ref"],
                               registration_sha256=boundary["registration"]["sha256"])
    boundary["offline_launch"]["operations"] = ["beginCase", "submitInput", "readCase"]
    return cohort


def make_recipes(cohort, cases):
    for case_id, (preedit, end) in evidence.COMPOSITION.items():
        recipe = {
            "case_id": case_id, "expected_hex": cases[case_id]["expected"]["afterHex"],
            "keyboard_language": "en", "keyboard": copy.deepcopy(cohort["tuple"]["keyboard"]),
            "steps": ["Synthetic preedit step", "Synthetic end step"], "preedit": preedit.copy(),
            "end_action": end, "end_state": "Synthetic visible end state",
        }
        recipe["id"] = evidence.fingerprint(recipe)
        recipe["rehearsals"] = [
            {"id": f"{cohort['tuple']['source_revision']}-{case_id}-rehearsal-{i}",
             "ref": f"synthetic capture {cohort['tuple']['source_revision']}/{case_id}/{i}",
             "cohort_fingerprint": cohort["fingerprint"], "recipe_id": recipe["id"],
             "preedit": preedit.copy(), "end_state": recipe["end_state"]}
            for i in range(2)
        ]
        cohort["recipes"][case_id] = recipe


def events(*records):
    return [dict(record, sequence=index, elapsedMs=index * 10) for index, record in enumerate(records, 1)]


def event(name, byte_count=None, native_sequence=None):
    record = {"event": name}
    if byte_count is not None:
        record["bytes"] = byte_count
    if native_sequence is not None:
        record["nativeSequence"] = native_sequence
    return record


def native(identity, vector):
    return dict(identity, hex=vector, acceptedEvents=int(bool(vector)))


def composition(attempt, identity, vector):
    size = len(vector) // 2
    rows = [event("start"), event("update"), event("active checkpoint", 0, 1)]
    if attempt["case_id"] == "composition-replacement":
        rows += [event("update"), event("active checkpoint", 0, 1)]
    checkpoint_sequence = len(rows)
    rows.append(event("end"))
    if vector:
        rows.extend([event("admission", size), event("append dispatch", size, 1),
                     event("append acknowledgment", size, 1)])
    next_seq = 2 if vector else 1
    rows.append(event("final snapshot", size, next_seq))
    attempt["trace"] = dict(identity, complete=True, held=False, events=events(*rows))
    attempt["checkpoint"] = native(identity, "") | {
        "sequence": checkpoint_sequence, "active": True, "focused": True, "nextSequence": 1, "ref": "synthetic preedit",
    }
    attempt["final"].update(ref="synthetic post-end read", nextSequence=next_seq)


def start_launch(cohort):
    order = len(cohort["launches"]) + 1
    binding = {key: cohort["tuple"][key] for key in ("source_revision", "bundle_sha256")}
    launch = {"id": f"synthetic launch {order}", "order": order,
              "ref": f"synthetic launch capture {binding['source_revision']}/{binding['bundle_sha256']}/{order}",
              "binding": binding, "measurements": []}
    cohort["launches"].append(launch)
    return launch


def retain_measurement(cohort, attempt, *, observed_paste=None):
    launch = cohort["launches"][-1] if cohort["launches"] else start_launch(cohort)
    position = launch["measurements"][-1]["position"] + 1 if launch["measurements"] else 1
    attempt.update(launch_id=launch["id"], launch_ref=launch["ref"], measurement_position=position)
    attempt.setdefault("ref", f"{launch['ref']}/measurement/{position}")
    record = {"attempt_id": attempt["id"], "position": position,
              "attemptId": attempt["attemptId"], "generation": attempt["generation"], "ref": attempt["ref"]}
    if observed_paste is not None:
        case_id, route, action = observed_paste
        record["paste_action"] = {"case_id": case_id, "route": route, "action": action}
    if attempt["case_id"] in evidence.RECOVERY:
        record["recovery_capture"] = recovery_capture(attempt, launch, record)
    launch["measurements"].append(record)


def recovery_capture(attempt, launch, record):
    restart = attempt["recovery"]["restart"]
    result = {key: record[key] for key in ("attempt_id", "position", "attemptId", "generation")}
    result.update(launch["binding"], case_id=attempt["case_id"], launch_id=launch["id"], launch_ref=launch["ref"],
                  restart={"ref": restart["ref"]})
    if "begin_failure" in restart:
        result["begin_failure"] = {"ref": restart["begin_failure"]["ref"]}
    return result


def retained_record(cohort, attempt):
    return next(record for launch in cohort["launches"] for record in launch["measurements"]
                if record["attempt_id"] == attempt["id"])


RECORDING_WINDOWS = {
    "unsegmented": (None, None),
    "missing": ((0, 100), None),
    "malformed": ((0, 100), (True, 200)),
    "identical": ((0, 100), (0, 100)),
    "overlapping": ((0, 100), (99, 200)),
    "adjacent": ((0, 100), (100, 200)),
    "disjoint": ((0, 100), (110, 200)),
}


def share_recording(first, second, mode):
    second["ref"] = first["ref"]
    for record, window in zip((first, second), RECORDING_WINDOWS[mode]):
        if window is not None:
            start, end = window
            record["capture_segment"] = {"start_ms": start, "end_ms": end}
    return second["ref"]


def record_window(cohort, attempt, ref, start, end):
    record = retained_record(cohort, attempt)
    attempt["ref"] = record["ref"] = ref
    record["capture_segment"] = {"start_ms": start, "end_ms": end}


def set_measurement_counters(cohort, attempt, **counters):
    attempt.update(counters)
    attempt["final"].update(counters)
    retained_record(cohort, attempt).update(counters)


def remove_attempts(cohort, *removed):
    ids = {row["id"] for row in removed}
    cohort["attempts"][:] = [row for row in cohort["attempts"] if row["id"] not in ids]
    for launch in cohort["launches"]:
        launch["measurements"][:] = [row for row in launch["measurements"] if row["attempt_id"] not in ids]


def add_attempt(cohort, case, suffix, route=None, *, observed_paste=None):
    case_id = case["id"]
    if case_id in evidence.PASTE:
        action = 1 if route == "sample" else 2
        if observed_paste is None:
            observed_paste = (case_id, route, action)
    launch = cohort["launches"][-1] if cohort["launches"] else start_launch(cohort)
    index = launch["measurements"][-1]["generation"] + 2 if launch["measurements"] else 2
    identity = {"caseId": case_id, "attemptId": index, "generation": index}
    attempt = {
        "id": f"{cohort['tuple']['source_revision'][0]}-{case_id}-{suffix}", "case_id": case_id,
        "cohort_fingerprint": cohort["fingerprint"], "attemptId": index, "generation": index,
        "status": "pass",
        "keyboard_language": "uk" if case_id == "ukrainian-return" else "en", "orientation": "portrait",
        "action_order": list(range(1, len(case["actions"]) + 1)), "start_empty": True,
        "replayed": False, "capture_error": False,
        "observations": dict.fromkeys(evidence.OBSERVATIONS[case_id], True),
        "final": native(identity, case["expected"]["afterHex"]),
    }
    if case_id in evidence.PASTE:
        attempt.update(route=route, action_order=[action])
    if case_id in evidence.LAYOUT_CASES:
        attempt["diagnostics"] = {"status": "unavailable", "reason": "synthetic unavailable signal"}
    if case_id in evidence.VIEWPORTS:
        attempt["viewports"] = {
            stage: {"orientation": orientation, "width": 390, "height": 664,
                    "focused": True, "visible": True, "cursor_visible": True}
            for stage, orientation in evidence.VIEWPORTS[case_id].items()
        }
    if case_id in evidence.COMPOSITION:
        attempt["recipe_id"] = cohort["recipes"][case_id]["id"]
        composition(attempt, identity, case["expected"]["afterHex"])
    if case_id in evidence.RECOVERY:
        old_identity = dict(identity, attemptId=index - 1, generation=index - 1)
        earlier = native(old_identity, case["expected"]["beforeHex"])
        attempt["recovery"] = {"before": earlier, "retained": earlier.copy(),
                               "delivery_uncertain": False, "old_generation_extra_event": False,
                               "restart": {"ref": f"{attempt['id']} restart capture", "action_completed": True,
                                           "outcome": "fresh", "previous": old_identity, "observed": identity}}
    retain_measurement(cohort, attempt, observed_paste=observed_paste)
    cohort["attempts"].append(attempt)
    return attempt


def restart_without_fresh_attempt(cohort, attempt, outcome):
    recovery = attempt["recovery"]
    restart = recovery["restart"]
    restart.update(outcome=outcome)
    restart.pop("observed")
    if outcome == "same-generation":
        restart["observed"] = recovery["retained"].copy()
    if outcome == "no-new-generation":
        restart["begin_failure"] = dict(restart["previous"], ref=f"{restart['ref']} begin failure")
    measurement = retained_record(cohort, attempt)
    for key in ("attemptId", "generation"):
        attempt[key] = measurement[key] = restart["previous"][key]
    launch = next(launch for launch in cohort["launches"] if launch["id"] == attempt["launch_id"])
    measurement["recovery_capture"] = recovery_capture(attempt, launch, measurement)
    attempt.pop("final")
    attempt["observations"]["started_fresh"] = False
    return mark(attempt, "inconclusive" if outcome == "uncertain" else "failing")


def set_old_recovery_snapshots(attempt, before_hex, retained_hex, *, capture_error):
    recovery = attempt["recovery"]
    restart = recovery["restart"]
    recovery.update(before=native(restart["previous"], before_hex),
                    retained=native(restart["previous"], retained_hex))
    restart.pop("action_completed", None)
    attempt["capture_error"] = capture_error
    attempt["observations"]["prompt_visible"] = True


def set_old_recovery_counters(attempt, native_id, generation):
    recovery = attempt["recovery"]
    for record in (recovery["before"], recovery["retained"], recovery["restart"]["previous"]):
        record.update(attemptId=native_id, generation=generation)


INDEPENDENT_RECOVERY_FAILURES = (
    ("startup", "unexpected startup input"),
    ("replay", "replayed input"),
    ("snapshot", "retained native bytes or events changed"),
)


def set_independent_recovery_failure(attempt, kind):
    if kind == "startup":
        attempt["start_empty"] = False
    elif kind == "replay":
        attempt["replayed"] = True
    else:
        attempt["recovery"]["retained"]["hex"] = "79"


def mark(attempt, status):
    attempt.update(status=status, reason="synthetic negative control")
    return attempt["id"]


def report_for(cohort, status="pass", disposition="continue-tauri-evaluation", support=None):
    return {
        "schema_version": 1, "fixture_sha256": evidence.MANIFEST_SHA256, "status": status,
        "reasons": [] if status == "pass" else ["synthetic non-pass reason"],
        "cohorts": {"baseline": cohort} if cohort is not None else {},
        "decision": {"disposition": disposition, "production_shell": "open", "minimum_ios": "open",
                     "supporting_attempt_ids": [row["id"] for row in cohort["attempts"]] if support is None else support},
    }


def reviewed_diff(baseline, corrected, correction):
    builds = {
        role: {key: cohort["tuple"][key] for key in ("source_revision", "bundle_sha256")} | {
            "common_payload_sha256": cohort["build"]["common_payload"]["inventory_sha256"],
        }
        for role, cohort in (("baseline", baseline), ("corrected", corrected))
    }
    return builds | {
        "diff_ref": "synthetic complete source diff", "diff_sha256": "e" * 64,
        "review_ref": "synthetic source change review", "review_sha256": "f" * 64,
        "layer": correction["layer"], "changed_paths": correction["scope"].copy(),
    }


class EvidenceTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.cases = evidence.load_manifest(MANIFEST)

    def setUp(self):
        self.baseline = bound_cohort()
        make_recipes(self.baseline, self.cases)

    def complete(self, cohort):
        for case_id, case in self.cases.items():
            for route in ("sample", "native") if case_id in evidence.PASTE else (None,):
                for index in range(2):
                    add_attempt(cohort, case, f"{route}-{index}", route)
        return report_for(cohort)

    def validate(self, report, status):
        self.assertEqual(evidence.validate(report, self.cases).status, status)

    def reject(self, report, message):
        with self.assertRaisesRegex(evidence.EvidenceError, message):
            evidence.validate(report, self.cases)

    def sample(self, case_id="composition-commit"):
        return add_attempt(self.baseline, self.cases[case_id], "trial")

    def test_complete_physical_matrix_and_optional_diagnostics(self):
        report = self.complete(self.baseline)
        self.validate(report, "pass")
        keyboard = next(row for row in self.baseline["attempts"] if row["case_id"] == "keyboard-open-cursor")
        keyboard["diagnostics"] = {"status": "available", "events": [{
            "sequence": 18, "event": "focus", "focused": True, "visible": True, "width": 390, "height": 300,
        }]}
        self.validate(report, "pass")

    def test_effective_capability_contract_matches_the_shipped_declaration(self):
        config = json.loads((MANIFEST.parent / "src-tauri/tauri.conf.json").read_bytes())
        self.assertEqual(config["app"]["security"]["capabilities"], [evidence.CAPABILITY])
        self.assertEqual(set(evidence.OBSERVATIONS), set(self.cases))

    def test_manifest_cannot_be_replaced_and_digest_cannot_be_stale(self):
        report = self.complete(self.baseline)
        report["fixture_sha256"] = "f" * 64
        self.reject(report, "report fixture digest")
        with TemporaryDirectory() as tmp:
            manifest = Path(tmp) / "cases.json"
            manifest.write_bytes(MANIFEST.read_bytes() + b"\n")
            with self.assertRaisesRegex(evidence.EvidenceError, "shipped matrix"):
                evidence.load_manifest(manifest)

    def test_ordinary_final_sequence_controls_both_clean_matrices(self):
        for role in ("baseline", "comparison"):
            with self.subTest(role=role):
                if role == "baseline":
                    report = self.complete(self.baseline)
                    correction_support = []
                    held_status, held_disposition = "inconclusive", "inconclusive"
                else:
                    self.setUp()
                    report, _ = self.correction_fixture()
                    correction_support = report["decision"]["supporting_attempt_ids"].copy()
                    self.add_comparison(report, native_cohort())
                    held_status, held_disposition = "failing", "comparison-eligible"
                rows = [row for row in report["cohorts"][role]["attempts"]
                        if row["case_id"] == "touch-selection-copy"]
                first, legacy = rows
                self.assertNotIn("nextSequence", legacy["final"])
                first["final"]["nextSequence"] = 1
                self.validate(report, report["status"])

                first["final"]["nextSequence"] = 2
                self.reject(report, "expected inconclusive.*nextSequence")
                row_id = mark(first, "inconclusive")
                report.update(status=held_status, reasons=["inconsistent native counter"])
                self.reject(report, f"shell disposition must be {held_disposition}")
                report["decision"]["disposition"] = held_disposition
                self.reject(report, "disposition must reference")
                report["decision"]["supporting_attempt_ids"] = correction_support
                self.validate(report, held_status)
                report["decision"]["supporting_attempt_ids"] = [*correction_support, row_id]
                self.reject(report, "disposition must reference")

    def test_snapshot_sequence_native_batch_limits(self):
        identity = {"caseId": "app-switch", "attemptId": 1, "generation": 1}
        for lengths, sequence, aggregate_ok, ordered_ok in (
            ([], None, False, False), ([], True, False, False), ([], False, False, False),
            ([], "1", False, False), ([], 1.5, False, False), ([], 0, False, False),
            ([], -1, False, False), ([], 1, True, True), ([], 2, False, False),
            ([1], 1, False, False), ([1], 2, True, True), ([1], 3, False, False),
            ([1, 2, 3], 2, True, True), ([1, 2, 3], 3, True, True),
            ([1, 2, 3], 4, True, True), ([1, 2, 3], 5, False, False),
            ([1] * 16, 2, True, True), ([1] * 17, 2, False, False),
            ([1] * 17, 3, True, True), ([1024] * 4, 2, True, True),
            ([1024] * 4 + [1], 2, False, False), ([1024] * 4 + [1], 3, True, True),
            ([900] * 9, 3, True, False), ([900] * 9, 4, True, True),
        ):
            for ordered, valid in ((False, aggregate_ok), (True, ordered_ok)):
                with self.subTest(lengths=lengths, sequence=sequence, ordered=ordered):
                    record = dict(identity, hex="61" * sum(lengths), acceptedEvents=len(lengths))
                    if ordered:
                        record["eventLengths"] = lengths
                    self.assertIs(evidence.snapshot(record, evidence.attempt_identity(record)), record)
                    record["nextSequence"] = sequence
                    if valid:
                        self.assertIs(evidence.snapshot(record, evidence.attempt_identity(record)), record)
                    else:
                        with self.assertRaisesRegex(evidence.EvidenceError, "nextSequence"):
                            evidence.snapshot(record, evidence.attempt_identity(record))

    def test_touch_copy_uses_in_fixture_control_and_finishes_on_same_generation(self):
        case = self.cases["touch-selection-copy"]
        self.assertIn("Verify copied token", case["actions"][-1])
        self.assertIn("Read", case["actions"][-1])
        self.assertIn("same generation", case["actions"][-1])
        self.assertEqual(case["expected"], {"beforeHex": "", "afterHex": ""})

    def test_missing_or_simulator_tuple_and_mixed_attempt_fingerprint(self):
        row = self.sample()
        report = report_for(self.baseline)
        for value, reason in ((None, "measured tuple"), ({"destination": "simulator"}, "physical iPhone")):
            with self.subTest(value=value):
                saved = self.baseline["tuple"]
                self.baseline["tuple"] = value
                self.reject(report, reason)
                self.baseline["tuple"] = saved
        row["cohort_fingerprint"] = "f" * 64
        self.reject(report, "different cohort tuple")

    def test_mixed_generated_sdk_or_deployment_settings(self):
        self.sample()
        report = report_for(self.baseline)
        self.baseline["build"]["generated_settings"]["sdkroot"] = "other SDK"
        self.reject(report, "differs from the tested tuple")

    def test_case_attempts_must_use_the_bound_keyboard(self):
        row = self.sample("touch-scroll")
        row["keyboard_language"] = "uk"
        self.reject(report_for(self.baseline), "mixed keyboard or orientation")

    def test_deployment_floor_above_tested_os(self):
        self.sample()
        report = report_for(self.baseline)
        self.baseline["tuple"]["deployment_target"] = "99.1"
        self.reject(report, "newer than the tested OS")

    def test_requires_matching_pre_xcode_and_independent_ci(self):
        self.sample()
        report = report_for(self.baseline)
        self.baseline["pre_xcode"]["mac_cargo"] = 1
        self.reject(report, "mac_cargo did not pass")
        self.baseline["pre_xcode"]["mac_cargo"] = 0
        self.baseline["ci"]["native"]["source_revision"] = "f" * 40
        self.reject(report, "CI native")

    def test_missing_or_unbound_generated_start_app_validation(self):
        self.sample()
        report = report_for(self.baseline)
        entry = self.baseline["build"].pop("entry_validation")
        self.reject(report, "generated entry validation")
        for key, value in (("build_log_sha256", ""), ("build_log_ref", ""),
                           ("source_revision", "f" * 40), ("verified_before_install", False),
                           ("inspected_bundle_sha256", "f" * 64), ("installed_bundle_sha256", "f" * 64),
                           ("cli_start_app_validation", False), ("symbol", "_other")):
            with self.subTest(key=key):
                self.baseline["build"]["entry_validation"] = entry | {key: value}
                self.reject(report, "generated entry|generated start_app")

    def test_effective_boundary_offline_launch_and_desktop_binding(self):
        self.sample()
        report = report_for(self.baseline)
        boundary = self.baseline["boundary"]
        for key, value in (("file_capabilities", {"extra": {}}), ("capability", evidence.CAPABILITY | {"remote": {}}),
                           ("resolved_grants", {"extra": ["scaffold_status"]}), ("handlers", ["local_inventory"])):
            with self.subTest(key=key):
                self.baseline["boundary"] = boundary | {key: value}
                self.reject(report, "effective iOS capability")
        self.baseline["boundary"] = boundary
        boundary["offline_launch"]["bundle_sha256"] = "f" * 64
        self.reject(report, "bound offline startup")
        boundary["offline_launch"]["bundle_sha256"] = self.baseline["tuple"]["bundle_sha256"]
        boundary["desktop"]["fixture_commands_absent"] = False
        self.reject(report, "registry separation")

    def test_unqualified_or_changed_composition_recipe(self):
        row = self.sample()
        report = report_for(self.baseline)
        recipe = self.baseline["recipes"][row["case_id"]]
        rehearsals = recipe["rehearsals"]
        recipe["rehearsals"] = rehearsals[:1]
        self.reject(report, "two distinct observable rehearsals")
        recipe["rehearsals"] = rehearsals
        recipe["steps"].append("different gesture")
        self.reject(report, "frozen procedure")
        recipe["steps"].pop()
        row["recipe_id"] = "f" * 64
        self.reject(report, "frozen qualified recipe")

    def test_rehearsals_must_come_from_the_signed_cohort(self):
        row = self.sample()
        other = bound_cohort("3", "4")
        make_recipes(other, self.cases)
        recipe = self.baseline["recipes"][row["case_id"]]
        recipe["rehearsals"] = other["recipes"][row["case_id"]]["rehearsals"]
        self.reject(report_for(self.baseline), "different signed cohort")

    def test_replacement_checkpoint_follows_both_nonempty_updates(self):
        row = self.sample("composition-replacement")
        trace = row["trace"]["events"]
        row["trace"]["events"] = events(*trace[:4], *trace[5:])
        row["checkpoint"]["sequence"] = 3
        self.reject(report_for(self.baseline), "checkpoint precedes the replacement update")

    def test_checkpoint_required_active_focused_in_order_and_empty(self):
        row = self.sample()
        report = report_for(self.baseline)
        checkpoint = row.pop("checkpoint")
        self.reject(report, "native snapshot")
        for key, value, message in (
            ("active", False, "active and focused"), ("focused", False, "active and focused"),
            ("sequence", 1, "completed trace sample"), ("generation", 999, "different attempt or generation"),
            ("hex", "01", "accepted event count"), ("nextSequence", True, "nextSequence"),
        ):
            with self.subTest(key=key):
                row["checkpoint"] = checkpoint | {key: value}
                self.reject(report, message)
        row["checkpoint"] = checkpoint
        last_sample = next(evt for evt in row["trace"]["events"] if evt["event"] == "active checkpoint")
        last_sample["nativeSequence"] = 2
        self.reject(report, "trace checkpoint counters do not match")

    def test_native_records_belong_to_same_measured_attempt(self):
        self.sample()
        for part, key in (("trace", "attemptId"), ("checkpoint", "attemptId"), ("final", "generation")):
            with self.subTest(part=part):
                report = copy.deepcopy(report_for(self.baseline))
                report["cohorts"]["baseline"]["attempts"][0][part][key] += 1
                self.reject(report, "different attempt or generation")

    def test_before_after_only_missing_end_order_or_truncation_is_held(self):
        row = self.sample()
        report = report_for(self.baseline)
        trace = row.pop("trace")
        self.reject(report, "composition trace")
        row["trace"] = trace | {"complete": False}
        self.reject(report, "truncated")
        row["trace"] = trace | {"events": events(*(evt for evt in trace["events"] if evt["event"] != "end"))}
        self.reject(report, "one composition end")
        row["trace"] = trace
        trace["events"][2]["sequence"] -= 1
        self.reject(report, "duplicated or reversed")

    def test_append_accepted_after_empty_sample_but_before_end_fails(self):
        row = self.sample()
        trace = row["trace"]["events"]
        row["trace"]["events"] = events(*trace[:3], *trace[4:7], trace[3], trace[-1])
        self.reject(report_for(self.baseline), "native input accepted before compositionend")
        failure = mark(row, "failing")
        self.validate(report_for(self.baseline, "failing", "mandatory-failure", [failure]), "failing")

    def test_rejected_pre_end_callback_with_zero_bytes_holds(self):
        row = self.sample("composition-cancel")
        trace = row["trace"]["events"]
        row["trace"]["events"] = events(*trace[:3], event("rejection", 2), *trace[3:])
        self.reject(report_for(self.baseline), "premature onData")
        mark(row, "inconclusive")
        self.validate(report_for(self.baseline, "inconclusive", "inconclusive", []), "inconclusive")

    def test_dispatch_before_end_with_ack_after_is_uncertain(self):
        row = self.sample()
        trace = row["trace"]["events"]
        row["trace"]["events"] = events(*trace[:3], *trace[4:6], trace[3], *trace[6:])
        self.reject(report_for(self.baseline), "uncertain pre-end")

    def test_exact_final_bytes_after_append_timeout_cannot_support_a_clean_matrix(self):
        report = self.complete(self.baseline)
        row = next(row for row in self.baseline["attempts"] if row["case_id"] == "composition-commit")
        row["checkpoint"]["eventLengths"] = []
        row["final"]["eventLengths"] = [len(row["final"]["hex"]) // 2]
        self.validate(report, "pass")

        receipt = next(evt for evt in row["trace"]["events"] if evt["event"] == "append acknowledgment")
        receipt["event"] = "append delivery unconfirmed"
        self.reject(report, "native append delivery is uncertain")

        mark(row, "inconclusive")
        self.reject(report, "report status must be inconclusive")
        report["status"] = "inconclusive"
        report["reasons"] = ["Composition append receipt missed its deadline"]
        self.reject(report, "shell disposition must be inconclusive")
        report["decision"]["disposition"] = "inconclusive"
        report["decision"]["supporting_attempt_ids"] = [row["id"]]
        self.reject(report, "disposition must reference the attempts that establish it")
        report["decision"]["supporting_attempt_ids"] = []
        self.validate(report, "inconclusive")

    def test_preedit_snapshot_proves_acceptance_even_with_late_ack(self):
        row = self.sample()
        trace = row["trace"]["events"]
        row["trace"]["events"] = events(*trace[:3], *trace[4:6], event("active checkpoint", 2, 2),
                                          trace[3], *trace[6:])
        row["checkpoint"].update(sequence=6, hex="c3a9", acceptedEvents=1, nextSequence=2)
        failure = mark(row, "failing")
        self.validate(report_for(self.baseline, "failing", "mandatory-failure", [failure]), "failing")
        row["checkpoint"]["hex"] = "c3a8"
        self.reject(report_for(self.baseline, "failing", "mandatory-failure", [failure]), "prefix of the final")

    def test_preedit_native_checkpoint_without_ack_can_prove_failure(self):
        for unconfirmed in (False, True):
            with self.subTest(unconfirmed=unconfirmed):
                row = add_attempt(self.baseline, self.cases["composition-commit"], f"unconfirmed-{unconfirmed}")
                row["capture_error"] = True
                trace = row["trace"]["events"]
                receipt = [event("append delivery unconfirmed", 2, 1)] if unconfirmed else []
                row["trace"]["events"] = events(*trace[:3], *trace[4:6], *receipt,
                                                  event("active checkpoint", 2, 2), trace[3], trace[-1])
                row["checkpoint"].update(sequence=6 + len(receipt), hex="c3a9", acceptedEvents=1,
                                         nextSequence=2, eventLengths=[2])
                row["final"]["eventLengths"] = [2]
                failure_id = mark(row, "failing")
                report = report_for(self.baseline, "failing", "mandatory-failure", [failure_id])
                self.validate(report, "failing")
                row["checkpoint"]["hex"] = "c3a8"
                self.reject(report, "prefix of the final")
                row["checkpoint"]["hex"] = "c3a9"
                row["checkpoint"]["generation"] += 1
                self.reject(report, "different attempt or generation")
                row["checkpoint"]["generation"] -= 1
                row["trace"]["events"] = events(*trace[:2], event("active checkpoint", 2, 2),
                                                  *trace[4:6], trace[3], *receipt, trace[-1])
                row["checkpoint"]["sequence"] = 3
                self.reject(report, "checkpoint counters do not reconcile")
                row["trace"]["events"] = events(*trace[:3], *trace[4:6], trace[3], *receipt, trace[-1])
                row["checkpoint"].update(sequence=3, hex="", acceptedEvents=0, nextSequence=1, eventLengths=[])
                mark(row, "inconclusive")
                self.validate(report_for(self.baseline, "inconclusive", "inconclusive", []), "inconclusive")
                remove_attempts(self.baseline, row)

    def test_unconfirmed_visual_gesture_cannot_be_measured_as_failure(self):
        for case_id, observation in (("composition-commit", "end_state_observed"),
                                     ("composition-replacement", "replaced_in_preedit")):
            with self.subTest(case_id=case_id):
                row = self.sample(case_id)
                row["observations"][observation] = False
                mark(row, "inconclusive")
                self.validate(report_for(self.baseline, "inconclusive", "inconclusive", []), "inconclusive")

    def test_duplicate_post_end_append_is_failure(self):
        row = self.sample()
        trace = row["trace"]["events"]
        row["trace"]["events"] = events(*trace[:-1], event("admission", 2), event("append dispatch", 2, 2),
                                          event("append acknowledgment", 2, 2), event("final snapshot", 4, 3))
        row["final"].update(hex="c3a9c3a9", acceptedEvents=2, nextSequence=3)
        report = report_for(self.baseline)
        self.reject(report, "duplicate or unexpected composition append")
        failure_id = mark(row, "failing")
        report = report_for(self.baseline, "failing", "mandatory-failure", [failure_id])
        self.validate(report, "failing")
        row["final"]["nextSequence"] = row["trace"]["events"][-1]["nativeSequence"] = 2
        self.reject(report, "expected inconclusive.*final native snapshot does not reconcile")

    def test_missing_callback_ack_or_text_in_trace_holds(self):
        row = self.sample()
        trace = row["trace"]["events"]
        row["trace"]["events"] = events(*trace[:-2], trace[-1])
        self.reject(report_for(self.baseline), "incomplete admission")
        row["trace"]["events"] = trace
        trace[1]["data"] = "synthetic text"
        self.reject(report_for(self.baseline), "text-free")

    def test_absent_wkwebview_results_and_wrong_recovery(self):
        row = self.sample("rotation")
        report = report_for(self.baseline)
        row["observations"].pop("prompt_unobscured")
        self.reject(report, "required visible")
        row["observations"]["prompt_unobscured"] = True
        row["viewports"].pop("rotated")
        self.reject(report, "rotated viewport")
        remove_attempts(self.baseline, row)
        row = self.sample("app-switch")
        row["recovery"]["retained"]["hex"] = "6161"
        self.reject(report_for(self.baseline), "retained native bytes")

    def test_restart_failure_is_measured_and_requires_bound_old_proof(self):
        for outcome in ("same-generation", "no-new-generation", "uncertain"):
            with self.subTest(outcome=outcome):
                row = self.sample("app-switch")
                row_id = restart_without_fresh_attempt(self.baseline, row, outcome)
                row["capture_error"] = True
                report = (report_for(self.baseline, "inconclusive", "inconclusive", []) if outcome == "uncertain"
                          else report_for(self.baseline, "failing", "mandatory-failure", [row_id]))
                self.validate(report, report["status"])
                restart = row["recovery"]["restart"]
                if outcome != "uncertain":
                    restart["action_completed"] = False
                    self.reject(report, "completed foreground restart action")
                    restart["action_completed"] = True
                    proof = restart["observed" if outcome == "same-generation" else "begin_failure"]
                    proof["generation"] += 1
                    self.reject(report, "different attempt or generation|begin failure belongs to a different")
                    proof["generation"] -= 1
                    restart["previous"]["generation"] += 1
                    self.reject(report, "not bound to the old attempt")
                remove_attempts(self.baseline, row)

    def test_same_generation_restart_reconciles_sequences_across_omissions(self):
        row = self.sample("app-switch")
        restart_without_fresh_attempt(self.baseline, row, "same-generation")
        row.update(action_order=[1, 2], capture_error=True)
        recovery = row["recovery"]
        records = (recovery["before"], recovery["retained"], recovery["restart"]["observed"])
        for record in records:
            record.update(hex="6162", acceptedEvents=2)
        for counters, valid in (
            ((2, 2, 2), True), ((None, None, None), True), ((3, None, 3), True),
            ((2, 2, 4), False), ((2, 2, 3), False), ((2, None, 3), False),
        ):
            with self.subTest(counters=counters):
                for record, counter in zip(records, counters):
                    record.pop("nextSequence", None)
                    if counter is not None:
                        record["nextSequence"] = counter
                self.check_restart_sequence_grade(row, valid)

    def check_restart_sequence_grade(self, row, valid, diagnostic="nextSequence"):
        row_id = mark(row, "failing")
        failure = report_for(self.baseline, "failing", "mandatory-failure", [row_id])
        if valid:
            mark(row, "inconclusive")
            self.reject(failure, "expected failing.*foreground restart kept the same generation")
            mark(row, "failing")
            self.validate(failure, "failing")
            for support in ([], [row_id, "foreign-attempt"]):
                failure["decision"]["supporting_attempt_ids"] = support
                self.reject(failure, "disposition must reference")
            return
        self.reject(failure, f"expected inconclusive.*{diagnostic}")
        mark(row, "inconclusive")
        self.reject(failure, "report status must be inconclusive")
        failure["status"] = "inconclusive"
        self.reject(failure, "shell disposition must be inconclusive")
        held = report_for(self.baseline, "inconclusive", "inconclusive", [])
        self.validate(held, "inconclusive")
        held["decision"]["supporting_attempt_ids"] = [row_id]
        self.reject(held, "disposition must reference")

    def test_same_generation_restart_reconciles_outer_lengths_across_omitted_retained_list(self):
        row = self.sample("app-switch")
        restart_without_fresh_attempt(self.baseline, row, "same-generation")
        row.update(action_order=[1, 2], capture_error=True)
        recovery = row["recovery"]
        before, retained, observed = recovery["before"], recovery["retained"], recovery["restart"]["observed"]
        for record in (before, retained, observed):
            record.update(hex="616263", acceptedEvents=2)
            record.pop("eventLengths", None)
            record.pop("nextSequence", None)
        before["eventLengths"] = [1, 2]
        for sequence in (2, None):
            if sequence is None:
                retained.pop("nextSequence")
            else:
                retained["nextSequence"] = sequence
            for lengths in ([2, 1], [1, 2], None):
                with self.subTest(sequence=sequence, lengths=lengths):
                    if lengths is None:
                        observed.pop("eventLengths")
                    else:
                        observed["eventLengths"] = lengths
                    self.check_restart_sequence_grade(row, lengths != [2, 1], "eventLengths")

    def test_same_generation_restart_uses_ordered_lengths_from_any_snapshot(self):
        row = self.sample("app-switch")
        restart_without_fresh_attempt(self.baseline, row, "same-generation")
        row.update(action_order=[1, 2], capture_error=True)
        recovery = row["recovery"]
        before, retained, observed = recovery["before"], recovery["retained"], recovery["restart"]["observed"]
        for record in (before, retained, observed):
            record.update(hex="61" * 8100, acceptedEvents=9)
        for ordered, sequenced in ((before, retained), (observed, before)):
            ordered["eventLengths"] = [900] * 9
            for sequence, valid in ((3, False), (4, True)):
                with self.subTest(lengths_on_before=ordered is before, sequence=sequence):
                    sequenced["nextSequence"] = sequence
                    self.check_restart_sequence_grade(row, valid)
            del sequenced["nextSequence"]
            self.check_restart_sequence_grade(row, True)
            del ordered["eventLengths"]
            sequenced["nextSequence"] = 3
            self.check_restart_sequence_grade(row, True)
            del sequenced["nextSequence"]

    def test_fresh_recovery_sequence_controls_comparison_credit(self):
        report, _ = self.correction_fixture()
        correction_support = report["decision"]["supporting_attempt_ids"].copy()
        self.add_comparison(report, native_cohort())
        row = next(row for row in report["cohorts"]["comparison"]["attempts"] if row["case_id"] == "app-switch")
        before, retained = (row["recovery"][part] for part in ("before", "retained"))
        for counters, two_events, diagnostic in (
            ((2, 2, 2), False, ""), ((2, None, None), False, ""), ((None, 2, 2), False, ""),
            ((3, 2, 2), False, "nextSequence"), ((2, 3, 2), False, "nextSequence"),
            ((2, 2, 3), False, "nextSequence"), ((2, 3, 2), True, "nextSequence"),
            ((3, 3, 2), True, "unresolved error"), ((3, None, 2), True, "unresolved error"),
        ):
            with self.subTest(counters=counters, two_events=two_events):
                row["capture_error"] = two_events
                for record in (before, retained):
                    record.update(hex="6162" if two_events else "61", acceptedEvents=2 if two_events else 1)
                for record, counter in zip((before, retained, row["final"]), counters):
                    record.pop("nextSequence", None)
                    if counter is not None:
                        record["nextSequence"] = counter
                row["status"] = "pass"
                if not diagnostic:
                    self.validate(report, "failing")
                else:
                    self.reject(report, f"expected inconclusive.*{diagnostic}")
                    row_id = mark(row, "inconclusive")
                    self.reject(report, "shell disposition must be comparison-eligible")
                    held = report | {"decision": report["decision"] | {
                        "disposition": "comparison-eligible", "supporting_attempt_ids": correction_support,
                    }}
                    self.validate(held, "failing")
                    held["decision"]["supporting_attempt_ids"] = [*correction_support, row_id]
                    self.reject(held, "disposition must reference")

    def test_contradictory_restart_sequence_preserves_measured_retained_change(self):
        for change in ("bytes", "event count", "ordered lengths", "extra event"):
            with self.subTest(change=change):
                row = self.sample("app-switch")
                restart_without_fresh_attempt(self.baseline, row, "same-generation")
                recovery = row["recovery"]
                before, retained = recovery["before"], recovery["retained"]
                retained.update(hex="616263", acceptedEvents=2, eventLengths=[1, 2], nextSequence=3)
                before.update(hex="616263", acceptedEvents=2)
                if change == "bytes":
                    before["hex"] = "616264"
                elif change == "event count":
                    before["acceptedEvents"] = 1
                elif change == "ordered lengths":
                    before["eventLengths"] = [2, 1]
                else:
                    recovery["old_generation_extra_event"] = True
                recovery["restart"]["observed"].update(retained, nextSequence=2)

                row["status"] = "pass"
                self.reject(report_for(self.baseline), "expected failing.*retained native bytes or events changed")
                row_id = mark(row, "failing")
                report = report_for(self.baseline, "failing", "mandatory-failure", [row_id])
                self.validate(report, "failing")
                for support in ([], [row_id, "foreign-attempt"]):
                    report["decision"]["supporting_attempt_ids"] = support
                    self.reject(report, "disposition must reference")
                remove_attempts(self.baseline, row)

    def test_recovery_prefix_preserves_measured_retained_input_change_with_contradictory_restart(self):
        for case_id in sorted(evidence.RECOVERY):
            for change in ("bytes", "event count", "ordered lengths", "extra event"):
                with self.subTest(case=case_id, change=change):
                    self.baseline = bound_cohort()
                    row = self.sample(case_id)
                    row_id = restart_without_fresh_attempt(self.baseline, row, "same-generation")
                    row.update(action_order=[1, 2], capture_error=True)
                    recovery = row["recovery"]
                    before, retained = recovery["before"], recovery["retained"]
                    before.update(hex="616263", acceptedEvents=2)
                    retained.update(hex="616263", acceptedEvents=2, eventLengths=[1, 2], nextSequence=3)
                    if change == "bytes":
                        before["hex"] = "616264"
                    elif change == "event count":
                        before["acceptedEvents"] = 1
                    elif change == "ordered lengths":
                        before["eventLengths"] = [2, 1]
                    else:
                        recovery["old_generation_extra_event"] = True
                    recovery["restart"]["observed"].update(retained, nextSequence=2)

                    failed = report_for(self.baseline, "failing", "mandatory-failure", [row_id])
                    for grade in ("inconclusive", "pass"):
                        mark(row, grade)
                        self.reject(failed, "expected failing.*retained native bytes or events changed")
                    mark(row, "failing")
                    self.validate(failed, "failing")
                    for support in ([], [row_id, "foreign-attempt"]):
                        failed["decision"]["supporting_attempt_ids"] = support
                        self.reject(failed, "disposition must reference")
                    failed["decision"]["supporting_attempt_ids"] = [row_id]

                    transition = evidence.OBSERVATIONS[case_id][0]
                    for label, target, key, value, reason in (
                        ("malformed old snapshot", retained, "hex", "invalid", "hex"),
                        ("misbound old snapshot", retained, "generation", row["generation"] + 1,
                         "different attempt or generation"),
                        ("missing actions", row, "action_order", None, "missing or unordered prescribed actions"),
                        ("invalid actions", row, "action_order", [2, 1], "missing or unordered prescribed actions"),
                        ("unconfirmed transition", row["observations"], transition, False,
                         "foreground transition was not established"),
                        ("uncertain delivery", recovery, "delivery_uncertain", True, "delivery is uncertain"),
                    ):
                        with self.subTest(control=label):
                            original = target.pop(key)
                            if value is not None:
                                target[key] = value
                            self.reject(failed, f"expected inconclusive.*{reason}")
                            mark(row, "inconclusive")
                            self.validate(report_for(self.baseline, "inconclusive", "inconclusive", []),
                                          "inconclusive")
                            target[key] = original
                            mark(row, "failing")

                    before.update(retained)
                    recovery["old_generation_extra_event"] = False
                    self.reject(failed, "expected inconclusive.*nextSequence counters disagree")
                    mark(row, "inconclusive")
                    held = report_for(self.baseline, "inconclusive", "inconclusive", [])
                    self.validate(held, "inconclusive")
                    held["decision"]["supporting_attempt_ids"] = [row_id]
                    self.reject(held, "disposition must reference")

                    recovery["restart"]["observed"].update(retained)
                    self.reject(held, "expected failing.*foreground restart kept the same generation")
                    mark(row, "failing")
                    self.validate(failed, "failing")

    def test_invalid_ordinary_final_sequence_preserves_independent_failures(self):
        for field, value, diagnostic in (
            ("start_empty", False, "unexpected startup input"),
            ("replayed", True, "replayed input"),
            ("cursor_visible", False, "visible observation failed"),
        ):
            with self.subTest(field=field):
                row = self.sample("english-return")
                row["final"]["nextSequence"] = 3
                (row["observations"] if field == "cursor_visible" else row)[field] = value
                self.reject(report_for(self.baseline), f"expected failing.*{diagnostic}")
                row_id = mark(row, "failing")
                self.validate(report_for(self.baseline, "failing", "mandatory-failure", [row_id]), "failing")
                remove_attempts(self.baseline, row)

    def test_completed_recovery_prefix_requires_proven_restart_failure(self):
        for case_id in sorted(evidence.RECOVERY):
            for outcome, proof_key in (("same-generation", "observed"), ("no-new-generation", "begin_failure")):
                with self.subTest(case=case_id, outcome=outcome):
                    row = self.sample(case_id)
                    row_id = restart_without_fresh_attempt(self.baseline, row, outcome)
                    row.update(action_order=[1, 2], capture_error=True)
                    failed = report_for(self.baseline, "failing", "mandatory-failure", [row_id])
                    self.validate(failed, "failing")
                    saved = copy.deepcopy(row)
                    transition = evidence.OBSERVATIONS[case_id][0]
                    for label, mutate, reason in (
                        ("uncertain", lambda: restart.update(outcome="uncertain"), "restart outcome is uncertain"),
                        ("absent proof", lambda: restart.pop(proof_key), "requires an object"),
                        ("mismatched proof", lambda: restart[proof_key].update(generation=row["generation"] + 1),
                         "different attempt or generation|begin failure belongs to a different"),
                        ("unbound restart", lambda: restart["previous"].update(generation=row["generation"] + 1),
                         "not bound to the old attempt"),
                        ("incomplete gesture", lambda: restart.update(action_completed=False),
                         "completed foreground restart action"),
                        ("contradictory visible start", lambda: row["observations"].update(started_fresh=True),
                         "conflicts with the visible"),
                        ("missing visible result", lambda: row["observations"].pop("started_fresh"),
                         "visible fresh-start observation"),
                        ("missing return", lambda: row["observations"].pop(transition), "transition was not established"),
                        ("fresh final", lambda: row.update(final=native(
                            dict(restart["previous"], attemptId=row["attemptId"] + 1, generation=row["generation"] + 1),
                            self.cases[case_id]["expected"]["afterHex"])),
                         "conflicts with a new generation|does not match the retained"),
                        ("reordered", lambda: row.update(action_order=[2, 1]), "unordered prescribed actions"),
                        ("boolean action", lambda: row.update(action_order=[True, 2]), "unordered prescribed actions"),
                        ("float action", lambda: row.update(action_order=[1, 2.0]), "unordered prescribed actions"),
                    ):
                        with self.subTest(control=label):
                            row.clear()
                            row.update(copy.deepcopy(saved))
                            restart = row["recovery"]["restart"]
                            row["replayed"] = True
                            mutate()
                            self.reject(failed, reason)
                            mark(row, "inconclusive")
                            self.validate(report_for(self.baseline, "inconclusive", "inconclusive", []), "inconclusive")
                    remove_attempts(self.baseline, row)

    def test_fresh_recovery_needs_the_full_action_order(self):
        for case_id in sorted(evidence.RECOVERY):
            with self.subTest(case=case_id):
                row = self.sample(case_id)
                report = report_for(self.baseline, "inconclusive", "inconclusive", [])
                self.validate(report, "inconclusive")
                row["action_order"] = [1, 2]
                self.reject(report, "fresh foreground restart requires all prescribed actions")
                mark(row, "inconclusive")
                self.validate(report, "inconclusive")
                remove_attempts(self.baseline, row)

    def test_repeated_restart_failure_requires_independent_old_attempts(self):
        case = self.cases["lock-foreground"]
        baseline_ids = []
        for suffix in ("failure", "repeat"):
            row = add_attempt(self.baseline, case, suffix)
            baseline_ids.append(restart_without_fresh_attempt(self.baseline, row, "same-generation"))
        corrected = bound_cohort("3", "4")
        persistent = add_attempt(corrected, case, "persistent")
        persistent_id = restart_without_fresh_attempt(corrected, persistent, "same-generation")
        report = report_for(self.baseline, "failing", "comparison-eligible", [*baseline_ids, persistent_id])
        report["cohorts"]["corrected"] = corrected
        report["correction"] = {"case_id": case["id"], "layer": "synthetic foreground layer",
                                "change": "synthetic scoped correction", "scope": ["synthetic source path"],
                                "baseline_attempt_ids": baseline_ids}
        report["correction"]["reviewed_diff"] = reviewed_diff(self.baseline, corrected, report["correction"])
        self.validate(report, "failing")
        original, repeat = self.baseline["attempts"]
        retained = retained_record(self.baseline, repeat)["recovery_capture"]
        original_ref = repeat["recovery"]["restart"]["ref"]
        repeat["recovery"]["restart"]["ref"] = retained["restart"]["ref"] = original["recovery"]["restart"]["ref"]
        self.reject(report, "foreground restart observation is reused")
        repeat["recovery"]["restart"]["ref"] = retained["restart"]["ref"] = original_ref
        for key in ("attemptId", "generation"):
            repeat[key] = self.baseline["launches"][0]["measurements"][1][key] = original[key]
            retained[key] = original[key]
        repeat["recovery"] = copy.deepcopy(original["recovery"])
        repeat["recovery"]["restart"]["ref"] = retained["restart"]["ref"] = "different synthetic restart reference"
        self.reject(report, "native attempt or generation is reused")

    def test_fresh_recovery_cannot_reuse_a_bound_before_identity(self):
        case = self.cases["app-switch"]
        first = self.sample(case["id"])
        add_attempt(self.baseline, case, "fresh")
        report = report_for(self.baseline, "inconclusive", "inconclusive", [])
        self.validate(report, "inconclusive")
        native_id, generation = first["attemptId"], first["generation"]
        for counters in ((native_id, generation), (native_id, generation + 1), (native_id + 1, generation)):
            with self.subTest(old_counters=counters):
                mutated = copy.deepcopy(report)
                cohort = mutated["cohorts"]["baseline"]
                reused, fresh = cohort["attempts"]
                recovery = fresh["recovery"]
                for record in (recovery["before"], recovery["retained"], recovery["restart"]["previous"]):
                    record.update(attemptId=counters[0], generation=counters[1])
                self.reject(mutated, f"{reused['id']}: expected inconclusive .*is reused")
                mark(reused, "inconclusive")
                self.reject(mutated, f"{fresh['id']}: expected inconclusive .*is reused")
                mark(fresh, "inconclusive")
                self.validate(report_for(cohort, "inconclusive", "inconclusive", []), "inconclusive")

    def test_fresh_recovery_requires_greater_generation_and_exact_input(self):
        row = self.sample("lock-foreground")
        report = report_for(self.baseline, "inconclusive", "inconclusive", [])
        self.validate(report, "inconclusive")
        row["final"]["hex"] = "61"
        self.reject(report, "final bytes differ")
        row["final"]["hex"] = self.cases["lock-foreground"]["expected"]["afterHex"]
        row["recovery"]["restart"]["observed"]["generation"] -= 1
        self.reject(report, "fresh attempt and generation")

    def test_plausible_old_counters_need_matching_recovery_evidence_before_counting_as_reuse(self):
        first = self.sample("app-switch")
        second = add_attempt(self.baseline, self.cases["app-switch"], "second")
        complete = report_for(self.baseline, "inconclusive", "inconclusive", [])
        for defect, reason in (
            ("case", "lacks the old native attempt"),
            ("retained", "different attempt or generation"),
            ("previous", "not bound to the old attempt"),
            ("action", "missing completed foreground restart action"),
            ("observed", "did not identify a fresh attempt and generation"),
            ("visible", "conflicts with the visible fresh-start observation"),
        ):
            with self.subTest(defect=defect):
                report = copy.deepcopy(complete)
                row = report["cohorts"]["baseline"]["attempts"][1]
                recovery = row["recovery"]
                restart = recovery["restart"]
                for record in (recovery["before"], recovery["retained"], restart["previous"]):
                    record["attemptId"] = first["attemptId"]
                if defect == "case":
                    recovery["before"]["caseId"] = "lock-foreground"
                elif defect in ("retained", "previous"):
                    proof = recovery["retained"] if defect == "retained" else restart["previous"]
                    proof["attemptId"] += 1
                elif defect == "action":
                    restart["action_completed"] = False
                elif defect == "observed":
                    restart["observed"]["generation"] -= 1
                else:
                    row["observations"].pop("started_fresh")
                self.reject(report, f"{second['id']}: expected inconclusive .*{reason}")
                mark(row, "inconclusive")
                self.validate(report, "inconclusive")

    def test_mismatched_bytes_or_replay(self):
        row = self.sample("english-return")
        row["final"]["hex"] = "6f6b0d6f6b0d"
        self.reject(report_for(self.baseline), "final bytes differ")
        row["final"]["hex"] = "6f6b0d"
        row["replayed"] = True
        self.reject(report_for(self.baseline), "replayed input")

    def test_missing_case_or_paste_route_cannot_pass(self):
        for case_id, route in (("rotation", None), ("paste-short", "native")):
            with self.subTest(case=case_id, route=route):
                complete = self.complete(self.baseline)
                remove_attempts(self.baseline, *(row for row in self.baseline["attempts"]
                                                 if (row["case_id"], row.get("route")) == (case_id, route)))
                self.reject(complete, "report status must be inconclusive")
                remove_attempts(self.baseline, *self.baseline["attempts"])

    def test_duplicate_attempt_ids_and_duplicate_native_runs(self):
        row = self.sample()
        duplicate = copy.deepcopy(row)
        self.baseline["attempts"].append(duplicate)
        self.reject(report_for(self.baseline), "duplicate measured attempt ID")
        duplicate["id"] += "-renamed"
        retain_measurement(self.baseline, duplicate)
        self.reject(report_for(self.baseline), "native attempt or generation is reused")

    def test_failure_keeps_old_evidence_and_requires_two_fresh_passes(self):
        self.complete(self.baseline)
        case = self.cases["english-return"]
        failure = add_attempt(self.baseline, case, "failure")
        failure["observations"]["cursor_visible"] = False
        failure_id = mark(failure, "failing")
        add_attempt(self.baseline, case, "fresh-1")
        self.validate(report_for(self.baseline, "failing", "mandatory-failure", [failure_id]), "failing")
        add_attempt(self.baseline, case, "fresh-2")
        support = [row["id"] for row in self.baseline["attempts"] if row["case_id"] != case["id"]]
        support.extend(row["id"] for row in self.baseline["attempts"][-2:])
        self.validate(report_for(self.baseline, support=support), "pass")

    def test_f2_own_launch_window_is_required(self):
        original = self.complete(self.baseline)
        launch = self.baseline["launches"][0]
        launch["capture_segment"] = {"start_ms": 100, "end_ms": 300}
        other = start_launch(self.baseline)
        other["capture_segment"] = {"start_ms": 0, "end_ms": 500}
        self.validate(original, "pass")

        for label, start, end, same_recording, launch_window, passes in (
            ("wholly outside", 300, 400, True, True, False),
            ("partly outside", 50, 150, True, True, False),
            ("left boundary", 100, 150, True, True, True),
            ("right boundary", 250, 300, True, True, True),
            ("independent recording", 300, 400, False, True, True),
            ("no launch window", 300, 400, True, False, True),
            ("no observation window", None, None, True, True, True),
        ):
            with self.subTest(window=label):
                report = copy.deepcopy(original)
                cohort = report["cohorts"]["baseline"]
                row = cohort["attempts"][0]
                own_launch = cohort["launches"][0]
                if not launch_window:
                    del own_launch["capture_segment"]
                ref = own_launch["ref"] if same_recording else row["ref"]
                if start is None:
                    row["ref"] = retained_record(cohort, row)["ref"] = ref
                else:
                    record_window(cohort, row, ref, start, end)
                if passes:
                    self.validate(report, "pass")
                    report["decision"]["supporting_attempt_ids"].remove(row["id"])
                else:
                    self.reject(report, f"{row['id']}: expected inconclusive .*outside the enclosing launch")
                    mark(row, "inconclusive")
                    report.update(status="inconclusive", reasons=["synthetic window outside own launch"])
                    report["decision"]["disposition"] = "inconclusive"
                    self.reject(report, "disposition must reference the attempts that establish it")
                    report["decision"]["supporting_attempt_ids"] = []
                    self.validate(report, "inconclusive")
                    report["decision"]["supporting_attempt_ids"] = [row["id"]]
                self.reject(report, "disposition must reference the attempts that establish it")

    def test_f2_recording_chronology_matches_ledger(self):
        cohort = self.baseline
        for interleaved in (False, True):
            with self.subTest(interleaved=interleaved):
                self.baseline = copy.deepcopy(cohort)
                self.check_f2_recording_chronology(interleaved)

    def check_f2_recording_chronology(self, interleaved):
        self.complete(self.baseline)
        case = self.cases["english-return"]
        support = [row["id"] for row in self.baseline["attempts"] if row["case_id"] != case["id"]]
        launch = self.baseline["launches"][0]
        launch["capture_segment"] = {"start_ms": 0, "end_ms": 500}
        failure = add_attempt(self.baseline, case, "failure")
        failure["observations"]["cursor_visible"] = False
        failure_id = mark(failure, "failing")
        record_window(self.baseline, failure, launch["ref"], 200, 300)
        if interleaved:
            independent = add_attempt(self.baseline, self.cases["ukrainian-return"], "independent")
            record_window(self.baseline, independent, independent["ref"], 0, 100)
            replaced = next(row["id"] for row in self.baseline["attempts"]
                            if row["case_id"] == independent["case_id"])
            support.remove(replaced)
            support.append(independent["id"])
        earlier = [add_attempt(self.baseline, case, f"earlier-{index}") for index in range(2)]
        for index, row in enumerate(earlier):
            record_window(self.baseline, row, launch["ref"], index * 100, (index + 1) * 100)
        claimed = report_for(self.baseline, support=[*support, *(row["id"] for row in earlier)])
        for row in earlier:
            self.reject(claimed, f"{row['id']}: expected inconclusive .*recording order")
            mark(row, "inconclusive")
        self.reject(claimed, "report status must be failing")
        honest = report_for(self.baseline, "failing", "mandatory-failure", [failure_id])
        self.validate(honest, "failing")
        honest["decision"]["supporting_attempt_ids"].append(earlier[-1]["id"])
        self.reject(honest, "disposition must reference the attempts that establish it")

        if interleaved:
            outside = add_attempt(self.baseline, case, "outside")
            record_window(self.baseline, outside, launch["ref"], 450, 600)
            self.reject(honest, f"{outside['id']}: expected inconclusive .*outside the enclosing launch")
            mark(outside, "inconclusive")
            later = [add_attempt(self.baseline, case, f"later-{index}") for index in range(2)]
            for index, row in enumerate(later):
                record_window(self.baseline, row, launch["ref"], 300 + index * 100, 400 + index * 100)
            fresh_support = [*support, *(row["id"] for row in later)]
            fresh = report_for(self.baseline, support=fresh_support)
            self.validate(fresh, "pass")
            self.assertEqual(outside["measurement_position"], retained_record(self.baseline, outside)["position"])
            fresh["decision"]["supporting_attempt_ids"] = [*fresh_support[:-1], outside["id"]]
            self.reject(fresh, "disposition must reference the attempts that establish it")

    def test_shared_cohort_recording_windows_are_forward_ordered_across_retained_launches(self):
        cohort = self.baseline
        self.complete(cohort)
        case = self.cases["english-return"]
        untouched = [row["id"] for row in cohort["attempts"] if row["case_id"] != case["id"]]
        failure = add_attempt(cohort, case, "failure")
        failure["observations"]["cursor_visible"] = False
        failure_id = mark(failure, "failing")
        shared = "synthetic observation recording across launches"
        record_window(cohort, failure, shared, 200, 300)

        launch = start_launch(cohort)
        followups = [add_attempt(cohort, case, f"followup-{index}") for index in range(2)]
        for index, row in enumerate(followups):
            self.assertEqual(row["launch_id"], launch["id"])
            self.assertLess(row["attemptId"], failure["attemptId"])
            self.assertLess(row["generation"], failure["generation"])
            record_window(cohort, row, shared, index * 100, (index + 1) * 100)
        followup_ids = [row["id"] for row in followups]
        support = [*untouched, *followup_ids]

        claimed = report_for(cohort, support=support)
        for row in followups:
            self.reject(claimed, f"{row['id']}: expected inconclusive .*recording order")
            mark(row, "inconclusive")
        self.reject(claimed, "report status must be failing")
        honest = report_for(cohort, "failing", "mandatory-failure", [failure_id])
        self.validate(honest, "failing")
        honest["decision"]["supporting_attempt_ids"].extend(followup_ids)
        self.reject(honest, "disposition must reference the attempts that establish it")

        for index, row in enumerate(followups):
            start = 300 + index * 100
            record_window(cohort, row, shared, start, start + 100)
            row["status"] = "pass"
            del row["reason"]
        self.validate(claimed, "pass")
        claimed["decision"]["supporting_attempt_ids"] = [*support, failure_id]
        self.reject(claimed, "disposition must reference the attempts that establish it")

    def test_invalid_own_launch_window_does_not_reserve_or_advance_following_observation(self):
        cohort = self.baseline
        self.complete(cohort)
        case = self.cases["english-return"]
        untouched = [row["id"] for row in cohort["attempts"] if row["case_id"] != case["id"]]
        launch = start_launch(cohort)
        launch["capture_segment"] = {"start_ms": 0, "end_ms": 500}

        outside = add_attempt(cohort, case, "outside")
        record_window(cohort, outside, launch["ref"], 450, 600)
        first = add_attempt(cohort, case, "contained-0")
        record_window(cohort, first, launch["ref"], 300, 400)
        second = add_attempt(cohort, case, "contained-1")
        record_window(cohort, second, launch["ref"], 400, 500)
        support = [*untouched, first["id"], second["id"]]
        report = report_for(cohort, support=support)

        self.reject(report, f"{outside['id']}: expected inconclusive .*outside the enclosing launch")
        mark(outside, "inconclusive")
        self.validate(report, "pass")

        outside["observations"]["cursor_visible"] = False
        self.reject(report, f"{outside['id']}: expected failing .*cursor")
        mark(outside, "failing")
        self.validate(report, "pass")
        report["decision"]["supporting_attempt_ids"] = [*support[:-1], outside["id"]]
        self.reject(report, "disposition must reference the attempts that establish it")

    def test_older_native_attempts_cannot_be_reordered_as_fresh_passes(self):
        report = self.complete(self.baseline)
        case = self.cases["english-return"]
        failure = add_attempt(self.baseline, case, "failure")
        failure["observations"]["cursor_visible"] = False
        failure_id = mark(failure, "failing")
        attempts = self.baseline["attempts"]
        first, second = attempts[:2]
        attempts[:] = [*attempts[2:], first, second]
        self.reject(report, "native attempt or generation is out of order")
        mark(first, "inconclusive")
        mark(second, "inconclusive")
        held = report_for(self.baseline, "failing", "mandatory-failure", [failure_id])
        self.validate(held, "failing")

    def test_native_counters_can_restart_on_a_separate_app_launch(self):
        report = self.complete(self.baseline)
        first, second = self.baseline["attempts"][-2:]
        remove_attempts(self.baseline, second)
        start_launch(self.baseline)
        case = self.cases[second["case_id"]]
        fresh = add_attempt(self.baseline, case, "relaunched")
        self.assertLess(fresh["generation"], first["generation"])
        report["decision"]["supporting_attempt_ids"][-1] = fresh["id"]
        self.validate(report, "pass")

    def test_closed_launch_successes_cannot_clear_a_new_failure(self):
        complete = self.complete(self.baseline)
        case = self.cases["english-return"]
        attempts = self.baseline["attempts"]
        old_rows = attempts.copy()
        first, second = old_rows[:2]
        start_launch(self.baseline)
        failed = add_attempt(self.baseline, case, "new-failure")
        failed["observations"]["cursor_visible"] = False
        failure_id = mark(failed, "failing")
        held = report_for(self.baseline, "failing", "mandatory-failure", [failure_id])
        self.validate(held, "failing")
        for submitted in ([*old_rows[2:], failed, first, second], [failed, *old_rows]):
            attempts[:] = submitted
            forged = report_for(self.baseline, support=complete["decision"]["supporting_attempt_ids"])
            self.reject(forged, "out of order")
            moved = submitted[submitted.index(failed) + 1:]
            for row in moved:
                mark(row, "inconclusive")
            self.validate(held, "failing")
            for row in moved:
                row.update(status="pass")
                row.pop("reason")
        attempts[:] = [*old_rows[2:], failed, first, second]
        for row in (first, second):
            mark(row, "inconclusive")
        self.validate(held, "failing")
        start_launch(self.baseline)
        later = [add_attempt(self.baseline, case, f"later-{i}") for i in range(2)]
        self.assertEqual(later[0]["generation"], failed["generation"])
        support = [row["id"] for row in old_rows[2:]] + [row["id"] for row in later]
        self.validate(report_for(self.baseline, support=support), "pass")

    def test_partially_bound_history_precedes_later_independent_passes(self):
        early = self.sample("app-switch")
        report = self.complete(self.baseline)
        attempts = self.baseline["attempts"]
        later = [row for row in attempts[1:] if row["case_id"] == early["case_id"]]
        self.assertEqual(len(later), 2)
        support = report["decision"]["supporting_attempt_ids"]
        support.remove(early["id"])
        early.pop("launch_ref")
        mark(early, "inconclusive")
        attempts.append(attempts.pop(0))
        self.validate(report, "pass")

        early.update(launch_ref="conflicting capture", attemptId=later[0]["attemptId"],
                     generation=later[0]["generation"], recovery=copy.deepcopy(later[0]["recovery"]))
        early["recovery"]["before"].update(attemptId=later[1]["attemptId"], generation=later[1]["generation"])
        self.validate(report, "pass")
        early["status"] = "pass"
        self.reject(report, "does not match its retained launch and measurement")
        mark(early, "inconclusive")
        support[support.index(later[0]["id"])] = early["id"]
        self.reject(report, "disposition must reference the attempts that establish it")

    def test_conflicting_old_recovery_snapshot_cannot_poison_later_bound_measurements(self):
        for case_id in sorted(evidence.RECOVERY):
            cohort = bound_cohort()
            make_recipes(cohort, self.cases)
            early = add_attempt(cohort, self.cases[case_id], "early")
            complete = self.complete(cohort)
            same_case = [row for row in cohort["attempts"][1:] if row["case_id"] == case_id]
            unrelated = [row for row in cohort["attempts"] if row["case_id"] == "english-return"]
            self.assertEqual(len(same_case), 2)
            self.assertEqual(len(unrelated), 2)
            for defect, counters, grade, reason in (
                ("wrong case", {"attemptId": same_case[0]["attemptId"]}, "inconclusive", "lacks the old native attempt"),
                ("conflicting retained", {"generation": unrelated[0]["generation"]}, "inconclusive",
                 "different attempt or generation"),
                ("conflicting previous", {"attemptId": same_case[-1]["attemptId"] + 10}, "inconclusive",
                 "not bound to the old attempt"),
                ("non-increasing fresh", {"generation": same_case[-1]["generation"] + 10}, "inconclusive",
                 "fresh attempt and generation"),
                ("mutation with conflicting previous",
                 {"attemptId": same_case[0]["attemptId"], "generation": unrelated[0]["generation"]},
                 "failing", "retained native bytes or events changed"),
                ("initial mismatch with later generation", {"generation": same_case[-1]["generation"] + 10},
                 "failing", "initial bytes differ from the manifest"),
            ):
                with self.subTest(case=case_id, defect=defect):
                    report = copy.deepcopy(complete)
                    invalid = report["cohorts"]["baseline"]["attempts"][0]
                    recovery = invalid["recovery"]
                    restart = recovery["restart"]
                    if defect == "mutation with conflicting previous":
                        set_old_recovery_snapshots(invalid, "78", "79", capture_error=True)
                    elif defect == "initial mismatch with later generation":
                        set_old_recovery_snapshots(invalid, "78", "78", capture_error=False)
                    recovery["before"].update(counters)
                    if defect == "wrong case":
                        recovery["before"]["caseId"] = "english-return"
                    if defect != "conflicting retained":
                        recovery["retained"].update(counters)
                    if defect not in ("conflicting previous", "mutation with conflicting previous"):
                        restart["previous"].update(counters)

                    self.reject(report, f"{early['id']}: expected {grade} .*{reason}")
                    mark(invalid, grade)
                    support = report["decision"]["supporting_attempt_ids"]
                    support.remove(early["id"])
                    self.validate(report, "pass")
                    for later in (*same_case, *unrelated):
                        with self.subTest(missing_support=later["id"]):
                            report["decision"]["supporting_attempt_ids"] = [key for key in support if key != later["id"]]
                            self.reject(report, "disposition must reference the attempts that establish it")
                    report["decision"]["supporting_attempt_ids"] = [*support, early["id"]]
                    self.reject(report, "disposition must reference the attempts that establish it")

    def test_bound_recovery_primary_remains_in_chronology_when_old_snapshot_conflicts(self):
        early = self.sample("app-switch")
        report = self.complete(self.baseline)
        following = self.baseline["attempts"][1]
        early["recovery"]["before"]["caseId"] = following["case_id"]
        mark(early, "inconclusive")
        report["decision"]["supporting_attempt_ids"].remove(early["id"])
        self.validate(report, "pass")

        measurement = self.baseline["launches"][0]["measurements"][0]
        for value, reason in ((following["generation"], "is reused"),
                              (following["generation"] + 1, "is out of order")):
            with self.subTest(primary_generation=value):
                early["generation"] = measurement["generation"] = value
                early["recovery"]["restart"]["observed"]["generation"] = early["final"]["generation"] = value
                self.reject(report, f"{following['id']}: expected inconclusive .*{reason}")

    def test_partially_bound_retained_counters_disqualify_later_passes(self):
        case = self.cases["english-return"]
        for native_id, generation, diagnostic in (
            (4, 4, "is reused"),
            (4, 2, "is reused"),
            (2, 4, "is reused"),
            (5, 2, "is out of order"),
            (2, 5, "is out of order"),
        ):
            with self.subTest(attemptId=native_id, generation=generation):
                cohort = bound_cohort()
                make_recipes(cohort, self.cases)
                early = add_attempt(cohort, case, "partial")
                report = self.complete(cohort)
                reused, fresh = [row for row in cohort["attempts"][1:] if row["case_id"] == case["id"]]
                cohort["launches"][0]["measurements"][0].update(attemptId=native_id, generation=generation)
                early.pop("launch_ref")
                mark(early, "inconclusive")
                report["decision"]["supporting_attempt_ids"].remove(early["id"])
                self.reject(report, f"{reused['id']}: expected inconclusive .*{diagnostic}")

                mark(reused, "inconclusive")
                self.reject(report, "report status must be inconclusive")
                held = report_for(cohort, "inconclusive", "inconclusive", [])
                self.validate(held, "inconclusive")
                self.reject(report_for(cohort, "inconclusive", "inconclusive", [reused["id"], fresh["id"]]),
                            "disposition must reference the attempts that establish it")

    def test_reused_partial_identity_cannot_support_failure_reproduction(self):
        case = self.cases["english-return"]
        early = self.sample(case["id"])
        reused = add_attempt(self.baseline, case, "reused")
        fresh = add_attempt(self.baseline, case, "fresh")
        self.baseline["launches"][0]["measurements"][0].update(attemptId=reused["attemptId"],
                                                              generation=reused["generation"])
        early.pop("launch_ref")
        mark(early, "inconclusive")
        for row in (reused, fresh):
            row["observations"]["cursor_visible"] = False
            mark(row, "failing")
        report = report_for(self.baseline, "failing", "mandatory-failure", [reused["id"], fresh["id"]])
        self.reject(report, f"{reused['id']}: expected inconclusive .*is reused")
        mark(reused, "inconclusive")
        report["decision"]["supporting_attempt_ids"].remove(reused["id"])
        self.validate(report, "failing")
        report["correction"] = {"case_id": case["id"], "layer": "synthetic viewport layer",
                                "change": "synthetic scoped correction", "scope": ["synthetic source path"],
                                "baseline_attempt_ids": [reused["id"], fresh["id"]]}
        self.reject(report, "correction requires the same unresolved measured failure twice")

    def test_later_and_unpositioned_partial_rows_still_hold_the_case(self):
        self.complete(self.baseline)
        start_launch(self.baseline)
        late = self.sample("app-switch")
        late.pop("launch_ref")
        mark(late, "inconclusive")
        attempts = self.baseline["attempts"]
        attempts.insert(0, attempts.pop())
        held = report_for(self.baseline, "inconclusive", "inconclusive", [])
        self.validate(held, "inconclusive")
        self.reject(report_for(self.baseline, support=[row["id"] for row in attempts if row is not late]),
                    "report status must be inconclusive")

        self.baseline["launches"][-1]["measurements"].clear()
        self.validate(held, "inconclusive")

    def test_attempt_must_match_retained_launch_and_measurement(self):
        row = self.sample("english-return")
        report = report_for(self.baseline)
        for change in ({"launch_id": "unknown"}, {"launch_ref": "wrong"}, {"measurement_position": 2},
                       {"attemptId": 23, "generation": 23}):
            with self.subTest(change=change):
                original = row.copy()
                row.update(change)
                self.reject(report, "retained launch and measurement")
                row.update(original)
        for ref in (None, "different observation"):
            with self.subTest(retained_ref=ref):
                record = retained_record(self.baseline, row)
                record.pop("ref")
                if ref is not None:
                    record["ref"] = ref
                self.reject(report, "retained measurement observation reference")
                mark(row, "inconclusive")
                self.validate(report_for(self.baseline, "inconclusive", "inconclusive", []), "inconclusive")
                record["ref"] = row["ref"]
                mark(row, "pass")
        self.baseline["attempts"].clear()
        self.reject(report, "retained measurement has no submitted attempt")

    def test_launch_records_require_independent_references_and_order(self):
        self.sample("english-return")
        later = start_launch(self.baseline)
        add_attempt(self.baseline, self.cases["english-return"], "later")
        report = report_for(self.baseline, "inconclusive", "inconclusive", [])
        first = self.baseline["launches"][0]
        original = later.copy()
        for key in ("ref", "order", "id"):
            with self.subTest(key=key):
                later[key] = first[key]
                self.reject(report, "retained launches require ordered, unique labels and capture references")
                later.update(original)

    def test_truthful_setup_hold_and_inconclusive_cli_modes(self):
        hold = report_for(None, "setup-hold", "inconclusive", [])
        self.validate(hold, "setup-hold")
        row = self.sample()
        row.pop("checkpoint")
        mark(row, "inconclusive")
        self.validate(report_for(self.baseline, "inconclusive", "inconclusive", []), "inconclusive")
        with TemporaryDirectory() as tmp:
            path = Path(tmp) / "report.json"
            path.write_text(json.dumps(hold), encoding="utf-8")
            argv = ["--manifest", str(MANIFEST), "--report", str(path)]
            for mode, exit_code in (("--check-report", 0), ("--require-pass", 1)):
                with self.subTest(mode=mode), redirect_stdout(StringIO()) as output:
                    self.assertEqual(evidence.main([*argv, mode]), exit_code)
                    self.assertIn("W2 report valid: setup-hold", output.getvalue())

    def correction_fixture(self, case_id="english-return", failed_observation="cursor_visible", *, route=None):
        case = self.cases[case_id]
        baseline_ids = []
        for tag in ("original", "repeat"):
            row = add_attempt(self.baseline, case, tag, route)
            if failed_observation is None:
                row["start_empty"] = False
            else:
                row["observations"][failed_observation] = False
            baseline_ids.append(mark(row, "failing"))
        corrected = bound_cohort("3", "4")
        corrected["tuple"]["app"]["version"] = "0.1.1"
        corrected["tuple"]["app"]["build"] = "2"
        corrected["build"]["installation"]["app"] = copy.deepcopy(corrected["tuple"]["app"])
        corrected["fingerprint"] = evidence.fingerprint(corrected["tuple"])
        make_recipes(corrected, self.cases)
        row = add_attempt(corrected, case, "corrected", route)
        if failed_observation is None:
            row["start_empty"] = False
        else:
            row["observations"][failed_observation] = False
        corrected_id = mark(row, "failing")
        report = report_for(self.baseline, "failing", "comparison-eligible", [*baseline_ids, corrected_id])
        report["cohorts"]["corrected"] = corrected
        report["correction"] = {"case_id": case["id"], "layer": "synthetic viewport layer",
                                "change": "synthetic scoped correction", "scope": ["synthetic source path"],
                                "baseline_attempt_ids": baseline_ids}
        report["correction"]["reviewed_diff"] = reviewed_diff(self.baseline, corrected, report["correction"])
        return report, corrected

    def test_f2_baseline_repeat_with_inverted_window_cannot_support_comparison(self):
        report, _ = self.correction_fixture()
        first, repeat = self.baseline["attempts"]
        launch = self.baseline["launches"][0]
        launch["capture_segment"] = {"start_ms": 0, "end_ms": 200}
        record_window(self.baseline, first, launch["ref"], 0, 100)
        record_window(self.baseline, repeat, launch["ref"], 100, 200)
        self.validate(report, "failing")
        record_window(self.baseline, first, launch["ref"], 100, 200)
        record_window(self.baseline, repeat, launch["ref"], 0, 100)
        self.reject(report, "same unresolved measured failure twice on the baseline")

        honest = report_for(self.baseline, "failing", "mandatory-failure", [first["id"], repeat["id"]])
        self.validate(honest, "failing")
        honest["decision"]["supporting_attempt_ids"].remove(repeat["id"])
        self.reject(honest, "disposition must reference the attempts that establish it")

    def test_f2_corrected_failure_outside_launch_cannot_support_persistence(self):
        report, corrected = self.correction_fixture()
        row = corrected["attempts"][0]
        launch = corrected["launches"][0]
        launch["capture_segment"] = {"start_ms": 0, "end_ms": 100}
        record_window(corrected, row, launch["ref"], 0, 100)
        self.validate(report, "failing")
        record_window(corrected, row, launch["ref"], 100, 200)

        forged = copy.deepcopy(report)
        self.add_comparison(forged, native_cohort())
        self.reject(forged, "persistent corrected-build mandatory failure")
        self.reject(report, "shell disposition must be mandatory-failure")
        report["decision"]["disposition"] = "mandatory-failure"
        self.validate(report, "failing")
        report["decision"]["supporting_attempt_ids"].remove(row["id"])
        self.reject(report, "disposition must reference the attempts that establish it")

    def test_f2_candidate_chronology_across_cases_cannot_complete_clean_matrix(self):
        report, _ = self.correction_fixture()
        correction_support = report["decision"]["supporting_attempt_ids"].copy()
        candidate = native_cohort()
        self.add_comparison(report, candidate)
        first = candidate["attempts"][0]
        later = next(row for row in candidate["attempts"] if row["case_id"] != first["case_id"])
        launch = candidate["launches"][0]
        launch["capture_segment"] = {"start_ms": 0, "end_ms": 200}
        record_window(candidate, first, launch["ref"], 0, 100)
        record_window(candidate, later, launch["ref"], 100, 200)
        self.validate(report, "failing")
        record_window(candidate, first, launch["ref"], 100, 200)
        record_window(candidate, later, launch["ref"], 0, 100)
        self.reject(report, f"{later['id']}: expected inconclusive .*recording order")
        mark(later, "inconclusive")
        self.assert_comparison_uses_only_correction(report, correction_support)

    def test_candidate_without_common_payload_cannot_support_comparison_review(self):
        report, _ = self.correction_fixture()
        correction_support = report["decision"]["supporting_attempt_ids"].copy()
        candidate = native_cohort()
        self.add_comparison(report, candidate)
        self.validate(report, "failing")

        del candidate["build"]["common_payload"]
        self.reject(report, "shell disposition must be comparison-eligible")
        report["decision"].update(disposition="comparison-eligible", supporting_attempt_ids=correction_support)
        self.validate(report, "failing")
        report["decision"]["supporting_attempt_ids"].append(candidate["attempts"][0]["id"])
        self.reject(report, "disposition must reference the attempts that establish it")

    def test_correction_without_reviewed_diff_cannot_establish_persistence(self):
        report, _ = self.correction_fixture()
        self.validate(report, "failing")

        del report["correction"]["reviewed_diff"]
        self.reject(report, "shell disposition must be mandatory-failure")
        report["decision"].update(disposition="mandatory-failure",
                                  supporting_attempt_ids=report["correction"]["baseline_attempt_ids"].copy())
        self.validate(report, "failing")
        report["decision"]["supporting_attempt_ids"].append(report["cohorts"]["corrected"]["attempts"][0]["id"])
        self.reject(report, "disposition must reference the attempts that establish it")

    def test_full_tauri_matrix_cannot_use_settings_from_another_signed_build(self):
        report = self.complete(self.baseline)
        self.validate(report, "pass")

        self.baseline["build"]["generated_settings"].update(source_revision="9" * 40, bundle_sha256="8" * 64)
        self.reject(report, "report status must be inconclusive")
        report.update(status="inconclusive", reasons=["synthetic settings provenance hold"])
        report["decision"].update(disposition="inconclusive", supporting_attempt_ids=[])
        self.validate(report, "inconclusive")
        report["decision"]["supporting_attempt_ids"].append(self.baseline["attempts"][0]["id"])
        self.reject(report, "disposition must reference the attempts that establish it")

    def restart_correction(self, outcome):
        case_id = "app-switch"
        original, corrected = self.correction_fixture(case_id, "prompt_visible")
        for cohort in (self.baseline, corrected):
            for row in cohort["attempts"]:
                row["observations"]["prompt_visible"] = True
                row["action_order"] = [1, 2]
                restart_without_fresh_attempt(cohort, row, outcome)
        return original, corrected

    def assert_cross_build_recovery_reuse_holds_persistence(self, outcome, claim):
        original, corrected = self.restart_correction(outcome)
        first, repeat = self.baseline["attempts"]
        persistent, = corrected["attempts"]
        self.assertNotEqual(first["ref"], persistent["ref"])
        for key in ("attemptId", "generation"):
            self.assertEqual(first[key], persistent[key])
            self.assertNotEqual(repeat[key], persistent[key])
        self.validate(original, "failing")

        for mode in ("adjacent", "disjoint", "overlapping", "unsegmented"):
            with self.subTest(window=mode):
                report = copy.deepcopy(original)
                before, after = (report["cohorts"][role] for role in ("baseline", "corrected"))
                first, row = before["attempts"][0], after["attempts"][0]
                earlier, later = (retained_record(cohort, owner)["recovery_capture"][claim]
                                  for cohort, owner in ((before, first), (after, row)))
                ref = share_recording(earlier, later, mode)
                restart = row["recovery"]["restart"]
                submitted = restart if claim == "restart" else restart["begin_failure"]
                submitted["ref"] = ref
                if mode in ("adjacent", "disjoint"):
                    self.validate(report, "failing")
                else:
                    self.reject(report, f"{row['id']}: expected inconclusive .*shared")
                    self.assert_correction_is_incomplete(report, row)

    def test_cross_build_same_generation_restart_capture_cannot_be_reused(self):
        self.assert_cross_build_recovery_reuse_holds_persistence("same-generation", "restart")

    def test_cross_build_begin_failure_capture_cannot_be_reused(self):
        self.assert_cross_build_recovery_reuse_holds_persistence("no-new-generation", "begin_failure")

    def test_missing_tauri_artifact_proof_preserves_core_failures_and_withholds_correction(self):
        original, _ = self.correction_fixture(failed_observation=None)
        replay = add_attempt(self.baseline, self.cases["ukrainian-return"], "replay")
        replay["replayed"] = True
        mark(replay, "failing")
        old = add_attempt(self.baseline, self.cases["lock-foreground"], "old change")
        set_old_recovery_snapshots(old, "78", "79", capture_error=True)
        mark(old, "failing")
        self.validate(original, "failing")

        for role, field, key, value in (
            ("baseline", "generated_settings", "source_revision", "9" * 40),
            ("corrected", "generated_settings", "bundle_sha256", "8" * 64),
            ("baseline", "generated_settings", "bundle_sha256", None),
            ("corrected", "common_payload", "installed_bundle_sha256", "8" * 64),
            ("baseline", "common_payload", "inventory", None),
            ("corrected", "common_payload", None, None),
        ):
            with self.subTest(role=role, field=field, key=key):
                report = copy.deepcopy(original)
                build = report["cohorts"][role]["build"]
                if value is None:
                    del (build if key is None else build[field])[key or field]
                else:
                    build[field][key] = value
                self.reject(report, "shell disposition must be mandatory-failure")
                baseline = report["cohorts"]["baseline"]
                failures = baseline["attempts"]
                report["decision"].update(disposition="mandatory-failure",
                                          supporting_attempt_ids=[row["id"] for row in failures])
                for row, reason in zip(failures, ("unexpected startup input", "unexpected startup input",
                                                  "replayed input", "retained native bytes or events changed")):
                    mark(row, "inconclusive")
                    self.reject(report, f"{row['id']}: expected failing .*{reason}")
                    mark(row, "failing")
                self.validate(report, "failing")
                unsupported = copy.deepcopy(report)
                self.add_comparison(unsupported, native_cohort())
                self.reject(unsupported, "persistent corrected-build mandatory failure")

        baseline = copy.deepcopy(self.baseline)
        del baseline["build"]["entry_validation"]
        held = report_for(baseline, "inconclusive", "inconclusive", [])
        self.reject(held, "expected inconclusive .*generated entry validation")
        for row in baseline["attempts"]:
            mark(row, "inconclusive")
        self.validate(held, "inconclusive")

    def test_only_payload_comparable_candidate_can_hold_tauri_support(self):
        original, corrected = self.correction_fixture()
        support = original["decision"]["supporting_attempt_ids"].copy()
        self.add_comparison(original, native_cohort())
        self.validate(original, "failing")

        row, = corrected["attempts"]
        candidate = original["cohorts"]["comparison"]
        rehearsal = candidate["recipes"]["composition-cancel"]["rehearsals"][0]
        share_recording(retained_record(corrected, row), rehearsal, "unsegmented")
        self.reject(original, f"{row['id']}: expected inconclusive .*shared rehearsal and measured observation")
        matched_held = copy.deepcopy(original)
        mark(matched_held["cohorts"]["corrected"]["attempts"][0], "inconclusive")
        self.reject(matched_held, "persistent corrected-build mandatory failure")

        payload_inventory(candidate["build"]["common_payload"], [{"path": "assets/terminal.js", "sha256": "d" * 64}])
        for measured in candidate["attempts"]:
            if measured["case_id"] == "composition-cancel":
                mark(measured, "inconclusive")
        original["decision"].update(disposition="comparison-eligible", supporting_attempt_ids=support)
        try:
            self.validate(original, "failing")
        except evidence.EvidenceError as error:
            self.fail(f"An incomparable candidate must not hold independent corrected support: {error}")
        original["decision"]["supporting_attempt_ids"].append(candidate["attempts"][0]["id"])
        self.reject(original, "disposition must reference the attempts that establish it")

    def test_malformed_common_payload_attestations_withhold_credit_for_each_role(self):
        original, _ = self.correction_fixture()
        correction_support = original["decision"]["supporting_attempt_ids"].copy()
        self.add_comparison(original, native_cohort())
        self.validate(original, "failing")
        for role in evidence.COHORTS:
            for field, value in (
                ("inventory", {}),
                ("inventory", []),
                ("inventory", [{"path": "a", "sha256": "non-digest"}]),
                ("inventory", [{"path": "a//b", "sha256": "a" * 64}]),
                ("inventory", [{"path": "a", "sha256": "a" * 64}] * 2),
                ("inventory", [{"path": path, "sha256": "a" * 64} for path in ("b", "a")]),
                ("inventory_sha256", "7" * 64),
                ("review_ref", ""),
                ("review_sha256", "invalid"),
                ("source_revision", "9" * 40),
                ("build_log_ref", "unrelated log"),
                ("build_log_sha256", "9" * 64),
                ("inspected_bundle_sha256", "9" * 64),
                ("installed_bundle_sha256", "9" * 64),
            ):
                with self.subTest(role=role, field=field, value=value):
                    report = copy.deepcopy(original)
                    payload = report["cohorts"][role]["build"]["common_payload"]
                    if field == "inventory":
                        payload_inventory(payload, value)
                    else:
                        payload[field] = value
                    if role == "comparison":
                        self.assert_comparison_uses_only_correction(report, correction_support)
                    else:
                        self.reject(report, "persistent corrected-build mandatory failure")
                        del report["cohorts"]["comparison"]
                        self.reject(report, "shell disposition must be mandatory-failure")
                        report["decision"].update(disposition="mandatory-failure",
                                                  supporting_attempt_ids=correction_support[:2])
                        self.validate(report, "failing")

    def test_corrected_matrix_requires_the_reviewed_change_and_both_artifact_proofs(self):
        report, corrected = self.correction_fixture()
        support = report["correction"]["baseline_attempt_ids"].copy()
        remove_attempts(corrected, *corrected["attempts"])
        passed = self.complete(corrected)
        report.update(status="pass", reasons=[], decision=passed["decision"])
        self.validate(report, "pass")
        for missing in ("baseline", "corrected", "diff"):
            with self.subTest(missing=missing):
                held = copy.deepcopy(report)
                if missing == "diff":
                    del held["correction"]["reviewed_diff"]
                else:
                    del held["cohorts"][missing]["build"]["generated_settings"]["source_revision"]
                self.reject(held, "report status must be failing")
                held.update(status="failing", reasons=["synthetic artifact or change review hold"])
                held["decision"].update(disposition="mandatory-failure", supporting_attempt_ids=support)
                self.validate(held, "failing")

    def test_reviewed_diff_requires_bound_builds_and_exact_literal_paths_in_its_layer(self):
        original, corrected = self.correction_fixture()
        correction = original["correction"]
        correction["scope"] = ["src/new terminal.ts", "src/old terminal.ts"]
        diff = correction["reviewed_diff"] = reviewed_diff(self.baseline, corrected, correction)
        diff["changed_paths"].reverse()
        self.validate(original, "failing")
        for field, value in (
            ("diff_ref", []), ("diff_sha256", "invalid"), ("review_ref", ""), ("review_sha256", False),
            ("baseline", []), ("corrected", diff["baseline"]), ("layer", "different layer"),
            ("changed_paths", correction["scope"] + ["other/source.ts"]),
            ("changed_paths", correction["scope"][:-1]),
            ("changed_paths", [correction["scope"][0]] * 2),
        ):
            with self.subTest(field=field, value=value):
                report = copy.deepcopy(original)
                report["correction"]["reviewed_diff"][field] = value
                self.assert_baseline_only_after_review_hold(report)

        for path in ("./src/path", "src/../path", "src//path", "/src/path", "src/path/",
                     "C:/src/path", "src\\path", "src/*.ts", "src/path?.ts", "src/[ab].ts",
                     "src/{a,b}.ts", "src/cafe\u0301.ts"):
            with self.subTest(path=path):
                report = copy.deepcopy(original)
                correction = report["correction"]
                correction["scope"] = correction["reviewed_diff"]["changed_paths"] = [path]
                self.assert_baseline_only_after_review_hold(report)
        for role in ("baseline", "corrected"):
            for field in ("source_revision", "bundle_sha256", "common_payload_sha256"):
                with self.subTest(role=role, field=field):
                    report = copy.deepcopy(original)
                    del report["correction"]["reviewed_diff"][role][field]
                    self.assert_baseline_only_after_review_hold(report)

    def assert_baseline_only_after_review_hold(self, report):
        self.reject(report, "shell disposition must be mandatory-failure")
        report["decision"].update(disposition="mandatory-failure",
                                  supporting_attempt_ids=report["correction"]["baseline_attempt_ids"].copy())
        self.validate(report, "failing")

    def test_explained_reviewed_payload_delta_can_support_a_matching_candidate(self):
        report, corrected = self.correction_fixture()
        original_inventory = self.baseline["build"]["common_payload"]["inventory"]
        inventory = copy.deepcopy(original_inventory)
        inventory[0]["sha256"] = "d" * 64
        payload_inventory(corrected["build"]["common_payload"], inventory)
        report["correction"]["reviewed_diff"] = reviewed_diff(self.baseline, corrected, report["correction"])
        self.assert_baseline_only_after_review_hold(copy.deepcopy(report))
        report["correction"]["reviewed_diff"]["payload_delta_explanation"] = (
            "Synthetic reviewed viewport change modifies the packaged terminal code."
        )
        self.validate(report, "failing")
        support = report["decision"]["supporting_attempt_ids"].copy()
        candidate = native_cohort()
        self.add_comparison(report, candidate)
        self.assert_comparison_uses_only_correction(copy.deepcopy(report), support)
        payload_inventory(candidate["build"]["common_payload"], inventory)
        self.validate(report, "failing")

    def test_recovery_capture_requires_all_measurement_and_signed_launch_bindings(self):
        original, _ = self.restart_correction("no-new-generation")
        self.validate(original, "failing")
        for field, value in (
            (None, None), (None, []), ("case_id", "lock-foreground"), ("attempt_id", "another row"), ("position", True),
            ("attemptId", True), ("generation", 0), ("launch_id", "another launch"), ("launch_ref", "foreign launch"),
            ("source_revision", "1" * 40), ("bundle_sha256", "2" * 64), ("restart", []), ("begin_failure", None),
            ("restart", {"ref": "another restart"}), ("begin_failure", {"ref": "another begin failure"}),
            ("begin_failure", {"capture_segment": {"start_ms": 20, "end_ms": 20}}),
        ):
            with self.subTest(field=field, value=value):
                report = copy.deepcopy(original)
                corrected = report["cohorts"]["corrected"]
                row, = corrected["attempts"]
                record = retained_record(corrected, row)
                target = record if field is None else record["recovery_capture"]
                key = field or "recovery_capture"
                if value is None:
                    del target[key]
                elif field == "begin_failure" and "capture_segment" in value:
                    target[key].update(value)
                else:
                    target[key] = value
                self.reject(report, f"{row['id']}: expected inconclusive .*retained")
                self.assert_correction_is_incomplete(report, row)

    def test_candidate_nested_recovery_checks_every_recording_role_in_the_shared_registry(self):
        original, _ = self.restart_correction("no-new-generation")
        support = original["decision"]["supporting_attempt_ids"].copy()
        self.add_comparison(original, native_cohort())
        self.validate(original, "failing")
        for role in evidence.COHORTS:
            for kind in ("launch", "measurement", "rehearsal", "restart", "begin_failure"):
                if role == "comparison" and kind in ("launch", "begin_failure"):
                    continue
                for mode in RECORDING_WINDOWS:
                    with self.subTest(role=role, kind=kind, window=mode):
                        report = copy.deepcopy(original)
                        cohorts = report["cohorts"]
                        candidate, donor = cohorts["comparison"], cohorts[role]
                        row = candidate["attempts"][-1]
                        earlier = next(attempt for attempt in donor["attempts"] if attempt["case_id"] == "app-switch")
                        retained = retained_record(donor, earlier)
                        capture = {
                            "launch": donor["launches"][0],
                            "measurement": retained,
                            "rehearsal": donor["recipes"]["composition-commit"]["rehearsals"][0],
                        }.get(kind, retained["recovery_capture"].get(kind))
                        nested = retained_record(candidate, row)["recovery_capture"]["restart"]
                        row["recovery"]["restart"]["ref"] = share_recording(capture, nested, mode)
                        if mode in ("adjacent", "disjoint"):
                            self.validate(report, "failing")
                        else:
                            self.reject(report, f"{row['id']}: expected inconclusive .*capture segments?")
                            mark(row, "inconclusive")
                            self.assert_comparison_uses_only_correction(report, support)

    def test_recovery_can_share_its_own_recording_with_contained_windows(self):
        row = self.sample("app-switch")
        record = retained_record(self.baseline, row)
        launch, = self.baseline["launches"]
        claim = record["recovery_capture"]["restart"]
        claim["ref"] = row["recovery"]["restart"]["ref"] = row["ref"] = record["ref"] = launch["ref"]
        report = report_for(self.baseline, "inconclusive", "inconclusive", [])
        self.validate(report, "inconclusive")
        launch["capture_segment"] = {"start_ms": 0, "end_ms": 200}
        record["capture_segment"] = {"start_ms": 20, "end_ms": 180}
        claim["capture_segment"] = {"start_ms": 20, "end_ms": 180}
        self.validate(report, "inconclusive")
        claim["capture_segment"]["start_ms"] = 19
        self.reject(report, "outside the enclosing measurement")
        claim["capture_segment"]["end_ms"] = 201
        self.reject(report, "outside the enclosing launch")
        mark(row, "inconclusive")
        self.validate(report, "inconclusive")

    def test_rejected_begin_failure_reserves_neither_nested_recording(self):
        first = self.sample("app-switch")
        first_id = restart_without_fresh_attempt(self.baseline, first, "no-new-generation")
        rejected = self.sample("lock-foreground")
        rejected_id = restart_without_fresh_attempt(self.baseline, rejected, "no-new-generation")
        try_again = add_attempt(self.baseline, self.cases["lock-foreground"], "later")
        self.validate(report_for(self.baseline, "failing", "mandatory-failure", [first_id, rejected_id]), "failing")
        earlier_record, rejected_record, later_record = (
            retained_record(self.baseline, row)["recovery_capture"] for row in (first, rejected, try_again)
        )
        restart = rejected["recovery"]["restart"]
        restart["begin_failure"]["ref"] = share_recording(
            earlier_record["begin_failure"], rejected_record["begin_failure"], "unsegmented",
        )
        try_again["recovery"]["restart"]["ref"] = share_recording(
            rejected_record["restart"], later_record["restart"], "unsegmented",
        )
        report = report_for(self.baseline, "failing", "mandatory-failure", [first_id])
        self.reject(report, f"{rejected['id']}: expected inconclusive .*shared begin failure")
        mark(rejected, "inconclusive")
        self.validate(report, "failing")
        mark(first, "inconclusive")
        self.reject(report, f"{first_id}: expected failing .*produced no new generation")

    def recovery_collision_matrix(self):
        first = self.sample("english-return")
        recovery = self.sample("app-switch")
        set_old_recovery_counters(recovery, 2, 2)
        launch = self.baseline["launches"][0]
        launch["capture_segment"] = {"start_ms": 0, "end_ms": 500}
        record_window(self.baseline, recovery, launch["ref"], 450, 600)
        self.complete(self.baseline)
        duplicate = next(row for row in reversed(self.baseline["attempts"])
                         if row["case_id"] == "english-return")
        remove_attempts(self.baseline, duplicate)
        later = [row for row in self.baseline["attempts"][2:] if row["case_id"] == "app-switch"]
        for row, start in zip(later, (300, 400)):
            record_window(self.baseline, row, launch["ref"], start, start + 100)
        return first, recovery, later

    def test_outside_recovery_cannot_publish_its_old_native_identity(self):
        first, outside, later = self.recovery_collision_matrix()
        support = [row["id"] for row in self.baseline["attempts"] if row is not outside]
        report = report_for(self.baseline, support=support)
        self.reject(report, f"{outside['id']}: expected inconclusive .*outside the enclosing launch")
        mark(outside, "inconclusive")
        self.validate(report, "pass")
        self.assertEqual((first["attemptId"], first["generation"]), (2, 2))
        self.assertEqual((outside["attemptId"], outside["generation"]), (4, 4))
        self.assertEqual(outside["measurement_position"], retained_record(self.baseline, outside)["position"])
        report["decision"]["supporting_attempt_ids"].remove(later[-1]["id"])
        report["decision"]["supporting_attempt_ids"].append(outside["id"])
        self.reject(report, "disposition must reference the attempts that establish it")

    def test_contained_recovery_publishes_genuine_native_reuse(self):
        first, recovery, _ = self.recovery_collision_matrix()
        record_window(self.baseline, recovery, recovery["ref"], 100, 200)
        report = report_for(self.baseline, "inconclusive", "inconclusive", [])
        for row in (first, recovery):
            self.reject(report, f"{row['id']}: expected inconclusive .*is reused")
            mark(row, "inconclusive")
            self.assertEqual(row["measurement_position"], retained_record(self.baseline, row)["position"])
        self.validate(report, "inconclusive")
        report["decision"]["supporting_attempt_ids"].append(recovery["id"])
        self.reject(report, "disposition must reference the attempts that establish it")

    def test_outside_restart_proof_yields_to_later_recording_owner(self):
        for outcome, claim, role in (
            ("same-generation", "restart", "restart"),
            ("no-new-generation", "begin_failure", "begin failure"),
        ):
            with self.subTest(outcome=outcome):
                self.setUp()
                outside = self.sample("app-switch")
                outside["action_order"] = [1, 2]
                restart_without_fresh_attempt(self.baseline, outside, outcome)
                launch = self.baseline["launches"][0]
                launch["capture_segment"] = {"start_ms": 0, "end_ms": 500}
                record_window(self.baseline, outside, launch["ref"], 450, 600)
                owner = add_attempt(self.baseline, self.cases["app-switch"], "owner")
                independent = self.sample("english-return")
                nested = retained_record(self.baseline, outside)["recovery_capture"][claim]
                owner["ref"] = share_recording(nested, retained_record(self.baseline, owner), "unsegmented")
                submitted = outside["recovery"]["restart"]
                if claim == "begin_failure":
                    submitted = submitted[claim]
                submitted["ref"] = nested["ref"]

                held = report_for(self.baseline, "inconclusive", "inconclusive", [])
                self.reject(held, f"{outside['id']}: expected inconclusive .*shared .*{role}.*recording")
                mark(outside, "inconclusive")
                self.validate(held, "inconclusive")
                self.reject(report_for(self.baseline, "failing", "mandatory-failure", [outside["id"]]),
                            "report status must be inconclusive")
                held["decision"]["supporting_attempt_ids"].append(outside["id"])
                self.reject(held, "disposition must reference the attempts that establish it")

                self.complete(self.baseline)
                for case_id in (owner["case_id"], independent["case_id"]):
                    duplicate = next(row for row in reversed(self.baseline["attempts"])
                                     if row["case_id"] == case_id)
                    remove_attempts(self.baseline, duplicate)
                support = [row["id"] for row in self.baseline["attempts"] if row is not outside]
                report = report_for(self.baseline, support=support)
                self.validate(report, "pass")
                report["decision"]["supporting_attempt_ids"].remove(owner["id"])
                report["decision"]["supporting_attempt_ids"].append(outside["id"])
                self.reject(report, "disposition must reference the attempts that establish it")

    def test_outside_recovery_preserves_independent_failure_grades(self):
        _, _, later = self.recovery_collision_matrix()
        for kind, reason in INDEPENDENT_RECOVERY_FAILURES:
            with self.subTest(failure=kind):
                baseline = copy.deepcopy(self.baseline)
                row = baseline["attempts"][1]
                self.assertEqual(row["measurement_position"], retained_record(baseline, row)["position"])
                set_independent_recovery_failure(row, kind)
                failure_id = mark(row, "failing")
                support = [attempt["id"] for attempt in baseline["attempts"] if attempt is not row]
                self.validate(report_for(baseline, support=support), "pass")

                remove_attempts(baseline, later[-1])
                report = report_for(baseline, "failing", "mandatory-failure", [failure_id])
                mark(row, "inconclusive")
                self.reject(report, f"{row['id']}: expected failing .*{reason}")
                mark(row, "failing")
                self.validate(report, "failing")
                report["decision"]["supporting_attempt_ids"] = [later[0]["id"]]
                self.reject(report, "disposition must reference the attempts that establish it")

    def test_outside_independent_recovery_failures_cannot_support_comparison(self):
        for kind, reason in INDEPENDENT_RECOVERY_FAILURES:
            for slot in (1, 2):
                with self.subTest(failure=kind, slot=slot):
                    self.setUp()
                    report, corrected = self.correction_fixture("app-switch", "prompt_visible")
                    rows = self.old_witness_rows(report)
                    for row in rows:
                        row["observations"]["prompt_visible"] = True
                        set_independent_recovery_failure(row, kind)
                    cohort = self.baseline if slot == 1 else corrected
                    launch = cohort["launches"][0]
                    launch["capture_segment"] = {"start_ms": 0, "end_ms": 500}
                    record_window(cohort, rows[slot], launch["ref"], 300, 400)
                    self.assert_old_witness_comparison(report)
                    record_window(cohort, rows[slot], launch["ref"], 450, 600)
                    self.assert_old_witness_withheld(report, slot, reason)

    def test_rejected_fresh_pair_preserves_other_rows_and_independent_failure_witnesses(self):
        first = self.sample("english-return")
        fresh = self.sample("app-switch")
        add_attempt(self.baseline, self.cases["app-switch"], "later")
        held = report_for(self.baseline, "inconclusive", "inconclusive", [])
        self.validate(held, "inconclusive")
        recovery = fresh["recovery"]
        for snapshot in (recovery["before"], recovery["retained"], recovery["restart"]["previous"]):
            snapshot.update(attemptId=first["attemptId"], generation=first["generation"])
        self.reject(held, f"{first['id']}: expected inconclusive .*is reused")
        claim = retained_record(self.baseline, fresh)["recovery_capture"]["restart"]
        recovery["restart"]["ref"] = claim["ref"] = first["ref"]
        self.reject(held, f"{fresh['id']}: expected inconclusive .*shared")
        mark(fresh, "inconclusive")
        self.validate(held, "inconclusive")

        for kind, reason in (
            ("startup", "unexpected startup input"), ("replay", "replayed input"),
            ("old snapshot", "retained native bytes or events changed"),
        ):
            with self.subTest(failure=kind):
                report = copy.deepcopy(held)
                baseline = report["cohorts"]["baseline"]
                row = baseline["attempts"][1]
                if kind == "startup":
                    row["start_empty"] = False
                elif kind == "replay":
                    row["replayed"] = True
                else:
                    set_old_recovery_snapshots(row, "78", "79", capture_error=True)
                    row["recovery"]["restart"]["action_completed"] = True
                self.reject(report, f"{row['id']}: expected failing .*{reason}")
                self.validate(report_for(baseline, "failing", "mandatory-failure", [mark(row, "failing")]), "failing")

    def test_correction_rejects_the_same_measurement_under_relabeling(self):
        original, corrected = self.correction_fixture()
        first = self.baseline["attempts"][0]
        independent = corrected["attempts"][0]
        for key in ("attemptId", "generation"):
            self.assertEqual(first[key], independent[key])
        self.validate(original, "failing")

        for relabel in ("none", "report ID", "cohort fingerprint", "launch label", "distinct launch"):
            with self.subTest(relabel=relabel):
                report = copy.deepcopy(original)
                before, after = (report["cohorts"][role] for role in ("baseline", "corrected"))
                first = before["attempts"][0]
                row = after["attempts"][0]
                launch = after["launches"][0]
                record = retained_record(after, row)
                record["ref"] = row["ref"] = first["ref"]
                if relabel != "distinct launch":
                    launch["ref"] = row["launch_ref"] = first["launch_ref"]
                if relabel == "report ID":
                    record["attempt_id"] = row["id"] = "relabeled corrected observation"
                    report["decision"]["supporting_attempt_ids"][-1] = row["id"]
                if relabel == "cohort fingerprint":
                    after["tuple"]["app"]["build"] = "3"
                    after["build"]["installation"]["app"]["build"] = "3"
                    after["fingerprint"] = row["cohort_fingerprint"] = evidence.fingerprint(after["tuple"])
                    for recipe in after["recipes"].values():
                        for rehearsal in recipe["rehearsals"]:
                            rehearsal["cohort_fingerprint"] = after["fingerprint"]
                if relabel == "launch label":
                    launch["id"] = row["launch_id"] = "relabeled corrected launch"
                diagnostic = "shared measured observation" if relabel == "distinct launch" else "shared launch recording"
                self.reject(report, f"{row['id']}: expected inconclusive .*{diagnostic}")
                self.assert_correction_is_incomplete(report, row)

    def assert_correction_is_incomplete(self, report, held):
        baseline_ids = report["correction"]["baseline_attempt_ids"]
        mark(held, "inconclusive")
        self.reject(report, "report status must be inconclusive")
        forged = copy.deepcopy(report)
        self.add_comparison(forged, native_cohort())
        self.reject(forged, "persistent corrected-build mandatory failure")
        report["status"] = "inconclusive"
        report["decision"].update(disposition="inconclusive", supporting_attempt_ids=baseline_ids.copy())
        self.validate(report, "inconclusive")
        report["decision"]["supporting_attempt_ids"].append(held["id"])
        self.reject(report, "disposition must reference the attempts that establish it")

    def assert_only_first_baseline_failure(self, report, first, held):
        mark(held, "inconclusive")
        self.reject(report, "same unresolved measured failure twice on the baseline")
        baseline = report["cohorts"]["baseline"]
        honest = report_for(baseline, "failing", "mandatory-failure", [first["id"]])
        self.validate(honest, "failing")
        honest["decision"]["supporting_attempt_ids"].append(held["id"])
        self.reject(honest, "disposition must reference the attempts that establish it")

    def test_shared_measured_recording_requires_independent_windows_in_every_signed_build(self):
        original, _ = self.correction_fixture()
        self.validate(original, "failing")
        for role in ("baseline", "corrected"):
            for defect, start, end in (
                ("adjacent", 100, 200), ("disjoint", 120, 200), ("identical", 0, 100),
                ("overlapping", 99, 200), ("missing earlier", 100, 200), ("missing later", None, None),
                ("both missing", None, None),
                ("negative", -1, 100), ("boolean", False, 100), ("fractional", 100, 200.5),
                ("empty", 100, 100), ("reversed", 200, 100),
            ):
                with self.subTest(role=role, segment=defect):
                    report = copy.deepcopy(original)
                    before = report["cohorts"]["baseline"]
                    after = report["cohorts"][role]
                    first, row = before["attempts"][0], after["attempts"][-1]
                    earlier, later = retained_record(before, first), retained_record(after, row)
                    if role == "baseline":
                        later["attempt_id"] = row["id"] = "relabeled baseline observation"
                        later["position"] = row["measurement_position"] = 7
                        set_measurement_counters(after, row, attemptId=10, generation=11)
                        report["correction"]["baseline_attempt_ids"][1] = row["id"]
                        report["decision"]["supporting_attempt_ids"][1] = row["id"]
                    if role == "corrected":
                        before["launches"][0]["capture_segment"] = {"start_ms": 0, "end_ms": 300}
                        after["launches"][0].update(ref=first["launch_ref"],
                                                   capture_segment={"start_ms": 300, "end_ms": 600})
                        row["launch_ref"] = first["launch_ref"]
                    later["ref"] = row["ref"] = first["ref"]
                    if defect not in ("missing earlier", "both missing"):
                        earlier["capture_segment"] = {"start_ms": 0, "end_ms": 100}
                    if defect not in ("missing later", "both missing"):
                        later["capture_segment"] = {"start_ms": start, "end_ms": end}
                    if defect in ("adjacent", "disjoint"):
                        self.validate(report, "failing")
                    else:
                        diagnostic = ("shared measured observation" if defect in
                                      ("identical", "overlapping", "missing earlier", "missing later", "both missing")
                                      else "retained measurement capture segment")
                        self.reject(report, f"{row['id']}: expected inconclusive .*{diagnostic}")
                        if role == "baseline":
                            self.assert_only_first_baseline_failure(report, first, row)
                        else:
                            self.assert_correction_is_incomplete(report, row)

    def test_shared_launch_recording_requires_independent_windows_across_builds(self):
        original, _ = self.correction_fixture()
        for equal_counter in ("attemptId", "generation"):
            for defect in ("missing", "identical", "overlapping", "malformed", "adjacent"):
                with self.subTest(equal_counter=equal_counter, launch_segment=defect):
                    report = copy.deepcopy(original)
                    before, after = (report["cohorts"][role] for role in ("baseline", "corrected"))
                    first, row = before["attempts"][0], after["attempts"][0]
                    changed_counter = "generation" if equal_counter == "attemptId" else "attemptId"
                    set_measurement_counters(after, row, **{changed_counter: 6})
                    self.assertEqual(first[equal_counter], row[equal_counter])
                    self.assertNotEqual(first["ref"], row["ref"])
                    self.validate(report, "failing")

                    before["launches"][0]["capture_segment"] = {"start_ms": 0, "end_ms": 100}
                    launch = after["launches"][0]
                    launch["ref"] = row["launch_ref"] = first["launch_ref"]
                    if defect != "missing":
                        start = {"identical": 0, "overlapping": 99, "malformed": True, "adjacent": 100}[defect]
                        launch["capture_segment"] = {"start_ms": start, "end_ms": 100 if defect == "identical" else 200}
                    if defect == "adjacent":
                        self.validate(report, "failing")
                    else:
                        diagnostic = "retained launch capture segment" if defect == "malformed" else "shared launch recording"
                        self.reject(report, f"{row['id']}: expected inconclusive .*{diagnostic}")
                        self.assert_correction_is_incomplete(report, row)

    def test_cross_build_recording_windows_apply_across_launch_and_measurement_refs(self):
        original, _ = self.correction_fixture()
        for donor_role, recipient_role in (
            ("baseline", "corrected"), ("baseline", "comparison"), ("corrected", "comparison"),
        ):
            for earlier_is_launch in (True, False):
                for segment in ("missing", "overlapping", "adjacent"):
                    with self.subTest(donor=donor_role, recipient=recipient_role,
                                      earlier_is_launch=earlier_is_launch, segment=segment):
                        report = copy.deepcopy(original)
                        correction_support = report["decision"]["supporting_attempt_ids"].copy()
                        recipient = report["cohorts"]["corrected"]
                        if recipient_role == "comparison":
                            recipient = native_cohort()
                            self.add_comparison(report, recipient)
                        row = recipient["attempts"][-1]
                        launch = recipient["launches"][-1]
                        if recipient_role == "comparison" and not earlier_is_launch:
                            remove_attempts(recipient, row)
                            launch = start_launch(recipient)
                            retain_measurement(recipient, row)
                            recipient["attempts"].append(row)
                        donor = report["cohorts"][donor_role]
                        if earlier_is_launch:
                            earlier = donor["launches"][0]
                            later, field = retained_record(recipient, row), "ref"
                        else:
                            earlier = retained_record(donor, donor["attempts"][0])
                            later, field = launch, "launch_ref"
                        later["ref"] = row[field] = earlier["ref"]
                        if field == "launch_ref" and row["case_id"] in evidence.RECOVERY:
                            retained_record(recipient, row)["recovery_capture"]["launch_ref"] = row["launch_ref"]
                        if segment != "missing":
                            earlier["capture_segment"] = {"start_ms": 0, "end_ms": 100}
                            later["capture_segment"] = {
                                "start_ms": 100 if segment == "adjacent" else 99, "end_ms": 200,
                            }
                        if segment == "adjacent":
                            self.validate(report, "failing")
                        else:
                            self.reject(report, f"{row['id']}: expected inconclusive .*shared launch and measurement")
                            if recipient_role == "corrected":
                                self.assert_correction_is_incomplete(report, row)
                            else:
                                mark(row, "inconclusive")
                                self.assert_comparison_uses_only_correction(report, correction_support)

    def test_same_signed_launch_context_can_overlap_its_distinct_measurement_windows(self):
        report, _ = self.correction_fixture()
        launch = self.baseline["launches"][0]
        launch["capture_segment"] = {"start_ms": 0, "end_ms": 200}
        for index, row in enumerate(self.baseline["attempts"]):
            row["ref"] = launch["ref"]
            retained_record(self.baseline, row).update(
                ref=launch["ref"], capture_segment={"start_ms": index * 100, "end_ms": (index + 1) * 100},
            )
        self.validate(report, "failing")

    def test_rehearsal_observations_cannot_establish_baseline_or_corrected_failure_support(self):
        for case_id in ("composition-commit", "english-return"):
            self.setUp()
            original, _ = self.correction_fixture(case_id, None)
            for measured_role in ("baseline", "corrected"):
                for rehearsal_role in ("baseline", "corrected"):
                    for mode in RECORDING_WINDOWS:
                        with self.subTest(case_id=case_id, measured=measured_role, rehearsal=rehearsal_role, mode=mode):
                            report = copy.deepcopy(original)
                            cohorts = report["cohorts"]
                            if measured_role != rehearsal_role:
                                report["cohorts"] = dict(reversed(cohorts.items()))
                            cohort = cohorts[measured_role]
                            row = cohort["attempts"][-1]
                            rehearsal = cohorts[rehearsal_role]["recipes"]["composition-commit"]["rehearsals"][0]
                            row["ref"] = share_recording(rehearsal, retained_record(cohort, row), mode)
                            if mode in ("adjacent", "disjoint"):
                                self.validate(report, "failing")
                            else:
                                diagnostic = ("retained measurement capture segment" if mode == "malformed"
                                              else "shared rehearsal and measured observation")
                                self.reject(report, f"{row['id']}: expected inconclusive .*{diagnostic}")
                                if measured_role == "corrected":
                                    self.assert_correction_is_incomplete(report, row)
                                elif rehearsal_role == "baseline" or mode == "malformed":
                                    self.assert_only_first_baseline_failure(report, cohort["attempts"][0], row)
                                else:
                                    mark(row, "inconclusive")
                                    self.reject(report, "same unresolved measured failure twice on the baseline")
                                    fresh = []
                                    for index in range(2):
                                        failure = add_attempt(cohort, self.cases[case_id], f"fresh {index}")
                                        failure["start_empty"] = False
                                        fresh.append(mark(failure, "failing"))
                                    corrected_id = report["decision"]["supporting_attempt_ids"][-1]
                                    report["correction"]["baseline_attempt_ids"] = fresh
                                    report["decision"]["supporting_attempt_ids"] = [*fresh, corrected_id]
                                    self.validate(report, "failing")
                                    report["decision"]["supporting_attempt_ids"][0] = row["id"]
                                    self.reject(report, "disposition must reference the attempts that establish it")

    def test_cross_cohort_rehearsal_and_launch_pairs_hold_before_correction_decisions(self):
        case_id = "composition-commit"
        original, _ = self.correction_fixture(case_id, None)
        for left_kind, right_kind in (("rehearsal", "rehearsal"), ("rehearsal", "launch"), ("launch", "rehearsal")):
            for mode in RECORDING_WINDOWS:
                for reverse in (False, True):
                    with self.subTest(left=left_kind, right=right_kind, mode=mode, reverse=reverse):
                        report = copy.deepcopy(original)
                        baseline, corrected = report["cohorts"].values()
                        cohorts = (corrected, baseline) if reverse else (baseline, corrected)
                        if reverse:
                            report["cohorts"] = {"corrected": corrected, "baseline": baseline}
                        claims = [
                            cohort["recipes"][case_id]["rehearsals"][0] if kind == "rehearsal" else cohort["launches"][0]
                            for kind, cohort in zip((left_kind, right_kind), cohorts)
                        ]
                        share_recording(*claims, mode)
                        for kind, cohort, capture in zip((left_kind, right_kind), cohorts, claims):
                            if kind == "launch":
                                for row in cohort["attempts"]:
                                    row["launch_ref"] = capture["ref"]
                        if mode in ("adjacent", "disjoint"):
                            self.validate(report, "failing")
                            continue
                        self.reject(report, "expected inconclusive" if "launch" in (left_kind, right_kind)
                                    else "same unresolved measured failure twice on the baseline")
                        kind_by_role = dict(zip(("corrected", "baseline") if reverse else ("baseline", "corrected"),
                                                (left_kind, right_kind)))
                        for role, cohort in report["cohorts"].items():
                            if kind_by_role[role] == "launch":
                                for row in cohort["attempts"]:
                                    mark(row, "inconclusive")
                        self.reject(report, "same unresolved measured failure twice on the baseline")
                        if kind_by_role["baseline"] == "rehearsal":
                            baseline_failures = [row["id"] for row in baseline["attempts"]]
                            honest = report_for(baseline, "failing", "mandatory-failure", baseline_failures)
                            self.validate(honest, "failing")

    def test_cross_cohort_rehearsal_and_launch_pairs_can_hold_corrected_support_alone(self):
        case_id = "composition-commit"
        original, _ = self.correction_fixture(case_id, None)
        for baseline_kind, corrected_kind in (("rehearsal", "rehearsal"), ("rehearsal", "launch"),
                                              ("launch", "rehearsal")):
            for mode in ("unsegmented", "overlapping", "adjacent"):
                with self.subTest(baseline=baseline_kind, corrected=corrected_kind, mode=mode):
                    report = copy.deepcopy(original)
                    baseline, corrected = report["cohorts"].values()
                    corrected_row = corrected["attempts"][0]
                    if baseline_kind == "launch":
                        baseline_capture = start_launch(baseline)
                        auxiliary = add_attempt(baseline, self.cases["touch-scroll"], "auxiliary")
                    else:
                        baseline_capture = baseline["recipes"]["composition-cancel"]["rehearsals"][0]
                    if corrected_kind == "launch":
                        corrected_capture = corrected["launches"][0]
                    else:
                        corrected_capture = corrected["recipes"][case_id]["rehearsals"][0]
                    ref = share_recording(baseline_capture, corrected_capture, mode)
                    if corrected_kind == "launch":
                        corrected_row["launch_ref"] = ref
                    if mode == "adjacent":
                        self.validate(report, "failing")
                    elif corrected_kind == "launch":
                        self.reject(report, "expected inconclusive .*shared launch and rehearsal")
                        self.assert_correction_is_incomplete(report, corrected_row)
                    else:
                        if baseline_kind == "launch":
                            self.reject(report, "expected inconclusive .*shared launch and rehearsal")
                            mark(auxiliary, "inconclusive")
                        self.reject(report, "shell disposition must be mandatory-failure")
                        report["decision"]["disposition"] = "mandatory-failure"
                        self.validate(report, "failing")
                        report["decision"]["supporting_attempt_ids"].remove(corrected_row["id"])
                        self.reject(report, "disposition must reference the attempts that establish it")

    def test_physical_matrix_requires_fresh_observations_inside_one_signed_launch(self):
        report = self.complete(self.baseline)
        launch = self.baseline["launches"][0]
        launch["capture_segment"] = {"start_ms": 0, "end_ms": 300}
        recipe = self.baseline["recipes"]["composition-commit"]
        rehearsal = recipe["rehearsals"][0]
        rehearsal.update(ref=launch["ref"], capture_segment={"start_ms": 0, "end_ms": 100})
        rows = [row for row in self.baseline["attempts"] if row["case_id"] == "composition-commit"]
        for index, row in enumerate(rows, 1):
            row["ref"] = launch["ref"]
            retained_record(self.baseline, row).update(
                ref=launch["ref"], capture_segment={"start_ms": index * 100, "end_ms": (index + 1) * 100},
            )
        self.validate(report, "pass")

        held = rows[0]
        retained_record(self.baseline, held)["capture_segment"]["start_ms"] = 99
        self.reject(report, "expected inconclusive .*shared rehearsal and measured observation")
        mark(held, "inconclusive")
        self.reject(report, "report status must be inconclusive")
        self.validate(report_for(self.baseline, "inconclusive", "inconclusive", []), "inconclusive")
        fresh = add_attempt(self.baseline, self.cases["composition-commit"], "fresh")
        report["decision"]["supporting_attempt_ids"].remove(held["id"])
        report["decision"]["supporting_attempt_ids"].append(fresh["id"])
        self.validate(report, "pass")
        report["decision"]["supporting_attempt_ids"][-1] = held["id"]
        self.reject(report, "disposition must reference the attempts that establish it")

    def test_each_cohort_holds_missing_or_wrong_retained_source_and_bundle(self):
        original, corrected = self.correction_fixture()
        first, second = self.baseline["attempts"]
        remove_attempts(self.baseline, second)
        start_launch(self.baseline)
        retain_measurement(self.baseline, second)
        self.baseline["attempts"].append(second)
        set_measurement_counters(self.baseline, second, attemptId=first["attemptId"])
        support = original["decision"]["supporting_attempt_ids"].copy()
        self.add_comparison(original, native_cohort())
        comparison = original["cohorts"]["comparison"]
        last = comparison["attempts"][-1]
        remove_attempts(comparison, last)
        start_launch(comparison)
        retain_measurement(comparison, last)
        comparison["attempts"].append(last)
        self.validate(original, "failing")

        for role in ("baseline", "corrected", "comparison"):
            for key in ("binding", "source_revision", "bundle_sha256"):
                for defect in ("missing", "foreign"):
                    with self.subTest(role=role, binding_key=key, defect=defect):
                        report = copy.deepcopy(original)
                        cohort = report["cohorts"][role]
                        launch, row = cohort["launches"][-1], cohort["attempts"][-1]
                        foreign = self.baseline if role != "baseline" else corrected
                        if key == "binding":
                            if defect == "missing":
                                launch.pop("binding")
                            else:
                                launch["binding"] = foreign["launches"][0]["binding"].copy()
                                if role == "baseline":
                                    launch["ref"] = row["launch_ref"] = foreign["launches"][0]["ref"]
                                    ref = foreign["attempts"][0]["ref"]
                                    retained_record(cohort, row)["ref"] = row["ref"] = ref
                        elif defect == "missing":
                            launch["binding"].pop(key)
                        else:
                            launch["binding"][key] = foreign["tuple"][key]
                        self.reject(report, f"{row['id']}: expected inconclusive .*retained launch signed binding")
                        if role == "baseline":
                            self.assert_only_first_baseline_failure(report, first, row)
                        elif role == "corrected":
                            del report["cohorts"]["comparison"]
                            report["decision"].update(disposition="comparison-eligible", supporting_attempt_ids=support.copy())
                            self.assert_correction_is_incomplete(report, row)
                        else:
                            mark(row, "inconclusive")
                            self.assert_comparison_uses_only_correction(report, support)

    def test_unknown_trailing_conditions_hold_baseline_and_corrected_support(self):
        for case_id, failure, route, changes in (
            ("english-return", "cursor_visible", None,
             (("keyboard_language", None), ("keyboard_language", "uk"), ("orientation", None),
              ("orientation", "landscape"))),
            ("paste-short", "focused_prompt", "sample",
             (("route", None), ("route", "unknown"), ("route", "native"))),
            ("composition-commit", None, None,
             (("recipe_id", None), ("recipe_id", "unqualified gesture"))),
        ):
            self.setUp()
            original, _ = self.correction_fixture(case_id, failure, route=route)
            self.validate(original, "failing")
            for role in ("baseline", "corrected"):
                for positioned in (True, False):
                    for key, value in changes:
                        with self.subTest(case=case_id, role=role, positioned=positioned, condition=key, value=value):
                            report = copy.deepcopy(original)
                            cohort = report["cohorts"][role]
                            hold = add_attempt(cohort, self.cases[case_id], "trailing-hold", route)
                            hold["capture_error"] = True
                            if value is None:
                                hold.pop(key)
                            else:
                                hold[key] = value
                            if not positioned:
                                cohort["launches"][-1]["measurements"].pop()
                            mark(hold, "inconclusive")
                            cohort["attempts"].insert(0, cohort["attempts"].pop())
                            support = report["decision"]["supporting_attempt_ids"].copy()
                            if role == "baseline":
                                self.reject(report, "same unresolved measured failure twice on the baseline")
                                honest = report_for(cohort, "failing", "mandatory-failure", support[:2])
                            else:
                                self.reject(report, "shell disposition must be mandatory-failure")
                                self.add_comparison(report, native_cohort())
                                self.reject(report, "persistent corrected-build mandatory failure")
                                del report["cohorts"]["comparison"]
                                report["decision"].update(disposition="mandatory-failure", supporting_attempt_ids=support)
                                honest = report
                            self.validate(honest, "failing")
                            honest["decision"]["supporting_attempt_ids"].append(hold["id"])
                            self.reject(honest, "disposition must reference the attempts that establish it")

    def test_only_fresh_independent_failures_support_correction_after_historical_holds(self):
        report, _ = self.correction_fixture()
        case = self.cases["english-return"]
        stale = report["decision"]["supporting_attempt_ids"].copy()
        fresh = {}
        for role, cohort in report["cohorts"].items():
            hold = add_attempt(cohort, case, "historical-hold")
            hold.pop("launch_id")
            hold.pop("keyboard_language")
            mark(hold, "inconclusive")
            fresh[role] = []
            for index in range(2 if role == "baseline" else 1):
                failure = add_attempt(cohort, case, f"fresh-{index}")
                failure["observations"]["cursor_visible"] = False
                fresh[role].append(mark(failure, "failing"))
        report["correction"]["baseline_attempt_ids"] = fresh["baseline"]
        support = [*fresh["baseline"], *fresh["corrected"]]
        report["decision"]["supporting_attempt_ids"] = support.copy()
        self.validate(report, "failing")
        report["correction"]["baseline_attempt_ids"] = [stale[0], fresh["baseline"][1]]
        self.reject(report, "same unresolved measured failure twice on the baseline")
        report["correction"]["baseline_attempt_ids"] = fresh["baseline"]
        report["decision"]["supporting_attempt_ids"][-1] = stale[-1]
        self.reject(report, "disposition must reference the attempts that establish it")

    def test_only_a_retained_verified_different_paste_route_can_exclude_a_hold(self):
        report, _ = self.correction_fixture("paste-short", "focused_prompt", route="sample")
        for role, cohort in report["cohorts"].items():
            hold = add_attempt(cohort, self.cases["paste-short"], "native-hold", "native",
                               observed_paste=("paste-short", "native", 2))
            hold["capture_error"] = True
            mark(hold, "inconclusive")
            self.validate(report, "failing")
            record = cohort["launches"][-1]["measurements"].pop()
            diagnostic = ("same unresolved measured failure twice on the baseline" if role == "baseline"
                          else "shell disposition must be mandatory-failure")
            self.reject(report, diagnostic)
            cohort["launches"][-1]["measurements"].append(record)
        self.validate(report, "failing")

    def test_submitted_paste_relabel_cannot_bypass_positioned_or_unmatched_holds(self):
        original, _ = self.correction_fixture("paste-short", "focused_prompt", route="sample")
        case = self.cases["paste-short"]
        for role in ("baseline", "corrected"):
            for defect in ("same route", "missing", "order", "boolean", "wrong action", "wrong case", "relabeled",
                           "unmatched"):
                with self.subTest(role=role, defect=defect):
                    report = copy.deepcopy(original)
                    cohort = report["cohorts"][role]
                    hold = add_attempt(cohort, case, "held sample", "sample")
                    hold["capture_error"] = True
                    mark(hold, "inconclusive")
                    record = retained_record(cohort, hold)
                    if defect == "missing":
                        del record["paste_action"]
                    elif defect == "boolean":
                        record["paste_action"]["action"] = True
                    elif defect == "wrong action":
                        record["paste_action"]["action"] = 2
                    elif defect == "wrong case":
                        record["paste_action"]["case_id"] = "paste-multiline"
                    elif defect == "unmatched":
                        cohort["launches"][-1]["measurements"].pop()
                    retained = copy.deepcopy(record)
                    if defect in ("order", "relabeled", "unmatched"):
                        hold["action_order"] = [2]
                    if defect in ("relabeled", "unmatched"):
                        hold["route"] = "native"
                    self.assertEqual(record, retained)
                    cohort["attempts"].insert(0, cohort["attempts"].pop())
                    support = report["decision"]["supporting_attempt_ids"].copy()
                    if role == "baseline":
                        self.reject(report, "same unresolved measured failure twice on the baseline")
                        honest = report_for(cohort, "failing", "mandatory-failure", support[:2])
                    else:
                        self.reject(report, "shell disposition must be mandatory-failure")
                        forged = copy.deepcopy(report)
                        self.add_comparison(forged, native_cohort())
                        self.reject(forged, "persistent corrected-build mandatory failure")
                        honest = copy.deepcopy(report)
                        honest["decision"]["disposition"] = "mandatory-failure"
                    self.validate(honest, "failing")
                    honest["decision"]["supporting_attempt_ids"].append(hold["id"])
                    self.reject(honest, "disposition must reference the attempts that establish it")

                    fresh = []
                    for index in range(2 if role == "baseline" else 1):
                        row = add_attempt(cohort, case, f"fresh sample {index}", "sample")
                        row["observations"]["focused_prompt"] = False
                        fresh.append(mark(row, "failing"))
                    if role == "baseline":
                        report["correction"]["baseline_attempt_ids"] = fresh
                        report["decision"]["supporting_attempt_ids"] = [*fresh, support[-1]]
                    else:
                        report["decision"]["supporting_attempt_ids"] = [*support[:2], *fresh]
                    if defect == "unmatched":
                        diagnostic = ("same unresolved measured failure twice" if role == "baseline"
                                      else "shell disposition must be mandatory-failure")
                        self.reject(report, diagnostic)
                    else:
                        self.validate(report, "failing")
                        report["decision"]["supporting_attempt_ids"][-1] = hold["id"]
                        self.reject(report, "disposition must reference the attempts that establish it")

    def test_missing_paste_action_preserves_independent_failures_but_cannot_supply_matching_conditions(self):
        case_id = "paste-short"
        for failure in ("start_empty", "replayed", "focused_prompt"):
            for role in ("baseline", "corrected"):
                with self.subTest(failure=failure, role=role):
                    self.setUp()
                    report, _ = self.correction_fixture(
                        case_id, "focused_prompt" if failure == "focused_prompt" else None, route="native",
                    )
                    if failure == "replayed":
                        for cohort in report["cohorts"].values():
                            for row in cohort["attempts"]:
                                row.update(start_empty=True, replayed=True)
                    self.validate(report, "failing")
                    cohort = report["cohorts"][role]
                    row = cohort["attempts"][-1]
                    del retained_record(cohort, row)["paste_action"]
                    row.update(capture_error=True, route="sample", action_order=[1])
                    if role == "baseline":
                        self.reject(report, "same unresolved measured failure twice on the baseline")
                        report = report_for(cohort, "failing", "mandatory-failure",
                                            report["correction"]["baseline_attempt_ids"])
                    else:
                        self.reject(report, "shell disposition must be mandatory-failure")
                        report["decision"]["disposition"] = "mandatory-failure"
                    self.validate(report, "failing")
                    report["decision"]["supporting_attempt_ids"].remove(row["id"])
                    self.reject(report, "disposition must reference the attempts that establish it")

    def test_a_measured_composition_failure_needs_the_verified_procedure_for_reproduction(self):
        report, corrected = self.correction_fixture("composition-commit", None)
        self.validate(report, "failing")
        persistent = corrected["attempts"][0]
        persistent.pop("checkpoint")
        self.reject(report, "shell disposition must be mandatory-failure")
        report["decision"]["disposition"] = "mandatory-failure"
        self.validate(report, "failing")
        self.add_comparison(report, native_cohort())
        self.reject(report, "persistent corrected-build mandatory failure")

    def test_correction_gate_requires_baseline_reproduction_and_persistent_corrected_failure(self):
        report, _ = self.correction_fixture()
        self.validate(report, "failing")
        remove_attempts(self.baseline, self.baseline["attempts"][-1])
        self.reject(report, "same unresolved measured failure twice")

    def test_correction_gate_rejects_comparison_without_corrected_failure(self):
        report, corrected = self.correction_fixture()
        remove_attempts(corrected, *corrected["attempts"])
        self.add_comparison(report, native_cohort())
        self.reject(report, "persistent corrected-build mandatory failure")

    def test_correction_gate_distinguishes_wrong_byte_results(self):
        report, corrected = self.correction_fixture()
        for row in self.baseline["attempts"] + corrected["attempts"]:
            row["observations"]["cursor_visible"] = True
            row["final"]["hex"] = "6f6b"
        self.validate(report, "failing")
        self.baseline["attempts"][1]["final"]["hex"] = "6f6b0d0d"
        self.reject(report, "same unresolved measured failure twice")
        self.baseline["attempts"][1]["final"]["hex"] = "6f6b"
        corrected["attempts"][0]["final"]["hex"] = "6f6b0d0d"
        self.reject(report, "shell disposition must be mandatory-failure")

    def test_partial_readback_with_unresolved_return_cannot_authorize_comparison(self):
        report, corrected = self.correction_fixture()
        for row in self.baseline["attempts"] + corrected["attempts"]:
            row["observations"]["cursor_visible"] = True
            row["final"]["hex"] = "6f6b"
        self.validate(report, "failing")
        for row in self.baseline["attempts"]:
            row["capture_error"] = True
            mark(row, "inconclusive")
        self.reject(report, "same unresolved measured failure twice")
        for row in self.baseline["attempts"]:
            row["capture_error"] = False
            mark(row, "failing")
        persistent = corrected["attempts"][0]
        persistent["capture_error"] = True
        mark(persistent, "inconclusive")
        report["cohorts"]["comparison"] = {}
        self.reject(report, "persistent corrected-build mandatory failure")
        del report["cohorts"]["comparison"]
        report.update(status="inconclusive")
        report["decision"].update(disposition="inconclusive",
                                  supporting_attempt_ids=report["correction"]["baseline_attempt_ids"])
        self.validate(report, "inconclusive")

    def test_unconfirmed_typing_actions_cannot_support_reproduction_or_persistence(self):
        for case_id, wrong_hex, actions in (
            ("english-return", "6f6b", ("return_pressed_once",)),
            ("ukrainian-return", "d197", ("ukrainian_key_pressed_once", "return_pressed_once")),
        ):
            self.baseline = bound_cohort()
            make_recipes(self.baseline, self.cases)
            confirmed, _ = self.correction_fixture(case_id)
            for cohort in confirmed["cohorts"].values():
                for row in cohort["attempts"]:
                    row["observations"]["cursor_visible"] = True
                    row["final"]["hex"] = wrong_hex
            self.validate(confirmed, "failing")

            for action in actions:
                for missing in (False, True):
                    for role in ("baseline", "corrected"):
                        with self.subTest(case=case_id, action=action, missing=missing, role=role):
                            report = copy.deepcopy(confirmed)
                            rows = report["cohorts"][role]["attempts"]
                            for row in rows:
                                if missing:
                                    del row["observations"][action]
                                else:
                                    row["observations"][action] = False
                            self.reject(report, f"expected inconclusive.*unconfirmed prescribed typing action: {action}")
                            for row in rows:
                                mark(row, "inconclusive")

                            if role == "baseline":
                                self.reject(report, "same unresolved measured failure twice")
                                del report["cohorts"]["corrected"], report["correction"]
                                support = []
                            else:
                                self.add_comparison(report, native_cohort())
                                self.reject(report, "persistent corrected-build mandatory failure")
                                del report["cohorts"]["comparison"]
                                support = report["correction"]["baseline_attempt_ids"]
                            report.update(status="inconclusive")
                            report["decision"].update(disposition="inconclusive", supporting_attempt_ids=support)
                            self.validate(report, "inconclusive")
                            report["decision"]["supporting_attempt_ids"] = [*support, *(row["id"] for row in rows)]
                            self.reject(report, "disposition must reference the attempts that establish it")

    def test_unchanged_recovery_read_requires_confirmed_initial_delivery_for_comparison(self):
        report, corrected = self.correction_fixture("app-switch", "prompt_visible")
        baseline_rows = self.baseline["attempts"]
        persistent = corrected["attempts"][0]
        baseline_ids = report["correction"]["baseline_attempt_ids"]
        for vector in ("", "78"):
            with self.subTest(initial_hex=vector):
                for row in [*baseline_rows, persistent]:
                    recovery = row["recovery"]
                    row.update(capture_error=False)
                    row["observations"]["prompt_visible"] = True
                    initial = native(recovery["restart"]["previous"], vector)
                    recovery.update(before=initial, retained=initial.copy())
                    mark(row, "failing")
                self.validate(report, "failing")
                mark(baseline_rows[0], "inconclusive")
                self.reject(report, "initial bytes differ from the manifest")
                mark(baseline_rows[0], "failing")

                for row in baseline_rows:
                    row["capture_error"] = True
                    mark(row, "inconclusive")
                self.validate(report_for(self.baseline, "inconclusive", "inconclusive", []), "inconclusive")
                self.reject(report, "same unresolved measured failure twice")

                for row in baseline_rows:
                    row["capture_error"] = False
                    mark(row, "failing")
                persistent.pop("capture_error")
                mark(persistent, "inconclusive")
                report["cohorts"]["comparison"] = {}
                self.reject(report, "persistent corrected-build mandatory failure")
                del report["cohorts"]["comparison"]
                held = dict(report, status="inconclusive", decision=dict(
                    report["decision"], disposition="inconclusive", supporting_attempt_ids=baseline_ids))
                self.validate(held, "inconclusive")

    def old_recovery_correction(self, case_id, before_hex, retained_hex, *, separate_launches=False):
        self.baseline = bound_cohort()
        make_recipes(self.baseline, self.cases)
        report, corrected = self.correction_fixture(case_id, "prompt_visible")
        case = self.cases[case_id]
        if separate_launches:
            remove_attempts(self.baseline, self.baseline["attempts"][1])
            start_launch(self.baseline)
            add_attempt(self.baseline, case, "repeat")
        remove_attempts(corrected, corrected["attempts"][0])
        for suffix in ("prior-one", "prior-two"):
            add_attempt(corrected, self.cases["english-return"], suffix)
        persistent = add_attempt(corrected, case, "corrected")
        for row in (*self.baseline["attempts"], persistent):
            set_old_recovery_snapshots(row, before_hex, retained_hex, capture_error=before_hex != retained_hex)
            mark(row, "failing")
        return report

    def old_witness_rows(self, report):
        rows = {row["id"]: row for cohort in report["cohorts"].values() for row in cohort["attempts"]}
        return [rows[key] for key in report["decision"]["supporting_attempt_ids"]]

    def assert_old_witness_comparison(self, report):
        self.validate(report, "failing")
        candidate = copy.deepcopy(report)
        self.add_comparison(candidate, native_cohort())
        self.validate(candidate, "failing")

    def assert_old_witness_withheld(self, report, slot, reason):
        baseline = report["cohorts"]["baseline"]
        baseline_ids = report["correction"]["baseline_attempt_ids"]
        row = self.old_witness_rows(report)[slot]
        if slot < 2:
            honest = report_for(baseline, "failing", "mandatory-failure", baseline_ids.copy())
            comparison_error = candidate_error = "same unresolved measured failure twice on the baseline"
        else:
            honest = dict(report, decision=dict(report["decision"], disposition="mandatory-failure"))
            comparison_error = "shell disposition must be mandatory-failure"
            candidate_error = "comparison requires a persistent corrected-build mandatory failure"

        row["status"] = "inconclusive"
        self.reject(honest, rf"{row['id']}: expected failing \({reason}\)$")
        row["status"] = "failing"

        candidate = copy.deepcopy(report)
        self.add_comparison(candidate, native_cohort())
        with self.subTest(claim="review-comparison"):
            self.reject(candidate, candidate_error)
        with self.subTest(claim="comparison-eligible"):
            self.reject(report, comparison_error)
            self.validate(honest, "failing")
            support = honest["decision"]["supporting_attempt_ids"]
            for invalid_support in ([key for key in support if key != row["id"]],
                                    [*support, "foreign-attempt"]):
                honest["decision"]["supporting_attempt_ids"] = invalid_support
                self.reject(honest, "disposition must reference the attempts that establish it")

    def test_recovery_witness_prefix_without_restart_records_withholds_comparison_credit_in_each_slot(self):
        for case_id in sorted(evidence.RECOVERY):
            complete = self.old_recovery_correction(case_id, "616264", "616263")
            for slot, row in enumerate(self.old_witness_rows(complete)):
                role = "baseline" if slot < 2 else "corrected"
                del row["recovery"]["restart"]
                del retained_record(complete["cohorts"][role], row)["recovery_capture"]
            self.assert_old_witness_comparison(complete)

            for slot in range(3):
                with self.subTest(case=case_id, slot=slot):
                    report = copy.deepcopy(complete)
                    self.old_witness_rows(report)[slot]["action_order"] = [1, 2]
                    self.assert_old_witness_withheld(report, slot, "retained native bytes or events changed")

    def test_old_witness_reconciles_append_evidence_with_missing_restart(self):
        for count, vector, lengths, counters, compatible in (
            (2, "7878", None, (2, 3), False),
            (2, "7878", None, (2, 2), True),
            (2, "7878", None, (2, None), True),
            (9, "78" * 8100, [900] * 9, (3, None), False),
            (9, "78" * 8100, [900] * 9, (4, None), True),
            (9, "78" * 8100, [900] * 9, (None, None), True),
        ):
            initial = self.old_recovery_correction("lock-foreground", vector, vector)
            for witness in self.old_witness_rows(initial):
                for part in ("before", "retained"):
                    witness["recovery"][part]["acceptedEvents"] = count
            for slot in range(3):
                for retained_only in (False, True):
                    with self.subTest(slot=slot, retained_only=retained_only, count=count, counters=counters):
                        report = copy.deepcopy(initial)
                        row = self.old_witness_rows(report)[slot]
                        recovery = row["recovery"]
                        del recovery["restart"]
                        if not retained_only:
                            role = "baseline" if slot < 2 else "corrected"
                            del retained_record(report["cohorts"][role], row)["recovery_capture"]
                        before, retained = recovery["before"], recovery["retained"]
                        for record, counter in zip((before, retained), counters):
                            if counter is not None:
                                record["nextSequence"] = counter
                        if lengths is not None:
                            retained["eventLengths"] = lengths
                        reason = "initial bytes differ from the manifest"
                        if compatible:
                            mark(row, "inconclusive")
                            self.reject(report, rf"{row['id']}: expected failing \({reason}\)$")
                            mark(row, "failing")
                            self.assert_old_witness_comparison(report)
                            support = report["decision"]["supporting_attempt_ids"]
                            for invalid_support in (support[:2], [*support, "foreign-attempt"]):
                                report["decision"]["supporting_attempt_ids"] = invalid_support
                                self.reject(report, "disposition must reference")
                        else:
                            self.assert_old_witness_withheld(report, slot, reason)

    def test_old_witness_requires_compatible_restart_assertions_in_each_slot(self):
        cases = (
            ("app-switch", "78", "79", "retained native bytes or events changed", ("78", "79", 1, 1, False)),
            ("app-switch", "616263", "616263", "retained native bytes or events changed",
             ("616263", "616263", 2, 2, False, (1, 2), (2, 1))),
            ("lock-foreground", "78", "78", "initial bytes differ from the manifest", ("78",)),
        )
        for case_id, before, after, reason, facts in cases:
            initial = self.old_recovery_correction(case_id, before, after)
            if len(facts) == 7:
                for row in self.old_witness_rows(initial):
                    row["recovery"]["before"].update(acceptedEvents=2, eventLengths=[1, 2])
                    row["recovery"]["retained"].update(acceptedEvents=2, eventLengths=[2, 1])
            for slot in range(3):
                for control in ("omitted", "submitted only", "retained only", "partial", "admitted", "unknown",
                                "false", "false without ref",
                                "numeric completion", "null outcome", "wrong previous", "wrong fresh counter",
                                "wrong visible role", "wrong ref", "wrong signed binding", "null proof",
                                "null restart", "bad window beside missing ref", "uncertain wrong role",
                                "malformed retained identity", "false completion with missing fresh observation",
                                "malformed submitted begin failure", "unexpected retained begin failure"):
                    with self.subTest(case=case_id, facts=facts, slot=slot, control=control):
                        report = copy.deepcopy(initial)
                        row = self.old_witness_rows(report)[slot]
                        role = "baseline" if slot < 2 else "corrected"
                        cohort = report["cohorts"][role]
                        record = retained_record(cohort, row)
                        recovery = row["recovery"]
                        restart, proof = recovery["restart"], record["recovery_capture"]
                        if control == "omitted":
                            del recovery["restart"], record["recovery_capture"]
                        elif control == "submitted only":
                            del record["recovery_capture"]
                        elif control == "retained only":
                            del recovery["restart"]
                        elif control == "admitted":
                            restart["action_completed"] = True
                        elif control == "unknown":
                            restart["outcome"] = "uncertain"
                        elif control in ("false", "false without ref", "false completion with missing fresh observation"):
                            restart["action_completed"] = False
                            if control == "false without ref":
                                del restart["ref"]
                            if control == "false completion with missing fresh observation":
                                del restart["observed"]
                        elif control == "numeric completion":
                            restart["action_completed"] = 1
                        elif control == "null outcome":
                            restart["outcome"] = None
                        elif control == "wrong previous":
                            restart["previous"] = restart["previous"].copy()
                            del restart["previous"]["caseId"]
                            restart["previous"]["generation"] += 1
                        elif control == "wrong fresh counter":
                            restart["observed"]["attemptId"] = True
                            del restart["observed"]["generation"]
                        elif control == "wrong visible role":
                            restart["outcome"] = "same-generation"
                        elif control == "wrong ref":
                            proof["restart"]["ref"] = "different recording"
                        elif control == "wrong signed binding":
                            del proof["position"]
                            proof["source_revision"] = "a" * 40
                        elif control == "null proof":
                            record["recovery_capture"] = None
                        elif control == "null restart":
                            recovery["restart"] = None
                        elif control == "bad window beside missing ref":
                            del proof["restart"]["ref"]
                            proof["restart"]["capture_segment"] = {"start_ms": True, "end_ms": 200}
                        elif control == "uncertain wrong role":
                            restart["outcome"] = "uncertain"
                            restart["begin_failure"] = restart["previous"] | {"ref": "wrong role"}
                        elif control == "malformed retained identity":
                            del proof["launch_ref"]
                            proof["attemptId"] = True
                        elif control == "malformed submitted begin failure":
                            del record["recovery_capture"]
                            restart["begin_failure"] = []
                        elif control == "unexpected retained begin failure":
                            del recovery["restart"]
                            proof["begin_failure"] = {"ref": "unrelated failure"}

                        prepared = evidence.prepare_cohort(cohort, role, self.cases, set())
                        captures = evidence.MeasuredCaptures()
                        evidence.prepare_captures({role: prepared}, captures)
                        admission = evidence.admit_cohort(prepared, captures)
                        measured = evidence.assess_cohort(cohort, prepared, self.cases, captures, admission)
                        result, _ = measured.rows[case_id].open_attempts[row["id"]]
                        self.assertEqual(result.failure_signature, ("failing", reason, facts))
                        if control in ("omitted", "submitted only", "retained only", "partial", "admitted", "unknown"):
                            self.assert_old_witness_comparison(report)
                        else:
                            self.assert_old_witness_withheld(report, slot, re.escape(reason))

    def test_partial_restart_claims_screen_peers_without_taking_ownership(self):
        reason = "retained native bytes or events changed"
        for slot, peer_role in ((0, "baseline"), (0, "corrected"), (1, "corrected"), (2, "baseline")):
            for mode in ("distinct", "unsegmented", "overlapping", "adjacent", "disjoint", "outside enclosure",
                         "submitted inside enclosure", "submitted outside enclosure", "submitted adjacent to peer",
                         "unbound", "missing binding", "missing submitted ref", "ineligible peer",
                         "incomparable candidate", "unknown overlapping"):
                with self.subTest(slot=slot, peer=peer_role, mode=mode):
                    report = self.old_recovery_correction("app-switch", "78", "79")
                    role = "baseline" if slot < 2 else "corrected"
                    row = self.old_witness_rows(report)[slot]
                    cohort = report["cohorts"][role]
                    other = report["cohorts"][peer_role]
                    record = retained_record(cohort, row)
                    proof = record["recovery_capture"]
                    claim = proof["restart"]
                    restart = row["recovery"]["restart"]
                    if mode == "incomparable candidate":
                        support = report["decision"]["supporting_attempt_ids"].copy()
                        other = native_cohort()
                        self.add_comparison(report, other)
                        payload = other["build"]["common_payload"]
                        payload_inventory(payload, [{"path": "app.js", "sha256": "8" * 64}])
                        report["decision"].update(disposition="comparison-eligible", supporting_attempt_ids=support)
                    peer = add_attempt(other, self.cases["rotation"], "independent")
                    peer_record = retained_record(other, peer)
                    if mode == "outside enclosure":
                        restart["ref"] = share_recording(record, claim, "overlapping")
                    elif mode in ("submitted inside enclosure", "submitted outside enclosure"):
                        restart["ref"] = share_recording(record, claim, "missing")
                        restart["capture_segment"] = {"start_ms": 20, "end_ms": 120 if "outside" in mode else 80}
                    elif mode == "submitted adjacent to peer":
                        restart["ref"] = share_recording(peer_record, claim, "missing")
                        restart["capture_segment"] = {"start_ms": 100, "end_ms": 200}
                    elif mode != "distinct":
                        window = "overlapping" if mode == "unknown overlapping" else mode
                        if mode in ("unbound", "missing binding", "missing submitted ref", "ineligible peer",
                                    "incomparable candidate"):
                            window = "unsegmented"
                        restart["ref"] = share_recording(peer_record, claim, window)
                    if mode == "unbound":
                        proof["launch_ref"] = "unrelated launch"
                    if mode == "missing binding":
                        del proof["launch_ref"]
                    if mode == "missing submitted ref":
                        del restart["ref"]
                    if mode == "unknown overlapping":
                        restart["outcome"] = "uncertain"
                    if mode == "ineligible peer":
                        peer["measurement_position"] += 1
                        mark(peer, "inconclusive")
                    if mode in ("distinct", "adjacent", "disjoint", "submitted inside enclosure", "missing binding",
                                "missing submitted ref", "ineligible peer"):
                        self.assert_old_witness_comparison(report)
                    elif mode == "incomparable candidate":
                        self.validate(report, "failing")
                    else:
                        self.assert_old_witness_withheld(report, slot, reason)

    def test_old_witness_must_precede_its_fresh_primary_for_comparison(self):
        for case_id, change, before, retained, reason in (
            ("app-switch", "bytes", "78", "79", "retained native bytes or events changed"),
            ("app-switch", "events", "616263", "616263", "retained native bytes or events changed"),
            ("lock-foreground", "initial mismatch", "78", "78", "initial bytes differ from the manifest"),
        ):
            report = self.old_recovery_correction(case_id, before, retained)
            if change == "events":
                for row in self.old_witness_rows(report):
                    row["capture_error"] = True
                    row["recovery"]["before"].update(acceptedEvents=2, eventLengths=[1, 2])
                    row["recovery"]["retained"].update(acceptedEvents=2, eventLengths=[2, 1])
            with self.subTest(change=change, control="independent"):
                self.assert_old_witness_comparison(report)

            for slot in range(3):
                for id_offset, generation_offset in ((0, 0), (10, 10), (0, -1), (-1, 0), (10, -1), (-1, 10)):
                    with self.subTest(change=change, slot=slot, offsets=(id_offset, generation_offset)):
                        contradicted = copy.deepcopy(report)
                        row = self.old_witness_rows(contradicted)[slot]
                        set_old_recovery_counters(row, row["attemptId"] + id_offset,
                                                  row["generation"] + generation_offset)
                        self.assert_old_witness_withheld(contradicted, slot, reason)

    def old_witness_after_english(self, case_id, slot, retained_hex, *, reset):
        report = self.old_recovery_correction(case_id, "78", retained_hex)
        role = "baseline" if slot < 2 else "corrected"
        cohort = report["cohorts"][role]
        remove_attempts(cohort, *cohort["attempts"])
        cohort["launches"].clear()
        suffixes = ("original", "repeat") if role == "baseline" else ("corrected",)
        for index, suffix in enumerate(suffixes):
            target = index == slot or role == "corrected"
            if target:
                if index:
                    start_launch(cohort)
                for tag in ("prior-one", "prior-two"):
                    add_attempt(cohort, self.cases["english-return"], tag)
                if reset:
                    start_launch(cohort)
            row = add_attempt(cohort, self.cases[case_id], suffix)
            if target and reset:
                counters = dict(attemptId=6, generation=6)
                set_measurement_counters(cohort, row, **counters)
                row["recovery"]["restart"]["observed"].update(counters)
                retained_record(cohort, row)["recovery_capture"].update(counters)
                set_old_recovery_counters(row, 5, 5)
            set_old_recovery_snapshots(row, "78", retained_hex, capture_error=retained_hex != "78")
            mark(row, "failing")
        return report

    def test_old_witness_must_follow_retained_primaries_in_its_signed_launch(self):
        for case_id, retained_hex, reason in (
            ("app-switch", "79", "retained native bytes or events changed"),
            ("lock-foreground", "78", "initial bytes differ from the manifest"),
        ):
            for slot in range(3):
                report = self.old_witness_after_english(case_id, slot, retained_hex, reset=False)
                reset = self.old_witness_after_english(case_id, slot, retained_hex, reset=True)
                with self.subTest(case=case_id, slot=slot, counters=(5, 5)):
                    self.assert_old_witness_comparison(report)
                for counters in ((2, 2), (2, 5), (5, 2), (4, 5), (5, 4), (1, 1), (1, 5), (5, 1)):
                    with self.subTest(case=case_id, slot=slot, counters=counters, separate_launch=True):
                        set_old_recovery_counters(self.old_witness_rows(reset)[slot], *counters)
                        self.assert_old_witness_comparison(reset)
                    with self.subTest(case=case_id, slot=slot, counters=counters, separate_launch=False):
                        contradicted = copy.deepcopy(report)
                        set_old_recovery_counters(self.old_witness_rows(contradicted)[slot], *counters)
                        self.assert_old_witness_withheld(contradicted, slot, reason)

    def test_old_witness_uses_retained_order_even_for_a_moved_failure(self):
        report = self.old_recovery_correction("app-switch", "78", "79")
        corrected = report["cohorts"]["corrected"]
        first, second, target = corrected["attempts"]
        corrected["attempts"][:] = [target, first, second]
        for row in (first, second):
            mark(row, "inconclusive")
        for suffix in ("later-one", "later-two"):
            add_attempt(corrected, self.cases["english-return"], suffix)
        self.assert_old_witness_comparison(report)

        set_old_recovery_counters(target, 1, 1)
        self.assert_old_witness_withheld(report, 2, "retained native bytes or events changed")

    def test_old_witness_cannot_reuse_a_later_retained_primary_counter(self):
        report = self.old_recovery_correction("app-switch", "78", "79")
        corrected = report["cohorts"]["corrected"]
        following = add_attempt(corrected, self.cases["english-return"], "later")
        self.assert_old_witness_comparison(report)

        for counters in ({"attemptId": 5}, {"generation": 5}):
            with self.subTest(counters=counters):
                contradicted = copy.deepcopy(report)
                cohort = contradicted["cohorts"]["corrected"]
                row = cohort["attempts"][-1]
                set_measurement_counters(cohort, row, **counters)
                self.reject(contradicted, f"{following['id']}: expected inconclusive .*is out of order")
                mark(row, "inconclusive")
                self.assert_old_witness_withheld(contradicted, 2, "retained native bytes or events changed")

    def test_old_witness_requires_visible_fresh_role_and_matching_final_identity(self):
        report = self.old_recovery_correction("app-switch", "78", "79")
        self.assert_old_witness_comparison(report)
        for slot in range(3):
            for defect in ("unknown fresh role", "not fresh", "missing final", "wrong final identity"):
                with self.subTest(slot=slot, defect=defect):
                    contradicted = copy.deepcopy(report)
                    row = self.old_witness_rows(contradicted)[slot]
                    if defect == "unknown fresh role":
                        del row["observations"]["started_fresh"]
                    elif defect == "not fresh":
                        row["observations"]["started_fresh"] = False
                    elif defect == "missing final":
                        del row["final"]
                    else:
                        row["final"]["generation"] += 1
                    self.assert_old_witness_withheld(contradicted, slot, "retained native bytes or events changed")

    def test_shared_old_recovery_observation_cannot_authorize_comparison(self):
        for case_id, before_hex, retained_hex, detail in (
            ("app-switch", "78", "79", "retained native bytes or events changed"),
            ("lock-foreground", "78", "78", "initial bytes differ from the manifest"),
        ):
            with self.subTest(case=case_id):
                independent = self.old_recovery_correction(case_id, before_hex, retained_hex)
                self.validate(independent, "failing")
                for shared_counters in (("attemptId", "generation"), ("attemptId",), ("generation",)):
                    with self.subTest(shared_counters=shared_counters):
                        report = copy.deepcopy(independent)
                        cohort = report["cohorts"]["baseline"]
                        first, second = cohort["attempts"]
                        old = first["recovery"]["before"]
                        recovery = second["recovery"]
                        for snapshot in (recovery["before"], recovery["retained"], recovery["restart"]["previous"]):
                            snapshot.update({key: old[key] for key in shared_counters})

                        honest = report_for(cohort, "failing", "mandatory-failure", [first["id"], second["id"]])
                        for row in (first, second):
                            mark(row, "inconclusive")
                            self.reject(honest, f"{row['id']}: expected failing .*{detail}")
                            mark(row, "failing")
                        self.validate(honest, "failing")

                        candidate = copy.deepcopy(report)
                        self.add_comparison(candidate, native_cohort())
                        for claim in (report, candidate):
                            with self.subTest(disposition=claim["decision"]["disposition"]):
                                self.reject(claim, "same unresolved measured failure twice on the baseline")

    def test_independent_old_recovery_observations_require_a_matching_corrected_failure(self):
        for case_id, before_hex, retained_hex in (
            ("app-switch", "78", "79"),
            ("lock-foreground", "78", "78"),
        ):
            for separate_launches in (False, True):
                with self.subTest(case=case_id, separate_launches=separate_launches):
                    report = self.old_recovery_correction(
                        case_id, before_hex, retained_hex, separate_launches=separate_launches,
                    )
                    self.validate(report, "failing")
                    baseline_ids = report["correction"]["baseline_attempt_ids"]
                    for corrected_failure in ("missing", "different"):
                        with self.subTest(corrected_failure=corrected_failure):
                            incomplete = copy.deepcopy(report)
                            corrected = incomplete["cohorts"]["corrected"]
                            failure = corrected["attempts"][-1]
                            if corrected_failure == "missing":
                                remove_attempts(corrected, failure)
                                incomplete["status"] = "inconclusive"
                                disposition, support = "inconclusive", baseline_ids.copy()
                            else:
                                set_old_recovery_snapshots(
                                    failure, "7a", "7b" if before_hex != retained_hex else "7a",
                                    capture_error=before_hex != retained_hex,
                                )
                                disposition, support = "mandatory-failure", [*baseline_ids, failure["id"]]
                            incomplete["decision"].update(disposition=disposition, supporting_attempt_ids=support)
                            self.validate(incomplete, incomplete["status"])
                            self.add_comparison(incomplete, native_cohort())
                            self.reject(incomplete, "persistent corrected-build mandatory failure")

    def test_old_recovery_reproduction_requires_the_latest_unresolved_failure_signature(self):
        case_id = "app-switch"
        report = self.old_recovery_correction(case_id, "78", "79")
        latest = add_attempt(self.baseline, self.cases[case_id], "latest")
        set_old_recovery_snapshots(latest, "78", "79", capture_error=True)
        mark(latest, "failing")
        self.validate(report, "failing")
        latest["recovery"]["retained"]["hex"] = "7a"
        self.reject(report, "same unresolved measured failure twice on the baseline")

    def test_bound_retained_changes_count_with_unresolved_initial_delivery(self):
        for label, before_hex, retained_hex, before_lengths, retained_lengths, extra in (
            ("bytes", "78", "79", [1], [1], False),
            ("event count", "6162", "6162", [2], [1, 1], False),
            ("event lengths", "616263", "616263", [1, 2], [2, 1], False),
            ("observed extra input", "78", "78", [1], [1], True),
        ):
            with self.subTest(change=label):
                row = self.sample("app-switch")
                row["capture_error"] = True
                recovery = row["recovery"]
                identity = recovery["restart"]["previous"]
                recovery["before"] = dict(native(identity, before_hex), acceptedEvents=len(before_lengths),
                                          eventLengths=before_lengths)
                recovery["retained"] = dict(native(identity, retained_hex), acceptedEvents=len(retained_lengths),
                                            eventLengths=retained_lengths)
                recovery["old_generation_extra_event"] = extra
                self.reject(report_for(self.baseline), "retained native bytes or events changed")
                row_id = mark(row, "failing")
                self.validate(report_for(self.baseline, "failing", "mandatory-failure", [row_id]), "failing")
                recovery["retained"]["generation"] += 1
                self.reject(report_for(self.baseline), "different attempt or generation")
                remove_attempts(self.baseline, row)

    def test_failed_restart_reproduces_with_unresolved_initial_delivery(self):
        report, corrected = self.correction_fixture("lock-foreground", "prompt_visible")
        for cohort in (self.baseline, corrected):
            for row in cohort["attempts"]:
                row.update(capture_error=True)
                row["observations"]["prompt_visible"] = True
                recovery = row["recovery"]
                recovery["before"] = native(recovery["restart"]["previous"], "")
                recovery["retained"] = recovery["before"].copy()
                if cohort is corrected:
                    row["action_order"] = [1, 2]
                restart_without_fresh_attempt(cohort, row, "same-generation")
        self.validate(report, "failing")

    def test_unresolved_capture_preserves_independent_measured_failures(self):
        for case_id, failure, expected in (
            ("english-return", {"start_empty": False}, "unexpected startup input"),
            ("english-return", {"replayed": True}, "replayed input"),
            ("english-return", {"observations": {"cursor_visible": False}}, "visible observation failed"),
            ("keyboard-open-cursor", {}, "prompt or cursor obscured"),
            ("app-switch", {}, "retained native bytes"),
        ):
            with self.subTest(case=case_id, expected=expected):
                row = self.sample(case_id)
                row.update(failure, capture_error=True)
                row.pop("final")
                if case_id == "keyboard-open-cursor":
                    row["viewports"]["keyboard_open"]["cursor_visible"] = False
                if case_id == "app-switch":
                    row["recovery"]["retained"]["hex"] = "6161"
                self.reject(report_for(self.baseline), expected)
                failure_id = mark(row, "failing")
                self.validate(report_for(self.baseline, "failing", "mandatory-failure", [failure_id]), "failing")
                remove_attempts(self.baseline, row)

    def test_unconfirmed_typing_action_preserves_independent_measured_failures(self):
        for failure, expected in (
            ("cursor_visible", "visible observation failed: cursor_visible"),
            ("start_empty", "unexpected startup input"),
            ("replayed", "replayed input"),
        ):
            with self.subTest(failure=failure):
                row = self.sample("english-return")
                row["observations"]["return_pressed_once"] = False
                row["final"]["hex"] = "6f6b"
                if failure == "cursor_visible":
                    row["observations"][failure] = False
                else:
                    row[failure] = failure == "replayed"
                self.reject(report_for(self.baseline), f"expected failing.*{expected}")
                failure_id = mark(row, "failing")
                self.validate(report_for(self.baseline, "failing", "mandatory-failure", [failure_id]), "failing")
                remove_attempts(self.baseline, row)

    def test_correction_gate_rejects_a_different_failed_case_or_mixed_conditions(self):
        report, corrected = self.correction_fixture()
        remove_attempts(corrected, *corrected["attempts"])
        other = add_attempt(corrected, self.cases["ukrainian-return"], "other")
        other["observations"]["cursor_visible"] = False
        mark(other, "failing")
        self.reject(report, "shell disposition must be mandatory-failure")
        corrected["tuple"]["device_alias"] = "other phone"
        corrected["fingerprint"] = evidence.fingerprint(corrected["tuple"])
        other["cohort_fingerprint"] = corrected["fingerprint"]
        self.reject(report, "same physical conditions")

    def test_correction_gate_rejects_mixed_toolchain_or_locked_inputs(self):
        original_baseline = copy.deepcopy(self.baseline)
        mutations = [
            ("deployment target", lambda tuple_: tuple_.__setitem__("deployment_target", "17.0")),
            ("Xcode build", lambda tuple_: tuple_["xcode"].__setitem__("build", "different Xcode build")),
            ("SDK root", lambda tuple_: tuple_["sdk"].__setitem__("root", "different SDK root")),
            ("lockfile", lambda tuple_: tuple_["locks"].__setitem__("Cargo.lock", "f" * 64)),
            ("tool version", lambda tuple_: tuple_["tools"].__setitem__("vite", "different Vite version")),
        ]
        for condition, mutate in mutations:
            with self.subTest(condition=condition):
                self.baseline = copy.deepcopy(original_baseline)
                report, corrected = self.correction_fixture()
                tuple_ = corrected["tuple"]
                mutate(tuple_)
                if tuple_["deployment_target"] != "16.0":
                    corrected["build"]["generated_settings"]["deployment_target"] = tuple_["deployment_target"]
                    corrected["build"]["generated_settings"]["minimum_os_version"] = tuple_["deployment_target"]
                corrected["build"]["generated_settings"]["sdkroot"] = tuple_["sdk"]["root"]
                corrected["fingerprint"] = evidence.fingerprint(tuple_)
                for attempt in corrected["attempts"]:
                    attempt["cohort_fingerprint"] = corrected["fingerprint"]
                self.reject(report, "same physical conditions")

    def test_successful_correction_supports_continued_tauri_evaluation(self):
        report, corrected = self.correction_fixture()
        remove_attempts(corrected, *corrected["attempts"])
        passed = self.complete(corrected)
        report.update(status="pass", reasons=[], decision=passed["decision"])
        self.validate(report, "pass")

    def add_comparison(self, report, alternative):
        make_recipes(alternative, self.cases)
        compared = self.complete(alternative)
        report["cohorts"]["comparison"] = alternative
        report["decision"]["disposition"] = "review-comparison"
        report["decision"]["rationale"] = "Synthetic comparison restored the visible cursor in the affected layer."
        report["decision"]["supporting_attempt_ids"].extend(compared["decision"]["supporting_attempt_ids"])

    def test_composition_requires_bound_nonheld_trace_on_both_shells(self):
        for role in ("baseline", "comparison"):
            if role == "baseline":
                complete = self.complete(self.baseline)
                tauri_support = []
            else:
                self.baseline = bound_cohort()
                make_recipes(self.baseline, self.cases)
                complete, _ = self.correction_fixture()
                tauri_support = complete["decision"]["supporting_attempt_ids"].copy()
                self.add_comparison(complete, native_cohort())
            self.validate(complete, complete["status"])
            for control, value in (("held", True), ("missing", None), ("null", None), ("zero", 0), ("one", 1),
                                   ("string", "false"), ("wrong case", "composition-commit"),
                                   ("wrong attempt", 999), ("wrong generation", 999)):
                with self.subTest(role=role, control=control):
                    report = copy.deepcopy(complete)
                    cohort = report["cohorts"][role]
                    row = next(row for row in cohort["attempts"] if row["case_id"] == "composition-cancel")
                    trace = row["trace"]
                    if control == "missing":
                        del trace["held"]
                    elif control.startswith("wrong"):
                        key = {"wrong case": "caseId", "wrong attempt": "attemptId",
                               "wrong generation": "generation"}[control]
                        trace[key] = value
                    else:
                        trace["held"] = value
                    self.assertEqual((row["checkpoint"]["hex"], row["final"]["hex"]), ("", ""))
                    self.assertEqual((row["checkpoint"]["acceptedEvents"], row["final"]["acceptedEvents"]), (0, 0))
                    self.assertEqual([event["event"] for event in trace["events"]],
                                     ["start", "update", "active checkpoint", "end", "final snapshot"])
                    reason = "different attempt or generation" if control.startswith("wrong") else "explicit non-held"
                    self.reject(report, f"{row['id']}: expected inconclusive .*{reason}")
                    mark(row, "inconclusive")
                    if role == "baseline":
                        honest = report_for(cohort, "inconclusive", "inconclusive", [])
                    else:
                        self.reject(report, "shell disposition must be comparison-eligible")
                        honest = report
                        honest["decision"].update(disposition="comparison-eligible", supporting_attempt_ids=tauri_support.copy())
                    self.validate(honest, honest["status"])
                    honest["decision"]["supporting_attempt_ids"].append(row["id"])
                    self.reject(honest, "disposition must reference the attempts that establish it")

    def test_held_composition_keeps_independent_failures_and_support(self):
        for kind, reason in (("startup", "unexpected startup input"), ("replay", "replayed input"),
                             ("native", "duplicate or unexpected composition append")):
            with self.subTest(kind=kind):
                cohort = bound_cohort()
                make_recipes(cohort, self.cases)
                row = add_attempt(cohort, self.cases["composition-cancel"], kind)
                if kind == "startup":
                    row["start_empty"] = False
                elif kind == "replay":
                    row["replayed"] = True
                else:
                    row["final"].update(hex="c3a9", acceptedEvents=1)
                    composition(row, {key: row["final"][key] for key in ("caseId", "attemptId", "generation")}, "c3a9")
                row["trace"]["held"] = True
                report = report_for(cohort)
                self.reject(report, f"{row['id']}: expected failing .*{reason}")
                self.validate(report_for(cohort, "failing", "mandatory-failure", [mark(row, "failing")]), "failing")

                self.baseline = bound_cohort()
                make_recipes(self.baseline, self.cases)
                report, corrected = self.correction_fixture("composition-cancel", None)
                for witness in (*self.baseline["attempts"], *corrected["attempts"]):
                    if kind == "replay":
                        witness.update(start_empty=True, replayed=True)
                    elif kind == "native":
                        witness["start_empty"] = True
                        witness["final"].update(hex="c3a9", acceptedEvents=1)
                        identity = {key: witness["final"][key] for key in ("caseId", "attemptId", "generation")}
                        composition(witness, identity, "c3a9")
                    witness["trace"]["held"] = True
                self.validate(report, "failing")
                self.add_comparison(report, native_cohort())
                self.validate(report, "failing")

    def test_comparison_uses_same_fixture_and_keeps_production_decisions_open(self):
        report, _ = self.correction_fixture()
        self.add_comparison(report, native_cohort())
        self.validate(report, "failing")
        report["decision"]["minimum_ios"] = "16.0"
        self.reject(report, "minimum iOS stay open")

    def test_comparison_requires_own_bound_provenance_and_exact_local_recorder(self):
        report, _ = self.correction_fixture()
        self.add_comparison(report, native_cohort())
        for path, value, reason in (
            (("build", "installation", "signature_verified"), False, "verified physical installation"),
            (("build", "generated_settings", "configuration"), "Debug", "generated Release SDK"),
            (("build", "generated_settings", "bundle_sha256"), "2" * 64, "settings lack signed source and bundle binding"),
            (("build", "entry_validation", "entry_ref"), "", "native entry and registration"),
            (("build", "entry_validation", "build_log_sha256"), "", "unbound.*entry validation"),
            (("build", "entry_validation", "source_revision"), "1" * 40, "unbound.*entry validation"),
            (("build", "entry_validation", "installed_bundle_sha256"), "2" * 64, "unbound.*entry validation"),
            (("boundary", "registration", "sha256"), "1" * 64, "registration.*signed build"),
            (("boundary", "registration", "handlers"),
             {"one": "begin", "two": "append", "three": "read", "other": "read"}, "exactly begin, append and read"),
            (("boundary", "webview", "allowed_origins"),
             ["fixture://local", "https://external.invalid"], "sole bundled origin"),
            (("boundary", "webview", "bundled_assets_only"), False, "sole bundled origin"),
            (("boundary", "dependencies", "ref"), "", "native package or dependency"),
            (("boundary", "no_host_provider_or_desktop_dependencies"), False, "dependency review"),
            (("boundary", "offline_launch", "startup_hex"), "0d", "bound offline startup"),
            (("boundary", "offline_launch", "operations"), list(evidence.COMMANDS), "actually begin, append and read"),
            (("ci", "native", "source_revision"), "1" * 40, "CI native"),
        ):
            with self.subTest(path=path):
                mutated = copy.deepcopy(report)
                record = mutated["cohorts"]["comparison"]
                for key in path[:-1]:
                    record = record[key]
                record[path[-1]] = value
                self.reject(mutated, reason)

    def test_comparison_rejects_changed_fixture_or_physical_conditions(self):
        for key, value, message in (
            ("sdk", {"version": "18.5", "build": "different SDK build", "root": "iPhoneOS.sdk"},
             "comparison must reuse the fixture and physical conditions"),
            ("device_alias", "different iPhone", "comparison must reuse the fixture and physical conditions"),
            ("fixture_sha256", "f" * 64, "cohort fixture digest"),
        ):
            with self.subTest(key=key):
                self.baseline = bound_cohort()
                make_recipes(self.baseline, self.cases)
                report, _ = self.correction_fixture()
                alternative = native_cohort()
                alternative["tuple"][key] = value
                alternative["fingerprint"] = evidence.fingerprint(alternative["tuple"])
                self.add_comparison(report, alternative)
                self.reject(report, message)

    def test_comparison_requires_the_declared_candidate_shell(self):
        report, _ = self.correction_fixture()
        correction_support = report["decision"]["supporting_attempt_ids"].copy()
        alternative = native_cohort()
        alternative["tuple"]["shell"] = "other-wkwebview"
        alternative["fingerprint"] = evidence.fingerprint(alternative["tuple"])
        self.add_comparison(report, alternative)
        self.reject(report, "cohort shell does not match its role")
        for row in alternative["attempts"]:
            mark(row, "inconclusive")
        self.reject(report, "shell disposition must be comparison-eligible")
        report["decision"].update(disposition="comparison-eligible", supporting_attempt_ids=correction_support)
        self.validate(report, "failing")

    def test_comparison_requires_qualified_recipes_on_each_signed_cohort(self):
        case_id = "composition-cancel"
        complete, _ = self.correction_fixture()
        correction_support = complete["decision"]["supporting_attempt_ids"].copy()
        self.add_comparison(complete, native_cohort())

        for role, donor in (("baseline", "corrected"), ("corrected", "comparison"), ("comparison", "baseline")):
            for defect, reason in (
                ("missing recipe", f"{case_id} recipe requires an object"),
                ("missing rehearsal", "two distinct observable rehearsals"),
                ("borrowed rehearsals", "rehearsal belongs to a different signed cohort"),
                ("reused rehearsal ID", "rehearsal ID is reused across recipes"),
                ("changed steps", "recipe ID does not match its frozen procedure"),
            ):
                with self.subTest(role=role, defect=defect):
                    report = copy.deepcopy(complete)
                    cohort = report["cohorts"][role]
                    recipe = cohort["recipes"][case_id]
                    if defect == "missing recipe":
                        del cohort["recipes"][case_id]
                    elif defect == "missing rehearsal":
                        recipe["rehearsals"].pop()
                    elif defect == "borrowed rehearsals":
                        recipe["rehearsals"] = report["cohorts"][donor]["recipes"][case_id]["rehearsals"]
                    elif defect == "reused rehearsal ID":
                        recipe["rehearsals"][0]["id"] = cohort["recipes"]["composition-commit"]["rehearsals"][0]["id"]
                    else:
                        recipe["steps"].append("Changed frozen gesture")

                    if role == "comparison":
                        self.reject(report, reason)
                        for row in cohort["attempts"]:
                            if row["case_id"] == case_id:
                                mark(row, "inconclusive")
                    self.reject(report, "shell disposition must be comparison-eligible")
                    report["decision"].update(disposition="comparison-eligible",
                                              supporting_attempt_ids=correction_support)
                    self.validate(report, "failing")

    def assert_comparison_uses_only_correction(self, report, correction_support):
        self.reject(report, "shell disposition must be comparison-eligible")
        report["decision"].update(disposition="comparison-eligible", supporting_attempt_ids=correction_support)
        self.validate(report, "failing")
        comparison = report["cohorts"]["comparison"]
        report["decision"]["supporting_attempt_ids"] = [*correction_support, comparison["attempts"][0]["id"]]
        self.reject(report, "disposition must reference the attempts that establish it")

    def test_report_wide_recording_roles_restrict_the_complete_candidate(self):
        case_id = "composition-cancel"
        original, _ = self.correction_fixture()
        correction_support = original["decision"]["supporting_attempt_ids"].copy()
        self.add_comparison(original, native_cohort())
        for other_role in ("baseline", "corrected", "comparison"):
            for other_kind, candidate_kind in (("rehearsal", "measurement"), ("rehearsal", "rehearsal"),
                                                ("rehearsal", "launch"), ("launch", "rehearsal")):
                if other_role == "comparison" and "launch" in (other_kind, candidate_kind):
                    continue
                for mode in RECORDING_WINDOWS:
                    for reverse in (False, True):
                        with self.subTest(role=other_role, other=other_kind, candidate=candidate_kind,
                                          mode=mode, reverse=reverse):
                            report = copy.deepcopy(original)
                            cohorts = report["cohorts"]
                            if reverse:
                                report["cohorts"] = dict(reversed(cohorts.items()))
                            other, candidate = cohorts[other_role], cohorts["comparison"]
                            if other_kind == "rehearsal":
                                other_capture = other["recipes"]["composition-commit"]["rehearsals"][0]
                                other_rows = [row for row in other["attempts"] if row["case_id"] == "composition-commit"]
                            else:
                                other_capture = start_launch(other)
                                other_rows = [add_attempt(other, self.cases["touch-scroll"], "auxiliary")]
                            candidate_rows = [row for row in candidate["attempts"] if row["case_id"] == case_id]
                            if candidate_kind == "rehearsal":
                                candidate_capture = candidate["recipes"][case_id]["rehearsals"][0]
                            elif candidate_kind == "launch":
                                candidate_capture, candidate_rows = candidate["launches"][0], candidate["attempts"]
                            else:
                                candidate_rows = candidate_rows[-1:]
                                candidate_capture = retained_record(candidate, candidate_rows[0])
                            captures = (candidate_capture, other_capture) if reverse else (other_capture, candidate_capture)
                            ref = share_recording(*captures, mode)
                            for owner, kind, rows in ((other, other_kind, other_rows),
                                                      (candidate, candidate_kind, candidate_rows)):
                                if kind != "rehearsal":
                                    for row in rows:
                                        row["launch_ref" if kind == "launch" else "ref"] = ref
                                        if kind == "launch" and row["case_id"] in evidence.RECOVERY:
                                            retained_record(owner, row)["recovery_capture"]["launch_ref"] = ref
                            if mode in ("adjacent", "disjoint"):
                                self.validate(report, "failing")
                                continue
                            self.reject(report, "expected inconclusive")
                            for row in candidate_rows:
                                mark(row, "inconclusive")
                            if candidate_kind != "measurement" or (mode == "malformed" and reverse):
                                for row in other_rows:
                                    mark(row, "inconclusive")
                            self.assert_comparison_uses_only_correction(report, correction_support)

    def test_candidate_rehearsal_cannot_reuse_earlier_correction_support(self):
        original, _ = self.correction_fixture()
        self.add_comparison(original, native_cohort())
        for role in ("baseline", "corrected"):
            for mode in ("unsegmented", "overlapping", "adjacent", "disjoint"):
                with self.subTest(role=role, mode=mode):
                    report = copy.deepcopy(original)
                    cohort = report["cohorts"][role]
                    row = cohort["attempts"][-1]
                    rehearsal = report["cohorts"]["comparison"]["recipes"]["composition-cancel"]["rehearsals"][0]
                    share_recording(retained_record(cohort, row), rehearsal, mode)
                    if mode in ("adjacent", "disjoint"):
                        self.validate(report, "failing")
                    else:
                        self.reject(report, f"{row['id']}: expected inconclusive .*shared rehearsal and measured observation")
                        mark(row, "inconclusive")
                        diagnostic = ("same unresolved measured failure twice" if role == "baseline"
                                      else "persistent corrected-build mandatory failure")
                        self.reject(report, diagnostic)

    def test_unmatched_launch_and_unattributable_rehearsal_do_not_supply_recording_claims(self):
        report = self.complete(self.baseline)
        candidate = native_cohort()
        candidate_rehearsals = self.baseline["recipes"]["composition-cancel"]["rehearsals"]
        earlier = self.baseline["recipes"]["composition-commit"]["rehearsals"][0]
        invalid = dict(candidate_rehearsals[0], ref=earlier["ref"], cohort_fingerprint=candidate["fingerprint"])
        candidate_rehearsals.append(invalid)
        cancel_rows = [row for row in self.baseline["attempts"] if row["case_id"] == "composition-cancel"]
        self.reject(report, f"{cancel_rows[0]['id']}: expected inconclusive .*different signed cohort")
        for row in cancel_rows:
            mark(row, "inconclusive")
        self.validate(report_for(self.baseline, "inconclusive", "inconclusive", []), "inconclusive")

        self.setUp()
        report, corrected = self.correction_fixture("composition-commit", None)
        rehearsal = corrected["recipes"]["composition-commit"]["rehearsals"][0]
        unused = start_launch(self.baseline)
        unused["ref"] = rehearsal["ref"]
        self.validate(report, "failing")
        unbound = add_attempt(self.baseline, self.cases["touch-scroll"], "unbound")
        unbound["ref"] = "different submitted observation"
        mark(unbound, "inconclusive")
        self.validate(report, "failing")

        self.setUp()
        report, corrected = self.correction_fixture("composition-commit", None)
        baseline_row = self.baseline["attempts"][-1]
        rehearsal = corrected["recipes"]["composition-commit"]["rehearsals"][0]
        rehearsal["ref"] = baseline_row["ref"]
        corrected["ci"]["native"]["result"] = "failed"
        mark(corrected["attempts"][0], "inconclusive")
        report["decision"].update(disposition="mandatory-failure",
                                  supporting_attempt_ids=report["correction"]["baseline_attempt_ids"].copy())
        self.validate(report, "failing")

    def test_physical_and_candidate_paste_matrices_require_bound_completed_actions(self):
        for physical in (True, False):
            self.setUp()
            if physical:
                original = self.complete(self.baseline)
                correction_support = []
            else:
                original, _ = self.correction_fixture()
                correction_support = original["decision"]["supporting_attempt_ids"].copy()
                self.add_comparison(original, native_cohort())
            role = "baseline" if physical else "comparison"
            for case_id in evidence.PASTE:
                for route in ("sample", "native"):
                    for defect in ("missing", "malformed", "wrong case", "wrong order", "relabeled", "misbound"):
                        with self.subTest(role=role, case_id=case_id, route=route, defect=defect):
                            report = copy.deepcopy(original)
                            cohort = report["cohorts"][role]
                            case_rows = [row for row in cohort["attempts"] if row["case_id"] == case_id]
                            held = [row for row in case_rows if row["route"] == route][-1]
                            record = retained_record(cohort, held)
                            if defect == "missing":
                                del record["paste_action"]
                            elif defect == "malformed":
                                record["paste_action"] = ["unverified"]
                            elif defect == "wrong case":
                                other = next(row for row in cohort["attempts"]
                                             if row["case_id"] in evidence.PASTE - {case_id} and row["route"] == route)
                                record["paste_action"] = retained_record(cohort, other)["paste_action"].copy()
                            elif defect == "wrong order":
                                held["action_order"] = [True] if route == "sample" else [1, 2]
                            elif defect == "relabeled":
                                held.update(route="native" if route == "sample" else "sample",
                                            action_order=[2 if route == "sample" else 1])
                            elif defect == "misbound":
                                record["ref"] = "misbound observation"
                            if defect in ("malformed", "wrong case", "wrong order"):
                                held["final"]["hex"] = ""
                            diagnostic = "observation reference" if defect == "misbound" else "retained paste action"
                            self.reject(report, f"{held['id']}: expected inconclusive .*{diagnostic}")
                            mark(held, "inconclusive")
                            if physical:
                                self.reject(report, "report status must be inconclusive")
                                self.validate(report_for(cohort, "inconclusive", "inconclusive", []), "inconclusive")
                            else:
                                self.assert_comparison_uses_only_correction(report, correction_support)
                            report["status"] = original["status"]
                            report["decision"] = copy.deepcopy(original["decision"])
                            old_ids = {row["id"] for row in case_rows}
                            support = [row_id for row_id in report["decision"]["supporting_attempt_ids"]
                                       if row_id not in old_ids]
                            for fresh_route in ("sample", "native"):
                                for index in range(2):
                                    fresh = add_attempt(cohort, self.cases[case_id], f"fresh {fresh_route} {index}", fresh_route)
                                    support.append(fresh["id"])
                            report["decision"]["supporting_attempt_ids"] = support
                            self.validate(report, report["status"])
                            support[-1] = held["id"]
                            self.reject(report, "disposition must reference the attempts that establish it")

    def test_candidate_matrix_cannot_count_a_shared_measured_observation_twice(self):
        complete, _ = self.correction_fixture()
        correction_support = complete["decision"]["supporting_attempt_ids"].copy()
        self.add_comparison(complete, native_cohort())
        self.validate(complete, "failing")
        for scope in ("baseline", "corrected", "same case", "different case", "different paste route"):
            with self.subTest(scope=scope):
                report = copy.deepcopy(complete)
                candidate = report["cohorts"]["comparison"]
                english = [row for row in candidate["attempts"] if row["case_id"] == "english-return"]
                ukrainian = [row for row in candidate["attempts"] if row["case_id"] == "ukrainian-return"]
                paste = [row for row in candidate["attempts"] if row["case_id"] == "paste-short"]
                donor = report["cohorts"].get(scope, candidate)
                if scope in ("baseline", "corrected"):
                    source, row = donor["attempts"][0], english[1]
                elif scope == "same case":
                    source, row = english
                elif scope == "different case":
                    source, row = english[0], ukrainian[1]
                else:
                    source = next(row for row in paste if row["route"] == "sample")
                    row = [row for row in paste if row["route"] == "native"][-1]
                earlier, later = retained_record(donor, source), retained_record(candidate, row)
                support = report["decision"]["supporting_attempt_ids"]
                support[support.index(row["id"])] = "relabeled candidate observation"
                later["attempt_id"] = row["id"] = "relabeled candidate observation"
                later["ref"] = row["ref"] = source["ref"]
                earlier["capture_segment"] = {"start_ms": 0, "end_ms": 100}
                later["capture_segment"] = {"start_ms": 100, "end_ms": 200}
                self.validate(report, "failing")

                later["capture_segment"] = earlier["capture_segment"].copy()
                self.reject(report, f"{row['id']}: expected inconclusive .*shared measured observation")
                mark(row, "inconclusive")
                self.assert_comparison_uses_only_correction(report, correction_support)

    def test_shared_recording_is_checked_against_all_earlier_admitted_measurements(self):
        report, corrected = self.correction_fixture()
        correction_support = report["decision"]["supporting_attempt_ids"].copy()
        candidate = native_cohort()
        self.add_comparison(report, candidate)
        first, second = self.baseline["attempts"][0], corrected["attempts"][0]
        third = next(row for row in candidate["attempts"] if row["case_id"] == "english-return")
        shared = first["ref"]
        for cohort, row, start in ((self.baseline, first, 0), (corrected, second, 100), (candidate, third, 200)):
            row["ref"] = shared
            retained_record(cohort, row).update(ref=shared, capture_segment={"start_ms": start, "end_ms": start + 100})
        self.validate(report, "failing")
        retained_record(candidate, third)["capture_segment"] = {"start_ms": 1, "end_ms": 99}
        self.reject(report, f"{third['id']}: expected inconclusive .*shared measured observation")
        mark(third, "inconclusive")
        self.assert_comparison_uses_only_correction(report, correction_support)

    def test_comparison_rejects_borrowed_recordings_even_with_the_recipient_binding(self):
        complete, _ = self.correction_fixture()
        correction_support = complete["decision"]["supporting_attempt_ids"].copy()
        self.add_comparison(complete, native_cohort())
        self.validate(complete, "failing")

        case_id = "composition-cancel"
        for role, donor in (("baseline", "corrected"), ("corrected", "comparison"), ("comparison", "baseline")):
            for rename in (False, True):
                with self.subTest(role=role, donor=donor, renamed=rename):
                    report = copy.deepcopy(complete)
                    recipient = report["cohorts"][role]
                    recipe = recipient["recipes"][case_id]
                    borrowed = report["cohorts"][donor]["recipes"][case_id]["rehearsals"][0]
                    rehearsal = recipe["rehearsals"][0]
                    rehearsal.update(id=rehearsal["id"] if rename else borrowed["id"], ref=borrowed["ref"],
                                     cohort_fingerprint=recipient["fingerprint"], recipe_id=recipe["id"],
                                     preedit=recipe["preedit"], end_state=recipe["end_state"])
                    if "comparison" in (role, donor):
                        self.reject(report, "expected inconclusive .*rehearsal recording")
                        for row in report["cohorts"]["comparison"]["attempts"]:
                            if row["case_id"] == case_id:
                                mark(row, "inconclusive")
                    self.assert_comparison_uses_only_correction(report, correction_support)

    def test_comparison_allows_shared_recordings_only_for_independent_segments(self):
        complete, _ = self.correction_fixture()
        correction_support = complete["decision"]["supporting_attempt_ids"].copy()
        self.add_comparison(complete, native_cohort())
        baseline = complete["cohorts"]["baseline"]["recipes"]
        comparison = complete["cohorts"]["comparison"]["recipes"]
        commit = comparison["composition-commit"]["rehearsals"]
        cancel = comparison["composition-cancel"]["rehearsals"]
        cancel.append(dict(cancel[-1], id=f"{cancel[-1]['id']}-additional"))
        shared = [*commit, baseline["composition-cancel"]["rehearsals"][0], cancel[-1]]
        for index, rehearsal in enumerate(shared):
            rehearsal.update(ref="synthetic shared recording",
                             capture_segment={"start_ms": index * 100, "end_ms": (index + 1) * 100})
        self.validate(complete, "failing")

        for scope, case_id, index, start in (
            ("same recipe", "composition-commit", 1, 0),
            ("different recipes", "composition-cancel", 2, 100),
            ("different builds", "composition-cancel", 2, 200),
        ):
            for defect in ("identical", "overlapping", "missing"):
                with self.subTest(scope=scope, defect=defect):
                    report = copy.deepcopy(complete)
                    candidate = report["cohorts"]["comparison"]
                    rehearsal = candidate["recipes"][case_id]["rehearsals"][index]
                    if defect == "missing":
                        del rehearsal["capture_segment"]
                    else:
                        offset = 25 if defect == "overlapping" else 0
                        rehearsal["capture_segment"] = {"start_ms": start + offset, "end_ms": start + offset + 100}
                    self.reject(report, "expected inconclusive .*rehearsal recording")
                    affected = {case_id}
                    if defect == "missing" or scope == "different recipes":
                        affected.add("composition-commit")
                        affected.add("composition-cancel")
                    for row in candidate["attempts"]:
                        if row["case_id"] in affected:
                            mark(row, "inconclusive")
                    self.assert_comparison_uses_only_correction(report, correction_support)

    def test_comparison_validates_supplied_segments_even_for_unshared_recordings(self):
        complete, _ = self.correction_fixture()
        correction_support = complete["decision"]["supporting_attempt_ids"].copy()
        self.add_comparison(complete, native_cohort())
        case_id = "composition-cancel"
        for segment in (None, [0, 10], {"start_ms": 0}, {"start_ms": True, "end_ms": 10},
                        {"start_ms": 0, "end_ms": 10.0}, {"start_ms": -1, "end_ms": 10},
                        {"start_ms": 0, "end_ms": 0}, {"start_ms": 10, "end_ms": 1}):
            with self.subTest(segment=segment):
                report = copy.deepcopy(complete)
                candidate = report["cohorts"]["comparison"]
                candidate["recipes"][case_id]["rehearsals"][0]["capture_segment"] = segment
                self.reject(report, "expected inconclusive .*rehearsal capture segment")
                for row in candidate["attempts"]:
                    if row["case_id"] == case_id:
                        mark(row, "inconclusive")
                self.assert_comparison_uses_only_correction(report, correction_support)

    def test_comparison_requires_the_same_verified_frozen_recipes(self):
        report, _ = self.correction_fixture()
        correction_support = report["decision"]["supporting_attempt_ids"].copy()
        alternative = native_cohort()
        self.add_comparison(report, alternative)
        case_id = "composition-replacement"
        recipe = alternative["recipes"][case_id]
        recipe["steps"].append("Different qualified gesture")
        recipe["id"] = evidence.fingerprint({key: value for key, value in recipe.items()
                                             if key not in ("id", "rehearsals")})
        for rehearsal in recipe["rehearsals"]:
            rehearsal["recipe_id"] = recipe["id"]
        for row in alternative["attempts"]:
            if row["case_id"] == case_id:
                row["recipe_id"] = recipe["id"]
        self.reject(report, "shell disposition must be comparison-eligible")
        report["decision"].update(disposition="comparison-eligible", supporting_attempt_ids=correction_support)
        self.validate(report, "failing")

    def test_comparison_requires_a_complete_clean_matrix(self):
        report, _ = self.correction_fixture()
        correction_support = report["decision"]["supporting_attempt_ids"].copy()
        alternative = native_cohort()
        self.add_comparison(report, alternative)
        attempt = alternative["attempts"][-1]
        remove_attempts(alternative, attempt)
        self.reject(report, "shell disposition must be comparison-eligible")
        report["decision"].update(disposition="comparison-eligible", supporting_attempt_ids=correction_support)
        self.validate(report, "failing")
        report["decision"]["supporting_attempt_ids"] = [*correction_support, alternative["attempts"][0]["id"]]
        self.reject(report, "disposition must reference the attempts that establish it")

    def test_both_tauri_roles_require_exact_effective_acl(self):
        report, _ = self.correction_fixture()
        self.add_comparison(report, native_cohort())
        for role in ("baseline", "corrected"):
            with self.subTest(role=role):
                mutated = copy.deepcopy(report)
                mutated["cohorts"][role]["boundary"]["resolved_grants"] = {}
                self.reject(mutated, "effective iOS capability")


if __name__ == "__main__":
    unittest.main()
