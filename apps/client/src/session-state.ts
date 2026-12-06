import { invoke } from "@tauri-apps/api/core";
import { parseTerminalStatus } from "./local-client.ts";
import type { Chunk, CreateStatus, GeometryEvent, Inventory, LocalCreate, RuntimeInfo, SessionHistoryRow, StopIdentity, TerminalAttachOptions, TerminalScope,
  TerminalStatus, TerminalViewScope, localClient } from "./local-client.ts";
import type { CreateExposure, SavedTab } from "./presentation-preferences.ts";
import type { OrderedGeometry } from "./terminal-geometry.ts";
import { sameSize, sameTerminal } from "./terminal-geometry.ts";

export interface DemoSession {
  readonly id: string;
  readonly name: string;
  readonly agent: "Claude Code" | "Codex" | "Shell";
  readonly project: string;
  readonly output: string;
}

export const demoSessions: readonly DemoSession[] = [
  { id: "claude-auth", name: "Авторизація", agent: "Claude Code", project: "api-service", output: "[Демонстраційні дані · CLI не запущено]\n\n❯ claude\n\n❯ Додай тести авторизації користувачів\n\nRead  src/auth/session.ts\nRead  tests/auth.test.ts\n\nТри сценарії для перевірки:\n  • чинний токен\n  • прострочений токен\n  • відсутній токен\n\nЦе приклад виведення для перевірки рендерера." },
  { id: "codex-tests", name: "Тести входу", agent: "Codex", project: "web-app", output: "[Демонстраційні дані · CLI не запущено]\n\n❯ codex\n\n❯ Додай тести форми входу\n\nRead  src/LoginForm.tsx\nWrite tests/login.test.ts\n\n✓ порожні поля\n✓ помилковий пароль\n✓ успішний вхід\n\nРезультати тестів тут ілюстративні." },
  { id: "shell-server", name: "Dev server", agent: "Shell", project: "api-service", output: "[Демонстраційні дані · shell не запущено]\n\n❯ npm run dev\n\n> api-service dev\n> tsx watch src/server.ts\n\nServer listening on localhost:3000\n\nGET /health       200\nPOST /auth/login  200\n\nЦе приклад журналу; сервер не запускався." },
];

export interface SessionViews {
  readonly open: readonly string[];
  readonly active: string | null;
}

export interface TerminalFocusTarget<T> {
  readonly runtimeId: string;
  readonly epoch: number;
  readonly textarea: T;
}

export function canRestoreTerminalFocus<T extends { readonly isConnected: boolean }>(
  captured: TerminalFocusTarget<T>,
  current: TerminalFocusTarget<T> | null,
  ownsFocusIntent: boolean,
): boolean {
  return ownsFocusIntent && captured.textarea.isConnected && current !== null &&
    captured.runtimeId === current.runtimeId && captured.epoch === current.epoch &&
    captured.textarea === current.textarea;
}

export async function restoreFullscreenExitFocus(
  currentTarget: () => Pick<HTMLElement, "focus"> | null,
  focusWebview: () => Promise<boolean>,
  windowHasFocus: () => boolean,
): Promise<void> {
  const target = currentTarget();
  if (target && await focusWebview() && currentTarget() === target && windowHasFocus()) {
    target.focus({ preventScroll: true });
  }
}

export function openView(state: SessionViews, id: string, knownIds: readonly string[] = demoSessions.map(session => session.id)): SessionViews {
  if (!knownIds.includes(id)) return state;
  return { open: state.open.includes(id) ? state.open : [...state.open, id], active: id };
}

export function viewAvailability(
  inventory: readonly { runtime_id: string; operation_id?: string | null; exited: boolean }[] | null,
  id: string,
  operationId?: string,
): "offline" | "missing" | "exited" | "live" {
  if (!inventory) return "offline";
  const runtime = inventory.find(item => item.runtime_id === id && (!operationId || item.operation_id === operationId));
  return runtime ? (runtime.exited ? "exited" : "live") : "missing";
}

export function historyWorkspaceGroups(rows: readonly SessionHistoryRow[]) {
  const groups = new Map<string | null, { workspaceId: string | null; label: string | null; rows: SessionHistoryRow[] }>();
  for (const row of rows) {
    const group = groups.get(row.workspace_id) ?? { workspaceId: row.workspace_id, label: null, rows: [] };
    if (row.workspace_id !== null) group.label ??= row.workspace_label;
    group.rows.push(row);
    groups.set(group.workspaceId, group);
  }
  return [...groups.values()].sort((left, right) =>
    left.workspaceId === null ? 1 : right.workspaceId === null ? -1 : left.workspaceId.localeCompare(right.workspaceId));
}

export function historyRuntime(row: SessionHistoryRow, inventory: Inventory | null): RuntimeInfo | undefined {
  if (row.observation !== "running" || row.origin === "enrolled_w1" || inventory?.sourceId || !row.runtime_id) return;
  const rows = inventory?.runtimes.filter(runtime => runtime.runtime_id === row.runtime_id);
  if (rows?.length === 1 && matchesHistoryRuntime(row, rows[0]!)) return rows[0];
}

export type HistoryClaim = Pick<SessionHistoryRow, "session_id" | "runtime_id" | "operation_id" | "workspace_id" | "origin" | "provider" | "source_id">;

export function sameHistoryClaim(current: SessionHistoryRow | undefined, selected: HistoryClaim): boolean {
  return current?.session_id === selected.session_id && current.runtime_id === selected.runtime_id &&
    current.operation_id === selected.operation_id && current.workspace_id === selected.workspace_id &&
    current.origin === selected.origin && current.provider === selected.provider && current.source_id === selected.source_id;
}

export function sameRunningHistoryClaim(current: SessionHistoryRow | undefined, selected: SessionHistoryRow): boolean {
  return current?.observation === "running" && selected.observation === "running" && sameHistoryClaim(current, selected);
}

function matchesHistoryRuntime(row: SessionHistoryRow, runtime: RuntimeInfo): boolean {
  return row.observation === "running" && row.origin !== "enrolled_w1" && runtime.runtime_id === row.runtime_id &&
    runtime.session_id === row.session_id && !runtime.exited && Boolean(runtime.pane_id && runtime.pane_pid) &&
    (row.origin === "legacy_managed" ? runtime.origin === "legacy" :
      runtime.origin === "managed" && Boolean(row.operation_id) && runtime.operation_id === row.operation_id &&
      runtime.workspace_id === row.workspace_id);
}

export interface W1HistoryIntent extends SessionIdentity {
  readonly historySourceId: string;
  readonly runtimeId: string;
  readonly workspaceId: string;
  readonly provider: SessionHistoryRow["provider"];
}

export function w1HistoryInventory(row: SessionHistoryRow | undefined, expected: W1HistoryIntent): Inventory | null {
  const inventory = row?.original_owner;
  const [runtime] = inventory?.runtimes ?? [];
  if (!row || row.origin !== "enrolled_w1" || row.observation !== "running" ||
      row.session_id !== expected.sessionId || row.runtime_id !== expected.runtimeId ||
      row.operation_id !== expected.operationId || row.workspace_id !== expected.workspaceId || row.provider !== expected.provider ||
      row.source_id !== expected.historySourceId || !inventory || inventory.sourceId !== expected.historySourceId ||
      !runtime || inventory.runtimes.length !== 1 || !inventoryMatches(runtime, expected) ||
      runtime.runtime_id !== expected.runtimeId || runtime.workspace_id !== expected.workspaceId ||
      runtime.exited || !runtime.pane_pid || !runtime.pane_id) return null;
  return inventory;
}

export function selectW1History(row: SessionHistoryRow) {
  const { session_id, runtime_id, operation_id, workspace_id, source_id, provider } = row;
  if (row.origin !== "enrolled_w1" || row.observation !== "running") {
    return { row, intent: undefined };
  }
  const unavailable = { row: { ...row, observation: "unavailable" as const, original_owner: null }, intent: undefined };
  if (!runtime_id || !operation_id || !workspace_id || !source_id) return unavailable;
  const intent: W1HistoryIntent = {
    sessionId: session_id, operationId: operation_id, workspaceId: workspace_id,
    runtimeId: runtime_id, historySourceId: source_id, provider,
  };
  return w1HistoryInventory(row, intent) ? { row, intent } : unavailable;
}

interface VerifiedSavedTab {
  readonly runtime: RuntimeInfo;
  readonly inventory: Inventory;
  readonly identity: SessionIdentity;
  readonly managedClaim?: HistoryClaim;
  readonly labRestoration?: true;
}

export function verifiedSavedTab(
  tab: SavedTab,
  history: ReadonlyMap<string, SessionHistoryRow> | null,
  inventory: Inventory | null,
  exposure?: CreateExposure,
  original?: HistoryClaim,
  allowLocalHistory = true,
): VerifiedSavedTab | undefined {
  const matches = [...(history?.values() ?? [])].filter(row => row.runtime_id === tab.runtimeId);
  const [row] = matches;
  if (matches.length !== 1 || !row || (!allowLocalHistory && row.origin !== "enrolled_w1") ||
      (original && !sameHistoryClaim(row, original)) ||
      (row.origin === "managed" && !row.provider) || (tab.sessionId !== null && row.session_id !== tab.sessionId) ||
      (tab.provider !== undefined && row.provider !== tab.provider) ||
      (exposure && (exposure.state !== "presented" || exposure.runtimeId !== tab.runtimeId || row.session_id !== exposure.sessionId ||
        row.operation_id !== exposure.operationId))) return;
  const w1 = selectW1History(row).intent;
  const owner = w1 ? w1HistoryInventory(row, w1) : inventory;
  const runtime = w1 ? owner?.runtimes[0] : historyRuntime(row, owner);
  if (runtime && owner) {
    const managed = row.origin === "managed";
    return {
      runtime, inventory: owner,
      identity: w1 ?? { sessionId: row.session_id, operationId: row.operation_id, ...(managed ? { provider: row.provider } : {}) },
      ...(managed ? { managedClaim: row } : {}),
    };
  }
}

