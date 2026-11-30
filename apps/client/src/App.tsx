import { useCallback, useEffect, useLayoutEffect, useRef, useState } from "react";
import type { ComponentProps, KeyboardEvent } from "react";
import { invoke, isTauri } from "@tauri-apps/api/core";
import { TerminalView } from "./TerminalView";
import { TerminalToolbar } from "./TerminalToolbar";
import type { FullscreenExitFocus } from "./TerminalToolbar";
import { CreateSessionDialog } from "./CreateSessionDialog";
import { SessionTabs } from "./SessionTabs";
import { beginTerminalReconnect, cancelTerminalReconnect, canRestoreTerminalFocus, explicitTerminalOpen, groupHistory, historyPresentation, historyRuntime, moveView, openOriginalHistory, openView, originalHistoryOwner,
  refreshTerminalRecord, requiresTerminalReopen, restoredTerminalPanel, restoreFullscreenExitFocus, sameRuntime, terminalPanel, updateTerminalRecord, verifiedSavedTab,
  viewAvailability } from "./session-state.ts";
import type { BoundTerminal, MountedTerminal, RestoredControlRequest, SessionIdentity, SessionViews, TerminalBindingState, TerminalFocusTarget, TerminalRecord } from "./session-state.ts";
import { createdRuntime, PresentationStore, zoomFont, zoomShortcut } from "./presentation-preferences.ts";
import type { PresentationPreferences, ZoomAction } from "./presentation-preferences.ts";
import { localClient, readSessionHistory, runtimeTitle, TerminalDelivery, workspaceIssueText } from "./local-client";
import type { DecodedHistoryRow, HistoryRow, Inventory, LocalCreate, RuntimeInfo, StopIdentity, StopOperation } from "./local-client";
import { historyCheckFailed, historyCheckFailedState, historyLoading, historyUnavailable, providerFreshnessMs, runtimeStatus, serviceDiagnostics, serviceIssues,
  serviceLoading, serviceReady, sessionDiagnostics } from "./local-product.ts";
import type { HistoryState, LocalServiceStatus, ProviderSample } from "./local-product.ts";
import "./App.css";

const serviceCommands = {
  check: "local_service_status",
  setup: "local_setup_services",
  repair: "local_repair_agent",
} as const;
type ServiceAction = keyof typeof serviceCommands;

const workspaceUnavailable = "Робоча папка недоступна";
const historyTitle = (row: HistoryRow) => row.display_name ?? `Сесія · ${row.session_id.slice(0, 8)}`;
const historyProvider = (row: HistoryRow) => row.provider === "claude_code" ? "Claude Code"
  : row.provider === "codex" ? "Codex" : "Провайдера не перевірено";

interface SessionActionContext {
  readonly row: DecodedHistoryRow;
  readonly selection: number;
  readonly activeTab: string | null;
  readonly trigger: HTMLButtonElement;
}
type SessionAction = SessionActionContext & ({ readonly kind: "rename" } | {
  readonly kind: "stop";
  readonly identity: StopIdentity;
  readonly runtime: RuntimeInfo;
  readonly agent: number;
});
interface SessionActionFeedback {
  readonly message: string;
  readonly titleRevision?: number;
}
interface StopFeedback {
  readonly identity: StopIdentity;
  readonly checking: boolean;
  readonly disposition: StopOperation["disposition"];
}

const stopMessages: Record<StopOperation["disposition"], string> = {
  unknown: "Результат зупинки невідомий. Оновіть стан.",
  stopped: "Процес зупинено.",
  already_exited: "Процес уже завершився.",
  refused: "Не вдалося підтвердити поточний процес для зупинки.",
  still_running: "Початковий процес досі працює.",
  conflict: "Ідентифікатор зупинки конфліктує з іншим запитом. Оновіть історію.",
  absent: "Агент не має запису про цю спробу зупинки.",
};
const destructiveColor = "light-dark(#a12626, #f2a5a5)";

function SessionActionDialog({ action, onConfirm, onDismiss, onReturnFocus }: {
  readonly action: SessionAction;
  readonly onConfirm: (draft: string, titleRevision: number) => Promise<SessionActionFeedback | void>;
  readonly onDismiss: () => void;
  readonly onReturnFocus: () => void;
}) {
  const dialog = useRef<HTMLDialogElement>(null);
  const start = useRef<HTMLInputElement | null>(null);
  const cancel = useRef<HTMLButtonElement | null>(null);
  const inFlight = useRef(false);
  const mounted = useRef(false);
  const restoreFocus = useRef(onReturnFocus);
  const [draft, setDraft] = useState(() => historyTitle(action.row));
  const [revision, setRevision] = useState(action.row.title_revision);
  const [feedback, setFeedback] = useState("");
  const [pending, setPending] = useState(false);
  const rename = action.kind === "rename";

  useLayoutEffect(() => {
    const modal = dialog.current;
    modal?.showModal();
    (start.current ?? cancel.current)?.focus();
    mounted.current = true;
    return () => {
      mounted.current = false;
      modal?.close();
      queueMicrotask(() => {
        if (!mounted.current) restoreFocus.current();
      });
    };
  }, []);

  async function confirm() {
    if (inFlight.current) return;
    inFlight.current = true;
    setPending(true);
    setFeedback("");
    try {
      const result = await onConfirm(draft, revision);
      if (result && mounted.current) {
        setFeedback(result.message);
        if (result.titleRevision !== undefined) setRevision(result.titleRevision);
      }
    } finally {
      inFlight.current = false;
      if (mounted.current) setPending(false);
    }
  }

  return <dialog ref={dialog} aria-labelledby="session-action-title"
    aria-describedby={rename ? undefined : "stop-action-description"}
    onCancel={event => { event.preventDefault(); onDismiss(); }}
    onKeyDown={event => {
      if (event.key !== "Tab") return;
      const controls = event.currentTarget.querySelectorAll<HTMLElement>("input, button:not(:disabled)");
      const first = controls[0];
      const last = controls[controls.length - 1];
      if (event.shiftKey && document.activeElement === first) {
        event.preventDefault();
        last?.focus();
      } else if (!event.shiftKey && document.activeElement === last) {
        event.preventDefault();
        first?.focus();
      }
    }}
    style={{ color: "inherit", background: "var(--surface)", border: "1px solid var(--border)", borderRadius: 12,
      padding: 24, width: "min(32rem, calc(100vw - 32px))", boxSizing: "border-box", overflowWrap: "anywhere" }}>
    <h2 id="session-action-title" style={{ marginTop: 0, fontSize: 18 }}>
      {rename ? "Перейменувати сесію" : `Зупинити «${historyTitle(action.row)}»?`}
    </h2>
    <form onSubmit={event => { event.preventDefault(); void confirm(); }}>
      {rename ? <label style={{ display: "grid", gap: 8 }}>
        Назва сесії
        <input ref={start} value={draft} readOnly={pending} onChange={event => {
          setDraft(event.currentTarget.value);
          setFeedback("");
        }} style={{ width: "100%", minWidth: 0, boxSizing: "border-box", font: "inherit", padding: 8 }} />
      </label> : <p id="stop-action-description">
        Буде зупинено лише поточний перевірений процес. Запис сесії залишиться в історії; закриття вкладки процес не зупиняє.
      </p>}
      {feedback && <p role="alert">{feedback}</p>}
      {pending && <p role="status">{rename ? "Зберігаємо назву…" : "Перевіряємо поточний процес…"}</p>}
      <div className="terminal-controls" style={{ marginTop: 16, flexWrap: "wrap" }}>
        <button ref={cancel} type="button" onClick={onDismiss}>{rename ? "Скасувати" : "Не зупиняти процес"}</button>
        <button type="submit" disabled={pending} style={{ color: rename ? "var(--accent)" : destructiveColor }}>
          {rename ? "Зберегти" : "Зупинити процес"}
        </button>
      </div>
    </form>
  </dialog>;
}

