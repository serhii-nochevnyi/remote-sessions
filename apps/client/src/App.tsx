import { useCallback, useEffect, useLayoutEffect, useRef, useState } from "react";
import type { ComponentProps, KeyboardEvent } from "react";
import { invoke, isTauri } from "@tauri-apps/api/core";
import { TerminalView } from "./TerminalView";
import { TerminalToolbar } from "./TerminalToolbar";
import type { FullscreenExitFocus } from "./TerminalToolbar";
import { CreateSessionDialog } from "./CreateSessionDialog";
import { SessionTabs } from "./SessionTabs";
import { beginTerminalReconnect, bindManagedHistoryProvider, cancelTerminalReconnect, canRestoreTerminalFocus, explicitTerminalOpen, historyRuntime, historyWorkspaceGroups, inventoryOpen, managedHistoryProviderMismatch, matchesTerminalHistory, moveView, openView,
  confirmTerminalStop, refreshTerminalRecord, requiresTerminalReopen, restoredTerminalPanel, restoreFullscreenExitFocus, sameHistoryClaim, sameRunningHistoryClaim, sameRuntime, savedInventoryRuntime, terminalHistoryRow, terminalPanel,
  updateTerminalRecord, selectW1History, verifiedLabSavedTab, verifiedSavedTab, viewAvailability, w1HistoryInventory } from "./session-state.ts";
import type { BoundTerminal, HistoryClaim, MountedTerminal, SessionViews, TerminalAttachmentIntent, TerminalBindingState, TerminalFocusTarget, TerminalRecord, W1HistoryIntent } from "./session-state.ts";
import { createdRuntime, PresentationStore, savedTab, zoomFont, zoomShortcut } from "./presentation-preferences.ts";
import type { ZoomAction } from "./presentation-preferences.ts";
import { localClient, runtimeTitle, TerminalDelivery, validSessionTitle, workspaceIssueText } from "./local-client";
import type { CreateStatus, DesktopSessionHistoryRow, Inventory, LocalCreate, ProviderReadiness, RuntimeInfo, SessionHistoryRow, StopIdentity } from "./local-client";
import { historyStopPresentation, localDiagnostics, matchesStopHistory, recoveryActions } from "./local-product.ts";
import type { LocalServiceStatus, StopClaim } from "./local-product.ts";
import "./App.css";

const serviceIssues = {
  bundle_unavailable: "Ресурси локальних служб недоступні. Відкрийте встановлений Remote Sessions і повторіть перевірку.",
  tmux_required: "Потрібен tmux 3.8. Установіть його в стандартний каталог або ~/.local/bin і повторіть перевірку.",
  state_unsafe: "Не вдалося підтвердити локальні файли служб. Перевірте доступ до папок Application Support і LaunchAgents та повторіть перевірку.",
  setup_incomplete: "Налаштування локальних служб не завершено.",
  label_occupied: "Не вдалося підтвердити реєстрацію локальних служб. Перевірте стан служб і повторіть перевірку.",
  catalog_blocked: "Сховище сесій недоступне. Перевірте доступ до локального сховища й повторіть перевірку.",
  tmux_unavailable: "Виділений tmux не готовий. Повторіть перевірку його стану.",
  agent_unavailable: "Агент недоступний. Повторіть перевірку або відновіть локальну службу; запис сесії та процеси tmux збережено.",
  repair_unverified: "Не вдалося підтвердити відновлення агента. Повторіть перевірку стану локальних служб.",
  action_busy: "Локальні служби вже налаштовуються. Дочекайтеся завершення й повторіть перевірку.",
} as const;

const serviceCommands = {
  check: "local_service_status",
  setup: "local_setup_services",
  repair: "local_repair_agent",
} as const;
type ServiceAction = keyof typeof serviceCommands;

type WifiAddress = { readonly interface: string; readonly index: number; readonly address: string };
type WifiOwnerRequest = { readonly op: "status" | "disable" }
  | { readonly op: "enable"; readonly selection: WifiAddress };
type WifiOwnerReply = {
  readonly candidates: readonly WifiAddress[];
  readonly endpoint: string | null;
  readonly issue: keyof typeof wifiIssues | null;
};

const wifiIssues = {
  address_unavailable: "Вибрана адреса Wi-Fi більше не доступна.",
  already_enabled: "Спочатку вимкніть поточний порт Wi-Fi.",
  bind_failed: "Не вдалося відкрити порт на вибраній адресі.",
  interface_lost: "Підключення Wi-Fi або його адреса змінилися. Порт закрито.",
  listener_failed: "Порт Wi-Fi закрито через помилку з’єднання.",
} as const;

function wifiAddressKey(address: WifiAddress): string {
  return `${address.interface}/${address.index}/${address.address}`;
}

function WifiListenerControls() {
  const [status, setStatus] = useState<WifiOwnerReply | null>(null);
  const [selection, setSelection] = useState("");
  const [busy, setBusy] = useState(false);
  const [unavailable, setUnavailable] = useState(false);
  const mutation = useRef(false);
  const revision = useRef(0);

  const exchange = useCallback(async (request: WifiOwnerRequest) => {
    if (mutation.current) return;
    const changing = request.op !== "status";
    if (changing) {
      mutation.current = true;
      setBusy(true);
    }
    const current = ++revision.current;
    try {
      const reply = await invoke<WifiOwnerReply>("wifi_owner_listener", { request });
      if (current !== revision.current) return;
      setStatus(reply);
      setUnavailable(false);
      setSelection(previous => reply.candidates.some(address => wifiAddressKey(address) === previous) ? previous : "");
    } catch {
      if (current === revision.current) setUnavailable(true);
    } finally {
      if (changing && current === revision.current) {
        mutation.current = false;
        setBusy(false);
      }
    }
  }, []);

  useEffect(() => {
    let active = true;
    let timer: ReturnType<typeof setTimeout> | undefined;
    const refresh = async () => {
      await exchange({ op: "status" });
      if (active) timer = setTimeout(() => void refresh(), 2_000);
    };
    void refresh();
    return () => {
      active = false;
      revision.current += 1;
      clearTimeout(timer);
    };
  }, [exchange]);

  const selected = status?.candidates.find(address => wifiAddressKey(address) === selection);
  const endpoint = status?.endpoint;
  const message = unavailable ? "Не вдалося перевірити стан порту Wi-Fi."
    : endpoint ? `Порт Wi-Fi відкрито · ${endpoint}`
    : status?.issue ? wifiIssues[status.issue]
    : status?.candidates.length === 0 ? "Немає доступних приватних адрес Wi-Fi."
    : status ? "Порт Wi-Fi закрито." : "Перевіряємо адреси Wi-Fi…";
  return <section aria-label="Приватний Wi-Fi" style={{ marginTop: 12 }}>
    {status && status.candidates.length > 0 && <>
      <label htmlFor="wifi-owner-address">Приватна адреса Wi-Fi</label>
      <select id="wifi-owner-address" value={selection} style={{ display: "block", width: "100%" }}
        disabled={busy || unavailable || !!endpoint}
        onChange={event => setSelection(event.currentTarget.value)}>
        <option value="">Виберіть адресу</option>
        {status.candidates.map(address => {
          const key = wifiAddressKey(address);
          return <option key={key} value={key}>{address.address} · {address.interface}</option>;
        })}
      </select>
    </>}
    <small role="status">{message}</small>
    <div className="terminal-controls">
      <button type="button" disabled={busy || unavailable || !!endpoint || !selected}
        onClick={() => selected && void exchange({ op: "enable", selection: selected })}>Увімкнути</button>
      <button type="button" disabled={busy || (!endpoint && !unavailable)}
        onClick={() => void exchange({ op: "disable" })}>Вимкнути</button>
    </div>
  </section>;
}

function serviceReady(status: LocalServiceStatus | null): boolean {
  return status?.setup === "lab" || (status?.setup === "complete" && status.agent_ready &&
    status.tmux_binary_ready && status.tmux_server_ready && status.catalog_ready && status.issue === null);
}

function catalogOnlyFault(status: LocalServiceStatus | null): boolean {
  return status?.setup === "complete" && status.issue === "catalog_blocked" &&
    status.agent_ready && status.tmux_binary_ready && status.tmux_server_ready && !status.catalog_ready;
}

const unknownWorkspace = "Робоча папка недоступна";
const historyStatus = {
  running: "Працює",
  confirmed_exited: "Завершена",
  unavailable: "Тимчасово недоступна",
  stopped: "Процес зупинено.",
} as const;

function historyTitle(row: SessionHistoryRow) {
  return row.display_name ?? `Сесія · ${row.session_id.slice(0, 8)}`;
}

function historyProvider(row: SessionHistoryRow) {
  return row.provider === "claude_code" ? "Claude Code" : row.provider === "codex" ? "Codex" : "Провайдер невідомий";
}

type SessionAction = {
  readonly row: DesktopSessionHistoryRow;
  readonly trigger: HTMLButtonElement;
  readonly fallback: HTMLElement | null;
  readonly selection: number;
} & ({ readonly kind: "rename" } | {
  readonly kind: "stop";
  readonly operation: StopIdentity;
  readonly runtime: RuntimeInfo;
  readonly agentPid: number;
});

interface RenameFeedback {
  readonly message: string;
  readonly revision?: number;
  readonly refreshRequired?: boolean;
}

const invalidTitle = "Введіть від 1 до 120 символів без керівних знаків.";
const stopUnconfirmed = "Зупинку процесу не підтверджено.";

interface PendingStop extends StopClaim {
  readonly claim: DesktopSessionHistoryRow;
  readonly binding?: BoundTerminal;
  readonly dispatchedAfter?: number;
}

