import assert from "node:assert/strict";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { registerHooks } from "node:module";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { act, createElement } from "react";
import { createRoot } from "react-dom/client";
import ts from "typescript";
import { parsePresentation, savedTab } from "./presentation-preferences.ts";
import test from "node:test";
import { historyStopPresentation, localDiagnostics, sessionDiagnostic } from "./local-product.ts";
import type { LocalServiceStatus } from "./local-product.ts";
import type { DesktopSessionHistoryRow, Inventory, LocalCreate, StopIdentity } from "./local-client.ts";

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
  const otherRuntime = { ...operation, runtime_id: "55555555-5555-4555-8555-555555555555" };
  assert.deepEqual(historyStopPresentation(row, null, true), ready);
  assert.deepEqual(historyStopPresentation(row, null, true, operation), pending);
  assert.deepEqual(historyStopPresentation(row, null, true, otherRuntime), ready);

  const refreshed: DesktopSessionHistoryRow = {
    ...row, can_stop: false, stop_operation: { operation, status: "unconfirmed" },
  };
  const otherMutation = { ...operation, mutation_id: "66666666-6666-4666-8666-666666666666" };
  assert.deepEqual(historyStopPresentation(refreshed, null, true, otherMutation), pending);
  assert.deepEqual(historyStopPresentation(refreshed, null, false), { ...pending, available: false });
  assert.deepEqual(historyStopPresentation(refreshed, "History unavailable", true),
    { ...pending, available: false, status: "unavailable" });
  assert.deepEqual(historyStopPresentation({ ...refreshed, observation: "unavailable" }, null, true),
    { ...pending, available: false, status: "unavailable" });
  const settled: DesktopSessionHistoryRow = {
    ...refreshed, observation: "confirmed_exited", stop_operation: { operation, status: "stopped" },
  };
  assert.deepEqual(historyStopPresentation(settled, null, false, operation),
    { available: false, status: "stopped", canStop: false, refreshOperation: undefined });
});