export function savedInventoryRuntime(tab: SavedTab, inventory: Inventory | null) {
  const runtime = inventory?.runtimes.find(row => row.runtime_id === tab.runtimeId);
  if (!inventory?.sourceId && runtime && (tab.sessionId === null || tab.sessionId === runtime.session_id)) return runtime;
}

export function verifiedLabSavedTab(
  tab: SavedTab,
  inventory: Inventory | null,
  exposure?: CreateExposure,
  approved?: SessionIdentity,
): ReturnType<typeof verifiedSavedTab> {
  const runtime = savedInventoryRuntime(tab, inventory);
  if (!inventory || !runtime || runtime.exited || !runtime.pane_id || !runtime.pane_pid) return;
  if (exposure && (exposure.state !== "presented" || exposure.runtimeId !== tab.runtimeId)) return;
  const identity: SessionIdentity | undefined = exposure ?? approved ??
    (runtime.origin === "legacy" ? { sessionId: runtime.session_id, operationId: null } : undefined);
  if (!identity || !inventoryMatches(runtime, identity)) return;
  const { provider } = tab;
  if (provider !== undefined && (runtime.origin !== "managed" || (identity.provider !== undefined && identity.provider !== provider))) return;
  return {
    runtime, inventory,
    identity: provider === undefined ? identity : { ...identity, provider },
    labRestoration: true,
  };
}

export interface BoundTerminal {
  identity: InventoryIdentity;
  readonly terminal: TerminalScope;
  readonly mountKey: string;
  openedFromLocalHistory?: true;
  readonly readOnly?: true;
  readonly restoredControl?: true;
  readonly controlFromViewId?: string;
  readonly ownerInventory?: () => Promise<Inventory | null>;
}

type TerminalHistoryScope = Pick<BoundTerminal, "identity" | "terminal">;

interface SessionIdentity {
  readonly sessionId: string;
  readonly operationId: string | null;
  readonly historySourceId?: string;
  readonly provider?: SessionHistoryRow["provider"];
}

export interface InventoryIdentity extends SessionIdentity {
  readonly agentPid: number;
  readonly workspaceId: string | null;
}

export function sameRuntime(current: RuntimeInfo, expected: RuntimeInfo): boolean {
  return current.origin === expected.origin && current.runtime_id === expected.runtime_id &&
    current.session_id === expected.session_id && current.pane_pid === expected.pane_pid &&
    current.pane_id === expected.pane_id && current.operation_id === expected.operation_id &&
    current.workspace_id === expected.workspace_id && current.exited === expected.exited;
}

export function inventoryOpen(
  status: CreateStatus | null,
  runtime: RuntimeInfo,
  exposure: CreateExposure | undefined,
  source: "saved" | "user",
): "blocked" | "inventory" | LocalCreate {
  if (source === "saved" && exposure && exposure.state !== "presented") return "blocked";
  if (runtime.origin !== "legacy" && runtime.origin !== "managed") return "blocked";
  for (const operation of status?.operations ?? []) {
    const result = operation.disposition;
    if (result.result !== "launched" && result.result !== "exited") continue;
    const known = result.runtime;
    if (known.runtime_id === runtime.runtime_id || (runtime.operation_id && known.operation_id === runtime.operation_id)) {
      return !status?.issue && sameRuntime(runtime, known) ? operation : "blocked";
    }
  }
  if (exposure) return "blocked";
  if (runtime.origin === "legacy") return "inventory";
  return status && !status.issue && runtime.operation_id && runtime.workspace_id &&
    !status.operations.some(operation => operation.workspace_id === runtime.workspace_id &&
      (operation.disposition.result === "unknown" || operation.disposition.result === "pending"))
    ? "inventory" : "blocked";
}

type MountMode = "live" | "observe" | "rollover" | "draining" | "view-closed" | "completed" | "pending" | "offline" | "missing" | "exited" | "inactive";
export type TerminalBindingState = "bound" | "proved" | "retired" | "changed" | "draining" | "view-closed" | "completed" | "ended";
export type AttachmentMode = "ordinary" | "observer";
export interface TerminalAttachmentIntent {
  readonly mode: "live" | "rollover";
  readonly identity: InventoryIdentity;
  readonly runtime: RuntimeInfo;
  readonly reconnect?: true;
  readonly restoredSelection?: number;
  readonly labRestoration?: true;
  readonly historySelection?: number;
  readonly historyRevision?: object | undefined;
  readonly controlFrom?: BoundTerminal;
  readonly historyAdmission?: {
    current(): boolean;
    complete(): void;
  };
}

export interface MountedTerminal {
  readonly mode: MountMode;
  readonly key?: string;
  readonly intent?: TerminalAttachmentIntent;
  readonly reconnectIntent?: TerminalAttachmentIntent;
  readonly observation?: BoundTerminal;
  readonly awaitingEvidence?: true;
  readonly outputOnly?: BoundTerminal;
  readonly reconnectFrom?: BoundTerminal;
  readonly observerControl?: { readonly binding: BoundTerminal; readonly selection: number };
}

export type TerminalRecord = {
  readonly binding: BoundTerminal;
  readonly state: TerminalBindingState;
  readonly attempt: number;
  readonly reconnectFrom?: BoundTerminal;
} | { readonly binding: null; readonly state: "closed"; readonly attempt: number };

function inventoryMatches(runtime: RuntimeInfo, expected: SessionIdentity) {
  return runtime.session_id === expected.sessionId && (expected.operationId === null
    ? runtime.origin === "legacy"
    : runtime.origin === "managed" && runtime.operation_id === expected.operationId && Boolean(runtime.workspace_id));
}

function sameInventoryIdentity(left: InventoryIdentity, right: InventoryIdentity) {
  return left.agentPid === right.agentPid && sameSessionIdentity(left, right) && left.workspaceId === right.workspaceId;
}

function sameSessionIdentity(left: SessionIdentity, right: SessionIdentity) {
  return left.sessionId === right.sessionId && left.operationId === right.operationId &&
    left.historySourceId === right.historySourceId && left.provider === right.provider;
}

function inventoryConflicts(runtime: RuntimeInfo, expected: SessionIdentity, bound: TerminalHistoryScope | null) {
  return runtime.session_id !== expected.sessionId ||
    (runtime.operation_id != null && runtime.operation_id !== expected.operationId) ||
    (runtime.origin === "legacy" && expected.operationId !== null) ||
    (runtime.origin === "managed" && expected.operationId === null) ||
    (bound !== null && (!sameSessionIdentity(bound.identity, expected) ||
      runtime.runtime_id !== bound.terminal.target.runtime_id ||
      (runtime.pane_id !== undefined && runtime.pane_id !== bound.terminal.target.pane) ||
      (runtime.pane_pid !== null && runtime.pane_pid !== bound.terminal.target.pid) ||
      (runtime.workspace_id != null && runtime.workspace_id !== bound.identity.workspaceId)));
}

function matchesPane(runtime: RuntimeInfo, terminal: TerminalScope) {
  return runtime.runtime_id === terminal.target.runtime_id && runtime.pane_id === terminal.target.pane &&
    runtime.pane_pid === terminal.target.pid && !runtime.exited;
}

function observesPane(runtime: RuntimeInfo, bound: BoundTerminal) {
  return matchesPane(runtime, bound.terminal) &&
    (inventoryMatches(runtime, bound.identity) || missingCatalogMetadata(runtime, bound));
}

function missingCatalogMetadata(runtime: RuntimeInfo, bound: BoundTerminal) {
  return bound.identity.operationId !== null && bound.identity.workspaceId !== null &&
    runtime.origin === "unverified" && runtime.operation_id === null && runtime.workspace_id === null;
}

export function mountedTerminal(
  id: string,
  inventory: Inventory | null,
  expected: SessionIdentity | undefined,
  bound: BoundTerminal | null,
  closed: boolean,
  state: TerminalBindingState = "bound",
  reconnect = false,
  ready = true,
): MountedTerminal {
  if (closed || state === "changed") return { mode: "missing" };
  if (bound && expected && !sameSessionIdentity(bound.identity, expected)) return { mode: "missing" };
  const source = expected?.historySourceId ?? bound?.identity.historySourceId;
  if (inventory?.sourceId !== source) inventory = null;
  const runtime = inventory?.runtimes.find(entry => entry.runtime_id === id);
  const priorIdentity = expected ?? bound?.identity;
  if (priorIdentity && runtime && inventoryConflicts(runtime, priorIdentity, bound)) return { mode: "missing" };
  const sameAgent = inventory?.agent_pid === bound?.identity.agentPid;
  const exactExit = bound && sameAgent && runtime?.exited && runtime.pane_id === bound.terminal.target.pane &&
    (inventoryMatches(runtime, bound.identity) || missingCatalogMetadata(runtime, bound));
  if (bound && state === "view-closed") {
    const retained = { key: bound.mountKey, outputOnly: bound };
    if (exactExit) return { ...retained, mode: "completed" };
    if (inventory && runtime) {
      if (ready && expected && inventoryMatches(runtime, bound.identity) && matchesPane(runtime, bound.terminal)) {
        const reconnectIntent: TerminalAttachmentIntent = {
          mode: inventory.agent_pid === bound.identity.agentPid ? "live" : "rollover",
          identity: { ...bound.identity, agentPid: inventory.agent_pid }, runtime, reconnect: true,
        };
        return { ...retained, mode: "view-closed", reconnectIntent, ...(reconnect ? { intent: reconnectIntent } : {}) };
      }
    }
    return { ...retained, mode: "view-closed" };
  }
  if (bound && state === "completed") return { mode: "completed", key: bound.mountKey, outputOnly: bound };
  if (state === "ended") return { mode: "exited" };
  if (bound && (state === "draining" || (state === "bound" && exactExit))) {
    return !inventory || sameAgent
      ? { mode: "draining", key: bound.mountKey, outputOnly: bound }
      : { mode: "missing" };
  }
  if (bound && state === "bound" && (!runtime || runtime.exited || (!ready && sameAgent))) {
    return !inventory || sameAgent
      ? { mode: "observe", key: bound.mountKey, observation: bound,
        ...(!runtime || !observesPane(runtime, bound) ? { awaitingEvidence: true as const } : {}) }
      : { mode: "missing" };
  }
  if (inventory && !runtime) return { mode: "missing" };
  if (runtime?.exited) return { mode: "exited" };
  if (!ready) return { mode: inventory ? "pending" : "offline" };
  if (!expected) return { mode: inventory ? "pending" : "offline" };
  if (!inventory || !runtime) return bound ? { mode: "pending", key: bound.mountKey } : { mode: "offline" };
  if (!runtime.pane_id || !runtime.pane_pid) return { mode: "missing" };
  const verified = inventoryMatches(runtime, expected);
  const rollover = bound !== null && bound.identity.agentPid !== inventory.agent_pid;
  if (!verified) {
    if (bound && state === "bound" && !rollover && observesPane(runtime, bound)) {
      return { mode: "observe", key: bound.mountKey, observation: bound };
    }
    return { mode: "pending" };
  }
  const identity = {
    agentPid: inventory.agent_pid,
    sessionId: expected.sessionId,
    operationId: expected.operationId,
    workspaceId: runtime.workspace_id ?? bound?.identity.workspaceId ?? null,
    ...(expected.historySourceId ? { historySourceId: expected.historySourceId } : {}),
    ...(expected.provider !== undefined ? { provider: expected.provider } : {}),
  };
  const mode = rollover ? "rollover" : "live";
  return { mode, key: bound?.mountKey ?? `${id}:${identity.agentPid}`, intent: { mode, identity, runtime } };
}