function SessionActionDialog({ action, onDismiss, onRename, onStop }: {
  readonly action: SessionAction;
  readonly onDismiss: () => void;
  readonly onRename: (title: string, revision: number) => Promise<RenameFeedback | undefined>;
  readonly onStop: () => Promise<void>;
}) {
  const dialog = useRef<HTMLDialogElement>(null);
  const initialFocus = useRef<HTMLInputElement>(null);
  const cancel = useRef<HTMLButtonElement>(null);
  const submitting = useRef(false);
  const [working, setWorking] = useState(false);
  const [feedback, setFeedback] = useState<RenameFeedback>();
  const [revision, setRevision] = useState(action.row.title_revision);
  const title = historyTitle(action.row);
  const [draft, setDraft] = useState(title);
  const rename = action.kind === "rename";

  useLayoutEffect(() => {
    const element = dialog.current;
    const summary = action.trigger.closest("details")?.querySelector("summary");
    element?.showModal();
    (initialFocus.current ?? cancel.current)?.focus();
    return () => {
      element?.close();
      requestAnimationFrame(() => {
        if (document.querySelector("dialog[open]")) return;
        const target = [action.trigger, summary, action.fallback].find(candidate =>
          candidate?.isConnected && !candidate.matches(":disabled") && candidate.getClientRects().length);
        target?.focus();
      });
    };
  }, [action]);

  async function submit() {
    if (submitting.current || feedback?.refreshRequired) return;
    if (rename && !validSessionTitle(draft)) {
      setFeedback({ message: invalidTitle });
      return;
    }
    submitting.current = true;
    if (!rename || document.activeElement?.matches('button[type="submit"]')) {
      (rename ? initialFocus.current : cancel.current)?.focus();
    }
    setWorking(true);
    setFeedback(undefined);
    try {
      if (!rename) {
        await onStop();
        return;
      }
      const next = await onRename(draft.trim(), revision);
      if (next?.revision !== undefined) setRevision(next.revision);
      setFeedback(next);
    } finally {
      submitting.current = false;
      setWorking(false);
    }
  }

  const cancelButton = <button ref={cancel} type="button" onClick={onDismiss}>{rename ? "Скасувати" : "Не зупиняти процес"}</button>;
  return <dialog ref={dialog} aria-labelledby="session-action-title" aria-describedby={rename ? undefined : "stop-description"}
    onCancel={event => { event.preventDefault(); onDismiss(); }}
    onKeyDown={event => {
      if (event.key !== "Tab") return;
      const controls = event.currentTarget.querySelectorAll<HTMLElement>("input, button:not(:disabled)");
      const first = controls[0];
      const last = controls[controls.length - 1];
      const edge = event.shiftKey ? first : last;
      if (document.activeElement === edge) {
        event.preventDefault();
        (event.shiftKey ? last : first)?.focus();
      }
    }}
    style={{ color: "inherit", background: "var(--surface)", border: "1px solid var(--border)",
      borderRadius: 12, padding: 24, width: "min(34rem, calc(100vw - 32px))", boxSizing: "border-box", overflowWrap: "anywhere" }}>
    <h2 id="session-action-title" style={{ marginTop: 0 }}>{rename ? "Перейменувати сесію" : `Зупинити «${title}»?`}</h2>
    <form onSubmit={event => { event.preventDefault(); void submit(); }}>
      {rename ? <>
        <label htmlFor="rename-session-title">Назва сесії</label>
        <input ref={initialFocus} id="rename-session-title" type="text" value={draft} readOnly={working}
          style={{ display: "block", width: "100%", boxSizing: "border-box" }}
          onChange={event => {
            if (submitting.current) return;
            setDraft(event.currentTarget.value);
            if (!feedback?.refreshRequired) setFeedback(undefined);
          }} />
        {feedback && <p role="alert">{feedback.message}</p>}
      </> : <>
        <p id="stop-description">Буде зупинено лише поточний перевірений процес. Запис сесії залишиться в історії; закриття вкладки процес не зупиняє.</p>
        {working && <p role="status">Перевіряємо поточний процес…</p>}
      </>}
      <div className="terminal-controls" style={{ marginTop: 16, flexWrap: "wrap" }}>
        {cancelButton}
        {rename ? <button type="submit" disabled={working || feedback?.refreshRequired}>Зберегти</button>
          : <button type="submit" disabled={working} style={{ color: "light-dark(#a12626, #f2a5a5)" }}>Зупинити процес</button>}
      </div>
    </form>
  </dialog>;
}

interface FullscreenFocusIntent {
  readonly button: HTMLButtonElement;
  readonly original: HTMLTextAreaElement | undefined;
  keepTerminal: boolean;
  target: HTMLElement | null;
}

interface W1Restoration {
  readonly runtimeId: string;
  readonly sessionId: string;
  readonly selection: number;
  readonly record: TerminalRecord | undefined;
  awaitingInventory: boolean;
}

interface LocalHistoryClaim {
  readonly row: SessionHistoryRow;
  readonly revision: object;
  invalidated: boolean;
}

interface HistoryObservation {
  readonly rows: ReadonlyMap<string, DesktopSessionHistoryRow>;
  readonly revision: object;
  readonly sequence: number;
}

interface LocalHistoryOpen {
  readonly claim: LocalHistoryClaim;
  readonly admission: NonNullable<TerminalAttachmentIntent["historyAdmission"]>;
  selection: number;
}

