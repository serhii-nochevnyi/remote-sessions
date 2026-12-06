import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import type { TestContext } from "node:test";
import xterm from "@xterm/xterm";
import { localClient, parseChunk, parseInventory, readSessionHistory, TerminalDelivery, TerminalViewScope } from "./local-client.ts";
import type { CreateStatus, DesktopSessionHistoryRow, Inventory, LocalCreate, RuntimeInfo, SessionHistoryRow, TerminalScope, TerminalStatus } from "./local-client.ts";
import { PresentationStore, savedTab } from "./presentation-preferences.ts";
import type { CreateExposure } from "./presentation-preferences.ts";
import { acceptMountedRenderer, acknowledgeInitialTerminalGrid, adoptCurrentTerminal, attachCurrentTerminal, beginRestoredControl, beginTerminalReconnect, cancelTerminalReconnect,
  canRestoreTerminalFocus, closeView, confirmMountedWriter, demoSessions, focusAfterClose, explicitClosedReconnect,
  explicitTerminalOpen, historyRuntime, historyWorkspaceGroups, inventoryOpen, makeRefusedWriterReconnect, mountedControlAttempt, mountedObserverReadiness, mountedTerminal, mountedTerminalEffect, mountedTerminalEntry, moveView, openView, parseScaffoldStatus,
  confirmTerminalStop, refreshTerminalRecord, restoredTerminalPanel, restoreFullscreenExitFocus, runMountedTerminalStream, selectW1History, tabKey, tabStop, terminalHistoryRow, terminalPanel, terminalProofOnly,
  terminalStreamAccess, TerminalAttachmentIdentityError, updateMountedStream, updateTerminalRecord, verifiedLabSavedTab, verifiedSavedTab,
  w1HistoryInventory, withRestoredControl } from "./session-state.ts";
import type { ActiveTerminalEffect, AttachmentMode, BoundTerminal, MountedTerminal, RestoredControl, SessionViews, TerminalBindingState, TerminalRecord, W1HistoryIntent } from "./session-state.ts";
import { mountedResize, OrderedGeometry, sameTerminal } from "./terminal-geometry.ts";
import { bindTerminalProtocol } from "./terminal-protocol.ts";

test("closing every view preserves the session catalog and allows reopening", () => {
  const catalogBefore = structuredClone(demoSessions);
  let views = { open: demoSessions.map(s => s.id), active: "claude-auth" as string | null };
  for (const session of demoSessions) {
    const next = closeView(views, session.id);
    views = { open: [...next.open], active: next.active };
  }
  assert.equal(views.active, null);
  assert.equal(views.open.length, 0);
  assert.deepEqual(demoSessions, catalogBefore);
  assert.deepEqual(openView(views, "codex-tests"), { open: ["codex-tests"], active: "codex-tests" });
});

test("selecting an existing view does not duplicate it or accept an unknown session", () => {
  const views = { open: ["claude-auth"], active: "claude-auth" };
  assert.deepEqual(openView(views, "claude-auth"), views);
  assert.deepEqual(openView(views, "unknown"), views);
  assert.equal(closeView({ open: ["claude-auth", "codex-tests"], active: "claude-auth" }, "codex-tests").active, "claude-auth");
});

const threeTabs = { open: ["A", "B", "C"], active: "B" };

test("arrows wrap and Home and End move roving focus without selecting a tab", () => {
  assert.equal(tabStop(threeTabs, null), "B");
  assert.equal(tabStop({ ...threeTabs, active: null }, null), "A");
  assert.deepEqual(tabKey(threeTabs, "A", "ArrowLeft"), { action: "focus", id: "C" });
  assert.deepEqual(tabKey(threeTabs, "C", "ArrowRight"), { action: "focus", id: "A" });
  assert.deepEqual(tabKey(threeTabs, "B", "Home"), { action: "focus", id: "A" });
  const target = tabKey(threeTabs, "B", "End");
  assert.deepEqual(target, { action: "focus", id: "C" });
  assert.equal(tabStop(threeTabs, target?.id ?? null), "C");
  assert.equal(threeTabs.active, "B");
  for (const key of ["Enter", " "]) {
    const activation = tabKey(threeTabs, "C", key);
    assert.ok(activation);
    assert.equal(activation.action, "activate");
    assert.equal(openView(threeTabs, activation.id, threeTabs.open).active, "C");
  }
  assert.equal(tabKey(threeTabs, "B", "ArrowDown"), undefined);
  assert.equal(tabKey(threeTabs, "removed", "End"), undefined);
});

test("adjacent reorder preserves active and focused identities and rejects edge moves", () => {
  const moved = moveView(moveView(threeTabs, "C", -1), "C", -1);
  assert.deepEqual(moved, { open: ["C", "A", "B"], active: "B" });
  assert.equal(tabStop(moved, "C"), "C");
  assert.equal(tabStop(moved, "A"), "A");
  assert.equal(moveView(moved, "C", -1), moved);
  assert.equal(moveView(moved, "B", 1), moved);
  assert.equal(moveView(moved, "removed", 1), moved);
  assert.deepEqual(moveView(moved, "C", 1), { open: ["A", "C", "B"], active: "B" });
});

test("closing a tab falls back to its next neighbor, then its previous one", () => {
  assert.deepEqual(closeView(threeTabs, "A"), { open: ["B", "C"], active: "B" });
  assert.equal(focusAfterClose(threeTabs, "A", "C"), "C");
  assert.equal(focusAfterClose(threeTabs, "A", "A"), "B");
  const closed = closeView(threeTabs, "B");
  assert.deepEqual(closed, { open: ["A", "C"], active: "C" });
  assert.equal(tabStop(closed, focusAfterClose(threeTabs, "B", "A")), "A");
  assert.equal(focusAfterClose(threeTabs, "C", "C"), "B");
  assert.equal(closeView(closed, "C").active, "A");
  const last = { open: ["C"], active: "C" };
  assert.equal(tabStop(closeView(last, "C"), focusAfterClose(last, "C", "C")), null);
  assert.equal(closeView(last, "removed"), last);
});

test("fullscreen exit restores focus only to the current mounted terminal", () => {
  const textarea = { isConnected: true };
  const captured = { runtimeId: "A", epoch: 12, textarea };

  assert.equal(canRestoreTerminalFocus(captured, { ...captured }, true), true);
  assert.equal(canRestoreTerminalFocus(captured, captured, false), false);
  assert.equal(canRestoreTerminalFocus(captured, null, true), false);
  assert.equal(canRestoreTerminalFocus(captured, { ...captured, runtimeId: "B" }, true), false);
  assert.equal(canRestoreTerminalFocus(captured, { ...captured, epoch: 13 }, true), false);
  assert.equal(canRestoreTerminalFocus(captured, { ...captured, textarea: { isConnected: true } }, true), false);
  textarea.isConnected = false;
  assert.equal(canRestoreTerminalFocus(captured, captured, true), false);
});

test("fullscreen exit hands keyboard focus to the newer dialog target after native focus", async () => {
  const order: string[] = [];
  const terminal = { focus: () => assert.fail("old terminal received focus") };
  const dialog = { focus: (options?: FocusOptions) => {
    assert.deepEqual(options, { preventScroll: true });
    order.push("dialog");
  } };
  let current: Pick<HTMLElement, "focus"> = terminal;
  const settle = () => restoreFullscreenExitFocus(() => current, async () => {
    order.push("webview");
    return true;
  }, () => true);
  current = dialog;
  await settle();
  assert.deepEqual(order, ["webview", "dialog"]);
});

test("fullscreen exit skips DOM focus when the target or window changes during native focus", async () => {
  const stale = { focus: () => assert.fail("stale target received focus") };
  const newer = { focus: () => assert.fail("newer target was changed by the older handoff") };
  let current: Pick<HTMLElement, "focus"> | null = stale;
  await restoreFullscreenExitFocus(() => current, async () => {
    current = newer;
    return true;
  }, () => true);
  current = stale;
  await restoreFullscreenExitFocus(() => current, async () => {
    current = null;
    return true;
  }, () => true);
  await restoreFullscreenExitFocus(() => stale, async () => false, () => true);
  await restoreFullscreenExitFocus(() => stale, async () => true, () => false);
  await restoreFullscreenExitFocus(() => null, async () => assert.fail("native focus without a target"), () => true);
});

test("native boundary validates the shared status fixture and fails closed", () => {
  const fixture: unknown = JSON.parse(readFileSync(new URL("../../../protocol/fixtures/scaffold-status.json", import.meta.url), "utf8"));
  assert.equal(parseScaffoldStatus(fixture).stage, "scaffold");
  for (const bad of [null, {}, { protocolVersion: 2, appVersion: "0.1.0", stage: "scaffold", capabilities: [] }, { protocolVersion: 1, appVersion: "0.1.0", stage: "scaffold", capabilities: ["remote-exec"] }]) {
    assert.throws(() => parseScaffoldStatus(bad));
  }
});

const runtime: RuntimeInfo = {
  runtime_id: "A", session_id: "S", pane_pid: 42, pane_id: "%2", operation_id: "op", workspace_id: "workspace",
  origin: "managed", exited: false, command: "codex", width: 80, height: 24,
};
const terminal: TerminalScope = { view_id: "view", agent_epoch: "agent", target: {
  runtime_id: "A", generation: "engine", session: "$0", window: "@1", pane: "%2", pid: 42, process_start: 123,
} };
const expected = { operationId: "op", sessionId: "S" };
const bound: BoundTerminal = { identity: { ...expected, agentPid: 12, workspaceId: "workspace" }, terminal, mountKey: "A:12" };
const inventory = (entry: RuntimeInfo = runtime, agent_pid = 12) => ({ agent_pid, runtimes: [entry] });
const fallback: RuntimeInfo = { ...runtime, origin: "unverified", workspace_id: null, operation_id: null };
const size = { cols: 80, rows: 24 };
function fixtureAttachment(viewId: string, scope = terminal, epoch: TerminalStatus["epoch"] = null) {
  const status: TerminalStatus = {
    terminal: { ...scope, view_id: viewId }, epoch, committed: { size, revision: 0, intent: null },
    provider: null, observation: "unavailable",
  };
  return { ...size, view_id: viewId, status };
}
function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (error: Error) => void;
  const promise = new Promise<T>((done, fail) => { resolve = done; reject = fail; });
  return { promise, resolve, reject };
}

test("only the verified pane can keep a mounted view during metadata loss and restoration", () => {
  const live = mountedTerminal("A", inventory(), expected, bound, false);
  const pending = mountedTerminal("A", inventory(fallback), expected, null, false);
  const observing = mountedTerminal("A", inventory(fallback), expected, bound, false);
  const restored = mountedTerminal("A", inventory(), expected, bound, false);
  const omitted = mountedTerminal("A", { agent_pid: 12, runtimes: [] }, expected, bound, false);
  assert.equal(omitted.key, live.key);
  assert.equal(terminalStreamAccess(omitted, bound, "ordinary", true), "retaining");
  assert.equal(omitted.intent, undefined);
  assert.equal(live.mode, "live");
  assert.equal(pending.mode, "pending");
  assert.equal(observing.mode, "observe");
  assert.equal(observing.observation, bound);
  assert.equal(observing.intent, undefined);
  assert.equal(terminalStreamAccess(observing, bound, "ordinary", true), "observing");
  assert.equal(mountedTerminalEffect(observing, { mode: "ordinary", agent: 12 }, true).mode, undefined);
  assert.equal(mountedTerminalEffect(observing, { mode: "ordinary", agent: 12, binding: { ...bound } }, true).mode, undefined);
  assert.equal(restored.mode, "live");
  assert.ok(live.key);
  assert.deepEqual([pending.key, observing.key, restored.key], [undefined, live.key, live.key]);
  assert.equal(mountedTerminal("A", null, expected, bound, false).key, live.key);
  for (const replaced of [
    inventory({ ...fallback, pane_pid: 43 }), inventory({ ...fallback, pane_id: "%3" }),
    inventory({ ...fallback, session_id: "another" }), inventory({ ...runtime, operation_id: "another" }),
  ]) {
    assert.equal(mountedTerminal("A", replaced, expected, bound, false).mode, "missing");
  }
  assert.equal(mountedTerminal("A", inventory(runtime, 13), expected, bound, false).mode, "rollover");
  assert.equal(mountedTerminal("A", inventory(fallback, 13), expected, bound, false).mode, "pending");
  assert.equal(mountedTerminal("A", inventory(fallback), expected, bound, true).key, undefined);
  assert.notEqual(mountedTerminal("A", inventory(runtime, 13), expected, null, false).key, live.key);
});

test("sidebar open and saved restore admit corroborated legacy during another unknown create", () => {
  const legacy: RuntimeInfo = { ...runtime, runtime_id: "legacy", origin: "legacy", workspace_id: null, operation_id: null };
  const unknown: LocalCreate = { reference: "pending", workspace_id: "workspace", profile: "codex", presented: false,
    disposition: { result: "unknown", issue: null } };
  const status: CreateStatus = { operations: [unknown], issue: null };
  const completed: LocalCreate = { ...unknown, reference: "known",
    disposition: { result: "launched", runtime, current: "live", readiness: "unobserved" } };
  const closed: CreateExposure = { ...expected, runtimeId: runtime.runtime_id, operationId: "op",
    reference: completed.reference, state: "closed" };
  for (const source of ["saved", "user"] as const) {
    assert.equal(inventoryOpen(status, legacy, undefined, source), "inventory");
    assert.equal(inventoryOpen(null, legacy, undefined, source), "inventory");
    assert.equal(inventoryOpen(status, fallback, undefined, source), "blocked");
    assert.equal(inventoryOpen(status, runtime, undefined, source), "blocked");
    assert.equal(inventoryOpen(null, runtime, undefined, source), "blocked");
    assert.equal(inventoryOpen(status, { ...runtime, workspace_id: "unrelated" }, undefined, source), "inventory");
    assert.equal(inventoryOpen({ operations: [completed], issue: null }, runtime, undefined, source), completed);
    assert.equal(inventoryOpen({ operations: [completed], issue: null }, { ...runtime, pane_pid: 43 }, undefined, source), "blocked");
    assert.equal(inventoryOpen({ operations: [completed], issue: null }, runtime, closed, source),
      source === "saved" ? "blocked" : completed);
  }
});

test("reattachment guards reject replacement, revoked eligibility and closed views before output", async () => {
  let current: Inventory = inventory();
  let active = true;
  let closed = false;
  let next = fixtureAttachment("fresh");
  const entered: string[] = [];
  const detached: string[] = [];
  let attachReply = async () => next;
  const client: Pick<typeof localClient, "attach" | "detach" | "inventory"> = {
    async inventory() { return current; },
    attach(id) { entered.push(id); return attachReply(); },
    async detach(view) { detached.push(view); },
  };
  const intent = () => mountedTerminal("A", current, expected, bound, closed).intent;
  const start = (mode: AttachmentMode, wait = Promise.resolve()) =>
    attachCurrentTerminal("A", bound, mode, intent, () => mode === "ordinary", () => active, wait, client);
  const replacements = [
    { ...terminal, agent_epoch: "replacement" }, { ...terminal, target: { ...terminal.target, generation: "replacement" } },
    { ...terminal, target: { ...terminal.target, session: "$1" } }, { ...terminal, target: { ...terminal.target, window: "@2" } },
    { ...terminal, target: { ...terminal.target, pane: "%3" } }, { ...terminal, target: { ...terminal.target, pid: 43 } },
    { ...terminal, target: { ...terminal.target, process_start: 124 } },
  ];
  for (const mode of ["observer", "ordinary"] as const) {
    for (const replacement of replacements) {
      next = fixtureAttachment("replacement", replacement);
      await assert.rejects(start(mode), /Terminal attachment identity changed/);
      assert.equal(detached[detached.length - 1], "replacement");
    }
  }
  const count = entered.length;
  current = inventory(fallback);
  assert.equal(await start("observer"), undefined);
  assert.equal(await start("ordinary"), undefined);
  assert.equal(entered.length, count);
  current = inventory(runtime, 13);
  assert.equal(await start("ordinary"), undefined);
  assert.equal(entered.length, count);

  current = inventory();
  const retiring = deferred<void>();
  const wait = start("ordinary", retiring.promise);
  closed = true;
  retiring.resolve();
  assert.equal(await wait, undefined);
  assert.equal(entered.length, count);
  closed = false;

  const enteredNative = deferred<void>();
  const reply = deferred<ReturnType<typeof fixtureAttachment>>();
  attachReply = () => { enteredNative.resolve(); return reply.promise; };
  const attaching = start("ordinary");
  await enteredNative.promise;
  current = inventory(fallback);
  reply.resolve(fixtureAttachment("revoked"));
  assert.equal(await attaching, undefined);
  assert.equal(detached[detached.length - 1], "revoked");
  active = false;
  assert.equal(await start("observer"), undefined);
  assert.equal(entered.length, count + 1);
});

const fixtureId = (number: number) => `10000000-0000-4000-8000-${String(number).padStart(12, "0")}`;
const nativeRuntime: RuntimeInfo = {
  ...runtime, runtime_id: fixtureId(1), session_id: fixtureId(2), workspace_id: fixtureId(3), operation_id: fixtureId(4),
};
const nativeTarget = { ...terminal.target, runtime_id: nativeRuntime.runtime_id, generation: fixtureId(5) };
const nativeAgent = fixtureId(6);
const restartedAgent = fixtureId(7);
const firstView = fixtureId(8);
const observedView = fixtureId(9);
const finalView = fixtureId(10);
const nativeIncarnation = fixtureId(11);
const newIncarnation = fixtureId(12);
const nativeOwner = fixtureId(13);
const secondTab = fixtureId(14);
const createdRef = fixtureId(15);
const runtimeId = nativeRuntime.runtime_id;
const nativeAttachment = (view: string, agent = nativeAgent, target = nativeTarget) =>
  fixtureAttachment(view, { view_id: view, agent_epoch: agent, target });
const nativeData = (data: number[], sample?: ReturnType<typeof nativeAttachment>, incarnation = nativeIncarnation, owner = nativeOwner) => ({
  data, closed: false, writable: sample !== undefined, geometry: null,
  status: sample ? { ...sample.status, epoch: { agent: sample.status.terminal.agent_epoch, owner } } : null,
  ...(sample ? { paste_incarnation: incarnation } : {}),
});
const nativeClosure = (closure: object) => ({ data: [], closed: true, writable: false, status: null, geometry: null, closure });

function mountedNativeFixture(t: TestContext, row = nativeRuntime, historyContext?: {
  store?: PresentationStore; history: Map<string, SessionHistoryRow>;
}) {
  const store = historyContext?.store;
  const history = historyContext?.history;
  let w1: W1HistoryIntent | undefined;
  let latest: Inventory | null = null;
  let replyInventory = inventory(row);
  let views: SessionViews = store?.current.views ?? { open: [runtimeId, secondTab], active: runtimeId };
  let record: TerminalRecord | undefined;
  let selection = 0;
  let control: RestoredControl | undefined;
  let ready = true;
  let pendingAdmission: ReturnType<typeof mountedControlAttempt> | undefined;
  let retained: { binding: BoundTerminal; dispose: () => void } | undefined;
  let attemptScope: TerminalViewScope | undefined;
  let activeEffect: ActiveTerminalEffect | undefined;
  let mountedReadiness: ReturnType<typeof mountedObserverReadiness> | undefined;
  let syncMountedEffect: (() => void) | undefined;
  let detached = Promise.resolve();
  const identity = { sessionId: row.session_id, operationId: row.operation_id ?? null };
  const calls: { command: string; args: unknown }[] = [];
  const steps = new Map<string, ((args: unknown) => Promise<unknown>)[]>();
  const cleanup: (() => Promise<void>)[] = [];
  const delivery = new TerminalDelivery();
  const counts = (command: string) => calls.filter(call => call.command === command).map(call => call.args);
  const original = Object.getOwnPropertyDescriptor(globalThis, "window");
  Object.defineProperty(globalThis, "window", {
    configurable: true,
    value: { __TAURI_INTERNALS__: {
      async invoke(command: string, args: unknown) {
        calls.push({ command, args });
        if (command === "terminal_attach" && latest?.runtimes.some(row => row.origin === "unverified")) {
          throw Error("Attachment not authorized");
        }
        const step = steps.get(command)?.shift();
        if (step) return step(args);
        if (command === "local_inventory") return replyInventory;
        if (command === "local_session_product" && history) {
          return { result: "history", rows: [...history.values()].map(nativeHistoryRow), next_cursor: null };
        }
        if (command === "terminal_detach" || command === "terminal_confirm_writer") return;
        assert.fail(`unexpected native invoke ${command}`);
      },
    } },
  });
  t.after(async () => {
    try {
      for (const close of cleanup.reverse()) await close();
    } finally {
      if (original) Object.defineProperty(globalThis, "window", original);
      else Reflect.deleteProperty(globalThis, "window");
    }
  });
  function park(command: string) {
    const entered = deferred<unknown>();
    const reply = deferred<unknown>();
    const queue = steps.get(command) ?? [];
    queue.push(args => { entered.resolve(args); return reply.promise; });
    steps.set(command, queue);
    return { entered: entered.promise, resolve: reply.resolve, reject: reply.reject };
  }
  const binding = () => record?.binding ?? null;
  const verified = () => store && verifiedSavedTab(savedTab(store.current, runtimeId),
    history ?? null, latest, store.exposure(runtimeId));
  const panelFor = () => store
    ? restoredTerminalPanel(views, savedTab(store.current, runtimeId), verified(), record, selection, latest, ready)
    : terminalPanel(views, runtimeId, w1 ? w1HistoryInventory(history?.get(w1.sessionId), w1) : latest,
      w1 ?? identity, record, false, selection, ready, w1);
  const selected = () => withRestoredControl(panelFor(), control);
  const controlRequest = () => !pendingAdmission && !control && beginRestoredControl(panelFor(), mountedReadiness, delivery.mayRestore);
  const entry = () => mountedTerminalEntry(selected(), retained?.binding, delivery.mayRestore);
  function clearRetained() {
    retained?.dispose();
    retained = undefined;
  }
  function changeSelection() {
    selection++;
    mountedReadiness?.clear();
    control = undefined;
    record = cancelTerminalReconnect(record);
  }
  async function publish(row: RuntimeInfo | null, pid = 12) {
    replyInventory = row ? inventory(row, pid) : { agent_pid: pid, runtimes: [] };
    latest = parseInventory(replyInventory);
    const match = verified();
    if (match) store?.remember(match.runtime);
    if (record) record = refreshTerminalRecord(record, latest);
    if (!selected().key) clearRetained();
    return selected();
  }
  async function connect(expectedMode?: AttachmentMode, request?: RestoredControl) {
    const panel = request ? withRestoredControl(panelFor(), request) : selected();
    const { mode, agent } = mountedTerminalEffect(panel, activeEffect, delivery.mayRestore);
    if (!mode || agent === undefined || (!request && entry() !== mode)) return;
    if (expectedMode) assert.equal(mode, expectedMode);
    const effect: ActiveTerminalEffect = { mode, agent };
    let ownsRenderer = !request;
    if (ownsRenderer) activeEffect = effect;
    const originalScope = attemptScope;
    const previous = binding();
    const started = record?.attempt ?? 0;
    const generation = selection;
    const upgrade = panel.intent?.controlFrom;
    const retainedAtEntry = retained;
    const current = (expected: BoundTerminal | null = accepted ?? previous): MountedTerminal =>
      (record?.attempt ?? 0) === started && binding() === (ownsRenderer ? expected : previous) &&
        (selection === generation || selected().mode === "draining")
        ? request ? withRestoredControl(panelFor(), request) : selected() : { mode: "missing" };
    function updateBinding(next: BoundTerminal, state: TerminalBindingState | "rendered", prior: BoundTerminal | null) {
      if (!views.open.includes(runtimeId)) return false;
      const updated = updateTerminalRecord(record, current(prior), next, state, prior, started, selection);
      if (!updated) return false;
      record = updated;
      if (!selected().key) clearRetained();
      return true;
    }
    let accepted: BoundTerminal | undefined;
    let proofOnly = false;
    let rendererOpened = false;
    let readiness: ReturnType<typeof mountedObserverReadiness> | undefined;
    let replacement = false;
    let keepRenderer = false;
    let confirmation: ReturnType<typeof confirmMountedWriter> | undefined;
    const detachments: Promise<void>[] = [];
    const displayed = new xterm.Terminal({ ...size, allowProposedApi: true, disableStdin: true });
    let layoutScheduled = false;
    const frames: number[][] = [];
    const failures: unknown[] = [];
    let closed = 0;
    let eof = 0;
    let disposals = 0;
    let detachmentFailure: "stream_closed" | undefined;
    let beforeRender: (() => Promise<void>) | undefined;
    let beforeConsume: (() => Promise<void>) | undefined;
    const dispose = () => {
      if (disposals) return;
      disposals++;
      protocol.dispose();
      displayed.dispose();
    };
    const access = (): ReturnType<typeof terminalStreamAccess> => accepted && (ownsRenderer || admission?.check())
      ? terminalStreamAccess(current(), accepted, mode, delivery.mayRestore || accepted.restoredControl === true) : "stale";
    let routing: OrderedGeometry | undefined;
    const resize = mountedResize({
      owns: terminal => accepted !== undefined && sameTerminal(accepted.terminal, terminal) &&
        scope.owns(terminal.view_id) && access() !== "stale",
      canWrite: () => scope.canWrite,
      ordered: () => routing,
      invoke: localClient.resize,
      scheduleLayout: () => { layoutScheduled = true; },
      cancelLayout: () => { layoutScheduled = false; },
      settled() {},
    });
    const scope = new TerminalViewScope({
      input: (viewId, data, incarnation) => localClient.input({ viewId, data, incarnation }),
      inputEligible: () => rendererOpened && mode === "ordinary" && access() === "attached",
      inputFailure: error => failures.push(error),
      paste: { stage: localClient.pasteStage, commit: localClient.pasteCommit, ack: localClient.pasteAck, changed() {} },
      reconnect: error => failures.push(error),
      retire(view) {
        confirmation?.stop();
        readiness?.clear();
        if (mountedReadiness === readiness) mountedReadiness = undefined;
        resize.close();
        protocol.pauseInput();
        if (view) {
          const pending = localClient.detach(view, detachmentFailure);
          if (ownsRenderer) detached = pending;
          detachments.push(pending);
        }
        if (!eof && !keepRenderer) {
          if (activeEffect === effect) activeEffect = undefined;
          if (ownsRenderer && !proofOnly) {
            if (accepted) updateBinding(accepted, replacement ? "changed" : current().mode === "draining" ? "ended"
              : confirmation?.refused && !upgrade ? "view-closed" : "retired", accepted);
            else if (previous && retainedAtEntry) updateBinding(previous, replacement ? "changed" : "view-closed", previous);
          }
          dispose();
        }
        if (upgrade && control?.observer === upgrade) control = undefined;
        admission?.cancel();
      },
    }, delivery);
    const admission = request && mountedControlAttempt(request, panelFor, () => delivery.mayRestore, admitted => {
      pendingAdmission = undefined;
      if (!admitted) scope.retire();
    });
    if (admission) {
      pendingAdmission = admission;
      mountedReadiness?.clear();
    } else attemptScope = scope;
    const protocol = bindTerminalProtocol(displayed, bytes => { void scope.send(bytes); });
    cleanup.push(async () => {
      scope.retire();
      dispose();
      await Promise.all(detachments);
    });
    let candidate: Awaited<ReturnType<typeof adoptCurrentTerminal>>;
    try {
      candidate = await adoptCurrentTerminal(runtimeId, previous, mode,
        expected => admission && !admission.check() ? { mode: "missing" } : current(expected),
        () => delivery.mayRestore, scope, next => {
        if (request) {
          accepted = next;
          return true;
        }
        proofOnly = terminalProofOnly(current(), mode, delivery.mayRestore);
        if (!updateBinding(next, proofOnly ? "proved" : "bound", previous)) return false;
        effect.binding = accepted = next;
        return true;
      }, detached, localClient, admission?.cancelled);
    } catch (error) {
      replacement = error instanceof TerminalAttachmentIdentityError && error.replacement;
      scope.retire();
      throw error;
    }
    if (!candidate) {
      scope.retire();
      return;
    }
    if (proofOnly) scope.retire();
    const { attachment, binding: bound } = candidate;
    const view = attachment.view_id;
    const ordered = new OrderedGeometry(attachment.status);
    routing = ordered;
    const eligibility = {
      scope, access,
      revokeMutations() { resize.suspend(); protocol.pauseInput(); },
      identityChanged() { replacement = true; },
    };
    const recovering = deferred<void>();
    const confirmationState = confirmMountedWriter(candidate, mode, current, () => delivery.mayRestore,
      eligibility, recovering.resolve, localClient, admission && (() => {
        if (!admission.admit(() => updateBinding(bound, "bound", previous))) return false;
        originalScope?.retire();
        ownsRenderer = true;
        attemptScope = scope;
        activeEffect = effect;
        effect.binding = bound;
        mountedReadiness = readiness;
        syncMountedEffect = sync;
        return true;
      }));
    confirmation = confirmationState;
    const observerReadiness = mountedObserverReadiness(bound, current, ready => {
      if (ready && mountedReadiness === readiness && upgrade && control?.observer === upgrade) control = undefined;
    });
    readiness = observerReadiness;
    if (ownsRenderer) mountedReadiness = readiness;
    const update = () => updateMountedStream(eligibility, confirmationState);
    const sync = () => {
      pendingAdmission?.check();
      readiness?.refresh();
      const refreshed = selected();
      const next = mountedTerminalEffect(refreshed, activeEffect, delivery.mayRestore || accepted?.restoredControl === true);
      update();
      if (refreshed.key !== panel.key || next.mode !== mode || next.agent !== agent || (record?.attempt ?? 0) !== started) {
        scope.retire();
      }
    };
    if (ownsRenderer) syncMountedEffect = sync;
    let streaming: Promise<void> | undefined;
    async function read() {
      try {
        await runMountedTerminalStream({
          ...eligibility, binding: bound, routing: ordered, confirmation: confirmationState, observerReadiness,
          waitForWriterAdmission: request !== undefined,
          admissionCancelled: admission?.cancelled,
          inventory: localClient.inventory,
          acceptRenderer() {
            if (rendererOpened) return true;
            if (!acceptMountedRenderer(current(), bound, effect.mode, delivery.mayRestore, retainedAtEntry?.binding, retained?.binding,
              () => updateBinding(bound, "rendered", bound))) return false;
            clearRetained();
            rendererOpened = true;
            resize.scheduleLayout();
            return true;
          },
          read: localClient.read,
          acknowledgeInitialGrid: status => acknowledgeInitialTerminalGrid(status, fixtureId(16), false),
          async consume(view, chunk, render) {
            if (!chunk.writable) eligibility.revokeMutations();
            return protocol.consume(scope, view, chunk, async () => {
              if (beforeConsume) await beforeConsume();
              await render();
            });
          },
          sink: {
            async write(bytes) {
              frames.push([...bytes]);
              await beforeRender?.();
              await new Promise<void>(resolve => displayed.write(Uint8Array.from(bytes), resolve));
            },
            resize: next => { displayed.resize(next.cols, next.rows); return next; },
            acknowledge: (event, next) => localClient.acknowledgeGrid(view, {
              renderer_id: fixtureId(16), epoch: event.status.epoch, revision: event.status.committed.revision,
              size: next, focused: false,
            }),
          },
          rendered: chunk => {
            if (access() === "attached") resize.observe(chunk);
            void resize.propose();
          },
          eof(next) {
            if (updateBinding(bound, next, bound)) {
              eof++;
              retained = { binding: bound, dispose };
            }
          },
          closed() { closed++; detachmentFailure = "stream_closed"; },
        });
      } catch (error) {
        if (scope.active) scope.retire({ error });
      }
      await Promise.all(detachments);
    }
    const reconnectRefused = makeRefusedWriterReconnect(scope,
      expected => activeEffect === effect && accepted === expected ? current(expected) : { mode: "missing" },
      () => delivery.mayRestore, binding => {
        if (!updateBinding(binding, "view-closed", binding)) return false;
        keepRenderer = true;
        retained = { binding, dispose };
        scope.retire();
        const next = beginTerminalReconnect(selected(), binding, selection + 1);
        assert.ok(next);
        changeSelection();
        record = next;
        return true;
      }, localClient);
    return {
      binding: bound, scope, displayed, frames, failures, proofOnly,
      confirmation: confirmationState, recovering: recovering.promise,
      update,
      reconnectRefused: () => reconnectRefused(bound, confirmationState),
      run() { return streaming ??= read(); },
      scheduleLayout: resize.scheduleLayout,
      layoutScheduled: () => layoutScheduled,
      async flushResize() {
        if (!layoutScheduled || !scope.canWrite) return;
        layoutScheduled = false;
        await resize.offer({ cols: 100, rows: 30 });
      },
      beforeRender(callback: () => Promise<void>) { beforeRender = callback; },
      beforeConsume(callback: () => Promise<void>) { beforeConsume = callback; },
      completed: () => eof,
      closed: () => closed,
      disposed: () => disposals !== 0,
      disposals: () => disposals,
      rendererOpened: () => rendererOpened,
    };
  }
  return { resetCalls: () => { calls.length = 0; },
    calls, counts, park, publish, selected, entry, connect, delivery,
    async refreshMounted(row: RuntimeInfo | null, pid = 12) {
      const panel = await publish(row, pid);
      syncMountedEffect?.();
      return panel;
    },
    publishHistory(...rows: SessionHistoryRow[]) {
      for (const row of rows) history?.set(row.session_id, row);
      if (record) {
        const binding = record.binding;
        const evidence = binding ? terminalHistoryRow(binding, rows) : undefined;
        const owner = binding?.identity.historySourceId ? evidence?.original_owner ?? null : latest;
        record = refreshTerminalRecord(record, owner, evidence);
      }
      syncMountedEffect?.();
      return selected();
    },
    loseHistory() {
      history?.clear();
      syncMountedEffect?.();
      return selected();
    },
    confirmStop(original: BoundTerminal, operation: Parameters<typeof confirmTerminalStop>[2]) {
      if (record) record = confirmTerminalStop(record, original, operation);
      syncMountedEffect?.();
      return selected();
    },
    setReady(value: boolean) { ready = value; syncMountedEffect?.(); },
    effect: () => mountedTerminalEffect(selected(), activeEffect, delivery.mayRestore),
    binding, state: () => record?.binding ? record.state : undefined,
    record: () => record, attemptScope: () => attemptScope,
    canRequestControl: () => Boolean(controlRequest()), controlRequest,
    requestControl() {
      const request = controlRequest();
      if (!request) return false;
      control = request;
      mountedReadiness?.clear();
      return true;
    },
    openHistory(row: SessionHistoryRow) {
      changeSelection();
      w1 = selectW1History(row).intent;
      if (w1) views = openView(views, w1.runtimeId, [...views.open, w1.runtimeId]);
    },
    requestReconnect(route?: { row: RuntimeInfo; status: CreateStatus | null; exposure?: CreateExposure }) {
      const prior = binding();
      if (!prior) return false;
      if (route && !explicitTerminalOpen(route.status, route.row, route.exposure, prior,
        record?.binding ? record.state : undefined).retry) return false;
      const next = beginTerminalReconnect(selected(), prior, selection + 1);
      if (!next) return false;
      changeSelection();
      record = next;
      return true;
    },
    select(id: string) {
      if (id !== views.active) changeSelection();
      views = openView(views, id, views.open);
    },
    close() { changeSelection(); views = closeView(views, runtimeId); clearRetained(); },
    retireAttempt: changeSelection,
    nextInventory(row: RuntimeInfo, pid: number) { replyInventory = inventory(row, pid); },
  };
}

