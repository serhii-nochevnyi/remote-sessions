# Local desktop workflow

**Installed acceptance:** DEFERRED\
**Follow-up:** OPEN — [GitHub issue #10](https://github.com/serhii-nochevnyi/remote-sessions/issues/10)

The native Mac app can create and use managed local Claude Code and Codex sessions. This page describes the implementation in the W1 source baseline. Installed Mac, provider, WebView and signed physical-device observations remain unknown. The first pilot targets Mac + iPhone. The corporate server serves loopback liveness and advertises no remote runtime capabilities. Remote execution stays disabled until owner authentication, trusted pairing and end-to-end encryption are implemented and tested. [W1 verification](W1-VERIFICATION.md) · [Machine-readable evidence](W1-EVIDENCE.json) · [W1 delivery plan](W1-PLAN.md)

## Set up the Mac development app

Use a logged-in macOS desktop, the repository's pinned Node, npm and Rust toolchains, the macOS native build prerequisites, and exactly tmux 3.8 for writable W1 setup. Install the provider CLIs you intend to use and keep their normal account, trust, approval and sandbox settings. Start the disposable jobs from a shell whose PATH can resolve tmux 3.8 and the provider executables or interpreters. The app asks the services to check readiness for the selected folder and preset. [Development setup](DEVELOPMENT.md) · [Runtime lab](RUNTIME-LAB.md) · [Current stack](STACK.md)

From the checkout root, prepare the debug app and use the ordinary W1 desktop lab.

```sh
npm ci
make build-runtime
npm run tauri -- build --debug --bundles app
python3 scripts/desktop_lab.py up --w1
python3 scripts/desktop_lab.py run --w1
```

The lab starts separate tmux and host-agent launchd jobs and seeds one legacy fixture. `run --w1` starts the bundled debug app with that lab's private IPC state and tmux path. To reconnect, close the app and use the same `run --w1` command while the jobs remain up. After closing the app, `python3 scripts/desktop_lab.py down --w1` explicitly stops the disposable jobs and their lab runtimes. The same teardown reconciles interrupted lab startup where job identity and absence can be established. `--with-clis` belongs to the earlier P0 lab. [Desktop lab source](../scripts/desktop_lab.py) · [Launchd lab source](../scripts/runtime_lab.py)

`up --w1` checks that the resolved binary reports `tmux 3.8` before creating lab state or starting jobs. After attempting both jobs, it separately checks that the server on the lab's private socket reports exactly `3.8` before checking agent and catalog readiness. A version check failure reports the required version, the observed value or why the check was unavailable, and the selected binary path or private socket. Put tmux 3.8 first on PATH. If jobs were attempted, run `python3 scripts/desktop_lab.py down --w1` from the same checkout to reconcile the retained startup record before retrying. Setup neither upgrades tmux nor stops a foreign server. The host still applies its sender guard when granting write access. Read-only observation and the catalog-free P0 lab retain their existing paths.

## Create and use a session

1. Open the new-session dialog. Choose an existing project in the native folder picker and select **Claude Code** or **Codex**. The host records an opaque workspace ID and revalidates directory identity and service access before launch. The dialog requires a current ready result for that exact selection. If you cancel before submitting, close the dialog. If the folder changed or the service cannot reach it, reselect an accessible folder. If the provider is unavailable, fix its installation or service PATH and recheck readiness.
2. Choose Create once the pair is ready. The native client persists the pending request before submission. The host binds its key to the selected inputs and reserved session/runtime IDs, then persists the may-have-launched boundary before asking tmux to start the runtime. Equal retries reconcile the same operation and the host refuses conflicting key reuse. A launch result opens and selects one tab by runtime ID and returns focus to the terminal. Provider startup and an early exit have distinct states.
3. When create is **unknown**, refresh its status or reconnect to the original operation before retrying. The host reconciles against the reserved tmux generation and exact managed identity. Unknown never spawns a replacement automatically. A deliberate separate launch uses a new operation and leaves the first outcome visible.
4. Select a managed tab to stream output. The host checks exclusive expiring writer leases and input sequence for the live view. Use the toolbar or Cmd plus, minus and zero to increase, decrease or reset the font. The default is 14 px within a 10–28 px range. Use expand/restore for content layout and the separate fullscreen control for the native window. Keyboard tab navigation and explicit reorder update per-device presentation. The app restores validated open tabs, selection, ordering, font and expanded preferences against inventory. Transient inventory failure preserves saved preferences. Fullscreen and writer grants are transient.
5. Close a tab to detach its View and release its authority. Reopen a surviving Runtime from inventory to get a fresh attachment and redraw with no input replay. The provider process retains its own unsent draft while it survives. A Session is the durable user-facing record, a Runtime is one execution attempt, and a View is a device-local terminal attachment. App and agent restarts can replace views while tmux keeps the runtime alive. Legacy managed sessions retain their original identities wherever the live target can be corroborated.

The native commands expose local inventory, restricted workspace selection, provider readiness, durable create and status, managed terminal attach/read/status/detach, lease-checked input and guarded paste, owner resize and renderer acknowledgement, and window fullscreen. Same-user IPC authenticates the local OS account. The host resolves executables and launch environment for the two fixed profiles. WebView requests carry registered workspace and profile IDs. Terminal bytes go through xterm and stay out of application HTML. [Native commands](../apps/client/src-tauri/src/lib.rs) · [Desktop presentation](../apps/client/src/App.tsx) · [Create dialog](../apps/client/src/CreateSessionDialog.tsx) · [Local workflow decision](decisions/ADR-13-local-desktop-workflow.md)

## Catalog and terminal boundaries

The host implements a private, versioned SQLite catalog. Its directory is under the current OS user's `~/Library/Application Support` on the internal macOS data volume. The W1 lab uses `dev.remotesessions.w1.<lab-id>/catalog.sqlite3` there, with separate short-lived socket state under the private temporary directory. Source and projects can live elsewhere, including KINGSTON where the actual services have access. The host verifies rollback journal mode `DELETE`, `synchronous=EXTRA`, macOS fullfsync, foreign keys, trusted schema off, a bounded busy timeout and the expected SQLite version. Unreadable, corrupt or unsupported catalogs surface an actionable fault while preserving state. Exact already-live observation can continue read-only during catalog faults. PostgreSQL remains the future corporate server storage choice. [Catalog source](../crates/host-agent/src/catalog.rs)

**D-08 and D-09.** Dedicated stock tmux uses manual window sizing and ignore-size attachments. Serialized host admission checks the live exclusive view lease, exact runtime/server/window/pane identity, a separate monotonic resize sequence and the 2–500 column and 2–200 row bounds. One resize is in flight per runtime, and each view retains its latest unsent proposal. An acknowledged conditional engine epoch transition fences the exact predecessor before a successor is acknowledged. A delayed obsolete setter or stale command reaching its guard after retirement cannot mutate the committed target. The engine checks a fixed non-yielding predicate immediately before exact-target mutation. Already-admitted geometry can propagate after lease expiry or handoff.

A timeout or surviving-server agent restart requires confirmed fencing and fresh exact-target readback before reopening mutation admission. Unresolved authority stays pending or unavailable. Reconcile first, discard obsolete proposals, and let the current owner propose fresh desired geometry without replay or inverse compensation. Track host admission and measure four grids independently.

| Grid | Observation |
| --- | --- |
| tmux virtual target | Exact committed dimensions and scoped target revision |
| Provider TTY | Kernel sample with provider pane, process and TTY identity revalidated around the sample |
| Native bridge | Actual bridge PTY/client dimensions for the checked attachment |
| xterm | Actual dimensions of the current WebView renderer |

A matching sample describes that instant. After proposals stop and the engine progresses, the four grids should converge. The healthy path preserves the runtime, process, attachment and xterm instance. It orders bridge resize/readback, xterm write completion and grid changes, followed by targeted redraw in the current view. Stale owner, agent, view and revision replies are discarded. Spectators follow the committed grid and can zoom or pan locally. If a view loses coherence, recover that view with a fresh attachment and redraw. Installed acceptance separately requires actual host rejection of spectator and stale-lease resize attempts, with the legitimate owner's four grids and target revision unchanged. Spectator readback has its own witness. [Host engine](../crates/host-agent/src/engine.rs) · [Desktop bridge](../crates/desktop-bridge/src/lib.rs) · [Terminal view](../apps/client/src/TerminalView.tsx) · [Private-socket resize probe](../crates/desktop-bridge/examples/probe.rs)

**D-11.** Output queues are bounded per view. Pressure that stalls a view can retire it without blocking healthy observers or the runtime. Recover with a fresh attachment and redraw. Ordered terminal parsing keeps renderer-generated replies separate from ordinary user input. Queued input remains bound to the captured writer grant. Paste has a separate live-lease admission boundary at the serialized staged commit. A permitted command is bound to the original stamped pane and consumed marker. An already-admitted one-shot effect can finish after expiry on that pane. While disposition is pending, handoff and new input wait. Uncertain delivery quarantines that pane across restart and geometry retirement, with no replay. Fresh eligible panes have their own authority. Installed proof requires independent command, byte, mode, receipt and cleanup observations. [Host paste guard](../crates/host-agent/src/engine.rs) · [Terminal protocol](../apps/client/src/TerminalView.tsx)

### Source repair baseline

The source handoff includes the nine repair areas from Plans 10–18.

| Area | Implemented boundary |
| --- | --- |
| Catalog fault observation | Corroborate a live target for read-only observation, fail closed on writer/create authority, and acquire the singleton before catalog startup. |
| Attachment and EOF | Check attachment identity before publication. Deliver verified final output in order before EOF within bounded retention. |
| Geometry deadline | Accept an exact in-order geometry acknowledgement even after a newer commit and keep the original drain deadline through supersession. |
| Captured input grant | Keep queued input scoped to the captured view and writer grant through the native send. |
| Pane quarantine | Preserve uncertainty against the original pane across geometry retirement and keep cleanup scoped to its named paste buffer. |
| Readiness and presentation | Match readiness to the current folder/profile. Record restart-safe presentation before exposure and preserve close intent and same-target read-only fallback. |
| Resize capture and expiry | Use a real private socket and exact checked target for the diagnostic. Correlate expiry refusal to the attempted resize and separate it from prior propagation. |
| Recoverable lab jobs | Record attempted launchd jobs before startup and reconcile interrupted startup or teardown against checked job identity. |
| Build-bound report ordering | Record picker-cancel requests independently, require closure before replacement attachment/redraw, and bind reports to controlled-build artifacts. |

## Reproduce the helper procedures after the acceptance replan

Issue #10 retains the full installed/device matrix and remaining positive paste preparation. Before acceptance, a fresh checked preparation and acceptance replan binds the implemented commands and finalized clean product commit/tree. Prepare and commit the outstanding paste harness first. Build each mode in its own clean checkout with fresh output paths and retain the producer digest independently from the report input. Repeat affected builds and runs if their inputs or exercised artifacts change. Keep the tested product revision distinct from the later evidence publication revision.

The recovery helper uses a running ordinary W1 lab, the bundled debug app and a logged-in Mac terminal. Create a new report in an existing private destination outside the checkout. Optionally add `--kingston "$KINGSTON_PARENT"` with an owner-approved existing parent on `/Volumes/KINGSTON` for a disposable workspace. The recovery helper coordinates its separate fixture jobs. To use a fixture app from the harness, the interface is `run --w1 --fixture --client-state NAME` with the private client directory name the harness supplies. Use `down --w1 --fixture` for recorded fixture cleanup. Use the ordinary teardown separately for the ordinary lab. [Recovery helper](../tests/integration/w1_recovery.py)

Use the real CLI compatibility helper for a separate report and raw captures. It exercises the installed CLI providers directly. Native WebView startup, safe menu browsing and unsubmitted drafts require their own observations. The historical lab page describes the CLI harness and old evidence. Keep raw captures private. [CLI helper](../tests/integration/cli_compatibility.py) · [Historical CLI report](P0-CLI-VERIFICATION.md)

```sh
python3 tests/integration/w1_recovery.py --report "$PRIVATE_DIR/recovery.json"
python3 tests/integration/cli_compatibility.py --report "$PRIVATE_DIR/cli.json" --captures "$PRIVATE_DIR/cli-captures"
```

For pressure evidence, `python3 tests/integration/w1_terminal_pressure.py --describe-native` prints the installed operator sequence and record schema. Use an absolute `PRIVATE_DIR` outside the checkout owned by the current user with mode 0700, and fresh paths for records, bundles and reports. In each acceptance checkout, use the corresponding build and report pair below. Set `BUILD_RECORD_SHA256` from the independently retained producer completion line for that mode. The installed operator supplies same-run observations at the new `--native-evidence` path. [Pressure helper](../tests/integration/w1_terminal_pressure.py)

Bridge mode builds and runs the host and probe without app bundles.

```sh
python3 tests/integration/w1_terminal_pressure.py --controlled-build bridge \
  --build-record "$PRIVATE_DIR/bridge-build.json"
python3 tests/integration/w1_terminal_pressure.py --report "$PRIVATE_DIR/bridge-report.json" \
  --build-record "$PRIVATE_DIR/bridge-build.json" --build-record-sha256 "$BUILD_RECORD_SHA256"
```

Installed mode adds owner and victim debug bundles and same-run installed operator evidence.

```sh
python3 tests/integration/w1_terminal_pressure.py --controlled-build installed \
  --build-record "$PRIVATE_DIR/installed-build.json" \
  --owner-app "$PRIVATE_DIR/Owner.app" --victim-app "$PRIVATE_DIR/Victim.app"
python3 tests/integration/w1_terminal_pressure.py --report "$PRIVATE_DIR/installed-report.json" \
  --build-record "$PRIVATE_DIR/installed-build.json" --build-record-sha256 "$BUILD_RECORD_SHA256" \
  --owner-app "$PRIVATE_DIR/Owner.app" --victim-app "$PRIVATE_DIR/Victim.app" \
  --native-evidence "$PRIVATE_DIR/installed-operator.json"
```

The parser also supports a `--controlled-build paste` record for host, probe and an owner bundle. The `--paste` route requires the mode-matched record and digest, `--owner-app` and `--paste-native`. Its positive workload raises `ProvenanceHold`, so positive paste evidence stays on HOLD. `--test-paste-evidence` is absent. The follow-up retains the exact disposable sender route, safe reopen of its durable fixture, live artifact-bound workload, positive evidence consumer and false-positive fixtures. A stock refusal, test-sink bytes or tmux exit status cannot earn installed paste acceptance.

## Installed acceptance inventory

| Gate | Evidence owed |
| --- | --- |
| R1 | Native double submission, equal/concurrent and conflicting operations, crash and reply recovery, early exit, unknown outcomes and legacy continuity. |
| R2 | Private SQLite settings, fault handling, migration and rollback, retained operations and panes. |
| R3 | Native picker and service-side access, safe negative cases and both providers on internal and accessible KINGSTON projects. |
| R4 | Fenced owner resize, independent four-grid convergence and redraw, separate spectator readback and rejected spectator/stale requests, reconnect with no replay. |
| R5 | Startup and steady pressure, stalled-observer isolation, healthy progress, control/resize, redraw and two-session independence. |
| R6 | Ordered terminal protocol, both providers' short and multi-chunk normal and bracketed paste, paste safety and no replay, and remaining positive harness preparation. |
| R7 | Distinct provider CLI and native WebView workflows and menus, one tab per native create, rapid concurrent tab switching, presentation and separate restarts, provenance, and legacy and signed-device regressions. |

The verification report lists every canonical subcase and its owed witness. Native outcomes and prompt counts remain unknown. W1, P0 and pilot completion are held. [Full held case inventory](W1-VERIFICATION.md) · [GitHub issue #10](https://github.com/serhii-nochevnyi/remote-sessions/issues/10)

## Installed Mac workflow (W3)

Use a logged-in macOS desktop with qualified tmux 3.8, both provider CLIs, and their existing account, trust and approval settings. Open `/Applications/Remote Sessions.app` from Finder with ordinary login settings. Setup registers independent per-user host-agent and dedicated tmux services. On later launches, the app discovers those services. The host, dedicated tmux, both provider readiness rows, Session status and View control indicator show the current conditions. A closed tab detaches its View. Use history **Open** to attach to a verified existing Runtime, and request control explicitly when a View opens read-only. **Rename** changes the Session title. Confirmed **Stop** targets the selected Runtime and retains the Session in history.

### Prepare a disposable acceptance run

Use an isolated owned macOS account and disposable application installation. Keep private inputs and reports outside the checkout in an owned 0700 directory. Use 0600 for every raw record and observation file. Keep the candidate checkout clean, prepare the pinned Node and Cargo tools and use the locked dependencies. Save the producer digest printed by the builder independently of the private build record.

Make a disposable checkout at `f74d261751647634f2719df48e17bdab938a0158`, the reviewed schema-3 W1 host revision. From that checkout build the locked runtime and save its host binary path in the operator shell.

```sh
make build-runtime
W1_HOST="$PWD/target/debug/host-agent"
```

In a second disposable checkout, at the candidate revision, build the witness-enabled debug app for the original W1 leg. Keep this bundle and its symbols in place.

```sh
npm ci
RS_INSTALLED_VIEW_WITNESS=1 CARGO_PROFILE_DEV_DEBUG=2 \
  CARGO_PROFILE_DEV_SPLIT_DEBUGINFO=packed CARGO_PROFILE_DEV_STRIP=none \
  npm run tauri -- build --debug --bundles app -- --locked
W1_APP="$PWD/target/debug/bundle/macos/Remote Sessions.app"
W1_LAB_CHECKOUT="$PWD"
```

In the W3 checkout, build the installed app and retain matching symbols for both legs before launching either build.

```sh
umask 077
PRIVATE_DIR=$(mktemp -d)
npm ci
python3 scripts/build_installed_mac.py --build-record "$PRIVATE_DIR/w3-build.json" \
  --w1-debug-app "$W1_APP"
python3 tests/integration/w3_installed_mac.py --describe-native
```

The build-record invocation enables the native read witness and sets `CARGO_PROFILE_RELEASE_DEBUG=2`, `CARGO_PROFILE_RELEASE_SPLIT_DEBUGINFO=packed` and `CARGO_PROFILE_RELEASE_STRIP=none` for the installed app build. It checks each packaged Mach-O executable and its matching Cargo dSYM with `xcrun dwarfdump --uuid`. It retains the private DWARF files as `w3-build.json.app.dwarf` and `w3-build.json.w1.dwarf` beside the record. The producer digest covers both executable digests, Mach-O UUIDs and symbol artifact digests. Keep the record and sidecars together. The normal packaging command uses its existing release profile. [Cargo profile overrides](https://doc.rust-lang.org/stable/cargo/reference/environment-variables.html) · [Apple build UUID matching](https://developer.apple.com/documentation/technotes/tn3178-checking-for-and-resolving-build-uuid-problems)

From the candidate's disposable W1 checkout, stage the pinned host immediately before starting the lab. The lab copies this binary for both `catalog-init` and the W1 agent service. Leave the staged runtime in place without rebuilding it in this checkout. Launch the witness-enabled debug app through the same checkout's lab record.

```sh
cd "$W1_LAB_CHECKOUT"
install -m 755 "$W1_HOST" target/debug/host-agent
python3 scripts/desktop_lab.py up --w1
cp .cache/desktop-lab-w1.json "$PRIVATE_DIR/w1-source.json"
chmod 600 "$PRIVATE_DIR/w1-source.json"
python3 scripts/desktop_lab.py run --w1
```

Use the byte-for-byte private copy of the original lab record for both enrollment and every collector request that takes `w1_source`. Keep the lab's own record for launching and teardown. Run the collector from the W3 checkout.

Install the reported bundle at `/Applications/Remote Sessions.app` in the disposable environment. Preserve the built bundle bytes and modes. Finish installation before launch. The intake checks that the installed app executable and staged helper have not changed since their observed processes started. The intake checks the running executable's bundle ID `dev.remotesessions.app`, bundled `Contents/Resources/host-agent`, the installed service copy and running helper, launchd labels `dev.remotesessions.app.host-agent` and `dev.remotesessions.app.tmux`, and the account's `~/Library/Application Support/dev.remotesessions.app/run` with mode 0700 and a resolved path length of at most 80 bytes. A new build needs a new build record and run.

Check the installed bundle against the retained build record before starting
the lifecycle. The preflight reads the bundle and the private record. It leaves
the installation and launchd services untouched. Exit 0 confirms the artifact
match only. Exit 2 holds the run.

```sh
python3 tests/integration/w3_installed_mac.py --check-installation \
  --build-record "$PRIVATE_DIR/w3-build.json" \
  --build-record-sha256 "$W3_BUILD_RECORD_SHA256"
```

### Capture and grade one lifecycle

Set `W3_BUILD_RECORD_SHA256` to the independently retained producer digest and start one collector in an interactive terminal. Keep it running through the entire lifecycle. The observations path can be created as the run proceeds. Use a fresh report path.

```sh
python3 tests/integration/w3_installed_mac.py --collect-run \
  --build-record "$PRIVATE_DIR/w3-build.json" \
  --build-record-sha256 "$W3_BUILD_RECORD_SHA256" \
  --observations "$PRIVATE_DIR/w3-observations.json" \
  --report "$PRIVATE_DIR/w3-report.json"
```

The collector authenticates the build record, prints a fresh collector run ID and prompts for each event on stderr. Follow the exact event order in `--describe-native`. At each prompt, perform that step and enter one JSON object followed by Enter. Wait for the next prompt before changing the app or services. For `w1_launch`, use the JSON below with your actual absolute paths.

```json
{"event":"w1_launch","w1_source":"/private/path/w1-source.json","terminal_status":"/private/path/w1_launch-status.json"}
```

Use the same `w1_source` path at `w1_launch` through `w1_resumed` and at `repair_unavailable` and `repair`. Use a `terminal_status` path for each selected View event, including `before_quit`. For events with neither input, enter just the event, for example `{"event":"natural_exit"}`. Keep the status files private and follow the schema in `--describe-native`. Each holds the expected selection, app and client identities and app executable digest. For W1 Open, restoration and fresh control also record the settled read's control metadata. For the pre-quit snapshot record the saved order and selection from the same app's `remote-sessions.presentation` preference. Keep the selected View and its control state stable during each capture.

1. In the W1 app, create one actual Claude Code or Codex Session and capture `w1_launch` with its settled managed launch and live View. The legacy fixture seeded by the lab is separate from this provider Session. Privately record the original agent's PID, process birth and executable from the lab's launchd job for the later refusal step. Continue to Finder Setup only after the capture succeeds. The collector reads the original private `catalog.sqlite3` in read-only mode and records its schema and byte digest. A confirmed incompatible schema is FAIL. An unavailable schema or digest is HOLD. Quit W1 normally and leave its catalog, agent and dedicated tmux running.
2. Open the installed W3 app from Finder without `RS_STATE_DIR` or `RS_TMUX_BIN`. Run Setup, enroll the same original record from the **Sessions** menu, capture `setup`, then quit and relaunch normally. Capture `w1_before_open` before using history **Open**. Capture the same W1 operation, Session, Runtime, tmux pane and running process with a fresh read-only View. If requesting control, verify the grant came from the original host. Close the View. Recheck the original W1 agent's PID, birth and executable before suspending it. Keep a cleanup trap in the operator shell that verifies the same identity before resuming the agent. Capture the unavailable history and refusal, then resume and capture that exact instance. The collector compares the original schema and catalog bytes through enrollment, relaunch, Open, refusal and resume.
3. Create a Claude Code Session and capture its View while selected. Create a Codex Session in a different approved workspace and capture its View after Claude Code detaches. Use interaction that submits no model requests. Close and reopen one tab, capture its replacement and keep it selected. Before quitting normally, take one snapshot containing the saved tab order and selected Session, both original Runtime identities, the managed launch set and the single live selected View. Record each provider’s last verified View ID from its selected capture. In the next Finder launch, verify order, selection and selected-only read-only attachment and request fresh control. Close the restored tabs. Choose **Open** from the durable history row for Claude Code and then for Codex. Capture each original Session/Runtime pair, the replacement View and the unchanged managed launch records.
4. At `Next event: repair_unavailable`, submit the request with its `w1_source` path while the agent is reachable. The collector verifies the loaded registration, PID, process birth and instance immediately before printing `Repair observation armed`. Wait for that message, then click **Repair** once within the 30-second window. Keep the app and both tmux services running. The collector reads catalog custody between two probes that confirm the agent is unavailable. Missing identity evidence or a missed bracket is HOLD. Verified turnover of the armed agent before the second outage probe is FAIL. After the `repair` prompt and successful recovery, submit that event with the same `w1_source` path. The recovered agent must have the armed registration and a new process birth and instance. The collector also checks the original app PID and process birth, both tmux generations and both managed Runtimes. A verified app process change during agent-only Repair is FAIL.
5. Rename one W3 Session, verify its title after relaunch, and Stop its exact Runtime. Verify the other Runtime is still live, exit it normally and confirm that both history rows persist.

For every selected capture the collector starts system LLDB and verifies the live app's build and birth against its packaged executable and retained symbols. A hardware breakpoint at the native read marker samples the live registry entry. The collector confirms the attached tmux client's birth and parentage and the same target on the original host. W1 Open and relaunch require read-only native control. Fresh control requires a settled native grid acknowledgement and a current restored writer lease for that View. The committed and acknowledged grids must contain matching columns (`size.cols`), rows (`size.rows`) and `revision` across TerminalStatus and the native registry. Missing geometry or an incomplete acknowledgement is HOLD. A complete mismatch is FAIL. The collector matches the acknowledgement and registry lease to the same View, Runtime, resize epoch and renderer incarnation. The verified original installed agent must echo the exact View, Runtime and epoch in its typed ownership observation and confirm it still holds the lease. The collector completes corroboration within the sampled lease lifetime. A released or expired lease can leave the grid unchanged and still fail the ownership check. The separately pinned W1 reader continues to use TerminalStatus. Both capture and intake enforce the control state required for each event.

The breakpoint has a four-second observation window and LLDB detaches with the app resuming before the host check. The collector bounds the LLDB subprocess to 15 seconds. Missing symbols, denied attach, failed detach, an unavailable native read or missing acknowledgement leave the capture on HOLD. Missing original-host ownership evidence leaves the capture on HOLD. Complete wrong-build, registration, grid or lease evidence returns FAIL. If macOS denies debugger access under the existing developer permissions, retain HOLD. Keep raw debugger output, terminal bytes, lease tokens and credentials out of evidence. Run `make check-native` on the assembled Mac candidate. [LLDB process API](https://lldb.llvm.org/python_api/lldb.SBProcess.html)

The capture checks the private tmux socket’s OS peer against the server PID and qualified executable. For W1, use the original source record and launch path for enrollment and capture. The collector resolves the launch path for OS executable comparison and checks that the resolution, peer and server generation remain stable while sampling. Keep the same W3 server running from Setup through natural exit. The managed operation digest must remain equal to the pre-quit baseline at every subsequent capture, including the Repair outage and the final two exits. Capture both durable history Opens in the Finder-launched app process observed at the tab restoration step. The verified installed agent must retain its PID, process birth and instance across the ordinary relaunches from Setup through W1 Open, from the pre-quit capture through restored tabs and History Open, and from Rename through title verification. Explicit Repair must show a new agent birth and instance while preserving the dedicated tmux and both original History rows.

Before grading W1 continuity or either W3 History Open as zero additional starts, the collector reconciles every live managed inventory claim from each reachable agent against its own catalog's exact operation, Session, Runtime and workspace and the dedicated tmux pane proof. An unmatched claim without independent proof is HOLD. A live, independently verified managed pane with no matching launch record is FAIL. During the W1 refusal the original agent is suspended. The collector checks its catalog bytes and absence of attached clients and reconciles that agent's live inventory again after resume.

Record the GUI expectations in the private `w3-observations.json` as you go. Use the build record's `run_id` and independently retained `producer_sha256`, plus an `events` object with the fields listed in `--describe-native`. After the `natural_exit` capture, finish saving the 0600 file and close the collector's stdin with Control-D on an empty line. Keep the app and services live. The collector reads the expectations once, evaluates its in-memory captures and takes an independent live `natural_exit` sample. Typed History must confirm the stopped Runtime and preserve the non-nil Stop mutation ID with the exact renamed Session and Runtime in the Stop, final and independent live captures. The peer must retain its own confirmed-exited History row with no Stop operation. PASS requires the independent sample to match the final captured state. Standalone `--capture-native` outputs are diagnostic only.

The collector returns 0 for PASS, 1 for a conclusive mismatch and 2 for HOLD when prerequisites or collector-owned evidence are unavailable. If interrupted, restore any suspended lab agent and return the disposable environment to its initial state. Start again at `w1_launch` with a fresh report path. A terminated process without a report leaves acceptance on HOLD. Publish the matching outcome and redacted lifecycle/build evidence together. Keep project paths, raw terminal or inspector contents, credentials and build outputs private. Use a disposable checkout for `make check-runtime`, since that target writes its report at `docs/P0-RUNTIME-EVIDENCE.json`. The W1 preference `record` and `w1_create_v2_migration_rolls_back_and_preserves_populated_operations` exercise stored-data compatibility in disposable state separately. Installed Mac acceptance remains HOLD pending independent evidence from the exact build on a logged-in Mac. Synthetic fixtures verify grading behavior. Track W1 installed and W2 physical-device acceptance separately. [W3 verification](W3-MAC-VERIFICATION.md)