function sourceObservation(id: string, snapshot: HistoryState, source: SessionIdentity) {
  if (snapshot.fault) return null;
  const row = snapshot.rows?.find(row => row.session_id === source.sessionId &&
    row.runtime_id === id && row.operation_id === source.operationId);
  return originalHistoryOwner(row);
}

function savedTabWitness(id: string, saved: PresentationPreferences, history: HistoryState, inventory: Inventory | null) {
  return verifiedSavedTab(id, saved.tabSessions?.get(id), saved.exposures?.find(record => record.runtimeId === id),
    history.fault ? null : history.rows, inventory);
}

function savedHistoryRow(id: string, saved: PresentationPreferences, history: HistoryState) {
  const session = saved.tabSessions?.get(id) ?? saved.exposures?.find(record => record.runtimeId === id)?.sessionId;
  return session ? history.rows?.find(row => row.session_id === session && row.runtime_id === id) : undefined;
}

interface FullscreenFocusIntent {
  readonly button: HTMLButtonElement;
  readonly original: HTMLTextAreaElement | undefined;
  keepTerminal: boolean;
  target: HTMLElement | null;
}

function PanelTerminal(props: Omit<ComponentProps<typeof TerminalView>, "delivery" | "detached">) {
  const [delivery] = useState(() => new TerminalDelivery());
  const detached = useRef(Promise.resolve());
  return props.mounted.key ? <TerminalView key={props.mounted.key} {...props} delivery={delivery} detached={detached} /> : null;
}