type ObservationRetention = false | "same-pane" | "awaiting-history";

export function terminalPanel(
  views: SessionViews,
  id: string,
  inventory: Inventory | null,
  expected: SessionIdentity | undefined,
  record: TerminalRecord | undefined,
  closed: boolean,
  selection: number,
  ready = true,
  historyObserver?: W1HistoryIntent,
  retainObservation: ObservationRetention = false,
): MountedTerminal {
  if (closed || record?.state === "closed" || !views.open.includes(id)) return { mode: "missing" };
  const reconnectFrom = record?.reconnectFrom;
  const reconnect = reconnectFrom !== undefined && record?.attempt === selection && views.active === id;
  const current = reconnect ? record : cancelTerminalReconnect(record);
  let mounted = mountedTerminal(id, inventory, expected, current?.binding ?? null, false,
    current?.state === "closed" ? undefined : current?.state, reconnect, ready);
  if (reconnectFrom && reconnect && (record?.state === "bound" || record?.state === "proved") &&
      (mounted.mode === "rollover" || mounted.mode === "observe" || !mounted.key)) {
    mounted = { mode: "view-closed", key: reconnectFrom.mountKey };
  }
  if (reconnectFrom && reconnect && mounted.key) {
    const retained = mounted.mode === "draining" ? mounted.outputOnly : reconnectFrom;
    mounted = {
      ...mounted,
      reconnectFrom,
      ...(retained ? { outputOnly: retained } : {}),
      ...(mounted.intent ? { intent: { ...mounted.intent, reconnect: true } } : {}),
    };
  }
  if (retainObservation && mounted.observation) {
    return retainObservation === "awaiting-history" ? { ...mounted, awaitingEvidence: true } : mounted;
  }
  if (views.active === id) {
    return historyObserver && mounted.intent?.identity.historySourceId === historyObserver.historySourceId
      ? withObserverControl({ ...mounted, intent: { ...mounted.intent, historySelection: selection } }, current, selection) : mounted;
  }
  return mounted.outputOnly
    ? { mode: mounted.mode, key: mounted.outputOnly.mountKey, outputOnly: mounted.outputOnly } : { mode: "inactive" };
}

export function restoredTerminalPanel(
  views: SessionViews,
  tab: SavedTab,
  verified: ReturnType<typeof verifiedSavedTab>,
  record: TerminalRecord | undefined,
  selection: number,
  observedInventory = verified?.inventory ?? null,
  ready = true,
  retainObservation: ObservationRetention = false,
  historyRevision?: object,
): MountedTerminal {
  const id = tab.runtimeId;
  if (!views.open.includes(id)) return { mode: "inactive" };
  const bound = record?.binding;
  if (bound && (tab.sessionId !== bound.identity.sessionId || id !== bound.terminal.target.runtime_id ||
      (tab.provider !== undefined && tab.provider !== bound.identity.provider))) return { mode: "missing" };
  const exact = verified && tab.sessionId === verified.identity.sessionId && id === verified.runtime.runtime_id &&
    (!(bound?.identity.historySourceId || bound?.identity.provider !== undefined) ||
      sameSessionIdentity(verified.identity, bound.identity)) ? verified : undefined;
  if (!exact && !bound) return { mode: views.active === id ? "missing" : "inactive" };
  const mounted = terminalPanel(views, id, exact?.inventory ?? observedInventory, exact?.identity ?? bound?.identity,
    record, false, selection, ready && exact !== undefined, undefined, (!ready || !exact) && retainObservation);
  if (!mounted.intent) return mounted;
  const intent: TerminalAttachmentIntent = {
    ...mounted.intent, restoredSelection: selection, historyRevision,
    ...(exact?.labRestoration ? { labRestoration: true } : {}),
  };
  return withObserverControl({ ...mounted, intent }, record, selection);
}

function withObserverControl(mounted: MountedTerminal, record: TerminalRecord | undefined, selection: number): MountedTerminal {
  const intent = mounted.intent;
  const binding = record?.binding;
  return intent?.mode === "live" && !intent.reconnect && record?.state === "bound" &&
    binding && (binding.readOnly || binding.restoredControl) &&
    sameInventoryIdentity(intent.identity, binding.identity) && matchesPane(intent.runtime, binding.terminal)
    ? { ...mounted, observerControl: { binding, selection } } : mounted;
}

export function mountedObserverReadiness(binding: BoundTerminal, current: () => MountedTerminal, changed: (ready: boolean) => void) {
  let observed: { readonly selection: number; readonly historyRevision: object | undefined } | undefined;
  let ready = false;
  function setReady(next: boolean) {
    if (ready === next) return;
    ready = next;
    changed(next);
  }
  function refresh(mounted = current()) {
    const target = mounted.observerControl;
    const selection = target?.binding === binding ? target.selection : undefined;
    const historyRevision = mounted.intent?.historyRevision;
    if (observed?.selection !== selection || observed?.historyRevision !== historyRevision) {
      observed = selection === undefined ? undefined : { selection, historyRevision };
      setReady(false);
    }
    return observed;
  }
  return {
    refresh,
    clear() { observed = undefined; setReady(false); },
    capture() {
      const read = refresh();
      return () => { if (read && refresh() === read) setReady(true); };
    },
    isReady(mounted: MountedTerminal) {
      return ready && mounted.observerControl?.binding === binding && mounted.observerControl.selection === observed?.selection &&
        mounted.intent?.historyRevision === observed?.historyRevision;
    },
  };
}

export function beginRestoredControl(
  mounted: MountedTerminal,
  readiness: ReturnType<typeof mountedObserverReadiness> | undefined,
  mayRestore: boolean,
) {
  if (!mayRestore || !mounted.intent || !mounted.observerControl || !readiness?.isReady(mounted)) return;
  const { binding: observer, selection } = mounted.observerControl;
  return { observer, selection, runtime: mounted.intent.runtime, historyRevision: mounted.intent.historyRevision };
}

export type RestoredControl = NonNullable<ReturnType<typeof beginRestoredControl>>;

export function withRestoredControl(mounted: MountedTerminal, control: RestoredControl | undefined): MountedTerminal {
  if (!control || !mounted.intent) return mounted;
  const { intent } = mounted;
  const current = mounted.observerControl;
  if (!current || current.selection !== control.selection || intent.historyRevision !== control.historyRevision ||
      !sameRuntime(intent.runtime, control.runtime) ||
      (current.binding !== control.observer && current.binding.controlFromViewId !== control.observer.terminal.view_id)) {
    return { mode: "pending" };
  }
  return { ...mounted, intent: { ...intent, controlFrom: control.observer } };
}

export function mountedControlAttempt(
  request: RestoredControl,
  current: () => MountedTerminal,
  mayRestore: () => boolean,
  settled: (admitted: boolean) => void,
) {
  const deadline = performance.now() + 10_000;
  let pending = true;
  let cancelWait!: (result: false) => void;
  const cancelled = new Promise<false>(resolve => { cancelWait = resolve; });
  function finish(admitted: boolean) {
    if (!pending) return;
    pending = false;
    clearTimeout(timer);
    if (!admitted) cancelWait(false);
    settled(admitted);
  }
  const timer = setTimeout(() => finish(false), Math.max(0, Math.ceil(deadline - performance.now())));
  function check() {
    if (!pending) return false;
    const mounted = current();
    if (performance.now() >= deadline || !mayRestore() ||
        mounted.observerControl?.binding !== request.observer ||
        withRestoredControl(mounted, request).intent?.controlFrom !== request.observer) finish(false);
    return pending;
  }
  return {
    check,
    cancelled,
    cancel: () => finish(false),
    admit(commit: () => boolean) {
      if (!check()) return false;
      const admitted = commit();
      finish(admitted);
      return admitted;
    },
  };
}

export function beginTerminalReconnect(mounted: MountedTerminal, binding: BoundTerminal, attempt: number): TerminalRecord | undefined {
  if (explicitClosedReconnect(mounted) === binding) return { binding, state: "view-closed", attempt, reconnectFrom: binding };
}

export function cancelTerminalReconnect(record: TerminalRecord | undefined): TerminalRecord | undefined {
  if (record?.state !== "closed" && record?.reconnectFrom) {
    return { binding: record.reconnectFrom, state: "view-closed", attempt: record.attempt };
  }
  return record;
}

function localHistoryClaimsW1(row: SessionHistoryRow, binding: TerminalHistoryScope): boolean {
  return Boolean(binding.identity.historySourceId) && row.origin !== "enrolled_w1" &&
    (row.session_id === binding.identity.sessionId || row.runtime_id === binding.terminal.target.runtime_id);
}

