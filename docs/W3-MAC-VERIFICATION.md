# W3 installed Mac verification

**Installed outcome — HOLD.** No producer digest, tested revision/tree, installed artifact or service identity, or logged-in lifecycle observation was recorded. The existing installation was outside the disposable test scope. The ticket worktree contains the uncommitted candidate, so a recorded build requires a later clean product checkout. The evidence publication revision is independent of the tested product revision. [Machine-readable evidence](W3-MAC-EVIDENCE.json)

| Installed observation | Status |
| --- | --- |
| Finder launch, one-time Setup, packaged and loaded helper, dedicated tmux and five diagnostics | Unknown |
| Pre-setup W1 managed launch, exact original Runtime Open, and retained history through one unavailable-route refusal | Unknown |
| Claude Code W3 Session before quit and durable history Open after relaunch | Unknown |
| Codex W3 Session before quit and durable history Open after relaunch | Unknown |
| Close/reopen, selected-only tab restoration and fresh host-confirmed control | Unknown |
| Agent-only Repair, persisted Rename, exact Stop and natural exit with retained history | Unknown |

## Checks run

| Command | Result |
| --- | --- |
| `bash -ec 'result=$(python3 tests/integration/w3_installed_mac.py --self-test); printf "%s\n" "$result"; grep -Fxq "W3 installed evidence self-test: PASS" <<<"$result"'` | Exit 0. Evidence fixtures passed. |
| `node --test apps/client/src/presentation-preferences.test.ts` | Exit 0. All 13 tests passed, including the W1 `record` fixture. |
| `cargo test --locked -p remote-sessions-host w1_create_v2_migration_rolls_back_and_preserves_populated_operations` | Exit 0 in the isolated source tree. One matching catalog fixture passed. |
| `make check-runtime` | Exit 2 in the isolated source tree. Default PATH lacked Cargo. With the pinned cached toolchain, compilation succeeded and `launchctl bootstrap` returned exit 5, Input/output error. The historical P0 runtime evidence is intact. |
| `bash -ec 'result=$(python3 scripts/build_installed_mac.py --self-test); printf "%s\n" "$result"; grep -Fxq "W3 installed builder self-test: PASS" <<<"$result"'` | The prepared baseline records exit 0. Trusted-host verification of the current candidate is pending. |

## Reproduce the installed run

Follow the logged-in procedure for the ordered native captures, both durable history Opens, and intake. Publish the outcome and matching redacted report after the same-run live recheck. Keep private captures outside Git. W1 installed acceptance and W2 physical-device feasibility have their own acceptance records. [Installed workflow](LOCAL-DESKTOP-WORKFLOW.md#installed-mac-workflow-w3) · [W1 acceptance](W1-VERIFICATION.md) · [W2 device gate](planning/MVP-PLAN.md)