type MountedFixture = ReturnType<typeof mountedNativeFixture>;
async function connectFixture(fixture: MountedFixture, mode: AttachmentMode, sample = nativeAttachment(firstView)) {
  const proof = fixture.park("terminal_attach");
  const opening = fixture.connect(mode);
  assert.ok(await proof.entered);
  proof.resolve(sample);
  const mounted = await opening;
  assert.ok(mounted);
  await mounted.confirmation.settled;
  return mounted;
}

function mutatingCommands(fixture: MountedFixture) {
  return fixture.calls.filter(({ command }) => /input|paste|resize|acknowledge_grid|create_session|stop/.test(command));
}

function writerAssertions(view: string, row = nativeRuntime, agent = nativeAgent, agentPid = 12) {
  return { terminal: nativeAttachment(view, agent).status.terminal, expected: {
    agent_pid: agentPid, session_id: row.session_id, operation_id: row.operation_id, workspace_id: row.workspace_id,
  } };
}

test("mounted ordinary attach observes during confirmation and waits for a later scoped grant", async t => {
  const fixture = mountedNativeFixture(t);
  await fixture.publish(nativeRuntime);
  const proof = fixture.park("terminal_attach");
  const confirmation = fixture.park("terminal_confirm_writer");
  const opening = fixture.connect("ordinary");
  assert.deepEqual(await proof.entered, { runtimeId });
  assert.equal(fixture.binding(), null);
  assert.equal(fixture.counts("terminal_confirm_writer").length, 0);
  proof.resolve(nativeAttachment(firstView));
  assert.deepEqual(await confirmation.entered, writerAssertions(firstView));
  const mounted = await opening;
  assert.ok(mounted);
  assert.deepEqual(fixture.binding()?.terminal, writerAssertions(firstView).terminal);

  const observation = fixture.park("terminal_read");
  const captured = fixture.park("terminal_read");
  const grant = fixture.park("terminal_read");
  const ending = fixture.park("terminal_read");
  const streaming = mounted.run();
  assert.deepEqual(await observation.entered, { viewId: firstView });
  observation.resolve(nativeData([65]));
  await captured.entered;
  assert.deepEqual(mounted.frames, [[65]]);
  assert.equal(mounted.confirmation.pending, true);
  assert.equal(mounted.scope.canWrite, false);
  mounted.scheduleLayout();
  await mounted.scope.send(Uint8Array.of(1));
  await mounted.scope.paste(Uint8Array.of(2));
  await mounted.flushResize();
  assert.deepEqual(mutatingCommands(fixture), []);

  confirmation.resolve(undefined);
  await mounted.confirmation.settled;
  assert.equal(mounted.confirmation.confirmed, true);
  assert.equal(mounted.scope.canWrite, false);
  captured.resolve(nativeData([66], nativeAttachment(firstView)));
  await grant.entered;
  assert.deepEqual(mounted.frames, [[65], [66]]);
  assert.equal(mounted.scope.canWrite, false);
  grant.resolve(nativeData([], nativeAttachment(firstView)));
  await ending.entered;
  assert.equal(mounted.scope.canWrite, true);
  const input = fixture.park("terminal_input");
  const fresh = mounted.scope.send(Uint8Array.of(3));
  assert.deepEqual(await input.entered, { viewId: firstView, data: [3], incarnation: nativeIncarnation });
  input.resolve(undefined);
  await fresh;
  ending.resolve(nativeClosure({ reason: "eof" }));
  await streaming;
  assert.deepEqual(fixture.counts("terminal_confirm_writer"), [writerAssertions(firstView)]);
  assert.deepEqual(mutatingCommands(fixture).map(call => call.command), ["terminal_input"]);
});

test("mounted restore closes before proof returns and detaches without confirmation", async t => {
  const fixture = mountedNativeFixture(t);
  await fixture.publish(nativeRuntime);
  const original = await connectFixture(fixture, "ordinary");
  original.scope.retire();
  const proof = fixture.park("terminal_attach");
  const restoring = fixture.connect("ordinary");
  assert.deepEqual(await proof.entered, { runtimeId, restoration: {
    previous: original.binding.terminal, agent_pid: 12, session_id: nativeRuntime.session_id,
    operation_id: nativeRuntime.operation_id,
  } });
  assert.deepEqual(fixture.counts("terminal_confirm_writer"), [writerAssertions(firstView)]);
  fixture.close();
  proof.resolve(nativeAttachment(observedView));
  assert.equal(await restoring, undefined);
  assert.equal(fixture.binding(), original.binding);
  assert.equal(fixture.selected().mode, "missing");
  assert.deepEqual(fixture.counts("terminal_detach"), [
    { viewId: firstView, failure: undefined }, { viewId: observedView, failure: undefined },
  ]);
  assert.deepEqual(fixture.counts("terminal_confirm_writer"), [writerAssertions(firstView)]);
  assert.equal(fixture.counts("terminal_read").length, 0);
  assert.deepEqual(mutatingCommands(fixture), []);
});

for (const outcome of ["accepted", "rejected", "replaced", "closed"] as const) {
  test(`mounted exact restore handles a ${outcome} confirmation without reviving stale views`, async t => {
    const fixture = mountedNativeFixture(t);
    await fixture.publish(nativeRuntime);
    const original = await connectFixture(fixture, "ordinary");
    original.scope.retire();
    const proof = fixture.park("terminal_attach");
    const confirmation = fixture.park("terminal_confirm_writer");
    const restoring = fixture.connect("ordinary");
    assert.ok(await proof.entered);
    proof.resolve(nativeAttachment(observedView));
    assert.deepEqual(await confirmation.entered, writerAssertions(observedView));
    const restored = await restoring;
    assert.ok(restored);
    assert.equal(fixture.binding()?.terminal.view_id, observedView);
    assert.equal(restored.scope.canWrite, false);
    if (outcome === "closed") fixture.close();
    if (outcome === "replaced") fixture.retireAttempt();
    if (outcome === "rejected") {
      const read = fixture.park("terminal_read");
      const streaming = restored.run();
      await read.entered;
      confirmation.reject(Error("candidate rejected"));
      await restored.recovering;
      read.resolve(nativeClosure({ reason: "detached" }));
      await streaming;
      assert.equal(restored.closed(), 1);
    } else {
      confirmation.resolve(undefined);
      await restored.confirmation.settled;
    }
    assert.equal(restored.scope.active, outcome === "accepted");
    assert.equal(restored.scope.canWrite, false);
    assert.deepEqual(fixture.counts("terminal_confirm_writer"), [writerAssertions(firstView), writerAssertions(observedView)]);
    assert.equal(fixture.counts("terminal_detach").length, outcome === "accepted" ? 1 : 2);
    assert.deepEqual(mutatingCommands(fixture), []);
  });
}

test("mounted restore does not confirm after a logical delivery hold appears during proof", async t => {
  const fixture = mountedNativeFixture(t);
  await fixture.publish(nativeRuntime);
  const original = await connectFixture(fixture, "ordinary");
  original.scope.retire();
  const proof = fixture.park("terminal_attach");
  const restoring = fixture.connect("ordinary");
  await proof.entered;
  fixture.delivery.holdInput(Error("delivery unknown"));
  proof.resolve(nativeAttachment(observedView));
  assert.equal(await restoring, undefined);
  const observer = await connectFixture(fixture, "observer", nativeAttachment(finalView));
  assert.equal(observer.scope.canWrite, false);
  assert.deepEqual(fixture.counts("terminal_confirm_writer"), [writerAssertions(firstView)]);
  assert.deepEqual(fixture.counts("terminal_detach"), [
    { viewId: firstView, failure: undefined }, { viewId: observedView, failure: undefined },
  ]);
  assert.deepEqual(mutatingCommands(fixture), []);
});

test("a bound view that exits during confirmation corroborates a read-only drain", async t => {
  const fixture = mountedNativeFixture(t);
  await fixture.publish(nativeRuntime);
  const proof = fixture.park("terminal_attach");
  const confirmation = fixture.park("terminal_confirm_writer");
  const opening = fixture.connect("ordinary");
  await proof.entered;
  proof.resolve(nativeAttachment(firstView));
  await confirmation.entered;
  const mounted = await opening;
  assert.ok(mounted);
  const final = fixture.park("terminal_read");
  const eof = fixture.park("terminal_read");
  const streaming = mounted.run();
  await final.entered;
  await fixture.publish({ ...nativeRuntime, exited: true, pane_pid: null });
  assert.equal(fixture.selected().mode, "draining");
  confirmation.reject(Error("Terminal has exited"));
  await mounted.recovering;
  final.resolve(nativeData([65]));
  await eof.entered;
  assert.equal(mounted.scope.canWrite, false);
  await mounted.scope.send(Uint8Array.of(2));
  await mounted.scope.paste(Uint8Array.of(3));
  eof.resolve(nativeClosure({ reason: "eof" }));
  await streaming;
  assert.deepEqual(mounted.frames, [[65]]);
  assert.equal(mounted.completed(), 1);
  assert.equal(mounted.disposed(), false);
  assert.deepEqual(fixture.counts("terminal_confirm_writer"), [writerAssertions(firstView)]);
  assert.deepEqual(mutatingCommands(fixture), []);
});

async function pendingWriter(fixture: MountedFixture) {
  const proof = fixture.park("terminal_attach");
  const confirmation = fixture.park("terminal_confirm_writer");
  const opening = fixture.connect("ordinary");
  assert.deepEqual(await proof.entered, { runtimeId });
  proof.resolve(nativeAttachment(firstView));
  assert.deepEqual(await confirmation.entered, writerAssertions(firstView));
  const mounted = await opening;
  assert.ok(mounted);
  return { mounted, confirmation };
}

async function attemptMutations(mounted: NonNullable<Awaited<ReturnType<MountedFixture["connect"]>>>) {
  await mounted.scope.send(Uint8Array.of(88));
  await mounted.scope.paste(Uint8Array.of(89));
  mounted.scheduleLayout();
  await mounted.flushResize();
}

const degradedRuntime = { ...nativeRuntime, operation_id: null, workspace_id: null };

test("catalog impairment keeps the adopted effect, read-only FIFO and historical grid acknowledgement", async t => {
  const fixture = mountedNativeFixture(t);
  assert.equal((await fixture.publish(degradedRuntime)).mode, "pending");
  assert.equal(await fixture.connect(), undefined);
  await fixture.publish(nativeRuntime);
  const mounted = await connectFixture(fixture, "ordinary");
  const renderer = mounted.displayed;
  const effect = fixture.effect();
  const attempt = fixture.record()?.attempt;
  const live = fixture.park("terminal_read");
  const issued = fixture.park("terminal_read");
  const warm = fixture.park("terminal_read");
  const parkedWhileImpaired = fixture.park("terminal_read");
  const fresh = fixture.park("terminal_read");
  const eof = fixture.park("terminal_read");
  const ack = fixture.park("terminal_acknowledge_grid");
  const stream = mounted.run();
  const attachment = nativeAttachment(firstView);
  await live.entered;
  live.resolve(nativeData([65], attachment));
  await issued.entered;
  assert.equal(mounted.scope.canWrite, true);
  assert.equal(mounted.layoutScheduled(), true);

  const dimensions = { cols: 100, rows: 30 };
  const epoch = { agent: nativeAgent, owner: nativeOwner };
  const intent = { id: fixtureId(22), epoch };
  const committed = { size: dimensions, revision: 1, intent };
  const status = { ...attachment.status, epoch, committed };
  const grid = { size: dimensions, sampled_at_us: 1 };
  const geometry = { status, bridge_pty: grid, client: grid };
  const resize = fixture.park("terminal_resize");
  const admitted = mounted.flushResize();
  assert.deepEqual(await resize.entered, { viewId: firstView, epoch, size: dimensions, incarnation: nativeIncarnation });

  const observing = await fixture.refreshMounted(degradedRuntime);
  assert.equal(observing.mode, "observe");
  assert.equal(observing.key, mounted.binding.mountKey);
  assert.equal(observing.observation, mounted.binding);
  assert.equal(observing.intent, undefined);
  assert.deepEqual(fixture.effect(), effect);
  assert.equal(fixture.record()?.attempt, attempt);
  assert.equal(fixture.binding(), mounted.binding);
  assert.equal(fixture.entry(), undefined);
  assert.equal(await fixture.connect(), undefined);
  assert.equal(fixture.requestReconnect(), false);
  assert.equal(mounted.scope.canWrite, false);
  assert.equal(mounted.layoutScheduled(), false);
  await attemptMutations(mounted);
  resize.resolve({ result: "committed", admission: intent, status });
  await admitted;

  issued.resolve({ ...nativeData([]), geometry });
  assert.deepEqual(await ack.entered, { viewId: firstView, acknowledgement: {
    renderer_id: fixtureId(16), epoch, revision: 1, size: dimensions, focused: false,
  } });
  ack.resolve(geometry);
  assert.deepEqual(await warm.entered, { viewId: firstView });
  warm.resolve({ ...nativeData([66]), status });
  assert.deepEqual(await parkedWhileImpaired.entered, { viewId: firstView });
  assert.equal(mounted.displayed, renderer);
  assert.equal(mounted.disposals(), 0);
  assert.equal(mounted.scope.viewId, firstView);
  assert.equal(renderer.buffer.active.getLine(0)?.translateToString(true), "AB");
  assert.deepEqual([renderer.cols, renderer.rows], [dimensions.cols, dimensions.rows]);
  await attemptMutations(mounted);
  assert.deepEqual(fixture.counts("terminal_attach"), [{ runtimeId }]);
  assert.deepEqual(fixture.counts("terminal_detach"), []);
  assert.deepEqual(mutatingCommands(fixture).map(call => call.command), ["terminal_resize", "terminal_acknowledge_grid"]);

  await fixture.refreshMounted(nativeRuntime);
  assert.deepEqual(fixture.effect(), effect);
  assert.equal(mounted.scope.canWrite, false);
  parkedWhileImpaired.resolve({ ...nativeData([67], attachment, newIncarnation), status });
  await fresh.entered;
  assert.equal(mounted.scope.canWrite, false);
  await attemptMutations(mounted);
  fresh.resolve({ ...nativeData([68], attachment), status });
  await eof.entered;
  assert.equal(mounted.scope.canWrite, true);
  const input = fixture.park("terminal_input");
  const sending = mounted.scope.send(Uint8Array.of(69));
  assert.deepEqual(await input.entered, { viewId: firstView, data: [69], incarnation: nativeIncarnation });
  input.resolve(undefined);
  await sending;
  eof.resolve(nativeClosure({ reason: "eof" }));
  await stream;
  assert.deepEqual(mounted.frames, [[65], [66], [67], [68]]);
  assert.equal(mounted.completed(), 1);
  assert.equal(fixture.state(), "view-closed");
  assert.equal(mounted.disposals(), 0);
  assert.deepEqual(fixture.counts("terminal_detach"), [{ viewId: firstView, failure: undefined }]);
  assert.deepEqual(fixture.counts("terminal_confirm_writer"), [writerAssertions(firstView)]);
});

test("writer confirmation success racing catalog impairment waits for a fresh grant sample", async t => {
  const fixture = mountedNativeFixture(t);
  await fixture.publish(nativeRuntime);
  const { mounted, confirmation } = await pendingWriter(fixture);
  const read = fixture.park("terminal_read");
  const parked = fixture.park("terminal_read");
  const next = fixture.park("terminal_read");
  const eof = fixture.park("terminal_read");
  const streaming = mounted.run();
  await read.entered;
  await fixture.refreshMounted(degradedRuntime);
  read.resolve(nativeData([65], nativeAttachment(firstView)));
  await parked.entered;
  confirmation.resolve(undefined);
  await mounted.confirmation.settled;
  assert.equal(mounted.confirmation.confirmed, true);
  assert.equal(mounted.scope.active, true);
  assert.equal(mounted.scope.canWrite, false);
  await attemptMutations(mounted);
  await fixture.refreshMounted(nativeRuntime);
  parked.resolve(nativeData([66], nativeAttachment(firstView)));
  await next.entered;
  assert.equal(mounted.scope.canWrite, false);
  next.resolve(nativeData([67], nativeAttachment(firstView)));
  await eof.entered;
  assert.equal(mounted.scope.canWrite, true);
  eof.resolve(nativeClosure({ reason: "eof" }));
  await streaming;
  assert.deepEqual(mounted.frames, [[65], [66], [67]]);
  assert.equal(mounted.scope.canWrite, false);
  assert.deepEqual(fixture.counts("terminal_confirm_writer"), [writerAssertions(firstView)]);
  assert.deepEqual(fixture.counts("terminal_attach"), [{ runtimeId }]);
  assert.equal(fixture.counts("terminal_detach").length, 1);
  assert.deepEqual(mutatingCommands(fixture), []);
});

test("explicit reconnect keeps the reader after writer refusal with fresh degraded inventory", async t => {
  const fixture = mountedNativeFixture(t);
  await fixture.publish(nativeRuntime);
  const { mounted, confirmation } = await pendingWriter(fixture);
  const renderer = mounted.displayed;
  const first = fixture.park("terminal_read");
  const parked = fixture.park("terminal_read");
  const warm = fixture.park("terminal_read");
  const end = fixture.park("terminal_read");
  const classification = fixture.park("local_inventory");
  const status = fixture.park("terminal_status");
  fixture.nextInventory(degradedRuntime, 12);
  const streaming = mounted.run();
  try {
    await first.entered;
    first.resolve(nativeData([65]));
    assert.deepEqual(await parked.entered, { viewId: firstView });
    confirmation.reject(Error("arbitrary native refusal"));
    await classification.entered;
    parked.resolve(nativeData([66]));
    classification.resolve(inventory(degradedRuntime));
    assert.deepEqual(await status.entered, { viewId: firstView });
    status.resolve(nativeAttachment(firstView).status);
    assert.deepEqual(await warm.entered, { viewId: firstView });
    assert.equal(mounted.confirmation.refused, true);
    assert.equal(mounted.confirmation.recovery, undefined);
    assert.equal(fixture.selected().intent?.runtime.origin, "managed");

    await mounted.reconnectRefused();
    assert.deepEqual(fixture.counts("terminal_detach"), [], "Reconnect must keep the observed reader registered");
    assert.deepEqual(fixture.counts("terminal_attach"), [{ runtimeId }]);
    const rejectedReplies = [
      Error("inventory unavailable"), { agent_pid: 12, runtimes: [] }, { malformed: true }, inventory(nativeRuntime, 13),
      inventory({ ...nativeRuntime, workspace_id: fixtureId(24) }), inventory({ ...nativeRuntime, exited: true }),
    ];
    for (const reply of rejectedReplies) {
      const probe = fixture.park("local_inventory");
      const reconnect = mounted.reconnectRefused();
      await probe.entered;
      if (reply instanceof Error) probe.reject(reply);
      else probe.resolve(reply);
      assert.equal(await reconnect, false);
    }

    const probe = fixture.park("local_inventory");
    const reconnect = mounted.reconnectRefused();
    await probe.entered;
    const queries = fixture.counts("local_inventory").length;
    assert.equal(await mounted.reconnectRefused(), false);
    assert.equal(fixture.counts("local_inventory").length, queries);
    const settle = fixture.delivery.begin();
    probe.resolve(inventory(nativeRuntime));
    assert.equal(await reconnect, false);
    settle();

    const heldProbe = fixture.park("local_inventory");
    const heldReconnect = mounted.reconnectRefused();
    await heldProbe.entered;
    fixture.delivery.holdInput(Error("unknown delivery"));
    heldProbe.resolve(inventory(nativeRuntime));
    assert.equal(await heldReconnect, false);
    assert.deepEqual(fixture.counts("terminal_detach"), []);
    assert.deepEqual(fixture.counts("terminal_attach"), [{ runtimeId }]);
    await attemptMutations(mounted);
    assert.deepEqual(mutatingCommands(fixture), []);
    warm.resolve(nativeData([67], nativeAttachment(firstView), newIncarnation));
    assert.deepEqual(await end.entered, { viewId: firstView });
    assert.equal(fixture.binding(), mounted.binding);
    assert.equal(mounted.scope.viewId, firstView);
    assert.equal(mounted.displayed, renderer);
    assert.equal(mounted.disposals(), 0);
    assert.equal(mounted.scope.canWrite, false);
    assert.deepEqual(mounted.frames, [[65], [66], [67]]);
    assert.equal(renderer.buffer.active.getLine(0)?.translateToString(true), "ABC");
  } finally {
    confirmation.resolve(undefined);
    classification.resolve(inventory(degradedRuntime));
    status.resolve(nativeAttachment(firstView).status);
    first.resolve(nativeClosure({ reason: "eof" }));
    parked.resolve(nativeClosure({ reason: "eof" }));
    warm.resolve(nativeClosure({ reason: "eof" }));
    end.resolve(nativeClosure({ reason: "eof" }));
    mounted.scope.retire();
    await streaming;
  }
});