function historyConflicts(row: SessionHistoryRow, binding: TerminalHistoryScope): boolean {
  const { identity, terminal } = binding;
  if (row.session_id !== identity.sessionId &&
      (row.runtime_id === terminal.target.runtime_id ||
        (identity.historySourceId && row.original_owner?.runtimes.some(runtime => runtime.runtime_id === terminal.target.runtime_id)))) {
    return true;
  }
  return row.session_id === identity.sessionId &&
    ((row.source_id !== null && row.source_id !== (identity.historySourceId ?? null)) ||
      (row.provider !== null && identity.provider != null && row.provider !== identity.provider) ||
      (row.runtime_id !== null && row.origin === "legacy_managed" && identity.operationId !== null) ||
      (identity.historySourceId !== undefined && row.original_owner !== null &&
        (row.original_owner.sourceId !== identity.historySourceId ||
          row.original_owner.runtimes.some(runtime => inventoryConflicts(runtime, identity, binding)))) ||
      (row.runtime_id !== null && row.runtime_id !== terminal.target.runtime_id) ||
      (row.operation_id !== null && row.operation_id !== identity.operationId) ||
      (row.workspace_id !== null && row.workspace_id !== identity.workspaceId));
}

export function matchesTerminalHistory(row: HistoryClaim, binding: TerminalHistoryScope): boolean {
  const { identity, terminal } = binding;
  return row.session_id === identity.sessionId && row.runtime_id === terminal.target.runtime_id &&
    row.operation_id === identity.operationId && row.workspace_id === identity.workspaceId &&
    row.source_id === (identity.historySourceId ?? null) &&
    (identity.provider === undefined || row.provider === identity.provider);
}

export function bindManagedHistoryProvider(binding: BoundTerminal, row: HistoryClaim, savedProvider: SavedTab["provider"]): boolean {
  if (row.origin !== "managed" || !savedProvider || row.provider !== savedProvider || !matchesTerminalHistory(row, binding)) return false;
  // Keep the binding object owned by the mounted stream when enriching its identity.
  binding.identity = { ...binding.identity, provider: savedProvider };
  binding.openedFromLocalHistory = true;
  return true;
}

export function managedHistoryProviderMismatch(row: SessionHistoryRow, binding: TerminalHistoryScope): boolean {
  const { provider } = binding.identity;
  return row.origin === "managed" && provider != null && row.provider !== provider &&
    matchesTerminalHistory({ ...row, provider }, binding);
}

function exactHistoryExit(row: SessionHistoryRow, binding: TerminalHistoryScope): boolean {
  return row.observation === "confirmed_exited" && matchesTerminalHistory(row, binding);
}

export function terminalHistoryRow<Row extends SessionHistoryRow>(
  binding: TerminalHistoryScope,
  rows: ReadonlyMap<string, Row> | readonly Row[],
  retainProviderMismatch = false,
): Row | undefined {
  let matching: Row | undefined;
  let exit: Row | undefined;
  let providerMismatch: Row | undefined;
  for (const row of rows.values()) {
    if (localHistoryClaimsW1(row, binding) || historyConflicts(row, binding)) {
      if (!retainProviderMismatch || !managedHistoryProviderMismatch(row, binding)) return row;
      providerMismatch = row;
      continue;
    }
    if (row.session_id === binding.identity.sessionId) {
      matching = row;
      if (exactHistoryExit(row, binding)) exit = row;
    }
  }
  return providerMismatch ?? exit ?? matching;
}

export function refreshTerminalRecord(record: TerminalRecord, inventory: Inventory | null, history?: SessionHistoryRow): TerminalRecord {
  if (!record.binding) return record;
  const { binding, reconnectFrom } = record;
  const { identity } = binding;
  if (history && (localHistoryClaimsW1(history, binding) || historyConflicts(history, binding))) {
    return { binding: reconnectFrom ?? binding, state: "changed", attempt: record.attempt };
  }
  if (inventory?.sourceId !== binding.identity.historySourceId) inventory = null;
  const row = inventory?.runtimes.find(runtime => runtime.runtime_id === binding.terminal.target.runtime_id);
  if (reconnectFrom && row && inventoryConflicts(row, binding.identity, binding)) {
    return { binding: reconnectFrom, state: "changed", attempt: record.attempt };
  }
  if (reconnectFrom && (!row || !inventoryMatches(row, binding.identity) ||
      (record.state === "proved" && (row.exited || inventory?.agent_pid !== binding.identity.agentPid)))) {
    const retained = { binding: reconnectFrom, state: "view-closed" as const, attempt: record.attempt };
    return history ? refreshTerminalRecord(retained, inventory, history) : retained;
  }
  let state = inventory ? inventoryBindingState(binding, record.state, inventory) : record.state;
  if (history && exactHistoryExit(history, binding)) {
    if (reconnectFrom) {
      return refreshTerminalRecord({ binding: reconnectFrom, state: "view-closed", attempt: record.attempt }, inventory, history);
    }
    if (state === "view-closed") state = "completed";
    if (state === "retired" || state === "proved") state = "ended";
    if (state === "bound" && (!inventory || (inventory.agent_pid === identity.agentPid &&
        (!row || !inventoryConflicts(row, identity, binding))))) state = "draining";
  }
  if (state === record.state) return record;
  return state === "draining" ? { ...record, state } : { binding, state, attempt: record.attempt };
}

export function confirmTerminalStop(record: TerminalRecord, binding: BoundTerminal, operation: StopIdentity): TerminalRecord {
  if (record.binding !== binding || binding.identity.historySourceId ||
      operation.session_id !== binding.identity.sessionId || operation.runtime_id !== binding.terminal.target.runtime_id) return record;
  if (record.state === "bound") return { ...record, state: "draining" };
  if (record.state === "view-closed") return { ...record, state: "completed" };
  return record;
}

export function updateTerminalRecord(
  record: TerminalRecord | undefined,
  mounted: MountedTerminal,
  binding: BoundTerminal,
  state: TerminalBindingState | "rendered",
  previous: BoundTerminal | null,
  attempt: number,
  selection: number,
): TerminalRecord | undefined {
  if ((record?.binding ?? null) !== previous || (record?.attempt ?? 0) !== attempt ||
      record?.state === "closed" || record?.state === "changed" || record?.state === "ended" || record?.state === "completed") return;
  const reconnectFrom = record?.reconnectFrom;
  if (reconnectFrom && attempt !== selection) return;
  if (state === "bound" || state === "proved") {
    const intent = mounted.intent;
    if (!intent || !sameInventoryIdentity(intent.identity, binding.identity) || !matchesPane(intent.runtime, binding.terminal)) return;
    if (binding.restoredControl && (record?.state !== "bound" || mounted.observerControl?.binding !== previous ||
        mounted.observerControl?.selection !== selection || binding.controlFromViewId !== previous?.terminal.view_id)) return;
    return { binding, state, attempt, ...(reconnectFrom ? { reconnectFrom } : {}) };
  }
  if (state === "rendered") {
    if (record?.binding !== binding || !reconnectFrom || mounted.reconnectFrom !== reconnectFrom) return;
    return { binding, state: record.state, attempt };
  }
  if (reconnectFrom && (state === "retired" || state === "view-closed" || state === "ended")) return cancelTerminalReconnect(record);
  if ((state === "view-closed" || state === "completed") && record?.binding !== binding) return;
  return { binding, state, attempt };
}

export function inventoryBindingState(
  previous: BoundTerminal,
  state: TerminalBindingState,
  inventory: Inventory,
): TerminalBindingState {
  const id = previous.terminal.target.runtime_id;
  const next = mountedTerminal(id, inventory, previous.identity, previous, false, state);
  if (next.mode === "draining") return "draining";
  const row = inventory.runtimes.find(entry => entry.runtime_id === id);
  if (row && inventoryConflicts(row, previous.identity, previous)) return "changed";
  if (state === "bound" && inventory.agent_pid !== previous.identity.agentPid && next.mode !== "rollover") return "changed";
  if (state === "view-closed") {
    if (next.mode === "completed") return "completed";
    if (next.mode === "missing") return "changed";
    return state;
  }
  if (state !== "draining" && state !== "completed") return state;
  if (next.mode === "completed") return state;
  return inventory.agent_pid !== previous.identity.agentPid ? "changed" : "ended";
}

export function requiresTerminalReopen(state: TerminalBindingState | "closed" | undefined) {
  return state === "retired" || state === "view-closed";
}

export function explicitClosedReconnect(mounted: MountedTerminal) {
  return mounted.reconnectIntent && !mounted.intent ? mounted.outputOnly : undefined;
}

type ExplicitOpenDecision = "blocked" | "settled-history" | "acknowledged-history" | "inventory" | LocalCreate;

export function explicitTerminalOpen(
  status: CreateStatus | null,
  runtime: RuntimeInfo,
  exposure: CreateExposure | undefined,
  bound: BoundTerminal | null,
  state: TerminalBindingState | undefined,
  verifiedHistory?: SessionHistoryRow,
  agentPid?: number,
): { decision: ExplicitOpenDecision; retry: boolean } {
  let decision: ExplicitOpenDecision = "blocked";
  if (state !== "changed" && (!bound || (!inventoryConflicts(runtime, bound.identity, bound) &&
      (runtime.exited || matchesPane(runtime, bound.terminal))))) {
    if (!verifiedHistory || (matchesHistoryRuntime(verifiedHistory, runtime) &&
        (!bound || verifiedHistory.origin !== "managed" || matchesTerminalHistory(verifiedHistory, bound)))) {
      decision = verifiedHistory && !exposure ? "inventory" : inventoryOpen(status, runtime, exposure, "user");
      if (typeof decision === "object" && verifiedHistory?.origin === "managed") {
        if (decision.profile !== verifiedHistory.provider) return { decision: "blocked", retry: false };
        if (decision.presented) {
          if (status?.operations.length !== 1 || decision.reference !== exposure?.reference ||
              decision.workspace_id !== verifiedHistory.workspace_id ||
              decision.disposition.result !== "launched" || decision.disposition.current !== "live") {
            return { decision: "blocked", retry: false };
          }
          decision = "acknowledged-history";
        }
      }
      if (decision === "blocked" && verifiedHistory?.origin === "managed" && verifiedHistory.provider &&
          (!status || (status.issue && !status.operations.length)) &&
          exposure && exposure.state !== "unresolved" && exposure.runtimeId === runtime.runtime_id &&
          exposure.sessionId === runtime.session_id && exposure.operationId === runtime.operation_id &&
          (!bound || (requiresTerminalReopen(state) && !bound.identity.historySourceId && bound.identity.agentPid === agentPid))) {
        decision = "settled-history";
      }
    }
  }
  return { decision, retry: decision !== "blocked" && requiresTerminalReopen(state) && !runtime.exited };
}

