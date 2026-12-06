import type { CreateStatus, LocalCreate, ProviderProfile, RuntimeInfo } from "./local-client.ts";
import { closeView, openView } from "./session-state.ts";
import type { SessionViews } from "./session-state.ts";

export const DEFAULT_TERMINAL_FONT = 14;
export const MIN_TERMINAL_FONT = 10;
export const MAX_TERMINAL_FONT = 28;
const STORAGE_KEY = "remote-sessions.presentation";
const uuid = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;

export interface PresentationPreferences {
  readonly views: SessionViews;
  readonly fontSize: number;
  readonly expanded: boolean;
  readonly exposures?: readonly CreateExposure[];
  readonly tabs?: readonly SavedTab[];
}

export interface SavedTab {
  readonly runtimeId: string;
  readonly sessionId: string | null;
  readonly provider?: ProviderProfile;
}

export interface CreateExposure {
  readonly reference: string;
  readonly runtimeId: string;
  readonly operationId: string;
  readonly sessionId: string;
  readonly state: "unresolved" | "presented" | "closed";
}

type PresentationStorage = Pick<Storage, "getItem" | "setItem">;
type ExposureSource = "submit" | "recovery" | "user" | "saved";
type ExposureResult = { result: "opened"; runtime: RuntimeInfo } | { result: "ignored" | "storage" | "conflict" };

export type ZoomAction = "in" | "out" | "reset";

export function zoomShortcut(event: Pick<KeyboardEvent, "key" | "metaKey" | "ctrlKey" | "altKey" | "isComposing">): ZoomAction | undefined {
  if (!event.metaKey || event.ctrlKey || event.altKey || event.isComposing) return;
  if (event.key === "+" || event.key === "=") return "in";
  if (event.key === "-" || event.key === "−") return "out";
  if (event.key === "0") return "reset";
}

export function zoomFont(size: number, action: ZoomAction): number {
  if (action === "reset") return DEFAULT_TERMINAL_FONT;
  return Math.min(MAX_TERMINAL_FONT, Math.max(MIN_TERMINAL_FONT, size + (action === "in" ? 1 : -1)));
}

export function parsePresentation(value: unknown): PresentationPreferences | undefined {
  if (!value || typeof value !== "object" || Array.isArray(value)) return;
  const { version, open, active, fontSize, expanded, exposures } = value as Record<string, unknown>;
  if (!((version === 1 && Object.keys(value).length === 5) ||
        ((version === 2 || version === 3) && Object.keys(value).length === 6 && Array.isArray(exposures))) || !Array.isArray(open) ||
      typeof fontSize !== "number" || !Number.isInteger(fontSize) || fontSize < MIN_TERMINAL_FONT ||
      fontSize > MAX_TERMINAL_FONT || typeof expanded !== "boolean") return;

  const tabs: SavedTab[] = [];
  const identities = new Map<string, string>();
  const runtimes = new Map<string, SavedTab>();
  for (const entry of open) {
    let runtimeId: string;
    let sessionId: string | null = null;
    let provider: ProviderProfile | undefined;
    if (version === 3) {
      if (!entry || typeof entry !== "object" || Array.isArray(entry) ||
          !isUuid(entry.runtimeId) || (entry.sessionId !== null && !isUuid(entry.sessionId))) return;
      if (Object.prototype.hasOwnProperty.call(entry, "provider")) {
        if (Object.keys(entry).length !== 3 || entry.sessionId === null ||
            (entry.provider !== "codex" && entry.provider !== "claude_code")) return;
        provider = entry.provider;
      } else if (Object.keys(entry).length !== 2) return;
      runtimeId = entry.runtimeId.toLowerCase();
      sessionId = entry.sessionId?.toLowerCase() ?? null;
    } else {
      if (!isUuid(entry)) return;
      runtimeId = entry.toLowerCase();
    }
    const identity = sessionId ?? runtimeId;
    const prior = runtimes.get(runtimeId);
    if (version === 3 && prior?.sessionId === sessionId && prior.provider === provider) continue;
    if (identities.has(identity) || runtimes.has(runtimeId)) return;
    identities.set(identity, runtimeId);
    const tab = { runtimeId, sessionId, ...(provider ? { provider } : {}) };
    runtimes.set(runtimeId, tab);
    if (sessionId !== null) tabs.push(tab);
  }
  if (active !== null && (!isUuid(active) || !identities.has(active.toLowerCase()))) return;
  const preferences = {
    views: { open: [...runtimes.keys()], active: active === null ? null : identities.get(active.toLowerCase()) ?? null },
    fontSize, expanded, ...(tabs.length ? { tabs } : {}),
  };
  if (version === 1 || !Array.isArray(exposures)) return preferences;
  const records: CreateExposure[] = [];
  for (const entry of exposures) {
    if (!entry || typeof entry !== "object" || Array.isArray(entry) || Object.keys(entry).length !== 5) return;
    const { reference, runtimeId, operationId, sessionId, state } = entry as Record<string, unknown>;
    if (!isUuid(reference) || !isUuid(runtimeId) || !isUuid(operationId) || !isUuid(sessionId) ||
        (state !== "unresolved" && state !== "presented" && state !== "closed")) return;
    const exposure: CreateExposure = {
      reference: reference.toLowerCase(), runtimeId: runtimeId.toLowerCase(),
      operationId: operationId.toLowerCase(), sessionId: sessionId.toLowerCase(), state,
    };
    if (records.some(record => record.reference === exposure.reference || record.runtimeId === exposure.runtimeId ||
      record.operationId === exposure.operationId)) return;
    records.push(exposure);
  }
  return version === 3 && !records.length ? preferences : { ...preferences, exposures: records };
}