for (const boundary of ["close", "replacement", "a newer attempt"] as const) {
  test(`late healthy refused reconnect inventory has no effect after ${boundary}`, async t => {
    const fixture = mountedNativeFixture(t);
    await fixture.publish(nativeRuntime);
    const { mounted, confirmation } = await pendingWriter(fixture);
    const first = fixture.park("terminal_read");
    const warm = fixture.park("terminal_read");
    const status = fixture.park("terminal_status");
    fixture.nextInventory(degradedRuntime, 12);
    const streaming = mounted.run();
    await first.entered;
    confirmation.reject(Error("writer refused"));
    await status.entered;
    status.resolve(nativeAttachment(firstView).status);
    first.resolve(nativeData([65]));
    assert.deepEqual(await warm.entered, { viewId: firstView });
    assert.equal(mounted.confirmation.recovery, undefined);

    const probe = fixture.park("local_inventory");
    const reconnect = mounted.reconnectRefused();
    await probe.entered;
    assert.deepEqual(fixture.counts("terminal_detach"), []);
    if (boundary === "close") {
      fixture.close();
      mounted.update();
    } else if (boundary === "replacement") {
      await fixture.refreshMounted({ ...nativeRuntime, pane_pid: 43 });
    } else {
      warm.resolve(nativeClosure({ reason: "eof" }));
      await streaming;
      await fixture.publish(nativeRuntime);
      assert.equal(fixture.requestReconnect(), true);
      const next = await connectFixture(fixture, "ordinary", nativeAttachment(observedView));
      assert.equal(next.scope.viewId, observedView);
      assert.ok((fixture.record()?.attempt ?? 0) > 0);
    }
    const effects = [...fixture.calls];
    const record = fixture.record();
    probe.resolve(inventory(nativeRuntime));
    assert.equal(await reconnect, false);
    warm.resolve(nativeData([90]));
    await streaming;
    assert.deepEqual(fixture.calls, effects);
    assert.equal(fixture.record(), record);
    assert.deepEqual(mounted.frames, [[65]]);
    assert.deepEqual(mutatingCommands(fixture), []);
  });
}

for (const cachedDegraded of [false, true]) {
  test(`writer refusal keeps same-view output with ${cachedDegraded ? "cached" : "fresh"} catalog impairment`, async t => {
    const fixture = mountedNativeFixture(t);
    await fixture.publish(nativeRuntime);
    const { mounted, confirmation } = await pendingWriter(fixture);
    const renderer = mounted.displayed;
    const first = fixture.park("terminal_read");
    const parked = fixture.park("terminal_read");
    const warm = fixture.park("terminal_read");
    const lateWritable = fixture.park("terminal_read");
    const afterLate = fixture.park("terminal_read");
    const streaming = mounted.run();
    await first.entered;
    if (cachedDegraded) await fixture.refreshMounted(degradedRuntime);
    first.resolve(nativeData([65]));
    assert.deepEqual(await parked.entered, { viewId: firstView });
    const inventoryRead = fixture.park("local_inventory");
    const status = fixture.park("terminal_status");
    if (cachedDegraded) t.mock.timers.enable({ apis: ["setTimeout"] });
    confirmation.reject(Error("arbitrary native refusal"));
    await inventoryRead.entered;
    if (!cachedDegraded) parked.resolve(nativeData([66], nativeAttachment(firstView)));
    await attemptMutations(mounted);
    assert.deepEqual(mounted.frames, [[65]]);
    inventoryRead.resolve(inventory(cachedDegraded ? nativeRuntime : degradedRuntime));
    assert.deepEqual(await status.entered, { viewId: firstView });
    assert.deepEqual(mounted.frames, [[65]]);
    if (cachedDegraded) {
      assert.equal(fixture.entry(), undefined);
      assert.equal(await fixture.connect(), undefined);
    }
    assert.equal(await mounted.reconnectRefused(), false);
    status.resolve(nativeAttachment(firstView).status);
    if (cachedDegraded) {
      assert.equal((await mounted.confirmation.recovery?.proof)?.observing, true);
      t.mock.timers.tick(10_000);
      assert.equal(mounted.scope.active, true);
      t.mock.timers.reset();
      parked.resolve(nativeData([66], nativeAttachment(firstView)));
    }
    assert.deepEqual(await warm.entered, { viewId: firstView });
    warm.resolve(nativeData([67]));
    assert.deepEqual(await lateWritable.entered, { viewId: firstView });
    await fixture.refreshMounted(nativeRuntime);
    lateWritable.resolve(nativeData([68], nativeAttachment(firstView), newIncarnation));
    assert.deepEqual(await afterLate.entered, { viewId: firstView });
    await attemptMutations(mounted);
    assert.equal(mounted.confirmation.confirmed, false);
    assert.equal(mounted.scope.canWrite, false);
    assert.equal(mounted.scope.viewId, firstView);
    assert.equal(fixture.binding(), mounted.binding);
    assert.equal(mounted.displayed, renderer);
    assert.equal(mounted.disposals(), 0);
    assert.deepEqual(mounted.frames, [[65], [66], [67], [68]]);
    assert.equal(renderer.buffer.active.getLine(0)?.translateToString(true), "ABCD");
    assert.deepEqual(fixture.counts("terminal_attach"), [{ runtimeId }]);
    assert.deepEqual(fixture.counts("terminal_detach"), []);
    assert.deepEqual(mutatingCommands(fixture), []);

    const pendingDelivery = fixture.delivery.begin();
    assert.equal(await mounted.reconnectRefused(), false);
    pendingDelivery();
    const freshInventory = fixture.park("local_inventory");
    const reconnect = mounted.reconnectRefused();
    await freshInventory.entered;
    assert.equal(mounted.scope.viewId, firstView);
    assert.deepEqual(fixture.counts("terminal_detach"), []);
    assert.deepEqual(fixture.counts("terminal_attach"), [{ runtimeId }]);
    freshInventory.resolve(inventory(nativeRuntime));
    assert.equal(await reconnect, true);
    afterLate.resolve(nativeData([90], nativeAttachment(firstView)));
    await streaming;
    assert.deepEqual(mounted.frames, [[65], [66], [67], [68]]);
    const ready = fixture.park("terminal_attach");
    const freshConfirmation = fixture.park("terminal_confirm_writer");
    const restored = fixture.connect("ordinary");
    assert.deepEqual(await ready.entered, { runtimeId, restoration: {
      previous: mounted.binding.terminal, agent_pid: 12, session_id: nativeRuntime.session_id,
      operation_id: nativeRuntime.operation_id,
    } });
    ready.resolve(nativeAttachment(observedView));
    assert.deepEqual(await freshConfirmation.entered, writerAssertions(observedView));
    const next = await restored;
    assert.ok(next);
    assert.notEqual(next.displayed, renderer);
    assert.equal(mounted.disposals(), 0);
    const captured = fixture.park("terminal_read");
    const eligible = fixture.park("terminal_read");
    const eof = fixture.park("terminal_read");
    const nextStream = next.run();
    await captured.entered;
    freshConfirmation.resolve(undefined);
    await next.confirmation.settled;
    captured.resolve(nativeData([69], nativeAttachment(observedView)));
    await eligible.entered;
    assert.equal(mounted.disposals(), 1);
    assert.equal(next.scope.canWrite, false);
    eligible.resolve(nativeData([70], nativeAttachment(observedView), newIncarnation));
    await eof.entered;
    assert.equal(next.scope.canWrite, true);
    const input = fixture.park("terminal_input");
    const sent = next.scope.send(Uint8Array.of(71));
    assert.deepEqual(await input.entered, { viewId: observedView, data: [71], incarnation: newIncarnation });
    input.resolve(undefined);
    await sent;
    eof.resolve(nativeClosure({ reason: "eof" }));
    await nextStream;
    assert.deepEqual(next.frames, [[69], [70]]);
    assert.deepEqual(fixture.counts("terminal_confirm_writer"), [writerAssertions(firstView), writerAssertions(observedView)]);
    assert.deepEqual(mutatingCommands(fixture).map(call => call.command), ["terminal_input"]);
  });
}

for (const boundary of ["missing inventory", "conflicting inventory", "failed status", "wrong status",
  "close", "replacement", "deadline"] as const) {
  test(`writer refusal discards parked output on ${boundary} during live proof`, async t => {
    const fixture = mountedNativeFixture(t);
    await fixture.publish(nativeRuntime);
    const { mounted, confirmation } = await pendingWriter(fixture);
    await fixture.refreshMounted(degradedRuntime);
    const read = fixture.park("terminal_read");
    const initial = fixture.park("local_inventory");
    const status = fixture.park("terminal_status");
    const stream = mounted.run();
    await read.entered;
    if (boundary === "deadline") t.mock.timers.enable({ apis: ["setTimeout"] });
    confirmation.reject(Error("arbitrary refusal"));
    await initial.entered;
    read.resolve(nativeData([90]));
    if (boundary === "missing inventory") {
      initial.resolve({ agent_pid: 12, runtimes: [] });
    } else if (boundary === "conflicting inventory") {
      initial.resolve(inventory({ ...nativeRuntime, workspace_id: fixtureId(24) }));
    } else {
      if (boundary === "deadline") t.mock.timers.tick(9_999);
      initial.resolve(inventory(degradedRuntime));
      assert.deepEqual(await status.entered, { viewId: firstView });
      if (boundary === "close") {
        fixture.close();
        mounted.update();
      }
      if (boundary === "replacement") await fixture.refreshMounted({ ...nativeRuntime, pane_pid: 43 });
      if (boundary === "deadline") {
        await fixture.refreshMounted(nativeRuntime);
        await fixture.refreshMounted(degradedRuntime);
        t.mock.timers.tick(1);
        assert.equal(mounted.scope.active, false);
      }
      if (boundary === "failed status") status.reject(Error("native status unavailable"));
      else if (boundary === "wrong status") {
        status.resolve(nativeAttachment(firstView, nativeAgent, { ...nativeTarget, process_start: 999 }).status);
      } else status.resolve(nativeAttachment(firstView).status);
    }
    await stream;
    await attemptMutations(mounted);
    assert.equal(mounted.scope.active, false);
    assert.deepEqual(mounted.frames, []);
    assert.equal(mounted.disposals(), 1);
    assert.equal(await fixture.connect(), undefined);
    assert.deepEqual(fixture.counts("terminal_attach"), [{ runtimeId }]);
    assert.deepEqual(fixture.counts("terminal_detach"), [{ viewId: firstView, failure: undefined }]);
    assert.deepEqual(mutatingCommands(fixture), []);
  });
}

test("refused candidate drains typed EOF when the live status probe cannot prove a reader", async t => {
  const fixture = mountedNativeFixture(t);
  await fixture.publish(nativeRuntime);
  const { mounted, confirmation } = await pendingWriter(fixture);
  await fixture.refreshMounted(degradedRuntime);
  const read = fixture.park("terminal_read");
  const eof = fixture.park("terminal_read");
  const original = fixture.park("local_inventory");
  const status = fixture.park("terminal_status");
  const stream = mounted.run();
  await read.entered;
  confirmation.reject(Error("arbitrary refusal"));
  await original.entered;
  read.resolve(nativeData([65]));
  original.resolve(inventory(nativeRuntime));
  await status.entered;
  status.reject(Error("view ended"));
  await eof.entered;
  const final = fixture.park("local_inventory");
  eof.resolve(nativeClosure({ reason: "eof" }));
  await final.entered;
  assert.deepEqual(mounted.frames, []);
  final.resolve(inventory({ ...nativeRuntime, pane_pid: null, exited: true }));
  await stream;
  assert.deepEqual(mounted.frames, [[65]]);
  assert.equal(mounted.completed(), 1);
  assert.equal(mounted.disposals(), 0);
  assert.deepEqual(fixture.counts("terminal_detach"), [{ viewId: firstView, failure: undefined }]);
  assert.deepEqual(mutatingCommands(fixture), []);
});

test("a refused writer settles the already-issued grid on its original renderer", async t => {
  const fixture = mountedNativeFixture(t);
  await fixture.publish(nativeRuntime);
  const { mounted, confirmation } = await pendingWriter(fixture);
  const renderer = mounted.displayed;
  const read = fixture.park("terminal_read");
  const ack = fixture.park("terminal_acknowledge_grid");
  const warm = fixture.park("terminal_read");
  const eof = fixture.park("terminal_read");
  const stream = mounted.run();
  await read.entered;
  const dimensions = { cols: 104, rows: 32 };
  const epoch = { agent: nativeAgent, owner: nativeOwner };
  const grid = { size: dimensions, sampled_at_us: 1 };
  const geometry = {
    status: { ...nativeAttachment(firstView).status, epoch,
      committed: { size: dimensions, revision: 1, intent: { epoch, id: fixtureId(24) } } },
    bridge_pty: grid,
    client: grid,
  };
  read.resolve({ ...nativeData([]), geometry });
  assert.deepEqual(await ack.entered, { viewId: firstView, acknowledgement: {
    renderer_id: fixtureId(16), epoch, revision: 1, size: dimensions, focused: false,
  } });
  const original = fixture.park("local_inventory");
  const status = fixture.park("terminal_status");
  confirmation.reject(Error("arbitrary refusal"));
  await original.entered;
  original.resolve(inventory(degradedRuntime));
  assert.deepEqual(await status.entered, { viewId: firstView });
  status.resolve(geometry.status);
  assert.equal((await mounted.confirmation.recovery?.proof)?.observing, true);
  ack.resolve(geometry);
  assert.deepEqual(await warm.entered, { viewId: firstView });
  warm.resolve(nativeData([65]));
  await eof.entered;
  await attemptMutations(mounted);
  assert.equal(mounted.displayed, renderer);
  assert.equal(renderer.buffer.active.getLine(0)?.translateToString(true), "A");
  assert.deepEqual([renderer.cols, renderer.rows], [dimensions.cols, dimensions.rows]);
  assert.deepEqual(fixture.counts("terminal_attach"), [{ runtimeId }]);
  assert.deepEqual(fixture.counts("terminal_detach"), []);
  assert.deepEqual(mutatingCommands(fixture).map(call => call.command), ["terminal_acknowledge_grid"]);
  eof.resolve(nativeClosure({ reason: "eof" }));
  await stream;
  assert.equal(mounted.completed(), 1);
  assert.equal(mounted.disposals(), 0);
});

test("warm observation drops queued mutations and preserves an uncertain predecessor hold", async t => {
  const fixture = mountedNativeFixture(t);
  await fixture.publish(nativeRuntime);
  const mounted = await connectFixture(fixture, "ordinary");
  const live = fixture.park("terminal_read");
  const impaired = fixture.park("terminal_read");
  const waiting = fixture.park("terminal_read");
  const fresh = fixture.park("terminal_read");
  const eof = fixture.park("terminal_read");
  const stream = mounted.run();
  const attachment = nativeAttachment(firstView);
  await live.entered;
  live.resolve(nativeData([65], attachment));
  await impaired.entered;
  const input = fixture.park("terminal_input");
  const sending = mounted.scope.send(Uint8Array.of(1));
  assert.deepEqual(await input.entered, { viewId: firstView, data: [1], incarnation: nativeIncarnation });
  const queuedKey = mounted.scope.send(Uint8Array.of(2));
  const queuedPaste = mounted.scope.paste(Uint8Array.of(3));
  await fixture.refreshMounted(degradedRuntime);
  impaired.resolve(nativeData([66], attachment));
  await waiting.entered;
  await fixture.refreshMounted(nativeRuntime);
  assert.equal(fixture.delivery.mayRestore, false);
  waiting.resolve(nativeData([67], attachment));
  await fresh.entered;
  await attemptMutations(mounted);
  input.reject(Error("input delivery unknown"));
  await Promise.all([sending, queuedKey, queuedPaste]);
  assert.equal(fixture.delivery.held, true);
  fresh.resolve(nativeData([68], attachment, newIncarnation));
  await eof.entered;
  await attemptMutations(mounted);
  assert.equal(mounted.scope.canWrite, false);
  assert.deepEqual(mounted.frames, [[65], [66], [67], [68]]);
  assert.deepEqual(fixture.counts("terminal_detach"), []);
  assert.equal((await fixture.refreshMounted(degradedRuntime)).mode, "observe");
  eof.resolve(nativeClosure({ reason: "eof" }));
  await stream;
  assert.equal(mounted.completed(), 1);
  assert.equal(mounted.disposals(), 0);
  assert.equal(fixture.state(), "view-closed");
  assert.equal(fixture.requestReconnect(), false);
  assert.deepEqual(fixture.counts("terminal_attach"), [{ runtimeId }]);
  assert.deepEqual(mutatingCommands(fixture).map(call => call.command), ["terminal_input"]);
});

for (const boundary of [
  "deadline", "session", "operation", "workspace", "pane", "pid", "agent", "epoch", "generation", "process",
  "proof", "typed closure", "close",
] as const) {
  test(`warm observation retires on ${boundary}`, async t => {
    const fixture = mountedNativeFixture(t);
    await fixture.publish(nativeRuntime);
    const mounted = await connectFixture(fixture, "ordinary");
    const first = fixture.park("terminal_read");
    const parked = fixture.park("terminal_read");
    const stream = mounted.run();
    await first.entered;
    await fixture.refreshMounted(degradedRuntime);
    first.resolve(nativeData([65]));
    await parked.entered;
    const conflicts = {
      deadline: null, session: { ...degradedRuntime, session_id: secondTab },
      operation: { ...nativeRuntime, operation_id: secondTab }, workspace: { ...nativeRuntime, workspace_id: secondTab },
      pane: { ...degradedRuntime, pane_id: "%3" }, pid: { ...degradedRuntime, pane_pid: 43 },
      agent: degradedRuntime,
    };
    if (boundary === "proof") parked.reject(Error("Bound terminal proof unavailable"));
    else if (boundary === "typed closure") parked.resolve(nativeClosure({ reason: "detached" }));
    else if (boundary === "epoch" || boundary === "generation" || boundary === "process") {
      const agent = boundary === "epoch" ? restartedAgent : nativeAgent;
      const target = { ...nativeTarget, ...(boundary === "generation" ? { generation: fixtureId(23) } : {}),
        ...(boundary === "process" ? { process_start: 999 } : {}) };
      parked.resolve(nativeData([66], nativeAttachment(firstView, agent, target)));
    }
    else {
      if (boundary === "deadline") {
        t.mock.timers.enable({ apis: ["setTimeout"] });
        const retained = await fixture.refreshMounted(null);
        assert.equal(retained.observation, mounted.binding);
        assert.equal(retained.intent, undefined);
        assert.equal(fixture.state(), "bound");
        t.mock.timers.tick(10_000);
        assert.equal(fixture.state(), "retired");
      }
      if (boundary === "close") { fixture.close(); mounted.update(); }
      else if (boundary !== "deadline") await fixture.refreshMounted(conflicts[boundary], boundary === "agent" ? 13 : 12);
      parked.resolve(nativeData([66], nativeAttachment(firstView)));
    }
    await stream;
    assert.equal(mounted.scope.active, false);
    assert.equal(mounted.disposals(), 1);
    assert.equal(mounted.completed(), 0);
    assert.deepEqual(mounted.frames, [[65]]);
    assert.deepEqual(fixture.counts("terminal_attach"), [{ runtimeId }]);
    assert.equal(fixture.counts("terminal_detach").length, 1);
    assert.deepEqual(mutatingCommands(fixture), []);
  });
}

test("mounted candidate drains native EOF during writer confirmation with live WebView inventory", async t => {
  const fixture = mountedNativeFixture(t);
  await fixture.publish(nativeRuntime);
  const { mounted, confirmation } = await pendingWriter(fixture);
  const first = fixture.park("terminal_read");
  const empty = fixture.park("terminal_read");
  const tail = fixture.park("terminal_read");
  const eof = fixture.park("terminal_read");
  const streaming = mounted.run();
  assert.deepEqual(await first.entered, { viewId: firstView });
  const initial = fixture.park("local_inventory");
  confirmation.reject(Error("Terminal candidate is no longer current"));
  await initial.entered;
  assert.equal(fixture.selected().mode, "live");
  first.resolve(nativeData([65]));
  await attemptMutations(mounted);
  assert.deepEqual(mounted.frames, []);
  assert.deepEqual(fixture.counts("terminal_read"), [{ viewId: firstView }]);
  assert.deepEqual(fixture.counts("terminal_detach"), []);
  initial.resolve(inventory(nativeRuntime));

  await empty.entered;
  empty.resolve(nativeData([]));
  await tail.entered;
  tail.resolve({ ...nativeData([66, 27, 91, 54, 110]), status: nativeAttachment(firstView).status });
  await eof.entered;
  const final = fixture.park("local_inventory");
  eof.resolve(nativeClosure({ reason: "eof" }));
  await final.entered;
  assert.deepEqual(mounted.frames, []);
  assert.equal(mounted.completed(), 0);
  assert.equal(fixture.selected().mode, "live");
  assert.deepEqual(fixture.counts("terminal_detach"), []);
  const queuedRender = deferred<void>();
  const finishRendering = deferred<void>();
  mounted.beforeRender(() => {
    queuedRender.resolve();
    return finishRendering.promise;
  });
  final.resolve(inventory({ ...nativeRuntime, exited: true, pane_pid: null }));
  await queuedRender.promise;
  assert.deepEqual(mounted.frames, [[65]]);
  assert.equal(mounted.completed(), 0);
  assert.deepEqual(fixture.counts("terminal_detach"), []);
  await attemptMutations(mounted);
  finishRendering.resolve();
  await streaming;
  assert.deepEqual(mounted.frames, [[65], [66, 27, 91, 54, 110]]);
  assert.equal(mounted.displayed.buffer.active.getLine(0)?.translateToString(true), "AB");
  assert.equal(mounted.completed(), 1);
  assert.equal(mounted.closed(), 0);
  assert.equal(mounted.disposed(), false);
  assert.equal(fixture.selected().mode, "completed");
  assert.deepEqual(fixture.calls.map(call => call.command), [
    "terminal_attach", "terminal_confirm_writer", "terminal_read", "local_inventory",
    "terminal_read", "terminal_read", "terminal_read", "local_inventory", "terminal_detach",
  ]);
  assert.deepEqual(fixture.counts("terminal_detach"), [{ viewId: firstView, failure: undefined }]);
  assert.deepEqual(mutatingCommands(fixture), []);
});

for (const scheduled of [false, true]) {
  const name = scheduled ? "mounted denial fences output already waiting for renderer scheduling"
    : "mounted candidate fences queued output after native inventory changes with live WebView inventory";
  test(name, async t => {
    const fixture = mountedNativeFixture(t);
    await fixture.publish(nativeRuntime);
    const { mounted, confirmation } = await pendingWriter(fixture);
    const read = fixture.park("terminal_read");
    const atRendererSchedule = deferred<void>();
    const rendererMayResume = deferred<void>();
    if (scheduled) {
      mounted.beforeConsume(() => {
        atRendererSchedule.resolve();
        return rendererMayResume.promise;
      });
    }
    const streaming = mounted.run();
    await read.entered;
    if (scheduled) {
      read.resolve(nativeData([90]));
      await atRendererSchedule.promise;
    }
    const initial = fixture.park("local_inventory");
    confirmation.reject(Error("Terminal inventory binding changed"));
    await initial.entered;
    if (scheduled) rendererMayResume.resolve();
    else read.resolve(nativeData([90]));
    await attemptMutations(mounted);
    assert.equal(fixture.selected().mode, "live");
    assert.deepEqual(mounted.frames, []);
    assert.deepEqual(fixture.counts("terminal_detach"), []);
    initial.resolve(inventory({ ...nativeRuntime, workspace_id: fixtureId(24) }));
    await streaming;
    assert.deepEqual(mounted.frames, []);
    assert.equal(mounted.rendererOpened(), false);
    assert.equal(mounted.completed(), 0);
    assert.equal(mounted.disposed(), true);
    assert.equal(fixture.state(), "changed");
    assert.equal(fixture.counts("terminal_read").length, 1);
    assert.deepEqual(fixture.counts("terminal_detach"), [{ viewId: firstView, failure: undefined }]);
    assert.deepEqual(mutatingCommands(fixture), []);
  });
}

test("mounted candidate holds a typed EOF received before writer confirmation rejects", async t => {
  const fixture = mountedNativeFixture(t);
  await fixture.publish(nativeRuntime);
  const { mounted, confirmation } = await pendingWriter(fixture);
  const preEof = fixture.park("terminal_read");
  const eof = fixture.park("terminal_read");
  const streaming = mounted.run();
  await preEof.entered;
  preEof.resolve(nativeData([65]));
  await eof.entered;
  eof.resolve(nativeClosure({ reason: "eof" }));
  await attemptMutations(mounted);
  assert.deepEqual(mounted.frames, [[65]]);
  assert.equal(mounted.completed(), 0);
  assert.deepEqual(fixture.counts("terminal_detach"), []);
  const first = fixture.park("local_inventory");
  const final = fixture.park("local_inventory");
  confirmation.reject(Error("Terminal candidate is no longer current"));
  await first.entered;
  const exited = inventory({ ...nativeRuntime, exited: true, pane_pid: null });
  first.resolve(exited);
  await final.entered;
  assert.equal(mounted.completed(), 0);
  final.resolve(exited);
  await streaming;
  assert.equal(mounted.completed(), 1);
  assert.equal(fixture.selected().mode, "completed");
  assert.deepEqual(mounted.frames, [[65]]);
  assert.equal(fixture.counts("terminal_read").length, 2);
  assert.equal(fixture.counts("terminal_detach").length, 1);
  assert.deepEqual(mutatingCommands(fixture), []);
});