export function desiredTerminalMode(
  intent: TerminalAttachmentIntent | undefined,
  active: AttachmentMode | undefined,
  mayRestore: boolean,
): AttachmentMode | undefined {
  if (!intent) return;
  if (intent.controlFrom) return mayRestore ? "ordinary" : undefined;
  if (intent.restoredSelection !== undefined || intent.identity.historySourceId) return "observer";
  return intent.mode === "live" && (mayRestore || (active === "ordinary" && !intent.reconnect)) ? "ordinary" : "observer";
}

export interface ActiveTerminalEffect {
  readonly mode: AttachmentMode;
  readonly agent: number;
  binding?: BoundTerminal;
}

export function mountedTerminalEffect(
  mounted: MountedTerminal,
  active: ActiveTerminalEffect | undefined,
  mayRestore: boolean,
): { mode: AttachmentMode | undefined; agent: number | undefined } {
  if (mounted.intent) return {
    mode: active?.mode === "ordinary" && active.binding?.restoredControl && mounted.observerControl?.binding === active.binding
      ? "ordinary" : desiredTerminalMode(mounted.intent, active?.mode, mayRestore),
    agent: mounted.intent.identity.agentPid,
  };
  if (mounted.outputOnly || (active?.binding &&
      mounted.observation === active.binding)) return { mode: active?.mode, agent: active?.agent };
  return { mode: undefined, agent: undefined };
}

export function mountedTerminalEntry(
  mounted: MountedTerminal,
  retained: BoundTerminal | undefined,
  mayRestore: boolean,
): AttachmentMode | undefined {
  if (retained && (mounted.reconnectFrom !== retained || !mounted.intent?.reconnect)) return;
  return desiredTerminalMode(mounted.intent, undefined, mayRestore);
}

export function terminalProofOnly(mounted: MountedTerminal, mode: AttachmentMode, mayRestore: boolean): boolean {
  return mode === "observer" && mounted.intent?.mode === "rollover" && mounted.intent.restoredSelection === undefined &&
    !mounted.intent.identity.historySourceId && mayRestore;
}

export function acceptMountedRenderer(
  mounted: MountedTerminal,
  binding: BoundTerminal,
  mode: AttachmentMode,
  mayRestore: boolean,
  retained: BoundTerminal | undefined,
  currentRetained: BoundTerminal | undefined,
  commit: () => boolean,
) {
  if (terminalStreamAccess(mounted, binding, mode, mayRestore) === "stale" || retained !== currentRetained) return false;
  if (retained && mounted.reconnectFrom !== retained) return false;
  return !mounted.reconnectFrom || commit();
}

export class TerminalAttachmentIdentityError extends Error {
  readonly replacement: boolean;

  constructor(replacement: boolean) {
    super("Terminal attachment identity changed");
    this.replacement = replacement;
  }
}

type AttachmentClient = Pick<typeof localClient, "attach" | "detach" | "inventory"> &
  Partial<Pick<typeof localClient, "history" | "terminalStatus" | "retainObserverForConfirmation">>;

export async function attachCurrentTerminal(
  runtimeId: string,
  previous: BoundTerminal | null,
  mode: AttachmentMode,
  current: () => TerminalAttachmentIntent | undefined,
  mayRestore: () => boolean,
  active: () => boolean,
  detached: Promise<void>,
  client: AttachmentClient,
  cancelled?: Promise<false>,
) {
  const admissible = () => {
    const intent = current();
    if (!active() || !intent || intent.historyAdmission?.current() === false || desiredTerminalMode(intent, undefined, mayRestore()) !== mode ||
        intent.runtime.runtime_id !== runtimeId ||
        (mode === "observer" && !previous && intent.restoredSelection === undefined && !intent.identity.historySourceId) ||
        (intent.controlFrom && intent.controlFrom !== previous)) return;
    if (previous) {
      const prior = previous.identity;
      const expected = intent.historyAdmission && prior.provider === undefined && intent.identity.provider !== undefined
        ? { ...prior, provider: intent.identity.provider } : prior;
      if (!sameSessionIdentity(expected, intent.identity) || expected.workspaceId !== intent.identity.workspaceId ||
          !matchesPane(intent.runtime, previous.terminal) ||
          (intent.mode === "rollover"
            ? mode !== "observer" || expected.agentPid === intent.identity.agentPid || !inventoryMatches(intent.runtime, expected)
            : expected.agentPid !== intent.identity.agentPid)) return;
    }
    return intent;
  };
  const entry = current();
  if (await (cancelled ? Promise.race([detached, cancelled]) : detached) === false) return;
  const intent = admissible();
  if (!intent || !entry || intent.identity.provider !== entry.identity.provider || intent.labRestoration !== entry.labRestoration ||
      intent.historyRevision !== entry.historyRevision ||
      intent.historyAdmission !== entry.historyAdmission || intent.restoredSelection !== entry.restoredSelection ||
      intent.historySelection !== entry.historySelection) return;
  const { identity } = intent;
  const stillCurrent = () => {
    const latest = admissible();
    return latest && latest.mode === intent.mode && latest.reconnect === intent.reconnect &&
      latest.restoredSelection === intent.restoredSelection && latest.labRestoration === intent.labRestoration && latest.controlFrom === intent.controlFrom &&
      latest.historySelection === intent.historySelection && latest.historyAdmission === intent.historyAdmission &&
      latest.historyRevision === intent.historyRevision &&
      sameInventoryIdentity(identity, latest.identity) &&
      sameRuntime(latest.runtime, intent.runtime) ? latest : undefined;
  };
  let options: TerminalAttachOptions | undefined;
  if (mode === "observer") {
    options = {
      observer: true,
      ...(identity.historySourceId ? { historyTarget: { session_id: identity.sessionId } } : {}),
    };
  } else if (intent.controlFrom) {
    const { terminal, identity: observer } = intent.controlFrom;
    options = { observerUpgrade: {
      restoration: { previous: terminal, agent_pid: observer.agentPid,
        session_id: observer.sessionId, operation_id: observer.operationId },
      owner: observer.historySourceId ? { kind: "history", source_id: observer.historySourceId } : { kind: "local" },
    } };
  } else if (previous) {
    options = { restoration: { previous: previous.terminal, agent_pid: identity.agentPid,
      session_id: identity.sessionId, operation_id: identity.operationId } };
  }
  const attaching = client.attach(runtimeId, options).catch((error: unknown) => {
    if (stillCurrent()) throw error;
  });
  const discard = async (attachment: Awaited<typeof attaching>) => {
    if (attachment && attachment.view_id !== previous?.terminal.view_id) {
      await client.detach(attachment.view_id).catch(() => undefined);
    }
  };
  const attachment = await (cancelled ? Promise.race([attaching, cancelled]) : attaching);
  if (attachment === false) {
    void attaching.then(discard, () => undefined);
    return;
  }
  if (!attachment) return;
  const terminal = attachment.status.terminal;
  const rollover = intent.mode === "rollover";
  const sameTarget = !previous || sameTerminal({ ...previous.terminal, view_id: terminal.view_id,
    agent_epoch: terminal.agent_epoch }, terminal);
  const matchesAttempt = attachment.view_id === terminal.view_id && (!previous ||
    (terminal.view_id !== previous.terminal.view_id && rollover === (terminal.agent_epoch !== previous.terminal.agent_epoch)));
  const proofMatches = matchesPane(intent.runtime, terminal) && sameTarget && matchesAttempt;
  const restored = intent.restoredSelection !== undefined || intent.controlFrom !== undefined;
  const needsFreshInventory = rollover || intent.reconnect || restored;
  const { historySourceId, workspaceId, provider } = identity;
  const managedHistoryRestore = restored && !intent.labRestoration && !historySourceId && provider !== undefined;
  const checkManagedHistory = async () => {
    const rows = await client.history?.().catch(() => null);
    const claims = rows?.filter(row => row.session_id === identity.sessionId || row.runtime_id === runtimeId);
    const row = claims?.[0];
    return claims?.length === 1 && row?.origin === "managed" && row.observation === "running" &&
      matchesTerminalHistory(row, { identity, terminal });
  };
  const ownerInventory = historySourceId && workspaceId && provider !== undefined
    ? async () => {
      const rows = await client.history?.().catch(() => null);
      if (!rows) return null;
      const expected = { ...identity, historySourceId, workspaceId, runtimeId, provider };
      const inventory = w1HistoryInventory(terminalHistoryRow({ identity, terminal }, rows), expected);
      if (!inventory) return null;
      for (const row of rows) {
        if (row.session_id !== identity.sessionId) continue;
        const owner = w1HistoryInventory(row, expected);
        if (!owner || owner.agent_pid !== identity.agentPid || !sameRuntime(owner.runtimes[0]!, intent.runtime)) return null;
      }
      return inventory;
    } : undefined;
  const proof = needsFreshInventory && proofMatches && stillCurrent() ? Promise.all([
    identity.historySourceId ? ownerInventory?.() ?? null : client.inventory().catch(() => null),
    restored ? client.terminalStatus?.(attachment.view_id).catch(() => null) : null,
    managedHistoryRestore ? checkManagedHistory() : true,
  ] as const) : null;
  const proofResult = proof && await (cancelled ? Promise.race([proof, cancelled]) : proof);
  const [fresh, checkedStatus, exactHistory] = proofResult || ([null, null, !managedHistoryRestore] as const);
  const freshRow = fresh?.runtimes.find(runtime => runtime.runtime_id === runtimeId);
  const corroborated = !needsFreshInventory || (fresh !== null && fresh.agent_pid === identity.agentPid &&
    fresh.sourceId === identity.historySourceId && freshRow !== undefined && sameRuntime(freshRow, intent.runtime));
  const exactScope = !restored || (checkedStatus && sameTerminal(terminal, checkedStatus.terminal));
  const latest = stillCurrent();
  if (!latest || !proofMatches || !corroborated || !exactScope || !exactHistory) {
    await discard(attachment);
    if (latest && stillCurrent()) {
      if (!proofMatches) throw new TerminalAttachmentIdentityError(!sameTarget);
      if (fresh?.agent_pid === identity.agentPid && freshRow && inventoryConflicts(freshRow, identity, previous)) {
        throw new TerminalAttachmentIdentityError(true);
      }
    }
    return;
  }
  const binding: BoundTerminal = {
    identity, terminal, mountKey: previous?.mountKey ?? `${runtimeId}:${identity.agentPid}`,
    ...(intent.historyAdmission || previous?.openedFromLocalHistory ? { openedFromLocalHistory: true as const } : {}),
    ...(mode === "observer" && (restored || identity.historySourceId) ? { readOnly: true as const } : {}),
    ...(intent.controlFrom ? { restoredControl: true as const, controlFromViewId: intent.controlFrom.terminal.view_id } : {}),
    ...(ownerInventory ? { ownerInventory } : {}),
  };
  return { attachment, runtime: intent.runtime, binding, historyAdmission: intent.historyAdmission, isCurrent: () => {
    const latest = stillCurrent();
    return latest !== undefined && matchesPane(latest.runtime, terminal);
  } };
}