interface ManagedRestoration {
  readonly claim: HistoryClaim;
  revision: object;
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
  const [menuSession, setMenuSession] = useState<string | null>(null);
  const [sessionAction, setSessionAction] = useState<SessionAction | null>(null);
  const actionCurrent = useRef<SessionAction | null>(null);
  const [pendingStops, setPendingStops] = useState<ReadonlyMap<string, PendingStop>>(() => new Map());
  const pendingStopsRef = useRef(pendingStops);
  const publishPendingStops = useCallback((next: ReadonlyMap<string, PendingStop>) => {
    pendingStopsRef.current = next;
    setPendingStops(next);
  }, []);
  const statusReads = useRef(new Set<string>());
  const localDesktop = isTauri() && navigator.userAgent.includes("Macintosh");
  const [services, setServices] = useState<LocalServiceStatus | null>(null);
  const [providers, setProviders] = useState<ProviderReadiness | null>(null);
  const currentServices = useRef<LocalServiceStatus | null>(null);
  const providerRequest = useRef<object | null>(null);
  const [serviceAction, setServiceAction] = useState<ServiceAction | null>(null);
  const [serviceFault, setServiceFault] = useState(false);
  const [serviceResult, setServiceResult] = useState("");
  const serviceRequest = useRef<{ readonly action: ServiceAction; readonly background: boolean } | null>(null);
  const canCreate = localDesktop && serviceReady(services) && serviceAction !== "setup" && serviceAction !== "repair";
  const canObserveInventory = canCreate || (localDesktop && catalogOnlyFault(services));
  const actionsReady = useCallback(() => localDesktop && serviceReady(currentServices.current) &&
    (!serviceRequest.current || serviceRequest.current.action === "check"), [localDesktop]);
  const recheckRestoration = useRef<W1Restoration | null>(null);
  const diagnosticInventory = useRef<{ restoration: W1Restoration | null } | null>(null);
  const [inventoryRecheck, setInventoryRecheck] = useState(0);
  const selectingLocalHistory = useRef<LocalHistoryClaim | null>(null);
  const localHistoryOpens = useRef(new Map<string, LocalHistoryOpen>());
  const managedRestorations = useRef(new Map<string, ManagedRestoration>());
  const localRestoreAfterHistory = useRef<number | null>(null);
  const historySequence = useRef(0);
  const historyLivenessRevision = useRef<{ initial?: true }>({ initial: true });
  const historyCurrent = useRef<HistoryObservation | null>(null);
  const historyIsCurrent = useCallback(() => actionsReady() &&
    historyCurrent.current?.revision === historyLivenessRevision.current, [actionsReady]);
  const publishHistoryClaims = useCallback((observation: HistoryObservation | null) => {
    historyCurrent.current = observation;
    const current = observation?.rows;
    const revalidate = (claim: LocalHistoryClaim) => {
      if (!sameRunningHistoryClaim(current?.get(claim.row.session_id), claim.row)) claim.invalidated = true;
    };
    if (selectingLocalHistory.current) revalidate(selectingLocalHistory.current);
    for (const { claim } of localHistoryOpens.current.values()) revalidate(claim);
    for (const restoration of managedRestorations.current.values()) {
      const row = current?.get(restoration.claim.session_id);
      if (row?.observation !== "running" || !sameHistoryClaim(row, restoration.claim)) restoration.revision = {};
    }
  }, []);
  const advanceHistoryRevision = useCallback(() => {
    historyLivenessRevision.current = {};
    publishHistoryClaims(null);
  }, [publishHistoryClaims]);
  const inspectServices = useCallback(async (action: ServiceAction, mode: "foreground" | "background" | "initial" = "foreground",
    restoration: W1Restoration | null = null) => {
    const background = mode === "background";
    const allowed = recoveryActions(currentServices.current);
    if ((action === "setup" && !allowed.setup) ||
        (action === "repair" && (!allowed.repair || createDialogActive.current))) return;
    if (serviceRequest.current && (background || !serviceRequest.current.background)) return;
    const request = { action, background };
    serviceRequest.current = request;
    providerRequest.current = request;
    if (action !== "check") advanceHistoryRevision();
    if (!background) {
      setServiceAction(action);
      setServiceResult("");
      setProviders(null);
    }
    try {
      const status = await invoke<LocalServiceStatus>(serviceCommands[action]);
      if (serviceRequest.current !== request) return;
      if ((action === "check" || (action === "repair" && serviceReady(status))) && mode === "foreground" &&
          (serviceReady(status) || catalogOnlyFault(status)) &&
          ((restoration && !restoration.record && recheckRestoration.current === restoration) ||
            (!serviceReady(currentServices.current) && !catalogOnlyFault(currentServices.current)))) {
        diagnosticInventory.current = { restoration: recheckRestoration.current === restoration ? restoration : null };
        setInventoryRecheck(revision => revision + 1);
      }
      // Recheck refreshes service readiness. History started before a fault can only supply display rows.
      const previous = currentServices.current;
      if (action !== "check" || !serviceReady(status) ||
          (!serviceReady(previous) && !historyLivenessRevision.current.initial) ||
          (previous && (previous.setup === "lab") !== (status.setup === "lab"))) advanceHistoryRevision();
      currentServices.current = status;
      setServices(status);
      setServiceFault(false);
      if (action !== "check" && serviceReady(status)) {
        setServiceResult(action === "setup" ? "Локальні служби налаштовано." : "Агент відновлено.");
      } else if (!serviceReady(status)) {
        setServiceResult("");
      }
    } catch {
      if (serviceRequest.current !== request) return;
      advanceHistoryRevision();
      currentServices.current = null;
      setServices(null);
      setServiceFault(true);
      setServiceResult("");
    } finally {
      if (serviceRequest.current === request) {
        serviceRequest.current = null;
        if (!background) setServiceAction(null);
      }
    }
    if (providerRequest.current !== request) return;
    if (currentServices.current?.setup === "lab") {
      setProviders(null);
      return;
    }
    const readiness = await localClient.providerReadiness().catch(() => null);
    if (providerRequest.current === request) setProviders(readiness);
  }, [advanceHistoryRevision]);
  useEffect(() => {
    if (localDesktop) void inspectServices("check", "initial");
    return () => {
      serviceRequest.current = null;
      providerRequest.current = null;
    };
  }, [localDesktop, inspectServices]);
  useEffect(() => {
    if (!canObserveInventory || services?.setup !== "complete") return;
    const timer = setInterval(() => void inspectServices("check", "background"), 5000);
    return () => clearInterval(timer);
  }, [canObserveInventory, services?.setup, inspectServices]);
  const [store] = useState(() => new PresentationStore());
  const [preferences, setPreferences] = useState(store.current);
  const { views, fontSize, expanded } = preferences;
  const [runtimes, setRuntimes] = useState<readonly RuntimeInfo[]>([]);
  const remembered = useRef(new Map<string, RuntimeInfo>());
  const inventoryRef = useRef<Inventory | null>(null);
  const inventorySequence = useRef(0);
  const appliedInventory = useRef(0);
  const installed = localDesktop && services?.setup !== "lab";
  const [history, setHistory] = useState<{
    rows: readonly DesktopSessionHistoryRow[] | null;
    fault: string | null;
    revision: object | null;
  }>({ rows: null, fault: null, revision: null });
  const historyConflicts = useRef({ sessions: new Set<string>(), runtimes: new Set<string>() });
  const historyRequest = useRef<object | null>(null);
  const contestedStopViews = useRef(new Set<BoundTerminal>());
  const providerFencedViews = useRef(new WeakSet<BoundTerminal>());
  const [w1Intents, setW1Intents] = useState<ReadonlyMap<string, W1HistoryIntent>>(() => new Map());
  const w1IntentsRef = useRef(w1Intents);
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
  const isCurrentRestoration = useCallback((attempt: W1Restoration) =>
    recheckRestoration.current === attempt && attempt.selection === selectionRevision.current &&
    attachmentsRef.current.get(attempt.runtimeId) === attempt.record &&
    store.current.views.active === attempt.runtimeId && store.isRestored(attempt.runtimeId) &&
    savedTab(store.current, attempt.runtimeId).sessionId === attempt.sessionId, [store]);
  const deferW1Restoration = useCallback((id: string, selection: number, awaitMissingInventory = false): W1Restoration | null => {
    const tab = savedTab(store.current, id);
    if (!tab.sessionId || !store.isRestored(id) || currentServices.current?.setup === "lab") return null;
    const row = historyCurrent.current?.rows.get(tab.sessionId);
    const record = attachmentsRef.current.get(id);
    if (record ? record.state !== "retired" || !record.binding.identity.historySourceId : row && row.origin !== "enrolled_w1") return null;
    return { runtimeId: id, sessionId: tab.sessionId, selection, record, awaitingInventory: !record && awaitMissingInventory };
  }, [store]);
  const verifyRestored = useCallback((id: string, observed: Inventory | null, record?: TerminalRecord, explicitOpen = false) => {
    const tab = savedTab(store.current, id);
    const exposure = store.exposure(id);
    if (currentServices.current?.setup === "lab") {
      return verifiedLabSavedTab(tab, observed, exposure, externalRef.current.get(id));
    }
    const restoration = managedRestorations.current.get(id);
    const allowLocalHistory = localRestoreAfterHistory.current === null || explicitOpen ||
      (record?.state === "bound" && record.binding.identity.agentPid === observed?.agent_pid);
    const historyRows = historyCurrent.current?.rows ?? null;
    const verified = allowLocalHistory
      ? verifiedSavedTab(tab, historyRows, observed, exposure, restoration?.claim)
      : verifiedSavedTab(tab, historyRows, observed, exposure, restoration?.claim, false);
    if (verified?.managedClaim && record?.state === "retired" && !explicitOpen) return;
    const deferred = recheckRestoration.current;
    if (verified?.inventory.sourceId && deferred?.runtimeId === id && isCurrentRestoration(deferred)) return;
    return verified;
  }, [isCurrentRestoration, store]);
  const migrateSavedTabs = useCallback(() => {
    const lab = currentServices.current?.setup === "lab";
    if (lab ? !actionsReady() : !historyIsCurrent()) return;
    const before = store.current;
    for (const id of before.views.open) {
      if (lab && id !== before.views.active) continue;
      if (!store.isRestored(id)) continue;
      const tab = savedTab(before, id);
      const verified = verifyRestored(id, inventoryRef.current);
      if (!verified) continue;
      if (verified.managedClaim && !managedRestorations.current.has(id)) {
        managedRestorations.current.set(id, { claim: verified.managedClaim, revision: {} });
      }
      if (tab.sessionId === null || (!tab.provider && verified.identity.provider)) {
        store.remember(verified.runtime, verified.identity.provider ?? undefined);
      }
    }
    if (store.current !== before) setPreferences(store.current);
  }, [actionsReady, historyIsCurrent, store, verifyRestored]);
  const refreshHistory = useCallback(async (mode: "background" | "explicit" | "foreground" = "foreground") => {
    const inLab = () => currentServices.current?.setup === "lab";
    if (inLab() || (mode === "background" && historyRequest.current)) return null;
    const deferred = recheckRestoration.current;
    // @invariant: Only History started for this selection after any required inventory can release it.
    const canReleaseRestoration = deferred && !deferred.awaitingInventory && actionsReady();
    // @invariant: Local History admission requires a fresh catalog read after diagnostic inventory settles.
    const localFence = localRestoreAfterHistory.current;
    const canReleaseLocal = localFence !== null && !diagnosticInventory.current &&
      !(serviceRequest.current?.action === "check" && !serviceRequest.current.background);
    const livenessRevision = historyLivenessRevision.current;
    const sequence = ++historySequence.current;
    const request = {};
    historyRequest.current = request;
    try {
      const loaded = await localClient.history();
      if (request !== historyRequest.current || inLab()) return null;
      const display = new Map<string, DesktopSessionHistoryRow>();
      const conflicts = new Set<string>();
      const runtimeClaims = new Map<string, string>();
      for (const row of loaded) {
        if (display.has(row.session_id)) conflicts.add(row.session_id);
        if (row.runtime_id) {
          const competing = runtimeClaims.get(row.runtime_id);
          if (competing && competing !== row.session_id) {
            conflicts.add(competing);
            conflicts.add(row.session_id);
          }
          runtimeClaims.set(row.runtime_id, row.session_id);
        }
        display.set(row.session_id, row);
      }
      const conflictedRuntimes = new Set(loaded.flatMap(row =>
        row.runtime_id && conflicts.has(row.session_id) ? [row.runtime_id] : []));
      const rows = [...display.values()].map(row => conflicts.has(row.session_id)
        ? { ...row, observation: "unavailable" as const, original_owner: null, can_stop: false, stop_operation: null }
        : row.origin === "enrolled_w1" ? { ...row, ...selectW1History(row).row } : row);
      const current = new Map(rows.filter(row => !conflicts.has(row.session_id)).map(row => [row.session_id, row]));
      const currentRevision = livenessRevision === historyLivenessRevision.current;
      const freshHistory = currentRevision && actionsReady();
      const publishDisplay = (pending: ReadonlyMap<string, PendingStop>) => setHistory(previous => {
        const displayRows = new Map(rows.map(row => [row.session_id, row]));
        for (const prior of previous.rows ?? []) {
          const stop = pending.get(prior.session_id);
          if (!stop || prior.observation !== "confirmed_exited" || !matchesStopHistory(prior, stop)) continue;
          const { session_id, runtime_id } = stop.operation;
          const claimant = runtimeClaims.get(runtime_id);
          if (conflicts.has(session_id) || (claimant && claimant !== session_id)) continue;
          const row = current.get(session_id);
          const fresh = freshHistory && sequence > (stop.dispatchedAfter ?? 0);
          if (row && (!matchesStopHistory(row, stop) || row.observation === "confirmed_exited" ||
              (row.observation === "running" && fresh))) continue;
          displayRows.set(session_id, { ...(row ?? prior), observation: "confirmed_exited", can_stop: false });
        }
        return { rows: [...displayRows.values()], fault: null, revision: livenessRevision };
      });
      if (!currentRevision) {
        publishDisplay(pendingStopsRef.current);
        return null;
      }
      historyConflicts.current = { sessions: conflicts, runtimes: conflictedRuntimes };
      publishHistoryClaims({ rows: current, revision: livenessRevision, sequence });
      if (freshHistory && canReleaseLocal && localRestoreAfterHistory.current === localFence) {
        localRestoreAfterHistory.current = null;
      }

      const pending = new Map(pendingStopsRef.current);
      for (const [id, row] of current) {
        const journal = row.stop_operation;
        if (!journal) continue;
        const original = pending.get(id);
        if (journal.status === "unconfirmed" && !original) pending.set(id, { operation: journal.operation, claim: row });
        if (journal.status === "stopped" && original && freshHistory &&
            sequence > (original.dispatchedAfter ?? 0) && matchesStopHistory(row, original)) pending.delete(id);
      }
      const contested = new Set<BoundTerminal>();
      for (const [id, record] of attachmentsRef.current) {
        const binding = record.binding;
        if (!binding) continue;
        const session = binding.identity.sessionId;
        const stop = pending.get(session);
        // A contested journal cannot settle a View that still has its exact History claim.
        const ambiguousIdentity = (conflicts.has(session) || conflictedRuntimes.has(id)) && loaded.some(row =>
          matchesTerminalHistory(row, binding) && (row.stop_operation || stop?.operation.runtime_id === id));
        const managedHistoryView = binding.openedFromLocalHistory === true && binding.identity.provider != null;
        if (managedHistoryView && loaded.some(row => row.provider !== null && managedHistoryProviderMismatch(row, binding))) {
          providerFencedViews.current.add(binding);
        }
        const row = terminalHistoryRow(binding, loaded, managedHistoryView);
        const ambiguousJournal = stop && matchesTerminalHistory(stop.claim, binding) &&
          (!freshHistory || sequence <= (stop.dispatchedAfter ?? 0) || !matchesStopHistory(current.get(session), stop));
        const ambiguous = ambiguousIdentity || ambiguousJournal;
        if (ambiguous) contested.add(binding);
        const owner = binding.identity.historySourceId ? row?.original_owner ?? null : inventoryRef.current;
        const providerConflict = (managedHistoryView || store.isRestored(id)) && row && managedHistoryProviderMismatch(row, binding);
        const next = refreshTerminalRecord(record, ambiguous ? null : owner, ambiguous || providerConflict ? undefined : row);
        if (next !== record) updateAttachment(id, next);
      }
      contestedStopViews.current = contested;
      publishPendingStops(pending);
      if (canReleaseRestoration && isCurrentRestoration(deferred) && freshHistory) {
        const tab = savedTab(store.current, deferred.runtimeId);
        const verified = verifiedSavedTab(tab, current, inventoryRef.current, store.exposure(deferred.runtimeId));
        if (verified?.inventory.sourceId) recheckRestoration.current = null;
      }
      publishDisplay(pending);
      migrateSavedTabs();
      return current;
    } catch (error) {
      if (request !== historyRequest.current || inLab()) return null;
      if (livenessRevision === historyLivenessRevision.current) publishHistoryClaims(null);
      setHistory(previous => ({ ...previous, fault: error instanceof Error ? error.message :
        "Не вдалося завантажити історію сесій. Перевірте локальні служби й повторіть перевірку." }));
      return null;
    } finally {
      if (request === historyRequest.current) historyRequest.current = null;
    }
  }, [actionsReady, isCurrentRestoration, migrateSavedTabs, publishHistoryClaims, publishPendingStops, store, updateAttachment]);
  useEffect(() => {
    if (!localDesktop) return;
    void refreshHistory();
    const timer = setInterval(() => void refreshHistory("background"), 5000);
    return () => {
      clearInterval(timer);
      historyRequest.current = null;
      publishHistoryClaims(null);
    };
  }, [localDesktop, publishHistoryClaims, refreshHistory]);
  const advanceSelection = useCallback(() => {
    const selection = ++selectionRevision.current;
    selectingLocalHistory.current = null;
    recheckRestoration.current = null;
    if (diagnosticInventory.current?.restoration) diagnosticInventory.current = null;
    setMenuSession(null);
    actionCurrent.current = null;
    setSessionAction(null);
    for (const [id, record] of attachmentsRef.current) {
      const canceled = cancelTerminalReconnect(record);
      if (canceled && canceled !== record) updateAttachment(id, canceled);
    }
    return selection;
  }, [updateAttachment]);
  const focusRuntime = useRef<string | null>(null);
  const app = useRef<HTMLDivElement>(null);
  const panel = useRef<HTMLElement>(null);
  const liveScope = useRef<{ runtimeId: string; epoch: number } | null>(null);
  const fullscreenFocus = useRef<FullscreenFocusIntent | null>(null);
  const [inventoryOnline, setOnline] = useState(false);
  const online = canObserveInventory && inventoryOnline;
  const [agentPid, setAgentPid] = useState(0);
  const [message, setMessage] = useState(isTauri() ? "Підключення до Mac…" : "Для живих сесій відкрийте десктопний застосунок.");
  const [notice, setNotice] = useState("Локальні сесії · процеси працюють незалежно від вкладок.");
  const [closeFault, setCloseFault] = useState<{ runtimeId: string; message: string } | null>(null);
  const activeId = views.active;
  const historyBySession = new Map(history.rows?.map(row => [row.session_id, row]));
  for (const [id, stop] of pendingStops) {
    if (!historyBySession.has(id)) historyBySession.set(id, {
      ...stop.claim, observation: "unavailable", can_stop: false, stop_operation: null,
    });
  }
  function sessionForView(id: string) {
    const saved = savedTab(preferences, id);
    if (store.isRestored(id)) return saved.sessionId;
    return w1Intents.get(id)?.sessionId ?? preferences.exposures?.find(record => record.runtimeId === id)?.sessionId ??
      saved.sessionId ?? remembered.current.get(id)?.session_id;
  }
  const activeSessionId = activeId ? sessionForView(activeId) : undefined;
  const activeRuntime = online ? runtimes.find(runtime => runtime.runtime_id === activeId) : undefined;
  const expected = activeId ? preferences.exposures?.find(record => record.runtimeId === activeId) ?? external.get(activeId) : undefined;
  const savedOperation = !expected && activeRuntime
    ? `${activeRuntime.runtime_id}:${activeRuntime.session_id}:${activeRuntime.origin}:${activeRuntime.operation_id ?? ""}` : null;
  const inventory = online ? { agent_pid: agentPid, runtimes } : null;
  const panelFor = useCallback((id: string, record: TerminalRecord | undefined): MountedTerminal => {
    const { views } = store.current;
    const actionsAvailable = actionsReady();
    const catalogFault = catalogOnlyFault(currentServices.current);
    const canObserve = actionsAvailable || catalogFault;
    const observed = canObserve ? inventoryRef.current : null;
    const exposure = store.exposure(id);
    const w1 = w1IntentsRef.current.get(id);
    const selected = selectionRevision.current;
    const restoring = store.isRestored(id);
    const tab = savedTab(store.current, id);
    const historyOpen = localHistoryOpens.current.get(id);
    const historyBinding = record?.binding?.openedFromLocalHistory ? record.binding : undefined;
    const baseIdentity = w1 ?? exposure ?? externalRef.current.get(id);
    const boundProvider = historyBinding?.identity.provider;
    const expected = baseIdentity && boundProvider !== undefined ? { ...baseIdentity, provider: boundProvider } : baseIdentity;
    const sessionId = historyOpen?.claim.row.session_id ?? (restoring ? tab.sessionId : expected?.sessionId);
    const row = sessionId ? historyCurrent.current?.rows.get(sessionId) : undefined;
    const admission = historyOpen?.admission;
    const admitted = admission?.current() !== false;
    const conflictedStop = record?.binding && contestedStopViews.current.has(record.binding);
    const binding = record?.binding;
    const historyReader = binding &&
      (binding.openedFromLocalHistory || w1 || (restoring && currentServices.current?.setup !== "lab")) ? binding : null;
    const needsHistory = historyOpen || historyReader || w1 || (restoring && currentServices.current?.setup !== "lab");
    const freshHistory = !needsHistory || historyIsCurrent();
    const ready = actionsAvailable && freshHistory && admitted && !conflictedStop;
    const providerFenced = historyBinding && providerFencedViews.current.has(historyBinding);
    const matchesReaderClaim = row && (!historyBinding || boundProvider == null ||
      matchesTerminalHistory(row, historyBinding) ||
      (providerFenced && row.provider !== null && managedHistoryProviderMismatch(row, historyBinding)));
    const missingHistoryProof = w1 ? !w1HistoryInventory(row, w1)
      : !row || !matchesReaderClaim || !historyRuntime(row, observed);
    const retainObservation = Boolean(historyReader &&
      (!actionsAvailable || !freshHistory || conflictedStop || missingHistoryProof || (!admitted && !providerFenced)));
    const observationRetention = !historyReader ? false
      : catalogFault && !historyReader.identity.historySourceId && !conflictedStop && !providerFenced ? "same-pane" : "awaiting-history";
    const historyRevision = managedRestorations.current.get(id)?.revision ?? (needsHistory ? historyCurrent.current?.revision : undefined);
    const mounted = restoring
      ? restoredTerminalPanel(views, tab, canObserve ? verifyRestored(id, observed, record, Boolean(admission && admitted)) : undefined,
        record, selected, observed, ready && !providerFenced, observationRetention, historyRevision)
      : terminalPanel(views, id, w1 && canObserve ? w1HistoryInventory(row, w1) : observed, expected,
        record, exposure?.state === "closed", selected, ready && !retainObservation && !providerFenced, w1,
        retainObservation && observationRetention);
    const original = restoring ? managedRestorations.current.get(id)?.claim : undefined;
    if (!record?.binding && row?.runtime_id === id && row.observation === "confirmed_exited" &&
        (!tab.provider || row.provider === tab.provider) &&
        (!original || sameHistoryClaim(row, original)) && !mounted.outputOnly) return { mode: "exited" };
    if (!admitted) {
      if (mounted.observation) return mounted;
      if (mounted.outputOnly && !mounted.reconnectFrom) {
        return { mode: mounted.mode, key: mounted.outputOnly.mountKey, outputOnly: mounted.outputOnly };
      }
      return { mode: views.active === id ? "missing" : "inactive" };
    }
    if (!mounted.intent || (restoring && !historyOpen) || !needsHistory) return mounted;
    const { intent } = mounted;
    if (!historyOpen) return { ...mounted, intent: { ...intent, historyRevision } };
    const { row: claim, revision } = historyOpen.claim;
    const identity = intent.identity.provider === undefined && claim.origin === "managed" && claim.provider
      ? { ...intent.identity, provider: claim.provider } : intent.identity;
    return { ...mounted, intent: { ...intent, identity, historyRevision: revision, historyAdmission: historyOpen.admission } };
  }, [actionsReady, historyIsCurrent, store, verifyRestored]);
  const panels = views.open.map(id => {
    const attachment = attachments.get(id);
    const previousBinding = attachment?.binding ?? null;
    return { id, mounted: panelFor(id, attachment), previousBinding, attempt: attachment?.attempt ?? 0 };
  });
  const activePanel = panels.find(panel => panel.id === activeId);
  const terminalKey = activePanel?.mounted.key;
  const terminalEpoch = activePanel?.previousBinding?.identity.agentPid ?? agentPid;