for (const boundary of [
  "close", "replacement", "malformed inventory", "duplicate runtime", "failed inventory", "unverified inventory", "missing inventory",
  "malformed read", "failed read", "non-EOF close", "writable read", "changed status", "geometry boundary",
  "inconsistent grid", "disproved release", "frame budget", "deadline",
] as const) {
  test(`mounted denied confirmation fences output on ${boundary}`, async t => {
    const fixture = mountedNativeFixture(t);
    await fixture.publish(nativeRuntime);
    const { mounted, confirmation } = await pendingWriter(fixture);
    const read = fixture.park("terminal_read");
    const initial = fixture.park("local_inventory");
    const streaming = mounted.run();
    await read.entered;
    if (boundary === "deadline") t.mock.timers.enable({ apis: ["setTimeout"] });
    confirmation.reject(Error("Terminal candidate denied"));
    await initial.entered;
    if (boundary === "close") fixture.close();
    if (boundary === "replacement") await fixture.publish({ ...nativeRuntime, pane_id: "%3", pane_pid: 43 });
    if (boundary === "close" || boundary === "replacement") {
      assert.equal(mounted.update(), "stale");
      assert.equal(fixture.counts("terminal_detach").length, 1);
    }
    if (boundary === "failed inventory") initial.reject(Error("native inventory unavailable"));
    else if (boundary === "malformed inventory") initial.resolve({ agent_pid: 12, runtimes: [{}] });
    else if (boundary === "duplicate runtime") initial.resolve({ agent_pid: 12, runtimes: [nativeRuntime, nativeRuntime] });
    else if (boundary === "unverified inventory") initial.resolve(inventory({ ...nativeRuntime, operation_id: null, workspace_id: null }));
    else if (boundary === "missing inventory") initial.resolve({ agent_pid: 12, runtimes: [] });
    else initial.resolve(inventory(nativeRuntime));
    if (boundary === "failed read") read.reject(Error("native read unavailable"));
    else if (boundary === "malformed read") read.resolve({ data: [256] });
    else if (boundary === "non-EOF close") read.resolve(nativeClosure({ reason: "overflow", high_water: 16 }));
    else if (boundary === "writable read") read.resolve(nativeData([65], nativeAttachment(firstView)));
    else if (boundary === "changed status") read.resolve({
      ...nativeData([65]), status: nativeAttachment(firstView, nativeAgent, { ...nativeTarget, process_start: 999 }).status,
    });
    else if (boundary === "geometry boundary") {
      const status = nativeAttachment(firstView).status;
      const epoch = { agent: nativeAgent, owner: nativeOwner };
      const grid = { size, sampled_at_us: 1 };
      read.resolve({ ...nativeData([]), geometry: {
        status: { ...status, epoch, committed: { size, revision: 1, intent: { epoch, id: fixtureId(24) } } },
        bridge_pty: grid,
        client: grid,
      } });
    } else if (boundary === "inconsistent grid") {
      const status = nativeAttachment(firstView).status;
      read.resolve({ ...nativeData([65]), status: {
        ...status, committed: { ...status.committed, size: { ...size, rows: size.rows + 1 } },
      } });
    } else if (boundary === "frame budget") {
      const excess = Array.from({ length: 17 }, () => fixture.park("terminal_read"));
      read.resolve(nativeData([65]));
      for (const next of excess) {
        await next.entered;
        next.resolve(nativeData([65]));
      }
    } else if (boundary === "deadline" || boundary === "disproved release") {
      const next = fixture.park("terminal_read");
      read.resolve(nativeData([65]));
      await next.entered;
      if (boundary === "deadline") {
        t.mock.timers.tick(10_000);
        assert.equal(mounted.scope.active, false);
        next.resolve(nativeData([]));
      } else {
        const final = fixture.park("local_inventory");
        next.resolve(nativeClosure({ reason: "eof" }));
        await final.entered;
        assert.deepEqual(mounted.frames, []);
        final.resolve(inventory({ ...nativeRuntime, operation_id: fixtureId(24) }));
      }
    } else read.resolve(nativeData([65]));
    await streaming;
    await attemptMutations(mounted);
    assert.equal(mounted.completed(), 0);
    assert.equal(mounted.scope.active, false);
    assert.equal(mounted.disposed(), true);
    assert.deepEqual(mounted.frames, []);
    assert.equal(fixture.counts("terminal_detach").length, 1);
    assert.deepEqual(mutatingCommands(fixture), []);
  });
}

for (const outcome of ["success", "failure"] as const) {
  test(`mounted writer ignores late ${outcome} after abandoning its reader`, async t => {
    const fixture = mountedNativeFixture(t);
    await fixture.publish(nativeRuntime);
    const { mounted, confirmation } = await pendingWriter(fixture);
    const read = fixture.park("terminal_read");
    const streaming = mounted.run();
    await read.entered;
    fixture.select(secondTab);
    mounted.update();
    if (outcome === "success") confirmation.resolve(undefined);
    else confirmation.reject(Error("late rejection"));
    await mounted.confirmation.settled;
    read.resolve(nativeData([65], nativeAttachment(firstView)));
    await streaming;
    assert.equal(mounted.confirmation.confirmed, false);
    assert.equal(mounted.scope.active, false);
    assert.deepEqual(fixture.counts("local_inventory"), []);
    assert.equal(fixture.counts("terminal_detach").length, 1);
    assert.deepEqual(mounted.frames, []);
    assert.deepEqual(mutatingCommands(fixture), []);
  });
}

for (const unknown of [false, true]) {
  test(`inventory-first restart proves the original pane and ${unknown ? "keeps an unknown delivery held" : "restores fresh control without replay"}`, async t => {
    const fixture = mountedNativeFixture(t);
    await fixture.publish(nativeRuntime);
    const original = await connectFixture(fixture, "ordinary");
    const live = fixture.park("terminal_read");
    const parked = fixture.park("terminal_read");
    const originalRead = original.run();
    assert.deepEqual(await live.entered, { viewId: firstView });
    live.resolve(nativeData([65], nativeAttachment(firstView)));
    assert.deepEqual(await parked.entered, { viewId: firstView });
    assert.equal(original.scope.canWrite, true);
    const predecessor = fixture.park("terminal_input");
    const sending = original.scope.send(Uint8Array.of(1));
    assert.deepEqual(await predecessor.entered, { viewId: firstView, data: [1], incarnation: nativeIncarnation });
    const queuedKey = original.scope.send(Uint8Array.of(2));
    const queuedPaste = original.scope.paste(Uint8Array.of(3));
    original.scheduleLayout();

    const rollover = await fixture.publish(nativeRuntime, 13);
    assert.equal(rollover.mode, "rollover");
    assert.equal(rollover.key, original.binding.mountKey);
    assert.equal(original.scope.canWrite, false);
    await original.scope.send(Uint8Array.of(4));
    await original.flushResize();
    assert.equal(original.update(), "stale");
    assert.equal(original.layoutScheduled(), false);
    assert.equal(original.disposed(), true);
    assert.deepEqual(fixture.counts("terminal_detach"), [{ viewId: firstView, failure: undefined }]);
    assert.equal(fixture.binding(), original.binding);

    const observer = await connectFixture(fixture, "observer", nativeAttachment(observedView, restartedAgent));
    assert.deepEqual(fixture.counts("terminal_attach"), [{ runtimeId }, { runtimeId, observer: true }]);
    assert.deepEqual(fixture.counts("terminal_confirm_writer"), [writerAssertions(firstView)]);
    assert.deepEqual(fixture.calls.slice(-2).map(call => call.command), ["terminal_attach", "local_inventory"]);
    assert.notEqual(observer.binding.terminal.view_id, original.binding.terminal.view_id);
    assert.notEqual(observer.binding.terminal.agent_epoch, original.binding.terminal.agent_epoch);
    assert.deepEqual(observer.binding.terminal.target, original.binding.terminal.target);
    assert.equal(observer.binding.identity.agentPid, 13);
    if (unknown) parked.reject(Error("predecessor detached"));
    else parked.resolve(nativeData([90], nativeAttachment(firstView)));
    await originalRead;
    assert.deepEqual(original.frames, [[65]]);
    assert.equal(fixture.binding(), observer.binding);
    assert.equal(fixture.state(), "bound");
    assert.deepEqual(mutatingCommands(fixture).map(call => call.command), ["terminal_input"]);

    if (unknown) predecessor.reject(Error("delivery unknown"));
    else predecessor.resolve(undefined);
    await Promise.all([sending, queuedKey, queuedPaste]);
    if (unknown) {
      assert.equal(fixture.delivery.held, true);
      const read = fixture.park("terminal_read");
      const ended = fixture.park("terminal_read");
      const streaming = observer.run();
      assert.deepEqual(await read.entered, { viewId: observedView });
      read.resolve(nativeData([66], nativeAttachment(observedView, restartedAgent), newIncarnation));
      await ended.entered;
      assert.deepEqual(observer.frames, [[66]]);
      assert.equal(observer.scope.canWrite, false);
      await observer.scope.send(Uint8Array.of(5));
      await observer.scope.paste(Uint8Array.of(6));
      ended.resolve(nativeClosure({ reason: "detached" }));
      await streaming;
      assert.deepEqual(mutatingCommands(fixture).map(call => call.command), ["terminal_input"]);
      return;
    }

    assert.equal(observer.update(), "stale");
    const restored = await connectFixture(fixture, "ordinary", nativeAttachment(finalView, restartedAgent));
    assert.deepEqual(fixture.counts("terminal_attach")[2], { runtimeId, restoration: {
      previous: observer.binding.terminal, agent_pid: 13, session_id: nativeRuntime.session_id,
      operation_id: nativeRuntime.operation_id,
    } });
    assert.deepEqual(fixture.counts("terminal_confirm_writer"), [writerAssertions(firstView),
      writerAssertions(finalView, nativeRuntime, restartedAgent, 13)]);
    assert.equal(restored.scope.canWrite, false);
    const granted = fixture.park("terminal_read");
    const ended = fixture.park("terminal_read");
    const streaming = restored.run();
    await granted.entered;
    granted.resolve(nativeData([67], nativeAttachment(finalView, restartedAgent), newIncarnation));
    await ended.entered;
    const fresh = fixture.park("terminal_input");
    const freshSend = restored.scope.send(Uint8Array.of(7));
    assert.deepEqual(await fresh.entered, { viewId: finalView, data: [7], incarnation: newIncarnation });
    fresh.resolve(undefined);
    await freshSend;
    ended.resolve(nativeClosure({ reason: "eof" }));
    await streaming;
    assert.deepEqual(fixture.counts("terminal_input"), [
      { viewId: firstView, data: [1], incarnation: nativeIncarnation },
      { viewId: finalView, data: [7], incarnation: newIncarnation },
    ]);
    assert.deepEqual(mutatingCommands(fixture).map(call => call.command), ["terminal_input", "terminal_input"]);
  });
}

for (const backedByStatus of [false, true]) {
  test(`explicit same-row retired reopen retains the target through ${backedByStatus ? "create status" : "inventory origin"}`, async t => {
    const row: RuntimeInfo = backedByStatus ? nativeRuntime : {
      ...nativeRuntime, origin: "legacy", operation_id: null, workspace_id: null,
    };
    const fixture = mountedNativeFixture(t, row);
    await fixture.publish(row);
    const original = await connectFixture(fixture, "ordinary");
    original.update();
    original.scope.retire();
    assert.equal(fixture.state(), "retired");
    const operation: LocalCreate = {
      reference: createdRef, workspace_id: fixtureId(3), presented: true, profile: "codex",
      disposition: { result: "launched", current: "live", readiness: "unobserved", runtime: row },
    };
    const exposure: CreateExposure | undefined = backedByStatus ? {
      runtimeId, sessionId: row.session_id, operationId: fixtureId(4), reference: createdRef, state: "presented",
    } : undefined;
    const status = backedByStatus ? { operations: [operation], issue: null } : null;
    assert.deepEqual(explicitTerminalOpen(status, row, exposure, fixture.binding(), fixture.state()), {
      decision: backedByStatus ? operation : "inventory", retry: true,
    });
    for (const changed of [
      { ...row, session_id: fixtureId(20) }, { ...row, pane_id: "%3" }, { ...row, pane_pid: 43 },
      { ...row, workspace_id: fixtureId(21) },
    ]) {
      assert.deepEqual(explicitTerminalOpen(status, changed, exposure, fixture.binding(), fixture.state()),
        { decision: "blocked", retry: false });
    }
    const replacement = fixture.park("terminal_attach");
    const refused = fixture.connect("ordinary");
    assert.ok(await replacement.entered);
    replacement.resolve(nativeAttachment(finalView, nativeAgent, { ...nativeTarget, process_start: 124 }));
    await assert.rejects(refused, /Terminal attachment identity changed/);
    assert.equal(fixture.binding(), original.binding);
    const reopened = await connectFixture(fixture, "ordinary", nativeAttachment(observedView));
    assert.deepEqual(reopened.binding.terminal.target, original.binding.terminal.target);
    assert.deepEqual(fixture.counts("terminal_attach")[2], { runtimeId, restoration: {
      previous: original.binding.terminal, agent_pid: 12, session_id: row.session_id, operation_id: row.operation_id,
    } });
    assert.equal(reopened.scope.canWrite, false);
    assert.deepEqual(mutatingCommands(fixture), []);
  });
}

test("rollover rejects replacement proofs, stale inventory and canceled mounted attempts", async t => {
  const fixture = mountedNativeFixture(t);
  await fixture.publish(nativeRuntime);
  const original = await connectFixture(fixture, "ordinary");
  await fixture.publish(nativeRuntime, 13);
  original.update();
  const replacements = [
    { ...nativeTarget, runtime_id: secondTab }, { ...nativeTarget, generation: fixtureId(23) },
    { ...nativeTarget, session: "$2" }, { ...nativeTarget, window: "@2" },
    { ...nativeTarget, pane: "%3" }, { ...nativeTarget, pid: 43 }, { ...nativeTarget, process_start: 124 },
  ];
  const probe = async (sample: ReturnType<typeof nativeAttachment>, intervene?: () => unknown) => {
    const proof = fixture.park("terminal_attach");
    const request = fixture.connect("observer");
    assert.deepEqual(await proof.entered, { runtimeId, observer: true });
    await intervene?.();
    proof.resolve(sample);
    return request;
  };
  for (const replacement of replacements) {
    await assert.rejects(probe(nativeAttachment(observedView, restartedAgent, replacement)), /Terminal attachment identity changed/);
    assert.equal(fixture.binding(), original.binding);
  }
  await assert.rejects(probe(nativeAttachment(firstView, restartedAgent)), /Terminal attachment identity changed/);
  await assert.rejects(probe(nativeAttachment(observedView, nativeAgent)), /Terminal attachment identity changed/);
  assert.equal(await probe(nativeAttachment(observedView, restartedAgent), () => fixture.nextInventory(nativeRuntime, 14)), undefined);
  assert.equal(await probe(nativeAttachment(observedView, restartedAgent), () => fixture.publish(nativeRuntime, 14)), undefined);
  await fixture.publish(nativeRuntime, 13);
  assert.equal(await probe(nativeAttachment(observedView, restartedAgent), () => fixture.publish({
    ...nativeRuntime, origin: "managed", operation_id: null, workspace_id: null,
  }, 13)), undefined);
  await fixture.publish(nativeRuntime, 13);
  assert.equal(await probe(nativeAttachment(observedView, restartedAgent), () => fixture.select(secondTab)), undefined);
  fixture.select(runtimeId);
  assert.equal(await probe(nativeAttachment(observedView, restartedAgent), () => fixture.retireAttempt()), undefined);
  const finalProof = fixture.park("terminal_attach");
  const finalSample = fixture.park("local_inventory");
  const canceled = fixture.connect("observer");
  await finalProof.entered;
  finalProof.resolve(nativeAttachment(observedView, restartedAgent));
  await finalSample.entered;
  fixture.close();
  finalSample.resolve(inventory(nativeRuntime, 13));
  assert.equal(await canceled, undefined);
  assert.equal(fixture.binding(), original.binding);
  assert.equal(fixture.selected().key, undefined);
  assert.equal(fixture.counts("terminal_detach").length, replacements.length + 8);
  assert.equal(fixture.counts("terminal_detach").filter(args => (args as { viewId: string }).viewId === firstView).length, 1);
  assert.equal(fixture.counts("terminal_read").length, 0);
  assert.deepEqual(mutatingCommands(fixture), []);
});

test("parked read after inventory exit renders the final FIFO and one EOF on the retained tab", async t => {
  const fixture = mountedNativeFixture(t);
  await fixture.publish(nativeRuntime);
  const mounted = await connectFixture(fixture, "ordinary");
  const first = fixture.park("terminal_read");
  const finalFirst = fixture.park("terminal_read");
  const finalSecond = fixture.park("terminal_read");
  const eof = fixture.park("terminal_read");
  const streaming = mounted.run();
  await first.entered;
  first.resolve(nativeData([65], nativeAttachment(firstView)));
  await finalFirst.entered;
  const input = fixture.park("terminal_input");
  const sending = mounted.scope.send(Uint8Array.of(1));
  await input.entered;
  const queuedKey = mounted.scope.send(Uint8Array.of(2));
  const queuedPaste = mounted.scope.paste(Uint8Array.of(3));
  mounted.scheduleLayout();
  const exited = { ...nativeRuntime, exited: true, pane_pid: null };
  const panel = await fixture.publish(exited);
  assert.equal(panel.mode, "draining");
  assert.equal(panel.outputOnly, mounted.binding);
  assert.equal(panel.intent, undefined);
  assert.equal(mounted.scope.canWrite, false);
  await mounted.flushResize();
  assert.equal(mounted.update(), "draining");
  assert.equal(mounted.layoutScheduled(), false);
  fixture.select(secondTab);
  assert.equal(fixture.selected().key, panel.key);

  const writing = deferred<void>();
  const rendered = deferred<void>();
  mounted.beforeRender(() => { rendered.resolve(); return writing.promise; });
  finalFirst.resolve(nativeData([66], nativeAttachment(firstView)));
  await rendered.promise;
  assert.equal(fixture.counts("terminal_read").length, 2);
  assert.equal(mounted.displayed.options.disableStdin, true);
  assert.equal(mounted.scope.canWrite, false);
  mounted.beforeRender(async () => {});
  writing.resolve();
  await finalSecond.entered;
  finalSecond.resolve(nativeData([67, 27, 91, 54, 110]));
  await eof.entered;
  eof.resolve(nativeClosure({ reason: "eof" }));
  await streaming;
  input.resolve(undefined);
  await Promise.all([sending, queuedKey, queuedPaste]);
  assert.deepEqual(mounted.frames, [[65], [66], [67, 27, 91, 54, 110]]);
  assert.equal(mounted.displayed.buffer.active.getLine(0)?.translateToString(true), "ABC");
  assert.equal(mounted.completed(), 1);
  assert.equal(mounted.closed(), 0);
  assert.equal(mounted.disposed(), false);
  assert.equal(mounted.scope.active, false);
  assert.equal(fixture.selected().mode, "completed");
  fixture.select(runtimeId);
  assert.equal(fixture.selected().key, panel.key);
  assert.equal(fixture.selected().outputOnly, mounted.binding);
  assert.equal(fixture.selected().intent, undefined);
  assert.deepEqual(fixture.counts("terminal_detach"), [{ viewId: firstView, failure: undefined }]);
  assert.equal(fixture.counts("terminal_read").length, 4);
  assert.equal(fixture.counts("terminal_attach").length, 1);
  assert.deepEqual(mutatingCommands(fixture).map(call => call.command), ["terminal_input"]);
});

async function closeLiveTerminalView(fixture: MountedFixture, holdDelivery = false) {
  const mounted = await connectFixture(fixture, "ordinary");
  const first = fixture.park("terminal_read");
  const final = fixture.park("terminal_read");
  const eof = fixture.park("terminal_read");
  const streaming = mounted.run();
  await first.entered;
  first.resolve(nativeData([65], nativeAttachment(firstView)));
  await final.entered;
  let finishInput: (() => Promise<unknown>) | undefined;
  if (holdDelivery) {
    const input = fixture.park("terminal_input");
    const sent = mounted.scope.send(Uint8Array.of(1));
    await input.entered;
    const queued = mounted.scope.send(Uint8Array.of(2));
    const paste = mounted.scope.paste(Uint8Array.of(3));
    finishInput = () => {
      input.reject(Error("delivery unknown"));
      return Promise.all([sent, queued, paste]);
    };
  }
  final.resolve(nativeData([66, 27, 91, 54, 110]));
  await eof.entered;
  eof.resolve(nativeClosure({ reason: "eof" }));
  await streaming;
  await finishInput?.();
  assert.equal(mounted.completed(), 1);
  assert.equal(mounted.closed(), 0);
  assert.equal(mounted.disposed(), false);
  assert.equal(mounted.scope.canWrite, false);
  assert.equal(mounted.displayed.options.disableStdin, true);
  assert.deepEqual(mounted.frames, [[65], [66, 27, 91, 54, 110]]);
  assert.equal(mounted.displayed.buffer.active.getLine(0)?.translateToString(true), "AB");
  assert.deepEqual(fixture.counts("terminal_detach"), [{ viewId: firstView, failure: undefined }]);
  assert.equal(fixture.counts("terminal_read").length, 3);
  return mounted;
}

test("catalog impairment keeps an adopted observer readable under an input hold", async t => {
  const fixture = mountedNativeFixture(t);
  await fixture.publish(nativeRuntime);
  const original = await closeLiveTerminalView(fixture, true);
  assert.equal(fixture.delivery.held, true);
  assert.equal(fixture.requestReconnect(), true);
  const mounted = await connectFixture(fixture, "observer", nativeAttachment(observedView));
  const renderer = mounted.displayed;
  const effect = fixture.effect();
  const mutations = mutatingCommands(fixture);
  const first = fixture.park("terminal_read");
  const impaired = fixture.park("terminal_read");
  const restored = fixture.park("terminal_read");
  const end = fixture.park("terminal_read");
  const stream = mounted.run();
  const sample = nativeAttachment(observedView);
  assert.deepEqual(await first.entered, { viewId: observedView });
  first.resolve(nativeData([65], sample));
  assert.deepEqual(await impaired.entered, { viewId: observedView });
  assert.equal(mounted.rendererOpened(), true);
  assert.equal(fixture.binding(), mounted.binding);
  assert.equal(original.disposals(), 1);

  const observing = await fixture.refreshMounted(degradedRuntime);
  assert.equal(observing.mode, "observe");
  assert.equal(observing.observation, mounted.binding);
  assert.deepEqual(fixture.effect(), effect);
  assert.equal(fixture.entry(), undefined);
  assert.equal(await fixture.connect(), undefined);
  assert.equal(fixture.requestReconnect(), false);
  assert.equal(mounted.update(), "observing");
  await attemptMutations(mounted);
  impaired.resolve(nativeData([66], sample));
  assert.deepEqual(await restored.entered, { viewId: observedView });
  assert.equal(renderer.buffer.active.getLine(0)?.translateToString(true), "AB");

  await fixture.refreshMounted(nativeRuntime);
  assert.deepEqual(fixture.effect(), effect);
  restored.resolve(nativeData([67], sample));
  assert.deepEqual(await end.entered, { viewId: observedView });
  assert.equal(renderer.buffer.active.getLine(0)?.translateToString(true), "ABC");
  assert.deepEqual(mounted.frames, [[65], [66], [67]]);
  assert.equal(mounted.displayed, renderer);
  assert.equal(mounted.disposals(), 0);
  assert.equal(mounted.scope.viewId, observedView);
  assert.equal(fixture.delivery.held, true);
  assert.equal(mounted.scope.canWrite, false);
  await attemptMutations(mounted);
  assert.deepEqual(mutatingCommands(fixture), mutations);
  assert.deepEqual(fixture.counts("terminal_confirm_writer"), [writerAssertions(firstView)]);
  assert.deepEqual(fixture.counts("terminal_attach"), [{ runtimeId }, { runtimeId, observer: true }]);
  assert.deepEqual(fixture.counts("terminal_detach"), [{ viewId: firstView, failure: undefined }]);
  end.resolve(nativeClosure({ reason: "detached" }));
  await stream;
});

const reconnectRoutes = ["Reconnect button", "same sidebar row with create status", "same sidebar row with inventory origin"] as const;
type ReconnectRoute = typeof reconnectRoutes[number];

function requestRetainedReconnect(fixture: MountedFixture, route: ReconnectRoute, row: RuntimeInfo) {
  if (route === "Reconnect button") {
    assert.equal(explicitClosedReconnect(fixture.selected()), fixture.binding());
    return fixture.requestReconnect();
  }
  if (route === "same sidebar row with inventory origin") return fixture.requestReconnect({ row, status: null });
  const operation: LocalCreate = {
    reference: createdRef, workspace_id: fixtureId(3), presented: true, profile: "codex",
    disposition: { result: "launched", current: "live", readiness: "unobserved", runtime: row },
  };
  return fixture.requestReconnect({
    row, status: { operations: [operation], issue: null },
    exposure: { runtimeId, sessionId: row.session_id, operationId: fixtureId(4), reference: createdRef, state: "presented" },
  });
}

function restoration(previous: BoundTerminal, agentPid: number, row: RuntimeInfo) {
  return { runtimeId, restoration: {
    previous: previous.terminal, agent_pid: agentPid, session_id: row.session_id, operation_id: row.operation_id,
  } };
}