export async function adoptCurrentTerminal(
  runtimeId: string,
  previous: BoundTerminal | null,
  mode: AttachmentMode,
  current: (binding: BoundTerminal | null) => MountedTerminal,
  mayRestore: () => boolean,
  scope: TerminalViewScope,
  accept: (binding: BoundTerminal) => boolean,
  detached: Promise<void>,
  client: AttachmentClient,
  cancelled?: Promise<false>,
) {
  scope.setInputEligible(false);
  const candidate = await attachCurrentTerminal(runtimeId, previous, mode, () => current(previous).intent,
    mayRestore, () => scope.active, detached, client, cancelled);
  if (!candidate) return;
  const { binding } = candidate;
  const { terminal } = binding;
  if (!candidate.isCurrent() || !scope.bind(terminal.view_id)) {
    await client.detach(terminal.view_id).catch(() => undefined);
    return;
  }
  if (!accept(binding)) {
    scope.retire();
    return;
  }
  if (binding.readOnly) candidate.historyAdmission?.complete();
  if (binding.restoredControl && previous && scope.owns(terminal.view_id)) {
    client.retainObserverForConfirmation?.(previous.terminal.view_id, terminal.view_id);
  }
  return candidate;
}

const terminalDrainTimeout = 10_000;
const terminalDrainFrames = 17;

interface ConfirmationRecovery {
  readonly error: unknown;
  readonly deadline: number;
  readonly proof: Promise<{ readonly observing: boolean; readonly original: RuntimeInfo | undefined } | undefined>;
  continueEofDeadline(): void;
}

interface MountedConfirmation {
  readonly pending: boolean;
  readonly confirmed: boolean;
  readonly armed: boolean;
  readonly refused: boolean;
  readonly recovery: ConfirmationRecovery | undefined;
  readonly settled: Promise<void>;
  readonly draining: Promise<true>;
  acknowledgeRestoredGrid(): void;
  loseControl(): void;
  corroborateOwner(): void;
  resumeObservation(): void;
  updateEligibility(access: StreamAccess): void;
  stop(): void;
}

function corroborateTerminalDrain(binding: BoundTerminal, inventory: Inventory | null) {
  if (!inventory || inventory.sourceId !== binding.identity.historySourceId) return;
  const { identity, terminal: { target } } = binding;
  const row = inventory.runtimes.find(runtime => runtime.runtime_id === target.runtime_id);
  if (inventory.agent_pid !== identity.agentPid || (row && inventoryConflicts(row, identity, binding))) return "changed";
  if (row && ((inventoryMatches(row, identity) && row.workspace_id === identity.workspaceId &&
      row.operation_id === identity.operationId) || (row.exited && missingCatalogMetadata(row, binding))) &&
      row.pane_id === target.pane &&
      (row.pane_pid === target.pid || (row.exited && row.pane_pid === null))) return row;
}

export function makeRefusedWriterReconnect(
  scope: TerminalViewScope,
  current: (binding: BoundTerminal) => MountedTerminal,
  mayRestore: () => boolean,
  reconnect: (binding: BoundTerminal) => boolean,
  client: Pick<typeof localClient, "inventory">,
) {
  let probing = false;
  return async (binding: BoundTerminal, confirmation: MountedConfirmation): Promise<boolean> => {
    const { terminal, identity } = binding;
    const currentIntent = () => {
      if (binding.readOnly || !scope.owns(terminal.view_id) || !confirmation.refused || confirmation.recovery || !mayRestore()) return;
      const intent = current(binding).intent;
      if (intent?.mode === "live" && !intent.reconnect && sameInventoryIdentity(intent.identity, identity) &&
          matchesPane(intent.runtime, terminal) && inventoryMatches(intent.runtime, identity) &&
          intent.runtime.workspace_id === identity.workspaceId && intent.runtime.operation_id === identity.operationId) return intent;
    };
    if (probing) return false;
    const intent = currentIntent();
    if (!intent) return false;
    probing = true;
    try {
      // @security: Retiring a refused reader requires fresh native inventory for its exact live binding.
      const fresh = await client.inventory().catch(() => null);
      const latest = currentIntent();
      if (!latest || !sameRuntime(latest.runtime, intent.runtime) || fresh?.agent_pid !== identity.agentPid) return false;
      const row = fresh.runtimes.find(runtime => runtime.runtime_id === terminal.target.runtime_id);
      return row !== undefined && sameRuntime(row, latest.runtime) && reconnect(binding);
    } finally {
      probing = false;
    }
  };
}