  function availability(id: string) {
    const mounted = panels.find(panel => panel.id === id)?.mounted;
    const mode = mounted?.mode;
    if (mode === "draining" || mode === "completed" || mode === "exited") return "exited";
    if (mounted?.awaitingEvidence) return "missing";
    if (mode === "observe") return "live";
    if (store.isRestored(id)) {
      const canRestore = canCreate && verifyRestored(id, inventory, attachments.get(id));
      return mounted?.intent || canRestore ? "live"
        : (installed ? history.rows === null && !history.fault : !online) ? "offline" : "missing";
    }
    const w1 = w1Intents.get(id);
    if (w1) {
      const row = historyCurrent.current?.rows.get(w1.sessionId);
      return w1HistoryInventory(row, w1) ? "live" : "missing";
    }
    return viewAvailability(online ? runtimes : null, id,
      preferences.exposures?.find(record => record.runtimeId === id)?.operationId ?? external.get(id)?.operationId ?? undefined);
  }
  const connection = canCreate && online ? agentPid : 0;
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
    const record = attachmentsRef.current.get(id);
    if ((record?.binding ?? null) !== previous || (record?.attempt ?? 0) !== attempt) return { mode: "missing" };
    return panelFor(id, record);
  }, [panelFor]);
  const reconnectCurrentTerminal = useCallback((id: string, binding: BoundTerminal, attempt: number) => {
    const next = beginTerminalReconnect(currentAttachment(id, binding, attempt), binding, selectionRevision.current + 1);
    if (!next) return;
    const historyOpen = localHistoryOpens.current.get(id);
    const selection = advanceSelection();
    if (historyOpen) historyOpen.selection = selection;
    updateAttachment(id, next);
  }, [advanceSelection, currentAttachment, updateAttachment]);
  const reconnectClosedTerminal = useCallback((id: string, binding: BoundTerminal, attempt: number) => {
    const w1 = w1IntentsRef.current.get(id);
    if (!w1) {
      reconnectCurrentTerminal(id, binding, attempt);
      return;
    }
    const selection = selectionRevision.current;
    void refreshHistory().then(rows => {
      if (selection === selectionRevision.current && w1IntentsRef.current.get(id) === w1 &&
          w1HistoryInventory(rows?.get(w1.sessionId), w1)) {
        reconnectCurrentTerminal(id, binding, attempt);
      }
    });
  }, [reconnectCurrentTerminal, refreshHistory]);
  const onBinding = useCallback((binding: BoundTerminal, state: TerminalBindingState | "rendered", previous: BoundTerminal | null, attempt: number) => {
    const id = binding.terminal.target.runtime_id;
    const current = attachmentsRef.current.get(id);
    if (!store.current.views.open.includes(id) || (!w1IntentsRef.current.has(id) && store.exposure(id)?.state === "closed")) return false;
    const next = updateTerminalRecord(current, currentAttachment(id, previous, attempt),
      binding, state, previous, attempt, selectionRevision.current);
    if (!next) return false;
    updateAttachment(id, next);
    if (state === "retired" && store.current.views.active === id) {
      const deferred = deferW1Restoration(id, selectionRevision.current);
      if (deferred) recheckRestoration.current = deferred;
    }
    return true;
  }, [store, currentAttachment, deferW1Restoration, updateAttachment]);
  const publishInventory = useCallback((sample: number, inventory: Inventory | null) => {
    if (sample < appliedInventory.current) return false;
    appliedInventory.current = sample;
    const previous = inventoryRef.current;
    if (previous && previous.agent_pid !== inventory?.agent_pid) advanceHistoryRevision();
    inventoryRef.current = inventory;
    for (const { claim, admission } of localHistoryOpens.current.values()) {
      if (!admission.current()) claim.invalidated = true;
    }
    for (const [id, record] of attachmentsRef.current) {
      const historySourceId = record.binding?.identity.historySourceId;
      if (historySourceId) {
        // A catalog-only observation is still useful for fencing a replaced
        // pane, but must not be allowed to replace a corroborated History
        // identity. Treat only the deliberately degraded, same-runtime
        // observation as a scoped pane check and retain the History source.
        const observed = inventory?.runtimes.find(runtime => runtime.runtime_id === id);
        if (!inventory || !observed || observed.origin !== "unverified" || observed.operation_id !== null || observed.workspace_id !== null) continue;
        const target = record.binding.terminal.target;
        if ((observed.pane_id !== undefined && observed.pane_id !== target.pane) ||
            (observed.pane_pid !== null && observed.pane_pid !== target.pid)) {
          updateAttachment(id, { binding: record.binding, state: "changed", attempt: record.attempt });
          continue;
        }
        const scoped: Inventory = inventory.sourceId === undefined ? { ...inventory, sourceId: historySourceId } : inventory;
        const next = refreshTerminalRecord(record, scoped);
        if (next !== record) updateAttachment(id, next);
        continue;
      }
      const next = refreshTerminalRecord(record, inventory);
      if (next !== record) updateAttachment(id, next);
    }
    setOnline(inventory !== null);
    if (inventory) {
      for (const runtime of inventory.runtimes) {
        const expected = store.exposure(runtime.runtime_id)?.operationId ?? remembered.current.get(runtime.runtime_id)?.operation_id;
        if (!expected || expected === runtime.operation_id) remembered.current.set(runtime.runtime_id, runtime);
      }
      setRuntimes(inventory.runtimes);
      setAgentPid(inventory.agent_pid);
    }
    return true;
  }, [advanceHistoryRevision, store, updateAttachment]);
  useEffect(() => {
    if (!canObserveInventory) {
      publishInventory(++inventorySequence.current, null);
    }
  }, [canObserveInventory, publishInventory]);
  useEffect(() => {
    if (!canObserveInventory) return;
    let disposed = false;
    let timer: ReturnType<typeof setTimeout> | undefined;
    async function refresh() {
      const pending = diagnosticInventory.current?.restoration;
      if (pending && recheckRestoration.current !== pending) diagnosticInventory.current = null;
      const diagnostic = diagnosticInventory.current;
      const restoration = diagnostic?.restoration;
      const current = () => !disposed && diagnosticInventory.current === diagnostic &&
        (!restoration || isCurrentRestoration(restoration));
      const sample = ++inventorySequence.current;
      try {
        const inventory = await localClient.inventory();
        const published = current() && publishInventory(sample, inventory);
        if (published) {
          if (restoration && isCurrentRestoration(restoration)) restoration.awaitingInventory = false;
          if (diagnostic) diagnosticInventory.current = null;
          else migrateSavedTabs();
          setMessage("Mac підключено");
        }
      } catch (error) {
        if (current() && publishInventory(sample, null)) {
          setMessage(`Агент недоступний · повторюємо підключення. ${String(error)}`);
        }
      }
      if (!disposed) timer = setTimeout(() => void refresh(), 1000);
    }
    void refresh();
    return () => { disposed = true; clearTimeout(timer); };
  }, [canObserveInventory, inventoryRecheck, isCurrentRestoration, migrateSavedTabs, publishInventory]);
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
      keepTerminal: Boolean(captured?.textarea.isConnected) && !createDialogActive.current,
      target: null,
    };
    fullscreenFocus.current = intent;
    const terminalEligible = () => captured && canRestoreTerminalFocus(captured, currentTerminal(),
      intent.keepTerminal && !createDialogActive.current);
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
      if (createDialogActive.current && !target.closest("dialog[open]")) return null;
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
    if (source === "user") {
      if (attachmentsRef.current.get(runtime.runtime_id)?.state === "closed") updateAttachment(runtime.runtime_id, null);
      setCloseFault(current => current?.runtimeId === runtime.runtime_id ? null : current);
    }
    if ((source === "submit" || source === "user") && !preserveActive) focusRuntime.current = runtime.runtime_id;
    setPreferences(store.current);
    setNotice(runtime.exited ? "Процес у терміналі завершився."
      : "Запуск термінала підтверджено. Стан входу та довіри перевірте в CLI.");
    return true;
  }, [store, updateAttachment]);
  const approveExternal = useCallback((runtime: RuntimeInfo) => {
    const operationId = runtime.operation_id ?? null;
    const cached = externalRef.current.get(runtime.runtime_id);
    if (cached?.sessionId === runtime.session_id && cached.operationId === operationId) return;
    const next = new Map(externalRef.current).set(runtime.runtime_id, { operationId, sessionId: runtime.session_id });
    externalRef.current = next;
    setExternal(next);
  }, []);
  const createConnection = useRef<{ pid: number; installed: boolean } | null>(null);
  const savedRecovery = useRef<object | null>(null);
  useLayoutEffect(() => {
    createConnection.current = connection ? { pid: connection, installed } : null;
    return () => { createConnection.current = null; };
  }, [connection, installed]);
  useLayoutEffect(() => {
    savedRecovery.current = connection && !createOpen ? {} : null;
    return () => { savedRecovery.current = null; };
  }, [connection, createOpen, installed, savedOperation]);
  useEffect(() => {
    if (!localDesktop) return;
    let disposed = false;
    let timer: ReturnType<typeof setTimeout>;
    let lastRecovery: object | null = null;
    let recovering = false;
    let acknowledging = false;

    async function recoverSaved(installed: boolean, current: () => boolean) {
      const selection = selectionRevision.current;
      function restoreSaved(status: CreateStatus | null) {
        if (!store.refresh()) {
          setNotice("Не вдалося прочитати збережені вкладки. Повторіть відкриття з попередніх спроб.");
          return false;
        }
        setPreferences(store.current);
        const { active, open } = store.current.views;
        const ids = installed ? open : active && selection === selectionRevision.current ? [active] : [];
        for (const id of ids) {
          const exposure = store.exposure(id);
          if (exposure?.state === "presented") continue;
          const observed = savedInventoryRuntime(savedTab(store.current, id), inventoryRef.current);
          if (!observed) continue;
          const decision = inventoryOpen(status, observed, exposure, "saved");
          if (decision === "inventory") approveExternal(observed);
          else if (decision !== "blocked") showCreated(decision, "saved");
        }
        if (!installed) migrateSavedTabs();
        return true;
      }
      restoreSaved(null);
      const status = await localClient.createStatus().catch(() => null);
      if (!current() || !restoreSaved(status)) return;
      for (const operation of status && !status.issue ? status.operations : []) {
        const result = operation.disposition;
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
    }

    async function reconcile(installed: boolean, current: () => boolean) {
      for (const exposure of store.unsettled()) {
        if (!current()) return;
        if (!store.unsettled().includes(exposure)) continue;
        try {
          const status = await localClient.acknowledgeCreate(exposure.reference);
          if (!current()) return;
          const result = store.settle(exposure, status);
          if (result === "settled") {
            setPreferences(store.current);
            setNotice("Вкладку збережено.");
            if (installed) void refreshHistory();
          } else if (store.unsettled().includes(exposure)) {
            setNotice("Вкладку ще не підтверджено для відновлення. Повторюємо перевірку.");
          }
        } catch {
          if (!current()) return;
          if (store.unsettled().includes(exposure)) setNotice("Вкладку ще не підтверджено для відновлення. Повторюємо перевірку.");
        }
      }
    }

    function tick() {
      timer = setTimeout(tick, 1000);
      const scope = createConnection.current;
      const current = () => !disposed && scope !== null && createConnection.current === scope &&
        actionsReady() && inventoryRef.current?.agent_pid === scope.pid;
      if (!scope || !current()) return;
      const recovery = savedRecovery.current;
      if (recovery && recovery !== lastRecovery && !recovering && !createDialogActive.current) {
        const dialog = dialogRevision.current;
        const recoveryCurrent = () => current() && savedRecovery.current === recovery &&
          !createDialogActive.current && dialogRevision.current === dialog;
        lastRecovery = recovery;
        recovering = true;
        void recoverSaved(scope.installed, recoveryCurrent).catch(() => {
          if (recoveryCurrent()) setNotice("Не вдалося відновити записи створення.");
        }).finally(() => { recovering = false; });
      }
      if (!acknowledging) {
        acknowledging = true;
        void reconcile(scope.installed, current).finally(() => { acknowledging = false; });
      }
    }
    timer = setTimeout(tick, 1000);
    return () => { disposed = true; clearTimeout(timer); };
  }, [actionsReady, approveExternal, localDesktop, migrateSavedTabs, refreshHistory, showCreated, store]);
  useLayoutEffect(() => {
    if (!canCreate && createDialogActive.current) {
      dialogRevision.current++;
      createDialogActive.current = false;
      setCreateOpen(false);
    }
  }, [canCreate]);
  function changeDialog(open: boolean) {
    if (open) {
      if (!actionsReady() || actionCurrent.current) return;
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
    if (!actionsReady()) return false;
    if (installed) void refreshHistory();
    const selection = advanceSelection();
    const dialog = dialogRevision.current;
    const runtime = createdRuntime(operation);
    if (!runtime) return false;
    const status = await localClient.createStatus(operation.reference);
    if (!actionsReady() || dialog !== dialogRevision.current || selection !== selectionRevision.current) return false;
    const [current] = status.operations;
    const observed = current && createdRuntime(current);
    if (status.issue || status.operations.length !== 1 || !current || current.reference !== operation.reference ||
        !observed || !sameRuntime(observed, runtime)) {
      setNotice("Не вдалося підтвердити цей термінал. Оновіть запис створення.");
      return false;
    }
    const opened = showCreated(current, "user");
    if (opened) changeDialog(false);
    return opened;
  }
  async function select(id: string, claim?: LocalHistoryClaim) {
    const fromHistory = claim?.row;
    const claimIsCurrent = () => !claim || (!claim.invalidated && historyIsCurrent() &&
      claim.revision === historyLivenessRevision.current);
    if (!actionsReady() || !claimIsCurrent()) return;
    cancelTerminalFocusRestore();
    const selection = advanceSelection();
    selectingLocalHistory.current = claim ?? null;
    const sample = fromHistory ? ++inventorySequence.current : 0;
    const sampled = fromHistory ? await localClient.inventory().catch(() => null) : inventoryRef.current;
    if (!actionsReady() || selection !== selectionRevision.current || !claimIsCurrent()) return;
    if (fromHistory && (!publishInventory(sample, sampled) || !claimIsCurrent())) return;
    const runtime = sampled?.runtimes.find(entry => entry.runtime_id === id);
    if (fromHistory) {
      const row = historyCurrent.current?.rows.get(fromHistory.session_id);
      if (!row || !sameRunningHistoryClaim(row, fromHistory) || !runtime || historyRuntime(row, sampled) !== runtime) return;
    }
    if (!runtime) return;
    const exposure = store.exposure(id);
    const record = attachmentsRef.current.get(id);
    if (store.current.views.active === id && (exposure || externalRef.current.has(id)) &&
        (!fromHistory || (record?.binding && exposure?.state !== "unresolved")) &&
        !requiresTerminalReopen(record?.state) && currentAttachment(id, record?.binding ?? null, record?.attempt ?? 0).mode !== "missing") {
      if (fromHistory?.origin === "managed") {
        selectingLocalHistory.current = null;
        if (!record?.binding || !bindManagedHistoryProvider(record.binding, fromHistory, savedTab(store.current, id).provider)) return;
        updateAttachment(id, { ...record });
      }
      focusTerminal();
      return;
    }
    const status = canCreate && (exposure || (!fromHistory && runtime.origin !== "legacy"))
      ? await localClient.createStatus(exposure?.reference).catch(() => null) : null;
    if (!actionsReady() || selection !== selectionRevision.current || !claimIsCurrent()) return;
    const current = inventoryRef.current;
    const latest = current?.runtimes.find(entry => entry.runtime_id === id);
    if (!latest || current?.agent_pid !== sampled?.agent_pid || !sameRuntime(latest, runtime)) return;
    if (fromHistory) {
      const row = historyCurrent.current?.rows.get(fromHistory.session_id);
      const tab = savedTab(store.current, id);
      const original = managedRestorations.current.get(id)?.claim;
      if (!row || !sameRunningHistoryClaim(row, fromHistory) ||
          (tab.provider !== undefined && tab.provider !== row.provider) ||
          (original && !sameHistoryClaim(row, original)) ||
          historyRuntime(fromHistory, current) !== latest || historyRuntime(row, current) !== latest) return;
    }
    if (!store.refresh()) {
      setNotice("Не вдалося прочитати збережені вкладки. Повторіть відкриття.");
      return;
    }
    const latestRecord = attachmentsRef.current.get(id);
    const { decision, retry } = explicitTerminalOpen(status, latest, store.exposure(id), latestRecord?.binding ?? null,
      latestRecord?.state === "closed" ? undefined : latestRecord?.state, fromHistory, current?.agent_pid);
    if (decision === "blocked") {
      setNotice("Не вдалося підтвердити цей термінал. Оновіть запис створення.");
      return;
    }
    const previousOpen = localHistoryOpens.current.get(id);
    if (claim) {
      const attempt: LocalHistoryOpen = {
        claim, selection,
        admission: {
          current() {
            const observed = inventoryRef.current;
            const runtime = historyRuntime(claim.row, observed);
            return claimIsCurrent() && localHistoryOpens.current.get(id) === attempt &&
              attempt.selection === selectionRevision.current && observed?.agent_pid === current?.agent_pid &&
              runtime !== undefined && sameRuntime(runtime, latest) &&
              sameRunningHistoryClaim(historyCurrent.current?.rows.get(claim.row.session_id), claim.row);
          },
          complete() {
            if (localHistoryOpens.current.get(id) === attempt) localHistoryOpens.current.delete(id);
          },
        },
      };
      localHistoryOpens.current.set(id, attempt);
      selectingLocalHistory.current = null;
    }
    const restorePreviousOpen = () => {
      if (previousOpen) localHistoryOpens.current.set(id, previousOpen);
      else localHistoryOpens.current.delete(id);
    };
    const settledHistory = decision === "settled-history" || decision === "acknowledged-history";
    if (decision !== "inventory" && !settledHistory) {
      if (!showCreated(decision, "user")) {
        restorePreviousOpen();
        return;
      }
    } else {
      if (settledHistory) {
        const latestExposure = store.exposure(id);
        const acknowledged = decision === "acknowledged-history";
        if (!latestExposure || !fromHistory?.provider ||
            (acknowledged ? latestExposure.reference !== exposure?.reference : latestExposure !== exposure)) {
          restorePreviousOpen();
          return;
        }
        const result = store.reopenSettled(latestExposure, latest, fromHistory.provider, acknowledged);
        if (result.result !== "opened") {
          restorePreviousOpen();
          setNotice(result.result === "storage" ? "Не вдалося зберегти вкладку. Повторіть відкриття з попередніх спроб."
            : "Не вдалося підтвердити цей термінал. Оновіть запис створення.");
          return;
        }
        setCloseFault(current => current?.runtimeId === id ? null : current);
      } else {
        store.open(latest, fromHistory?.origin === "managed" ? fromHistory.provider ?? undefined : undefined);
      }
      approveExternal(latest);
      if (latestRecord?.state === "closed") updateAttachment(id, null);
      focusRuntime.current = id;
      setPreferences(store.current);
    }
    if (retry && latestRecord?.state === "view-closed") reconnectClosedTerminal(id, latestRecord.binding, latestRecord.attempt);
    if (retry && latestRecord?.state === "retired") updateAttachment(id, { ...latestRecord, attempt: selection });
  }
  async function selectHistory(selected: SessionHistoryRow, revision: object) {
    const { session_id: sessionId } = selected;
    if (revision !== historyLivenessRevision.current || !historyIsCurrent() ||
        !sameRunningHistoryClaim(historyCurrent.current?.rows.get(sessionId), selected)) return;
    cancelTerminalFocusRestore();
    const selection = advanceSelection();
    const current = await refreshHistory("explicit");
    if (!historyIsCurrent() || revision !== historyLivenessRevision.current || selection !== selectionRevision.current) return;
    const row = current?.get(sessionId);
    if (!row?.runtime_id || !sameRunningHistoryClaim(row, selected) ||
        !sameRunningHistoryClaim(historyCurrent.current?.rows.get(sessionId), row)) return;
    const id = row.runtime_id;
    if (row.origin !== "enrolled_w1") {
      await select(id, { row, revision, invalidated: false });
      return;
    }
    const { intent } = selectW1History(row);
    const observed = intent && w1HistoryInventory(row, intent)?.runtimes[0];
    if (!intent || !observed || !store.refresh()) return;
    const tab = savedTab(store.current, id);
    if (tab.provider && tab.provider !== intent.provider) return;
    const record = attachmentsRef.current.get(id);
    if (record?.state === "changed" || (record?.binding && !matchesTerminalHistory(row, record.binding))) return;
    const next = new Map(w1IntentsRef.current).set(id, intent);
    w1IntentsRef.current = next;
    setW1Intents(next);
    if (record?.state === "closed") updateAttachment(id, null);
    focusRuntime.current = id;
    store.open(observed, intent.provider ?? undefined);
    setPreferences(store.current);
    if (record?.state === "view-closed") reconnectCurrentTerminal(id, record.binding, record.attempt);
    if (record?.state === "retired") updateAttachment(id, { ...record, attempt: selection });
  }
  function close(id: string) {
    cancelTerminalFocusRestore();
    advanceSelection();
    if (focusRuntime.current === id) focusRuntime.current = null;
    const result = store.close(id);
    localHistoryOpens.current.delete(id);
    managedRestorations.current.delete(id);
    if (w1IntentsRef.current.has(id)) {
      const next = new Map(w1IntentsRef.current);
      next.delete(id);
      w1IntentsRef.current = next;
      setW1Intents(next);
    }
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
    if (id === activeId) return;
    const selection = advanceSelection();
    recheckRestoration.current = deferW1Restoration(id, selection);
    setViews(value => openView(value, id, value.open));
    if (installed && store.isRestored(id) && localRestoreAfterHistory.current !== null &&
        !recheckRestoration.current) void refreshHistory("explicit");
  }
  function title(id: string) {
    const sessionId = sessionForView(id);
    const saved = sessionId && historyBySession.get(sessionId);
    if (saved) return historyTitle(saved);
    const known = remembered.current.get(id);
    return known && (!store.isRestored(id) || known.session_id === sessionForView(id))
      ? runtimeTitle(known) : `Сесія · ${id.slice(0, 6)}`;
  }
  function tabTitle(id: string) {
    const status = availability(id);
    if (status === "missing") return `${title(id)} · Недоступна`;
    return status === "exited" ? `${title(id)} · Завершена` : title(id);
  }
  function focusSidebar() {
    (createButton.current ?? sidebar.current?.querySelector<HTMLButtonElement>(".session-row") ?? sidebar.current)?.focus();
  }
  function dismissSessionAction(action: SessionAction) {
    if (actionCurrent.current !== action) return;
    actionCurrent.current = null;
    setSessionAction(null);
  }
  function openSessionAction(kind: SessionAction["kind"], row: DesktopSessionHistoryRow, trigger: HTMLButtonElement) {
    if (!actionsReady() || actionCurrent.current || createDialogActive.current || menuSession !== row.session_id) return;
    const current = historyCurrent.current?.rows.get(row.session_id);
    if (!current) return;
    const base = { row: current, trigger, fallback: sidebar.current, selection: selectionRevision.current };
    let action: SessionAction;
    if (kind === "rename") {
      action = { ...base, kind };
    } else {
      const sample = inventoryRef.current;
      const runtime = current.can_stop && historyRuntime(current, sample);
      if (!sample || !runtime || pendingStopsRef.current.has(row.session_id) || current.stop_operation) return;
      action = { ...base, kind, runtime, agentPid: sample.agent_pid, operation: {
        session_id: current.session_id, runtime_id: runtime.runtime_id, mutation_id: crypto.randomUUID(),
      } };
    }
    cancelTerminalFocusRestore();
    focusRuntime.current = null;
    actionCurrent.current = action;
    setSessionAction(action);
  }
  function patchHistoryRow(sessionId: string, patch: (row: DesktopSessionHistoryRow) => DesktopSessionHistoryRow) {
    const current = historyCurrent.current;
    const row = current?.rows.get(sessionId);
    if (current && row) {
      const updated = patch(row);
      publishHistoryClaims({ ...current, rows: new Map(current.rows).set(sessionId, updated) });
    }
    setHistory(previous => ({ ...previous, rows: previous.rows?.map(row => row.session_id === sessionId ? patch(row) : row) ?? null }));
  }
  async function renameSession(action: SessionAction, title: string, revision: number): Promise<RenameFeedback | undefined> {
    const current = () => actionCurrent.current === action && action.selection === selectionRevision.current;
    if (!current() || !actionsReady() || !historyCurrent.current?.rows.has(action.row.session_id)) return;
    try {
      const reply = await localClient.renameSession(action.row.session_id, crypto.randomUUID(), revision, title);
      if (!current()) {
        void refreshHistory("background");
        return;
      }
      if (reply.result === "rename_rejected") {
        if (reply.reason === "invalid_title") return { message: invalidTitle };
        void refreshHistory();
        return { message: "Запис сесії не знайдено.", refreshRequired: true };
      }
      if (reply.result === "blocked") {
        void refreshHistory();
        return { message: workspaceIssueText[reply.issue], refreshRequired: true };
      }
      if (reply.session_id !== action.row.session_id ||
          (reply.result === "renamed" && (reply.display_name !== title || reply.title_revision !== revision + 1))) {
        throw Error("Некоректне підтвердження перейменування");
      }
      patchHistoryRow(reply.session_id, row => row.title_revision > reply.title_revision ? row :
        { ...row, display_name: reply.display_name, title_revision: reply.title_revision });
      void refreshHistory();
      if (reply.result === "title_conflict") {
        return { message: `Поточна назва змінилася. Перевірте «${reply.display_name ?? historyTitle({ ...action.row, display_name: null })}» і збережіть ще раз.`,
          revision: reply.title_revision };
      }
      dismissSessionAction(action);
    } catch {
      void refreshHistory(current() ? "foreground" : "background");
      if (current()) return { message: "Збереження назви не підтверджено. Історію оновлюємо. Відкрийте перейменування знову.",
        refreshRequired: true };
    }
  }
  function currentStopTarget(action: Extract<SessionAction, { kind: "stop" }>) {
    const row = historyCurrent.current?.rows.get(action.row.session_id);
    const sample = inventoryRef.current;
    const current = row?.can_stop && historyRuntime(row, sample);
    return action.selection === selectionRevision.current && sample?.agent_pid === action.agentPid && sameRunningHistoryClaim(row, action.row) &&
      !pendingStopsRef.current.has(action.row.session_id) && current && sameRuntime(current, action.runtime);
  }
  useLayoutEffect(() => {
    if (sessionAction && (!canCreate || (sessionAction.kind === "stop" && !currentStopTarget(sessionAction)))) {
      dismissSessionAction(sessionAction);
      setNotice("Стан процесу змінився. Перевірте історію сесій.");
    }
  });
  useLayoutEffect(() => {
    app.current?.querySelectorAll<HTMLButtonElement>('[role="tab"]').forEach(tab => {
      tab.title = tab.textContent ?? "";
    });
  });
  async function readStop(original: PendingStop, submit: boolean) {
    if (submit && !actionsReady()) return;
    const stop = submit ? { ...original, dispatchedAfter: historySequence.current } : original;
    const { operation, binding } = stop;
    const { session_id, runtime_id, mutation_id } = operation;
    const pending = pendingStopsRef.current.get(session_id);
    if (statusReads.current.has(mutation_id) || (pending && pending !== stop)) return;
    if (!submit && !pending) {
      const row = historyCurrent.current?.rows.get(session_id);
      if (!row?.stop_operation || !matchesStopHistory(row, stop)) return;
    }
    statusReads.current.add(mutation_id);
    publishPendingStops(new Map(pendingStopsRef.current).set(session_id, stop));
    try {
      const result = await (submit ? localClient.stopSession(operation) : localClient.stopStatus(operation)).catch(() => null);
      if (!result || result.result === "blocked" || result.status === "unconfirmed" || result.status === "conflict") return;
      const conflicts = historyConflicts.current;
      const row = historyCurrent.current?.rows.get(session_id);
      if (pendingStopsRef.current.get(session_id) !== stop || !historyIsCurrent() ||
          conflicts.sessions.has(session_id) || conflicts.runtimes.has(runtime_id) ||
          !matchesStopHistory(row, stop)) return;
      const pending = new Map(pendingStopsRef.current);
      pending.delete(session_id);
      publishPendingStops(pending);
      const status = result.status;
      if (status === "stopped" || status === "already_exited") {
        const record = attachmentsRef.current.get(runtime_id);
        if (record && binding) {
          const next = confirmTerminalStop(record, binding, result.operation);
          if (next !== record) updateAttachment(runtime_id, next);
        }
        patchHistoryRow(session_id, row => matchesStopHistory(row, stop) ? {
          ...row, observation: "confirmed_exited", can_stop: false,
          stop_operation: status === "stopped" ? { operation, status } : row.stop_operation,
        } : row);
        setNotice(status === "stopped" ? "Процес зупинено." : "Процес уже завершився.");
      } else {
        setNotice(status === "not_stopped" ? "Процес продовжує працювати." : "Агент відхилив запит на зупинку.");
      }
    } finally {
      statusReads.current.delete(mutation_id);
      void refreshHistory();
    }
  }
  async function confirmStop(action: SessionAction) {
    if (action.kind !== "stop" || actionCurrent.current !== action) return;
    if (actionsReady() && currentStopTarget(action)) {
      const sample = ++inventorySequence.current;
      const [rows, inventoryVerified] = await Promise.all([
        refreshHistory(),
        localClient.inventory().then(
          latest => actionCurrent.current === action && publishInventory(sample, latest),
          () => false,
        ),
      ]);
      if (actionCurrent.current !== action) return;
      if (actionsReady() && rows && inventoryVerified && currentStopTarget(action)) {
        const binding = attachmentsRef.current.get(action.operation.runtime_id)?.binding;
        const target = binding?.identity.agentPid === action.agentPid && matchesTerminalHistory(action.row, binding) ? binding : undefined;
        dismissSessionAction(action);
        void readStop({ operation: action.operation, claim: action.row, ...(target ? { binding: target } : {}) }, true);
        return;
      }
    }
    if (actionCurrent.current === action) {
      dismissSessionAction(action);
      setNotice("Стан процесу змінився. Перевірте історію сесій.");
    }
  }
  function zoom(action: ZoomAction) {
    updatePreferences(value => {
      const next = zoomFont(value.fontSize, action);
      return next === value.fontSize ? value : { ...value, fontSize: next };
    });
    focusTerminal();
  }
  function handleZoomShortcut(event: KeyboardEvent<HTMLDivElement>) {
    if (!activeId || !canCreate || createDialogActive.current || actionCurrent.current || event.defaultPrevented) return;
    const action = zoomShortcut(event.nativeEvent);
    if (!action) return;
    event.preventDefault();
    event.stopPropagation();
    zoom(action);
  }
  const diagnostics = localDiagnostics(services, providers, history,
    installed && services?.agent_ready === true && services.catalog_ready);
  const showServicePanel = installed && !canCreate && !activeId;
  const serviceMessage = serviceAction === "setup" ? "Налаштовуємо локальні служби…"
    : serviceAction === "repair" ? "Відновлюємо локальний агент…"
    : serviceAction === "check" ? "Перевіряємо локальні служби…"
    : serviceFault ? "Не вдалося перевірити локальні служби. Повторіть перевірку."
    : services?.issue ? serviceIssues[services.issue]
    : serviceResult;
  function recoverServices(action: "check" | "repair") {
    if (serviceRequest.current && !serviceRequest.current.background) return;
    if (action === "repair" && (!recoveryActions(currentServices.current).repair || createDialogActive.current)) return;
    if (action === "check" && installed) localRestoreAfterHistory.current = historySequence.current;
    const id = store.current.views.active;
    const deferred = recheckRestoration.current;
    const restoration = deferred?.record && isCurrentRestoration(deferred) ? deferred
      : id ? deferW1Restoration(id, selectionRevision.current, action === "check") : null;
    recheckRestoration.current = restoration;
    void inspectServices(action, "foreground", restoration);
  }
  const serviceControls = (setup: boolean) => <div className="terminal-controls" style={{ justifyContent: setup ? "center" : undefined }}>
    {diagnostics.actions.setup && <button style={{ background: "var(--active)", color: "var(--accent)", maxWidth: "100%", overflowWrap: "anywhere" }}
      disabled={serviceAction !== null} onClick={() => void inspectServices("setup")}>Налаштувати локальні служби</button>}
    {diagnostics.actions.recheck && <button disabled={serviceAction !== null} onClick={() => recoverServices("check")}>Перевірити знову</button>}
    {diagnostics.actions.repair && <button disabled={serviceAction !== null || createOpen} onClick={() => recoverServices("repair")}>Відновити агент</button>}
  </div>;
  const groups = historyWorkspaceGroups([...historyBySession.values()]);
  const renderedHistory = historyCurrent.current;
  const freshHistory = historyIsCurrent();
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
        <div className="host-label" style={installed ? { overflowWrap: "anywhere" } : undefined}>
          <strong>Цей Mac</strong>
          {installed ? <>
            <small>Агент · {services?.agent_ready ? "Працює" : services?.setup === "required" ? "Потрібне налаштування" : services ? "Недоступний" : "Перевіряємо"}</small>
            <small>Виділений tmux · {diagnostics.tmux.ready ? "Готовий" : "Не готовий"}
              {diagnostics.tmux.binary && ` · виконуваний файл ${diagnostics.tmux.binary}`}
              {diagnostics.tmux.server && ` · сервер ${diagnostics.tmux.server}`}
              {diagnostics.tmux.mismatch && " · Версії не збігаються"}</small>
            <small>Claude Code · {diagnostics.providers.claude_code}</small>
            <small>Codex · {diagnostics.providers.codex}</small>
            {services?.agent_ready && <small>Сховище сесій · {services.catalog_ready ? "Готове" : "Недоступне"}</small>}
            {services && <WifiListenerControls />}
            {!showServicePanel && <>
              {serviceMessage && <small role="status">{serviceMessage}</small>}
              {serviceControls(false)}
            </>}
          </> : <small>{online ? "Локальне керування" : "Очікуємо агента"}</small>}
        </div>
        <h1>Сесії</h1>
        {canCreate && <button className="session-row" ref={createButton} onClick={() => changeDialog(true)}>
          {installed ? "Створити локальну сесію" : "Створити сесію…"}
        </button>}
        {installed ? <div aria-label="Історія сесій" style={{ minHeight: 0, maxHeight: "max(12rem, 55vh)", overflowY: "auto", overflowWrap: "anywhere" }}>
          {history.rows === null && !history.fault && <p role="status">Завантажуємо історію сесій…</p>}
          {diagnostics.historyFault !== null && <div>
            <p role="status">{diagnostics.historyFault}</p>
            {diagnostics.actions.historyRecheck &&
              <button type="button" onClick={() => void refreshHistory("explicit")}>Повторити завантаження історії</button>}
          </div>}
          {groups.map(group => <section key={group.workspaceId ?? "unavailable"}>
            {(history.rows?.length ?? 0) > 1 && <h2>{group.label ?? unknownWorkspace}</h2>}
            {group.rows.map(saved => {
              const row = historyBySession.get(saved.session_id);
              if (!row) return null;
              const pending = pendingStops.get(row.session_id);
              const current = renderedHistory?.rows.get(row.session_id);
              const fresh = freshHistory && renderedHistory !== null && renderedHistory.sequence > (pending?.dispatchedAfter ?? 0);
              const inventoryOmitsTarget = Boolean(inventory && pending && !inventory.runtimes.some(runtime =>
                runtime.runtime_id === pending.operation.runtime_id || runtime.session_id === pending.operation.session_id));
              const restoration = recheckRestoration.current;
              const retired = restoration?.record?.state === "retired" && restoration.sessionId === row.session_id &&
                isCurrentRestoration(restoration);
              const { available, status, canStop, refreshOperation: journalOperation } = historyStopPresentation(row, history.fault,
                row.origin === "enrolled_w1" ? !retired && Boolean(selectW1History(row).intent) : Boolean(historyRuntime(row, inventory)),
                { current, pending, fresh, inventoryOmitsTarget });
              const refreshStop = journalOperation && (pending ?? { operation: journalOperation, claim: row });
              const menuOpen = menuSession === row.session_id;
              return <div className="session-row" key={row.session_id} aria-current={(menuSession ?? activeSessionId) === row.session_id ? "true" : undefined}>
                <span className="session-icon" aria-hidden="true">›_</span>
                <div style={{ minWidth: 0 }}><strong>{historyTitle(row)}</strong>
                  <small>{historyProvider(row)} · {row.workspace_label ?? unknownWorkspace}</small>
                  <small>{historyStatus[status]}</small>
                  {canCreate && freshHistory && available && renderedHistory?.revision === history.revision &&
                    sameRunningHistoryClaim(current, row) &&
                    <button aria-label={`Відкрити ${historyTitle(row)}`} onClick={() => void selectHistory(row, renderedHistory.revision)}>Відкрити</button>}
                  {canCreate && !history.fault && current && <details open={menuOpen} onKeyDown={event => {
                    if (event.key === "Escape" && menuOpen) {
                      event.preventDefault();
                      setMenuSession(null);
                      event.currentTarget.querySelector("summary")?.focus();
                    }
                  }}>
                    <summary aria-label={`Дії сесії «${historyTitle(row)}»`}
                      onClick={event => {
                        event.preventDefault();
                        setMenuSession(menuOpen ? null : row.session_id);
                      }}>Дії сесії</summary>
                    <div className="terminal-controls">
                      <button type="button" onClick={event => openSessionAction("rename", row, event.currentTarget)}>Перейменувати сесію…</button>
                      {canStop && !refreshStop &&
                        <button type="button" style={{ color: "light-dark(#a12626, #f2a5a5)" }}
                          onClick={event => openSessionAction("stop", row, event.currentTarget)}>Зупинити процес…</button>}
                    </div>
                  </details>}
                  {refreshStop && <div>
                    <p role="status">{stopUnconfirmed}</p>
                    <button type="button" onClick={() => void readStop(refreshStop, false)}>Оновити стан зупинки</button>
                  </div>}
                </div>
              </div>;
            })}
          </section>)}
        </div> : <>
          {runtimes.length === 0 && <p className="sidebar-note">{online ? "Поки немає запущених сесій." : "Список з’явиться після підключення."}</p>}
          {runtimes.map(runtime => <button className="session-row" key={runtime.runtime_id} disabled={!canCreate || !online} aria-current={views.active === runtime.runtime_id ? "true" : undefined} onClick={() => void select(runtime.runtime_id)}>
            <span className="session-icon" aria-hidden="true">›_</span><span><strong>{runtimeTitle(runtime)}</strong><small>{runtime.exited ? "Завершена" : online ? "Працює" : "Стан невідомий"}</small></span>
          </button>)}
        </>}
        <p className="sidebar-note">Закриття вкладки не зупиняє процес. Для вводу потрібне підтверджене керування.</p>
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
          {showServicePanel && <section className="empty-state" aria-label="Локальні служби"
            style={{ minHeight: 0, minWidth: 0, padding: "24px", overflowWrap: "anywhere" }}>
            <h2>Локальні служби</h2>
            {services?.setup === "required" && <p>Налаштування реєструє локальний агент і виділений tmux. Вони працюють незалежно, тому закриття застосунку не зупиняє сесії.</p>}
            <p role="status">{serviceMessage || "Перевіряємо локальні служби…"}</p>
            {serviceControls(true)}
          </section>}
          {!showServicePanel && <TerminalToolbar title={activeId ? title(activeId) : undefined} fontSize={fontSize} expanded={expanded}
            nativeWindow={localDesktop} onZoom={zoom} onExpand={() => {
              updatePreferences(value => ({ ...value, expanded: !value.expanded }));
              focusTerminal();
            }} onReturnFocus={activeId ? focusTerminal : focusSidebar} onFullscreenExit={captureFullscreenFocus} />}
          {panels.map(({ id, mounted, previousBinding, attempt }) => {
            const exited = mounted.mode === "exited";
            return <section key={id} ref={id === activeId ? panel : undefined}
              id={`panel-${id}`} tabIndex={-1} hidden={id !== activeId} className={id === activeId ? "session-panel" : undefined}
              role="tabpanel" aria-labelledby={`tab-${id}`}>
              <PanelTerminal runtimeId={id} label={`Термінал ${title(id)}`}
                fontSize={fontSize} mounted={mounted} previousBinding={previousBinding} attempt={attempt}
                currentAttachment={currentAttachment} onBinding={onBinding} onReconnectClosed={reconnectClosedTerminal} />
              {!mounted.key && id === activeId && <div className="empty-state">
                <h2>{exited ? "Сесія завершена" : installed && history.rows === null && !history.fault && store.isRestored(id)
                  ? "Завантажуємо історію сесій…" : mounted.mode === "offline" ? "Агент недоступний"
                  : mounted.mode === "pending" ? "Перевіряємо запис сесії" : "Сесію не підтверджено"}</h2>
                <p>{exited ? "Процес завершився. Створіть нову сесію для нового запуску."
                  : mounted.mode === "offline" ? "Вкладка збережена. Оновимо стан після підключення."
                  : "Вкладка збережена. Стан сесії оновиться, якщо вона з’явиться у списку."}</p>
                {installed && !canCreate && !exited && <>
                  {serviceMessage && <p role="status">{serviceMessage}</p>}
                  {serviceControls(services?.setup === "required")}
                </>}
              </div>}
            </section>;
          })}
          {!showServicePanel && !activeId && <div className="empty-state">
            {installed ? history.rows?.length ? views.open.length === 0 ? <>
              <h2>Немає відкритих вкладок</h2>
              <p>Виберіть сесію ліворуч; закриття вкладки не зупиняє процес.</p>
            </> : <h2>Виберіть вкладку або сесію зі списку</h2> : history.rows !== null && !history.fault ? <>
              <h2>Ще немає сесій</h2>
              <p>Створіть локальну сесію, щоб почати роботу. Вона залишиться в історії після завершення процесу.</p>
              {canCreate && <button onClick={() => changeDialog(true)}>Створити локальну сесію</button>}
            </> : <h2>{history.fault ? "Історія сесій недоступна" : "Завантажуємо історію сесій…"}</h2> : <>
              <h2>Відкрий сесію зі списку</h2>
              <p>{isTauri() ? "Наявні сесії можна переглядати у вкладках." : "Браузерний перегляд не має доступу до локальних процесів."}</p>
            </>}
          </div>}
        </div>
        <footer><span>{serviceResult || (showServicePanel ? "Локальні служби" : message)}</span></footer>
      </main>
    </div><div className="notice" role="status">{closeFault?.message ?? notice}</div>
    {createOpen && canCreate && <CreateSessionDialog onDismiss={() => changeDialog(false)} onOpen={openCreated}
      captureSubmission={captureSubmission} returnFocus={createButton} connection={connection} />}
    {sessionAction && <SessionActionDialog action={sessionAction} onDismiss={() => dismissSessionAction(sessionAction)}
      onRename={(title, revision) => renameSession(sessionAction, title, revision)} onStop={() => confirmStop(sessionAction)} />}
  </div>;
}