function isUuid(value: unknown): value is string {
  return typeof value === "string" && value.length === 36 && uuid.test(value);
}

function defaults(): PresentationPreferences {
  return { views: { open: [], active: null }, fontSize: DEFAULT_TERMINAL_FONT, expanded: false };
}

function readPresentation(storage?: Pick<Storage, "getItem">): PresentationPreferences | undefined {
  try {
    const saved = (storage ?? window.localStorage).getItem(STORAGE_KEY);
    return saved === null ? defaults() : parsePresentation(JSON.parse(saved));
  } catch {}
}

function restore(preferences: PresentationPreferences): PresentationPreferences {
  const suppressed = new Set(preferences.exposures?.filter(record =>
    record.state !== "presented" && correlatesTabExposure(preferences, record)).map(record => record.runtimeId));
  const { open, active } = preferences.views;
  if (!open.some(id => suppressed.has(id))) return preferences;
  return withViews(preferences, {
    open: open.filter(id => !suppressed.has(id)), active: active && !suppressed.has(active) ? active : null,
  });
}

export function savedTab(preferences: PresentationPreferences, runtimeId: string): SavedTab {
  return preferences.tabs?.find(tab => tab.runtimeId === runtimeId) ?? { runtimeId, sessionId: null };
}

function correlatesTabExposure(preferences: PresentationPreferences, exposure: CreateExposure) {
  const { sessionId } = savedTab(preferences, exposure.runtimeId);
  return sessionId === null || sessionId === exposure.sessionId;
}

function withViews(preferences: PresentationPreferences, views: SessionViews): PresentationPreferences {
  const { tabs, ...value } = preferences;
  const retained = tabs?.filter(tab => views.open.includes(tab.runtimeId));
  return { ...value, views, ...(retained?.length ? { tabs: retained } : {}) };
}

function rememberTab(preferences: PresentationPreferences, runtimeId: string, sessionId: string,
  provider?: ProviderProfile): PresentationPreferences {
  const existing = savedTab(preferences, runtimeId);
  if ((existing.sessionId !== null && (existing.sessionId !== sessionId || !provider || existing.provider)) ||
      !preferences.views.open.includes(runtimeId) ||
      preferences.views.open.some(id => id !== runtimeId && (savedTab(preferences, id).sessionId ?? id) === sessionId)) return preferences;
  const tab = { runtimeId, sessionId, ...(provider ? { provider } : {}) };
  const tabs = preferences.tabs ?? [];
  return { ...preferences, tabs: existing.sessionId === null
    ? [...tabs, tab] : tabs.map(saved => saved.runtimeId === runtimeId ? tab : saved) };
}

export function loadPresentation(storage?: Pick<Storage, "getItem">): PresentationPreferences {
  return restore(readPresentation(storage) ?? defaults());
}