for (const successor of [false, true]) {
  for (const held of [false, true]) {
    for (const route of reconnectRoutes) {
      const agentLabel = successor ? "successor-agent" : "same-agent";
      const outcome = held ? "keeps unknown delivery read-only" : "restores ordinary input";
      test(`mounted retained ${agentLabel} reconnect ${outcome} from the ${route}`, async t => {
        const row: RuntimeInfo = route === "same sidebar row with inventory origin"
          ? { ...nativeRuntime, origin: "legacy", operation_id: null, workspace_id: null } : nativeRuntime;
        const fixture = mountedNativeFixture(t, row);
        await fixture.publish(row);
        const original = await closeLiveTerminalView(fixture, held);
        const initialMutations = mutatingCommands(fixture);
        const pid = successor ? 13 : 12;
        const agent = successor ? restartedAgent : nativeAgent;
        const owner = successor ? fixtureId(25) : nativeOwner;
        await fixture.publish(row, pid);
        assert.equal(fixture.selected().mode, "view-closed");
        assert.equal(fixture.entry(), undefined);
        assert.equal(await fixture.connect(), undefined);
        fixture.select(secondTab);
        assert.equal(fixture.selected().outputOnly, original.binding);
        assert.equal(fixture.requestReconnect(), false);
        fixture.select(runtimeId);
        assert.equal(fixture.entry(), undefined);
        assert.equal(fixture.counts("terminal_attach").length, 1);
        assert.equal(requestRetainedReconnect(fixture, route, row), true);
        const attempt = fixture.record()?.attempt;
        assert.equal(fixture.selected().intent?.reconnect, true);

        let previous = original.binding;
        let view = observedView;
        let retiringObserver: ReturnType<MountedFixture["park"]> | undefined;
        if (successor && !held) {
          assert.equal(fixture.entry(), "observer");
          const proof = fixture.park("terminal_attach");
          const fresh = fixture.park("local_inventory");
          retiringObserver = fixture.park("terminal_detach");
          const opening = fixture.connect();
          assert.deepEqual(await proof.entered, { runtimeId, observer: true });
          proof.resolve(nativeAttachment(observedView, agent));
          await fresh.entered;
          assert.equal(fixture.binding(), original.binding);
          assert.equal(original.disposals(), 0);
          fresh.resolve(inventory(row, pid));
          const observer = await opening;
          assert.ok(observer);
          assert.equal(observer.proofOnly, true);
          assert.equal(observer.rendererOpened(), false);
          assert.deepEqual(await retiringObserver.entered, { viewId: observedView, failure: undefined });
          assert.equal(fixture.record()?.attempt, attempt);
          assert.equal(fixture.selected().intent?.reconnect, true);
          assert.equal(fixture.selected().outputOnly, original.binding);
          assert.deepEqual(observer.binding.terminal.target, original.binding.terminal.target);
          assert.equal(observer.binding.terminal.agent_epoch, restartedAgent);
          assert.equal(fixture.binding(), observer.binding);
          assert.equal(fixture.state(), "proved");
          assert.equal(original.disposals(), 0);
          assert.equal(fixture.counts("terminal_confirm_writer").length, 1);
          assert.equal(fixture.counts("terminal_read").length, 3);
          previous = observer.binding;
          view = finalView;
        }

        assert.equal(fixture.entry(), held ? "observer" : "ordinary");
        const proof = fixture.park("terminal_attach");
        const fresh = fixture.park("local_inventory");
        const confirmation = held ? undefined : fixture.park("terminal_confirm_writer");
        const opening = fixture.connect();
        if (retiringObserver) {
          await Promise.resolve();
          assert.equal(fixture.counts("terminal_attach").length, 2);
          retiringObserver.resolve(undefined);
        }
        assert.deepEqual(await proof.entered, held ? { runtimeId, observer: true } : restoration(previous, pid, row));
        proof.resolve(nativeAttachment(view, agent));
        await fresh.entered;
        assert.equal(fixture.selected().intent?.reconnect, true);
        assert.equal(fixture.selected().outputOnly, original.binding);
        assert.equal(original.displayed.buffer.active.getLine(0)?.translateToString(true), "AB");
        assert.equal(original.disposals(), 0);
        fresh.resolve(inventory(row, pid));
        const reopened = await opening;
        assert.ok(reopened);
        assert.notEqual(reopened.displayed, original.displayed);
        assert.equal(reopened.rendererOpened(), false);
        assert.equal(original.disposals(), 0);
        assert.equal(fixture.record()?.attempt, attempt);
        assert.equal(fixture.selected().intent?.reconnect, true);
        assert.equal(fixture.binding(), reopened.binding);
        assert.deepEqual(reopened.binding.terminal.target, original.binding.terminal.target);
        assert.equal(reopened.binding.terminal.view_id, view);
        assert.equal(reopened.binding.terminal.agent_epoch, agent);
        assert.equal(reopened.binding.identity.agentPid, pid);
        assert.equal(reopened.scope.canWrite, false);

        const first = fixture.park("terminal_read");
        const next = fixture.park("terminal_read");
        const finish = fixture.park("terminal_read");
        const streaming = reopened.run();
        assert.deepEqual(await first.entered, { viewId: view });
        await attemptMutations(reopened);
        assert.deepEqual(mutatingCommands(fixture), initialMutations);
        if (held) {
          first.resolve(nativeData([67]));
          await next.entered;
          assert.equal(fixture.delivery.held, true);
          assert.equal(reopened.scope.canWrite, false);
          await attemptMutations(reopened);
          next.resolve(nativeData([]));
        } else {
          assert.deepEqual(await confirmation?.entered, writerAssertions(view, row, agent, pid));
          confirmation?.resolve(undefined);
          await reopened.confirmation.settled;
          assert.equal(reopened.confirmation.confirmed, true);
          assert.equal(reopened.scope.canWrite, false);
          first.resolve(nativeData([], nativeAttachment(view, agent), newIncarnation, owner));
          await next.entered;
          assert.equal(reopened.scope.canWrite, false);
          assert.equal(original.disposals(), 0);
          assert.equal(fixture.selected().intent?.reconnect, true);
          await attemptMutations(reopened);
          assert.deepEqual(mutatingCommands(fixture), initialMutations);
          next.resolve(nativeData([], nativeAttachment(view, agent), newIncarnation, owner));
        }
        await finish.entered;
        assert.equal(original.disposals(), 1);
        assert.equal(reopened.rendererOpened(), true);
        assert.equal(fixture.selected().mode, "live");
        assert.equal(fixture.selected().intent?.reconnect, undefined);
        assert.equal(fixture.selected().outputOnly, undefined);
        assert.equal(reopened.scope.canWrite, !held);
        if (!held) {
          const input = fixture.park("terminal_input");
          const sent = reopened.scope.send(Uint8Array.of(70));
          assert.deepEqual(await input.entered, { viewId: view, data: [70], incarnation: newIncarnation });
          input.resolve(undefined);
          await sent;
        }
        const expectedMutationCount = initialMutations.length + (held ? 0 : 1);
        assert.equal(mutatingCommands(fixture).length, expectedMutationCount);
        assert.deepEqual(fixture.counts("terminal_confirm_writer"), [
          writerAssertions(firstView, row), ...(held ? [] : [writerAssertions(view, row, agent, pid)]),
        ]);
        assert.deepEqual(fixture.counts("terminal_attach"), [
          { runtimeId }, ...(successor && !held ? [{ runtimeId, observer: true }] : []),
          held ? { runtimeId, observer: true } : restoration(previous, pid, row),
        ]);
        assert.deepEqual(fixture.calls.slice(fixture.calls.findIndex(call => call.command === "terminal_detach") + 1).map(call => call.command), [
          ...(successor && !held ? ["terminal_attach", "local_inventory", "terminal_detach"] : []),
          "terminal_attach", "local_inventory", ...(held ? [] : ["terminal_confirm_writer"]),
          "terminal_read", "terminal_read", "terminal_read", ...(held ? [] : ["terminal_input"]),
        ]);
        finish.resolve(nativeClosure({ reason: "eof" }));
        await streaming;
        assert.equal(reopened.completed(), 1);
        assert.deepEqual(reopened.frames, held ? [[67]] : []);
        assert.equal(reopened.displayed.buffer.active.getLine(0)?.translateToString(true) ?? "", held ? "C" : "");
        assert.equal(original.disposals(), 1);
        assert.equal(mutatingCommands(fixture).length, expectedMutationCount);
      });
    }
  }
}

test("native view EOF before confirmed runtime exit retains the final screen without a fresh attach", async t => {
  const fixture = mountedNativeFixture(t);
  await fixture.publish(nativeRuntime);
  const mounted = await closeLiveTerminalView(fixture);
  assert.equal(fixture.selected().mode, "view-closed");
  assert.equal((await fixture.publish({ ...nativeRuntime, workspace_id: null, operation_id: null })).mode, "view-closed");
  assert.equal(fixture.requestReconnect(), false);
  const exited = { ...nativeRuntime, exited: true, pane_pid: null };
  assert.equal((await fixture.publish(exited)).mode, "completed");
  assert.equal(fixture.requestReconnect(), false);
  assert.equal(await fixture.connect("ordinary"), undefined);
  assert.equal(fixture.selected().outputOnly, mounted.binding);
  assert.equal(mounted.displayed.buffer.active.getLine(0)?.translateToString(true), "AB");
  assert.equal(fixture.counts("terminal_attach").length, 1);
  assert.deepEqual(mutatingCommands(fixture), []);
});

for (const stage of ["same-agent ordinary", "successor observer", "successor ordinary"] as const) {
  for (const boundary of [
    "close", "tab cancellation", "stale attempt", "runtime exit", "missing inventory",
    "stale fresh inventory", "inventory replacement", "server replacement", "failed proof",
  ] as const) {
    test(`retained reconnect drops the ${stage} candidate on ${boundary}`, async t => {
      const fixture = mountedNativeFixture(t);
      await fixture.publish(nativeRuntime);
      const original = await closeLiveTerminalView(fixture);
      const pid = stage === "same-agent ordinary" ? 12 : 13;
      const agent = pid === 12 ? nativeAgent : restartedAgent;
      await fixture.publish(nativeRuntime, pid);
      assert.equal(fixture.entry(), undefined);
      assert.equal(fixture.requestReconnect(), true);
      const observer = stage === "successor ordinary"
        ? await connectFixture(fixture, "observer", nativeAttachment(observedView, restartedAgent)) : undefined;
      const prior = observer?.binding ?? original.binding;
      const view = observer ? finalView : observedView;
      const mode = stage === "successor observer" ? "observer" : "ordinary";
      assert.equal(fixture.entry(), mode);
      assert.equal(original.disposals(), 0);

      const proof = fixture.park("terminal_attach");
      const reconnecting = fixture.connect();
      assert.deepEqual(await proof.entered, mode === "observer" ? { runtimeId, observer: true } : restoration(prior, pid, nativeRuntime));
      const before = fixture.counts("terminal_detach").length;
      let newer: TerminalRecord | undefined;
      if (boundary === "server replacement") {
        proof.resolve(nativeAttachment(view, agent, { ...nativeTarget, generation: fixtureId(23) }));
        await assert.rejects(reconnecting, /Terminal attachment identity changed/);
      } else if (boundary === "failed proof") {
        proof.reject(Error("native proof unavailable"));
        await assert.rejects(reconnecting, /native proof unavailable/);
      } else {
        const fresh = fixture.park("local_inventory");
        proof.resolve(nativeAttachment(view, agent));
        await fresh.entered;
        if (boundary === "close") fixture.close();
        if (boundary === "tab cancellation") {
          fixture.select(secondTab);
          fixture.select(runtimeId);
        }
        if (boundary === "stale attempt") {
          fixture.retireAttempt();
          assert.equal(fixture.requestReconnect(), true);
          newer = fixture.record();
        }
        if (boundary === "runtime exit") await fixture.publish({ ...nativeRuntime, exited: true, pane_pid: null }, pid);
        if (boundary === "missing inventory") await fixture.publish(null, pid);
        if (boundary === "inventory replacement") await fixture.publish({ ...nativeRuntime, pane_id: "%3", pane_pid: 43 }, pid);
        fresh.resolve(inventory(nativeRuntime, boundary === "stale fresh inventory" ? 14 : pid));
        assert.equal(await reconnecting, undefined);
      }
      const removeScreen = boundary === "close" || boundary === "inventory replacement" || boundary === "server replacement";
      assert.equal(original.disposals(), Number(removeScreen));
      assert.equal(fixture.selected().key, removeScreen ? undefined : original.binding.mountKey);
      assert.equal(fixture.selected().intent?.reconnect, newer ? true : undefined);
      if (newer) assert.equal(fixture.record(), newer);
      if (!removeScreen) assert.equal(original.displayed.buffer.active.getLine(0)?.translateToString(true), "AB");
      if (boundary === "failed proof" || boundary === "stale fresh inventory") assert.equal(fixture.requestReconnect(), true);
      assert.equal(fixture.counts("terminal_detach").length, before + (boundary === "failed proof" ? 0 : 1));
      assert.equal(fixture.counts("terminal_read").length, 3);
      assert.deepEqual(fixture.counts("terminal_confirm_writer"), [writerAssertions(firstView)]);
      assert.deepEqual(mutatingCommands(fixture), []);
    });
  }
}

for (const held of [false, true]) {
  for (const boundary of ["close", "tab change", "superseded attempt", "replacement"] as const) {
    test(`retained successor ${held ? "observer" : "ordinary"} ignores late render on ${boundary}`, async t => {
      const fixture = mountedNativeFixture(t);
      await fixture.publish(nativeRuntime);
      const original = await closeLiveTerminalView(fixture, held);
      const initialMutations = mutatingCommands(fixture);
      await fixture.publish(nativeRuntime, 13);
      assert.equal(fixture.requestReconnect(), true);
      const observer = await connectFixture(fixture, "observer", nativeAttachment(observedView, restartedAgent));
      const view = held ? observedView : finalView;
      let reopened = observer;
      let confirmation: ReturnType<MountedFixture["park"]> | undefined;
      if (!held) {
        const proof = fixture.park("terminal_attach");
        confirmation = fixture.park("terminal_confirm_writer");
        const opening = fixture.connect();
        assert.deepEqual(await proof.entered, restoration(observer.binding, 13, nativeRuntime));
        proof.resolve(nativeAttachment(view, restartedAgent));
        const boundCandidate = await opening;
        assert.ok(boundCandidate);
        reopened = boundCandidate;
        await confirmation.entered;
      }
      const read = fixture.park("terminal_read");
      const entered = deferred<void>();
      const release = deferred<void>();
      reopened.beforeConsume(() => { entered.resolve(); return release.promise; });
      const streaming = reopened.run();
      assert.deepEqual(await read.entered, { viewId: view });
      read.resolve(nativeData([65]));
      await entered.promise;
      assert.equal(original.disposals(), 0);
      assert.equal(fixture.selected().intent?.reconnect, true);
      let newer: TerminalRecord | undefined;
      if (boundary === "close") fixture.close();
      if (boundary === "tab change") fixture.select(secondTab);
      if (boundary === "replacement") await fixture.publish({ ...nativeRuntime, pane_id: "%3", pane_pid: 43 }, 13);
      if (boundary === "superseded attempt") {
        fixture.retireAttempt();
        assert.equal(fixture.requestReconnect(), true);
        newer = fixture.record();
      }
      confirmation?.resolve(undefined);
      await reopened.confirmation.settled;
      release.resolve();
      await streaming;
      assert.equal(original.disposals(), Number(boundary === "close" || boundary === "replacement"));
      assert.equal(reopened.rendererOpened(), false);
      assert.equal(reopened.scope.active, false);
      assert.equal(reopened.confirmation.confirmed, false);
      assert.deepEqual(reopened.frames, []);
      assert.equal(fixture.counts("terminal_detach").filter(args => (args as { viewId: string }).viewId === view).length, 1);
      if (newer) assert.equal(fixture.record(), newer);
      await attemptMutations(reopened);
      assert.deepEqual(mutatingCommands(fixture), initialMutations);
    });
  }
}

for (const boundary of ["close", "replacement", "runtime identity", "detached", "overflow", "geometry timeout", "geometry event"] as const) {
  test(`parked final read honors ${boundary} without completion or a fresh attach`, async t => {
    const fixture = mountedNativeFixture(t);
    await fixture.publish(nativeRuntime);
    const mounted = await connectFixture(fixture, "ordinary");
    const read = fixture.park("terminal_read");
    const exited = { ...nativeRuntime, exited: true, pane_pid: null };
    if (boundary === "geometry event") {
      assert.equal((await fixture.refreshMounted(exited)).outputOnly, mounted.binding);
    }
    const streaming = mounted.run();
    await read.entered;
    if (boundary !== "geometry event") await fixture.publish(exited);
    if (boundary === "close") fixture.close();
    if (boundary === "replacement") await fixture.publish({ ...nativeRuntime, pane_id: "%3", pane_pid: 43 });
    const sample = nativeAttachment(firstView);
    if (boundary === "detached") read.resolve(nativeClosure({ reason: "detached" }));
    else if (boundary === "overflow") read.resolve(nativeClosure({ reason: "overflow", high_water: 16 }));
    else if (boundary === "geometry timeout") read.resolve(nativeClosure({ reason: "geometry_timeout" }));
    else if (boundary === "runtime identity") {
      read.resolve(nativeData([88], nativeAttachment(firstView, nativeAgent, { ...nativeTarget, process_start: 999 })));
    } else if (boundary === "geometry event") {
      const epoch = { agent: nativeAgent, owner: nativeOwner };
      const grid = { size, sampled_at_us: 1 };
      const status = { ...sample.status, epoch, committed: { size, revision: 1, intent: { epoch, id: fixtureId(24) } } };
      read.resolve({ ...nativeData([]), geometry: { status, bridge_pty: grid, client: grid } });
    } else read.resolve(nativeData([88], sample));
    await streaming;
    assert.equal(mounted.disposed(), true);
    assert.equal(mounted.completed(), 0);
    assert.deepEqual(mounted.frames, []);
    assert.equal(fixture.selected().intent, undefined);
    assert.equal(fixture.selected().key, undefined);
    assert.equal(fixture.counts("terminal_read").length, 1);
    assert.equal(fixture.counts("terminal_attach").length, 1);
    assert.equal(fixture.counts("terminal_detach").length, 1);
    assert.deepEqual(mutatingCommands(fixture), []);
  });
}

test("unbound, retired or uncorroborated exited rows cannot drain or invoke attach", async t => {
  const exited = { ...nativeRuntime, exited: true, pane_pid: null };
  const fixture = mountedNativeFixture(t);
  assert.equal((await fixture.publish(exited)).mode, "exited");
  assert.equal(await fixture.connect("ordinary"), undefined);
  const expected = { sessionId: nativeRuntime.session_id, operationId: fixtureId(4) };
  const exact = { identity: { ...expected, workspaceId: fixtureId(3), agentPid: 12 }, mountKey: "retained",
    terminal: nativeAttachment(firstView).status.terminal };
  for (const sample of [
    inventory({ ...exited, pane_id: "%3" }), inventory({ ...exited, pane_pid: 43 }),
    inventory({ ...exited, session_id: secondTab }), inventory({ ...exited, workspace_id: secondTab }),
    inventory(exited, 13),
  ]) {
    const mounted = mountedTerminal(runtimeId, sample, expected, exact, false);
    assert.equal(mounted.key, undefined);
    assert.equal(mounted.intent, undefined);
    assert.equal(mounted.outputOnly, undefined);
  }
  const { pane_id, ...withoutPane } = exited;
  assert.equal(pane_id, exact.terminal.target.pane);
  const incomplete = mountedTerminal(runtimeId, inventory(withoutPane), expected, exact, false);
  assert.equal(incomplete.awaitingEvidence, true);
  assert.equal(incomplete.intent, undefined);
  assert.equal(incomplete.outputOnly, undefined);
  assert.equal(mountedTerminal(runtimeId, inventory(exited), expected, exact, false, "retired").key, undefined);
  assert.equal(fixture.counts("terminal_attach").length, 0);
});

const leasedHistorySource = fixtureId(41);
const w1History: SessionHistoryRow = {
  session_id: nativeRuntime.session_id, runtime_id: runtimeId, operation_id: fixtureId(4),
  workspace_id: fixtureId(3), workspace_label: "Shared project", display_name: null, provider: "codex",
  origin: "enrolled_w1", observation: "running", source_id: leasedHistorySource,
  original_owner: { ...inventory(nativeRuntime, 62), sourceId: leasedHistorySource },
};

function nativeHistoryRow(row: SessionHistoryRow) {
  const { source_id, session_id, runtime_id, operation_id, workspace_id } = row;
  return { ...row, can_stop: false, stop_operation: null, title_revision: 0,
    original_owner: row.original_owner && { source_id, session_id, runtime_id, operation_id, workspace_id,
      agent_pid: row.original_owner.agent_pid, pane_id: nativeRuntime.pane_id, pane_pid: nativeRuntime.pane_pid,
      width: nativeRuntime.width, height: nativeRuntime.height } };
}

function restoredFixture(t: TestContext, row = { ...w1History, origin: "managed", source_id: null, original_owner: null } as SessionHistoryRow,
  fromHistory = false) {
  const thirdTab = fixtureId(40);
  let saved = JSON.stringify({ version: 1, open: [thirdTab, secondTab, runtimeId], active: runtimeId, fontSize: 18, expanded: true });
  const store = new PresentationStore({ getItem: () => saved, setItem: (_, value) => { saved = value; } });
  const history = new Map([[row.session_id, row]]);
  const fixture = mountedNativeFixture(t, nativeRuntime, { history, ...(fromHistory ? {} : { store }) });
  async function beginAttach(mode: AttachmentMode, sample: ReturnType<typeof nativeAttachment>, request?: RestoredControl,
    pages?: { first?: ReturnType<typeof nativeHistoryRow>; last: unknown }) {
    const attach = fixture.park("terminal_attach");
    const status = fixture.park("terminal_status");
    const connected = fixture.connect(mode, request);
    const args = await attach.entered;
    const first = row.original_owner && fixture.park("local_session_product");
    const last = first && pages && fixture.park("local_session_product");
    const cursor = "0".repeat(32);
    attach.resolve(sample);
    if (first) {
      assert.deepEqual(await first.entered, { request: { op: "history", cursor: null } });
      first.resolve({ result: "history", next_cursor: last ? cursor : null, rows: [pages?.first ?? nativeHistoryRow(row)] });
    }
    assert.deepEqual(await status.entered, { viewId: sample.view_id });
    if (last) {
      assert.deepEqual(await last.entered, { request: { op: "history", cursor } });
      last.resolve(pages?.last);
    }
    return { connected, args, status };
  }
  return { ...fixture, store, beginAttach, thirdTab, historyRow: row };
}

test("a verified managed saved tab keeps its provider when the other History fields are unchanged", () => {
  const row: SessionHistoryRow = { ...w1History, origin: "managed", source_id: null, original_owner: null };
  const tab = { runtimeId, sessionId: nativeRuntime.session_id };
  const history = (claim: SessionHistoryRow) => new Map([[claim.session_id, claim]]);
  const sample = inventory(nativeRuntime);
  const verified = verifiedSavedTab(tab, history(row), sample);
  assert.equal(verified?.managedClaim, row);
  assert.equal(verified?.identity.provider, "codex");
  assert.equal(verifiedSavedTab(tab, history({ ...row, display_name: "New title" }), sample, undefined, row)?.identity.provider, "codex");
  assert.equal(verifiedSavedTab(tab, history({ ...row, provider: "claude_code" }), sample, undefined, row), undefined);
  assert.equal(verifiedSavedTab(tab, history({ ...row, provider: null }), sample, undefined, row), undefined);
});

test("a parked managed attach cannot cross an overtaken History claim revision", { timeout: 5000 }, async () => {
  const row: DesktopSessionHistoryRow = { ...w1History, origin: "managed", source_id: null, original_owner: null,
    title_revision: 0, can_stop: false, stop_operation: null };
  const tab = { runtimeId, sessionId: nativeRuntime.session_id };
  const views = { open: [runtimeId], active: runtimeId };
  const sample = inventory(nativeRuntime);
  const verified = verifiedSavedTab(tab, new Map([[row.session_id, row]]), sample);
  const reply = nativeAttachment(firstView);
  const detachments: string[] = [];
  const proof = deferred<readonly DesktopSessionHistoryRow[]>();
  const entered = deferred<void>();
  let revision = {};
  const connecting = attachCurrentTerminal(runtimeId, null, "observer",
    () => restoredTerminalPanel(views, tab, verified, undefined, 0, sample, true, false, revision).intent,
    () => true, () => true, Promise.resolve(), {
      async attach() { return reply; },
      async detach(view) { detachments.push(view); },
      async inventory() { return sample; },
      async terminalStatus() { return reply.status; },
      async history() { entered.resolve(); return proof.promise; },
    });
  await entered.promise;
  revision = {};
  proof.resolve([row]);
  assert.equal(await connecting, undefined);
  assert.deepEqual(detachments, [firstView]);
});

async function observeNativeReadiness(t: TestContext, fixture: MountedFixture,
  mounted: NonNullable<Awaited<ReturnType<MountedFixture["connect"]>>>) {
  const read = fixture.park("terminal_read");
  const pending = fixture.park("terminal_read");
  t.after(() => pending.resolve(nativeData([])));
  void mounted.run();
  await read.entered;
  read.resolve({ ...nativeData([]), observer_ready: true });
  await pending.entered;
  assert.equal(fixture.canRequestControl(), true);
}

test("saved lab tabs use the exact reconciled Session and Runtime and attach only on selection", async () => {
  const tab = { runtimeId, sessionId: nativeRuntime.session_id };
  const views = { open: [runtimeId, secondTab], active: runtimeId };
  const status: CreateStatus = { issue: null, operations: [] };
  assert.equal(inventoryOpen(status, nativeRuntime, undefined, "saved"), "inventory");
  const approved = { sessionId: tab.sessionId, operationId: nativeRuntime.operation_id! };
  const sample = inventory(nativeRuntime);
  assert.equal(verifiedLabSavedTab(tab, sample, undefined), undefined);
  assert.equal(verifiedLabSavedTab({ ...tab, sessionId: secondTab }, sample, undefined, approved), undefined);
  assert.equal(verifiedLabSavedTab({ ...tab, runtimeId: secondTab }, sample, undefined, approved), undefined);
  assert.equal(verifiedLabSavedTab(tab, sample, undefined, { ...approved, operationId: secondTab }), undefined);
  const exposure: CreateExposure = { ...approved, runtimeId, state: "presented", reference: createdRef };
  assert.equal(verifiedLabSavedTab(tab, sample, exposure)?.runtime, nativeRuntime);
  assert.equal(verifiedLabSavedTab(tab, sample, { ...exposure, state: "closed" }, approved), undefined);
  const verified = verifiedLabSavedTab(tab, sample, undefined, approved);
  assert.equal(verified?.runtime, nativeRuntime);
  const attempts: string[] = [];
  const reply = nativeAttachment(firstView);
  const attach = (views: SessionViews) => attachCurrentTerminal(runtimeId, null, "observer",
    () => restoredTerminalPanel(views, tab, verified, undefined, 0).intent, () => true, () => true,
    Promise.resolve(), {
      async attach(id, options) { attempts.push(id); assert.deepEqual(options, { observer: true }); return reply; },
      async detach() { assert.fail("unexpected detach"); },
      async inventory() { return sample; },
      async terminalStatus() { return reply.status; },
    });
  assert.equal(await attach({ ...views, active: secondTab }), undefined);
  const restored = await attach(views);
  assert.equal(restored?.binding.readOnly, true);
  assert.equal(restored?.binding.identity.sessionId, tab.sessionId);
  assert.equal(restored?.binding.terminal.target.runtime_id, tab.runtimeId);
  assert.deepEqual(attempts, [runtimeId]);
});

for (const [field, enrolled, conflictFirst, exactExit] of [
  ["runtime_id", false, true], ["runtime_id", false, false],
  ["runtime_id", false, true, true],
  ["operation_id", false, true], ["workspace_id", false, true],
  ["provider", false, true], ["provider", false, false],
  ["source_id", false, true], ["source_id", true, true], ["original_owner", true, true],
] as const) {
  test(`fresh same-Session History retires a ${enrolled ? "W1" : "local"} View with conflicting ${field} (${conflictFirst ? "conflict first" : "conflict last"}${exactExit ? ", exact exit" : ""})`, { timeout: 5000 }, async t => {
    const fixture = restoredFixture(t, enrolled ? w1History : undefined);
    await fixture.publish(nativeRuntime);
    const sample = nativeAttachment(firstView);
    const opening = await fixture.beginAttach("observer", sample);
    opening.status.resolve(sample.status);
    const mounted = await opening.connected;
    assert.ok(mounted);
    const saved = fixture.store.current;
    const first = fixture.park("terminal_read");
    const pending = fixture.park("terminal_read");
    const stream = mounted.run();
    await first.entered;
    first.resolve(nativeData([65]));
    await pending.entered;

    const history = fixture.historyRow;
    const conflict = field === "original_owner"
      ? { ...history, original_owner: { ...history.original_owner!, sourceId: secondTab } }
      : { ...history, [field]: field === "provider" ? "claude_code" : secondTab };
    const exact: SessionHistoryRow = exactExit ? { ...history, observation: "confirmed_exited" } : history;
    const claims = conflictFirst ? [conflict, exact] : [exact, conflict];
    assert.deepEqual(fixture.publishHistory(...claims), { mode: "missing" });
    assert.equal(fixture.state(), "changed");
    await attemptMutations(mounted);
    pending.resolve(nativeData([66]));
    await stream;

    assert.deepEqual(mounted.frames, [[65]]);
    assert.equal(mounted.scope.active, false);
    assert.equal(mounted.disposals(), 1);
    assert.deepEqual(fixture.counts("terminal_detach"), [{ viewId: firstView, failure: undefined }]);
    assert.deepEqual(fixture.store.current, saved);
    assert.equal(saved.views.active, runtimeId);
    assert.ok(saved.views.open.includes(runtimeId));
    assert.deepEqual(savedTab(fixture.store.current, runtimeId), {
      runtimeId, sessionId: nativeRuntime.session_id,
    });
    assert.equal(await fixture.connect(), undefined);
    assert.equal(fixture.requestControl(), false);
    assert.equal(fixture.counts("terminal_attach").length, 1);
    assert.deepEqual(fixture.counts("terminal_confirm_writer"), []);
    assert.deepEqual(mutatingCommands(fixture), []);
  });
}