test("the History row renders the presentation and refreshes Stop status only", () => {
  const app = readFileSync(new URL("./App.tsx", import.meta.url), "utf8");
  const row = app.match(/\{group\.rows\.map\(saved => \{([\s\S]*?)\n\s*\}\)\}/)?.[1];
  assert.ok(row);
  assert.match(row, /const \{ available, status, canStop, refreshOperation \} = historyStopPresentation\(row, history\.fault,[\s\S]+pendingStops\.get\(row\.session_id\)\);/);
  assert.match(row, /<small>\{historyProvider\(row\)\}[^\n]*<\/small>\s+<small>\{historyStatus\[status\]\}<\/small>/);
  assert.match(row, /\{canStop &&\s+<button type="button"[^\n]*\n\s+onClick=\{event => openSessionAction\("stop", row, event\.currentTarget\)\}>[^<]+<\/button>\}/);
  assert.match(row, /\{refreshOperation && <div>\s+<p role="status">\{stopUnconfirmed\}<\/p>\s+<button type="button" onClick=\{\(\) => void readStop\(refreshOperation, false\)\}>[^<]+<\/button>\s+<\/div>\}/);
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

  click() {
    assert(!this.attributes.has("disabled"), "control is enabled");
    const event = new Event("click", { bubbles: true, cancelable: true });
    Object.defineProperty(event, "target", { value: this });
    const path: FixtureElement[] = [];
    for (let node: FixtureElement | null = this; node; node = node.parentNode) path.push(node);
    for (const node of [...path].reverse()) node.listeners.get("click:true")?.(event);
    for (const node of path) node.listeners.get("click:false")?.(event);
  }

  querySelectorAll(selector: string): FixtureElement[] {
    assert.equal(selector, '[role="tab"]');
    return this.children.flatMap(child => [
      ...(child.attributes.get("role") === "tab" ? [child] : []),
      ...child.querySelectorAll(selector),
    ]);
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
const originalCreate: LocalCreate = {
  reference: testId(5), workspace_id: testId(6), profile: "codex", presented: false,
  disposition: { result: "launched", current: "live", readiness: "unobserved", runtime: {
    ...legacyRuntime, runtime_id: testId(7), session_id: testId(8), workspace_id: testId(6), operation_id: testId(9),
    origin: "managed",
  } },
};

interface FixtureCall {
  command: string;
  op?: string;
  reference?: string;
  presented?: boolean;
}

let mountNumber = 0;
async function withProductFixture(
  initialRows: readonly DesktopSessionHistoryRow[],
  historyFault: string | null,
  run: (fixture: ReturnType<typeof productFixture>) => Promise<void>,
) {
  const fixture = productFixture(initialRows, historyFault);
  try {
    await fixture.mount();
    await run(fixture);
  } finally {
    await fixture.dispose();
  }
}

function productFixture(initialRows: readonly DesktopSessionHistoryRow[], initialFault: string | null) {
  const directory = mkdtempSync(join(tmpdir(), "local-product-"));
  const path = (record: string) => join(directory, record);
  const storageKey = "remote-sessions.presentation";
  const initialTabs = initialRows.length ? [{ runtimeId: legacyRuntime.runtime_id, sessionId: null }] : [];
  writeFileSync(path(storageKey), JSON.stringify({
    version: 3, open: initialTabs, active: initialTabs[0]?.runtimeId ?? null, fontSize: 14, expanded: false, exposures: [],
  }));
  writeFileSync(path("service"), JSON.stringify(service));
  writeFileSync(path("catalog"), JSON.stringify(initialRows));
  writeFileSync(path("create"), JSON.stringify(originalCreate));

  const writes: string[] = [];
  const calls: FixtureCall[] = [];
  const localStorage = {
    getItem(key: string) { return key === storageKey ? readFileSync(path(key), "utf8") : null; },
    setItem(key: string, value: string) {
      assert.equal(key, storageKey);
      writes.push(value);
      writeFileSync(path(key), value);
    },
  };
  const host = {
    readiness: service,
    codex: "missing",
    historyFault: initialFault,
    pendingExit: false,
    recoverCreate: false,
    inventory: (): Inventory | Promise<Inventory> => ({ agent_pid: 41, runtimes: [] }),
  };
  function invoke(command: string, args: Omit<FixtureCall, "command" | "op"> & { request?: { op: string } }) {
    const { reference, presented, request } = args;
    calls.push({ command, ...args, ...(request ? { op: request.op } : {}) });
    if (command === "local_service_status") return host.readiness;
    if (command === "local_window_fullscreen") return false;
    if (command === "local_inventory") return host.inventory();
    if (command === "local_create_status") {
      if (presented && reference === originalCreate.reference) {
        const acknowledged = { ...originalCreate, presented: true };
        writeFileSync(path("create"), JSON.stringify(acknowledged));
        return { issue: null, operations: [acknowledged] };
      }
      return { issue: null, operations: host.recoverCreate ? [JSON.parse(readFileSync(path("create"), "utf8"))] : [] };
    }
    if (request?.op === "provider_readiness") {
      return { result: "provider_readiness", codex: host.codex, claude_code: "ready" };
    }
    if (request?.op === "history") {
      if (host.historyFault) throw Error(host.historyFault);
      const rows: DesktopSessionHistoryRow[] = JSON.parse(readFileSync(path("catalog"), "utf8"));
      if (host.pendingExit) {
        host.pendingExit = false;
        rows.push(pendingExit);
        writeFileSync(path("catalog"), JSON.stringify(rows));
      }
      return { result: "history", rows, next_cursor: null };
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

  const timers = new Map<number, { callback: () => void; delay: number; repeat: boolean }>();
  let nextTimer = 0;
  function schedule(repeat: boolean) {
    return (callback: () => void, delay: number) => {
      timers.set(++nextTimer, { callback, delay, repeat });
      return nextTimer;
    };
  }
  const globals = {
    window, document, navigator: { userAgent: "Macintosh" }, isTauri: true, IS_REACT_ACT_ENVIRONMENT: true,
    setTimeout: schedule(false), setInterval: schedule(true),
    clearTimeout: (id: number) => timers.delete(id), clearInterval: (id: number) => timers.delete(id),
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
  const terminal = new URL("./TerminalView.tsx", sourceDir).href;
  const hooks = registerHooks({
    resolve(specifier, context, next) {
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
      if (url === terminal) return { format: "module", source: "export function TerminalView() { return null; }", shortCircuit: true };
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
  return {
    host, calls, writes, container,
    async mount() {
      const { default: App } = await import(entry.href);
      await act(async () => { root.render(createElement(App)); });
    },
    async dispose() {
      try {
        await act(async () => root.unmount());
      } finally {
        hooks.deregister();
        restore.reverse().forEach(reset => reset());
        rmSync(directory, { recursive: true, force: true });
      }
    },
    timerIds(delay: number, repeat: boolean) {
      return [...timers].filter(([, timer]) => timer.delay === delay && timer.repeat === repeat).map(([id]) => id);
    },
    async tick(id: number | undefined) {
      assert(id !== undefined);
      const timer = timers.get(id);
      assert(timer, "the selected lifecycle timer is still scheduled");
      if (!timer.repeat) timers.delete(id);
      await act(async () => { timer.callback(); });
    },
    async click(label: string) {
      const button = container.find(node => node.localName === "button" && node.textContent === label);
      assert(button, `missing rendered button ${label}`);
      await act(async () => { button.click(); });
    },
    snapshot() {
      return ["catalog", "create", "service", storageKey].map(record => readFileSync(path(record)));
    },
    catalog: () => JSON.parse(readFileSync(path("catalog"), "utf8")),
    preferences() {
      const preferences = parsePresentation(JSON.parse(readFileSync(path(storageKey), "utf8")));
      assert(preferences);
      return preferences;
    },
    savedRecord: () => JSON.parse(readFileSync(path(storageKey), "utf8")),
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
    assert(container.find(node => node.attributes.get("aria-label") === "Відкрити Exact restored session"),
      "the History row uses the published matching inventory");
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
    assert.deepEqual(fixture.catalog(), [legacyRow, pendingExit]);
    assert.equal(writes.length, beforeWrites + 1);
    assert.deepEqual(fixture.savedRecord().open, [
      { ...legacyTab, sessionId: legacyRow.session_id },
      { runtimeId: exposure.runtimeId, sessionId: exposure.sessionId },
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