export function savePresentation(preferences: PresentationPreferences, storage?: Pick<Storage, "setItem">): boolean {
  const { views, fontSize, expanded, exposures = [] } = preferences;
  try {
    (storage ?? window.localStorage).setItem(STORAGE_KEY, JSON.stringify({
      version: 3, open: views.open.map(id => savedTab(preferences, id)),
      active: views.active === null ? null : savedTab(preferences, views.active).sessionId ?? views.active,
      fontSize, expanded, exposures,
    }));
    return true;
  } catch { return false; }
}

export function createdRuntime(operation: LocalCreate): RuntimeInfo | undefined {
  const { disposition } = operation;
  if (disposition.result === "launched" || disposition.result === "exited") return disposition.runtime;
}

function matchesExposure(record: CreateExposure, operation: LocalCreate, runtime: RuntimeInfo) {
  return record.reference === operation.reference && record.runtimeId === runtime.runtime_id &&
    record.operationId === runtime.operation_id && record.sessionId === runtime.session_id;
}

export class PresentationStore {
  private readable: boolean;
  private value: PresentationPreferences;
  private readonly storage: PresentationStorage | undefined;
  private readonly restored = new Set<string>();

  constructor(storage?: PresentationStorage) {
    this.storage = storage;
    const saved = readPresentation(storage);
    this.readable = saved !== undefined;
    this.value = this.restoreSaved(saved ?? defaults());
  }

  get current() { return this.value; }

  private restoreSaved(preferences: PresentationPreferences) {
    const restored = restore(preferences);
    for (const id of restored.views.open) this.restored.add(id);
    return restored;
  }

  isRestored(id: string) { return this.restored.has(id); }

  remember(runtime: RuntimeInfo, provider?: ProviderProfile) {
    this.update(value => rememberTab(value, runtime.runtime_id, runtime.session_id, provider));
  }

  open(runtime: RuntimeInfo, provider?: ProviderProfile) {
    const id = runtime.runtime_id;
    this.update(value => {
      const next = { ...value, views: openView(value.views, id, [id]) };
      return this.isRestored(id) && !provider ? next : rememberTab(next, id, runtime.session_id, provider);
    });
  }

  refresh(): boolean {
    const saved = readPresentation(this.storage);
    if (!saved) return false;
    if (!this.readable) {
      this.value = this.restoreSaved(saved);
      this.readable = true;
    }
    return true;
  }

  private commit(next: PresentationPreferences): boolean {
    if (!savePresentation(next, this.storage)) return false;
    this.value = next;
    return true;
  }

  update(update: (current: PresentationPreferences) => PresentationPreferences) {
    const readable = this.refresh();
    const next = update(this.value);
    if (readable && next !== this.value) savePresentation(next, this.storage);
    this.value = next;
  }

  exposure(runtimeId: string) {
    return this.value.exposures?.find(record => record.runtimeId === runtimeId);
  }

  expose(operation: LocalCreate, source: ExposureSource, preserveActive = false): ExposureResult {
    const { disposition } = operation;
    const runtime = createdRuntime(operation);
    const restoreExited = source === "user" || source === "saved";
    if (!runtime?.operation_id ||
        !((disposition.result === "launched" && disposition.current === "live") ||
          (disposition.result === "exited" && disposition.current === "exited" && (restoreExited || !disposition.setup_issue)))) {
      return { result: "conflict" };
    }
    if (!this.refresh()) return { result: "storage" };
    const { views, exposures = [] } = this.value;
    const id = runtime.runtime_id;
    const saved = savedTab(this.value, id);
    if ((saved.sessionId !== null && saved.sessionId !== runtime.session_id) ||
        (saved.provider && saved.provider !== operation.profile)) return { result: "conflict" };
    const previous = exposures.find(record => record.runtimeId === id || record.reference === operation.reference ||
      record.operationId === runtime.operation_id);
    if (previous && !matchesExposure(previous, operation, runtime)) return { result: "conflict" };
    if (((source === "recovery" || source === "submit") && (previous || operation.presented)) ||
        (source === "saved" && (!views.open.includes(id) || previous))) return { result: "ignored" };

    const opened = openView(views, id, [id]);
    const nextViews = preserveActive || source === "saved" || (source === "recovery" && views.open.length > 0)
      ? { ...opened, active: views.active } : opened;
    if (previous && previous.state !== "closed" && views.open.includes(id)) {
      this.update(value => rememberTab({ ...value, views: nextViews }, id, runtime.session_id, operation.profile));
      return { result: "opened", runtime };
    }
    const exposure: CreateExposure = { reference: operation.reference, runtimeId: id,
      operationId: runtime.operation_id, sessionId: runtime.session_id, state: "unresolved" };
    const next = { ...this.value, views: nextViews, exposures: [...exposures.filter(record => record !== previous), exposure] };
    const remembered = rememberTab(next, id, runtime.session_id, operation.profile);
    return this.commit(remembered) ? { result: "opened", runtime } : { result: "storage" };
  }

