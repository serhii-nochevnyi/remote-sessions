import assert from "node:assert/strict";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { registerHooks } from "node:module";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { act, createElement } from "react";
import { createRoot } from "react-dom/client";
import ts from "typescript";
import { loadPresentation, parsePresentation, savedTab } from "./presentation-preferences.ts";
import type { CreateExposure, SavedTab } from "./presentation-preferences.ts";
import test from "node:test";
import { historyStopPresentation, localDiagnostics, sessionDiagnostic } from "./local-product.ts";
import type { LocalServiceStatus } from "./local-product.ts";
import type { Chunk, DesktopSessionHistoryRow, Inventory, LocalCreate, ProviderProfile, RuntimeInfo, StopIdentity } from "./local-client.ts";

const service: LocalServiceStatus = {
  setup: "complete", agent_ready: true, tmux_binary_ready: true, tmux_binary_version: "3.8",
  tmux_server_ready: true, tmux_server_version: "3.8", catalog_ready: true,
  can_setup: false, can_repair: true, issue: null,
};

test("W3 actionable diagnostics", () => {
  const id = "11111111-1111-4111-8111-111111111111";
  const row: DesktopSessionHistoryRow = {
    session_id: id, runtime_id: id, provider: "codex", workspace_id: id, workspace_label: "Workspace",
    display_name: "Saved session", origin: "managed", observation: "running", operation_id: id,
    source_id: null, original_owner: null, title_revision: 0, can_stop: true, stop_operation: null,
  };
  const history = { rows: [row], fault: null };
  const ready = { claude_code: "ready", codex: "ready" } as const;
  const diagnostics = localDiagnostics(service, ready, history, true);
  assert.deepEqual(diagnostics.providers, { claude_code: "Готовий", codex: "Готовий" });
  assert.equal(diagnostics.tmux.ready, true);
  assert.equal(diagnostics.actions.repair, true);
  assert.equal(diagnostics.actions.historyRecheck, false);
  assert.equal(sessionDiagnostic(row, null, true).available, true);
  const partial = localDiagnostics(service, { ...ready, codex: "missing" }, history, true);
  assert.equal(partial.providers.claude_code, "Готовий");
  assert.match(partial.providers.codex, /Недоступний/);
  const mismatch = localDiagnostics({ ...service, tmux_server_version: "3.7" }, ready, history, true);
  assert.deepEqual(mismatch.tmux, { binary: "3.8", server: "3.7", mismatch: true, ready: false });
  const fault = localDiagnostics(service, ready, { ...history, fault: "History unavailable" }, true);
  assert.equal(fault.rows, history.rows);
  assert.equal(fault.service, service);
  assert.deepEqual(fault.providers, diagnostics.providers);
  assert.equal(fault.tmux.ready, true);
  assert.equal(fault.actions.historyRecheck, true);
  assert.deepEqual(sessionDiagnostic(row, fault.historyFault, true), { available: false, status: "unavailable" });
  const ambiguous = localDiagnostics({ ...service, setup: "blocked", can_repair: false, issue: "label_occupied" },
    null, history, false);
  assert.deepEqual(ambiguous.actions, { setup: false, repair: false, recheck: true, historyRecheck: false });
});

test("History shows Running and refreshes the original unconfirmed Stop", () => {
  const operation: StopIdentity = {
    session_id: "11111111-1111-4111-8111-111111111111",
    runtime_id: "22222222-2222-4222-8222-222222222222",
    mutation_id: "33333333-3333-4333-8333-333333333333",
  };
  const row: DesktopSessionHistoryRow = {
    session_id: operation.session_id, runtime_id: operation.runtime_id, provider: "codex",
    workspace_id: operation.session_id, workspace_label: "Workspace", display_name: "Saved session",
    origin: "managed", observation: "running", operation_id: "44444444-4444-4444-8444-444444444444",
    source_id: null, original_owner: null, title_revision: 0, can_stop: true, stop_operation: null,
  };
  const ready = { available: true, status: "running", canStop: true, refreshOperation: undefined };
  const pending = { ...ready, canStop: false, refreshOperation: operation };
  const unavailable = { ...pending, available: false, status: "unavailable" };
  const stop = { operation, claim: row };
  const evidence = { pending: stop, fresh: true, inventoryOmitsTarget: false };
  assert.deepEqual(historyStopPresentation(row, null, true), ready);
  assert.deepEqual(historyStopPresentation(row, null, true, { ...evidence, current: row }), unavailable);

  const refreshed: DesktopSessionHistoryRow = {
    ...row, can_stop: false, stop_operation: { operation, status: "unconfirmed" },
  };
  const otherMutation = { ...operation, mutation_id: "66666666-6666-4666-8666-666666666666" };
  assert.deepEqual(historyStopPresentation(refreshed, null, true, { ...evidence, current: refreshed, pending: undefined }), pending);
  assert.deepEqual(historyStopPresentation(refreshed, null, false, { ...evidence, current: refreshed }), unavailable);
  const omitted = { ...evidence, current: refreshed, inventoryOmitsTarget: true };
  assert.deepEqual(historyStopPresentation(refreshed, null, false, omitted), { ...pending, available: false });
  assert.deepEqual(historyStopPresentation(refreshed, null, false, { ...omitted, fresh: false }), unavailable);
  assert.deepEqual(historyStopPresentation(refreshed, null, false, {
    ...omitted, current: { ...refreshed, stop_operation: { operation: otherMutation, status: "unconfirmed" } },
  }), unavailable);
  assert.deepEqual(historyStopPresentation(refreshed, "History unavailable", true, { ...evidence, current: refreshed }), unavailable);
  assert.deepEqual(historyStopPresentation(refreshed, null, true, { ...evidence, current: undefined }), unavailable);
  assert.deepEqual(historyStopPresentation(refreshed, null, true, { ...evidence, current: { ...refreshed, observation: "unavailable" } }), unavailable);
  assert.deepEqual(historyStopPresentation(refreshed, null, true, {
    ...evidence, current: { ...refreshed, stop_operation: { operation: otherMutation, status: "unconfirmed" } },
  }), unavailable);
  const exited: DesktopSessionHistoryRow = { ...refreshed, observation: "confirmed_exited" };
  const settled: DesktopSessionHistoryRow = { ...exited, stop_operation: { operation, status: "stopped" } };
  const exitedPending = { ...unavailable, status: "confirmed_exited" };
  assert.deepEqual(historyStopPresentation(exited, "History unavailable", false, { ...evidence, current: undefined }), exitedPending);
  assert.deepEqual(historyStopPresentation(exited, null, false, {
    ...evidence, current: { ...exited, observation: "unavailable" },
  }), exitedPending);
  assert.deepEqual(historyStopPresentation(settled, null, false, { ...evidence, current: settled, fresh: false }), exitedPending);
  assert.deepEqual(historyStopPresentation(settled, null, false, { ...evidence, current: settled }),
    { available: false, status: "stopped", canStop: false, refreshOperation: undefined });
  for (const replacement of [
    { session_id: testId(35), stop_operation: null },
    { runtime_id: testId(35), stop_operation: null },
    { provider: "claude_code" },
    { operation_id: testId(35) },
    { stop_operation: { operation: otherMutation, status: "unconfirmed" } },
  ] as const) {
    const conflicting = { ...exited, ...replacement };
    assert.deepEqual(historyStopPresentation(exited, null, false, { ...evidence, current: conflicting, fresh: false }), unavailable);
    assert.deepEqual(historyStopPresentation(conflicting, "History unavailable", false, { ...evidence, current: undefined }), unavailable);
  }
});