for (const evidence of ["missing row", "runtime_id", "operation_id", "workspace_id", "source_id", "provider", "other Session"] as const) {
  test(`History with ${evidence} preserves bounded read-only observation`, { timeout: 5000 }, async t => {
    const enrolled = evidence === "source_id" || evidence === "provider";
    const fixture = restoredFixture(t, enrolled ? w1History : undefined);
    await fixture.publish(nativeRuntime);
    const sample = nativeAttachment(firstView);
    const opening = await fixture.beginAttach("observer", sample);
    opening.status.resolve(sample.status);
    const mounted = await opening.connected;
    assert.ok(mounted);
    if (!enrolled) await fixture.refreshMounted(null);
    const exit = { ...fixture.historyRow, observation: "confirmed_exited" as const };
    const panel = evidence === "missing row" ? fixture.loseHistory()
      : evidence === "other Session" ? fixture.publishHistory({ ...exit, session_id: secondTab, runtime_id: secondTab })
      : evidence === "provider" ? fixture.publishHistory({ ...exit, original_owner: null, provider: null })
      : fixture.publishHistory({ ...exit, [evidence]: null });

    assert.equal(fixture.state(), "bound");
    assert.equal(panel.key, mounted.binding.mountKey);
    assert.equal(panel.observation, mounted.binding);
    assert.equal(panel.outputOnly, undefined);
    assert.equal(panel.intent, undefined);
    assert.equal(mounted.scope.canWrite, false);
    await attemptMutations(mounted);
    assert.equal(await fixture.connect(), undefined);
    assert.equal(fixture.requestControl(), false);
    assert.equal(fixture.counts("terminal_attach").length, 1);
    assert.deepEqual(fixture.counts("terminal_detach"), []);
    assert.deepEqual(fixture.counts("terminal_confirm_writer"), []);
    assert.deepEqual(mutatingCommands(fixture), []);
  });
}

for (const order of ["history first", "inventory first"] as const) {
  test(`a restored View renders and keeps final output after ${order} exit evidence`, { timeout: 5000 }, async t => {
    const fixture = restoredFixture(t);
    await fixture.publish(nativeRuntime);
    const observerReply = nativeAttachment(firstView);
    const opening = await fixture.beginAttach("observer", observerReply);
    opening.status.resolve(observerReply.status);
    const observer = await opening.connected;
    assert.ok(observer);
    let mounted = observer;
    let sample = observerReply;
    const withControl = order === "history first";
    if (withControl) {
      await observeNativeReadiness(t, fixture, observer);
      assert.equal(fixture.requestControl(), true);
      sample = nativeAttachment(finalView);
      const preparing = await fixture.beginAttach("ordinary", sample);
      preparing.status.resolve(sample.status);
      const controller = await preparing.connected;
      assert.ok(controller);
      observer.scope.retire();
      mounted = controller;
    }

    const ack = withControl ? fixture.park("terminal_acknowledge_grid") : undefined;
    const grant = withControl ? fixture.park("terminal_confirm_writer") : undefined;
    const preGrant = withControl ? fixture.park("terminal_read") : undefined;
    const first = fixture.park("terminal_read");
    const output = fixture.park("terminal_read");
    const eof = fixture.park("terminal_read");
    const streaming = mounted.run();
    if (ack && grant && preGrant) {
      await ack.entered;
      const grid = { size, sampled_at_us: 1 };
      ack.resolve({ status: sample.status, bridge_pty: grid, client: grid });
      await grant.entered;
      grant.resolve(undefined);
      await mounted.confirmation.settled;
      assert.equal(mounted.confirmation.confirmed, true);
      await preGrant.entered;
      preGrant.resolve(nativeData([]));
    }
    await first.entered;
    first.resolve(nativeData([65], sample, nativeIncarnation));
    await output.entered;
    assert.equal(mounted.scope.canWrite, withControl);

    const historyExit = { ...fixture.historyRow, observation: "confirmed_exited" as const };
    const inventoryExit = { ...nativeRuntime, exited: true, pane_pid: null };
    if (order === "history first") {
      assert.equal(fixture.publishHistory(historyExit, { ...historyExit }, { ...historyExit, runtime_id: null }).mode, "draining");
      assert.equal((await fixture.refreshMounted({ ...inventoryExit, operation_id: null, workspace_id: null })).mode, "draining");
      assert.equal((await fixture.refreshMounted(inventoryExit)).mode, "draining");
    } else {
      assert.equal((await fixture.refreshMounted({ ...inventoryExit, operation_id: null, workspace_id: null })).mode, "draining");
      assert.equal(fixture.publishHistory(historyExit).mode, "draining");
    }
    assert.equal(mounted.scope.canWrite, false);
    assert.equal(fixture.selected().outputOnly, mounted.binding);
    assert.equal(fixture.selected().intent, undefined);
    output.resolve(nativeData([66, 27, 91, 54, 110]));
    await eof.entered;
    eof.resolve(nativeClosure({ reason: "eof" }));
    await streaming;
    assert.equal(mounted.completed(), 1);
    assert.equal(mounted.disposed(), false);
    assert.equal(mounted.displayed.buffer.active.getLine(0)?.translateToString(true), "AB");
    assert.equal(fixture.selected().mode, "completed");
    fixture.select(secondTab);
    assert.equal(fixture.selected().key, mounted.binding.mountKey);
    assert.equal(await fixture.connect(), undefined);
    assert.equal(fixture.counts("terminal_attach").length, withControl ? 2 : 1);
    assert.deepEqual(mutatingCommands(fixture).map(call => call.command), withControl ? ["terminal_acknowledge_grid"] : []);
  });
}

test("a conflicting pane retires the reader during a degraded inventory-first drain", async t => {
  const fixture = mountedNativeFixture(t);
  await fixture.publish(nativeRuntime);
  const mounted = await connectFixture(fixture, "ordinary");
  const live = fixture.park("terminal_read");
  const tail = fixture.park("terminal_read");
  const stream = mounted.run();
  await live.entered;
  live.resolve(nativeData([65]));
  await tail.entered;
  const exited = { ...degradedRuntime, exited: true, pane_pid: null };
  assert.equal((await fixture.refreshMounted(exited)).outputOnly, mounted.binding);
  await attemptMutations(mounted);
  assert.equal((await fixture.refreshMounted({ ...exited, pane_id: "%3" })).key, undefined);
  tail.resolve(nativeData([66]));
  await stream;
  assert.equal(fixture.state(), "changed");
  assert.deepEqual(mounted.frames, [[65]]);
  assert.equal(mounted.disposals(), 1);
  assert.equal(fixture.counts("terminal_attach").length, 1);
  assert.equal(fixture.counts("terminal_detach").length, 1);
  assert.deepEqual(mutatingCommands(fixture), []);
});

for (const confirmation of ["before EOF", "after EOF"] as const) {
  test(`an omitted Runtime keeps its reader for confirmed Stop ${confirmation}`, async t => {
    const fixture = mountedNativeFixture(t);
    await fixture.publish(nativeRuntime);
    const mounted = await connectFixture(fixture, "ordinary");
    const live = fixture.park("terminal_read");
    const tail = fixture.park("terminal_read");
    const eof = fixture.park("terminal_read");
    const stream = mounted.run();
    await live.entered;
    live.resolve(nativeData([65]));
    await tail.entered;

    const retained = await fixture.refreshMounted(null);
    assert.equal(retained.key, mounted.binding.mountKey);
    assert.equal(retained.observation, mounted.binding);
    assert.equal(fixture.state(), "bound");
    assert.equal(await fixture.connect(), undefined);
    await attemptMutations(mounted);
    const operation = { session_id: nativeRuntime.session_id, runtime_id: runtimeId, mutation_id: fixtureId(88) };
    assert.equal(fixture.confirmStop({ ...mounted.binding }, operation).mode, "observe");
    assert.equal(fixture.confirmStop(mounted.binding, { ...operation, runtime_id: secondTab }).mode, "observe");
    if (confirmation === "before EOF") {
      assert.equal(fixture.confirmStop(mounted.binding, operation).outputOnly, mounted.binding);
    }
    tail.resolve(nativeData([66], nativeAttachment(firstView)));
    await eof.entered;
    eof.resolve(nativeClosure({ reason: "eof" }));
    await stream;
    if (confirmation === "after EOF") {
      assert.equal(fixture.state(), "view-closed");
      assert.equal(fixture.confirmStop(mounted.binding, operation).mode, "completed");
    }
    assert.equal(fixture.state(), "completed");
    assert.equal(await fixture.connect(), undefined);
    assert.equal(mounted.disposals(), 0);
    assert.deepEqual(mounted.frames, [[65], [66]]);
    assert.equal(fixture.counts("terminal_read").length, 3);
    assert.equal(fixture.counts("terminal_attach").length, 1);
    assert.deepEqual(mutatingCommands(fixture), []);
  });
}

async function drainAfterIssuedGrid(t: TestContext, exit: "History" | "Stop") {
  const fixture = mountedNativeFixture(t);
  const sample = nativeAttachment(firstView);
  await fixture.publish(nativeRuntime);
  const mounted = await connectFixture(fixture, "ordinary", sample);
  const renderer = mounted.displayed;
  const live = fixture.park("terminal_read");
  const issued = fixture.park("terminal_read");
  const ack = fixture.park("terminal_acknowledge_grid");
  const firstTail = fixture.park("terminal_read");
  const lastTail = fixture.park("terminal_read");
  const eof = fixture.park("terminal_read");
  const stream = mounted.run();
  const readArgs = { viewId: firstView };
  assert.deepEqual(await live.entered, readArgs);
  live.resolve(nativeData([65], sample));
  assert.deepEqual(await Promise.race([issued.entered, stream]), readArgs);
  assert.equal(mounted.scope.canWrite, true);
  assert.equal(renderer.options.disableStdin, false);

  const dimensions = { cols: 100, rows: 30 };
  const epoch = { agent: nativeAgent, owner: nativeOwner };
  const status = { ...sample.status, epoch, committed: { size: dimensions, revision: 1, intent: { id: fixtureId(22), epoch } } };
  const grid = { size: dimensions, sampled_at_us: 1 };
  const geometry = { status, bridge_pty: grid, client: grid };
  const acknowledgement = { ...readArgs, acknowledgement: {
    renderer_id: fixtureId(16), epoch, revision: 1, size: dimensions, focused: false,
  } };
  const localGrids: { cols: number; rows: number }[] = [];
  const resizeListener = renderer.onResize(({ cols, rows }) => {
    localGrids.push({ cols, rows });
    if (exit === "Stop") {
      assert.deepEqual(fixture.counts("terminal_acknowledge_grid"), []);
      fixture.confirmStop(mounted.binding, {
        session_id: nativeRuntime.session_id, runtime_id: runtimeId, mutation_id: fixtureId(88),
      });
    }
  });
  t.after(() => resizeListener.dispose());
  if (exit === "History") {
    const draining = fixture.publishHistory({
      ...w1History, origin: "managed", source_id: null, original_owner: null, observation: "confirmed_exited",
    });
    assert.equal(draining.mode, "draining");
    assert.equal(mounted.scope.canWrite, false);
    assert.deepEqual(localGrids, []);
  }
  issued.resolve({ ...nativeData([]), geometry });
  assert.deepEqual(await Promise.race([ack.entered, stream]), acknowledgement);
  const draining = fixture.selected();
  assert.equal(draining.mode, "draining");
  assert.equal(draining.outputOnly, mounted.binding);
  assert.equal(draining.key, mounted.binding.mountKey);
  assert.equal(draining.intent, undefined);
  assert.deepEqual(localGrids, [dimensions]);
  assert.equal(renderer.buffer.active.getLine(0)?.translateToString(true), "A");
  assert.equal(fixture.counts("terminal_read").length, 2);
  assert.equal(mounted.scope.canWrite, false);
  assert.equal(renderer.options.disableStdin, true);
  assert.equal(await fixture.connect(), undefined);
  assert.equal(fixture.requestControl(), false);
  assert.equal(fixture.requestReconnect(), false);
  await attemptMutations(mounted);

  ack.resolve(geometry);
  assert.deepEqual(await Promise.race([firstTail.entered, stream]), readArgs);
  firstTail.resolve({ ...nativeData([66], sample), status });
  assert.deepEqual(await Promise.race([lastTail.entered, stream]), readArgs);
  assert.equal(mounted.scope.canWrite, false);
  await attemptMutations(mounted);
  lastTail.resolve(nativeData([67]));
  assert.deepEqual(await Promise.race([eof.entered, stream]), readArgs);
  eof.resolve(nativeClosure({ reason: "eof" }));
  await stream;

  assert.equal(mounted.completed(), 1);
  assert.equal(fixture.state(), "completed");
  assert.equal(fixture.selected().key, mounted.binding.mountKey);
  assert.equal(fixture.selected().outputOnly, mounted.binding);
  assert.equal(mounted.disposals(), 0);
  assert.deepEqual(mounted.frames, [[65], [66], [67]]);
  assert.equal(renderer.buffer.active.getLine(0)?.translateToString(true), "ABC");
  assert.deepEqual(localGrids, [dimensions]);
  assert.equal(mounted.scope.canWrite, false);
  assert.equal(renderer.options.disableStdin, true);
  assert.equal(await fixture.connect(), undefined);
  await attemptMutations(mounted);
  assert.deepEqual(fixture.counts("terminal_attach"), [{ runtimeId }]);
  assert.deepEqual(fixture.counts("terminal_confirm_writer"), [writerAssertions(firstView)]);
  assert.deepEqual(fixture.counts("terminal_detach"), [{ ...readArgs, failure: undefined }]);
  assert.deepEqual(mutatingCommands(fixture), [{ command: "terminal_acknowledge_grid", args: acknowledgement }]);
}

test("T-03-28-T1 settles issued grid and drains final bytes after matching History exit", { timeout: 5000 }, async t => {
  await drainAfterIssuedGrid(t, "History");
});

test("T-03-28-T2 settles same issued grid after exact Stop and drains final bytes", { timeout: 5000 }, async t => {
  await drainAfterIssuedGrid(t, "Stop");
});

for (const outcome of ["inventory omission", "History loss", "terminal conflict", "invalid grid",
  "incomplete output boundary", "expired acknowledgement"] as const) {
  test(`mounted issued grid with ${outcome}`, { timeout: 5000 }, async t => {
    const restored = outcome === "inventory omission" ? undefined : restoredFixture(t, w1History);
    const fixture = restored ?? mountedNativeFixture(t);
    await fixture.publish(nativeRuntime, 12);
    const sample = nativeAttachment(firstView);
    const opening = await restored?.beginAttach("observer", sample);
    opening?.status.resolve(sample.status);
    const mounted = opening ? await opening.connected : await connectFixture(fixture, "ordinary");
    assert.ok(mounted);
    if (restored) {
      assert.equal(mounted.binding.identity.agentPid, 62);
      assert.equal(mounted.binding.identity.historySourceId, leasedHistorySource);
    }
    const renderer = mounted.displayed;
    const first = fixture.park("terminal_read");
    const issued = fixture.park("terminal_read");
    const ack = fixture.park("terminal_acknowledge_grid");
    const tail = fixture.park("terminal_read");
    const eof = fixture.park("terminal_read");
    const stream = mounted.run();
    await first.entered;
    const head = outcome === "incomplete output boundary" ? [65, 27, 91] : [65];
    first.resolve(nativeData(head, restored ? undefined : sample));
    assert.deepEqual(await issued.entered, { viewId: firstView });

    const size = { cols: 100, rows: 30 };
    const epoch = { agent: nativeAgent, owner: nativeOwner };
    const status = {
      ...sample.status, epoch, committed: { size, revision: 1, intent: { id: fixtureId(22), epoch } },
    };
    const grid = { size, sampled_at_us: 1 };
    const geometry = { status, bridge_pty: grid, client: grid };
    const chunk = { ...nativeData([]), geometry };
    const consuming = deferred<void>();
    const resumeConsume = deferred<void>();
    if (outcome === "History loss") {
      mounted.beforeConsume(() => { consuming.resolve(); return resumeConsume.promise; });
      issued.resolve(chunk);
      await consuming.promise;
    }
    const retained = restored ? restored.loseHistory() : await fixture.refreshMounted(null);
    assert.equal(retained.observation, mounted.binding);
    assert.equal(retained.key, mounted.binding.mountKey);
    assert.equal(mounted.update(), "retaining");
    assert.equal(await fixture.connect(), undefined);
    assert.equal(fixture.requestControl(), false);
    await attemptMutations(mounted);
    assert.deepEqual(mutatingCommands(fixture), []);

    if (outcome === "History loss") {
      assert.equal(fixture.counts("terminal_read").length, 2);
      assert.equal(renderer.buffer.active.getLine(0)?.translateToString(true), "A");
      resumeConsume.resolve();
    } else if (outcome === "terminal conflict") {
      issued.resolve({ ...chunk, geometry: {
        ...geometry, status: { ...status, terminal: nativeAttachment(observedView).status.terminal },
      } });
    } else if (outcome === "invalid grid") {
      issued.resolve({ ...chunk, geometry: { ...geometry, client: { ...grid, size: { cols: 99, rows: 30 } } } });
    } else issued.resolve(chunk);

    const acknowledgement = { viewId: firstView, acknowledgement: {
      renderer_id: fixtureId(16), epoch, revision: 1, size, focused: false,
    } };
    if (outcome === "terminal conflict" || outcome === "invalid grid" ||
        outcome === "incomplete output boundary" || outcome === "expired acknowledgement") {
      if (outcome === "expired acknowledgement") {
        assert.deepEqual(await Promise.race([ack.entered, stream]), acknowledgement);
        ack.reject(Error("Terminal grid acknowledgement expired"));
      }
      await stream;
      assert.equal(fixture.state(), outcome === "terminal conflict" ? "changed" : "retired");
      assert.deepEqual(mounted.frames, [head]);
      assert.equal(mounted.disposals(), 1);
      assert.equal(fixture.counts("terminal_read").length, 2);
      assert.deepEqual(fixture.counts("terminal_acknowledge_grid"), outcome === "expired acknowledgement" ? [acknowledgement] : []);
      assert.equal(fixture.counts("terminal_attach").length, 1);
      assert.equal(fixture.counts("terminal_detach").length, 1);
      return;
    }

    assert.deepEqual(await Promise.race([ack.entered, stream]), acknowledgement);
    assert.equal(fixture.counts("terminal_read").length, 2);
    assert.equal(renderer.buffer.active.getLine(0)?.translateToString(true), "A");
    assert.deepEqual([renderer.cols, renderer.rows], [size.cols, size.rows]);
    await attemptMutations(mounted);
    assert.deepEqual(mutatingCommands(fixture).map(call => call.command), ["terminal_acknowledge_grid"]);
    ack.resolve(geometry);
    assert.deepEqual(await tail.entered, { viewId: firstView });
    if (!restored) {
      const stop = { session_id: nativeRuntime.session_id, runtime_id: runtimeId, mutation_id: fixtureId(88) };
      assert.equal(fixture.confirmStop(mounted.binding, stop).outputOnly, mounted.binding);
    }
    tail.resolve({ ...nativeData([66, 67]), status });
    assert.deepEqual(await eof.entered, { viewId: firstView });
    eof.resolve(nativeClosure({ reason: "eof" }));
    await stream;
    assert.equal(fixture.state(), restored ? "view-closed" : "completed");
    assert.equal(fixture.selected().key, mounted.binding.mountKey);
    assert.equal(mounted.displayed, renderer);
    assert.equal(mounted.disposals(), 0);
    assert.deepEqual(mounted.frames, [[65], [66, 67]]);
    assert.equal(renderer.buffer.active.getLine(0)?.translateToString(true), "ABC");
    assert.equal(mounted.scope.canWrite, false);
    assert.equal(fixture.counts("terminal_read").length, 4);
    assert.equal(fixture.counts("terminal_attach").length, 1);
    assert.deepEqual(fixture.counts("terminal_acknowledge_grid"), [acknowledgement]);
  });
}

for (const failure of ["loss of owner proof", "a conflicting epoch"] as const) {
  test(`W3 History loss keeps the W1 reader until ${failure}`, { timeout: 5000 }, async t => {
    const fixture = restoredFixture(t, w1History);
    await fixture.publish(nativeRuntime, 12);
    const reply = nativeAttachment(firstView);
    const opening = await fixture.beginAttach("observer", reply);
    opening.status.resolve(reply.status);
    const mounted = await opening.connected;
    assert.ok(mounted);
    assert.equal(mounted.binding.identity.agentPid, 62);
    assert.equal(mounted.binding.identity.historySourceId, leasedHistorySource);

    const first = fixture.park("terminal_read");
    const corroborated = fixture.park("terminal_read");
    const last = fixture.park("terminal_read");
    const stream = mounted.run();
    await first.entered;
    first.resolve(nativeData([65]));
    await corroborated.entered;
    const retained = fixture.loseHistory();
    assert.equal(retained.observation, mounted.binding);
    assert.equal(retained.key, mounted.binding.mountKey);
    assert.equal(await fixture.connect(), undefined);
    assert.equal(fixture.requestControl(), false);
    await attemptMutations(mounted);

    corroborated.resolve(nativeData([66], reply));
    await last.entered;
    assert.equal(mounted.scope.active, true);
    if (failure === "loss of owner proof") {
      last.reject(Error("Original owner unavailable"));
    } else {
      last.resolve(nativeData([67], nativeAttachment(firstView, restartedAgent)));
    }
    await stream;
    assert.equal(fixture.state(), failure === "loss of owner proof" ? "retired" : "changed");
    assert.deepEqual(mounted.frames, [[65], [66]]);
    assert.deepEqual(fixture.counts("terminal_read"), Array.from({ length: 3 }, () => ({ viewId: firstView })));
    assert.equal(fixture.counts("terminal_attach").length, 1);
    assert.equal(fixture.counts("terminal_detach").length, 1);
    assert.deepEqual(mutatingCommands(fixture), []);
  });
}

test("catalog-only readiness loss preserves a corroborated restored View through recovery", { timeout: 5000 }, async t => {
  const fixture = restoredFixture(t);
  await fixture.publish(nativeRuntime);
  fixture.setReady(false);
  assert.equal(await fixture.connect(), undefined);
  fixture.setReady(true);
  const sample = nativeAttachment(firstView);
  const opening = await fixture.beginAttach("observer", sample);
  opening.status.resolve(sample.status);
  const mounted = await opening.connected;
  assert.ok(mounted);
  const read = fixture.park("terminal_read");
  const degraded = fixture.park("terminal_read");
  const recovered = fixture.park("terminal_read");
  const stream = mounted.run();
  await read.entered;
  fixture.setReady(false);
  assert.equal(fixture.selected().observation, mounted.binding);
  assert.equal(fixture.requestControl(), false);
  assert.equal(await fixture.connect(), undefined);
  read.resolve(nativeData([65], sample, nativeIncarnation));
  await degraded.entered;
  const raw = { ...nativeRuntime, operation_id: null, workspace_id: null };
  assert.equal((await fixture.refreshMounted(raw)).observation, mounted.binding);
  await attemptMutations(mounted);
  assert.equal(fixture.requestControl(), false);
  degraded.resolve(nativeData([66]));
  await recovered.entered;
  await fixture.refreshMounted(nativeRuntime);
  assert.equal(fixture.selected().intent, undefined);
  fixture.setReady(true);
  assert.equal(fixture.selected().intent?.runtime.runtime_id, runtimeId);
  assert.equal(fixture.canRequestControl(), false);
  recovered.resolve(nativeClosure({ reason: "eof" }));
  await stream;
  assert.equal(mounted.displayed.buffer.active.getLine(0)?.translateToString(true), "AB");
  assert.equal(fixture.counts("terminal_attach").length, 1);
  assert.deepEqual(fixture.counts("terminal_confirm_writer"), []);
  assert.deepEqual(mutatingCommands(fixture), []);
});

test("catalog-only observation ends without the same agent and pane and keeps reconnect fenced", () => {
  const current = inventory();
  const tab = { runtimeId: "A", sessionId: expected.sessionId };
  const views = { open: ["A"], active: "A" };
  const record = { binding: bound, state: "bound" as const, attempt: 0 };
  const selected = (observed: Inventory | null) => restoredTerminalPanel(views, tab, undefined, record, 0, observed, false);
  assert.equal(selected(current).observation, bound);
  assert.equal(selected(null).observation, bound);
  assert.equal(selected({ agent_pid: 12, runtimes: [] }).awaitingEvidence, true);
  for (const observed of [inventory(fallback, 13),
    inventory({ ...fallback, pane_pid: 43 }), inventory({ ...fallback, pane_id: "%3" }),
    inventory({ ...fallback, session_id: "another" })]) {
    assert.equal(selected(observed).key, undefined);
    assert.equal(selected(observed).intent, undefined);
  }
  const closed = terminalPanel(views, "A", current, expected, { ...record, state: "view-closed" }, false, 0, false);
  assert.equal(closed.outputOnly, bound);
  assert.equal(explicitClosedReconnect(closed), undefined);
});

test("W3 selected tab attaches read-only", async t => {
  const fixture = restoredFixture(t);
  assert.deepEqual(fixture.store.current.views, { open: [fixture.thirdTab, secondTab, runtimeId], active: runtimeId });
  assert.equal(await fixture.connect(), undefined);
  assert.deepEqual(fixture.counts("terminal_attach"), []);
  await fixture.publish(null);
  assert.equal(await fixture.connect(), undefined);
  await fixture.publish(nativeRuntime);
  assert.equal(savedTab(fixture.store.current, runtimeId).sessionId, nativeRuntime.session_id);
  fixture.select(secondTab);
  assert.equal(await fixture.connect(), undefined);
  fixture.select(runtimeId);

  const reply = nativeAttachment(firstView);
  const stale = await fixture.beginAttach("observer", reply);
  assert.deepEqual(stale.args, { runtimeId, observer: true });
  fixture.select(secondTab);
  fixture.select(runtimeId);
  stale.status.resolve(reply.status);
  assert.equal(await stale.connected, undefined);
  assert.deepEqual(fixture.counts("terminal_detach"), [{ viewId: firstView, failure: undefined }]);

  const wrong = await fixture.beginAttach("observer", nativeAttachment(finalView));
  wrong.status.resolve(nativeAttachment(finalView, nativeAgent, { ...nativeTarget, generation: fixtureId(75) }).status);
  assert.equal(await wrong.connected, undefined);
  assert.deepEqual(fixture.counts("terminal_detach").slice(-1), [{ viewId: finalView, failure: undefined }]);
  const observer = nativeAttachment(observedView);
  const opening = await fixture.beginAttach("observer", observer);
  opening.status.resolve(observer.status);
  const mounted = await opening.connected;
  assert.ok(mounted);
  assert.equal(mounted.binding.readOnly, true);
  assert.equal(mounted.binding.terminal.view_id, observedView);
  assert.deepEqual(fixture.counts("terminal_attach"), Array.from({ length: 3 }, () => ({ runtimeId, observer: true })));
  await attemptMutations(mounted);
  assert.deepEqual(fixture.counts("terminal_confirm_writer"), []);
  assert.deepEqual(mutatingCommands(fixture), []);
});