  reopenSettled(expected: CreateExposure, runtime: RuntimeInfo, provider: ProviderProfile, acknowledgedByStatus = false): ExposureResult {
    const saved = readPresentation(this.storage);
    if (!saved) return { result: "storage" };
    const { exposures = [] } = saved;
    const id = runtime.runtime_id;
    const marker = exposures.find(record => record.runtimeId === id);
    const tabConflicts = (value: PresentationPreferences) => {
      const tab = savedTab(value, id);
      return (tab.sessionId !== null && tab.sessionId !== runtime.session_id) ||
        (tab.provider !== undefined && tab.provider !== provider) ||
        value.views.open.some(other => other !== id && (savedTab(value, other).sessionId ?? other) === runtime.session_id);
    };
    if (!marker || (!acknowledgedByStatus && marker.state === "unresolved") || marker.state !== expected.state || expected.runtimeId !== id ||
        marker.reference !== expected.reference || marker.sessionId !== expected.sessionId ||
        marker.operationId !== expected.operationId || marker.sessionId !== runtime.session_id ||
        marker.operationId !== runtime.operation_id || tabConflicts(saved) || tabConflicts(this.value)) {
      return { result: "conflict" };
    }
    const presented = exposures.map(record => record === marker ? { ...marker, state: "presented" as const } : record);
    const reopen = (value: PresentationPreferences) => rememberTab({
      ...value, views: openView(value.views, id, [id]), exposures: presented,
    }, id, runtime.session_id, provider);
    if (!savePresentation(reopen(saved), this.storage)) return { result: "storage" };
    this.value = reopen(this.value);
    return { result: "opened", runtime };
  }

  unsettled() {
    return this.value.exposures?.filter(record => record.state === "unresolved" &&
      this.value.views.open.includes(record.runtimeId) && correlatesTabExposure(this.value, record)) ?? [];
  }

  settle(expected: CreateExposure, status: CreateStatus): "settled" | "ignored" | "storage" {
    if (this.exposure(expected.runtimeId) !== expected || !this.unsettled().includes(expected)) return "ignored";
    const operation = status.operations[0];
    const runtime = operation && createdRuntime(operation);
    if (status.issue || status.operations.length !== 1 || !operation?.presented || !runtime ||
        !matchesExposure(expected, operation, runtime)) return "ignored";
    const { provider } = savedTab(this.value, expected.runtimeId);
    if (provider && provider !== operation.profile) return "ignored";
    if (!this.refresh()) return "storage";
    const exposures = this.value.exposures?.map(record => record === expected ? { ...record, state: "presented" as const } : record);
    if (!exposures) return "ignored";
    return this.commit({ ...this.value, exposures }) ? "settled" : "storage";
  }

  close(id: string): "closed" | "closed-unsaved" | "pending" {
    const readable = this.refresh();
    const { views, exposures } = this.value;
    const nextViews = closeView(views, id);
    if (nextViews === views) return "closed";
    const record = this.exposure(id);
    const exposure = record && correlatesTabExposure(this.value, record) ? record : undefined;
    const next = { ...withViews(this.value, nextViews), ...(exposures && exposure
      ? { exposures: exposures.map(record => record === exposure ? { ...record, state: "closed" as const } : record) } : {}) };
    if (readable && this.commit(next)) {
      this.restored.delete(id);
      return "closed";
    }
    if (exposure?.state !== "unresolved") return "pending";
    this.value = withViews(this.value, nextViews);
    this.restored.delete(id);
    return "closed-unsaved";
  }
}
