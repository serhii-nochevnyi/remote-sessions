# W3 installed Mac verification

**Installed acceptance is HOLD.** The test environment had no app at `/Applications/Remote Sessions.app` and no fresh, independently retained producer record. The installed app, loaded helper and private tmux have no observed identity. The tested revision/tree and later evidence publication revision are unknown. [Machine-readable evidence](W3-MAC-EVIDENCE.json)

| Required observation | Result |
| --- | --- |
| Exact bundle, packaged and loaded helper, launchd registration and both tmux versions | Outstanding |
| Settled pre-setup W1 provider Runtime, original-host history Open and one unavailable route refusal | Outstanding |
| Claude Code and Codex durable history Opens after ordinary installed-app relaunch | Outstanding |
| Saved tab order/selection, selected-only read-only attachment and fresh control | Outstanding |
| Agent repair with unchanged tmux and both Runtimes, persisted Rename, confirmed Stop and natural exit with retained history | Outstanding |

The checked-in W1 preference `record` and populated catalog compatibility fixtures passed. W1 installed acceptance and W2 physical-device evidence remain in their own records. [W1 verification](W1-VERIFICATION.md)

## Verification performed

```sh
bash -ec 'result=$(python3 tests/integration/w3_installed_mac.py --self-test); printf "%s\n" "$result"; grep -Fxq "W3 installed evidence self-test: PASS" <<<"$result"'
node --test --test-name-pattern='W3 saved tab migration|the actual reordered tabs' apps/client/src/presentation-preferences.test.ts
cargo test --offline --locked -p remote-sessions-host w1_create_v2_migration_rolls_back_and_preserves_populated_operations
```

All three commands exited 0. The evidence self-test printed its exact PASS line, both preference tests passed, and the named catalog test passed. The evidence self-test also rejects changes in the dedicated tmux process or managed generation and provider births outside the expected launch interval. Intake with a missing producer record returned HOLD (exit 2).

The builder self-test also passed on source revision `353cfa3270744189ca2cc2da5f36c6f21e5bdce4`; the builder script was unchanged by this evidence-only update. The earlier reviewer-reported PASS remains attributed to its reviewed revision. Installed acceptance stays HOLD until a clean producer build and live lifecycle observations are recorded. [Reviewer command and result](https://github.com/serhii-nochevnyi/remote-sessions/pull/183#discussion_r4737329010)

The P0 runtime target was attempted with the locked checkout toolchain and a temporary Makefile that redirected only its report path. Cargo built the host and server. The disposable tmux LaunchAgent bootstrap returned error 5 and the make target exited 2. The historical P0 report was preserved.

```sh
w3_make=$(mktemp /tmp/rs-w3-runtime-make.XXXXXX)
w3_report=$(mktemp -d /tmp/rs-w3-runtime-report.XXXXXX)
sed "s|docs/P0-RUNTIME-EVIDENCE.json|$w3_report/P0-RUNTIME-EVIDENCE.json|" Makefile > "$w3_make"
CARGO_NET_OFFLINE=true make -f "$w3_make" check-runtime
```

The logged-in runbook includes the build record, ordered observation and intake commands. [Installed workflow and reproduction](LOCAL-DESKTOP-WORKFLOW.md#run-the-installed-lifecycle-proof)