test("a local observer request carries an upgrade intent and the exact previous native View", async t => {
  const fixture = restoredFixture(t);
  await fixture.publish(nativeRuntime);
  const sample = nativeAttachment(observedView);
  const opening = await fixture.beginAttach("observer", sample);
  opening.status.resolve(sample.status);
  const observer = await opening.connected;
  assert.ok(observer);
  await observeNativeReadiness(t, fixture, observer);
  assert.equal(fixture.requestControl(), true);

  const attach = fixture.park("terminal_attach");
  const upgrading = fixture.connect("ordinary");
  const reconnect = restoration(observer.binding, 12, nativeRuntime);
  const upgrade = {
    runtimeId, observerUpgrade: { restoration: reconnect.restoration, owner: { kind: "local" } },
  };
  assert.deepEqual(await attach.entered, upgrade);
  attach.reject(Error("Terminal observer is no longer current"));
  await assert.rejects(upgrading, /observer is no longer current/);
  assert.deepEqual(fixture.counts("terminal_attach"), [{ runtimeId, observer: true }, upgrade]);
  assert.deepEqual(fixture.counts("terminal_confirm_writer"), []);
  assert.deepEqual(mutatingCommands(fixture), []);
});

test("T-03-30-T1 gates Request Control on native observer readiness", { timeout: 5000 }, async t => {
  const fixture = restoredFixture(t);
  await fixture.publish(nativeRuntime);
  const sample = nativeAttachment(firstView);
  const opening = await fixture.beginAttach("observer", sample);
  opening.status.resolve(sample.status);
  const mounted = await opening.connected;
  assert.ok(mounted);

  assert.throws(() => parseChunk({ ...nativeClosure({ reason: "eof" }), observer_ready: true }));
  assert.throws(() => parseChunk({ ...nativeData([], sample), observer_ready: true }));
  assert.throws(() => parseChunk({ ...nativeData([]), observer_ready: "true" }));
  const reads = Array.from({ length: 7 }, () => fixture.park("terminal_read"));
  const end = fixture.park("terminal_read");
  const stream = mounted.run();
  for (const [index, ready, field] of [
    [0, false, {}],
    [1, false, { observer_ready: false }],
    [2, false, { observer_ready: true }],
    [3, true, {}],
    [4, false, { observer_ready: true }],
    [5, true, { observer_ready: false }],
    [6, false, { observer_ready: true }],
  ] as const) {
    const read = reads[index];
    assert.ok(read);
    assert.deepEqual(await read.entered, { viewId: firstView });
    assert.equal(fixture.canRequestControl(), ready);
    if (!ready) assert.equal(fixture.requestControl(), false);
    await attemptMutations(mounted);
    read.resolve({ ...nativeData([65 + index]), ...field });
  }
  await end.entered;
  assert.equal(fixture.canRequestControl(), true);
  await attemptMutations(mounted);
  assert.deepEqual(mutatingCommands(fixture), []);
  assert.deepEqual(fixture.counts("terminal_confirm_writer"), []);
  end.resolve({ ...nativeClosure({ reason: "eof" }), observer_ready: false });
  await stream;
  assert.equal(fixture.canRequestControl(), false);
  assert.equal(fixture.requestControl(), false);
  assert.deepEqual(mounted.frames, [[65], [66], [67], [68], [69], [70], [71]]);
});

function historyUpgradeFrom(observer: BoundTerminal) {
  return { runtimeId, observerUpgrade: { restoration: restoration(observer, 62, nativeRuntime).restoration,
    owner: { kind: "history", source_id: leasedHistorySource } } };
}

function initialGridReply(sample: ReturnType<typeof nativeAttachment>) {
  const grid = { size, sampled_at_us: 1 };
  return { status: sample.status, bridge_pty: grid, client: grid };
}

async function runningObserver(t: TestContext, fixture: ReturnType<typeof restoredFixture>) {
  await fixture.publish(nativeRuntime);
  const sample = nativeAttachment(observedView);
  const opening = await fixture.beginAttach("observer", sample);
  opening.status.resolve(sample.status);
  const observer = await opening.connected;
  assert.ok(observer);
  const head = fixture.park("terminal_read");
  const pending = fixture.park("terminal_read");
  const stream = observer.run();
  await head.entered;
  head.resolve({ ...nativeData([65]), observer_ready: true });
  await pending.entered;
  t.after(() => pending.resolve(nativeClosure({ reason: "eof" })));
  const request = fixture.controlRequest();
  assert.ok(request);
  return { observer, pending, stream, request };
}

const exactW1PageRow = nativeHistoryRow(w1History);
const historyPage = (...rows: ReturnType<typeof nativeHistoryRow>[]) =>
  ({ result: "history", next_cursor: null, rows });
const completeW1Continuation = historyPage(exactW1PageRow, nativeHistoryRow({
  ...w1History, session_id: secondTab, runtime_id: null, observation: "unavailable", original_owner: null,
}));

for (const stage of ["restore", "Request Control"] as const) {
  for (const [label, pages] of [
    ["later contradictory Session", { last: historyPage({ ...exactW1PageRow, observation: "unavailable", original_owner: null }) }],
    ["later competing Session for the Runtime", { last: historyPage({ ...exactW1PageRow, session_id: secondTab }) }],
    ["later competing Session claiming the Runtime in its owner", { last: historyPage({
      ...exactW1PageRow, session_id: secondTab, runtime_id: secondTab,
    }) }],
    ["later local origin for the Runtime", { last: historyPage({
      ...exactW1PageRow, session_id: secondTab, origin: "managed", source_id: null, original_owner: null,
    }) }],
    ["earlier competing Session for the Runtime", {
      first: { ...exactW1PageRow, session_id: secondTab }, last: historyPage(exactW1PageRow),
    }],
    ["outer Runtime", { last: historyPage({ ...exactW1PageRow, runtime_id: secondTab }) }],
    ["outer operation", { last: historyPage({ ...exactW1PageRow, operation_id: secondTab }) }],
    ["outer workspace", { last: historyPage({ ...exactW1PageRow, workspace_id: secondTab }) }],
    ["later contradictory provider", { last: historyPage({ ...exactW1PageRow, provider: "claude_code" }) }],
    ["earlier contradictory provider", {
      first: { ...exactW1PageRow, provider: "claude_code" }, last: historyPage(exactW1PageRow),
    }],
    ["exact exit", { last: historyPage({ ...exactW1PageRow, observation: "confirmed_exited", original_owner: null }) }],
    ["blocked continuation", { last: { result: "blocked", issue: "catalog_busy" } }],
    ["invalid continuation", { last: { ...historyPage(exactW1PageRow), next_cursor: "0".repeat(32) } }],
  ] as const) {
    test(`W1 ${stage} rejects ${label} in fresh History`, { timeout: 5000 }, async t => {
      const fixture = restoredFixture(t, w1History);
      const retained = stage === "Request Control" ? await runningObserver(t, fixture) : undefined;
      if (!retained) await fixture.publish(nativeRuntime);
      const sample = nativeAttachment(firstView);
      const opening = await fixture.beginAttach(retained ? "ordinary" : "observer", sample, retained?.request, pages);
      opening.status.resolve(sample.status);
      assert.equal(await opening.connected, undefined);
      assert.equal(fixture.binding(), retained?.observer.binding ?? null);
      assert.deepEqual(fixture.counts("terminal_detach"), [{ viewId: firstView, failure: undefined }]);
      assert.deepEqual(fixture.counts("terminal_confirm_writer"), []);
      assert.deepEqual(mutatingCommands(fixture), []);
      if (retained) {
        assert.equal(retained.observer.scope.active, true);
        assert.equal(retained.observer.scope.canWrite, false);
        await attemptMutations(retained.observer);
        assert.deepEqual(mutatingCommands(fixture), []);
        retained.pending.resolve(nativeClosure({ reason: "eof" }));
        await retained.stream;
      }
    });
  }
}

test("readiness loss during the candidate grid ACK settles control and permits a fresh grant", { timeout: 5000 }, async t => {
  const fixture = restoredFixture(t);
  const { observer, pending, stream, request } = await runningObserver(t, fixture);
  const sample = nativeAttachment(firstView);
  const opening = await fixture.beginAttach("ordinary", sample, request);
  opening.status.resolve(sample.status);
  const candidate = await opening.connected;
  assert.ok(candidate);
  const ack = fixture.park("terminal_acknowledge_grid");
  const candidateStream = candidate.run();
  await ack.entered;
  assert.equal(fixture.binding(), observer.binding);
  assert.equal(candidate.rendererOpened(), false);
  assert.deepEqual(fixture.counts("terminal_detach"), []);
  fixture.setReady(false);
  assert.equal(candidate.scope.active, false);
  assert.equal(observer.scope.active, true);
  await candidateStream;
  fixture.setReady(true);
  await attemptMutations(observer);
  const nextRead = fixture.park("terminal_read");
  const readyRead = fixture.park("terminal_read");
  pending.resolve({ ...nativeData([66]), observer_ready: true });
  await nextRead.entered;
  assert.equal(fixture.canRequestControl(), false);
  nextRead.resolve({ ...nativeData([]), observer_ready: true });
  await readyRead.entered;
  const freshRequest = fixture.controlRequest();
  assert.ok(freshRequest);
  assert.notEqual(freshRequest, request);

  const fresh = nativeAttachment(finalView);
  const next = await fixture.beginAttach("ordinary", fresh, freshRequest);
  next.status.resolve(fresh.status);
  const controller = await next.connected;
  assert.ok(controller);
  const freshAck = fixture.park("terminal_acknowledge_grid");
  const grant = fixture.park("terminal_confirm_writer");
  const writerRead = fixture.park("terminal_read");
  const end = fixture.park("terminal_read");
  const controlling = controller.run();
  await freshAck.entered;
  ack.resolve(initialGridReply(sample));
  await new Promise<void>(resolve => setImmediate(resolve));
  assert.deepEqual(fixture.counts("terminal_confirm_writer"), []);
  assert.equal(fixture.binding(), observer.binding);
  assert.equal(observer.disposals(), 0);
  assert.deepEqual(observer.frames, [[65], [66]]);
  freshAck.resolve(initialGridReply(fresh));
  await grant.entered;
  await attemptMutations(controller);
  assert.equal(fixture.binding(), observer.binding);
  grant.resolve(undefined);
  assert.deepEqual(await writerRead.entered, { viewId: finalView });
  assert.equal(fixture.binding(), controller.binding);
  assert.equal(observer.disposals(), 1);
  readyRead.resolve(nativeClosure({ reason: "eof" }));
  await stream;
  writerRead.resolve(nativeData([], fresh, nativeIncarnation));
  await end.entered;
  assert.equal(controller.scope.canWrite, true);
  end.resolve(nativeClosure({ reason: "eof" }));
  await controlling;
});

test("readiness loss detaches a candidate while its attachment proof is parked", { timeout: 5000 }, async t => {
  const fixture = restoredFixture(t);
  const { observer, pending, stream, request } = await runningObserver(t, fixture);
  const sample = nativeAttachment(firstView);
  const opening = await fixture.beginAttach("ordinary", sample, request);
  fixture.setReady(false);
  assert.equal(await opening.connected, undefined);
  fixture.setReady(true);
  opening.status.resolve(sample.status);
  assert.equal(fixture.binding(), observer.binding);
  assert.equal(observer.scope.active, true);
  assert.deepEqual(fixture.counts("terminal_detach"), [{ viewId: firstView, failure: undefined }]);
  assert.deepEqual(fixture.counts("terminal_confirm_writer"), []);
  assert.deepEqual(mutatingCommands(fixture), []);
  pending.resolve(nativeClosure({ reason: "eof" }));
  await stream;
});

test("the original control deadline settles a parked initial grid ACK", { timeout: 5000 }, async t => {
  const fixture = restoredFixture(t);
  const { observer, pending, stream, request } = await runningObserver(t, fixture);
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const sample = nativeAttachment(firstView);
  const opening = await fixture.beginAttach("ordinary", sample, request);
  opening.status.resolve(sample.status);
  const candidate = await opening.connected;
  assert.ok(candidate);
  const ack = fixture.park("terminal_acknowledge_grid");
  const candidateStream = candidate.run();
  await ack.entered;
  t.mock.timers.tick(10_000);
  await candidateStream;
  assert.equal(candidate.scope.active, false);
  assert.equal(fixture.binding(), observer.binding);
  assert.equal(observer.scope.active, true);
  assert.deepEqual(fixture.counts("terminal_detach"), [{ viewId: firstView, failure: undefined }]);
  ack.reject(Error("late native ACK refusal"));
  t.mock.timers.reset();
  pending.resolve(nativeClosure({ reason: "eof" }));
  await stream;
  assert.deepEqual(fixture.counts("terminal_confirm_writer"), []);
});

async function decodedHistory(fixture: MountedFixture, row: SessionHistoryRow, stop_operation: unknown = null) {
  const page = fixture.park("local_session_product");
  const history = localClient.history();
  await page.entered;
  page.resolve({ result: "history", next_cursor: null, rows: [{ ...row, can_stop: false, title_revision: 0, stop_operation }] });
  const [decoded] = await history;
  assert.ok(decoded);
  return decoded;
}

test("exact exit settles a parked writer attach and discards its late candidate", { timeout: 5000 }, async t => {
  const fixture = restoredFixture(t);
  const { observer, pending, stream, request } = await runningObserver(t, fixture);
  const attach = fixture.park("terminal_attach");
  const opening = fixture.connect("ordinary", request);
  await attach.entered;

  const operation = { session_id: nativeRuntime.session_id, runtime_id: runtimeId, mutation_id: fixtureId(92) };
  const exited = await decodedHistory(fixture, { ...fixture.historyRow, observation: "confirmed_exited" },
    { operation, status: "unconfirmed" });
  assert.equal(fixture.publishHistory(exited).outputOnly, observer.binding);
  assert.equal(await opening, undefined);
  assert.deepEqual(fixture.counts("terminal_detach"), []);

  const detach = fixture.park("terminal_detach");
  attach.resolve(nativeAttachment(firstView));
  assert.deepEqual(await detach.entered, { viewId: firstView, failure: undefined });
  assert.equal(fixture.binding(), observer.binding);
  assert.equal(observer.disposals(), 0);
  const eof = fixture.park("terminal_read");
  pending.resolve(nativeData([66]));
  assert.deepEqual(await eof.entered, { viewId: observedView });
  eof.resolve(nativeClosure({ reason: "eof" }));
  await stream;
  detach.resolve(undefined);
  assert.equal(observer.completed(), 1);
  assert.equal(observer.displayed.buffer.active.getLine(0)?.translateToString(true), "AB");
  assert.deepEqual(fixture.counts("terminal_detach"), [
    { viewId: firstView, failure: undefined }, { viewId: observedView, failure: undefined },
  ]);
  assert.deepEqual(mutatingCommands(fixture), []);
});

for (const outcome of ["exit with unconfirmed Stop", "confirmed Stop"] as const) {
  test(`the original observer drains through typed EOF after ${outcome} during writer admission`, { timeout: 5000 }, async t => {
    const fixture = restoredFixture(t);
    const { observer, pending, stream, request } = await runningObserver(t, fixture);
    const sample = nativeAttachment(firstView);
    const opening = await fixture.beginAttach("ordinary", sample, request);
    opening.status.resolve(sample.status);
    const candidate = await opening.connected;
    assert.ok(candidate);
    const ack = fixture.park("terminal_acknowledge_grid");
    const grant = fixture.park("terminal_confirm_writer");
    const candidateStream = candidate.run();
    await ack.entered;
    ack.resolve(initialGridReply(sample));
    await grant.entered;

    const operation = { session_id: nativeRuntime.session_id, runtime_id: runtimeId, mutation_id: fixtureId(92) };
    const draining = outcome === "confirmed Stop" ? fixture.confirmStop(observer.binding, operation) :
      fixture.publishHistory(await decodedHistory(fixture, { ...fixture.historyRow, observation: "confirmed_exited" },
        { operation, status: "unconfirmed" }));
    assert.equal(draining.outputOnly, observer.binding);
    assert.equal(candidate.scope.active, false);
    await attemptMutations(observer);
    assert.deepEqual(fixture.counts("terminal_detach"), [{ viewId: firstView, failure: undefined }]);
    await candidateStream;
    grant.resolve(undefined);
    await candidate.confirmation.settled;
    assert.equal(fixture.binding(), observer.binding);
    const tail = fixture.park("terminal_read");
    const eof = fixture.park("terminal_read");
    pending.resolve(nativeData([66]));
    assert.deepEqual(await tail.entered, { viewId: observedView });
    tail.resolve(nativeData([67]));
    assert.deepEqual(await eof.entered, { viewId: observedView });
    eof.resolve(nativeClosure({ reason: "eof" }));
    await stream;
    assert.equal(observer.completed(), 1);
    assert.equal(observer.disposals(), 0);
    assert.equal(observer.displayed.buffer.active.getLine(0)?.translateToString(true), "ABC");
    assert.deepEqual(fixture.counts("terminal_detach"), [
      { viewId: firstView, failure: undefined }, { viewId: observedView, failure: undefined },
    ]);
  });
}

for (const claim of ["Session", "Runtime"] as const) {
  test(`decoded local ${claim} claim retires a retained W1 reader`, { timeout: 5000 }, async t => {
    const fixture = restoredFixture(t, w1History);
    const { observer, pending, stream } = await runningObserver(t, fixture);
    fixture.loseHistory();
    assert.equal(observer.update(), "retaining");
    const unavailable = await decodedHistory(fixture, { ...w1History, observation: "unavailable", original_owner: null });
    assert.equal(fixture.publishHistory(unavailable).observation, observer.binding);
    assert.equal(observer.update(), "retaining");
    await attemptMutations(observer);
    assert.equal(fixture.canRequestControl(), false);
    const local = await decodedHistory(fixture, { ...w1History, origin: "managed", source_id: null, original_owner: null,
      session_id: claim === "Runtime" ? secondTab : w1History.session_id,
      runtime_id: claim === "Session" ? null : w1History.runtime_id,
    });
    fixture.publishHistory(local);
    assert.equal(fixture.state(), "changed");
    assert.equal(observer.scope.active, false);
    pending.resolve(nativeClosure({ reason: "eof" }));
    await stream;
    assert.deepEqual(fixture.counts("terminal_detach"), [{ viewId: observedView, failure: undefined }]);
    assert.deepEqual(mutatingCommands(fixture), []);
  });
}

test("T-03-30-T2 requests control from a read-only W1 History observer", { timeout: 5000 }, async t => {
  const fixture = restoredFixture(t, w1History, true);
  fixture.openHistory(w1History);
  assert.equal(fixture.selected().intent?.restoredSelection, undefined);
  const sample = nativeAttachment(firstView);
  const attach = fixture.park("terminal_attach");
  const opening = fixture.connect("observer");
  assert.deepEqual(await attach.entered, { runtimeId, observer: true, historyTarget: { session_id: w1History.session_id } });
  attach.resolve(sample);
  const observer = await opening;
  assert.ok(observer?.binding.readOnly);
  assert.equal(observer.binding.identity.agentPid, 62);
  assert.equal(observer.binding.identity.historySourceId, leasedHistorySource);

  const first = fixture.park("terminal_read");
  const stale = fixture.park("terminal_read");
  const ready = fixture.park("terminal_read");
  const pending = fixture.park("terminal_read");
  const stream = observer.run();
  await first.entered;
  first.resolve({ ...nativeData([65]), observer_ready: false });
  await stale.entered;
  assert.equal(observer.rendererOpened(), true);
  assert.equal(fixture.canRequestControl(), false);
  assert.equal(fixture.requestControl(), false);
  fixture.setReady(false);
  fixture.setReady(true);
  stale.resolve({ ...nativeData([66]), observer_ready: true });
  await ready.entered;
  assert.equal(fixture.canRequestControl(), false);
  assert.equal(fixture.requestControl(), false);
  ready.resolve({ ...nativeData([67]), observer_ready: true, status: sample.status });
  await pending.entered;
  assert.equal(fixture.canRequestControl(), true);
  await attemptMutations(observer);
  assertNoHistoryMutations(fixture);
  assert.equal(fixture.requestControl(), true);

  const next = nativeAttachment(observedView);
  const preparing = await fixture.beginAttach("ordinary", next);
  assert.deepEqual(preparing.args, historyUpgradeFrom(observer.binding));
  preparing.status.resolve(next.status);
  const controller = await preparing.connected;
  assert.ok(controller);
  observer.scope.retire();
  pending.resolve(nativeData([]));
  await stream;
  const ack = fixture.park("terminal_acknowledge_grid");
  const grant = fixture.park("terminal_confirm_writer");
  const beforeGrant = fixture.park("terminal_read");
  const afterGrant = fixture.park("terminal_read");
  const end = fixture.park("terminal_read");
  const controlling = controller.run();
  assert.deepEqual(await ack.entered, { viewId: next.view_id, acknowledgement: {
    renderer_id: fixtureId(16), epoch: null, revision: 0, size, focused: false,
  } });
  await attemptMutations(controller);
  assert.deepEqual(fixture.counts("terminal_confirm_writer"), []);
  ack.resolve(initialGridReply(next));
  assert.deepEqual(await grant.entered, writerAssertions(next.view_id, nativeRuntime, nativeAgent, 62));
  await beforeGrant.entered;
  await attemptMutations(controller);
  assert.deepEqual(mutatingCommands(fixture).map(call => call.command), ["terminal_acknowledge_grid"]);
  grant.resolve(undefined);
  await controller.confirmation.settled;
  beforeGrant.resolve(nativeData([], next));
  await afterGrant.entered;
  assert.equal(controller.scope.canWrite, false);
  afterGrant.resolve(nativeData([], next));
  await end.entered;
  assert.equal(controller.scope.canWrite, true);
  end.resolve(nativeClosure({ reason: "eof" }));
  await controlling;
  assert.deepEqual(fixture.counts("local_inventory"), []);
});

test("T-03-30-T3 requests control again from the retained native observer", { timeout: 5000 }, async t => {
  const fixture = restoredFixture(t, w1History);
  await fixture.publish(nativeRuntime);
  const first = nativeAttachment(firstView);
  const opening = await fixture.beginAttach("observer", first);
  opening.status.resolve(first.status);
  const observer = await opening.connected;
  assert.ok(observer);
  await observeNativeReadiness(t, fixture, observer);
  const staleControl = fixture.controlRequest();
  assert.ok(staleControl);
  assert.equal(fixture.requestControl(), true);

  const retained = nativeAttachment(observedView);
  const upgrading = await fixture.beginAttach("ordinary", retained);
  upgrading.status.resolve(retained.status);
  const controller = await upgrading.connected;
  assert.ok(controller);
  observer.scope.retire();
  const ack = fixture.park("terminal_acknowledge_grid");
  const grant = fixture.park("terminal_confirm_writer");
  const beforeGrant = fixture.park("terminal_read");
  const writable = fixture.park("terminal_read");
  const gap = fixture.park("terminal_read");
  const registeredDuringHold = fixture.park("terminal_read");
  const parkedDuringHold = fixture.park("terminal_read");
  const registered = fixture.park("terminal_read");
  const staleWriter = fixture.park("terminal_read");
  const registeredAgain = fixture.park("terminal_read");
  const pending = fixture.park("terminal_read");
  const stream = controller.run();
  await ack.entered;
  ack.resolve(initialGridReply(retained));
  await grant.entered;
  await beforeGrant.entered;
  grant.resolve(undefined);
  await controller.confirmation.settled;
  beforeGrant.resolve(nativeData([]));
  await writable.entered;
  writable.resolve(nativeData([65], retained));
  await gap.entered;
  assert.equal(controller.scope.canWrite, true);
  gap.resolve({ ...nativeData([66]), observer_ready: false });
  await registeredDuringHold.entered;
  assert.equal(controller.scope.canWrite, false);
  assert.equal(fixture.canRequestControl(), false);
  assert.equal(fixture.requestControl(), false);
  fixture.setReady(false);
  assert.equal(fixture.requestControl(), false);
  registeredDuringHold.resolve({ ...nativeData([67]), observer_ready: true });
  await parkedDuringHold.entered;
  fixture.setReady(true);
  assert.equal(fixture.requestControl(), false);
  parkedDuringHold.resolve({ ...nativeData([68]), observer_ready: true });
  await registered.entered;
  assert.equal(fixture.requestControl(), false);
  registered.resolve({ ...nativeData([69]), observer_ready: true });
  await staleWriter.entered;
  assert.equal(fixture.canRequestControl(), true);
  staleWriter.resolve(nativeData([], retained, nativeIncarnation));
  await registeredAgain.entered;
  assert.equal(controller.scope.canWrite, false);
  assert.equal(fixture.requestControl(), false);
  registeredAgain.resolve({ ...nativeData([]), observer_ready: true });
  await pending.entered;
  assert.equal(fixture.binding(), controller.binding);
  assert.equal(controller.disposals(), 0);
  assert.equal(fixture.counts("terminal_attach").length, 2);
  assert.equal(controller.confirmation.armed, false);
  const current = fixture.controlRequest();
  assert.ok(current);
  assert.equal(current.observer, controller.binding);
  assert.equal(withRestoredControl(fixture.selected(), { ...current, selection: current.selection - 1 }).intent, undefined);
  await attemptMutations(controller);
  assert.equal(fixture.requestControl(), true);

  const next = nativeAttachment(finalView);
  const nextOpening = await fixture.beginAttach("ordinary", next);
  assert.deepEqual(nextOpening.args, historyUpgradeFrom(controller.binding));
  nextOpening.status.resolve(next.status);
  const replacement = await nextOpening.connected;
  assert.ok(replacement);
  assert.equal(withRestoredControl(fixture.selected(), staleControl).intent, undefined);
  controller.scope.retire();
  pending.resolve(nativeData([]));
  await stream;
  const nextAck = fixture.park("terminal_acknowledge_grid");
  const nextGrant = fixture.park("terminal_confirm_writer");
  const staleGrant = fixture.park("terminal_read");
  const freshGrant = fixture.park("terminal_read");
  const end = fixture.park("terminal_read");
  const controlling = replacement.run();
  await nextAck.entered;
  await attemptMutations(replacement);
  assert.deepEqual(fixture.counts("terminal_confirm_writer"), [writerAssertions(retained.view_id, nativeRuntime, nativeAgent, 62)]);
  nextAck.resolve(initialGridReply(next));
  assert.deepEqual(await nextGrant.entered, writerAssertions(next.view_id, nativeRuntime, nativeAgent, 62));
  await staleGrant.entered;
  await attemptMutations(replacement);
  nextGrant.resolve(undefined);
  await replacement.confirmation.settled;
  staleGrant.resolve(nativeData([], next, nativeIncarnation));
  await freshGrant.entered;
  await attemptMutations(replacement);
  assert.deepEqual(mutatingCommands(fixture).map(call => call.command), ["terminal_acknowledge_grid", "terminal_acknowledge_grid"]);
  freshGrant.resolve(nativeData([], next, fixtureId(48)));
  await end.entered;
  assert.equal(replacement.scope.canWrite, true);
  end.resolve(nativeClosure({ reason: "eof" }));
  await controlling;
});