export default function App() {
  const [createOpen, setCreateOpen] = useState(false);
  const createButton = useRef<HTMLButtonElement>(null);
  const sidebar = useRef<HTMLElement>(null);
  const createDialogActive = useRef(false);
  const dialogRevision = useRef(0);
  const selectionRevision = useRef(0);
  const localDesktop = isTauri() && navigator.userAgent.includes("Macintosh");
  const [services, setServices] = useState<LocalServiceStatus | null>(null);
  const [serviceAction, setServiceAction] = useState<ServiceAction | null>(null);
  const [serviceChecking, setServiceChecking] = useState(false);
  const [providers, setProviders] = useState<ProviderSample | null>(null);
  const [serviceFault, setServiceFault] = useState(false);
  const [serviceResult, setServiceResult] = useState("");
  const serviceRequest = useRef<{ readonly background: boolean } | null>(null);
  const installed = localDesktop && services?.setup !== "lab";
  const [inventoryRecheck, setInventoryRecheck] = useState(0);
  const canCreate = localDesktop && serviceReady(services) && serviceAction !== "setup" && serviceAction !== "repair";
  const inspectServices = useCallback(async (action: ServiceAction, background = false) => {
    if (serviceRequest.current && (background || !serviceRequest.current.background)) return;
    const request = { background };
    serviceRequest.current = request;
    setServiceChecking(true);
    if (action !== "check") setProviders(null);
    if (!background) {
      setServiceAction(action);
      setServiceResult("");
    }
    try {
      const status = await invoke<LocalServiceStatus>(serviceCommands[action]);
      if (serviceRequest.current !== request) return;
      setServices(status);
      setServiceFault(false);
      if (!status.agent_ready) setProviders(null);
      if (!background && action === "check") setInventoryRecheck(value => value + 1);
      if (action !== "check" && serviceReady(status)) {
        setServiceResult(action === "setup" ? "Локальні служби налаштовано." : "Агент відновлено.");
      }
      if (status.agent_ready) {
        const observedAt = performance.now();
        const reply = await localClient.providerReadiness().catch(() => null);
        if (serviceRequest.current !== request) return;
        setProviders(reply ? { observedAt, reply } : null);
      }
    } catch {
      if (serviceRequest.current !== request) return;
      setProviders(null);
      setServices(null);
      setServiceFault(true);
    } finally {
      if (serviceRequest.current === request) {
        serviceRequest.current = null;
        setServiceChecking(false);
        if (!background) setServiceAction(null);
      }
    }
  }, []);
  useEffect(() => {
    if (localDesktop) void inspectServices("check");
  }, [localDesktop, inspectServices]);
  useEffect(() => {
    if (!installed) return;
    const timer = setInterval(() => void inspectServices("check", true), 5000);
    return () => clearInterval(timer);
  }, [installed, inspectServices]);
  useEffect(() => {
    if (!providers) return;
    const timer = setTimeout(() => setProviders(current => current === providers ? null : current),
      Math.max(0, providers.observedAt + providerFreshnessMs - performance.now()));
    return () => clearTimeout(timer);
  }, [providers]);
  useEffect(() => () => { serviceRequest.current = null; }, []);
  const [history, setHistory] = useState<HistoryState>({ rows: null, fault: false });
  const historyRef = useRef(history);
  const [actionsSession, setActionsSession] = useState<string | null>(null);
  const [sessionAction, setSessionAction] = useState<SessionAction | null>(null);
  const sessionActionRef = useRef<SessionAction | null>(null);
  const [stops, setStops] = useState<ReadonlyMap<string, StopFeedback>>(() => new Map());
  const stopRequests = useRef(new Set<string>());
  const stoppedRuntimes = useRef(new Set<string>());
  const historyRevision = useRef(0);
  const historyPending = useRef(false);
  const [historyChecking, setHistoryChecking] = useState(false);
  const [historyOwners, setHistoryOwners] = useState<ReadonlyMap<string, SessionIdentity>>(() => new Map());
  const historyOwnersRef = useRef(historyOwners);
  const publishHistory = useCallback((next: HistoryState) => {
    historyRef.current = next;
    setHistory(next);
  }, []);
  const refreshHistory = useCallback(async () => {
    const revision = ++historyRevision.current;
    historyPending.current = true;
    setHistoryChecking(true);
    try {
      const rows = await readSessionHistory(() => historyRevision.current === revision);
      if (historyRevision.current !== revision) return null;
      publishHistory({ rows, fault: false });
      return rows;
    } catch {
      if (historyRevision.current === revision) publishHistory(historyCheckFailedState(historyRef.current));
      return null;
    } finally {
      if (historyRevision.current === revision) {
        historyPending.current = false;
        setHistoryChecking(false);
      }
    }
  }, [publishHistory]);
  const historyReady = localDesktop && (services?.agent_ready === true || services?.setup === "lab")
    && serviceAction !== "setup" && serviceAction !== "repair";
  useEffect(() => {
    if (!historyReady) {
      setHistoryChecking(false);
      if (historyRef.current.rows !== null) publishHistory(historyCheckFailedState(historyRef.current));
      return;
    }
    void refreshHistory();
    const timer = setInterval(() => {
      if (!historyPending.current) void refreshHistory();
    }, 5000);
    return () => {
      clearInterval(timer);
      historyRevision.current++;
      historyPending.current = false;
    };
  }, [historyReady, publishHistory, refreshHistory]);
  const [store] = useState(() => new PresentationStore());
  const [preferences, setPreferences] = useState(store.current);
  const restored = store.restoredTabs;
  const [restoredControl, setRestoredControl] = useState<RestoredControlRequest>();
  const controlRef = useRef(restoredControl);
  const changeControl = useCallback((request?: RestoredControlRequest) => {
    controlRef.current = request;
    setRestoredControl(request);
  }, []);
  const { views, fontSize, expanded } = preferences;
  const [runtimes, setRuntimes] = useState<readonly RuntimeInfo[]>([]);
  const remembered = useRef(new Map<string, RuntimeInfo>());
  const inventoryRef = useRef<Inventory | null>(null);
  const [external, setExternal] = useState<ReadonlyMap<string, { operationId: string | null; sessionId: string }>>(() => new Map());
  const externalRef = useRef(external);
  const [attachments, setAttachments] = useState<ReadonlyMap<string, TerminalRecord>>(() => new Map());
  const attachmentsRef = useRef(attachments);
  const updateAttachment = useCallback((id: string, value: TerminalRecord | null) => {
    const next = new Map(attachmentsRef.current);
    if (value) next.set(id, value);
    else next.delete(id);
    attachmentsRef.current = next;
    setAttachments(next);
  }, []);
  const advanceSelection = useCallback(() => {
    const selection = ++selectionRevision.current;
    if (controlRef.current) changeControl();
    for (const [id, record] of attachmentsRef.current) {
      const canceled = cancelTerminalReconnect(record);
      if (canceled && canceled !== record) updateAttachment(id, canceled);
    }
    return selection;
  }, [changeControl, updateAttachment]);
  const focusRuntime = useRef<string | null>(null);
  const app = useRef<HTMLDivElement>(null);
  const panel = useRef<HTMLElement>(null);
  const liveScope = useRef<{ runtimeId: string; epoch: number } | null>(null);
  const fullscreenFocus = useRef<FullscreenFocusIntent | null>(null);
  const [inventoryOnline, setOnline] = useState(false);
  const [inventoryFault, setInventoryFault] = useState(false);
  const online = canCreate && inventoryOnline;
  const [agentPid, setAgentPid] = useState(0);
  const [message, setMessage] = useState(isTauri() ? "Підключення до Mac…" : "Для живих сесій відкрийте десктопний застосунок.");
  const [notice, setNotice] = useState("Локальні сесії · процеси працюють незалежно від вкладок.");
  const [closeFault, setCloseFault] = useState<{ runtimeId: string; message: string } | null>(null);
  const activeId = views.active;
  const expected = activeId ? preferences.exposures?.find(record => record.runtimeId === activeId) ?? external.get(activeId) : undefined;
  const inventory = online ? { agent_pid: agentPid, runtimes } : null;
  const panels = views.open.map(id => {
    const exposure = preferences.exposures?.find(record => record.runtimeId === id);
    const attachment = attachments.get(id);
    const previousBinding = attachment?.binding ?? null;
    const source = historyOwners.get(id);
    const owner = source ? sourceObservation(id, history, source) : inventory;
    const savedExit = savedHistoryRow(id, preferences, history)?.observation === "confirmed_exited";
    const verified = restored.has(id) && preferences.tabSessions?.has(id) ? savedTabWitness(id, preferences, history, inventory) : undefined;
    const mounted: MountedTerminal = stoppedRuntimes.current.has(id) ? { mode: "exited" }
      : restored.has(id) ? restoredTerminalPanel(views, id, verified, attachment, selectionRevision.current, restoredControl)
      : terminalPanel(views, id, owner, source ?? exposure ?? external.get(id),
        attachment, exposure?.state === "closed", selectionRevision.current);
    return { id, mounted, previousBinding, attempt: attachment?.attempt ?? 0, exited: savedExit || mounted.mode === "exited" };
  });
  const activePanel = panels.find(panel => panel.id === activeId);
  const terminalKey = activePanel?.mounted.key;
  const terminalEpoch = activePanel?.previousBinding?.identity.agentPid ?? agentPid;

  function availability(id: string) {
    const saved = savedHistoryRow(id, preferences, history);
    if (saved?.observation === "confirmed_exited") return "exited";
    if (saved && unresolvedStop(saved)) return "missing";
    if (restored.has(id)) return savedTabWitness(id, preferences, history, inventory) ? "live"
      : !history.fault && history.rows === null ? "offline" : "missing";
    const source = historyOwners.get(id);
    if (source) return viewAvailability(sourceObservation(id, history, source)?.runtimes ?? null, id);
    return viewAvailability(online ? runtimes : null, id,
      preferences.exposures?.find(record => record.runtimeId === id)?.operationId ?? external.get(id)?.operationId ?? undefined);
  }
  const connection = online ? agentPid : 0;
  // @invariant: A newer DOM focus choice revokes terminal focus while AppKit still settles the exit.
  const cancelTerminalFocusRestore = useCallback(() => {
    if (fullscreenFocus.current) fullscreenFocus.current.keepTerminal = false;
  }, []);
  useLayoutEffect(() => {
    liveScope.current = activeId && terminalKey ? { runtimeId: activeId, epoch: terminalEpoch } : null;
    return cancelTerminalFocusRestore;
  }, [activeId, terminalKey, terminalEpoch, cancelTerminalFocusRestore]);
  const updatePreferences = useCallback((update: Parameters<PresentationStore["update"]>[0]) => {
    store.update(update);
    setPreferences(store.current);
  }, [store]);
  const setViews = useCallback((update: (views: SessionViews) => SessionViews) => {
    updatePreferences(value => {
      const next = update(value.views);
      return next === value.views ? value : { ...value, views: next };
    });
  }, [updatePreferences]);
  const currentAttachment = useCallback((id: string, previous: BoundTerminal | null, attempt: number): MountedTerminal => {
    if (stoppedRuntimes.current.has(id)) return { mode: "exited" };
    const record = attachmentsRef.current.get(id);
    if ((record?.binding ?? null) !== previous || (record?.attempt ?? 0) !== attempt) return { mode: "missing" };
    if (restored.has(id)) return restoredTerminalPanel(store.current.views, id,
      store.current.tabSessions?.has(id) ? savedTabWitness(id, store.current, historyRef.current, inventoryRef.current) : undefined,
      record, selectionRevision.current, controlRef.current);
    const exposure = store.exposure(id);
    const source = historyOwnersRef.current.get(id);
    const owner = source ? sourceObservation(id, historyRef.current, source) : inventoryRef.current;
    return terminalPanel(store.current.views, id, owner, source ?? exposure ?? externalRef.current.get(id),
      record, exposure?.state === "closed", selectionRevision.current);
  }, [restored, store]);
  const requestRestoredControl = useCallback((binding: BoundTerminal, attempt: number) => {
    if (controlRef.current || createDialogActive.current || sessionActionRef.current) return false;
    const id = binding.terminal.target.runtime_id;
    const intent = currentAttachment(id, binding, attempt).intent;
    if (intent?.mode !== "live" || !intent.restore || intent.restore.control ||
        attachmentsRef.current.get(id)?.state !== "bound") return false;
    changeControl({ selection: intent.restore.selection, observer: binding });
    return true;
  }, [changeControl, currentAttachment]);
  const releaseRestoredControl = useCallback((observer: BoundTerminal) => {
    if (controlRef.current?.observer === observer) changeControl();
  }, [changeControl]);
  const reconnectClosedTerminal = useCallback((id: string, binding: BoundTerminal, attempt: number) => {
    if (binding.identity.source === "w1_history") {
      const revision = selectionRevision.current;
      void refreshHistory().then(rows => {
        if (!rows || revision !== selectionRevision.current) return;
        const next = beginTerminalReconnect(currentAttachment(id, binding, attempt), binding, revision + 1);
        if (!next) return;
        advanceSelection();
        updateAttachment(id, next);
      });
      return;
    }
    const next = beginTerminalReconnect(currentAttachment(id, binding, attempt), binding, selectionRevision.current + 1);
    if (!next) return;
    advanceSelection();
    updateAttachment(id, next);
  }, [advanceSelection, currentAttachment, refreshHistory, updateAttachment]);
  const onBinding = useCallback((binding: BoundTerminal, state: TerminalBindingState | "rendered", previous: BoundTerminal | null, attempt: number) => {
    const id = binding.terminal.target.runtime_id;
    const current = attachmentsRef.current.get(id);
    if (!store.current.views.open.includes(id) || store.exposure(id)?.state === "closed") return false;
    const next = updateTerminalRecord(current, currentAttachment(id, previous, attempt),
      binding, state, previous, attempt, selectionRevision.current);
    if (!next) return false;
    updateAttachment(id, next);
    return true;
  }, [store, currentAttachment, updateAttachment]);
  useEffect(() => {
    for (const [id, record] of attachmentsRef.current) {
      if (restored.has(id)) continue;
      const source = historyOwnersRef.current.get(id);
      if (source) {
        const next = refreshTerminalRecord(record, sourceObservation(id, history, source));
        if (next !== record) updateAttachment(id, next);
      }
    }
  }, [history, restored, updateAttachment]);
  useEffect(() => {
    const before = store.current;
    const owner = online ? { agent_pid: agentPid, runtimes } : null;
    for (const id of before.views.open) {
      if (!restored.has(id) || before.tabSessions?.has(id)) continue;
      const verified = savedTabWitness(id, store.current, history, owner);
      if (verified) store.rememberSession(id, verified.identity.sessionId);
    }
    if (store.current !== before) setPreferences(store.current);
  }, [agentPid, history, online, preferences.views.open, restored, runtimes, store]);
  useEffect(() => {
    if (!canCreate) {
      inventoryRef.current = null;
      for (const [id, record] of attachmentsRef.current) {
        if (restored.has(id) || historyOwnersRef.current.has(id)) continue;
        const next = refreshTerminalRecord(record, null);
        if (next !== record) updateAttachment(id, next);
      }
      setOnline(false);
      return;
    }
    let disposed = false;
    let timer: ReturnType<typeof setTimeout> | undefined;
    async function refresh() {
      try {
        const inventory = await localClient.inventory();
        if (disposed) return;
        inventoryRef.current = inventory;
        for (const [id, record] of attachmentsRef.current) {
          if (restored.has(id) || historyOwnersRef.current.has(id)) continue;
          const next = refreshTerminalRecord(record, inventory);
          if (next !== record) updateAttachment(id, next);
        }
        for (const runtime of inventory.runtimes) {
          const expected = store.exposure(runtime.runtime_id)?.operationId ?? remembered.current.get(runtime.runtime_id)?.operation_id;
          if (!expected || expected === runtime.operation_id) remembered.current.set(runtime.runtime_id, runtime);
        }
        setRuntimes(inventory.runtimes); setAgentPid(inventory.agent_pid); setOnline(true); setInventoryFault(false); setMessage("Mac підключено");
      } catch {
        if (disposed) return;
        inventoryRef.current = null;
        for (const [id, record] of attachmentsRef.current) {
          if (restored.has(id) || historyOwnersRef.current.has(id)) continue;
          const next = refreshTerminalRecord(record, null);
          if (next !== record) updateAttachment(id, next);
        }
        setOnline(false);
        setInventoryFault(true);
        setMessage("Не вдалося перевірити запущені процеси. Повторюємо перевірку.");
      }
      if (!disposed) timer = setTimeout(() => void refresh(), 1000);
    }
    void refresh();
    return () => { disposed = true; clearTimeout(timer); };
  }, [canCreate, inventoryRecheck, restored, store, updateAttachment]);
  const focusTerminal = useCallback(() => {
    cancelTerminalFocusRestore();
    (panel.current?.querySelector<HTMLTextAreaElement>(".xterm-helper-textarea") ?? panel.current)?.focus();
  }, [cancelTerminalFocusRestore]);
  function currentTerminal(): TerminalFocusTarget<HTMLTextAreaElement> | null {
    const textarea = panel.current?.querySelector<HTMLTextAreaElement>(".live-terminal[data-terminal-attached] .xterm-helper-textarea");
    return liveScope.current && textarea ? { ...liveScope.current, textarea } : null;
  }
  function captureFullscreenFocus(button: HTMLButtonElement): FullscreenExitFocus | undefined {
    const mountedApp = app.current;
    if (!mountedApp) return;
    const mountedPanel = panel.current;
    const captured = currentTerminal();
    focusRuntime.current = null;
    const intent: FullscreenFocusIntent = {
      button,
      original: captured?.textarea,
      keepTerminal: Boolean(captured?.textarea.isConnected) && !createDialogActive.current && !sessionActionRef.current,
      target: null,
    };
    fullscreenFocus.current = intent;
    const terminalEligible = () => captured && canRestoreTerminalFocus(captured, currentTerminal(),
      intent.keepTerminal && !createDialogActive.current && !sessionActionRef.current);
    const observer = new MutationObserver(() => {
      if (!terminalEligible()) {
        intent.keepTerminal = false;
        observer.disconnect();
      }
    });
    if (mountedPanel && intent.keepTerminal) {
      observer.observe(mountedPanel, { subtree: true, childList: true, attributes: true, attributeFilter: ["data-terminal-attached"] });
    }
    function currentTarget() {
      if (!mountedApp?.isConnected || app.current !== mountedApp || fullscreenFocus.current !== intent) return null;
      if (captured && terminalEligible()) return captured.textarea;
      const target = intent.target;
      if (!target?.isConnected || !mountedApp.contains(target) || target.closest(":disabled, [hidden], [inert]")) return null;
      if ((createDialogActive.current || sessionActionRef.current) && !target.closest("dialog[open]")) return null;
      return target;
    }
    function dispose() {
      observer.disconnect();
      if (fullscreenFocus.current === intent) fullscreenFocus.current = null;
    }
    return {
      dispose,
      restore: focusWebview => restoreFullscreenExitFocus(currentTarget, focusWebview, () => document.hasFocus()),
    };
  }
  useEffect(() => {
    if (!activeId || createOpen || sessionAction) return;
    const requested = focusRuntime.current === activeId;
    const openingFocusedPanel = Boolean(terminalKey) && document.activeElement === panel.current;
    if (!requested && !openingFocusedPanel) return;
    const frame = requestAnimationFrame(() => {
      if (focusRuntime.current !== activeId && document.activeElement !== panel.current) return;
      focusRuntime.current = null;
      focusTerminal();
    });
    return () => cancelAnimationFrame(frame);
  }, [activeId, terminalKey, createOpen, sessionAction, focusTerminal]);
  const showCreated = useCallback((operation: LocalCreate, source: "submit" | "recovery" | "user" | "saved", preserveActive = false) => {
    const runtime = createdRuntime(operation);
    if (!runtime) return false;
    const observed = inventoryRef.current?.runtimes.find(item => item.runtime_id === runtime.runtime_id);
    if (observed && !sameRuntime(observed, runtime)) {
      setNotice("Стан цієї сесії змінився. Оновіть запис створення.");
      return false;
    }
    const result = store.expose(operation, source, preserveActive);
    if (result.result !== "opened") {
      if (result.result === "storage") setNotice("Не вдалося зберегти вкладку. Повторіть відкриття з попередніх спроб.");
      else if (result.result === "conflict") setNotice("Не вдалося підтвердити цей термінал. Оновіть запис створення.");
      setPreferences(store.current);
      return false;
    }
    remembered.current.set(runtime.runtime_id, runtime);
    if (historyReady && (source === "submit" || source === "recovery")) void refreshHistory();
    if (source === "user") {
      if (attachmentsRef.current.get(runtime.runtime_id)?.state === "closed") updateAttachment(runtime.runtime_id, null);
      setCloseFault(current => current?.runtimeId === runtime.runtime_id ? null : current);
    }
    if ((source === "submit" || source === "user") && !preserveActive) focusRuntime.current = runtime.runtime_id;
    setPreferences(store.current);
    setNotice(runtime.exited ? "Процес у терміналі завершився."
      : "Запуск термінала підтверджено. Стан входу та довіри перевірте в CLI.");
    return true;
  }, [historyReady, refreshHistory, store, updateAttachment]);
  const approveExternal = useCallback((runtime: RuntimeInfo) => {
    const operationId = runtime.operation_id ?? null;
    const cached = externalRef.current.get(runtime.runtime_id);
    if (cached?.sessionId === runtime.session_id && cached.operationId === operationId) return;
    const next = new Map(externalRef.current).set(runtime.runtime_id, { operationId, sessionId: runtime.session_id });
    externalRef.current = next;
    setExternal(next);
  }, []);
  useEffect(() => {
    if (!canCreate || createOpen || !connection) return;
    let disposed = false;
    function refreshSaved() {
      if (!store.refresh()) {
        setNotice("Не вдалося прочитати збережені вкладки. Повторіть відкриття з попередніх спроб.");
        return false;
      }
      setPreferences(store.current);
      return true;
    }
    refreshSaved();
    void localClient.createStatus().catch(() => null).then(status => {
      if (disposed || createDialogActive.current || !refreshSaved()) return;
      for (const operation of status && !status.issue ? status.operations : []) {
        const result = operation.disposition;
        const runtime = createdRuntime(operation);
        if (runtime && restored.has(runtime.runtime_id)) continue;
        if (!operation.presented &&
          ((result.result === "launched" && result.current === "live") ||
          (result.result === "exited" && result.current === "exited" && !result.setup_issue))) {
          showCreated(operation, "recovery", selectionRevision.current !== 0);
        }
      }
      if (!status) setNotice("Не вдалося відновити записи створення.");
      else if (status.issue || status.operations.some(operation =>
        operation.disposition.result === "unknown" || operation.disposition.result === "pending")) {
        setNotice("Є незавершені спроби створення. Їхній стан доступний у вікні створення сесії.");
      }
    }).catch(() => {
      if (!disposed && !createDialogActive.current) setNotice("Не вдалося відновити записи створення.");
    });
    return () => { disposed = true; };
  }, [canCreate, connection, createOpen, restored, showCreated, store]);
  useEffect(() => {
    if (!canCreate || !connection) return;
    let disposed = false;
    let timer: ReturnType<typeof setTimeout> | undefined;
    async function reconcile() {
      for (const exposure of store.unsettled()) {
        if (!store.unsettled().includes(exposure)) continue;
        try {
          const status = await localClient.acknowledgeCreate(exposure.reference);
          if (disposed) return;
          const result = store.settle(exposure, status);
          if (result === "settled") {
            setPreferences(store.current);
            setNotice("Вкладку збережено.");
          } else if (store.unsettled().includes(exposure)) {
            setNotice("Вкладку ще не підтверджено для відновлення. Повторюємо перевірку.");
          }
        } catch {
          if (disposed) return;
          if (store.unsettled().includes(exposure)) setNotice("Вкладку ще не підтверджено для відновлення. Повторюємо перевірку.");
        }
      }
      if (!disposed) timer = setTimeout(() => void reconcile(), 1000);
    }
    void reconcile();
    return () => { disposed = true; clearTimeout(timer); };
  }, [canCreate, connection, store]);
  function changeDialog(open: boolean) {
    if (open) {
      if (!canCreate) return;
      cancelTerminalFocusRestore();
      if (fullscreenFocus.current) fullscreenFocus.current.target = null;
    }
    dialogRevision.current++;
    createDialogActive.current = open;
    setCreateOpen(open);
  }
  function captureSubmission() {
    const selection = selectionRevision.current;
    const dialog = dialogRevision.current;
    return (operation: LocalCreate) => {
      const opened = showCreated(operation, "submit", selection !== selectionRevision.current);
      if (opened && dialog === dialogRevision.current) changeDialog(false);
      return opened;
    };
  }
  async function openCreated(operation: LocalCreate) {
    if (!canCreate) return false;
    const selection = advanceSelection();
    const dialog = dialogRevision.current;
    const runtime = createdRuntime(operation);
    if (!runtime) return false;
    const status = await localClient.createStatus(operation.reference);
    if (dialog !== dialogRevision.current || selection !== selectionRevision.current) return false;
    const [current] = status.operations;
    const observed = current && createdRuntime(current);
    if (status.issue || status.operations.length !== 1 || !current || current.reference !== operation.reference ||
        !observed || !sameRuntime(observed, runtime)) {
      setNotice("Не вдалося підтвердити цей термінал. Оновіть запис створення.");
      return false;
    }
    const opened = showCreated(current, "user");
    if (historyReady) void refreshHistory();
    if (opened) changeDialog(false);
    return opened;
  }
  async function openHistory(sessionId: string) {
    if (!historyReady) return;
    cancelTerminalFocusRestore();
    const selection = advanceSelection();
    const rows = await refreshHistory();
    if (selection !== selectionRevision.current) return;
    const row = rows?.find(row => row.session_id === sessionId);
    if (!row || row.observation !== "running" || !row.runtime_id || unresolvedStop(row)) {
      setNotice(historyUnavailable);
      return;
    }
    const id = row.runtime_id;
    if (row.origin === "enrolled_w1") {
      if (!store.refresh()) return;
      const opened = openOriginalHistory(store.current.views, row);
      if (!opened) {
        setNotice(historyUnavailable);
        return;
      }
      if (!store.rememberSession(id, row.session_id, true)) return;
      const owners = new Map(historyOwnersRef.current).set(id, opened.identity);
      historyOwnersRef.current = owners;
      setHistoryOwners(owners);
      remembered.current.set(id, opened.owner.runtimes[0]);
      const record = attachmentsRef.current.get(id);
      if (record?.state === "closed") updateAttachment(id, null);
      else if (!restored.has(id) && record?.state === "retired") updateAttachment(id, { ...record, attempt: selection });
      focusRuntime.current = id;
      setPreferences(store.current);
      if (!restored.has(id) && record?.state === "view-closed") reconnectClosedTerminal(id, record.binding, record.attempt);
      return;
    }
    const current = await localClient.inventory().catch(() => null);
    if (selection !== selectionRevision.current) return;
    setInventoryFault(current === null);
    if (!current || !historyRuntime(row, current)) {
      inventoryRef.current = null;
      setOnline(false);
      setNotice(historyUnavailable);
      return;
    }
    inventoryRef.current = current;
    setRuntimes(current.runtimes);
    setAgentPid(current.agent_pid);
    setOnline(true);
    if (restored.has(id) && store.current.views.open.includes(id)) {
      if (!savedTabWitness(id, store.current, historyRef.current, current) || !store.rememberSession(id, row.session_id, true)) return;
      focusRuntime.current = id;
      setPreferences(store.current);
      return;
    }
    await select(id, row);
  }
  async function select(id: string, historyRow?: HistoryRow) {
    if (!canCreate) return;
    cancelTerminalFocusRestore();
    const selection = advanceSelection();
    const sampled = inventoryRef.current;
    const runtime = sampled?.runtimes.find(entry => entry.runtime_id === id);
    if (!runtime || (historyRow && !historyRuntime(historyRow, sampled))) return;
    const exposure = store.exposure(id);
    const record = attachmentsRef.current.get(id);
    if (store.current.views.active === id && (exposure || externalRef.current.has(id)) &&
        !requiresTerminalReopen(record?.state) && currentAttachment(id, record?.binding ?? null, record?.attempt ?? 0).mode !== "missing") {
      focusTerminal();
      return;
    }
    const status = canCreate && (runtime.origin !== "legacy" || exposure)
      ? await localClient.createStatus(exposure?.reference).catch(() => null) : null;
    if (selection !== selectionRevision.current) return;
    const current = inventoryRef.current;
    const latest = current?.runtimes.find(entry => entry.runtime_id === id);
    if (!latest || current?.agent_pid !== sampled?.agent_pid || !sameRuntime(latest, runtime)) return;
    if (!store.refresh()) {
      setNotice("Не вдалося прочитати збережені вкладки. Повторіть відкриття.");
      return;
    }
    const refreshedHistory = historyRow && !historyRef.current.fault
      ? historyRef.current.rows?.find(row => row.session_id === historyRow.session_id)
      : undefined;
    if (historyRow && (!refreshedHistory || !historyRuntime(refreshedHistory, current))) return;
    const latestRecord = attachmentsRef.current.get(id);
    const { decision, retry } = explicitTerminalOpen(status, latest, store.exposure(id), latestRecord?.binding ?? null,
      latestRecord?.state === "closed" ? undefined : latestRecord?.state, refreshedHistory);
    if (decision === "blocked") {
      setNotice("Не вдалося підтвердити цей термінал. Оновіть запис створення.");
      return;
    }
    if (decision !== "inventory") {
      if (!showCreated(decision, "user")) return;
    } else {
      if (!store.rememberSession(id, latest.session_id, true)) return;
      approveExternal(latest);
      if (latestRecord?.state === "closed") updateAttachment(id, null);
      focusRuntime.current = id;
      setPreferences(store.current);
    }
    if (retry && latestRecord?.state === "view-closed") reconnectClosedTerminal(id, latestRecord.binding, latestRecord.attempt);
    if (retry && latestRecord?.state === "retired") updateAttachment(id, { ...latestRecord, attempt: selection });
  }
  function close(id: string) {
    cancelTerminalFocusRestore();
    advanceSelection();
    if (focusRuntime.current === id) focusRuntime.current = null;
    const result = store.close(id);
    updateAttachment(id, result === "pending" ? { binding: null, state: "closed", attempt: selectionRevision.current } : null);
    setPreferences(store.current);
    if (result === "closed") {
      setCloseFault(current => current?.runtimeId === id ? null : current);
      setNotice("Вкладку закрито. Доступні сесії можна відкрити знову зі списку.");
    } else {
      setCloseFault({ runtimeId: id, message: result === "pending" ? "Не вдалося зберегти закриття. Повторіть закриття вкладки."
        : "Вкладку закрито, але не вдалося зберегти закриття. Її можна відкрити з попередніх спроб." });
    }
  }
  function activateTab(id: string) {
    cancelTerminalFocusRestore();
    focusRuntime.current = null;
    if (id === store.current.views.active) return;
    advanceSelection();
    setViews(value => openView(value, id, value.open));
  }
  function title(id: string) {
    const saved = savedHistoryRow(id, preferences, history);
    if (saved) return historyTitle(saved);
    const known = !restored.has(id) || preferences.tabSessions?.get(id) === remembered.current.get(id)?.session_id
      ? remembered.current.get(id) : undefined;
    return known ? runtimeTitle(known) : `Сесія · ${id.slice(0, 6)}`;
  }
  function tabTitle(id: string) {
    const status = availability(id);
    if (status === "missing") return `${title(id)} · Недоступна`;
    return status === "exited" ? `${title(id)} · Завершена` : title(id);
  }
  function focusSidebar() {
    (createButton.current ?? sidebar.current?.querySelector<HTMLButtonElement>(".session-row:not(:disabled)") ?? sidebar.current)?.focus();
  }
  const changeSessionAction = useCallback((action: SessionAction | null) => {
    sessionActionRef.current = action;
    setSessionAction(action);
  }, []);

  function unresolvedStop(row: HistoryRow) {
    const tracked = stops.get(row.session_id);
    return row.unresolved_stop?.identity ?? (tracked?.disposition === "unknown" ? tracked.identity : null);
  }

  function beginSessionAction(kind: SessionAction["kind"], sessionId: string, trigger: HTMLButtonElement) {
    if (sessionActionRef.current || createDialogActive.current || historyRef.current.fault) return;
    const row = historyRef.current.rows?.find(row => row.session_id === sessionId);
    if (!row) return;
    cancelTerminalFocusRestore();
    focusRuntime.current = null;
    const context = { row, selection: selectionRevision.current, activeTab: activeId, trigger };
    if (kind === "rename") {
      changeSessionAction({ ...context, kind });
      return;
    }
    const sampled = inventoryRef.current;
    const runtime = historyRuntime(row, sampled);
    if (!row.can_stop || unresolvedStop(row) || !sampled || !runtime) return;
    const identity = { session_id: row.session_id, runtime_id: runtime.runtime_id, mutation_id: crypto.randomUUID() };
    changeSessionAction({ ...context, kind, identity, runtime, agent: sampled.agent_pid });
  }

  function actionCurrent(action: SessionAction) {
    return sessionActionRef.current === action && action.selection === selectionRevision.current &&
      action.activeTab === store.current.views.active;
  }

  function stopTargetCurrent(action: Extract<SessionAction, { kind: "stop" }>,
    rows: readonly HistoryRow[] | null, sample: Inventory | null) {
    const row = rows?.find(row => row.session_id === action.identity.session_id);
    if (!row?.can_stop || row.runtime_id !== action.identity.runtime_id ||
        row.title_revision !== action.row.title_revision || sample?.agent_pid !== action.agent) return false;
    const runtime = historyRuntime(row, sample);
    return runtime !== undefined && sameRuntime(runtime, action.runtime);
  }

  useLayoutEffect(() => {
    if (!sessionAction) return;
    if (!actionCurrent(sessionAction) || (sessionAction.kind === "stop" &&
        !stopTargetCurrent(sessionAction, history.fault ? null : history.rows, inventory))) {
      changeSessionAction(null);
      setNotice("Вибрана сесія або процес змінилися. Відкрийте дію знову.");
    }
  });

  async function saveTitle(action: SessionAction, draft: string, titleRevision: number): Promise<SessionActionFeedback | void> {
    if (!actionCurrent(action)) return;
    try {
      const result = await localClient.renameSession(action.row.session_id, crypto.randomUUID(), titleRevision, draft);
      if (!actionCurrent(action)) return;
      if (result.result === "blocked") {
        return { message: result.issue === "invalid_request"
          ? "Введіть назву від 1 до 120 символів без керівних символів." : workspaceIssueText[result.issue] };
      }
      if (result.result === "session_not_found") return { message: "Цю сесію не знайдено." };
      const snapshot = historyRef.current;
      const row = snapshot.rows?.find(row => row.session_id === result.session_id);
      if (snapshot.rows && row && row.title_revision <= result.title_revision) {
        publishHistory({ ...snapshot, rows: snapshot.rows.map(item => item === row
          ? { ...item, display_name: result.display_name, title_revision: result.title_revision } : item) });
      }
      if (result.result === "rename_conflict") {
        return { message: `Поточна назва змінилася на «${result.display_name ?? historyTitle(action.row)}». Перевірте введену назву та збережіть її знову.`,
          titleRevision: Math.max(row?.title_revision ?? 0, result.title_revision) };
      }
      changeSessionAction(null);
    } catch {
      if (actionCurrent(action)) return { message: "Не вдалося отримати відповідь. Перевірте поточну назву в історії." };
    } finally {
      void refreshHistory();
    }
  }

  async function checkStop(identity: StopIdentity, submit: boolean) {
    if (stopRequests.current.has(identity.session_id)) return;
    stopRequests.current.add(identity.session_id);
    const update = (disposition: StopOperation["disposition"], checking: boolean) =>
      setStops(current => new Map(current).set(identity.session_id, { identity, disposition, checking }));
    update("unknown", true);
    try {
      const result = await (submit ? localClient.stopSession(identity) : localClient.stopStatus(identity));
      if (result.result === "blocked") {
        update("unknown", false);
        return;
      }
      const { disposition } = result.operation;
      if (disposition === "stopped" || disposition === "already_exited") {
        const snapshot = historyRef.current;
        stoppedRuntimes.current.add(identity.runtime_id);
        updateAttachment(identity.runtime_id, null);
        publishHistory({ ...snapshot, rows: snapshot.rows?.map((row): DecodedHistoryRow =>
          row.session_id === identity.session_id && row.runtime_id === identity.runtime_id
            ? { ...row, observation: "confirmed_exited", unresolved_stop: null, can_stop: false } : row) ?? null });
      }
      update(disposition, false);
    } catch {
      update("unknown", false);
    } finally {
      stopRequests.current.delete(identity.session_id);
      void refreshHistory();
    }
  }

  async function confirmStop(action: Extract<SessionAction, { kind: "stop" }>): Promise<SessionActionFeedback | void> {
    const [rows, sample] = await Promise.all([refreshHistory(), localClient.inventory().catch(() => null)]);
    if (!actionCurrent(action)) return;
    if (!stopTargetCurrent(action, rows, sample)) {
      changeSessionAction(null);
      setNotice("Поточний процес змінився або недоступний. Відкрийте дію знову.");
      return;
    }
    changeSessionAction(null);
    void checkStop(action.identity, true);
  }

  function restoreSessionActionFocus(action: SessionAction) {
    if (sessionActionRef.current) return;
    const reachable = (target: HTMLElement | null) => target?.isConnected &&
      !target.closest(":disabled, [hidden], [inert]") && target.getClientRects().length > 0;
    if (reachable(action.trigger)) {
      action.trigger.focus();
      return;
    }
    const fallback = document.getElementById(`actions-${action.row.session_id}`);
    if (fallback && reachable(fallback)) fallback.focus();
    else focusSidebar();
  }

  function zoom(action: ZoomAction) {
    updatePreferences(value => {
      const next = zoomFont(value.fontSize, action);
      return next === value.fontSize ? value : { ...value, fontSize: next };
    });
    focusTerminal();
  }
  function handleZoomShortcut(event: KeyboardEvent<HTMLDivElement>) {
    if (!activeId || !canCreate || createDialogActive.current || sessionActionRef.current || event.defaultPrevented) return;
    const action = zoomShortcut(event.nativeEvent);
    if (!action) return;
    event.preventDefault();
    event.stopPropagation();
    zoom(action);
  }
  const historyFault = history.fault || (!historyReady && (
    history.rows !== null || serviceFault || services?.setup === "blocked" || services?.setup === "complete"
  ));
  const historyLoadingNow = historyChecking || (historyReady && history.rows === null && !historyFault);
  const unavailableSession = history.rows?.some(row =>
    sessionDiagnostics(row, !historyFault, inventory).runtime === historyUnavailable) ?? false;
  const diagnostics = serviceDiagnostics(services, providers, performance.now(), historyFault || unavailableSession, inventoryFault);
  const showServicePanel = installed && !activeId && !canCreate;
  const serviceMessage = serviceAction === "setup" ? "Налаштовуємо локальні служби…"
    : serviceAction === "repair" ? "Відновлюємо локальний агент…"
    : serviceChecking ? serviceLoading
    : serviceFault ? serviceIssues.agent_unavailable
    : services?.issue ? serviceIssues[services.issue]
    : serviceResult;
  function recheck() {
    if (serviceAction !== null) return;
    void inspectServices("check");
    if (historyReady) void refreshHistory();
  }

  const serviceControls = (primary: boolean) => <div className={`terminal-controls${primary ? " setup-controls" : ""}`}>
    {diagnostics.setup && <button className="setup-action"
      disabled={serviceAction !== null} onClick={() => void inspectServices("setup")}>Налаштувати локальні служби</button>}
    {(diagnostics.recheck || serviceFault) && <button aria-disabled={serviceAction !== null} onClick={recheck}>Перевірити знову</button>}
    {diagnostics.repair && <button disabled={serviceAction !== null || createOpen}
      onClick={() => void inspectServices("repair")}>Відновити агент</button>}
  </div>;
  const groups = groupHistory(history.rows ?? []);
  const historyState = historyPresentation(history.rows, historyFault, views.open.length);
  const activeSessionId = activeId ? (preferences.tabSessions?.get(activeId) ?? historyOwners.get(activeId)?.sessionId ?? expected?.sessionId ??
    runtimes.find(runtime => runtime.runtime_id === activeId)?.session_id) : undefined;
  const activeRow = history.rows?.find(row => row.session_id === activeSessionId && row.runtime_id === activeId);
  const activeAvailability = activeId ? availability(activeId) : null;
  const activeRuntimeStatus = activeRow ? sessionDiagnostics(activeRow, !historyFault, inventory).runtime
    : runtimeStatus(activePanel?.exited === true || activeAvailability === "exited", activeAvailability === "live");
  return <div ref={app} className={`app${localDesktop ? " desktop" : ""}${activeId ? " has-session" : ""}${expanded && activeId && !showServicePanel ? " expanded" : ""}`}
    onPointerDownCapture={event => {
      const intent = fullscreenFocus.current;
      const target = event.nativeEvent.target;
      if (!intent || !(target instanceof Node) || intent.button.contains(target)) return;
      cancelTerminalFocusRestore();
      if (!intent.target?.contains(target)) intent.target = null;
    }} onFocusCapture={event => {
      const intent = fullscreenFocus.current;
      const target = event.nativeEvent.target;
      if (intent && target instanceof HTMLElement && target !== intent.button && target !== intent.original) {
        cancelTerminalFocusRestore();
        intent.target = target;
      }
    }}>
    <header className="titlebar"><strong>Remote Sessions</strong><span className="badge">Локальні сесії</span><span className="connection-badge">{online ? "● Підключено" : "○ Немає з’єднання"}</span></header>
    <div className="workspace">
      <aside className="sidebar" ref={sidebar} tabIndex={-1} aria-label="Сесії на Mac">
        <div className="host-label">
          <strong>Цей Mac</strong>
          {installed ? <>
            <div className="local-diagnostics" role="status">
              <div>Агент · {diagnostics.agent}</div>
              <div>Виділений tmux · {diagnostics.tmux}</div>
              {diagnostics.tmuxVersions && <small>{diagnostics.tmuxVersions}</small>}
              <div>Claude Code · {diagnostics.providers.claude_code}</div>
              <div>Codex · {diagnostics.providers.codex}</div>
              {services?.agent_ready && !services.catalog_ready && <div>Сховище сесій · Недоступне</div>}
              {!showServicePanel && serviceMessage && <small>{serviceMessage}</small>}
              {inventoryFault && canCreate && <small>Не вдалося перевірити запущені процеси.</small>}
            </div>
            {!showServicePanel && serviceControls(false)}
          </> : <small>{online ? "Локальне керування" : "Очікуємо агента"}</small>}
        </div>
        <h1>Сесії</h1>
        {canCreate && <button className="session-row" ref={createButton} onClick={() => changeDialog(true)}>
          {installed ? "Створити локальну сесію" : "Створити сесію…"}
        </button>}
        {installed ? <div className="session-history" role="region" aria-label="Історія сесій" tabIndex={0}>
          {historyLoadingNow && <p role="status">{historyLoading}</p>}
          {historyFault && <p role="status">{historyCheckFailed}</p>}
          {groups.map(group => <div key={group.workspaceId ?? "unavailable"}>
            {(history.rows?.length ?? 0) > 1 && <h2 style={{ overflowWrap: "anywhere" }}>{group.label ?? workspaceUnavailable}</h2>}
            {group.rows.map(row => {
              const session = sessionDiagnostics(row, !historyFault, inventory);
              const menuOpen = actionsSession === row.session_id;
              const pendingStop = unresolvedStop(row);
              const canOpen = session.open && !pendingStop && (row.origin === "enrolled_w1" ? historyReady : canCreate);
              const stop = stops.get(row.session_id);
              const stopMessage = stop?.checking ? "Перевіряємо зупинку…"
                : pendingStop ? stopMessages.unknown : stop ? stopMessages[stop.disposition] : "";
              return <div key={row.session_id}>
                <div style={{ display: "grid", gridTemplateColumns: "minmax(0, 1fr) auto", alignItems: "center" }}>
                  <button className="session-row" disabled={!canOpen}
                    aria-current={activeSessionId === row.session_id ? "true" : undefined}
                    onClick={() => { setActionsSession(null); void openHistory(row.session_id); }}>
                    <span className="session-icon" aria-hidden="true">›_</span>
                    <span style={{ minWidth: 0, overflowWrap: "anywhere" }}>
                      <strong>{historyTitle(row)}</strong>
                      <small>{historyProvider(row)} · {row.workspace_label ?? workspaceUnavailable}</small>
                      <small>{session.runtime}{canOpen ? " · Відкрити" : ""}</small>
                    </span>
                  </button>
                  <button type="button" id={`actions-${row.session_id}`}
                    aria-label={`Дії сесії «${historyTitle(row)}»`} aria-expanded={menuOpen}
                    aria-controls={menuOpen ? `actions-list-${row.session_id}` : undefined}
                    onClick={() => setActionsSession(menuOpen ? null : row.session_id)}>⋯</button>
                </div>
                {menuOpen && <div id={`actions-list-${row.session_id}`} className="terminal-controls"
                  style={{ flexDirection: "column", alignItems: "stretch", padding: "0 8px 8px" }}>
                  <button type="button" disabled={historyFault}
                    onClick={event => beginSessionAction("rename", row.session_id, event.currentTarget)}>Перейменувати сесію…</button>
                  {session.stop && !pendingStop && <button type="button" style={{ color: destructiveColor }}
                    onClick={event => beginSessionAction("stop", row.session_id, event.currentTarget)}>Зупинити процес…</button>}
                </div>}
                {stopMessage && <div style={{ padding: "0 8px 8px", overflowWrap: "anywhere" }}>
                  <small role="status">{stopMessage}</small>
                  {pendingStop && <button type="button" disabled={stop?.checking}
                    onClick={() => void checkStop(pendingStop, false)}>Оновити стан зупинки</button>}
                </div>}
              </div>;
            })}
          </div>)}
        </div> : <>
        {runtimes.length === 0 && <p className="sidebar-note">{online ? "Поки немає запущених сесій." : "Список з’явиться після підключення."}</p>}
        {runtimes.map(runtime => <button className="session-row" key={runtime.runtime_id} disabled={!online} aria-current={views.active === runtime.runtime_id ? "true" : undefined} onClick={() => void select(runtime.runtime_id)}>
          <span className="session-icon" aria-hidden="true">›_</span><span><strong>{runtimeTitle(runtime)}</strong><small>{runtime.exited ? "Завершена" : online ? "Працює" : "Стан невідомий"}</small></span>
        </button>)}
        </>}
        <p className="sidebar-note">Закриття вкладки не зупиняє процес. Натисніть у терміналі, щоб вводити команди.</p>
      </aside>
      <main className="main">
        <SessionTabs views={views} title={tabTitle} onFocusTab={() => {
          cancelTerminalFocusRestore();
          focusRuntime.current = null;
        }}
          onActivate={activateTab} onMove={(id, direction) => {
            cancelTerminalFocusRestore();
            setViews(value => moveView(value, id, direction));
          }}
          onClose={close} onEmptyFocus={focusSidebar} />
        <button className="back-button" onClick={() => {
          cancelTerminalFocusRestore();
          focusRuntime.current = null;
          advanceSelection();
          setViews(value => ({ ...value, active: null }));
          requestAnimationFrame(focusSidebar);
        }}>← Усі сесії</button>
        <div className="session-content" onKeyDownCapture={handleZoomShortcut}>
          {showServicePanel ? <section className="empty-state" aria-label="Локальні служби"
            style={{ minHeight: 0, minWidth: 0, padding: "24px", overflowWrap: "anywhere" }}>
            <h2>Локальні служби</h2>
            {services?.setup === "required" && <p>Налаштування реєструє локальний агент і виділений tmux. Вони працюють незалежно, тому закриття застосунку не зупиняє сесії.</p>}
            {(serviceMessage || !services) && <p role="status">{serviceMessage || serviceLoading}</p>}
            {serviceControls(true)}
          </section> : <>
          <TerminalToolbar title={activeId ? title(activeId) : undefined} fontSize={fontSize} expanded={expanded}
            runtimeStatus={activeRuntimeStatus} mounted={activePanel?.mounted}
            onRecheck={installed && activeRuntimeStatus === historyUnavailable ? recheck : undefined}
            checking={serviceAction !== null}
            nativeWindow={localDesktop} onZoom={zoom} onExpand={() => {
              updatePreferences(value => ({ ...value, expanded: !value.expanded }));
              focusTerminal();
            }} onReturnFocus={activeId ? focusTerminal : focusSidebar} onFullscreenExit={captureFullscreenFocus} />
          {panels.map(({ id, mounted, previousBinding, attempt, exited }) => <section key={id} ref={id === activeId ? panel : undefined}
            id={`panel-${id}`} tabIndex={-1} hidden={id !== activeId} className={id === activeId ? "session-panel" : undefined}
            role="tabpanel" aria-labelledby={`tab-${id}`}>
            <PanelTerminal runtimeId={id} label={`Термінал ${title(id)}`}
              fontSize={fontSize} mounted={mounted} previousBinding={previousBinding} attempt={attempt}
              currentAttachment={currentAttachment} onBinding={onBinding} onReconnectClosed={reconnectClosedTerminal}
              onRequestControl={requestRestoredControl} onReleaseControl={releaseRestoredControl} />
            {!mounted.key && id === activeId && <div className="empty-state">
                <h2>{exited ? "Сесія завершена"
                  : installed && historyLoadingNow ? historyLoading
                  : mounted.mode === "pending" ? "Перевіряємо запис сесії"
                  : installed ? "Сесія тимчасово недоступна"
                  : mounted.mode === "offline" ? "Агент недоступний" : "Сесію не підтверджено"}</h2>
                <p>{exited ? "Процес завершився. Створіть нову сесію для нового запуску."
                  : mounted.mode === "offline" ? "Вкладка збережена. Оновимо стан після підключення."
                  : "Вкладка збережена. Стан сесії оновиться, якщо вона з’явиться у списку."}</p>
            </div>}
          </section>)}
          {!activeId && (installed ? <div className="empty-state">
            {historyLoadingNow && <p role="status">{historyLoading}</p>}
            {historyState === "unavailable" && <p role="status">{historyCheckFailed}</p>}
            {historyState === "empty" && !historyChecking && <><h2>Ще немає сесій</h2>
              <p>Створіть локальну сесію, щоб почати роботу. Вона залишиться в історії після завершення процесу.</p>
              <button onClick={() => changeDialog(true)}>Створити локальну сесію</button></>}
            {historyState === "populated" && <p>Виберіть сесію ліворуч.</p>}
            {historyState === "no_tabs" && <><h2>Немає відкритих вкладок</h2>
              <p>Виберіть сесію ліворуч; закриття вкладки не зупиняє процес.</p></>}
          </div> : <div className="empty-state"><h2>Відкрий сесію зі списку</h2>
            <p>{isTauri() ? "Наявні сесії можна переглядати у вкладках." : "Браузерний перегляд не має доступу до локальних процесів."}</p></div>)}
          </>}
        </div>
        <footer><span>{serviceResult || (showServicePanel ? "Локальні служби" : message)}</span></footer>
      </main>
    </div><div className="notice" role="status">{closeFault?.message ?? notice}</div>
    {createOpen && <CreateSessionDialog onDismiss={() => changeDialog(false)} onOpen={openCreated}
      captureSubmission={captureSubmission} returnFocus={createButton} connection={connection} />}
    {sessionAction && <SessionActionDialog action={sessionAction}
      onConfirm={(draft, revision) => sessionAction.kind === "rename" ? saveTitle(sessionAction, draft, revision) : confirmStop(sessionAction)}
      onDismiss={() => changeSessionAction(null)} onReturnFocus={() => restoreSessionActionFocus(sessionAction)} />}
  </div>;
}