export function confirmMountedWriter(
  candidate: { readonly binding: BoundTerminal; readonly runtime: RuntimeInfo;
    readonly historyAdmission?: TerminalAttachmentIntent["historyAdmission"] },
  mode: AttachmentMode,
  current: () => MountedTerminal,
  mayRestore: () => boolean,
  stream: Pick<MountedStream, "scope" | "access" | "revokeMutations" | "identityChanged">,
  recovering: () => void,
  client: Pick<typeof localClient, "confirmWriter" | "inventory" | "terminalStatus">,
  admit?: () => boolean,
): MountedConfirmation {
  const { scope } = stream;
  const { binding, runtime, historyAdmission } = candidate;
  const { terminal, identity } = binding;
  const initialIntent = current().intent;
  const restored = initialIntent?.controlFrom;
  let confirmed = false;
  let historyWriterLost = false;
  const historyCurrent = (intent: TerminalAttachmentIntent | undefined) =>
    !historyAdmission || (intent?.historyAdmission === historyAdmission && historyAdmission.current());
  const canConfirm = () => {
    const mounted = current();
    const { intent } = mounted;
    return !lost && !historyWriterLost && mode === "ordinary" && !binding.readOnly && scope.owns(terminal.view_id) && stream.access() === "attached" &&
      mayRestore() && intent?.mode === "live" &&
      (confirmed || historyCurrent(intent)) &&
      (confirmed || intent.historyRevision === initialIntent?.historyRevision) &&
      (confirmed && binding.restoredControl ? mounted.observerControl?.binding === binding :
        intent.controlFrom === restored && (intent.restoredSelection === undefined || restored !== undefined) &&
        intent.restoredSelection === initialIntent?.restoredSelection) &&
      sameInventoryIdentity(intent.identity, binding.identity) && sameRuntime(intent.runtime, runtime) &&
      matchesPane(intent.runtime, terminal);
  };
  let pending = false;
  let started = false;
  let settled = Promise.resolve();
  let armed = false;
  let lost = false;
  let refused = false;
  let recovery: ConfirmationRecovery | undefined;
  let timer: ReturnType<typeof setTimeout> | undefined;
  let evidenceTimer: ReturnType<typeof setTimeout> | undefined;
  let readDeadlineTimer: ReturnType<typeof setTimeout> | undefined;
  let evidenceDeadline: number | undefined;
  let beginDrain!: (draining: true) => void;
  const draining = new Promise<true>(resolve => { beginDrain = resolve; });
  function resetEvidenceTimer() {
    clearTimeout(evidenceTimer);
    evidenceTimer = undefined;
    evidenceDeadline = undefined;
  }
  function armReadDeadline() {
    if (readDeadlineTimer !== undefined) return;
    clearTimeout(timer);
    if (evidenceTimer !== undefined && evidenceDeadline !== undefined && evidenceDeadline <= (recovery?.deadline ?? Infinity)) {
      readDeadlineTimer = evidenceTimer;
      evidenceTimer = undefined;
      evidenceDeadline = undefined;
      return;
    }
    const deadline = Math.min(recovery?.deadline ?? Infinity, performance.now() + terminalDrainTimeout);
    readDeadlineTimer = setTimeout(() => scope.retire(), Math.max(0, Math.ceil(deadline - performance.now())));
  }
  function reportReadOnlyConfirmation(access: StreamAccess) {
    if (access !== "retaining") {
      if (access !== "observing") armReadDeadline();
      resetEvidenceTimer();
    }
    recovering();
  }
  function updateEligibility(access: StreamAccess) {
    if (binding.openedFromLocalHistory && !confirmed && access !== "attached") historyWriterLost = true;
    if (access === "draining") {
      armReadDeadline();
      beginDrain(true);
    }
    if (access === "retaining" && readDeadlineTimer === undefined) {
      if (evidenceTimer === undefined) {
        evidenceDeadline = performance.now() + terminalDrainTimeout;
        evidenceTimer = setTimeout(() => {
          const currentAccess = stream.access();
          if (readDeadlineTimer === undefined && (currentAccess === "observing" || currentAccess === "attached")) {
            resetEvidenceTimer();
            return;
          }
          scope.retire();
        }, terminalDrainTimeout);
      }
    } else {
      resetEvidenceTimer();
    }
    if (access !== "attached") armed = false;
    else if (!armed && confirmed && canConfirm()) {
      // @invariant: Rearming invalidates parked reads and requires a subsequent native writer sample.
      scope.setInputEligible(true);
      armed = true;
    }
  }
  async function confirm() {
    try {
      await client.confirmWriter(terminal, {
        agent_pid: identity.agentPid, session_id: identity.sessionId,
        operation_id: identity.operationId, workspace_id: identity.workspaceId,
      });
    } catch (error) {
      if (!scope.owns(terminal.view_id)) return;
      const access = updateMountedStream(stream, confirmation);
      if (access === "stale") return;
      // @security: This candidate stays disarmed even if inventory enrichment or a writable sample returns.
      refused = true;
      scope.setInputEligible(false);
      stream.revokeMutations();
      // The adopted History View already has read custody and its native stream checks the terminal scope.
      if (access === "draining" || binding.openedFromLocalHistory) {
        reportReadOnlyConfirmation(access);
        return;
      }
      if (restored || access === "retaining") {
        if (access === "attached") scope.retire({ error });
        return;
      }
      const hasMountedObservation = () => current().observation === binding;
      const wasObserving = hasMountedObservation();
      const deadline = performance.now() + terminalDrainTimeout;
      const active = () => {
        if (!scope.owns(terminal.view_id)) return false;
        const access = updateMountedStream(stream, confirmation);
        if (access === "stale" || access === "draining") return false;
        if (performance.now() < deadline) return true;
        scope.retire({ error });
        return false;
      };
      const armDeadline = () => {
        timer = setTimeout(() => { scope.retire({ error }); }, Math.max(0, Math.ceil(deadline - performance.now())));
      };
      async function classify() {
        const inventory = await client.inventory().catch(() => null);
        if (!active()) return;
        const row = inventory?.runtimes.find(row => row.runtime_id === terminal.target.runtime_id);
        const original = corroborateTerminalDrain(binding, inventory);
        if (original === "changed" || (row && !row.exited && !matchesPane(row, terminal))) {
          stream.identityChanged();
        } else {
          const degraded = row?.origin === "unverified" && identity.operationId !== null && identity.workspaceId !== null;
          const canObserve = stream.access() !== "draining" &&
            (inventory === null || Boolean(row && !row.exited && (degraded || original))) &&
            (degraded || wasObserving || hasMountedObservation());
          if (canObserve) {
            const status = await client.terminalStatus(terminal.view_id).catch(() => null);
            if (!active()) return;
            if (status && !sameTerminal(terminal, status.terminal)) {
              stream.identityChanged();
              scope.retire({ error });
              return;
            }
            if (status && stream.access() !== "draining") {
              clearTimeout(timer);
              return { observing: true, original };
            }
          }
          // @contract: A failed live status probe still permits the separately corroborated EOF path.
          if (original) return { observing: false, original };
        }
        scope.retire({ error });
      }
      armDeadline();
      recovery = { error, deadline, proof: classify(), continueEofDeadline: armDeadline };
      recovering();
      return;
    } finally {
      pending = false;
    }
    if (!scope.owns(terminal.view_id)) return;
    const access = updateMountedStream(stream, confirmation);
    if (access === "stale" || access === "draining") return;
    if (historyWriterLost || !historyCurrent(current().intent)) {
      // A late native grant cannot arm a History writer whose admission has lapsed.
      refused = true;
      reportReadOnlyConfirmation(access);
      return;
    }
    if (admit && (!canConfirm() || !admit())) {
      scope.retire();
      return;
    }
    historyAdmission?.complete();
    confirmed = true;
    updateEligibility(access);
  }
  function startConfirmation() {
    if (started || mode !== "ordinary") return;
    if (candidate.historyAdmission?.current() === false) {
      updateMountedStream(stream, confirmation);
      return;
    }
    if (!canConfirm()) return;
    started = pending = true;
    settled = confirm();
  }
  const confirmation: MountedConfirmation = {
    draining,
    get pending() { return pending; },
    get confirmed() { return confirmed; },
    get armed() { return armed; },
    get refused() { return refused; },
    get recovery() { return recovery; },
    get settled() { return settled; },
    acknowledgeRestoredGrid: startConfirmation,
    loseControl() {
      if (!binding.restoredControl || lost) return;
      lost = true;
      armed = false;
      scope.setInputEligible(false);
      stream.revokeMutations();
    },
    resumeObservation() {
      clearTimeout(timer);
      recovery = undefined;
    },
    updateEligibility,
    corroborateOwner() {
      if (binding.identity.historySourceId && stream.access() === "retaining") {
        resetEvidenceTimer();
        updateEligibility("retaining");
      }
    },
    stop() {
      clearTimeout(timer);
      resetEvidenceTimer();
      clearTimeout(readDeadlineTimer);
    },
  };
  if (!restored) startConfirmation();
  return confirmation;
}

type StreamAccess = "attached" | "observing" | "retaining" | "draining" | "stale";

export function terminalStreamAccess(
  mounted: MountedTerminal,
  binding: BoundTerminal,
  attached: AttachmentMode,
  mayRestore: boolean,
): StreamAccess {
  if (mounted.mode === "draining" && mounted.outputOnly === binding) return "draining";
  if (mounted.observation === binding) return mounted.awaitingEvidence ? "retaining" : "observing";
  if (mounted.intent && (!mounted.outputOnly || mounted.reconnectFrom === mounted.outputOnly) &&
      sameInventoryIdentity(mounted.intent.identity, binding.identity) &&
      matchesPane(mounted.intent.runtime, binding.terminal) &&
      (desiredTerminalMode(mounted.intent, attached, mayRestore) === attached ||
        (attached === "ordinary" && binding.restoredControl && mounted.observerControl?.binding === binding))) return "attached";
  return "stale";
}

interface MountedStream {
  readonly binding: BoundTerminal;
  readonly scope: TerminalViewScope;
  readonly routing: OrderedGeometry;
  readonly sink: Parameters<OrderedGeometry["consume"]>[1];
  readonly confirmation: MountedConfirmation;
  readonly observerReadiness?: ReturnType<typeof mountedObserverReadiness>;
  readonly waitForWriterAdmission?: boolean;
  readonly admissionCancelled?: Promise<false> | undefined;
  inventory(): Promise<Inventory>;
  access(): ReturnType<typeof terminalStreamAccess>;
  acceptRenderer(): boolean;
  acknowledgeInitialGrid(status: TerminalStatus): Promise<void>;
  revokeMutations(): void;
  read(view: string): Promise<Chunk>;
  consume(view: string, chunk: Chunk, render: () => Promise<void>): Promise<boolean>;
  rendered(chunk: Chunk): void;
  eof(state: "view-closed" | "completed"): void;
  closed(): void;
  identityChanged(): void;
}

export function updateMountedStream(
  stream: Pick<MountedStream, "scope" | "access" | "revokeMutations">,
  confirmation?: MountedConfirmation,
) {
  const access = stream.access();
  if (access !== "attached") {
    stream.scope.setInputEligible(false);
    stream.revokeMutations();
    if (access === "stale") stream.scope.retire();
  }
  confirmation?.updateEligibility(access);
  return access;
}

export async function acknowledgeInitialTerminalGrid(status: TerminalStatus, rendererId: string, focused: boolean) {
  const { terminal, epoch, committed } = status;
  const reply = await invoke<GeometryEvent>("terminal_acknowledge_grid", {
    viewId: terminal.view_id,
    acknowledgement: { renderer_id: rendererId, epoch, revision: committed.revision, size: committed.size, focused },
  });
  const checked = parseTerminalStatus(reply.status);
  if (!sameTerminal(terminal, checked.terminal) || checked.epoch?.agent !== epoch?.agent || checked.epoch?.owner !== epoch?.owner ||
      checked.committed.revision !== committed.revision || checked.committed.intent?.id !== committed.intent?.id ||
      checked.committed.intent?.epoch.agent !== committed.intent?.epoch.agent ||
      checked.committed.intent?.epoch.owner !== committed.intent?.epoch.owner ||
      !sameSize(committed.size, checked.committed.size) || !sameSize(committed.size, reply.bridge_pty.size) ||
      !sameSize(committed.size, reply.client.size)) throw Error("Підтвердження розміру застаріло");
}