test("W3 restored control requires a fresh grant", { timeout: 5000 }, async t => {
  const fixture = restoredFixture(t, w1History);
  await fixture.publish(nativeRuntime);
  const sample = nativeAttachment(observedView);
  const opening = await fixture.beginAttach("observer", sample, undefined, { last: completeW1Continuation });
  const route = { runtimeId, observer: true, historyTarget: { session_id: nativeRuntime.session_id } };
  assert.deepEqual(opening.args, route);
  opening.status.resolve(sample.status);
  const observer = await opening.connected;
  assert.ok(observer);
  assert.equal(observer.binding.identity.agentPid, 62);
  assert.equal(observer.binding.identity.historySourceId, leasedHistorySource);
  assert.equal(observer.confirmation.pending, false);
  await attemptMutations(observer);
  assertNoHistoryMutations(fixture);

  await observeNativeReadiness(t, fixture, observer);
  assert.equal(fixture.requestControl(), true);
  const denied = nativeAttachment(firstView);
  const preparing = await fixture.beginAttach("ordinary", denied);
  const upgradeFrom = (source: BoundTerminal) => {
    const reconnect = restoration(source, 62, nativeRuntime);
    return { runtimeId, observerUpgrade: { restoration: reconnect.restoration,
      owner: { kind: "history", source_id: leasedHistorySource } } };
  };
  assert.deepEqual(preparing.args, upgradeFrom(observer.binding));
  preparing.status.resolve(denied.status);
  const candidate = await preparing.connected;
  assert.ok(candidate);
  observer.scope.retire();
  assert.deepEqual(fixture.counts("terminal_detach"), []);
  assert.equal(candidate.binding.restoredControl, true);
  const geometryFor = (attachment: typeof sample) => {
    const grid = { size, sampled_at_us: 1 };
    return { status: attachment.status, bridge_pty: grid, client: grid };
  };
  let ack = fixture.park("terminal_acknowledge_grid");
  let grant = fixture.park("terminal_confirm_writer");
  const deniedStream = candidate.run();
  assert.deepEqual(await ack.entered, { viewId: firstView, acknowledgement: {
    renderer_id: fixtureId(16), epoch: null, revision: 0, size, focused: false,
  } });
  await attemptMutations(candidate);
  assert.deepEqual(fixture.counts("terminal_input"), []);
  assert.deepEqual(fixture.counts("terminal_resize"), []);
  assert.deepEqual(fixture.counts("terminal_confirm_writer"), []);
  const refusedRead = fixture.park("terminal_read");
  ack.resolve(geometryFor(denied));
  assert.deepEqual(await grant.entered, writerAssertions(firstView, nativeRuntime, nativeAgent, 62));
  await refusedRead.entered;
  assert.deepEqual(fixture.counts("terminal_detach"), []);
  grant.reject(Error("another owner"));
  await candidate.confirmation.settled;
  refusedRead.resolve(nativeData([], denied, nativeIncarnation));
  await deniedStream;
  assert.equal(candidate.scope.canWrite, false);
  assert.equal(fixture.entry(), "observer");
  assert.equal(fixture.counts("terminal_detach").some(args => (args as { viewId: string }).viewId === observedView), true);
  assert.equal(fixture.counts("terminal_detach").some(args => (args as { viewId: string }).viewId === firstView), true);

  const replacement = nativeAttachment(fixtureId(42));
  const fallback = await fixture.beginAttach("observer", replacement);
  assert.deepEqual(fallback.args, route);
  fallback.status.resolve(replacement.status);
  const nextObserver = await fallback.connected;
  assert.ok(nextObserver);
  await observeNativeReadiness(t, fixture, nextObserver);
  assert.equal(fixture.requestControl(), true);
  const fresh = nativeAttachment(finalView);
  const granting = await fixture.beginAttach("ordinary", fresh, undefined, { last: completeW1Continuation });
  assert.deepEqual(granting.args, upgradeFrom(nextObserver.binding));
  granting.status.resolve(fresh.status);
  const controller = await granting.connected;
  assert.ok(controller);
  nextObserver.scope.retire();
  ack = fixture.park("terminal_acknowledge_grid");
  grant = fixture.park("terminal_confirm_writer");
  const parked = fixture.park("terminal_read");
  const missingIncarnation = fixture.park("terminal_read");
  const writable = fixture.park("terminal_read");
  const loss = fixture.park("terminal_read");
  const afterLoss = fixture.park("terminal_read");
  const end = fixture.park("terminal_read");
  const stream = controller.run();
  await ack.entered;
  await attemptMutations(controller);
  assert.equal(fixture.counts("terminal_confirm_writer").length, 1);
  ack.resolve(geometryFor(fresh));
  assert.deepEqual(await grant.entered, writerAssertions(finalView, nativeRuntime, nativeAgent, 62));
  await parked.entered;
  await attemptMutations(controller);
  assert.deepEqual(fixture.counts("terminal_input"), []);
  assert.deepEqual(fixture.counts("terminal_resize"), []);
  grant.resolve(undefined);
  await controller.confirmation.settled;
  parked.resolve(nativeData([65], fresh, nativeIncarnation));
  await missingIncarnation.entered;
  assert.equal(controller.scope.canWrite, false);
  const { paste_incarnation: _, ...unproved } = nativeData([66], fresh, nativeIncarnation);
  missingIncarnation.resolve(unproved);
  await writable.entered;
  assert.equal(controller.scope.canWrite, false);
  writable.resolve(nativeData([66], fresh, newIncarnation));
  await loss.entered;
  assert.equal(controller.scope.canWrite, true);
  const input = fixture.park("terminal_input");
  const sending = controller.scope.send(Uint8Array.of(88));
  assert.deepEqual(await input.entered, { viewId: finalView, data: [88], incarnation: newIncarnation });
  input.resolve(undefined);
  await sending;
  const resize = fixture.park("terminal_resize");
  controller.scheduleLayout();
  const resizing = controller.flushResize();
  assert.deepEqual(await resize.entered, { viewId: finalView, epoch: { agent: nativeAgent, owner: nativeOwner },
    size: { cols: 100, rows: 30 }, incarnation: newIncarnation });
  resize.resolve({ result: "busy", terminal: fresh.status.terminal, size: { cols: 100, rows: 30 } });
  await resizing;
  const pendingInput = fixture.park("terminal_input");
  const outstanding = controller.scope.send(Uint8Array.of(89));
  assert.deepEqual(await pendingInput.entered, { viewId: finalView, data: [89], incarnation: newIncarnation });
  const queued = controller.scope.send(Uint8Array.of(90));
  const queuedPaste = controller.scope.paste(Uint8Array.of(91));
  assert.equal(fixture.delivery.mayRestore, false);
  assert.equal((await fixture.refreshMounted(nativeRuntime)).key, controller.binding.mountKey);
  assert.equal(controller.scope.owns(finalView), true);
  controller.scheduleLayout();
  assert.equal(controller.layoutScheduled(), true);
  const beforeLoss = fixture.calls.length;
  const renderer = controller.displayed;
  controller.beforeRender(async () => {
    assert.equal(controller.scope.canWrite, false);
    assert.equal(renderer.options.disableStdin, true);
    assert.equal(controller.layoutScheduled(), false);
  });
  loss.resolve(nativeData([67]));
  assert.deepEqual(await afterLoss.entered, { viewId: finalView });
  controller.beforeRender(async () => {});
  await attemptMutations(controller);
  assert.equal(controller.scope.canWrite, false);
  fixture.loseHistory();
  assert.equal(fixture.selected().observation, controller.binding);
  pendingInput.resolve(undefined);
  await Promise.all([outstanding, queued, queuedPaste]);
  afterLoss.resolve(nativeData([68]));
  assert.deepEqual(await end.entered, { viewId: finalView });
  fixture.publishHistory(w1History);
  assert.equal(controller.scope.owns(finalView), true);
  assert.equal(controller.scope.canWrite, false);
  assert.equal(renderer.buffer.active.getLine(0)?.translateToString(true), "ABBCD");
  assert.equal(controller.disposals(), 0);
  assert.deepEqual(fixture.calls.slice(beforeLoss).map(call => call.command), ["terminal_read", "terminal_read"]);

  controller.scope.retire();
  end.resolve(nativeData([]));
  await stream;
  assert.equal(fixture.entry(), "observer");
  const recovered = nativeAttachment(fixtureId(43));
  const reopening = await fixture.beginAttach("observer", recovered);
  assert.deepEqual(reopening.args, route);
  reopening.status.resolve(recovered.status);
  const recoveredObserver = await reopening.connected;
  assert.ok(recoveredObserver);
  await observeNativeReadiness(t, fixture, recoveredObserver);
  assert.equal(fixture.requestControl(), true);
  const unselected = nativeAttachment(fixtureId(44));
  const regrant = await fixture.beginAttach("ordinary", unselected);
  assert.deepEqual(regrant.args, upgradeFrom(recoveredObserver.binding));
  regrant.status.resolve(unselected.status);
  const pendingControl = await regrant.connected;
  assert.ok(pendingControl);
  ack = fixture.park("terminal_acknowledge_grid");
  grant = fixture.park("terminal_confirm_writer");
  const pendingRead = fixture.park("terminal_read");
  const pendingStream = pendingControl.run();
  await ack.entered;
  ack.resolve(geometryFor(unselected));
  await grant.entered;
  await pendingRead.entered;
  fixture.select(secondTab);
  grant.resolve(undefined);
  await pendingControl.confirmation.settled;
  pendingRead.resolve(nativeData([67], unselected, newIncarnation));
  await pendingStream;
  assert.equal(pendingControl.confirmation.confirmed, false);
  await attemptMutations(pendingControl);
  assert.equal(fixture.counts("terminal_input").length, 2);
  assert.equal(fixture.counts("terminal_resize").length, 1);

  fixture.select(runtimeId);
  const observingAgain = nativeAttachment(fixtureId(45));
  const observerOpening = await fixture.beginAttach("observer", observingAgain);
  observerOpening.status.resolve(observingAgain.status);
  const currentObserver = await observerOpening.connected;
  assert.ok(currentObserver);
  await observeNativeReadiness(t, fixture, currentObserver);
  assert.equal(fixture.requestControl(), true);
  const restored = nativeAttachment(fixtureId(46));
  const restoredOpening = await fixture.beginAttach("ordinary", restored);
  assert.deepEqual(restoredOpening.args, upgradeFrom(currentObserver.binding));
  restoredOpening.status.resolve(restored.status);
  const newController = await restoredOpening.connected;
  assert.ok(newController);
  currentObserver.scope.retire();
  ack = fixture.park("terminal_acknowledge_grid");
  grant = fixture.park("terminal_confirm_writer");
  const beforeConfirmation = fixture.park("terminal_read");
  const afterConfirmation = fixture.park("terminal_read");
  const finalRead = fixture.park("terminal_read");
  const restoredStream = newController.run();
  await ack.entered;
  ack.resolve(geometryFor(restored));
  assert.deepEqual(await grant.entered, writerAssertions(restored.view_id, nativeRuntime, nativeAgent, 62));
  await beforeConfirmation.entered;
  await attemptMutations(newController);
  grant.resolve(undefined);
  await newController.confirmation.settled;
  const incarnation = fixtureId(47);
  beforeConfirmation.resolve(nativeData([69], restored, incarnation));
  await afterConfirmation.entered;
  assert.equal(newController.scope.canWrite, false);
  afterConfirmation.resolve(nativeData([70], restored, incarnation));
  await finalRead.entered;
  assert.equal(newController.scope.canWrite, true);
  finalRead.resolve(nativeClosure({ reason: "eof" }));
  await restoredStream;
  assert.deepEqual(fixture.counts("local_inventory"), []);
});

function historyOpenAttempt(row: SessionHistoryRow) {
  const { row: saved, intent } = selectW1History(row);
  const views: SessionViews = intent ? openView({ active: null, open: [] }, intent.runtimeId, [intent.runtimeId])
    : { active: null, open: [] };
  const sample = intent ? w1HistoryInventory(saved, intent) : null;
  let record: TerminalRecord | undefined;
  const mounted = () => terminalPanel(views, runtimeId, sample, intent, record, false, 0);
  const scope = new TerminalViewScope({
    input: (viewId, data, incarnation) => localClient.input({ viewId, data, incarnation }),
    inputFailure: () => assert.fail("observer sent input"),
    retire() {},
    reconnect: () => assert.fail("unexpected observer reconnect"),
  });
  const mode = mountedTerminalEntry(mounted(), undefined, true);
  const open = async () => {
    if (!mode) return;
    return adoptCurrentTerminal(runtimeId, null, mode, mounted, () => true, scope, binding => {
      record = updateTerminalRecord(record, mounted(), binding, "bound", null, 0, 0);
      return record !== undefined;
    }, Promise.resolve(), localClient);
  };
  return { saved, scope, mode, mounted, open, binding: () => record?.binding };
}

function assertNoHistoryMutations(fixture: MountedFixture) {
  for (const command of ["terminal_confirm_writer", "terminal_input", "terminal_resize", "local_create_session"]) {
    assert.deepEqual(fixture.counts(command), [], command);
  }
  assert.equal(fixture.counts("terminal_attach").some(args => (args as { observer?: boolean }).observer !== true), false);
  assert.deepEqual(fixture.counts("local_inventory"), []);
}

test("W1 history Open attaches read-only through the original owner", async t => {
  const fixture = mountedNativeFixture(t);
  const pending = fixture.park("terminal_attach");
  const attempt = historyOpenAttempt(w1History);
  assert.equal(attempt.binding(), undefined);
  assert.equal(attempt.mode, "observer");
  const opening = attempt.open();
  const expected = { runtimeId, observer: true, historyTarget: { session_id: w1History.session_id } };
  assert.deepEqual(await pending.entered, expected);
  pending.resolve(nativeAttachment(observedView));
  const result = await opening;
  assert.ok(result);
  assert.equal(attempt.binding(), result.binding);
  assert.equal(result.binding.identity.historySourceId, leasedHistorySource);
  assert.equal(result.binding.identity.agentPid, 62);
  assert.equal(result.binding.identity.sessionId, w1History.session_id);
  assert.equal(result.binding.terminal.target.runtime_id, runtimeId);
  assert.equal(result.binding.terminal.view_id, observedView);
  assert.equal(result.binding.readOnly, true);
  const confirmation = confirmMountedWriter(result, "observer", attempt.mounted, () => true,
    { scope: attempt.scope, access: () => "attached", revokeMutations() {}, identityChanged() {} },
    () => assert.fail("observer started writer recovery"), localClient);
  await confirmation.settled;
  assert.equal(confirmation.armed, false);
  assert.equal(attempt.scope.canWrite, false);
  await attempt.scope.send(Uint8Array.of(65));
  assert.deepEqual(fixture.counts("terminal_attach"), [expected]);
  assertNoHistoryMutations(fixture);
});

test("W1 history Open refuses unavailable or mismatched source without attaching", async t => {
  const fixture = mountedNativeFixture(t);
  assert.ok(w1History.original_owner);
  const cases: SessionHistoryRow[] = [
    { ...w1History, observation: "unavailable", original_owner: null },
    { ...w1History, original_owner: { ...w1History.original_owner, sourceId: fixtureId(42) } },
    { ...w1History, operation_id: null },
  ];
  for (const row of cases) {
    fixture.resetCalls();
    const attempt = historyOpenAttempt(row);
    assert.equal(attempt.saved.session_id, w1History.session_id);
    assert.equal(attempt.saved.runtime_id, runtimeId);
    assert.equal(attempt.saved.observation, "unavailable");
    assert.equal(await attempt.open(), undefined);
    assert.equal(attempt.binding(), undefined);
    assert.equal(attempt.scope.viewId, null);
    assert.equal(attempt.scope.canWrite, false);
    assert.deepEqual(fixture.counts("terminal_attach"), []);
    assertNoHistoryMutations(fixture);
  }
});

test("history pages deduplicate by session and keep equal workspace labels distinct", async () => {
  const second = { ...w1History, session_id: fixtureId(50), runtime_id: fixtureId(51), workspace_id: fixtureId(52) };
  const missing = { ...w1History, session_id: fixtureId(60), runtime_id: fixtureId(61), workspace_id: null, workspace_label: null };
  const cursor = fixtureId(80).replace(/-/g, "");
  const rows = await readSessionHistory(async after => after === null
    ? { result: "history", rows: [w1History, second], next_cursor: cursor }
    : { result: "history", rows: [second, missing], next_cursor: null });
  const result = historyWorkspaceGroups(rows);
  assert.deepEqual(result.map(group => [group.workspaceId, group.label, group.rows.length]), [
    [w1History.workspace_id, "Shared project", 1], [second.workspace_id, "Shared project", 1], [null, null, 1],
  ]);
  assert.equal(historyRuntime(w1History, inventory(nativeRuntime)), undefined);
  const w3: SessionHistoryRow = { ...w1History, origin: "managed", source_id: null, original_owner: null };
  assert.equal(historyRuntime(w3, inventory(nativeRuntime)), nativeRuntime);
  assert.equal(historyRuntime(w3, inventory({ ...nativeRuntime, operation_id: fixtureId(75) })), undefined);
});

test("the sidebar, saved restore and mounted renderer use the checked production paths", () => {
  const app = readFileSync(new URL("./App.tsx", import.meta.url), "utf8");
  const view = readFileSync(new URL("./TerminalView.tsx", import.meta.url), "utf8");
  const controller = readFileSync(new URL("./session-state.ts", import.meta.url), "utf8");
  const native = readFileSync(new URL("../src-tauri/src/lib.rs", import.meta.url), "utf8");
  const bridge = readFileSync(new URL("../../../crates/desktop-bridge/src/lib.rs", import.meta.url), "utf8");
  assert.match(app, /!requiresTerminalReopen\(record\?\.state\) && currentAttachment[\s\S]+explicitTerminalOpen\(status, latest, store.exposure\(id\)/);
  assert.match(app, /showCreated\(decision, "user"\)[\s\S]+approveExternal\(latest\)[\s\S]+if \(retry && latestRecord\?\.state === "view-closed"\) reconnectClosedTerminal\(id, latestRecord.binding, latestRecord.attempt\)[\s\S]+if \(retry && latestRecord\?\.state === "retired"\)/);
  assert.match(app, /beginTerminalReconnect\(currentAttachment\(id, binding, attempt\)[\s\S]+onReconnectClosed=\{reconnectClosedTerminal\}/);
  assert.match(app, /const reconnectClosedTerminal = useCallback\([\s\S]+refreshHistory\(\).then\(rows => \{[\s\S]+w1HistoryInventory\(rows\?\.get\(w1.sessionId\), w1\)[\s\S]+reconnectCurrentTerminal\(id, binding, attempt\)/);
  assert.match(app, /verifiedLabSavedTab\(tab, observed, exposure, externalRef\.current\.get\(id\)\)[\s\S]+verifiedSavedTab\(tab, (?:historyCurrent\.current\?\.rows \?\? null|historyRows), observed, exposure, restoration\?\.claim\)/);
  assert.match(app, /const panelFor = useCallback\([\s\S]+restoredTerminalPanel\(views, tab, canObserve \? verifyRestored[\s\S]+return panelFor\(id, record\)/);
  assert.match(app, /historyWorkspaceGroups\(\[\.\.\.historyBySession\.values\(\)\]\)[\s\S]+key=\{group\.workspaceId \?\? "unavailable"\}[\s\S]+key=\{row\.session_id\}[\s\S]+renderedHistory\?\.revision === history\.revision[\s\S]+selectHistory\(row, renderedHistory\.revision\)/);
  assert.match(app, /catalogOnlyFault\(currentServices.current\)[\s\S]+terminalPanel\(views, id, w1 && canObserve \? w1HistoryInventory\(row, w1\) : observed/);
  assert.match(app, /if \(!canObserveInventory\) \{\s*publishInventory[\s\S]+\}, \[canObserveInventory, publishInventory\]\)/);
  assert.match(app, /Завантажуємо історію сесій…[\s\S]+Немає відкритих вкладок[\s\S]+Ще немає сесій/);
  assert.match(controller, /historyTarget: \{ session_id: identity.sessionId \}/);
  assert.match(native, /history_target: Option<HistoryTarget>[\s\S]+bridge\s*\.attach_history_observer\(&runtime_id, target\)/);
  assert.match(app, /sample < appliedInventory.current[\s\S]+inventoryRef.current = inventory;[\s\S]+refreshTerminalRecord\(record, inventory\)[\s\S]+setRuntimes\(inventory.runtimes\)[\s\S]+await localClient.inventory\(\)[\s\S]+publishInventory\(sample, inventory\)/);
  assert.match(app, /fromHistory \? await localClient.inventory\(\).catch\(\(\) => null\)[\s\S]+publishInventory\(sample, sampled\)[\s\S]+historyRuntime\(row, sampled\)/);
  assert.match(app, /updateTerminalRecord\(current, currentAttachment\(id, previous, attempt\)/);
  assert.match(app, /<TerminalView key=\{props.mounted.key\}[\s\S]+panels.map\([\s\S]+<section key=\{id\}[\s\S]+hidden=\{id !== activeId\}[\s\S]+<PanelTerminal[\s\S]+previousBinding=\{previousBinding\}[\s\S]+currentAttachment=\{currentAttachment\}/);
  assert.match(view, /mountedTerminalEffect\(mounted, activeEffect.current,/);
  assert.match(view, /stopMounted = startStream\(mode, previous\)[\s\S]+stopCandidate = startStream\("ordinary", request.observer, request, admission\)/);
  assert.match(view, /controlAttempt.current\?\.check\(\)[\s\S]+updateEligibility.current\?\.\(\)[\s\S]+updateMountedStream\(streamEligibility, confirmation\)/);
  assert.match(view, /inputEligible: \(\) => rendererOpened && !controlAttempt.current &&\s+attachmentMode === "ordinary" && access\(\) === "attached"/);
  assert.match(view, /const pending = detach\(view, failure\);\s+if \(ownsRenderer\) detached.current = pending/);
  assert.match(view, /const current = \(\) => resolve\(ownsRenderer \? binding \?\? previous : previous\)[\s\S]+if \(currentIntent\(\)\) setRetry/);
  assert.match(view, /mountedTerminalEntry\(initial, retainedRenderer.current\?\.binding, delivery.mayRestore\) !== mode/);
  assert.match(view, /admission.admit\(\(\) => onBinding\(accepted, "bound", previous, attempt\)\)[\s\S]+stopMounted\(\);\s+ownsRenderer = true/);
  assert.match(view, /makeRefusedWriterReconnect\(scope,[\s\S]+onBinding\(accepted, "view-closed", accepted, attempt\)[\s\S]+scope.retire\(\);\s+onReconnectClosed\(runtimeId, accepted, attempt\)[\s\S]+if \(confirmation\?\.refused\) \{\s+if \(binding\) void reconnectRefused\(binding, confirmation\)/);
  assert.match(view, /adoptCurrentTerminal\(runtimeId, previous, attachmentMode,[\s\S]+terminalProofOnly\(current\(\), attachmentMode[\s\S]+onBinding\(accepted, proofOnly \? "proved" : "bound", previous, attempt\)[\s\S]+detached\.current, localClient, admission\?\.cancelled\)/);
  assert.match(view, /if \(proofOnly\) \{\s*scope.retire\(\);\s*return;\s*\}[\s\S]+confirmMountedWriter\(candidate,[\s\S]+await runMountedTerminalStream\(\{[\s\S]+localClient.read\(view\)[\s\S]+if \(!chunk.writable\) revokeMutations\(\);\s*return protocol.consume\(scope, view, chunk, \(\) => \{\s*if \(!chunk.writable\) report\(\);\s*return render\(\);/);
  assert.match(view, /const authority = scope.canWrite \? "Ви керуєте" : owner \? `Режим перегляду/);
  assert.match(view, /acceptMountedRenderer\(current\(\), candidate.binding,[\s\S]+onBinding\(candidate.binding, "rendered", candidate.binding, attempt\)[\s\S]+retainedAtEntry\?\.dispose\(\)[\s\S]+openRenderer\(\)[\s\S]+eof\(state\) \{\s+retained = onBinding\(candidate.binding, state/);
  assert.match(view, /mounted.mode === "completed" \? "Процес завершився · режим перегляду"[\s\S]+mounted.mode === "view-closed" && !intent \? "Потік термінала закрито · режим перегляду"/);
  assert.match(view, /disabled=\{requestingControl \|\| intent\?\.reconnect === true \|\| \(!intent && !explicitClosedReconnect\(mounted\)\)\}[\s\S]+explicitClosedReconnect\(current\)[\s\S]+onReconnectClosed\(runtimeId, closedBinding, attempt\)/);
  assert.match(view, /beginRestoredControl\(mounted, observerReadiness.current, delivery.mayRestore\)[\s\S]+currentAttachment\(runtimeId, observer, attempt\)[\s\S]+beginRestoredControl\(current, readiness, delivery.mayRestore\)[\s\S]+Запросити керування/);
  assert.match(controller, /await attachCurrentTerminal\([\s\S]+scope.bind\(terminal.view_id\)[\s\S]+accept\(binding\)/);
  assert.match(controller, /if \(!armed && confirmed && canConfirm\(\)\) \{[\s\S]+scope.setInputEligible\(true\)[\s\S]+await client.confirmWriter\(terminal,[\s\S]+confirmed = true;\s+updateEligibility\(access\)/);
  assert.match(native, /#\[cfg\(target_os = "macos"\)\]\s*mod desktop[\s\S]+bridge.attach_observer\(&runtime_id\)[\s\S]+bridge.restore_attachment\(&runtime_id, expected\)[\s\S]+bridge.upgrade_observer\(&runtime_id, upgrade\)[\s\S]+bridge.prepare_attachment\(&runtime_id\)[\s\S]+terminal_confirm_writer\([\s\S]+\.confirm_writer\(terminal, expected\)/);
  assert.match(native, /#\[cfg\(target_os = "macos"\)\]\s*let builder = \{[\s\S]+desktop::terminal_attach,\s*desktop::terminal_confirm_writer,[\s\S]+#\[cfg\(not\(target_os = "macos"\)\)\]\s*let builder = builder.invoke_handler\(tauri::generate_handler!\[scaffold_status\]\)/);
  assert.match(bridge, /mode.check_opened\(&status.terminal\)[\s\S]+prove_attachment\(&view, &status\).await\?[\s\S]+mode.prepare_control\(&view, &status\)[\s\S]+candidate.proof = Some[\s\S]+else if matches!\(mode, AttachmentMode::Ordinary\) \{\s*start_control\(&view\)/);
  assert.match(bridge, /pub async fn confirm_writer\([\s\S]+self\.confirm_writer_with\([\s\S]+\.await\s*\}/);
  assert.match(bridge, /async fn confirm_writer_with\([\s\S]+confirm_upgrade_control\(&view, expected, writer, expires, corroborate_grant\)[\s\S]+start_control_loop\(&view, true\);[\s\S]+let \(current, _\) = views.writer_candidate\(&terminal, expected\)\?[\s\S]+views.forget_writer_candidate\(&terminal\);[\s\S]+start_control_loop\(&view, restored.is_some\(\)\)/);
});