test("the History row renders the presentation and refreshes Stop status only", () => {
  const app = readFileSync(new URL("./App.tsx", import.meta.url), "utf8");
  const row = app.match(/\{group\.rows\.map\(saved => \{([\s\S]*?)\n\s*\}\)\}/)?.[1];
  assert.ok(row);
  assert.match(row, /const pending = pendingStops\.get\(row\.session_id\);[\s\S]+historyStopPresentation\(row, history\.fault,[\s\S]+\{ current, pending, fresh, inventoryOmitsTarget \}\);[\s\S]+const refreshStop = journalOperation && \(pending \?\?/);
  assert.match(row, /<small>\{historyProvider\(row\)\}[^\n]*<\/small>\s+<small>\{historyStatus\[status\]\}<\/small>/);
  assert.match(row, /\{canStop && !refreshStop &&\s+<button type="button"[^\n]*\n\s+onClick=\{event => openSessionAction\("stop", row, event\.currentTarget\)\}>[^<]+<\/button>\}/);
  assert.match(row, /\{refreshStop && <div>\s+<p role="status">\{stopUnconfirmed\}<\/p>\s+<button type="button" onClick=\{\(\) => void readStop\(refreshStop, false\)\}>[^<]+<\/button>\s+<\/div>\}/);
});

type Listener = (event: Event) => void;

class FixtureElement {
  readonly namespaceURI = "http://www.w3.org/1999/xhtml";
  readonly children: FixtureElement[] = [];
  readonly style = {};
  readonly attributes = new Map<string, string>();
  private readonly listeners = new Map<string, Listener>();
  private text = "";
  parentNode: FixtureElement | null = null;

  readonly localName: string;
  readonly ownerDocument: FixtureDocument | null;
  readonly nodeType: number;

  constructor(localName: string, ownerDocument: FixtureDocument | null, nodeType = 1) {
    this.localName = localName;
    this.ownerDocument = ownerDocument;
    this.nodeType = nodeType;
  }

  get tagName() { return this.localName.toUpperCase(); }
  get nodeName() { return this.tagName; }
  get textContent(): string { return this.text + this.children.map(node => node.textContent).join(""); }
  set textContent(text: string) {
    for (const child of this.children) child.parentNode = null;
    this.children.length = 0;
    this.text = text;
  }
  set nodeValue(text: string) { this.textContent = text; }

  setAttribute(name: string, value: string) { this.attributes.set(name, String(value)); }
  removeAttribute(name: string) { this.attributes.delete(name); }
  appendChild(node: FixtureElement) { this.insertBefore(node, null); }
  insertBefore(node: FixtureElement, before: FixtureElement | null) {
    node.parentNode?.removeChild(node);
    const index = before ? this.children.indexOf(before) : this.children.length;
    assert(index >= 0);
    this.children.splice(index, 0, node);
    node.parentNode = this;
  }
  removeChild(node: FixtureElement) {
    const index = this.children.indexOf(node);
    assert(index >= 0);
    this.children.splice(index, 1);
    node.parentNode = null;
  }

  addEventListener(type: string, listener: Listener, capture = false) {
    this.listeners.set(`${type}:${capture}`, listener);
  }
  removeEventListener(type: string, listener: Listener, capture = false) {
    const key = `${type}:${capture}`;
    if (this.listeners.get(key) === listener) this.listeners.delete(key);
  }

  click() {
    assert(!this.attributes.has("disabled"), "control is enabled");
    this.dispatch("click");
  }

  dispatch(type: string, properties: Record<string, unknown> = {}) {
    const event = new Event(type, { bubbles: true, cancelable: true });
    Object.defineProperty(event, "target", { value: this });
    for (const [key, value] of Object.entries(properties)) Object.defineProperty(event, key, { value });
    const path: FixtureElement[] = [];
    for (let node: FixtureElement | null = this; node; node = node.parentNode) path.push(node);
    for (const node of [...path].reverse()) node.listeners.get(`${type}:true`)?.(event);
    for (const node of path) node.listeners.get(`${type}:false`)?.(event);
  }

  closest(tag: string): FixtureElement | null {
    return this.localName === tag ? this : this.parentNode?.closest(tag) ?? null;
  }

  querySelector(tag: string) {
    return this.find(node => node !== this && node.localName === tag) ?? null;
  }

  showModal() { this.setAttribute("open", ""); }
  close() { this.removeAttribute("open"); }

  querySelectorAll(selector: string): FixtureElement[] {
    assert.equal(selector, '[role="tab"]');
    return this.children.flatMap(child => [
      ...(child.attributes.get("role") === "tab" ? [child] : []),
      ...child.querySelectorAll(selector),
    ]);
  }

  contains(node: FixtureElement): boolean {
    return this === node || this.children.some(child => child.contains(node));
  }

  focus() {
    if (this.ownerDocument) this.ownerDocument.activeElement = this;
  }

  find(predicate: (element: FixtureElement) => boolean): FixtureElement | undefined {
    if (predicate(this)) return this;
    for (const child of this.children) {
      const match = child.find(predicate);
      if (match) return match;
    }
  }
}

class FixtureDocument extends FixtureElement {
  readonly body = this.createElement("body");
  activeElement = this.body;
  defaultView?: object;
  constructor() {
    super("#document", null, 9);
    this.appendChild(this.body);
  }
  getElementById(id: string) {
    return this.find(node => node.attributes.get("id") === id) ?? null;
  }
  createElement(name: string) { return new FixtureElement(name, this); }
  createTextNode(text: string) {
    const node = new FixtureElement("#text", this, 3);
    node.textContent = text;
    return node;
  }
}

const testId = (suffix: number) => `12345678-1000-4000-8000-${String(suffix).padStart(12, "0")}`;
const legacyRuntime = {
  runtime_id: testId(1), session_id: testId(2), origin: "legacy", operation_id: null, workspace_id: null,
  command: "codex", pane_id: "%1", pane_pid: 42, exited: false, width: 80, height: 24,
} as const;
const legacyRow: DesktopSessionHistoryRow = {
  session_id: legacyRuntime.session_id, runtime_id: legacyRuntime.runtime_id, origin: "legacy_managed",
  display_name: "Exact restored session", observation: "running", workspace_id: null, workspace_label: null,
  provider: null, operation_id: null, source_id: null, original_owner: null, title_revision: 0,
  can_stop: false, stop_operation: null,
};
const pendingExit: DesktopSessionHistoryRow = {
  ...legacyRow, session_id: testId(3), runtime_id: testId(4), display_name: "Reconciled exact exit",
  observation: "confirmed_exited",
};
const w1Owner = {
  source_id: testId(10), session_id: testId(11), runtime_id: testId(12), operation_id: testId(13), workspace_id: testId(14),
  agent_pid: 62, pane_id: "%2", pane_pid: 43, width: 80, height: 24,
};
const w1Row = {
  ...legacyRow, session_id: w1Owner.session_id, runtime_id: w1Owner.runtime_id,
  operation_id: w1Owner.operation_id, workspace_id: w1Owner.workspace_id, source_id: w1Owner.source_id,
  origin: "enrolled_w1", display_name: "Restored W1 session", original_owner: w1Owner,
} as const;
const w1Tab = { runtimeId: w1Owner.runtime_id, sessionId: w1Owner.session_id };
const w1View = testId(15);
const nextW1View = testId(18);
const w1Size = { cols: w1Owner.width, rows: w1Owner.height };
const w1Status = {
  terminal: { view_id: w1View, agent_epoch: testId(16), target: {
    runtime_id: w1Owner.runtime_id, generation: testId(17), session: "$1", window: "@1",
    pane: w1Owner.pane_id, pid: w1Owner.pane_pid, process_start: 123,
  } },
  epoch: null, committed: { size: w1Size, revision: 0, intent: null }, provider: null, observation: "unavailable" as const,
};
const originalCreate: LocalCreate = {
  reference: testId(5), workspace_id: testId(6), profile: "codex", presented: false,
  disposition: { result: "launched", current: "live", readiness: "unobserved", runtime: {
    ...legacyRuntime, runtime_id: testId(7), session_id: testId(8), workspace_id: testId(6), operation_id: testId(9),
    origin: "managed",
  } },
};

interface FixtureCall {
  command: string;
  runtimeId?: string;
  observerUpgrade?: unknown;
  op?: string;
  reference?: string;
  presented?: boolean;
  viewId?: string;
  incarnation?: string;
  operation?: number;
  receipt?: string;
  data?: number[];
  bytes?: number;
  offset?: number;
  size?: typeof w1Size;
  expected?: { agent_pid: number; session_id: string; operation_id: string; workspace_id: string };
  terminal?: typeof w1Status.terminal;
  request?: { op: string; cursor?: string | null; session_id?: string; expected_runtime_id?: string; mutation_id?: string };
}

type FixtureHistoryRow = DesktopSessionHistoryRow | (Omit<DesktopSessionHistoryRow, "original_owner"> & {
  readonly original_owner: typeof w1Owner | null;
});
interface SavedTerminalFixture {
  readonly tab: SavedTab | null;
  readonly backgroundTab?: SavedTab;
  readonly managed?: { readonly runtime: RuntimeInfo; readonly operation: LocalCreate };
  readonly localRuntime?: RuntimeInfo;
  readonly exposures?: readonly CreateExposure[];
  readonly readiness: LocalServiceStatus;
}

let mountNumber = 0;
async function withProductFixture(
  initialRows: readonly FixtureHistoryRow[],
  historyFault: string | null,
  run: (fixture: ReturnType<typeof productFixture>) => Promise<void>,
  terminalFixture?: SavedTerminalFixture,
) {
  const fixture = productFixture(initialRows, historyFault, terminalFixture);
  try {
    await fixture.mount();
    await run(fixture);
  } finally {
    await fixture.dispose();
  }
}

function productFixture(initialRows: readonly FixtureHistoryRow[], initialFault: string | null, terminalFixture?: SavedTerminalFixture) {
  const directory = mkdtempSync(join(tmpdir(), "local-product-"));
  const path = (record: string) => join(directory, record);
  const storageKey = "remote-sessions.presentation";
  const initialTab = terminalFixture ? terminalFixture.tab : (initialRows.length ? { runtimeId: legacyRuntime.runtime_id, sessionId: null } : null);
  writeFileSync(path(storageKey), JSON.stringify({
    version: 3, open: [initialTab, terminalFixture?.backgroundTab].filter(Boolean), active: initialTab?.sessionId ?? initialTab?.runtimeId ?? null,
    fontSize: 14, expanded: false, exposures: terminalFixture?.exposures ?? [],
  }));
  writeFileSync(path("service"), JSON.stringify(terminalFixture?.readiness ?? service));
  writeFileSync(path("catalog"), JSON.stringify(initialRows));
  const operation = terminalFixture?.managed?.operation ?? originalCreate;
  writeFileSync(path("create"), JSON.stringify(operation));

  const writes: string[] = [];
  const calls: FixtureCall[] = [];
  const localStorage = {
    getItem(key: string) { return key === storageKey ? readFileSync(path(key), "utf8") : null; },
    setItem(key: string, value: string) {
      assert.equal(key, storageKey);
      if (host.writeFault) throw Error("Storage unavailable");
      writes.push(value);
      writeFileSync(path(key), value);
    },
  };
  const localRuntime = terminalFixture?.managed?.runtime ?? terminalFixture?.localRuntime;
  const host = {
    readiness: terminalFixture?.readiness ?? service,
    repairWait: undefined as Promise<LocalServiceStatus> | undefined,
    codex: "missing",
    historyFault: initialFault,
    pendingExit: false,
    recoverCreate: Boolean(terminalFixture?.managed),
    createStatus: (): void | Promise<never> => undefined,
    writeFault: false,
    historyPage: undefined as number | undefined,
    historyWait: undefined as Promise<void> | undefined,
    attachWait: undefined as Promise<void> | undefined,
    confirmWriter: (): void | Promise<void> => undefined,
    pasteCommit: (): unknown => { throw Error("No paste commit fixture"); },
    pasteAck: (): unknown => { throw Error("No paste acknowledgement fixture"); },
    stop: (_operation: StopIdentity): unknown => { throw Error("No Stop fixture"); },
    stopStatus: (_operation: StopIdentity): unknown => { throw Error("No Stop status fixture"); },
    inventory: (): Inventory | Promise<Inventory> => ({
      agent_pid: 41, runtimes: localRuntime ? [localRuntime] : [],
    }),
  };
  const attachWrites: number[] = [];
  let attachCount = 0;
  let w1AttachCount = 0;
  const statuses = new Map<string, typeof w1Status>();
  const initialReads = new Set<string>();
  const pendingReads = new Map<string, (chunk: Chunk) => void>();
  const closedRead = {
    data: [], writable: false, closed: true, status: null, geometry: null, closure: { reason: "detached" },
  } as const;
  function finishRead(view: string, chunk: Chunk) {
    const resolve = pendingReads.get(view);
    pendingReads.delete(view);
    resolve?.(chunk);
  }
  function invoke(command: string, args: Omit<FixtureCall, "command" | "op">) {
    const { reference, presented, request } = args;
    calls.push({ command, ...args, ...(request ? { op: request.op } : {}) });
    if (command === "local_service_status") return host.readiness;
    if (command === "local_repair_agent") return host.repairWait ?? host.readiness;
    if (command === "local_window_fullscreen") return false;
    if (command === "local_inventory") return host.inventory();
    if (terminalFixture) {
      if (command === "terminal_attach") {
        const runtime = localRuntime;
        let terminalStatus = w1Status;
        if (runtime && runtime.runtime_id === args.runtimeId) {
          assert(runtime.pane_id && runtime.pane_pid);
          terminalStatus = { ...w1Status, terminal: { ...w1Status.terminal, view_id: testId(40 + attachCount++),
            target: { ...w1Status.terminal.target, runtime_id: runtime.runtime_id, pane: runtime.pane_id, pid: runtime.pane_pid },
          } };
        } else if (w1AttachCount++ > 0) {
          terminalStatus = { ...w1Status, terminal: { ...w1Status.terminal, view_id: testId(16 + w1AttachCount) } };
        }
        statuses.set(terminalStatus.terminal.view_id, terminalStatus);
        if (!args.observerUpgrade) initialReads.add(terminalStatus.terminal.view_id);
        attachWrites.push(writes.length);
        const reply = { ...w1Size, view_id: terminalStatus.terminal.view_id, status: terminalStatus };
        return host.attachWait?.then(() => reply) ?? reply;
      }
      if (command === "terminal_confirm_writer" && localRuntime) return host.confirmWriter();
      if (command === "terminal_input") return;
      if (command === "terminal_resize") {
        return { result: "busy", terminal: statuses.get(args.viewId!)?.terminal, size: args.size };
      }
      if (command === "terminal_paste_stage") return { result: "staged" };
      if (command === "terminal_paste_commit") return host.pasteCommit();
      if (command === "terminal_paste_ack") return host.pasteAck();
      if (command === "terminal_acknowledge_grid") {
        const status = statuses.get(args.viewId!);
        assert(status);
        const grid = { size: status.committed.size, sampled_at_us: 1 };
        return { status, bridge_pty: grid, client: grid };
      }
      if (command === "terminal_detach") {
        if (args.viewId) finishRead(args.viewId, closedRead);
        return;
      }
      if (command === "terminal_status") return statuses.get(args.viewId!);
      if (command === "terminal_read") {
        const view = args.viewId!;
        if (!initialReads.delete(view)) {
          return new Promise<Chunk>(resolve => { pendingReads.set(view, resolve); });
        }
        return { data: [65], closed: false, writable: false, status: statuses.get(view), geometry: null, observer_ready: true };
      }
    }
    if (command === "local_create_status") {
      const unavailable = host.createStatus();
      if (unavailable) return unavailable;
      if (presented && reference === operation.reference) {
        const acknowledged = { ...operation, presented: true };
        writeFileSync(path("create"), JSON.stringify(acknowledged));
        return { issue: null, operations: [acknowledged] };
      }
      return { issue: null, operations: host.recoverCreate ? [JSON.parse(readFileSync(path("create"), "utf8"))] : [] };
    }
    if (request?.op === "provider_readiness") {
      return { result: "provider_readiness", codex: host.codex, claude_code: "ready" };
    }
    if (request?.op === "stop_status" || request?.op === "stop") {
      const { session_id, expected_runtime_id, mutation_id } = request;
      assert(session_id && expected_runtime_id && mutation_id);
      const operation = { session_id, runtime_id: expected_runtime_id, mutation_id };
      return request.op === "stop" ? host.stop(operation) : host.stopStatus(operation);
    }
    if (request?.op === "history") {
      if (host.historyFault) throw Error(host.historyFault);
      const rows: FixtureHistoryRow[] = JSON.parse(readFileSync(path("catalog"), "utf8"));
      if (host.pendingExit) {
        host.pendingExit = false;
        rows.push(pendingExit);
        writeFileSync(path("catalog"), JSON.stringify(rows));
      }
      const cursor = "0".repeat(32);
      const boundary = host.historyPage;
      const page = boundary === undefined ? { result: "history", rows, next_cursor: null }
        : request.cursor === cursor ? { result: "history", rows: rows.slice(boundary), next_cursor: null }
          : { result: "history", rows: rows.slice(0, boundary), next_cursor: cursor };
      return host.historyWait?.then(() => page) ?? page;
    }
    throw Error(`Unexpected fixture command ${command}`);
  }

  const document = new FixtureDocument();
  const window = Object.assign(new EventTarget(), {
    document, localStorage, HTMLElement: FixtureElement, HTMLIFrameElement: class extends FixtureElement {},
    __TAURI_INTERNALS__: { invoke },
  });
  document.defaultView = window;
  const container = document.createElement("div");
  document.body.appendChild(container);

  const timers = new Map<number, { callback: () => void; delay: number; repeat: boolean; due: number }>();
  let timerTime = 0;
  let nextTimer = 0;
  function schedule(repeat: boolean) {
    return (callback: () => void, delay: number) => {
      timers.set(++nextTimer, { callback, delay, repeat, due: timerTime + delay });
      return nextTimer;
    };
  }
  async function tick(id: number | undefined) {
    assert(id !== undefined);
    const timer = timers.get(id);
    assert(timer, "the selected lifecycle timer is still scheduled");
    if (timer.repeat) timer.due = timerTime + timer.delay;
    else timers.delete(id);
    await act(async () => { timer.callback(); });
  }
  const globals = {
    window, document, HTMLElement: FixtureElement, navigator: { userAgent: "Macintosh" }, isTauri: true, IS_REACT_ACT_ENVIRONMENT: true,
    setTimeout: schedule(false), setInterval: schedule(true),
    clearTimeout: (id: number) => timers.delete(id), clearInterval: (id: number) => timers.delete(id),
    requestAnimationFrame: (callback: () => void) => schedule(false)(callback, 0), cancelAnimationFrame: (id: number) => timers.delete(id),
    ResizeObserver: class { observe() {} disconnect() {} },
  };
  const restore = Object.entries(globals).map(([key, value]) => {
    const previous = Object.getOwnPropertyDescriptor(globalThis, key);
    Object.defineProperty(globalThis, key, { value, writable: true, configurable: true });
    return () => {
      if (previous) Object.defineProperty(globalThis, key, previous);
      else Reflect.deleteProperty(globalThis, key);
    };
  });

  const sourceDir = new URL("./", import.meta.url);
  const entry = new URL(`./App.tsx?fixture=${++mountNumber}`, sourceDir);
  const css = new URL("./App.css", sourceDir).href;
  const terminal = new URL(`./TerminalView.tsx?fixture=${mountNumber}`, sourceDir).href;
  const renderer = `data:text/javascript,${encodeURIComponent(`
    const register = () => ({ dispose() {} });
    export const renderers = [];
    export class Terminal {
      constructor(options) { this.options = options; renderers.push(this); }
      opened = false;
      disposed = false;
      output = [];
      parser = { registerCsiHandler: register, registerDcsHandler: register, registerOscHandler: register };
      _core = { coreService: { triggerDataEvent() {} } };
      onBinary = register;
      input(data) { this._core.coreService.triggerDataEvent(data, true); }
      loadAddon() {}
      open() { this.opened = true; }
      focus() {}
      resize(cols, rows) { Object.assign(this, { cols, rows }); }
      write(data, done) { this.output.push(...data); done(); }
      dispose() { this.disposed = true; }
    }
    export class FitAddon { proposeDimensions() { return { cols: 90, rows: 30 }; } }
  `)}#${mountNumber}`;
  const emptyModule = "data:text/javascript,export {}";
  const hooks = registerHooks({
    resolve(specifier, context, next) {
      if (context.parentURL === entry.href && specifier === "./TerminalView") return next(terminal, context);
      if (context.parentURL === terminal) {
        if (specifier === "@xterm/xterm" || specifier === "@xterm/addon-fit") return next(renderer, context);
        if (specifier === "@xterm/xterm/css/xterm.css") return next(emptyModule, context);
      }
      if (context.parentURL?.startsWith(sourceDir.href) && specifier.startsWith("./") && !/\.[^.\/]+$/.test(specifier)) {
        const js = new URL(`${specifier}.ts`, context.parentURL);
        try {
          return next(js.href, context);
        } catch (error) {
          if ((error as NodeJS.ErrnoException).code !== "ERR_MODULE_NOT_FOUND") throw error;
          return next(new URL(`${specifier}.tsx`, context.parentURL).href, context);
        }
      }
      return next(specifier, context);
    },
    load(url, context, next) {
      if (url === css) return { format: "module", source: "export {};", shortCircuit: true };
      if (url === terminal && !terminalFixture) return { format: "module", source: "export function TerminalView() { return null; }", shortCircuit: true };
      if (url.startsWith(sourceDir.href) && new URL(url).pathname.endsWith(".tsx")) {
        const { outputText } = ts.transpileModule(readFileSync(new URL(url), "utf8"), {
          fileName: new URL(url).pathname,
          compilerOptions: { target: ts.ScriptTarget.ES2022, module: ts.ModuleKind.ESNext, jsx: ts.JsxEmit.ReactJSX },
        });
        return { format: "module", source: outputText, shortCircuit: true };
      }
      return next(url, context);
    },
  });
  const root = createRoot(container as unknown as HTMLElement);
  const renderedTerminals = async (): Promise<readonly {
    opened: boolean; disposed: boolean; output: readonly number[]; input(data: string): void;
  }[]> => (await import(renderer)).renderers;
  return {
    host, calls, writes, attachWrites, container, renderedTerminals,
    terminalStatus(view: string) {
      const status = statuses.get(view);
      assert(status);
      return status;
    },
    async deliver(view: string, chunk: Chunk) {
      assert(pendingReads.has(view), `missing parked read for ${view}`);
      await act(async () => { finishRead(view, chunk); });
    },
    async mount() {
      const { default: App } = await import(entry.href);
      await act(async () => { root.render(createElement(App)); });
    },
    async dispose() {
      try {
        await act(async () => {
          root.unmount();
          for (const view of pendingReads.keys()) finishRead(view, closedRead);
        });
      } finally {
        hooks.deregister();
        restore.reverse().forEach(reset => reset());
        rmSync(directory, { recursive: true, force: true });
      }
    },
    timerIds(minimum: number, repeat: boolean, maximum = minimum) {
      return [...timers].filter(([, timer]) => timer.delay >= minimum && timer.delay <= maximum && timer.repeat === repeat).map(([id]) => id);
    },
    tick,
    async advanceTimers(elapsed: number) {
      const end = timerTime + elapsed;
      for (;;) {
        const [next] = [...timers].filter(([, timer]) => timer.due <= end).sort(([, a], [, b]) => a.due - b.due);
        if (!next) break;
        timerTime = next[1].due;
        await tick(next[0]);
      }
      timerTime = end;
    },
    async click(label: string) {
      const button = container.find(node => node.localName === "button" &&
        (node.textContent === label || node.attributes.get("aria-label") === label));
      assert(button, `missing rendered button ${label}`);
      await act(async () => { button.click(); });
    },
    snapshot() {
      return ["catalog", "create", "service", storageKey].map(record => readFileSync(path(record)));
    },
    catalog: () => JSON.parse(readFileSync(path("catalog"), "utf8")),
    setCatalog: (rows: readonly FixtureHistoryRow[]) => writeFileSync(path("catalog"), JSON.stringify(rows)),
    preferences() {
      const preferences = parsePresentation(JSON.parse(readFileSync(path(storageKey), "utf8")));
      assert(preferences);
      return preferences;
    },
    savedRecord: () => JSON.parse(readFileSync(path(storageKey), "utf8")),
    replaceExposures(exposures: readonly CreateExposure[]) {
      const current = JSON.parse(readFileSync(path(storageKey), "utf8"));
      writeFileSync(path(storageKey), JSON.stringify({ ...current, exposures }));
    },
  };
}

const recheck = "Перевірити знову";
const retryHistory = "Повторити завантаження історії";
const historyCall: FixtureCall = { command: "local_session_product", op: "history" };

function operations(calls: readonly FixtureCall[]) {
  return calls.map(({ command, op, reference, presented }) => ({
    command, ...(op ? { op } : {}), ...(reference ? { reference } : {}), ...(presented ? { presented } : {}),
  }));
}

test("Recheck observes readiness without reconciling History", async () => {
  await withProductFixture([legacyRow], null, async fixture => {
    const { host, calls, writes, container } = fixture;
    const [historyPoll, statusPoll] = fixture.timerIds(5000, true);
    const [startupCreateTick, inventoryPoll] = fixture.timerIds(1000, false);
    assert(historyPoll !== undefined);
    assert(inventoryPoll !== undefined);
    assert.match(container.textContent, /Exact restored session/);
    assert.equal(container.find(node => node.attributes.get("aria-label") === "Відкрити Exact restored session"), undefined);

    host.recoverCreate = true;
    await fixture.tick(startupCreateTick);
    const exposure = fixture.preferences().exposures?.[0];
    assert.equal(exposure?.reference, originalCreate.reference);
    assert.equal(exposure.state, "unresolved");
    assert(container.find(node => node.attributes.get("id") === `tab-${exposure.runtimeId}`));

    host.readiness = { ...service, agent_ready: false, issue: "agent_unavailable" };
    await fixture.tick(statusPoll);
    assert.match(container.textContent, /Агент · Недоступний/);
    assert.match(container.textContent, /Exact restored session/);
    assert.doesNotMatch(container.textContent, /Створити локальну сесію/);
    assert(!fixture.timerIds(1000, false).includes(inventoryPoll), "outage stopped the inventory poll");
    const { views } = fixture.preferences();
    const legacyTab = { runtimeId: legacyRuntime.runtime_id, sessionId: null };
    assert.deepEqual(views, { open: [legacyRuntime.runtime_id, exposure.runtimeId], active: legacyRuntime.runtime_id });
    assert.deepEqual(fixture.savedRecord().open[0], legacyTab);
    assert.equal(fixture.savedRecord().active, legacyRuntime.runtime_id);
    assert.deepEqual(fixture.preferences().exposures, [exposure]);

    host.pendingExit = true;
    host.readiness = service;
    host.codex = "ready";
    let resolveInventory!: (inventory: Inventory) => void;
    const recovered = new Promise<Inventory>(resolve => { resolveInventory = resolve; });
    host.inventory = () => recovered;
    const before = fixture.snapshot();
    const beforeClick = calls.length;
    const beforeWrites = writes.length;
    const [createTick, unexpectedTimer] = fixture.timerIds(1000, false);
    assert(createTick !== undefined && unexpectedTimer === undefined);

    await fixture.click(recheck);
    assert.deepEqual(operations(calls.slice(beforeClick)), [
      { command: "local_service_status" },
      { command: "local_session_product", op: "provider_readiness" },
      { command: "local_inventory" },
    ]);
    await act(async () => { resolveInventory({ agent_pid: 42, runtimes: [legacyRuntime] }); });
    assert.match(container.textContent, /Codex · Готовий/);
    assert.match(container.textContent, /● Підключено/);
    assert(container.find(node => node.textContent === "Створити локальну сесію" && node.localName === "button" &&
      !node.attributes.has("disabled")));
    assert(!container.find(node => node.attributes.get("aria-label") === "Відкрити Exact restored session"),
      "Recheck inventory cannot make the earlier History current");
    assert.equal(calls.length, beforeClick + 3);
    assert.equal(writes.length, beforeWrites);
    assert.deepEqual(fixture.snapshot(), before);
    assert.deepEqual(fixture.preferences().views, views);
    assert.deepEqual(fixture.savedRecord().open[0], legacyTab);
    assert.deepEqual(fixture.preferences().exposures, [exposure]);
    assert(fixture.timerIds(1000, false).includes(createTick));
    assert(fixture.timerIds(5000, true).includes(historyPoll));

    const beforeSteady = calls.length;
    await fixture.click(recheck);
    assert.deepEqual(operations(calls.slice(beforeSteady)), [
      { command: "local_service_status" }, { command: "local_session_product", op: "provider_readiness" },
    ]);
    assert.deepEqual(fixture.snapshot(), before);
    assert.equal(writes.length, beforeWrites);

    const beforePoll = calls.length;
    await fixture.tick(historyPoll);
    assert.deepEqual(operations(calls.slice(beforePoll)), [historyCall]);
    assert(container.find(node => node.attributes.get("aria-label") === "Відкрити Exact restored session"));
    assert.deepEqual(fixture.catalog(), [legacyRow, pendingExit]);
    assert.equal(writes.length, beforeWrites + 1);
    assert.deepEqual(fixture.savedRecord().open, [
      { ...legacyTab, sessionId: legacyRow.session_id },
      { runtimeId: exposure.runtimeId, sessionId: exposure.sessionId, provider: "codex" },
    ]);
    assert.deepEqual(savedTab(fixture.preferences(), legacyRuntime.runtime_id), fixture.savedRecord().open[0]);
    assert.deepEqual(fixture.preferences().views, views);
    assert.deepEqual(fixture.preferences().exposures, [exposure]);

    const beforeCreate = calls.length;
    await fixture.tick(createTick);
    assert.deepEqual(operations(calls.slice(beforeCreate)), [
      { command: "local_create_status" },
      { command: "local_create_status", reference: originalCreate.reference, presented: true },
      historyCall,
    ]);
    assert.deepEqual(fixture.preferences().exposures, [{ ...exposure, state: "presented" }]);
    assert.equal(writes.length, beforeWrites + 2);
    assert(fixture.timerIds(5000, true).includes(historyPoll));
  });
});

const unavailableW1Owner = { ...w1Row, observation: "unavailable", original_owner: null } as const;
const unavailableAgent = { ...service, agent_ready: false, issue: "agent_unavailable" } as const;
const recheckObservations = [
  { command: "local_service_status" },
  { command: "local_session_product", op: "provider_readiness" },
  { command: "local_inventory" },
];
const w1ObserverAttach = {
  command: "terminal_attach", runtimeId: w1Tab.runtimeId, observer: true, historyTarget: { session_id: w1Tab.sessionId },
};

for (const recovery of ["History poll", "History Open"] as const) {
  test(`Recheck fences a saved local legacy tab until ${recovery}`, async () => {
    const tab = { runtimeId: legacyRuntime.runtime_id, sessionId: legacyRuntime.session_id };
    await withProductFixture([legacyRow], null, async fixture => {
      const { host, calls, container } = fixture;
      const [historyPoll] = fixture.timerIds(5000, true);
      const isAttached = () => Boolean(container.find(node => node.attributes.has("data-terminal-attached")));
      const attaches = () => calls.filter(call => call.command === "terminal_attach");
      assert.deepEqual(savedTab(fixture.preferences(), tab.runtimeId), tab);
      assert.match(container.textContent, /Exact restored session/);
      assert(calls.some(call => call.op === "history"));
      assert.deepEqual(attaches(), []);

      let releaseOldHistory!: () => void;
      host.historyWait = new Promise<void>(resolve => { releaseOldHistory = resolve; });
      await fixture.tick(historyPoll);
      const inventory = { agent_pid: 41, runtimes: [legacyRuntime] };
      let releaseInventory!: (inventory: Inventory) => void;
      const diagnosticInventory = new Promise<Inventory>(resolve => { releaseInventory = resolve; });
      host.inventory = () => diagnosticInventory;
      host.readiness = service;
      const before = fixture.snapshot();
      const start = calls.length;
      await fixture.click(recheck);
      assert.deepEqual(operations(calls.slice(start)), recheckObservations);
      if (recovery === "History poll") {
        await act(async () => { releaseInventory(inventory); });
        assert.deepEqual(operations(calls.slice(start)), recheckObservations);
      }
      await act(async () => { releaseOldHistory(); });
      assert.deepEqual(operations(calls.slice(start)), recheckObservations);
      assert.deepEqual(attaches(), []);
      host.historyWait = undefined;
      if (recovery === "History Open") {
        await fixture.tick(historyPoll);
        assert.deepEqual(attaches(), []);
        await act(async () => { releaseInventory(inventory); });
      }
      assert.match(container.textContent, /● Підключено/);
      assert.deepEqual(attaches(), []);
      assert.equal(isAttached(), false);
      assert.deepEqual(fixture.snapshot(), before);
      assert.deepEqual(fixture.writes, []);

      host.inventory = () => inventory;
      if (recovery === "History poll") await fixture.tick(historyPoll);
      else await fixture.click("Відкрити Exact restored session");
      const attach = { command: "terminal_attach", runtimeId: tab.runtimeId, observer: true };
      assert.deepEqual(attaches(), [attach]);
      assert(isAttached());
      const [observer] = await fixture.renderedTerminals();
      assert(observer?.opened);
      assert.deepEqual(observer.output, [65]);

      const beforeBoundRecheck = calls.length;
      await fixture.click(recheck);
      assert.deepEqual(operations(calls.slice(beforeBoundRecheck)), recheckObservations.slice(0, 2));
      await fixture.deliver(testId(40), { data: [66], closed: false, writable: false, status: null, geometry: null });
      assert.deepEqual(observer.output, [65, 66]);
      assert.equal(observer.disposed, false);
      await fixture.tick(historyPoll);
      assert.deepEqual(attaches(), [attach]);
      assert(!calls.some(call => call.command === "terminal_confirm_writer" || call.command === "local_create_session"));
    }, { tab, readiness: unavailableAgent, localRuntime: legacyRuntime });
  });
}

for (const scenario of ["service recovery", "already Ready", "inventory retry"] as const) {
  test(`Independent History after Recheck restores the selected W1 observer (${scenario})`, async () => {
    const recheckFromReady = scenario !== "service recovery";
    await withProductFixture([recheckFromReady ? unavailableW1Owner : w1Row], null, async fixture => {
      const { host, calls, container } = fixture;
      const isAttached = () => Boolean(container.find(node => node.attributes.has("data-terminal-attached")));
      assert.equal(fixture.preferences().views.active, w1Tab.runtimeId);
      assert.match(container.textContent, /Restored W1 session/);
      assert(calls.some(call => call.op === "history"));
      assert(!calls.some(call => call.command === "terminal_attach"));
      assert.equal(isAttached(), false);

      host.readiness = service;
      const [historyPoll] = fixture.timerIds(5000, true);
      let resolveInventory!: (inventory: Inventory) => void;
      let rejectInventory!: (error: Error) => void;
      const recovered = new Promise<Inventory>((resolve, reject) => {
        resolveInventory = resolve;
        rejectInventory = reject;
      });
      let completeHistory!: () => void;
      host.historyWait = new Promise<void>(resolve => { completeHistory = resolve; });
      fixture.setCatalog([w1Row]);
      const before = fixture.snapshot();
      await fixture.tick(historyPoll);
      host.inventory = () => recovered;
      const beforeRecheck = calls.length;
      await fixture.click(recheck);
      assert.deepEqual(operations(calls.slice(beforeRecheck)), recheckObservations);

      const inventory = { agent_pid: 41, runtimes: [] };
      if (scenario === "inventory retry") {
        const beforeFailure = fixture.timerIds(1000, false);
        await act(async () => { rejectInventory(Error("Inventory unavailable")); });
        assert.match(container.textContent, /Inventory unavailable/);
        assert.equal(isAttached(), false);
        await act(async () => { completeHistory(); });
        host.historyWait = undefined;
        await fixture.tick(historyPoll);
        assert.equal(isAttached(), false);
        const [retry] = fixture.timerIds(1000, false).filter(id => !beforeFailure.includes(id));
        host.inventory = () => inventory;
        await fixture.tick(retry);
        assert.deepEqual(operations(calls.slice(beforeRecheck)), [...recheckObservations, historyCall, { command: "local_inventory" }]);
      } else {
        await act(async () => { resolveInventory(inventory); });
        assert.deepEqual(operations(calls.slice(beforeRecheck)), recheckObservations);
        assert.equal(isAttached(), false);
        await act(async () => { completeHistory(); });
      }
      assert.match(container.textContent, /● Підключено/);
      assert.deepEqual(fixture.snapshot(), before);
      assert.equal(isAttached(), false);

      host.historyWait = undefined;
      fixture.setCatalog([unavailableW1Owner]);
      await fixture.tick(historyPoll);
      assert.equal(isAttached(), false);

      fixture.setCatalog([w1Row]);
      await fixture.tick(historyPoll);
      assert.deepEqual(calls.filter(call => call.command === "terminal_attach"), [w1ObserverAttach]);
      assert(isAttached());
      await fixture.tick(historyPoll);
      assert.deepEqual(calls.filter(call => call.command === "terminal_attach"), [w1ObserverAttach]);
      assert(!calls.some(call => call.command === "local_create_session" ||
        /^terminal_(input|resize|confirm_writer|paste)/.test(call.command)));
    }, { tab: w1Tab, readiness: recheckFromReady ? service : unavailableAgent });
  });
}

test("A superseded Recheck inventory cannot release the current W1 restoration", async () => {
  await withProductFixture([unavailableW1Owner], null, async fixture => {
    const { host, calls } = fixture;
    const inventory = { agent_pid: 41, runtimes: [] };
    const [historyPoll] = fixture.timerIds(5000, true);
    let resolveOlder!: (sample: Inventory) => void;
    const older = new Promise<Inventory>(resolve => { resolveOlder = resolve; });
    host.inventory = () => older;
    const beforeOlder = calls.length;
    await fixture.click(recheck);
    assert.deepEqual(operations(calls.slice(beforeOlder)), recheckObservations);

    let resolveCurrent!: (sample: Inventory) => void;
    const current = new Promise<Inventory>(resolve => { resolveCurrent = resolve; });
    host.inventory = () => current;
    const beforeCurrent = calls.length;
    await fixture.click(recheck);
    assert.deepEqual(operations(calls.slice(beforeCurrent)), recheckObservations);

    fixture.setCatalog([w1Row]);
    await act(async () => { resolveOlder(inventory); });
    await fixture.tick(historyPoll);
    assert.deepEqual(calls.filter(call => call.command === "terminal_attach"), []);
    await act(async () => { resolveCurrent(inventory); });
    assert.deepEqual(calls.filter(call => call.command === "terminal_attach"), []);
    await fixture.tick(historyPoll);
    assert.deepEqual(calls.filter(call => call.command === "terminal_attach"), [w1ObserverAttach]);
  }, { tab: w1Tab, readiness: service });
});

test("One History observation after Repair restores a deferred W1 tab while local inventory waits", async () => {
  await withProductFixture([unavailableW1Owner], null, async fixture => {
    const { host, calls } = fixture;
    const [historyPoll] = fixture.timerIds(5000, true);
    const attaches = () => calls.filter(call => call.command === "terminal_attach");
    let repair!: (status: LocalServiceStatus) => void;
    host.repairWait = new Promise(resolve => { repair = resolve; });
    let publish!: (sample: Inventory) => void;
    host.inventory = () => new Promise(resolve => { publish = resolve; });
    await fixture.click("Відновити агент");

    let earlierHistory!: () => void;
    host.historyWait = new Promise<void>(resolve => { earlierHistory = resolve; });
    fixture.setCatalog([w1Row]);
    await fixture.tick(historyPoll);
    assert.deepEqual(attaches(), []);
    await act(async () => { repair(service); });
    await act(async () => { earlierHistory(); });
    assert.deepEqual(attaches(), []);

    host.historyWait = undefined;
    await fixture.tick(historyPoll);
    assert.deepEqual(attaches(), [w1ObserverAttach]);
    assert(fixture.container.find(node => node.attributes.has("data-terminal-attached")));
    await act(async () => { publish({ agent_pid: 45, runtimes: [] }); });
    assert.deepEqual(attaches(), [w1ObserverAttach]);
    assert(!calls.some(call => call.command === "terminal_confirm_writer"));
  }, { tab: w1Tab, readiness: unavailableAgent });
});

test("History started after an older Recheck cannot release a newer W1 restoration", async () => {
  await withProductFixture([unavailableW1Owner], null, async fixture => {
    const { host, calls } = fixture;
    const [historyPoll] = fixture.timerIds(5000, true);
    await fixture.click(recheck);

    let completeHistory!: () => void;
    host.historyWait = new Promise<void>(resolve => { completeHistory = resolve; });
    fixture.setCatalog([w1Row]);
    const beforeHistory = calls.length;
    await fixture.tick(historyPoll);
    assert.deepEqual(operations(calls.slice(beforeHistory)), [historyCall]);

    const beforeRecheck = calls.length;
    await fixture.click(recheck);
    assert.deepEqual(operations(calls.slice(beforeRecheck)), recheckObservations);
    await act(async () => { completeHistory(); });
    assert.deepEqual(calls.filter(call => call.command === "terminal_attach"), []);

    host.historyWait = undefined;
    await fixture.tick(historyPoll);
    assert.deepEqual(calls.filter(call => call.command === "terminal_attach"), [w1ObserverAttach]);
  }, { tab: w1Tab, readiness: service });
});

for (const recheckWithoutSelection of [false, true]) {
  test(`Reselected W1 waits for one fresh History observation (Recheck away: ${recheckWithoutSelection})`, async () => {
    await withProductFixture([unavailableW1Owner], null, async fixture => {
      const { host, calls, container } = fixture;
      const [historyPoll] = fixture.timerIds(5000, true);
      let resolveInventory!: (sample: Inventory) => void;
      const pending = new Promise<Inventory>(resolve => { resolveInventory = resolve; });
      host.inventory = () => pending;
      await fixture.click("Відновити агент");
      let completeEarlierHistory!: () => void;
      host.historyWait = new Promise<void>(resolve => { completeEarlierHistory = resolve; });
      fixture.setCatalog([w1Row]);
      await fixture.tick(historyPoll);

      await fixture.click("← Усі сесії");
      assert.equal(fixture.preferences().views.active, null);
      if (recheckWithoutSelection) await fixture.click(recheck);
      const tab = container.find(node => node.attributes.get("id") === `tab-${w1Tab.runtimeId}`);
      assert(tab);
      await act(async () => { tab.click(); });
      assert.equal(fixture.preferences().views.active, w1Tab.runtimeId);

      await act(async () => { resolveInventory({ agent_pid: 41, runtimes: [] }); });
      await act(async () => { completeEarlierHistory(); });
      assert.deepEqual(calls.filter(call => call.command === "terminal_attach"), []);

      host.historyWait = undefined;
      host.historyPage = 1;
      fixture.setCatalog(recheckWithoutSelection ? [pendingExit, w1Row] : [w1Row, pendingExit]);
      const before = calls.length;
      await fixture.tick(historyPoll);
      assert.deepEqual(calls.slice(before).filter(call => call.op === "history").map(call => call.request?.cursor),
        [null, "0".repeat(32), null, "0".repeat(32)]);
      assert.deepEqual(calls.filter(call => call.command === "terminal_attach"), [w1ObserverAttach]);
      assert(container.find(node => node.attributes.has("data-terminal-attached")));
      assert(!calls.some(call => call.command === "terminal_confirm_writer"));
    }, { tab: w1Tab, readiness: service });
  });
}

test("History publication retires the restored W1 reader on a Runtime-only local claim", async () => {
  await withProductFixture([w1Row], null, async fixture => {
    const { calls, container } = fixture;
    const isAttached = () => Boolean(container.find(node => node.attributes.has("data-terminal-attached")));
    const [historyPoll] = fixture.timerIds(5000, true);
    assert(isAttached());

    fixture.setCatalog([{ ...w1Row, observation: "unavailable", original_owner: null }]);
    await fixture.tick(historyPoll);
    assert(isAttached());
    assert.match(container.textContent, /Перевіряємо стан сесії · режим перегляду/);

    const collision = { ...legacyRow, runtime_id: w1Tab.runtimeId, display_name: "Local Runtime claim" };
    fixture.setCatalog([w1Row, collision]);
    const beforeCollision = calls.length;
    await fixture.tick(historyPoll);
    assert.match(container.textContent, /Local Runtime claim/);
    assert.equal(isAttached(), false);
    assert.deepEqual(operations(calls.slice(beforeCollision)), [historyCall, { command: "terminal_detach" }]);
    assert.deepEqual(calls[beforeCollision + 1], { command: "terminal_detach", viewId: w1View, failure: undefined });
  }, { tab: w1Tab, readiness: service });
});

test("History retry reconciles a History-only fault", async () => {
  await withProductFixture([], "History temporarily unavailable", async fixture => {
    const { host, calls, container } = fixture;
    const historyPanel = container.find(node => node.attributes.get("aria-label") === "Історія сесій");
    assert(historyPanel);
    const fault = historyPanel.find(node => node.attributes.get("role") === "status");
    assert.equal(fault?.textContent, "History temporarily unavailable");
    assert(fault?.parentNode?.find(node => node.localName === "button" && node.textContent === retryHistory));
    assert.doesNotMatch(container.textContent, /Reconciled exact exit/);
    assert.deepEqual(fixture.catalog(), []);
    host.pendingExit = true;

    const beforeRejected = calls.length;
    await fixture.click(retryHistory);
    assert.deepEqual(operations(calls.slice(beforeRejected)), [historyCall]);
    assert.match(container.textContent, /History temporarily unavailable/);
    assert.deepEqual(fixture.catalog(), []);

    host.historyFault = null;
    const beforeRetry = calls.length;
    await fixture.click(retryHistory);
    assert.deepEqual(operations(calls.slice(beforeRetry)), [historyCall]);
    assert.deepEqual(fixture.catalog(), [pendingExit]);
    assert.match(container.textContent, /Reconciled exact exit/);
    assert.doesNotMatch(container.textContent, /History temporarily unavailable|Повторити завантаження історії/);
    assert.deepEqual(fixture.writes, []);
  });
});

for (const localFirst of [true, false]) {
  test(`Paginated same-Session local claim retires the exact W1 View (local first: ${localFirst})`, async () => {
    await withProductFixture([w1Row], null, async fixture => {
      const { calls, container, host } = fixture;
      const [poll] = fixture.timerIds(5000, true);
      const isAttached = () => Boolean(container.find(node => node.attributes.has("data-terminal-attached")));
      assert(isAttached());
      host.historyPage = 1;
      fixture.setCatalog([w1Row, w1Row]);
      await fixture.tick(poll);
      assert(isAttached());
      assert.equal(container.querySelectorAll('[role="tab"]').length, 1);

      const claim = { ...legacyRow, session_id: w1Tab.sessionId, display_name: "Local Session claim" };
      fixture.setCatalog(localFirst ? [claim, w1Row] : [w1Row, claim]);
      const start = calls.length;
      await fixture.tick(poll);
      assert.equal(isAttached(), false);
      assert.deepEqual(operations(calls.slice(start)), [historyCall, historyCall, { command: "terminal_detach" }]);
      assert.deepEqual(calls.slice(start, start + 2).map(call => call.request?.cursor), [null, "0".repeat(32)]);
      assert.deepEqual(calls[start + 2], { command: "terminal_detach", viewId: w1View, failure: undefined });
      assert.equal(container.find(node => node.attributes.get("aria-label") === "Відкрити Restored W1 session"), undefined);
      assert.equal(container.find(node => node.attributes.get("aria-label") === "Відкрити Local Session claim"), undefined);
      await fixture.tick(poll);
      assert.equal(calls.filter(call => call.command === "terminal_attach").length, 1);
      assert.equal(calls.filter(call => call.command === "terminal_detach").length, 1);
    }, { tab: w1Tab, readiness: service });
  });
}

function managedFixture(provider: ProviderProfile) {
  const operation = originalCreate.disposition;
  assert(operation.result === "launched");
  const runtime = { ...operation.runtime, command: provider === "claude_code" ? "claude" : "codex" };
  const managed = { runtime, operation: { ...originalCreate, profile: provider, disposition: { ...operation, runtime } } };
  const tab = { runtimeId: runtime.runtime_id, sessionId: runtime.session_id, provider };
  const exposure: CreateExposure = {
    runtimeId: runtime.runtime_id, sessionId: runtime.session_id, reference: originalCreate.reference,
    operationId: testId(9), state: "presented",
  };
  const other: CreateExposure = {
    reference: testId(30), sessionId: testId(31), runtimeId: testId(32), operationId: testId(33), state: "closed",
  };
  const row: DesktopSessionHistoryRow = {
    ...legacyRow, origin: "managed", provider, display_name: "Exact managed session",
    session_id: runtime.session_id, runtime_id: runtime.runtime_id, operation_id: exposure.operationId, workspace_id: testId(6),
  };
  return { managed, tab, exposure, other, row };
}

test("Recheck inventory cannot adopt a saved managed tab while lifecycle schedulers are parked", async () => {
  const { managed, tab, exposure, row } = managedFixture("codex");
  const { runtimeId, sessionId } = tab;
  await withProductFixture([row], null, async fixture => {
    const { host, calls, writes, container } = fixture;
    const [historyPoll] = fixture.timerIds(5000, true);
    let releaseOldHistory!: () => void;
    host.historyWait = new Promise<void>(resolve => { releaseOldHistory = resolve; });
    await fixture.tick(historyPoll);

    host.readiness = service;
    let releaseInventory!: (inventory: Inventory) => void;
    const inventory = { agent_pid: 41, runtimes: [managed.runtime] };
    host.inventory = () => new Promise<Inventory>(resolve => { releaseInventory = resolve; });
    const start = calls.length;
    const before = fixture.snapshot();
    await fixture.click(recheck);
    assert.deepEqual(operations(calls.slice(start)), recheckObservations);
    await act(async () => { releaseOldHistory(); });
    assert.deepEqual(operations(calls.slice(start)), recheckObservations);
    assert(!container.find(node => node.attributes.get("aria-label") === "Відкрити Exact managed session"));

    host.historyWait = undefined;
    await fixture.tick(historyPoll);
    await act(async () => { releaseInventory(inventory); });
    assert.deepEqual(operations(calls.slice(start)), [...recheckObservations, historyCall]);
    assert.match(container.textContent, /● Підключено/);
    assert(!container.find(node => node.attributes.has("data-terminal-attached")));
    assert.deepEqual(fixture.snapshot(), before);
    assert.deepEqual(writes, []);

    host.inventory = () => inventory;
    const polls = fixture.timerIds(1000, false);
    await fixture.tick(polls[polls.length - 1]);
    assert.deepEqual(operations(calls.slice(start)), [...recheckObservations, historyCall, { command: "local_inventory" }]);
    assert.deepEqual(fixture.snapshot(), before);

    host.createStatus = () => Promise.reject(Error("Create status unavailable"));
    await fixture.click("Відкрити Exact managed session");
    assert.deepEqual(calls.filter(call => call.command === "terminal_attach"),
      [{ command: "terminal_attach", runtimeId, observer: true }]);
    assert(container.find(node => node.attributes.has("data-terminal-attached")));
    assert.deepEqual(savedTab(fixture.preferences(), runtimeId), tab);
    assert(!calls.some(call => call.command === "terminal_confirm_writer" || call.command === "local_create_session"));
  }, { tab: { runtimeId, sessionId }, readiness: unavailableAgent, managed, exposures: [exposure] });
});

for (const stage of ["initial History", "paginated initial History", "deliberate Open History", "deliberate Open inventory"] as const) {
  test(`${stage} crossing service loss and Recheck cannot admit a History writer`, async () => {
    const { managed, tab, exposure, row } = managedFixture("codex");
    const inventoryStage = stage === "deliberate Open inventory";
    const deliberate = inventoryStage || stage === "deliberate Open History";
    const paginated = stage === "paginated initial History";
    const fixture = productFixture(paginated ? [pendingExit, row] : [row], null,
      { tab: null, readiness: service, managed, exposures: [exposure] });
    try {
      const { host, calls, container } = fixture;
      const openLabel = "Відкрити Exact managed session";
      const openButton = () => container.find(node => node.attributes.get("aria-label") === openLabel);
      const actionsMenu = () => container.find(node => node.attributes.get("aria-label") === "Дії сесії «Exact managed session»");
      const attaches = () => calls.filter(call => call.command === "terminal_attach");
      const confirmations = () => calls.filter(call => call.command === "terminal_confirm_writer");
      host.createStatus = () => Promise.reject(Error("Create status unavailable"));
      let releaseStale!: () => void;
      const stale = new Promise<void>(resolve => { releaseStale = resolve; });
      if (paginated) host.historyPage = 1;
      if (!deliberate) host.historyWait = stale;
      await fixture.mount();
      if (deliberate) {
        assert(actionsMenu());
        if (inventoryStage) {
          const inventory = host.inventory;
          host.inventory = () => {
            host.inventory = inventory;
            const sampled = inventory();
            return stale.then(() => sampled);
          };
        } else {
          host.historyWait = stale;
        }
        const beforeOpen = calls.length;
        await fixture.click(openLabel);
        assert.deepEqual(operations(calls.slice(beforeOpen)), inventoryStage
          ? [historyCall, { command: "local_inventory" }] : [historyCall]);
      }
      assert.equal(calls.filter(call => call.op === "history").length, deliberate ? 2 : 1);
      const [historyPoll, statusPoll] = fixture.timerIds(5000, true);
      host.readiness = unavailableAgent;
      await fixture.tick(statusPoll);
      assert.match(container.textContent, /Агент · Недоступний/);
      host.readiness = service;
      const beforeRecheck = calls.length;
      await fixture.click(recheck);
      assert.deepEqual(operations(calls.slice(beforeRecheck).filter(call => call.command !== "local_window_fullscreen")),
        recheckObservations);
      assert.match(container.textContent, /● Підключено/);
      assert.equal(actionsMenu(), undefined);
      const beforeStaleRelease = calls.length;
      host.historyWait = undefined;
      if (!inventoryStage) await act(async () => { releaseStale(); });
      assert.deepEqual(calls.slice(beforeStaleRelease).filter(call => call.op === "history").map(call => call.request?.cursor),
        paginated ? ["0".repeat(32)] : []);
      assert.match(container.textContent, /Exact managed session/);
      assert.equal(openButton(), undefined);
      assert.equal(actionsMenu(), undefined);
      assert.deepEqual(fixture.preferences().views.open, []);
      assert.deepEqual(attaches(), []);
      assert.deepEqual(confirmations(), []);

      let releaseFresh!: () => void;
      const freshTitle = "Renamed managed session";
      const freshOpenLabel = `Відкрити ${freshTitle}`;
      fixture.setCatalog([{ ...row, display_name: freshTitle, title_revision: row.title_revision + 1 }]);
      host.historyPage = undefined;
      host.historyWait = new Promise<void>(resolve => { releaseFresh = resolve; });
      await fixture.tick(historyPoll);
      assert.equal(openButton(), undefined);
      assert.doesNotMatch(container.textContent, /Renamed managed session/);
      assert.deepEqual(attaches(), []);
      assert.deepEqual(confirmations(), []);
      host.historyWait = undefined;
      await act(async () => { releaseFresh(); });
      assert.equal(openButton(), undefined);
      assert(container.find(node => node.attributes.get("aria-label") === freshOpenLabel));
      if (inventoryStage) await act(async () => { releaseStale(); });
      assert.deepEqual(fixture.preferences().views.open, []);
      assert.deepEqual(attaches(), []);
      assert.deepEqual(confirmations(), []);

      let releaseOpen!: () => void;
      host.historyWait = new Promise<void>(resolve => { releaseOpen = resolve; });
      const beforeOpen = calls.length;
      await fixture.click(freshOpenLabel);
      assert.deepEqual(operations(calls.slice(beforeOpen)), [historyCall]);
      assert.deepEqual(attaches(), []);
      assert.deepEqual(confirmations(), []);
      host.historyWait = undefined;
      await act(async () => { releaseOpen(); });
      assert.deepEqual(attaches(), [{ command: "terminal_attach", runtimeId: tab.runtimeId }]);
      assert.equal(confirmations().length, 1);
      assert.equal(confirmations()[0]?.terminal?.view_id, testId(40));
      assert(container.find(node => node.attributes.has("data-terminal-attached")));
    } finally {
      await fixture.dispose();
    }
  });
}

for (const provider of ["claude_code", "codex"] as const) {
  for (const state of ["closed", "presented"] as const) {
    test(`History reopens the exact ${provider} Runtime from a ${state} exposure`, async () => {
      const { managed, tab, exposure, other, row } = managedFixture(provider);
      await withProductFixture([row], null, async fixture => {
        const { host, calls, writes, attachWrites, container } = fixture;
        const isAttached = () => Boolean(container.find(node => node.attributes.has("data-terminal-attached")));
        if (state === "closed") {
          assert(isAttached());
          const close = container.find(node => node.attributes.get("aria-label")?.startsWith("Закрити вкладку ") === true);
          assert(close);
          await act(async () => { close.click(); });
          assert(calls.some(call => call.command === "terminal_detach" && call.viewId === testId(40)));
        }
        assert.equal(isAttached(), false);
        assert.deepEqual(fixture.preferences().views.open, []);
        const [recovery] = fixture.timerIds(1000, false);
        await fixture.tick(recovery);
        assert(calls.some(call => call.command === "local_create_status" && !call.reference));
        assert.deepEqual(fixture.preferences().views.open, []);
        assert.deepEqual(fixture.preferences().exposures, [{ ...exposure, state }, other]);

        host.createStatus = () => Promise.reject(Error("Create status unavailable"));
        const start = calls.length;
        const beforeWrites = writes.length;
        await fixture.click("Відкрити Exact managed session");
        assert.deepEqual(operations(calls.slice(start, start + 4)), [
          historyCall, { command: "local_inventory" }, { command: "local_create_status", reference: exposure.reference },
          { command: "terminal_attach" },
        ]);
        assert(isAttached());
        const attaches = calls.filter(call => call.command === "terminal_attach");
        assert.equal(attaches.length, state === "closed" ? 2 : 1);
        assert.deepEqual(attaches[attaches.length - 1], { command: "terminal_attach", runtimeId: tab.runtimeId });
        const freshView = state === "closed" ? testId(41) : testId(40);
        assert(calls.slice(start).some(call => call.command === "terminal_read" && call.viewId === freshView));
        const confirmation = calls.slice(start).find(call => call.command === "terminal_confirm_writer");
        assert.deepEqual(confirmation?.expected, {
          agent_pid: 41, session_id: tab.sessionId, operation_id: exposure.operationId, workspace_id: row.workspace_id,
        });
        assert.deepEqual(confirmation?.terminal, {
          ...w1Status.terminal, view_id: freshView, target: {
            ...w1Status.terminal.target, runtime_id: tab.runtimeId, pane: managed.runtime.pane_id, pid: managed.runtime.pane_pid,
          },
        });
        assert.equal(writes.length, beforeWrites + 1);
        assert.equal(attachWrites[attachWrites.length - 1], beforeWrites + 1);
        assert.deepEqual(fixture.savedRecord(), {
          version: 3, open: [tab], active: tab.sessionId, fontSize: 14, expanded: false, exposures: [exposure, other],
        });
        assert(!calls.some(call => call.command === "local_create_session" || call.op === "stop"));
      }, { tab: state === "closed" ? tab : null, readiness: service, managed, exposures: [exposure, other] });
    });
  }
}

for (const state of ["presented", "unresolved", "closed"] as const) {
  test(`Healthy History Open restores the acknowledged tab immediately from a ${state} exposure`, async () => {
    const { managed, tab, exposure, other, row } = managedFixture("codex");
    const acknowledged = { ...managed.operation, presented: true };
    await withProductFixture([row], null, async fixture => {
      const { calls, writes } = fixture;
      assert.deepEqual(loadPresentation().views, { open: [], active: null });
      const beforeOpen = calls.length;
      const beforeWrites = writes.length;

      await fixture.click("Відкрити Exact managed session");

      assert.deepEqual(operations(calls.slice(beforeOpen, beforeOpen + 4)), [
        historyCall, { command: "local_inventory" }, { command: "local_create_status", reference: exposure.reference },
        { command: "terminal_attach" },
      ]);
      assert(!calls.some(call => call.command === "local_create_status" && call.presented));
      const reloaded = loadPresentation();
      assert.deepEqual(reloaded.views, { open: [tab.runtimeId], active: tab.runtimeId });
      assert.deepEqual(reloaded.tabs, [tab]);
      assert.deepEqual(reloaded.exposures, [exposure, other]);
      assert.deepEqual(writes.slice(beforeWrites).map(write => JSON.parse(write).exposures), [[exposure, other]]);
    }, { tab: null, readiness: service, managed: { ...managed, operation: acknowledged }, exposures: [{ ...exposure, state }, other] });
  });
}

for (const publication of ["identical claim", "provider", "conflict", "competing Session", "exit", "missing", "unavailable", "service revision"] as const) {
  test(`Managed History Open checks ${publication} while native attach is parked`, async () => {
    const { managed, tab, exposure, row } = managedFixture("codex");
    await withProductFixture([row], null, async fixture => {
      const { calls, container, host } = fixture;
      const isAttached = () => Boolean(container.find(node => node.attributes.has("data-terminal-attached")));
      host.createStatus = () => Promise.reject(Error("Create status unavailable"));
      let release!: () => void;
      host.attachWait = new Promise<void>(resolve => { release = resolve; });
      const start = calls.length;
      await fixture.click("Відкрити Exact managed session");
      assert.deepEqual(calls.slice(start).filter(call => call.command === "terminal_attach"),
        [{ command: "terminal_attach", runtimeId: tab.runtimeId }]);
      assert.equal(isAttached(), false);
      assert.deepEqual(fixture.preferences().views.open, [tab.runtimeId]);
      assert.deepEqual(fixture.preferences().exposures, [exposure]);

      const [poll, statusPoll] = fixture.timerIds(5000, true);
      if (publication === "identical claim") fixture.setCatalog([{ ...row, display_name: "Renamed managed session" }]);
      if (publication === "provider") fixture.setCatalog([{ ...row, provider: "claude_code" }]);
      if (publication === "conflict") fixture.setCatalog([row, { ...row, operation_id: testId(34) }]);
      if (publication === "competing Session") fixture.setCatalog([row, { ...row, session_id: testId(34) }]);
      if (publication === "exit") fixture.setCatalog([{ ...row, observation: "confirmed_exited", can_stop: false }]);
      if (publication === "missing") fixture.setCatalog([]);
      if (publication === "unavailable") host.historyFault = "History temporarily unavailable";
      if (publication === "service revision") {
        host.readiness = unavailableAgent;
        await fixture.tick(statusPoll);
        host.readiness = service;
        await fixture.click(recheck);
      }
      await fixture.tick(poll);
      if (publication === "unavailable") {
        host.historyFault = null;
        await fixture.tick(poll);
        assert.equal(calls.filter(call => call.command === "terminal_attach").length, 1);
      }
      host.attachWait = undefined;
      await act(async () => { release(); });

      const candidate = testId(40);
      const relevant = calls.slice(start);
      const detaches = relevant.filter(call => call.command === "terminal_detach");
      const confirms = relevant.filter(call => call.command === "terminal_confirm_writer");
      if (publication === "identical claim") {
        assert(isAttached());
        assert.equal(confirms.length, 1);
        assert.equal(confirms[0]?.terminal?.view_id, candidate);
        assert.deepEqual(detaches, []);
        return;
      }
      assert.equal(isAttached(), false);
      assert.deepEqual(detaches, [{ command: "terminal_detach", viewId: candidate, failure: undefined }]);
      assert.deepEqual(confirms, []);
      assert.deepEqual(relevant.filter(call => ["terminal_acknowledge_grid", "terminal_input", "terminal_resize", "terminal_read"]
        .includes(call.command)), []);
      assert.deepEqual(fixture.preferences().views.open, [tab.runtimeId]);

      host.historyFault = null;
      fixture.setCatalog([row]);
      await fixture.tick(poll);
      assert.equal(isAttached(), false);
      assert.equal(calls.filter(call => call.command === "terminal_attach").length, 1);
      await fixture.click("Відкрити Exact managed session");
      assert(isAttached());
      assert.equal(calls.filter(call => call.command === "terminal_attach").length, 2);
    }, { tab: null, readiness: service, managed, exposures: [exposure] });
  });
}

for (const publication of ["exact", "conflict first", "conflict last", "unavailable", "reselection"] as const) {
  test(`Legacy History revalidates ${publication} before adopting a parked View`, async () => {
    await withProductFixture([legacyRow], null, async fixture => {
      const { calls, container, host } = fixture;
      let release!: () => void;
      host.attachWait = new Promise<void>(resolve => { release = resolve; });
      await fixture.click("Відкрити Exact restored session");
      assert.deepEqual(calls.filter(call => call.command === "terminal_attach"), [
        { command: "terminal_attach", runtimeId: legacyRuntime.runtime_id },
      ]);
      host.historyPage = 1;
      const conflict = { ...legacyRow, session_id: testId(34) };
      if (publication === "conflict first") fixture.setCatalog([conflict, legacyRow]);
      if (publication === "conflict last") fixture.setCatalog([legacyRow, conflict]);
      if (publication === "unavailable") host.historyFault = "History temporarily unavailable";
      const [poll] = fixture.timerIds(5000, true);
      await fixture.tick(poll);
      if (publication === "reselection") {
        await fixture.click("← Усі сесії");
        const tab = container.find(node => node.attributes.get("id") === `tab-${legacyRuntime.runtime_id}`);
        assert(tab);
        await act(async () => { tab.click(); });
      }
      host.attachWait = undefined;
      await act(async () => { release(); });
      const view = testId(40);
      const confirms = calls.filter(call => call.command === "terminal_confirm_writer");
      const detaches = calls.filter(call => call.command === "terminal_detach");
      if (publication === "exact") {
        assert(container.find(node => node.attributes.has("data-terminal-attached")));
        assert.deepEqual(confirms.map(call => call.terminal?.view_id), [view]);
        assert.deepEqual(detaches, []);
      } else {
        assert.deepEqual(confirms, []);
        assert.deepEqual(detaches.map(call => call.viewId), [view]);
        assert(!calls.some(call => call.command === "terminal_read"));
        host.historyFault = null;
        host.historyPage = undefined;
        fixture.setCatalog([legacyRow]);
        await fixture.tick(poll);
        await fixture.click("← Усі сесії");
        const tab = container.find(node => node.attributes.get("id") === `tab-${legacyRuntime.runtime_id}`);
        assert(tab);
        await act(async () => { tab.click(); });
        assert.equal(calls.filter(call => call.command === "terminal_attach").length, 1);
        assert.equal(container.find(node => node.attributes.has("data-terminal-attached")), undefined);
      }
    }, { tab: null, readiness: service, localRuntime: legacyRuntime });
  });
}

const typedEof: Chunk = {
  data: [], writable: false, closed: true, status: null, geometry: null, closure: { reason: "eof" },
};

test("History Open binds the selected Create writer to its saved provider", async () => {
  const { managed, tab, exposure, row } = managedFixture("codex");
  const replacement = { ...row, provider: "claude_code" } as const;
  await withProductFixture([row], null, async fixture => {
    const { calls, container, host } = fixture;
    const [createTick, inventoryTick] = fixture.timerIds(1000, false);
    const [historyPoll] = fixture.timerIds(5000, true);
    const view = testId(40);
    let confirm!: () => void;
    host.confirmWriter = () => new Promise<void>(resolve => { confirm = resolve; });
    await fixture.tick(createTick);
    assert.deepEqual(fixture.preferences().exposures, [{ ...exposure, state: "unresolved" }]);
    const [acknowledgeTick] = fixture.timerIds(1000, false).filter(id => id !== inventoryTick);
    await fixture.tick(acknowledgeTick);
    assert.deepEqual(fixture.preferences().exposures, [exposure]);
    assert.deepEqual(fixture.preferences().tabs, [tab]);
    assert.equal(fixture.preferences().views.active, tab.runtimeId);
    assert(calls.some(call => call.command === "local_create_status" && call.reference === exposure.reference && call.presented));

    const [renderer] = await fixture.renderedTerminals();
    assert(renderer?.opened);
    const terminal = container.find(node => node.attributes.has("data-terminal-attached"));
    assert(terminal);
    Object.assign(terminal, { clientWidth: 900, clientHeight: 600 });
    await act(async () => { confirm(); });
    await fixture.deliver(view, { data: [66], closed: false, writable: false, status: null, geometry: null });
    await fixture.deliver(view, writerOutput(fixture, [67], view));
    assert.match(container.textContent, /Ви керуєте/);

    fixture.setCatalog([replacement]);
    await fixture.tick(historyPoll);
    const openLabel = "Відкрити Exact managed session";
    const openButton = container.find(node => node.attributes.get("aria-label") === openLabel);
    assert(openButton);
    openButton.focus();
    await fixture.click(openLabel);
    assert.equal(openButton.ownerDocument?.activeElement, openButton);

    fixture.setCatalog([row]);
    await fixture.tick(historyPoll);
    const beforeOpen = calls.length;
    await fixture.click(openLabel);
    assert.deepEqual(operations(calls.slice(beforeOpen)), [historyCall, { command: "local_inventory" }]);
    assert.notEqual(openButton.ownerDocument?.activeElement, openButton);
    assert.deepEqual(await fixture.renderedTerminals(), [renderer]);
    assert.match(container.textContent, /Ви керуєте/);
    await act(async () => { renderer.input("x"); });
    await fixture.click("Збільшити шрифт");
    for (const frame of fixture.timerIds(0, false)) await fixture.tick(frame);
    const mutations = () => calls.filter(call => /^terminal_(input|resize|paste)/.test(call.command));
    const beforeConflict = mutations();
    assert.deepEqual(beforeConflict.map(call => [call.command, call.viewId]), [["terminal_input", view], ["terminal_resize", view]]);

    fixture.setCatalog([replacement]);
    await fixture.tick(historyPoll);
    await fixture.deliver(view, writerOutput(fixture, [68], view));
    await act(async () => { renderer.input("y"); });
    await fixture.click("Збільшити шрифт");
    for (const frame of fixture.timerIds(0, false)) await fixture.tick(frame);
    assert.deepEqual(mutations(), beforeConflict);
    assert.match(container.textContent, /режим перегляду/i);
    assert.doesNotMatch(container.textContent, /Ви керуєте/);
    assert.equal(renderer.disposed, false);
    assert(!calls.some(call => call.command === "terminal_detach"));

    await fixture.deliver(view, typedEof);
    assert.deepEqual(renderer.output, [65, 66, 67, 68]);
    assert.equal(renderer.disposed, false);
    assert.deepEqual(calls.filter(call => call.command === "terminal_detach").map(call => call.viewId), [view]);
    assert.equal(calls.filter(call => call.command === "terminal_attach").length, 1);
    assert.deepEqual(calls.filter(call => call.command === "terminal_confirm_writer").map(call => call.terminal?.view_id), [view]);
  }, { tab: null, readiness: service, managed });
});

test("An admitted managed History View stays read-only after a provider contradiction", async () => {
  const { managed, exposure, row } = managedFixture("codex");
  await withProductFixture([row], null, async fixture => {
    const { calls, container, host } = fixture;
    const view = testId(40);
    host.createStatus = () => Promise.reject(Error("Create status unavailable"));
    let confirm!: () => void;
    host.confirmWriter = () => new Promise<void>(resolve => { confirm = resolve; });
    await fixture.click("Відкрити Exact managed session");
    const [renderer] = await fixture.renderedTerminals();
    assert(renderer?.opened);
    const terminal = container.find(node => node.attributes.has("data-terminal-attached"));
    assert(terminal);
    Object.assign(terminal, { clientWidth: 900, clientHeight: 600 });
    assert.deepEqual(calls.filter(call => call.command === "terminal_confirm_writer").map(call => call.terminal?.view_id), [view]);
    await act(async () => { confirm(); });
    await fixture.deliver(view, { data: [66], closed: false, writable: false, status: null, geometry: null });
    await fixture.deliver(view, writerOutput(fixture, [67], view));
    assert.match(container.textContent, /Ви керуєте/);
    await act(async () => { renderer.input("x"); });
    for (const frame of fixture.timerIds(0, false)) await fixture.tick(frame);
    const mutations = () => calls.filter(call => /^terminal_(input|resize|paste)/.test(call.command));
    assert.deepEqual(mutations().map(call => [call.command, call.viewId]), [
      ["terminal_input", view], ["terminal_resize", view],
    ]);

    const before = mutations();
    const [historyPoll] = fixture.timerIds(5000, true);
    fixture.setCatalog([{ ...row, provider: "claude_code" }]);
    await fixture.tick(historyPoll);
    await fixture.deliver(view, writerOutput(fixture, [68], view));
    await act(async () => { renderer.input("y"); });
    await fixture.click("Збільшити шрифт");
    for (const frame of fixture.timerIds(0, false)) await fixture.tick(frame);
    assert.deepEqual(mutations(), before);
    assert.match(container.textContent, /режим перегляду/i);
    assert.equal(renderer.disposed, false);
    assert.deepEqual(renderer.output, [65, 66, 67, 68]);

    fixture.setCatalog([row]);
    await fixture.tick(historyPoll);
    await fixture.deliver(view, writerOutput(fixture, [69], view));
    await act(async () => { renderer.input("z"); });
    await fixture.click("Збільшити шрифт");
    for (const frame of fixture.timerIds(0, false)) await fixture.tick(frame);
    assert.deepEqual(mutations(), before);
    assert.match(container.textContent, /режим перегляду/i);
    assert.doesNotMatch(container.textContent, /Ви керуєте/);
    assert.deepEqual(renderer.output, [65, 66, 67, 68, 69]);
    assert(!calls.some(call => call.command === "terminal_detach"));
    const close = container.find(node => node.attributes.get("aria-label")?.startsWith("Закрити вкладку ") === true);
    assert(close);
    await act(async () => { close.click(); });
    assert.deepEqual(calls.filter(call => call.command === "terminal_detach").map(call => call.viewId), [view]);
  }, { tab: null, readiness: service, managed, exposures: [exposure] });
});

test("A provider contradiction during writer confirmation preserves the exact History reader", async () => {
  const { managed, exposure, row } = managedFixture("codex");
  await withProductFixture([row], null, async fixture => {
    const { calls, container, host } = fixture;
    const view = testId(40);
    host.createStatus = () => Promise.reject(Error("Create status unavailable"));
    let confirm!: () => void;
    host.confirmWriter = () => new Promise<void>(resolve => { confirm = resolve; });
    await fixture.click("Відкрити Exact managed session");
    const [renderer] = await fixture.renderedTerminals();
    assert(renderer?.opened);
    assert.deepEqual(calls.filter(call => call.command === "terminal_confirm_writer").map(call => call.terminal?.view_id), [view]);

    fixture.setCatalog([{ ...row, provider: "claude_code" }]);
    await fixture.tick(fixture.timerIds(5000, true)[0]);
    await act(async () => { confirm(); });
    await fixture.deliver(view, writerOutput(fixture, [66], view));
    await act(async () => { renderer.input("x"); });
    assert.deepEqual(renderer.output, [65, 66]);
    assert.match(container.textContent, /режим перегляду/i);
    assert.doesNotMatch(container.textContent, /Ви керуєте/);
    assert.deepEqual(fixture.timerIds(9_000, false, 10_000), []);
    assert(!calls.some(call => /^terminal_(input|resize|paste|detach)/.test(call.command)));

    const close = container.find(node => node.attributes.get("aria-label")?.startsWith("Закрити вкладку ") === true);
    assert(close);
    await act(async () => { close.click(); });
    assert.deepEqual(calls.filter(call => call.command === "terminal_detach").map(call => call.viewId), [view]);
  }, { tab: null, readiness: service, managed, exposures: [exposure] });
});

test("A relaunched managed tab keeps its provider when conflicting History arrives first", async () => {
  const { managed, tab, exposure, row } = managedFixture("codex");
  let saved: SavedTab | undefined;
  await withProductFixture([row], null, async fixture => {
    saved = savedTab(fixture.preferences(), tab.runtimeId);
    assert.deepEqual(saved, tab);
    assert.deepEqual(fixture.calls.filter(call => call.command === "terminal_attach"),
      [{ command: "terminal_attach", runtimeId: tab.runtimeId, observer: true }]);
  }, { tab: { runtimeId: tab.runtimeId, sessionId: tab.sessionId }, readiness: service, managed, exposures: [exposure] });
  assert(saved);

  const conflict = { ...row, provider: "claude_code" as const };
  await withProductFixture([conflict], null, async fixture => {
    const { calls, container } = fixture;
    await fixture.click("Відкрити Exact managed session");
    assert(!calls.some(call => call.command === "terminal_attach"));
    assert.deepEqual(savedTab(fixture.preferences(), tab.runtimeId), tab);
    const [poll] = fixture.timerIds(5000, true);
    fixture.setCatalog([row]);
    await fixture.tick(poll);
    const [observer] = await fixture.renderedTerminals();
    assert(observer?.opened);

    fixture.setCatalog([conflict]);
    await fixture.tick(poll);
    await fixture.deliver(observerView, { data: [66], closed: false, writable: false, status: null, geometry: null });
    assert.deepEqual(observer.output, [65, 66]);
    assert.doesNotMatch(container.textContent, /Запросити керування|Ви керуєте/);
    assert.equal(calls.filter(call => call.command === "terminal_attach").length, 1);
    assert(!calls.some(call => /^terminal_(confirm_writer|input|resize|paste)/.test(call.command)));
  }, { tab: saved, readiness: service, managed, exposures: [exposure] });
});

test("A relaunched provider-bearing lab tab restores one readable observer", async () => {
  const { managed, tab, exposure } = managedFixture("codex");
  const acknowledged = { ...managed.operation, presented: true };
  await withProductFixture([], "Installed History is unavailable in the lab", async fixture => {
    const { calls, container } = fixture;
    // Keep the fixture's lifecycle timers parked throughout the restored read.
    const reloaded = loadPresentation();
    assert.deepEqual(reloaded.views, { open: [tab.runtimeId], active: tab.runtimeId });
    assert.deepEqual(reloaded.tabs, [tab]);
    assert.deepEqual(reloaded.exposures, [exposure]);

    const [observer] = await fixture.renderedTerminals();
    assert(observer?.opened && !observer.disposed);
    assert(container.find(node => node.attributes.has("data-terminal-attached")));
    assert.deepEqual(observer.output, [65]);
    await fixture.deliver(observerView, { data: [66], closed: false, writable: false, status: null, geometry: null });
    await act(async () => { observer.input("x"); });
    assert.deepEqual(observer.output, [65, 66]);
    assert.equal(observer.disposed, false);

    const attaches = calls.filter(call => call.command === "terminal_attach");
    assert.deepEqual(attaches, [{ command: "terminal_attach", runtimeId: tab.runtimeId, observer: true }]);
    const adopted = calls.slice(calls.indexOf(attaches[0]!));
    assert(adopted.some(call => call.command === "terminal_status" && call.viewId === observerView));
    assert(!adopted.some(call => call.op === "history"));
    assert(!calls.some(call => /^terminal_(confirm_writer|input|resize|paste|detach)/.test(call.command)));
    assert(!calls.some(call => call.command === "local_create_status" && call.presented));
  }, { tab, readiness: { ...service, setup: "lab" }, managed: { ...managed, operation: acknowledged }, exposures: [exposure] });
});

test("Exact retired managed History reopens the observer when Create status is unavailable", async () => {
  const { managed, tab, exposure, row } = managedFixture("codex");
  await withProductFixture([row], null, async fixture => {
    const { host, calls, container } = fixture;
    const [historyPoll, statusPoll] = fixture.timerIds(5000, true);
    const [original] = await fixture.renderedTerminals();
    assert(original?.opened);
    host.readiness = unavailableAgent;
    await fixture.tick(statusPoll);
    await fixture.deliver(observerView, { ...typedEof, closure: { reason: "detached" } });
    assert(original.disposed);
    host.readiness = service;
    const before = calls.length;
    await fixture.click(recheck);
    assert.deepEqual(operations(calls.slice(before)), recheckObservations);
    assert(!container.find(node => node.attributes.has("data-terminal-attached")));

    host.createStatus = () => Promise.reject(Error("Create status unavailable"));
    await fixture.tick(historyPoll);
    await fixture.click("Відкрити Exact managed session");
    assert(calls.some(call => call.command === "local_create_status" && call.reference === exposure.reference));
    const attach = { command: "terminal_attach", runtimeId: tab.runtimeId, observer: true };
    assert.deepEqual(calls.filter(call => call.command === "terminal_attach"), [attach, attach]);
    const [, restored] = await fixture.renderedTerminals();
    assert(restored?.opened);
    assert.deepEqual(restored.output, [65]);
    assert.deepEqual(savedTab(fixture.preferences(), tab.runtimeId), tab);
    assert(!calls.some(call => /^terminal_(confirm_writer|input|resize|paste)/.test(call.command)));

    await fixture.click(requestControl);
    assert.equal(calls.filter(call => call.command === "terminal_confirm_writer").length, 1);
    assert(calls.some(call => call.command === "terminal_attach" && call.observerUpgrade));
    assert(!calls.some(call => call.command === "local_create_session"));
  }, { tab, readiness: service, managed, exposures: [exposure] });
});

for (const degraded of [unavailableAgent, { ...service, catalog_ready: false, issue: "catalog_blocked" }] as const) {
  test(`Recheck of ${degraded.issue} leaves a retired restored W1 View waiting for History`, async () => {
    await withProductFixture([w1Row], null, async fixture => {
      const { calls, container, host, writes } = fixture;
      const [historyPoll, statusPoll] = fixture.timerIds(5000, true);
      const [original] = await fixture.renderedTerminals();
      assert(original?.opened);
      host.readiness = degraded;
      await fixture.tick(statusPoll);
      await fixture.deliver(w1View, { ...typedEof, closure: { reason: "detached" } });
      assert(original.disposed);
      assert.deepEqual(calls.filter(call => call.command === "terminal_detach").map(call => call.viewId), [w1View]);

      host.readiness = service;
      const before = calls.length;
      const beforeWrites = writes.length;
      await fixture.click(recheck);
      const observed = operations(calls.slice(before));
      assert(observed.some(call => call.command === "local_service_status"));
      assert(observed.every(call => call.command === "local_service_status" || call.command === "local_inventory" ||
        (call.command === "local_session_product" && call.op === "provider_readiness")));
      assert.equal(writes.length, beforeWrites);
      assert(!container.find(node => node.attributes.has("data-terminal-attached")));
      assert(!container.find(node => node.attributes.get("aria-label") === "Відкрити Restored W1 session"));
      assert.doesNotMatch(container.textContent, /Запросити керування|Перепідключити/);

      let releaseHistory!: () => void;
      host.historyWait = new Promise<void>(resolve => { releaseHistory = resolve; });
      await fixture.tick(historyPoll);
      const duringHistory = calls.length;
      await fixture.click(recheck);
      assert(!calls.slice(duringHistory).some(call => call.op === "history" || call.command === "terminal_attach"));
      host.historyWait = undefined;
      await act(async () => { releaseHistory(); });
      assert.deepEqual(calls.filter(call => call.command === "terminal_attach"), [w1ObserverAttach, w1ObserverAttach]);
      assert(container.find(node => node.attributes.has("data-terminal-attached")));
      assert(calls.some(call => call.command === "terminal_read" && call.viewId === nextW1View));
      assert.deepEqual(calls.filter(call => call.command === "terminal_detach").map(call => call.viewId), [w1View]);
      assert(!calls.some(call => call.command === "terminal_confirm_writer"));
    }, { tab: w1Tab, readiness: service });
  });
}

for (const outcome of ["confirmed", "refused", "refused before exit", "after EOF", "after deadline"] as const) {
  test(`Managed History drains its bound View with writer confirmation ${outcome}`, async () => {
    const { managed, exposure, row } = managedFixture("codex");
    await withProductFixture([row], null, async fixture => {
      const { calls, container, host } = fixture;
      const view = testId(40);
      let confirm!: () => void;
      let refuse!: (error: Error) => void;
      host.confirmWriter = () => new Promise<void>((resolve, reject) => {
        confirm = resolve;
        refuse = reject;
      });
      host.createStatus = () => Promise.reject(Error("Create status unavailable"));
      await fixture.click("Відкрити Exact managed session");
      const [renderer] = await fixture.renderedTerminals();
      assert(renderer?.opened);
      assert.deepEqual(renderer.output, [65]);

      host.inventory = () => ({ agent_pid: 41, runtimes: [] });
      const polls = fixture.timerIds(1000, false);
      await fixture.tick(polls[polls.length - 1]);
      const beforeRefusal = calls.length;
      if (outcome === "refused before exit") await act(async () => { refuse(Error("Writer refused before exit was observed")); });
      const [originalDeadline] = fixture.timerIds(9_000, false, 10_000);
      assert(originalDeadline !== undefined);
      assert.deepEqual(operations(calls.slice(beforeRefusal)), []);

      fixture.setCatalog([{ ...row, observation: "confirmed_exited", can_stop: false }]);
      await fixture.tick(fixture.timerIds(5000, true)[0]);
      const [deadline] = fixture.timerIds(9_000, false, 10_000);
      assert.equal(deadline, originalDeadline);
      assert.match(container.textContent, /читаємо останній вивід/);
      if (outcome === "confirmed") await act(async () => { confirm(); });
      if (outcome === "refused") await act(async () => { refuse(Error("Runtime exited")); });
      assert.equal(renderer.disposed, false);
      assert.deepEqual(fixture.timerIds(9_000, false, 10_000), [deadline]);

      await fixture.click("← Усі сесії");
      const tab = container.find(node => node.attributes.get("id") === `tab-${managed.runtime.runtime_id}`);
      assert(tab);
      await act(async () => { tab.click(); });
      assert.deepEqual(fixture.timerIds(9_000, false, 10_000), [deadline]);
      for (const byte of [66, 67]) {
        await fixture.deliver(view, {
          data: [byte], writable: false, closed: false, status: null, geometry: null,
        });
      }
      if (outcome === "after deadline") {
        await fixture.tick(deadline);
        await act(async () => { refuse(Error("Writer refused after the original deadline")); });
        assert.deepEqual(renderer.output, [65, 66, 67]);
        assert.equal(renderer.disposed, true);
        assert.deepEqual(calls.filter(call => call.command === "terminal_detach").map(call => call.viewId), [view]);
        assert.equal(calls.filter(call => call.command === "terminal_attach").length, 1);
        return;
      }
      await fixture.deliver(view, typedEof);
      assert.deepEqual(calls.filter(call => call.command === "terminal_detach").map(call => call.viewId), [view]);
      assert.match(container.textContent, /Процес завершився · режим перегляду/);
      assert.deepEqual(fixture.timerIds(9_000, false, 10_000), []);
      if (outcome === "after EOF") await act(async () => { confirm(); });
      assert.deepEqual(renderer.output, [65, 66, 67]);
      assert.equal(renderer.disposed, false);
      assert.equal(calls.filter(call => call.command === "terminal_attach").length, 1);
      assert(!calls.some(call => /^terminal_(input|resize|paste)/.test(call.command)));
    }, { tab: null, readiness: service, managed, exposures: [exposure] });
  });
}

for (const outcome of ["prior grant", "late grant", "late refusal", "EOF before confirmation", "replacement pane"] as const) {
  test(`Catalog-only loss keeps the bound History renderer read-only until ${outcome === "replacement pane" ? "pane replacement" : "EOF"} (${outcome})`, async () => {
    const { managed, exposure, row } = managedFixture("codex");
    await withProductFixture([row], null, async fixture => {
      const { calls, container, host } = fixture;
      const view = testId(40);
      let settle!: () => void;
      host.confirmWriter = () => new Promise<void>((resolve, reject) => {
        settle = outcome === "prior grant" || outcome === "late grant" ? resolve
          : () => reject(Error("Candidate lost its catalog proof"));
      });
      host.createStatus = () => Promise.reject(Error("Create status unavailable"));
      await fixture.click("Відкрити Exact managed session");
      const [renderer] = await fixture.renderedTerminals();
      assert(renderer?.opened);
      if (outcome === "prior grant") await act(async () => { settle(); });
      // The native wire shape encodes an unverified managed runtime as
      // managed with both operation and workspace omitted; parseInventory
      // normalizes that to origin="unverified".
      const degraded = { ...managed.runtime, origin: "managed", operation_id: null, workspace_id: null } as const;
      host.readiness = { ...service, catalog_ready: false, issue: "catalog_blocked" };
      host.inventory = () => ({ agent_pid: 41, runtimes: [degraded] });
      const [historyPoll, statusPoll] = fixture.timerIds(5000, true);
      await fixture.tick(statusPoll);
      const polls = fixture.timerIds(1000, false);
      await fixture.tick(polls[polls.length - 1]);
      assert.equal(renderer.disposed, false);
      assert.match(container.textContent, /Режим перегляду/);
      assert(!calls.some(call => call.command === "terminal_detach"));
      if (outcome === "prior grant" || outcome === "late refusal" || outcome === "EOF before confirmation") {
        host.historyFault = "History temporarily unavailable";
        await fixture.tick(historyPoll);
        host.inventory = () => ({ agent_pid: 41, runtimes: [{ ...degraded, pane_pid: null }] });
        const timers = fixture.timerIds(1000, false);
        await fixture.tick(timers[timers.length - 1]);
        const [deadline] = fixture.timerIds(9_000, false, 10_000);
        assert(deadline !== undefined);
        await fixture.click("← Усі сесії");
        const tab = container.find(node => node.attributes.get("id") === `tab-${managed.runtime.runtime_id}`);
        assert(tab);
        await act(async () => { tab.click(); });
        assert.deepEqual(fixture.timerIds(9_000, false, 10_000), [deadline]);
      }
      if (outcome === "late grant") {
        host.readiness = service;
        host.inventory = () => ({ agent_pid: 41, runtimes: [managed.runtime] });
        await fixture.click(recheck);
        const timers = fixture.timerIds(1000, false);
        await fixture.tick(timers[timers.length - 1]);
        const openLabel = "Відкрити Exact managed session";
        assert(!container.find(node => node.attributes.get("aria-label") === openLabel));
        await fixture.tick(historyPoll);
        assert(container.find(node => node.attributes.get("aria-label") === openLabel));
      }
      assert.equal(renderer.disposed, false);
      if (outcome !== "prior grant" && outcome !== "EOF before confirmation") await act(async () => { settle(); });
      await fixture.deliver(view, {
        data: [66], closed: false, writable: true, geometry: null, paste_incarnation: testId(44),
        status: { ...fixture.terminalStatus(view), epoch: { agent: w1Status.terminal.agent_epoch, owner: testId(45) } },
      });
      assert.deepEqual(renderer.output, [65, 66]);
      assert.doesNotMatch(container.textContent, /Ви керуєте/);
      assert.deepEqual(calls.filter(call => call.command === "terminal_confirm_writer").map(call => call.terminal?.view_id), [view]);

      if (outcome === "replacement pane") {
        host.inventory = () => ({ agent_pid: 41, runtimes: [{ ...degraded, pane_pid: 64 }] });
        const timers = fixture.timerIds(1000, false);
        await fixture.tick(timers[timers.length - 1]);
        await act(async () => { await Promise.resolve(); await Promise.resolve(); });
        assert.equal(renderer.disposed, true);
      } else if (outcome === "EOF before confirmation") {
        await fixture.deliver(view, typedEof);
        await act(async () => { settle(); });
        assert.match(container.textContent, /Потік термінала закрито · режим перегляду/);
        assert.equal(renderer.disposed, false);
      } else {
        host.historyFault = null;
        fixture.setCatalog([{ ...row, observation: "confirmed_exited" }]);
        await fixture.tick(historyPoll);
        await fixture.deliver(view, { data: [67], closed: false, writable: false, status: null, geometry: null });
        await fixture.deliver(view, typedEof);
        assert.deepEqual(renderer.output, [65, 66, 67]);
        assert.match(container.textContent, /Процес завершився · режим перегляду/);
        assert.equal(renderer.disposed, false);
      }
      assert.deepEqual(calls.filter(call => call.command === "terminal_detach").map(call => call.viewId), [view]);
      assert.equal(calls.filter(call => call.command === "terminal_attach").length, 1);
      assert(!calls.some(call => /^terminal_(input|resize|paste)/.test(call.command)));
    }, { tab: null, readiness: service, managed, exposures: [exposure] });
  });
}

test("Exact local pane proof keeps the bound History View readable past the evidence deadline", async () => {
  const { managed, exposure, row } = managedFixture("codex");
  await withProductFixture([row], null, async fixture => {
    const { calls, container, host } = fixture;
    const view = testId(40);
    let refuse!: () => void;
    host.confirmWriter = () => new Promise<void>((_resolve, reject) => {
      refuse = () => reject(Error("Writer confirmation lost its catalog proof"));
    });
    host.createStatus = () => Promise.reject(Error("Create status unavailable"));
    await fixture.click("Відкрити Exact managed session");
    const [renderer] = await fixture.renderedTerminals();
    assert(renderer?.opened);
    assert.deepEqual(renderer.output, [65]);
    assert.equal(calls.filter(call => call.command === "terminal_confirm_writer").length, 1);

    const degraded = { ...managed.runtime, operation_id: null, workspace_id: null };
    host.readiness = { ...service, catalog_ready: false, issue: "catalog_blocked" };
    host.historyFault = "History temporarily unavailable";
    host.inventory = () => ({ agent_pid: 41, runtimes: [{ ...degraded, pane_pid: null }] });
    const [, statusPoll] = fixture.timerIds(5000, true);
    await fixture.tick(statusPoll);
    await fixture.advanceTimers(1000);
    const [deadline] = fixture.timerIds(10_000, false);
    assert(deadline !== undefined);
    const tab = container.find(node => node.attributes.get("id") === `tab-${managed.runtime.runtime_id}`);
    assert(tab);
    assert.match(tab.textContent, /Недоступна/);
    await act(async () => { refuse(); });

    const exactPane = { agent_pid: 41, runtimes: [degraded] };
    let publishPane!: (inventory: Inventory) => void;
    const parkedInventory = new Promise<Inventory>(resolve => { publishPane = resolve; });
    host.inventory = () => parkedInventory;
    await fixture.advanceTimers(1000);
    host.inventory = () => exactPane;
    await act(async () => {
      publishPane(exactPane);
      await new Promise<void>(resolve => setImmediate(resolve));
      assert.deepEqual(fixture.timerIds(10_000, false), [deadline]);
      await fixture.advanceTimers(9_001);
    });
    assert.equal(renderer.disposed, false);
    assert.doesNotMatch(tab.textContent, /Недоступна/);
    assert.deepEqual(fixture.timerIds(10_000, false), []);
    const terminal = container.find(node => node.attributes.has("data-terminal-attached"));
    assert(terminal);
    Object.assign(terminal, { clientWidth: 900, clientHeight: 600 });

    await fixture.deliver(view, writerOutput(fixture, [66], view));
    const before = calls.length;
    await fixture.advanceTimers(5000);
    assert(calls.slice(before).some(call => call.command === "local_service_status"));
    assert(calls.slice(before).some(call => call.command === "local_inventory"));
    await fixture.deliver(view, writerOutput(fixture, [67], view));
    await act(async () => { renderer.input("x"); });
    await fixture.click("Збільшити шрифт");
    await fixture.advanceTimers(0);
    assert.deepEqual(renderer.output, [65, 66, 67]);
    assert.doesNotMatch(container.textContent, /Запросити керування|Ви керуєте|Перевіряємо стан сесії/);
    assert(container.find(node => node.textContent === "Перепідключити" && node.attributes.has("disabled")));
    assert.equal(calls.filter(call => call.command === "terminal_attach").length, 1);
    assert.equal(calls.filter(call => call.command === "terminal_confirm_writer").length, 1);
    assert(!calls.some(call => /^terminal_(input|resize|paste|detach)/.test(call.command)));

    host.inventory = () => ({ agent_pid: 41, runtimes: [] });
    await fixture.advanceTimers(1000);
    assert.equal(renderer.disposed, false);
    await fixture.advanceTimers(10_001);
    assert.equal(renderer.disposed, true);
    assert.deepEqual(calls.filter(call => call.command === "terminal_detach").map(call => call.viewId), [view]);
  }, { tab: null, readiness: service, managed, exposures: [exposure] });
});

for (const claim of ["competing Runtime", "competing Session", "competing provider"] as const) {
  for (const conflictFirst of [true, false]) {
    test(`Stop remains unverified during a ${claim} claim (conflict first: ${conflictFirst})`, async () => {
      const { managed, exposure, row } = managedFixture("codex");
      const operation = { session_id: row.session_id, runtime_id: managed.runtime.runtime_id, mutation_id: testId(34) };
      const running = { ...row, stop_operation: { operation, status: "unconfirmed" as const } };
      const stopped = { ...row, observation: "confirmed_exited" as const, stop_operation: { operation, status: "stopped" as const } };
      const conflict = claim === "competing Runtime" ? { ...row, runtime_id: testId(35) }
        : claim === "competing Session" ? { ...row, session_id: testId(35) }
          : { ...row, provider: "claude_code" as const };
      const refreshStop = "Оновити стан зупинки";
      await withProductFixture([running], null, async fixture => {
        const { calls, container, host } = fixture;
        const view = testId(40);
        host.createStatus = () => Promise.reject(Error("Create status unavailable"));
        await fixture.click("Відкрити Exact managed session");
        const [renderer] = await fixture.renderedTerminals();
        assert(renderer?.opened);

        let settle!: () => void;
        host.stopStatus = candidate => {
          assert.deepEqual(candidate, operation);
          return new Promise(resolve => { settle = () => resolve({ result: "stop", operation, status: "stopped" }); });
        };
        await fixture.click(refreshStop);
        host.historyPage = 1;
        const [poll] = fixture.timerIds(5000, true);
        fixture.setCatalog(conflictFirst ? [conflict, stopped] : [stopped, conflict]);
        await fixture.tick(poll);
        await act(async () => { settle(); });
        assert.match(container.textContent, /Зупинку процесу не підтверджено/);
        assert.match(container.textContent, /Тимчасово недоступна/);
        assert.doesNotMatch(container.textContent, /Процес зупинено|читаємо останній вивід/);
        assert.equal(renderer.disposed, false);
        assert(!calls.some(call => call.command === "terminal_detach"));
        await fixture.deliver(view, { data: [66], closed: false, writable: false, status: null, geometry: null });
        assert.deepEqual(renderer.output, [65, 66]);

        host.stopStatus = candidate => {
          assert.deepEqual(candidate, operation);
          return { result: "stop", operation, status: "unconfirmed" };
        };
        await fixture.click(refreshStop);
        assert.deepEqual(calls.filter(call => call.op === "stop_status").map(call => call.request?.mutation_id),
          [operation.mutation_id, operation.mutation_id]);
        host.historyPage = undefined;
        for (const status of ["stopped", "unconfirmed"] as const) {
          fixture.setCatalog([{ ...stopped, stop_operation: { status, operation: { ...operation, mutation_id: testId(36) } } }]);
          await fixture.tick(poll);
          assert.match(container.textContent, /Зупинку процесу не підтверджено/);
          assert.match(container.textContent, /Тимчасово недоступна/);
          assert.doesNotMatch(container.textContent, /Процес зупинено|читаємо останній вивід/);
          assert.equal(renderer.disposed, false);
        }
        if (conflictFirst) {
          fixture.setCatalog([running]);
          await fixture.tick(poll);
          let releaseHistory!: () => void;
          host.historyWait = new Promise<void>(resolve => { releaseHistory = resolve; });
          host.stopStatus = candidate => {
            assert.deepEqual(candidate, operation);
            fixture.setCatalog([stopped]);
            return { result: "stop", operation, status: "stopped" };
          };
          await fixture.click(refreshStop);
          assert.match(container.textContent, /Процес зупинено/);
          host.historyWait = undefined;
          await act(async () => { releaseHistory(); });
        } else {
          fixture.setCatalog([stopped]);
          await fixture.tick(poll);
        }
        assert.match(container.textContent, /Процес зупинено/);
        assert.doesNotMatch(container.textContent, /Зупинку процесу не підтверджено/);
        await fixture.deliver(view, typedEof);
        assert.deepEqual(calls.filter(call => call.command === "terminal_detach").map(call => call.viewId), [view]);
        assert.equal(renderer.disposed, false);
        assert(!calls.some(call => call.op === "stop"));
      }, { tab: null, readiness: service, managed, exposures: [exposure] });
    });
  }
}

test("A dispatched Stop stays status-only until fresh History corroborates its exact journal", async () => {
  const { managed, row } = managedFixture("codex");
  const running = { ...row, can_stop: true };
  await withProductFixture([running], null, async fixture => {
    const { host, calls, container } = fixture;
    const [poll] = fixture.timerIds(5000, true);
    const rowText = () => container.find(node => node.localName === "div" &&
      node.attributes.get("class") === "session-row")?.textContent ?? "";
    const statusOnly = () => {
      assert.match(rowText(), /Тимчасово недоступна/);
      assert.match(rowText(), /Оновити стан зупинки/);
      assert.doesNotMatch(rowText(), /Працює|Процес зупинено|Зупинити процес…/);
    };

    let releaseStop!: () => void;
    let operation!: StopIdentity;
    host.stop = candidate => {
      operation = candidate;
      return new Promise(resolve => {
        releaseStop = () => resolve({ result: "stop", operation, status: "unconfirmed" });
      });
    };
    const menu = container.find(node => node.attributes.get("aria-label") === "Дії сесії «Exact managed session»");
    assert(menu);
    await act(async () => { menu.click(); });
    await fixture.click("Зупинити процес…");
    let releaseInventory!: (inventory: Inventory) => void;
    host.inventory = () => new Promise<Inventory>(resolve => { releaseInventory = resolve; });
    const form = container.find(node => node.localName === "form");
    assert(form);
    await act(async () => { form.dispatch("submit"); });
    assert(!calls.some(call => call.op === "stop"));

    let releaseOldHistory!: () => void;
    host.historyWait = new Promise<void>(resolve => { releaseOldHistory = resolve; });
    await fixture.tick(poll);
    await act(async () => { releaseInventory({ agent_pid: 41, runtimes: [managed.runtime] }); });
    assert.equal(calls.filter(call => call.op === "stop").length, 1);
    statusOnly();
    await act(async () => { releaseOldHistory(); });
    host.historyWait = undefined;
    statusOnly();
    await fixture.tick(poll);
    statusOnly();

    const journal = { ...row, stop_operation: { operation, status: "unconfirmed" as const } };
    fixture.setCatalog([{ ...journal, stop_operation: {
      ...journal.stop_operation, operation: { ...operation, mutation_id: testId(36) },
    } }]);
    await fixture.tick(poll);
    statusOnly();
    fixture.setCatalog([{ ...journal, observation: "unavailable" }]);
    await fixture.tick(poll);
    statusOnly();

    fixture.setCatalog([journal]);
    await fixture.tick(poll);
    assert.match(rowText(), /Працює/);
    assert.match(rowText(), /Оновити стан зупинки/);
    assert.doesNotMatch(rowText(), /Зупинити процес…|Процес зупинено/);
    await act(async () => { releaseStop(); });
    host.stopStatus = candidate => {
      assert.deepEqual(candidate, operation);
      return { result: "stop", operation, status: "unconfirmed" };
    };
    await fixture.click("Оновити стан зупинки");
    fixture.setCatalog([{ ...journal, observation: "confirmed_exited", stop_operation: { operation, status: "stopped" } }]);
    await fixture.tick(poll);
    assert.match(rowText(), /Процес зупинено/);
    assert.doesNotMatch(rowText(), /Оновити стан зупинки/);
    assert.deepEqual(calls.filter(call => call.op === "stop" || call.op === "stop_status").map(call => call.request?.mutation_id),
      [operation.mutation_id, operation.mutation_id]);
  }, { tab: null, readiness: service, managed });
});

test("History retains a confirmed exit and the original Stop status action through a failed refresh", async () => {
  const { managed, row } = managedFixture("codex");
  const operation = { session_id: row.session_id, runtime_id: managed.runtime.runtime_id, mutation_id: testId(34) };
  const exited: DesktopSessionHistoryRow = {
    ...row, observation: "confirmed_exited", stop_operation: { operation, status: "unconfirmed" },
  };
  const refreshStop = "Оновити стан зупинки";
  await withProductFixture([exited], null, async fixture => {
    const { host, calls, container } = fixture;
    const [historyPoll, statusPoll] = fixture.timerIds(5000, true);
    const rowText = () => container.find(node => node.attributes.get("class") === "session-row" &&
      node.textContent.includes("Exact managed session"))?.textContent ?? "";
    const assertExitPending = () => {
      assert.match(rowText(), /Exact managed session.*Codex.*Завершена/);
      assert.match(rowText(), /Зупинку процесу не підтверджено/);
      assert(rowText().includes(refreshStop));
      assert.doesNotMatch(rowText(), /Тимчасово недоступна|Працює|Процес зупинено|Зупинити процес…/);
    };

    assertExitPending();
    fixture.setCatalog([{ ...exited, observation: "running" }]);
    let releaseHistory!: () => void;
    host.historyWait = new Promise<void>(resolve => { releaseHistory = resolve; });
    await fixture.tick(historyPoll);
    host.readiness = { ...service, agent_ready: false, issue: "agent_unavailable" };
    await fixture.tick(statusPoll);
    await act(async () => { releaseHistory(); });
    host.historyWait = undefined;
    assertExitPending();
    host.readiness = service;
    await fixture.click(recheck);

    fixture.setCatalog([{ ...exited, observation: "unavailable", stop_operation: null }]);
    await fixture.tick(historyPoll);
    assertExitPending();
    fixture.setCatalog([]);
    await fixture.tick(historyPoll);
    assertExitPending();

    host.historyFault = "History temporarily unavailable";
    await fixture.tick(historyPoll);
    assert.match(container.textContent, /History temporarily unavailable/);
    assertExitPending();

    host.stopStatus = candidate => {
      assert.deepEqual(candidate, operation);
      return { result: "stop", operation, status: "stopped" };
    };
    await fixture.click(refreshStop);
    assertExitPending();
    assert.deepEqual(calls.filter(call => call.op === "stop_status").map(call => call.request), [{
      op: "stop_status", session_id: operation.session_id, expected_runtime_id: operation.runtime_id, mutation_id: operation.mutation_id,
    }]);
    assert(!calls.some(call => call.op === "stop"));

    host.historyFault = null;
    fixture.setCatalog([{ ...exited, session_id: testId(35), display_name: "Competing session", stop_operation: null }]);
    await fixture.click(retryHistory);
    assert.match(rowText(), /Тимчасово недоступна/);
    assert.doesNotMatch(rowText(), /Завершена|Процес зупинено/);
    assert(rowText().includes(refreshStop));

    fixture.setCatalog([{ ...exited, observation: "unavailable", stop_operation: null }]);
    await fixture.tick(historyPoll);
    assert.match(rowText(), /Тимчасово недоступна/);
    assert(rowText().includes(refreshStop));

    fixture.setCatalog([{ ...exited, stop_operation: { operation, status: "stopped" } }]);
    await fixture.tick(historyPoll);
    assert.match(rowText(), /Процес зупинено/);
    assert(!rowText().includes(refreshStop));
  }, { tab: null, readiness: service, managed });
});

test("the sidebar keeps exact Running History visible when inventory omits an unresolved Stop target", async () => {
  const { managed, row } = managedFixture("codex");
  const operation = { session_id: row.session_id, runtime_id: managed.runtime.runtime_id, mutation_id: testId(34) };
  const running = { ...row, stop_operation: { operation, status: "unconfirmed" as const } };
  const refreshStop = "Оновити стан зупинки";
  await withProductFixture([running], null, async fixture => {
    const { host, calls, container } = fixture;
    const [historyPoll] = fixture.timerIds(5000, true);
    const rowText = () => {
      const historyRow = container.find(node => node.localName === "div" && node.attributes.get("class") === "session-row");
      assert(historyRow, "the History row is rendered");
      return historyRow.textContent;
    };
    const openButton = () => container.find(node => node.attributes.get("aria-label") === "Відкрити Exact managed session");
    const publishInventory = async (runtimes: readonly RuntimeInfo[]) => {
      host.inventory = () => ({ agent_pid: 41, runtimes });
      await fixture.tick(fixture.timerIds(1000, false).pop());
    };

    assert(openButton());
    await publishInventory([]);
    await fixture.tick(historyPoll);
    assert.match(rowText(), /Працює/);
    assert(rowText().includes(refreshStop));
    assert.doesNotMatch(rowText(), /Тимчасово недоступна|Зупинити процес…/);
    assert.equal(openButton(), undefined);

    host.stopStatus = candidate => {
      assert.deepEqual(candidate, operation);
      return { result: "stop", operation, status: "unconfirmed" };
    };
    await fixture.click(refreshStop);
    assert.match(rowText(), /Працює/);
    assert(rowText().includes(refreshStop));
    assert.deepEqual(calls.filter(call => call.op === "stop_status").map(call => call.request), [{
      op: "stop_status", session_id: operation.session_id, expected_runtime_id: operation.runtime_id, mutation_id: operation.mutation_id,
    }]);
    assert(!calls.some(call => call.op === "stop"));

    await publishInventory([{ ...managed.runtime, operation_id: testId(36) }]);
    assert.match(rowText(), /Тимчасово недоступна/);
    assert(rowText().includes(refreshStop));
    assert.equal(openButton(), undefined);

    await publishInventory([managed.runtime]);
    assert(openButton());
    fixture.setCatalog([{ ...running, observation: "confirmed_exited", stop_operation: { operation, status: "stopped" } }]);
    await fixture.tick(historyPoll);
    assert.match(rowText(), /Процес зупинено/);
    assert(!rowText().includes(refreshStop));
  }, { tab: null, readiness: service, managed });
});

test("unresolved Stop preserves its refresh identity until History and inventory are current", async () => {
  const { managed, row } = managedFixture("codex");
  const operation = { session_id: row.session_id, runtime_id: managed.runtime.runtime_id, mutation_id: testId(34) };
  const running = { ...row, stop_operation: { operation, status: "unconfirmed" as const } };
  const refreshStop = "Оновити стан зупинки";
  await withProductFixture([running], null, async fixture => {
    const { host, calls, container } = fixture;
    const [historyPoll, statusPoll] = fixture.timerIds(5000, true);
    const rowText = () => container.find(node => node.localName === "div" &&
      node.attributes.get("class") === "session-row")?.textContent ?? "";
    const assertPending = (running: boolean) => {
      assert.match(rowText(), /Зупинку процесу не підтверджено/);
      assert.match(rowText(), running ? /Працює/ : /Тимчасово недоступна/);
      if (!running) assert.doesNotMatch(rowText(), /Працює|Процес зупинено|Зупинити процес…/);
    };
    assertPending(true);
    let release!: () => void;
    host.historyWait = new Promise<void>(resolve => { release = resolve; });
    await fixture.tick(historyPoll);
    host.readiness = { ...service, agent_ready: false, issue: "agent_unavailable" };
    await fixture.tick(statusPoll);
    assertPending(false);

    host.readiness = service;
    await fixture.click(recheck);
    await act(async () => { release(); });
    host.historyWait = undefined;
    assertPending(false);

    host.stopStatus = candidate => {
      assert.deepEqual(candidate, operation);
      return { result: "stop", operation, status: "unconfirmed" };
    };
    fixture.setCatalog([]);
    await fixture.click(refreshStop);
    assertPending(false);
    fixture.setCatalog([{ ...running, provider: "claude_code" }]);
    await fixture.tick(historyPoll);
    assertPending(false);
    await fixture.click(refreshStop);
    assertPending(false);
    fixture.setCatalog([running]);
    await fixture.tick(historyPoll);
    assertPending(true);

    host.inventory = () => Promise.reject(Error("Agent temporarily unreachable"));
    const polls = fixture.timerIds(1000, false);
    await fixture.tick(polls[polls.length - 1]);
    assertPending(false);
    host.inventory = () => ({ agent_pid: 42, runtimes: [managed.runtime] });
    const recoveryPolls = fixture.timerIds(1000, false);
    await fixture.tick(recoveryPolls[recoveryPolls.length - 1]);
    assertPending(false);
    await fixture.tick(historyPoll);
    assertPending(true);
    assert.deepEqual(calls.filter(call => call.op === "stop_status").map(call => call.request?.mutation_id),
      [operation.mutation_id, operation.mutation_id]);
    assert(!calls.some(call => call.op === "stop"));
  }, { tab: null, readiness: service, managed });
});

for (const [request, replacement] of [
  ["stop", { provider: "claude_code" }],
  ["stop_status", { provider: "claude_code" }],
  ["stop_status", { operation_id: testId(36) }],
  ["stop_status", { workspace_id: testId(36) }],
] as const) {
  test(`A late ${request} reply cannot settle a same-ID ${Object.keys(replacement)[0]} replacement`, async () => {
    const { managed, tab, exposure, row } = managedFixture("codex");
    let operation = { session_id: row.session_id, runtime_id: managed.runtime.runtime_id, mutation_id: testId(34) };
    const journal = () => ({ ...row, can_stop: false, stop_operation: { operation, status: "unconfirmed" as const } });
    const refreshStop = "Оновити стан зупинки";
    await withProductFixture([request === "stop" ? { ...row, can_stop: true } : journal()], null, async fixture => {
      const { host, calls, container } = fixture;
      const [renderer] = await fixture.renderedTerminals();
      assert(renderer?.opened);
      let settle!: () => void;
      const parkStop = (candidate: StopIdentity) => {
        assert.equal(candidate.session_id, row.session_id);
        assert.equal(candidate.runtime_id, row.runtime_id);
        operation = candidate;
        return new Promise(resolve => { settle = () => resolve({ result: "stop", operation: candidate, status: "stopped" }); });
      };
      if (request === "stop") {
        host.stop = parkStop;
        const menu = container.find(node => node.attributes.get("aria-label") === "Дії сесії «Exact managed session»");
        assert(menu);
        await act(async () => { menu.click(); });
        await fixture.click("Зупинити процес…");
        const form = container.find(node => node.localName === "form");
        assert(form);
        await act(async () => { form.dispatch("submit"); });
      } else {
        host.stopStatus = parkStop;
        await fixture.click(refreshStop);
      }
      assert.equal(calls.filter(call => call.op === request).length, 1);
      const [poll] = fixture.timerIds(5000, true);
      fixture.setCatalog([{ ...row, ...replacement }]);
      await fixture.tick(poll);
      let releaseHistory!: () => void;
      host.historyWait = new Promise<void>(resolve => { releaseHistory = resolve; });
      await act(async () => { settle(); });
      assert.match(container.textContent, /Зупинку процесу не підтверджено/);
      assert.doesNotMatch(container.textContent, /Процес зупинено|читаємо останній вивід/);
      if ("provider" in replacement) {
        assert.equal(renderer.disposed, false);
        await fixture.deliver(observerView, { data: [66], closed: false, writable: false, status: null, geometry: null });
        assert.deepEqual(renderer.output, [65, 66]);
      }
      await act(async () => { releaseHistory(); });
      host.historyWait = undefined;

      fixture.setCatalog([{ ...journal(), ...replacement, observation: "confirmed_exited", stop_operation: { operation, status: "stopped" } }]);
      await fixture.tick(poll);
      assert.match(container.textContent, /Зупинку процесу не підтверджено/);
      assert.doesNotMatch(container.textContent, /Процес зупинено|читаємо останній вивід/);

      fixture.setCatalog([journal()]);
      await fixture.tick(poll);
      host.stopStatus = candidate => {
        assert.deepEqual(candidate, operation);
        fixture.setCatalog([{ ...journal(), observation: "confirmed_exited", stop_operation: { operation, status: "stopped" } }]);
        return { result: "stop", operation, status: "stopped" };
      };
      await fixture.click(refreshStop);
      assert.match(container.textContent, /Процес зупинено/);
      assert.doesNotMatch(container.textContent, /Зупинку процесу не підтверджено/);
      assert.equal(calls.filter(call => call.op === "stop").length, request === "stop" ? 1 : 0);
      assert.equal(calls.filter(call => call.op === "stop_status").length, request === "stop_status" ? 2 : 1);
    }, { tab, readiness: service, managed, exposures: [exposure] });
  });
}

for (const failure of ["unresolved", "conflict", "changed marker", "changed inventory", "storage"] as const) {
  test(`Settled History Open refuses ${failure}`, async () => {
    const { managed, exposure, other, row } = managedFixture("codex");
    const marker: CreateExposure = failure === "unresolved" ? { ...exposure, state: "unresolved" }
      : failure === "conflict" ? { ...exposure, operationId: testId(34) } : exposure;
    await withProductFixture([row], null, async fixture => {
      const { host, calls, writes } = fixture;
      host.createStatus = () => {
        if (failure === "changed marker") fixture.replaceExposures([{ ...exposure, reference: testId(35) }, other]);
        return Promise.reject(Error("Create status unavailable"));
      };
      host.writeFault = failure === "storage";
      if (failure === "changed inventory") {
        let rejectStatus!: (reason: Error) => void;
        host.createStatus = () => new Promise<never>((_, reject) => { rejectStatus = reject; });
        await fixture.click("Відкрити Exact managed session");
        host.inventory = () => ({ agent_pid: 42, runtimes: [{ ...managed.runtime, pane_pid: 64 }] });
        const inventoryPolls = fixture.timerIds(1000, false);
        await fixture.tick(inventoryPolls[inventoryPolls.length - 1]);
        await act(async () => { rejectStatus(Error("Create status unavailable")); });
      } else {
        await fixture.click("Відкрити Exact managed session");
      }
      assert(calls.some(call => call.command === "local_create_status" && call.reference === marker.reference));
      assert(!calls.some(call => call.command === "terminal_attach" || call.command === "local_create_session"));
      assert.deepEqual(fixture.preferences().views.open, []);
      assert.deepEqual(writes, []);
    }, { tab: null, readiness: service, managed, exposures: [marker, other] });
  });
}

test("History Open refuses a stale bound managed pane", async () => {
  const { managed, tab, exposure, row } = managedFixture("codex");
  await withProductFixture([row], null, async fixture => {
    const { host, calls, writes, container } = fixture;
    assert(container.find(node => node.attributes.has("data-terminal-attached")));
    host.inventory = () => ({ agent_pid: 41, runtimes: [{ ...managed.runtime, pane_pid: 64 }] });
    host.createStatus = () => Promise.reject(Error("Create status unavailable"));
    await fixture.click("Відкрити Exact managed session");
    assert(calls.some(call => call.command === "local_create_status" && call.reference === exposure.reference));
    assert.deepEqual(calls.filter(call => call.command === "terminal_detach"), [
      { command: "terminal_detach", viewId: testId(40), failure: undefined },
    ]);
    assert.equal(calls.filter(call => call.command === "terminal_attach").length, 1);
    assert.deepEqual(writes, []);
  }, { tab, readiness: service, managed, exposures: [exposure] });
});

test("Deliberate W1 History Open works while Recheck inventory is pending", async () => {
  const unavailable = { ...service, agent_ready: false, issue: "agent_unavailable" } as const;
  await withProductFixture([w1Row], null, async fixture => {
    const { host, calls, container } = fixture;
    const [historyPoll] = fixture.timerIds(5000, true);
    host.readiness = service;
    let publish!: (inventory: Inventory) => void;
    const pending = new Promise<Inventory>(resolve => { publish = resolve; });
    host.inventory = () => pending;
    await fixture.click(recheck);
    await fixture.tick(historyPoll);
    assert(!calls.some(call => call.command === "terminal_attach"));
    await fixture.click("Відкрити Restored W1 session");
    assert(container.find(node => node.attributes.has("data-terminal-attached")));
    await act(async () => { publish({ agent_pid: 41, runtimes: [] }); });
    assert.deepEqual(calls.filter(call => call.command === "terminal_attach"), [{
      command: "terminal_attach", runtimeId: w1Tab.runtimeId, observer: true, historyTarget: { session_id: w1Tab.sessionId },
    }]);
  }, { tab: w1Tab, readiness: unavailable });
});

function withRestoredControlFixture(run: (fixture: ReturnType<typeof productFixture>) => Promise<void>) {
  const { managed, tab, exposure, row } = managedFixture("codex");
  return withProductFixture([row, w1Row], null, run, {
    tab, backgroundTab: w1Tab, readiness: service, managed, exposures: [exposure],
  });
}

const requestControl = "Запросити керування";
const observerView = testId(40);
const admittedView = testId(41);

test("a retained View acknowledges its committed paste during catalog degradation and can request new control", async () => {
  await withRestoredControlFixture(async fixture => {
    const { host, calls, container } = fixture;
    const { managed } = managedFixture("codex");
    await fixture.click(requestControl);
    await fixture.deliver(admittedView, writerOutput(fixture, [66]));
    assert.match(container.textContent, /Ви керуєте/);
    const terminal = container.find(node => node.attributes.has("data-terminal-attached"));
    assert(terminal);
    let commit!: (reply: unknown) => void;
    host.pasteCommit = () => new Promise(resolve => { commit = resolve; });
    host.pasteAck = () => ({ result: "acknowledged", writable: false });
    const paste = (text: string) => terminal.dispatch("paste", { clipboardData: { getData: () => text } });
    await act(async () => { paste("original"); });
    const gesture = { viewId: admittedView, incarnation: testId(44), operation: 1 };
    assert.deepEqual(calls.filter(call => call.command === "terminal_paste_commit"),
      [{ command: "terminal_paste_commit", ...gesture, bytes: 8 }]);
    await act(async () => { paste("queued before the fault"); });

    host.readiness = { ...service, catalog_ready: false, issue: "catalog_blocked" };
    host.inventory = () => ({ agent_pid: 41, runtimes: [{ ...managed.runtime, operation_id: null, workspace_id: null }] });
    const [historyPoll, statusPoll] = fixture.timerIds(5000, true);
    await fixture.tick(statusPoll);
    await fixture.deliver(admittedView, { data: [67], writable: false, closed: false, status: null, geometry: null, observer_ready: true });
    assert.match(container.textContent, /режим перегляду/i);
    await act(async () => {
      paste("blocked during the fault");
      commit({ result: "committed", receipt: testId(48) });
    });
    assert.deepEqual(calls.filter(call => /^terminal_(input|paste)/.test(call.command)), [
      { command: "terminal_paste_stage", ...gesture, offset: 0, data: [...new TextEncoder().encode("original")] },
      { command: "terminal_paste_commit", ...gesture, bytes: 8 },
      { command: "terminal_paste_ack", ...gesture, receipt: testId(48) },
    ]);
    assert.doesNotMatch(container.textContent, /Ви керуєте|Доставку вставлення не підтверджено/);
    const [, retained] = await fixture.renderedTerminals();
    assert(retained?.opened && !retained.disposed);
    assert.deepEqual(retained.output, [66, 67]);

    host.readiness = service;
    host.inventory = () => ({ agent_pid: 41, runtimes: [managed.runtime] });
    await fixture.tick(statusPoll);
    const polls = fixture.timerIds(1000, false);
    await fixture.tick(polls[polls.length - 1]);
    await fixture.tick(historyPoll);
    const ready = { data: [], writable: false, closed: false, status: null, geometry: null, observer_ready: true };
    await fixture.deliver(admittedView, ready);
    await fixture.deliver(admittedView, ready);
    await fixture.click(requestControl);
    assert.deepEqual(calls.filter(call => call.command === "terminal_confirm_writer").map(call => call.terminal?.view_id),
      [admittedView, testId(42)]);
    assert.deepEqual(calls.filter(call => call.command === "terminal_paste_ack").map(call => call.viewId), [admittedView]);
  });
});

for (const conflictFirst of [true, false]) {
  for (const mode of ["cold restore", "Request Control"] as const) {
    test(`Managed ${mode} refuses contradictory provider pages (conflict first: ${conflictFirst})`, async () => {
      const { managed, tab, exposure, row } = managedFixture("codex");
      const conflict = { ...row, provider: "claude_code" as const };
      const cold = mode === "cold restore";
      await withProductFixture([row, w1Row], null, async fixture => {
        const { calls, container, host } = fixture;
        const before = calls.length;
        let release!: () => void;
        host.attachWait = new Promise<void>(resolve => { release = resolve; });
        if (cold) {
          const tab = container.find(node => node.attributes.get("id") === `tab-${managed.runtime.runtime_id}`);
          assert(tab);
          await act(async () => { tab.click(); });
        } else {
          await fixture.click(requestControl);
        }
        const candidateView = cold ? observerView : admittedView;
        assert.equal(calls.slice(before).filter(call => call.command === "terminal_attach").length, 1);
        host.historyPage = 1;
        fixture.setCatalog(conflictFirst ? [conflict, row] : [row, conflict]);
        host.attachWait = undefined;
        await act(async () => { release(); });
        const candidate = calls.slice(before);
        assert.deepEqual(candidate.filter(call => call.op === "history").map(call => call.request?.cursor), [null, "0".repeat(32)]);
        assert.deepEqual(candidate.filter(call => call.command === "terminal_detach" && call.viewId === candidateView).map(call => call.viewId),
          [candidateView]);
        assert(!candidate.some(call => /^terminal_(confirm_writer|input|resize|paste)/.test(call.command)));
        assert(!candidate.some(call => call.command === "terminal_read" && call.viewId === candidateView));
        if (!cold) {
          await fixture.deliver(observerView, { data: [66], closed: false, writable: false, status: null, geometry: null });
          const [observer] = await fixture.renderedTerminals();
          assert.deepEqual(observer?.output, [65, 66]);
        }
      }, { tab: cold ? w1Tab : tab, backgroundTab: cold ? tab : w1Tab, readiness: service, managed, exposures: [exposure] });
    });
  }
}

test("a managed writer confirmation cannot adopt across a missing History revision", async () => {
  const { managed, tab, exposure, row } = managedFixture("codex");
  await withProductFixture([row], null, async fixture => {
    const { host, calls, container } = fixture;
    let confirm!: () => void;
    host.confirmWriter = () => new Promise<void>(resolve => { confirm = resolve; });
    await fixture.click(requestControl);
    assert.equal(calls.filter(call => call.command === "terminal_confirm_writer").length, 1);
    fixture.setCatalog([{ ...row, provider: null }]);
    const [poll] = fixture.timerIds(5000, true);
    await fixture.tick(poll);
    const [observer] = await fixture.renderedTerminals();
    assert(observer?.opened && !observer.disposed);
    assert.equal(fixture.timerIds(9_000, false, 10_000).length, 1);
    fixture.setCatalog([row]);
    await fixture.tick(poll);
    await act(async () => { confirm(); });
    assert.doesNotMatch(container.textContent, /Ви керуєте/);
    assert.deepEqual(calls.filter(call => call.command === "terminal_detach").map(call => call.viewId), [admittedView]);
    assert(!calls.some(call => call.command === "terminal_read" && call.viewId === admittedView));
    assert.equal(observer.disposed, false);
  }, { tab, readiness: service, managed, exposures: [exposure] });
});

for (const conflictFirst of [true, false]) {
  test(`W1 Request Control refuses a contradictory provider (conflict first: ${conflictFirst})`, async () => {
    const selected = { ...w1Row, provider: "codex" } as const;
    const conflict = { ...selected, provider: "claude_code" } as const;
    await withProductFixture([selected], null, async fixture => {
      const { calls, host } = fixture;
      const [observer] = await fixture.renderedTerminals();
      assert(observer?.opened);
      host.historyPage = 1;
      fixture.setCatalog(conflictFirst ? [conflict, selected] : [selected, conflict]);
      const before = calls.length;
      await fixture.click(requestControl);
      const candidate = calls.slice(before);
      assert(candidate.some(call => call.command === "terminal_attach" && call.observerUpgrade));
      assert.deepEqual(candidate.filter(call => call.op === "history").map(call => call.request?.cursor), [null, "0".repeat(32)]);
      assert.deepEqual(candidate.filter(call => call.command === "terminal_detach").map(call => call.viewId), [nextW1View]);
      assert(!candidate.some(call => /^terminal_(confirm_writer|input|resize|paste)/.test(call.command)));
      assert.equal(observer.disposed, false);
      await fixture.deliver(w1View, { data: [66], closed: false, writable: false, status: null, geometry: null });
      assert.deepEqual(observer.output, [65, 66]);

      await fixture.tick(fixture.timerIds(5000, true)[0]);
      assert.equal(observer.disposed, true);
      assert.deepEqual(calls.filter(call => call.command === "terminal_detach").map(call => call.viewId), [nextW1View, w1View]);
    }, { tab: w1Tab, readiness: service });
  });
}

function writerOutput(fixture: ReturnType<typeof productFixture>, data: number[], view = admittedView): Chunk {
  const status = fixture.terminalStatus(view);
  return {
    data, writable: true, closed: false, geometry: null, paste_incarnation: testId(44),
    status: { ...status, epoch: { agent: status.terminal.agent_epoch, owner: testId(45) } },
  };
}

async function backgroundTabAction(fixture: ReturnType<typeof productFixture>, action: "close" | "select") {
  const tab = fixture.container.find(node => node.attributes.get("id") === `tab-${w1Tab.runtimeId}`);
  assert(tab);
  if (action === "close") await fixture.click(`Закрити вкладку ${tab.textContent}`);
  else await act(async () => { tab.click(); });
}

test("closing a background tab preserves the admitted writer renderer and output", async () => {
  await withRestoredControlFixture(async fixture => {
    const { calls, container } = fixture;
    assert.equal(container.querySelectorAll('[role="tab"]').length, 2);
    await fixture.click(requestControl);
    assert.deepEqual(calls.filter(call => call.command === "terminal_confirm_writer").map(call => call.terminal?.view_id), [admittedView]);
    await fixture.deliver(admittedView, writerOutput(fixture, [66]));
    const [observer, writer] = await fixture.renderedTerminals();
    assert(observer?.disposed && writer?.opened && !writer.disposed);
    assert.deepEqual(writer.output, [66]);
    assert.match(container.textContent, /Ви керуєте/);

    const beforeClose = calls.length;
    const active = fixture.preferences().views.active;
    await backgroundTabAction(fixture, "close");
    assert.deepEqual(fixture.preferences().views, { active, open: [active] });
    await fixture.deliver(admittedView, writerOutput(fixture, [67]));

    assert.equal((await fixture.renderedTerminals()).length, 2);
    assert.equal(writer.disposed, false);
    assert.deepEqual(writer.output, [66, 67]);
    assert.match(container.textContent, /Ви керуєте/);
    assert.deepEqual(calls.slice(beforeClose).filter(call => call.command === "terminal_read").map(call => call.viewId), [admittedView]);

    const status = fixture.terminalStatus(admittedView);
    await fixture.deliver(admittedView, {
      data: [68], writable: false, observer_ready: true, closed: false,
      geometry: null, status: { ...status, epoch: { agent: status.terminal.agent_epoch, owner: testId(45) } },
    });
    assert.deepEqual(writer.output, [66, 67, 68]);
    assert.equal(writer.disposed, false);
    assert.match(container.textContent, /Режим перегляду/);
    assert.deepEqual(calls.filter(call => call.command === "terminal_detach").map(call => call.viewId), [observerView]);
    assert(!calls.some(call => call.op === "stop"));
  });
});

for (const action of ["close", "select"] as const) {
  test(`a background tab ${action} invalidates a parked writer confirmation`, async () => {
    await withRestoredControlFixture(async fixture => {
      const { host, calls, container } = fixture;
      let confirm!: () => void;
      host.confirmWriter = () => new Promise<void>(resolve => { confirm = resolve; });
      await fixture.click(requestControl);
      assert(calls.some(call => call.command === "terminal_confirm_writer" && call.terminal?.view_id === admittedView));
      const [observer, candidate] = await fixture.renderedTerminals();
      assert(observer?.opened && candidate && !candidate.opened);

      const active = fixture.preferences().views.active;
      await backgroundTabAction(fixture, action);
      assert.equal(fixture.preferences().views.active, action === "close" ? active : w1Tab.runtimeId);
      assert.equal(candidate.disposed, true);
      await act(async () => { confirm(); });

      assert.equal(observer.disposed, action === "select");
      assert.equal(candidate.opened, false);
      assert.equal(candidate.disposed, true);
      assert.doesNotMatch(container.textContent, /Ви керуєте/);
      assert(!calls.some(call => call.command === "terminal_read" && call.viewId === admittedView));
      assert.deepEqual(calls.filter(call => call.command === "terminal_detach" && call.viewId === admittedView)
        .map(call => call.viewId), [admittedView]);
      assert(!calls.some(call => call.op === "stop"));
    });
  });
}

for (const change of ["selection", "identity", "competing History claim", "stream"] as const) {
  test(`an admitted writer detaches on a real ${change} change`, async () => {
    await withRestoredControlFixture(async fixture => {
      const { calls, container, host } = fixture;
      await fixture.click(requestControl);
      const [, writer] = await fixture.renderedTerminals();
      assert(writer?.opened && !writer.disposed);
      await fixture.deliver(admittedView, writerOutput(fixture, [66]));
      assert.match(container.textContent, /Ви керуєте/);

      if (change === "selection") {
        await backgroundTabAction(fixture, "select");
        assert.equal(fixture.preferences().views.active, w1Tab.runtimeId);
      } else if (change === "identity") {
        const { managed } = managedFixture("codex");
        host.inventory = () => ({ agent_pid: 41, runtimes: [{ ...managed.runtime, pane_pid: 64 }] });
        const polls = fixture.timerIds(1000, false);
        await fixture.tick(polls[polls.length - 1]);
      } else if (change === "competing History claim") {
        const { row } = managedFixture("codex");
        fixture.setCatalog([row, { ...row, session_id: testId(46) }, w1Row]);
        await fixture.tick(fixture.timerIds(5000, true)[0]);
      } else {
        const chunk = writerOutput(fixture, [67]);
        const status = fixture.terminalStatus(admittedView);
        await fixture.deliver(admittedView, { ...chunk, status: {
          ...status, terminal: { ...status.terminal, view_id: testId(46) },
        } });
      }
      assert.equal(writer.disposed, true);
      assert.deepEqual(writer.output, [66]);
      assert.equal(calls.filter(call => call.command === "terminal_detach" && call.viewId === admittedView).length, 1);
      assert(!calls.some(call => call.op === "stop"));
    });
  });
}