export async function runMountedTerminalStream(stream: MountedStream) {
  const { scope, routing, sink, binding, confirmation } = stream;
  const terminal = binding.terminal;
  const view = terminal.view_id;
  const active = () => scope.owns(view) && updateMountedStream(stream, confirmation) !== "stale";
  const permitted = (release?: ConfirmationRecovery) => active() && confirmation.recovery === release;
  const readOnly = (chunk: Chunk): Chunk => {
    const { paste_incarnation, paste_completion, ...observation } = chunk;
    return { ...observation, writable: false };
  };
  function finish(exited: boolean) {
    if (!stream.acceptRenderer()) {
      scope.retire();
      return;
    }
    scope.setInputEligible(false);
    stream.revokeMutations();
    stream.eof(exited ? "completed" : "view-closed");
    scope.retire();
  }
  function validateScope(chunk: Chunk) {
    if ((chunk.status && !sameTerminal(terminal, chunk.status.terminal)) ||
        (chunk.geometry && !sameTerminal(terminal, chunk.geometry.status.terminal))) {
      stream.identityChanged();
      throw Error("Стан термінала змінився");
    }
  }
  async function render(sample: Chunk, release?: ConfirmationRecovery) {
    const issuedGrid = sample.geometry;
    let submitted = false;
    const rendered = await stream.consume(view, sample, async () => {
      if (!permitted(release)) return;
      const accept = () => {
        if (!permitted(release)) return false;
        if (stream.acceptRenderer()) return true;
        scope.retire();
        return false;
      };
      const guardGrid = (event: Chunk["geometry"]) => {
        // @contract: Settle only this View's issued grid; the native barrier owns the original deadline.
        if (!event || event !== issuedGrid || !accept()) throw Error("Потік перервано");
      };
      await routing.consume(sample, {
        async write(data) {
          if (!accept()) return;
          submitted = true;
          await sink.write(data);
        },
        resize(size) {
          guardGrid(issuedGrid);
          submitted = true;
          return sink.resize(size);
        },
        acknowledge(event, size) {
          guardGrid(event);
          return sink.acknowledge(event, size);
        },
      });
      if (sample.observer_ready || (sample.writable && sample.paste_incarnation)) accept();
    });
    if (rendered && permitted(release)) stream.rendered(sample);
    return { rendered, submitted };
  }

  async function recover(recovery: ConfirmationRecovery, head?: Chunk) {
    const held: Chunk[] = [];
    const withinBudget = () => {
      if (!permitted(recovery)) return false;
      if (performance.now() >= recovery.deadline) throw recovery.error;
      return true;
    };
    async function releaseDrain(chunk?: Chunk) {
      if (chunk) validateScope(chunk);
      confirmation.resumeObservation();
      for (const frame of held) {
        if (!(await render(frame)).rendered) return false;
      }
      if (!chunk) return true;
      if (chunk.closure) {
        if (chunk.closure.reason === "eof") finish(true);
        else {
          stream.closed();
          scope.acceptClosure(view, chunk.closure);
        }
        return false;
      }
      return (await render(readOnly(chunk))).rendered;
    }
    const proof = await Promise.race([recovery.proof, confirmation.draining]);
    if (!permitted(recovery)) return;
    if (stream.access() === "draining") return releaseDrain(head);
    if (!proof || proof === true) return;
    if (head) validateScope(head);
    if (head?.closure && head.closure.reason !== "eof") {
      stream.closed();
      scope.acceptClosure(view, head.closure);
      return;
    }
    if (proof.observing && !head?.closure && !head?.closed && stream.access() !== "draining") {
      confirmation.resumeObservation();
      return !head || (await render(readOnly(head))).rendered;
    }
    if (!withinBudget()) return;
    // @contract: An EOF racing live proof keeps the original absolute deadline.
    if (proof.observing) recovery.continueEofDeadline();
    const { original } = proof;
    if (!original) throw recovery.error;
    let chunk = head;
    while (withinBudget()) {
      chunk ??= await stream.read(view);
      if (!withinBudget()) return;
      if (stream.access() === "draining") return releaseDrain(chunk);
      validateScope(chunk);
      if (chunk.closure?.reason === "eof") break;
      if (chunk.closure) stream.closed();
      if (chunk.closed || chunk.writable || chunk.geometry) throw Error("Потік перервано");
      const committed = chunk.status?.committed;
      const grid = routing.status.committed;
      if (committed && (committed.revision !== routing.applied || !sameSize(committed.size, grid.size) ||
          committed.intent?.id !== grid.intent?.id || committed.intent?.epoch.agent !== grid.intent?.epoch.agent ||
          committed.intent?.epoch.owner !== grid.intent?.epoch.owner)) throw Error("Стан термінала змінився");
      if (chunk.data.length) {
        if (held.length >= terminalDrainFrames) throw Error("Потік перервано");
        held.push({ data: chunk.data, closed: false, writable: false });
      }
      chunk = undefined;
    }
    if (!withinBudget()) return;
    const latest = await Promise.race([
      (binding.ownerInventory ? binding.ownerInventory() : stream.inventory()).catch(() => null),
      confirmation.draining,
    ]);
    if (!withinBudget()) return;
    if (stream.access() === "draining") return releaseDrain(chunk);
    if (latest === true) return;
    const final = corroborateTerminalDrain(binding, latest);
    if (final === "changed") stream.identityChanged();
    if (!final || final === "changed" || (original.exited && !final.exited)) throw recovery.error;
    confirmation.stop();
    for (const frame of held) {
      if (!permitted(recovery) || !(await render(frame, recovery)).rendered) return;
    }
    if (permitted(recovery)) finish(final.exited);
  }

  try {
    if (binding.restoredControl) {
      if (!active() || (!stream.waitForWriterAdmission && !stream.acceptRenderer())) {
        scope.retire();
        return;
      }
      if (stream.access() === "attached") {
        const { size } = routing.status.committed;
        if (!sameSize(sink.resize(size), size)) throw Error("Розміри відображення не збігаються");
        const ack = stream.acknowledgeInitialGrid(routing.status);
        const result = await (stream.admissionCancelled ? Promise.race([ack, stream.admissionCancelled]) : ack);
        if (result === false || !active()) return;
        confirmation.acknowledgeRestoredGrid();
      }
      if (stream.waitForWriterAdmission) {
        await (stream.admissionCancelled
          ? Promise.race([confirmation.settled, stream.admissionCancelled]) : confirmation.settled);
        if (!confirmation.confirmed || !active() || !stream.acceptRenderer()) {
          scope.retire();
          return;
        }
      }
    }
    while (active()) {
      if (confirmation.recovery) {
        if (!await recover(confirmation.recovery)) return;
        continue;
      }
      const checkEligibility = scope.captureReadEligibility();
      const wasArmed = confirmation.armed;
      const readStartedDraining = stream.access() === "draining";
      const observe = stream.observerReadiness?.capture();
      const chunk = await stream.read(view);
      if (!active()) return;
      const observerReady = chunk.observer_ready === true;
      if (!observerReady) stream.observerReadiness?.clear();
      if (confirmation.pending && !binding.openedFromLocalHistory && chunk.closure?.reason === "eof" && stream.access() !== "draining") {
        await confirmation.settled;
      }
      if (!active()) return;
      if (confirmation.recovery) {
        if (!await recover(confirmation.recovery, chunk)) return;
        continue;
      }
      const access = stream.access();
      if (chunk.closure) {
        if (chunk.closure.reason === "eof") finish(access === "draining");
        else {
          stream.closed();
          scope.acceptClosure(view, chunk.closure);
        }
        return;
      }
      validateScope(chunk);
      if (observerReady) confirmation.loseControl();
      // @contract: An in-flight read can carry its issued grid across exit. Drain reads carry final output.
      if (readStartedDraining && chunk.geometry) throw Error("Потік перервано");
      if (chunk.status) confirmation.corroborateOwner();
      const currentStatus = chunk.geometry?.status ?? chunk.status ?? routing.status;
      const ready = !binding.restoredControl || (routing.applied === currentStatus.committed.revision &&
        currentStatus.epoch?.agent === terminal.agent_epoch &&
        (chunk.paste_incarnation !== undefined || chunk.paste_completion !== undefined));
      const sample = !ready || access !== "attached" || !wasArmed || !confirmation.armed || checkEligibility(chunk) !== chunk
        ? readOnly(chunk) : chunk;
      const { rendered, submitted } = await render(sample);
      if (!active()) return;
      if (rendered && observerReady) observe?.();
      if (confirmation.recovery) {
        if (!await recover(confirmation.recovery, submitted ? undefined : chunk)) return;
        continue;
      }
      if (!rendered) return;
    }
  } finally {
    stream.observerReadiness?.clear();
    confirmation.stop();
  }
}

export function tabStop(state: SessionViews, focused: string | null): string | null {
  return focused !== null && state.open.includes(focused) ? focused : state.active ?? state.open[0] ?? null;
}

export function tabKey(state: SessionViews, id: string, key: string): { action: "focus" | "activate"; id: string } | undefined {
  const index = state.open.indexOf(id);
  if (index < 0) return;
  if (key === "Enter" || key === " ") return { action: "activate", id };

  const count = state.open.length;
  const next = key === "ArrowLeft" ? state.open[(index + count - 1) % count]
    : key === "ArrowRight" ? state.open[(index + 1) % count]
    : key === "Home" ? state.open[0]
    : key === "End" ? state.open[count - 1] : undefined;
  if (next !== undefined) return { action: "focus", id: next };
}

export function adjacentView(state: SessionViews, id: string, direction: -1 | 1): string | undefined {
  const index = state.open.indexOf(id);
  return index < 0 ? undefined : state.open[index + direction];
}

export function moveView(state: SessionViews, id: string, direction: -1 | 1): SessionViews {
  const adjacent = adjacentView(state, id, direction);
  if (!adjacent) return state;
  const open = [...state.open];
  const index = open.indexOf(id);
  open[index] = adjacent;
  open[index + direction] = id;
  return { ...state, open };
}

export function focusAfterClose(state: SessionViews, id: string, focused: string | null): string | null {
  if (focused !== id) return focused;
  return adjacentView(state, id, 1) ?? adjacentView(state, id, -1) ?? null;
}

// Views contain no runtime records, so closing one cannot delete a session.
export function closeView(state: SessionViews, id: string): SessionViews {
  if (!state.open.includes(id)) return state;
  const open = state.open.filter(item => item !== id);
  return { open, active: focusAfterClose(state, id, state.active) };
}

export interface ScaffoldStatus {
  readonly protocolVersion: 1;
  readonly appVersion: string;
  readonly stage: "scaffold";
  readonly capabilities: readonly [];
}

export function parseScaffoldStatus(value: unknown): ScaffoldStatus {
  if (typeof value !== "object" || value === null ||
      !("protocolVersion" in value) || value.protocolVersion !== 1 ||
      !("appVersion" in value) || typeof value.appVersion !== "string" || value.appVersion.length === 0 ||
      !("stage" in value) || value.stage !== "scaffold" ||
      !("capabilities" in value) || !Array.isArray(value.capabilities) || value.capabilities.length !== 0 ||
      Object.keys(value).length !== 4) {
    throw new Error("Unsupported scaffold status");
  }
  return { protocolVersion: 1, appVersion: value.appVersion, stage: "scaffold", capabilities: [] };
}
