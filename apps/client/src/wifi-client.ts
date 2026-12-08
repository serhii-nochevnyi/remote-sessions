export type WifiInvoke = (command: string, args?: Record<string, unknown>) => Promise<unknown>;

const invokeNative: WifiInvoke = async (command, args) => {
  const { invoke } = await import("@tauri-apps/api/core");
  return invoke(command, args);
};

export type WifiAddress = { readonly interface: string; readonly index: number; readonly address: string };
export type WifiOwnerRequest = { readonly op: "status" | "disable" }
  | { readonly op: "enable"; readonly selection: WifiAddress }
  | { readonly op: "approve" | "deny"; readonly handle: string; readonly fingerprint: string }
  | { readonly op: "revoke"; readonly device_id: string };

const wifiOwnerIssues = [
  "address_unavailable", "already_enabled", "bind_failed", "interface_lost", "listener_failed",
  "key_store_unavailable", "pairing_unavailable", "pairing_not_pending", "phone_not_confirmed", "phone_not_paired",
] as const;
type WifiOwnerIssue = typeof wifiOwnerIssues[number];

export type WifiOwnerStatus = {
  readonly candidates: readonly WifiAddress[];
  readonly endpoint: string | null;
  readonly issue: WifiOwnerIssue | null;
  readonly pending: { readonly handle: string; readonly fingerprint: string; readonly phoneConfirmed: boolean } | null;
  readonly pairedPhone: string | null;
};

const uuid = /^[a-f0-9]{8}(?:-[a-f0-9]{4}){3}-[a-f0-9]{12}$/;
const fingerprint = /^(?:[a-f0-9]{4}-){3}[a-f0-9]{4}$/;
const attempt = /^[A-Za-z0-9_-]{1,64}$/;

function matches(value: unknown, pattern: RegExp): value is string {
  return typeof value === "string" && pattern.test(value);
}

function record(value: unknown): Record<string, unknown> {
  return value !== null && typeof value === "object" && !Array.isArray(value) ? value as Record<string, unknown> : {};
}

function ipv4(value: unknown): value is string {
  return matches(value, /^(?:(?:0|[1-9][0-9]{0,2})\.){3}(?:0|[1-9][0-9]{0,2})$/)
    && value.split(".").every(octet => Number(octet) <= 255);
}

function wifiEndpoint(value: unknown): value is string {
  if (typeof value !== "string") return false;
  const [address, port, ...rest] = value.split(":");
  if (rest.length || !ipv4(address) || !matches(port, /^[0-9]{1,5}$/) || Number(port) < 1 || Number(port) > 65535) return false;
  const [first, second = 0] = address.split(".", 2).map(Number);
  return first === 10 || (first === 172 && second >= 16 && second <= 31) || (first === 192 && second === 168);
}

function isOwnerIssue(value: unknown): value is WifiOwnerIssue {
  return wifiOwnerIssues.some(issue => issue === value);
}

function parseWifiOwnerStatus(value: unknown): WifiOwnerStatus {
  const {
    candidates, endpoint, issue, pairing_handle: handle, pairing_fingerprint: code,
    pairing_phone_confirmed: phoneConfirmed, paired_phone: pairedPhone,
  } = record(value);
  let pending: WifiOwnerStatus["pending"] = null;
  if (matches(handle, uuid) && matches(code, fingerprint) && typeof phoneConfirmed === "boolean") {
    pending = { handle, fingerprint: code, phoneConfirmed };
  } else if (handle !== undefined || code !== undefined || phoneConfirmed !== false) {
    throw new Error("Invalid Wi-Fi owner status");
  }
  if (!Array.isArray(candidates) || (endpoint !== null && !wifiEndpoint(endpoint))
    || (issue !== null && !isOwnerIssue(issue)) || (pairedPhone !== undefined && !matches(pairedPhone, uuid))
    || (pending && endpoint === null)) {
    throw new Error("Invalid Wi-Fi owner status");
  }
  const addresses = candidates.map((candidate: unknown) => {
    const { interface: name, index, address } = record(candidate);
    if (!matches(name, /^[A-Za-z0-9_.-]{1,32}$/) || typeof index !== "number" ||
      !Number.isInteger(index) || index < 1 || index > 0xffff_ffff || !ipv4(address)) {
      throw new Error("Invalid Wi-Fi owner status");
    }
    return { interface: name, index, address };
  });
  return { candidates: addresses, endpoint, issue, pending, pairedPhone: pairedPhone ?? null };
}

export function createWifiOwnerClient(call: WifiInvoke = invokeNative) {
  return async (request: WifiOwnerRequest): Promise<WifiOwnerStatus> =>
    parseWifiOwnerStatus(await call("wifi_owner_listener", { request }));
}

export const wifiOwnerClient = createWifiOwnerClient();

export type WifiPhoneStatus =
  | { readonly state: "pairing_pending"; readonly fingerprint: string; readonly attempt_id: string }
  | { readonly state: "awaiting_mac_approval"; readonly fingerprint: string }
  | { readonly state: "connected"; readonly connectionId: string }
  | { readonly state: "connecting" | "saving_host_pin" | "key_store_unavailable" | "host_pin_changed"
      | "unreachable" | "protocol_rejected" | "reconnect" | "disconnected" };

function parseWifiPhoneStatus(value: unknown): WifiPhoneStatus {
  const { state, fingerprint: code, attempt_id, advice, connectionId } = record(value);
  switch (state) {
    case "pairing_pending":
      if (matches(code, fingerprint) && matches(attempt_id, attempt)) {
        return { state, fingerprint: code, attempt_id };
      }
      break;
    case "awaiting_mac_approval":
      if (matches(code, fingerprint)) return { state, fingerprint: code };
      break;
    case "unreachable":
      if (typeof advice === "string" && advice.length > 0 && advice.length <= 512) return { state };
      break;
    case "connected":
      if (matches(connectionId, attempt)) return { state, connectionId };
      break;
    case "connecting":
    case "saving_host_pin":
    case "key_store_unavailable":
    case "host_pin_changed":
    case "protocol_rejected":
    case "reconnect":
    case "disconnected":
      return { state };
  }
  throw new Error("Invalid Wi-Fi phone status");
}

export type WifiTarget = { readonly sessionId: string; readonly runtimeId: string };
type WifiScope = { readonly viewId: string; readonly epoch: string };
export const wifiOrdinaryKeys = ["Backspace", "ArrowLeft", "ArrowRight", "ArrowUp", "ArrowDown", "Tab", "Escape", "Enter"] as const;
type WifiOrdinaryKey = typeof wifiOrdinaryKeys[number];
type WifiTypedAction =
  | { readonly kind: "scalar"; readonly value: string }
  | { readonly kind: "key"; readonly value: WifiOrdinaryKey };
type WifiInputReceipt = "accepted" | "rejected" | "unknown" | "busy";
type WifiTextGesture = Pick<InputEvent, "isTrusted" | "isComposing" | "inputType" | "data">;
type WifiTrustedGesture = Pick<Event, "isTrusted">;
type WifiSubmitGesture = WifiTrustedGesture & { readonly submitter: EventTarget | null };
type WifiConnectActivation = { readonly click: WifiTrustedGesture; readonly button: EventTarget };

function isForegroundGesture(gesture: WifiTrustedGesture, visibility: DocumentVisibilityState): boolean {
  return gesture.isTrusted && visibility === "visible";
}

function isOrdinaryKey(value: string): value is WifiOrdinaryKey {
  return wifiOrdinaryKeys.some(key => key === value);
}

function isSingleScalar(value: string): boolean {
  const scalar = value.codePointAt(0);
  return scalar !== undefined && String.fromCodePoint(scalar) === value && !/[\p{Cc}\p{Cs}]/u.test(value);
}

export type WifiInventoryRow = {
  readonly sessionId: string;
  readonly runtimeId: string | null;
  readonly provider: "claude_code" | "codex";
  readonly state: "running" | "exited" | "unavailable";
};
type WifiInventory = { readonly rows: readonly WifiInventoryRow[]; readonly nextCursor?: string };
export type WifiAttachment = {
  readonly target: WifiTarget;
  readonly scope: WifiScope;
  readonly cols: number;
  readonly rows: number;
  readonly readOnly: true;
};
type WifiTerminal = {
  reset(attachment: WifiAttachment): void;
  resize(cols: number, rows: number): void;
  write(bytes: Uint8Array): Promise<void>;
  dispose(): void;
};

function observerId(value: unknown): value is string {
  return matches(value, /^[a-f0-9]{32}$/) && value.length === 32 && value !== "0".repeat(32);
}

function inventoryCursor(value: unknown): value is string {
  return matches(value, /^[a-f0-9]{64}$/) && value.length === 64;
}

function boundedInt(value: unknown, min: number, max: number): value is number {
  return typeof value === "number" && Number.isSafeInteger(value) && value >= min && value <= max;
}

function parseWifiInventory(value: unknown): WifiInventory {
  const { rows, nextCursor } = record(value);
  if (!Array.isArray(rows) || rows.length > 32 || (nextCursor !== undefined && !inventoryCursor(nextCursor))) {
    throw new Error("Invalid Wi-Fi inventory");
  }
  const page = rows.map((row: unknown): WifiInventoryRow => {
    const { sessionId, runtimeId, provider, state } = record(row);
    if (!observerId(sessionId) || (runtimeId !== null && !observerId(runtimeId))
      || (provider !== "claude_code" && provider !== "codex")
      || (state !== "running" && state !== "exited" && state !== "unavailable")) {
      throw new Error("Invalid Wi-Fi inventory row");
    }
    return { sessionId, runtimeId, provider, state };
  });
  return nextCursor === undefined ? { rows: page } : { rows: page, nextCursor };
}

function parseWifiScope(value: unknown): WifiScope {
  const { viewId, epoch } = record(value);
  if (!observerId(viewId) || !observerId(epoch)) throw new Error("Invalid Wi-Fi View scope");
  return { viewId, epoch };
}

function parseWifiAttachment(value: unknown): WifiAttachment {
  const { target, scope, rows, cols, readOnly } = record(value);
  const { sessionId, runtimeId } = record(target);
  if (!observerId(sessionId) || !observerId(runtimeId) || !boundedInt(rows, 2, 200) || !boundedInt(cols, 2, 500)
    || readOnly !== true) throw new Error("Invalid Wi-Fi observer attachment");
  return { target: { sessionId, runtimeId }, scope: parseWifiScope(scope), rows, cols, readOnly };
}

function parseWifiOutput(value: unknown) {
  const { scope, chunks, controlGranted } = record(value);
  if (!Array.isArray(chunks) || chunks.length > 16 || typeof controlGranted !== "boolean") {
    throw new Error("Invalid Wi-Fi output batch");
  }
  return {
    scope: parseWifiScope(scope),
    controlGranted,
    chunks: chunks.map((chunk: unknown) => {
      const { sequence, bytes, geometry } = record(chunk);
      if (!boundedInt(sequence, 1, Number.MAX_SAFE_INTEGER)) throw new Error("Invalid Wi-Fi output sequence");
      if (geometry !== undefined) {
        const { cols, rows } = record(geometry);
        if (bytes !== undefined || !boundedInt(cols, 2, 500) || !boundedInt(rows, 2, 200)) {
          throw new Error("Invalid Wi-Fi observer grid");
        }
        return { sequence, geometry: { cols, rows } };
      }
      if (!Array.isArray(bytes) || !boundedInt(bytes.length, 1, 8192)
        || !bytes.every(byte => boundedInt(byte, 0, 255))) throw new Error("Invalid Wi-Fi output chunk");
      return { sequence, bytes: Uint8Array.from(bytes as number[]) };
    }),
  };
}

export function createWifiPhoneClient(call: WifiInvoke = invokeNative) {
  const status = async () => parseWifiPhoneStatus(await call("wifi_phone_status"));
  return {
    status,
    async probe() {
      try {
        return await status();
      } catch {
        return null;
      }
    },
    connect: async (endpoint: string) => parseWifiPhoneStatus(await call("wifi_phone_connect", { request: { endpoint } })),
    repair: async (endpoint: string) => parseWifiPhoneStatus(await call("wifi_phone_repair", { request: { endpoint } })),
    disconnect: async () => parseWifiPhoneStatus(await call("wifi_phone_disconnect")),
    confirm: async (attemptId: string) => parseWifiPhoneStatus(await call("wifi_phone_confirm_fingerprint", { attemptId })),
    async inventory(connectionId: string, cursor?: string) {
      if (cursor !== undefined && !inventoryCursor(cursor)) throw new Error("Invalid Wi-Fi inventory cursor");
      return parseWifiInventory(await call("wifi_phone_inventory", cursor === undefined ? { connectionId } : { connectionId, cursor }));
    },
    attach: async (connectionId: string, target: WifiTarget) =>
      parseWifiAttachment(await call("wifi_phone_attach", { connectionId, target })),
    read: async (connectionId: string, scope: WifiScope) =>
      parseWifiOutput(await call("wifi_phone_read", { connectionId, scope })),
    async detach(connectionId: string, scope: WifiScope) {
      await call("wifi_phone_detach", { connectionId, scope });
    },
    async requestControl(connectionId: string, scope: WifiScope) {
      const granted = await call("wifi_phone_request_control", { connectionId, scope });
      if (typeof granted !== "boolean") throw new Error("Invalid Wi-Fi control receipt");
      return granted;
    },
    async releaseControl(connectionId: string, scope: WifiScope) {
      await call("wifi_phone_release_control", { connectionId, scope });
    },
    async type(connectionId: string, scope: WifiScope, action: WifiTypedAction): Promise<WifiInputReceipt> {
      const receipt = await call("wifi_phone_type", { connectionId, scope, action }).catch((error: unknown) => {
        if (error === "busy") return "busy";
        throw error;
      });
      if (receipt === "accepted" || receipt === "rejected" || receipt === "unknown" || receipt === "busy") return receipt;
      throw new Error("Invalid Wi-Fi input receipt");
    },
    async reconnect(endpoint: string, target: WifiTarget) {
      const { connectionId, attachment } = record(await call("wifi_phone_reconnect", { request: { endpoint }, target }));
      if (!matches(connectionId, attempt)) throw new Error("Invalid Wi-Fi connection ID");
      return { connectionId, attachment: parseWifiAttachment(attachment) };
    },
  };
}

export const wifiPhoneClient = createWifiPhoneClient();

const disconnected = { state: "disconnected" } as const;

type PhoneViewStatus = WifiPhoneStatus | { readonly state: "invalid_endpoint" | "status_unavailable" | "pairing_ended" };
type PhoneAction = "connect" | "confirm" | "disconnect" | "reconnect" | null;
type ObserverView = {
  readonly page: WifiInventory | null;
  readonly laterPage: boolean;
  readonly attachment: WifiAttachment | null;
  readonly busy: boolean;
  readonly issue: "inventory_unavailable" | "runtime_unavailable" | "pending_review" | null;
};
const emptyObserver: ObserverView = { page: null, laterPage: false, attachment: null, busy: false, issue: null };
export type WifiControlView = {
  readonly phase: "read_only" | "requesting" | "held" | "sending" | "releasing";
  readonly notice: "denied" | "busy" | null;
};
const readOnlyControl: WifiControlView = { phase: "read_only", notice: null };

export type WifiPhoneView = {
  readonly status: PhoneViewStatus;
  readonly action: PhoneAction;
  readonly observer: ObserverView;
  readonly control: WifiControlView;
  readonly inputReceipt: WifiInputReceipt | null;
  readonly canReconnect: boolean;
};

function sameTarget(left: WifiTarget, right: WifiTarget) {
  return left.sessionId === right.sessionId && left.runtimeId === right.runtimeId;
}

function sameScope(left: WifiScope, right: WifiScope) {
  return left.viewId === right.viewId && left.epoch === right.epoch;
}

function phoneActive(status: PhoneViewStatus): boolean {
  return status.state === "connecting" || status.state === "pairing_pending" ||
    status.state === "awaiting_mac_approval" || status.state === "saving_host_pin" || status.state === "connected";
}

function canRepairPhone({ status, action }: WifiPhoneView) {
  return action === null && (status.state === "disconnected" || status.state === "host_pin_changed" ||
    status.state === "invalid_endpoint");
}

export function createWifiPhoneFlow(initial: WifiPhoneStatus, onChange: (view: WifiPhoneView) => void, client = wifiPhoneClient) {
  let view: WifiPhoneView = {
    status: initial, action: null, observer: emptyObserver, control: readOnlyControl, inputReceipt: null, canReconnect: false,
  };
  let remembered: WifiTarget | null = null;
  let starting: Promise<unknown> | null = null;
  let stream: { readonly terminal: WifiTerminal; sequence: number; reading: boolean } | null = null;
  let controlAcquisition = 0;
  const pendingInputs = new Set<WifiAttachment>();
  let latestInput = 0;

  const connection = () => view.status.state === "connected" ? view.status.connectionId : null;
  const isCurrentAction = (started: WifiPhoneView) => view.status === started.status && view.action === started.action;

  function update(status: PhoneViewStatus, action: PhoneAction = null, observer: Partial<ObserverView> = {}) {
    const next = status.state === "connected" ? status.connectionId : null;
    const currentObserver = connection() === next ? view.observer : emptyObserver;
    return publish(status, action, { ...currentObserver, ...observer });
  }

  function publish(status: PhoneViewStatus, action: PhoneAction, observer: ObserverView,
    control = view.control, inputReceipt = view.inputReceipt) {
    if (observer.attachment !== view.observer.attachment) {
      retireTerminal();
      control = readOnlyControl;
    }
    view = { status, action, observer, control, inputReceipt, canReconnect: remembered !== null && !action && !phoneActive(status) };
    onChange(view);
    return view;
  }

  function updateObserver(patch: Partial<ObserverView>) {
    return publish(view.status, view.action, { ...view.observer, ...patch });
  }

  function updateControl(control: WifiControlView, inputReceipt = view.inputReceipt) {
    publish(view.status, view.action, view.observer, control, inputReceipt);
    return control;
  }

  function controlConnection(attachment: WifiAttachment) {
    return !view.action && view.observer.attachment === attachment ? connection() : null;
  }

  async function type(attachment: WifiAttachment, action: WifiTypedAction) {
    const id = controlConnection(attachment);
    if (!id || view.control.phase !== "held" || pendingInputs.has(attachment)) return;
    const attempt = ++latestInput;
    pendingInputs.add(attachment);
    const request = client.type(id, attachment.scope, action);
    const sending = updateControl({ phase: "sending", notice: null }, null);
    let receipt: WifiInputReceipt;
    let failed = false;
    try {
      receipt = await request;
    } catch {
      receipt = "unknown";
      failed = true;
    } finally {
      pendingInputs.delete(attachment);
    }
    if (attempt === latestInput) {
      const stillSending = controlConnection(attachment) === id && view.control === sending;
      updateControl(stillSending ? {
        phase: receipt === "accepted" || receipt === "busy" ? "held" : "read_only",
        notice: null,
      } : view.control, receipt);
      if (failed && stillSending) await disconnect();
    }
    return receipt;
  }

  function retireTerminal() {
    const retired = stream;
    stream = null;
    retired?.terminal.dispose();
  }

  async function inventory(cursor?: string) {
    const id = connection();
    if (!id || view.action || view.observer.busy || view.observer.attachment) return;
    updateObserver({ busy: true, issue: view.observer.issue === "pending_review" ? "pending_review" : null });
    try {
      const page = await client.inventory(id, cursor);
      if (connection() === id) updateObserver({ page, laterPage: cursor !== undefined, busy: false, issue: null });
    } catch (error) {
      if (connection() !== id) return;
      updateObserver(error === "pending_review"
        ? { ...emptyObserver, issue: "pending_review" }
        : { busy: false, issue: "inventory_unavailable" });
    }
  }

  async function runtimeUnavailable(id: string, attachment: WifiAttachment, status = view.status) {
    update(status, null, { attachment: null, busy: true, issue: "runtime_unavailable" });
    try {
      await client.detach(id, attachment.scope);
    } catch (error) {
      if (connection() !== id) return;
      if (error === "busy") {
        await disconnect();
        return;
      }
      const observed = await client.status().catch(() => ({ state: "status_unavailable" } as const));
      if (connection() !== id) return;
      if (observed.state !== "connected" || observed.connectionId !== id) {
        update(observed, null, { issue: "runtime_unavailable" });
        return;
      }
    }
    if (connection() === id) updateObserver({ busy: false });
  }

  async function terminalUnavailable(attachment: WifiAttachment) {
    const id = connection();
    if (id && view.observer.attachment === attachment) await runtimeUnavailable(id, attachment);
  }

  async function disconnect() {
    if (view.action === "disconnect") return;
    if (!phoneActive(view.status) && view.status.state === "disconnected") return;
    const pendingStart = starting;
    const started = update(disconnected, "disconnect");
    try {
      const closing = client.disconnect();
      const status = pendingStart
        ? await Promise.allSettled([closing, pendingStart]).then(() => client.disconnect())
        : await closing;
      if (isCurrentAction(started)) update(status.state === "disconnected" ? status : { state: "status_unavailable" });
    } catch {
      if (isCurrentAction(started)) update({ state: "status_unavailable" });
    }
  }

  async function startConnection(endpoint: string, start: typeof client.connect) {
    if (view.action || phoneActive(view.status)) return;
    if (!wifiEndpoint(endpoint)) {
      update({ state: "invalid_endpoint" });
      return;
    }
    remembered = null;
    view = { ...view, observer: emptyObserver };
    const started = update({ state: "connecting" }, "connect");
    const connecting = start(endpoint);
    starting = connecting;
    try {
      const status = await connecting;
      if (isCurrentAction(started)) update(status);
    } catch (error) {
      if (isCurrentAction(started)) update({ state: error === "invalid_endpoint" ? "invalid_endpoint" : "status_unavailable" });
    } finally {
      if (starting === connecting) starting = null;
    }
  }

  return {
    get view() { return view; },

    async connect(endpoint: string, submit: WifiSubmitGesture, activation: WifiConnectActivation | null,
      visibility: DocumentVisibilityState) {
      if (!activation?.click.isTrusted || submit.submitter !== activation.button || !isForegroundGesture(submit, visibility)) return;
      await startConnection(endpoint, client.connect);
    },

    async repair(endpoint: string, gesture: WifiTrustedGesture) {
      if (gesture.isTrusted && canRepairPhone(view)) await startConnection(endpoint, client.repair);
    },

    disconnect,

    async requestControl(attachment: WifiAttachment, gesture: WifiTrustedGesture) {
      const id = controlConnection(attachment);
      if (!gesture.isTrusted || !id || view.control.phase !== "read_only") return;
      controlAcquisition += 1;
      const requesting = updateControl({ phase: "requesting", notice: null });
      try {
        const granted = await client.requestControl(id, attachment.scope);
        if (controlConnection(attachment) !== id || view.control !== requesting) return;
        updateControl(granted ? { phase: "held", notice: null } : { phase: "read_only", notice: "denied" });
      } catch (error) {
        if (controlConnection(attachment) !== id || view.control !== requesting) return;
        if (error === "busy") {
          updateControl({ phase: "read_only", notice: "busy" });
        } else {
          await disconnect();
        }
      }
    },

    async releaseControl(attachment: WifiAttachment, gesture: WifiTrustedGesture) {
      const id = controlConnection(attachment);
      if (!gesture.isTrusted || !id || view.control.phase !== "held") return;
      const releasing = updateControl({ phase: "releasing", notice: null });
      try {
        await client.releaseControl(id, attachment.scope);
        if (controlConnection(attachment) === id && view.control === releasing) updateControl(readOnlyControl);
      } catch (error) {
        if (controlConnection(attachment) !== id || view.control !== releasing) return;
        if (error === "busy") {
          updateControl({ phase: "held", notice: "busy" });
        } else {
          await disconnect();
        }
      }
    },

    async typeText(attachment: WifiAttachment, gesture: WifiTextGesture) {
      const { isTrusted, isComposing, inputType, data } = gesture;
      if (isTrusted && !isComposing && inputType === "insertText" && typeof data === "string" && isSingleScalar(data)) {
        return type(attachment, { kind: "scalar", value: data });
      }
    },

    async typeKey(attachment: WifiAttachment, key: string, gesture: WifiTrustedGesture) {
      if (gesture.isTrusted && isOrdinaryKey(key)) return type(attachment, { kind: "key", value: key });
    },

    async refresh() {
      const observed = view;
      if (observed.action || !phoneActive(observed.status)) return;
      try {
        const status = await client.status();
        if (view.status !== observed.status || view.action !== observed.action) return;
        const wasPairing = observed.status.state === "pairing_pending" ||
          observed.status.state === "awaiting_mac_approval" || observed.status.state === "saving_host_pin";
        update(status.state === "reconnect" && wasPairing ? { state: "pairing_ended" } : status);
      } catch {
        if (view.status === observed.status && view.action === observed.action) update({ state: "status_unavailable" });
      }
    },

    confirmationHandler(attemptId: string, displayedFingerprint: string) {
      return async (gesture: WifiTrustedGesture, visibility: DocumentVisibilityState) => {
        const { status, action } = view;
        if (!isForegroundGesture(gesture, visibility) || action || status.state !== "pairing_pending" ||
          status.attempt_id !== attemptId || status.fingerprint !== displayedFingerprint) return;
        const confirming = update(status, "confirm");
        try {
          const result = await client.confirm(attemptId);
          if (!isCurrentAction(confirming)) return;
          update(result.state === "awaiting_mac_approval" && result.fingerprint === displayedFingerprint
            ? result : { state: "status_unavailable" });
        } catch (error) {
          if (isCurrentAction(confirming)) update({ state: error === "stale_attempt" ? "pairing_ended" : "status_unavailable" });
        }
      };
    },

    async loadInitialPage(connectionId: string) {
      if (connection() === connectionId && !view.observer.page && !view.observer.issue) await inventory();
    },

    firstPage: () => inventory(),

    async moreSessions() {
      const cursor = view.observer.page?.nextCursor;
      if (cursor !== undefined) await inventory(cursor);
    },

    async select(row: WifiInventoryRow) {
      const id = connection();
      const { page, attachment, busy } = view.observer;
      if (!id || view.action || busy || attachment || !page?.rows.includes(row) || row.state !== "running" || !row.runtimeId) return;
      const target = { sessionId: row.sessionId, runtimeId: row.runtimeId };
      remembered = target;
      updateObserver({ busy: true, issue: null });
      try {
        const attached = await client.attach(id, target);
        if (connection() !== id) return;
        if (!sameTarget(target, attached.target)) {
          await runtimeUnavailable(id, attached);
          return;
        }
        updateObserver({ attachment: attached, busy: false });
      } catch {
        if (connection() === id) updateObserver({ busy: false, issue: "runtime_unavailable" });
      }
    },

    async detach() {
      const id = connection();
      const { attachment } = view.observer;
      if (!id || !attachment) return;
      remembered = null;
      updateObserver({ attachment: null, busy: true });
      try {
        await client.detach(id, attachment.scope);
        if (connection() === id) updateObserver({ busy: false });
      } catch (error) {
        if (connection() !== id) return;
        if (error === "busy") await disconnect();
        else updateObserver({ busy: false, issue: "runtime_unavailable" });
      }
    },

    async reconnect(endpoint: string, gesture: WifiTrustedGesture, visibility: DocumentVisibilityState) {
      if (!isForegroundGesture(gesture, visibility) || !view.canReconnect || !remembered) return;
      if (!wifiEndpoint(endpoint)) {
        update({ state: "invalid_endpoint" });
        return;
      }
      const target = remembered;
      view = { ...view, observer: emptyObserver };
      const started = update({ state: "connecting" }, "reconnect");
      const reconnecting = client.reconnect(endpoint, target);
      starting = reconnecting;
      try {
        const { connectionId, attachment } = await reconnecting;
        if (!isCurrentAction(started)) return;
        const status = { state: "connected", connectionId } as const;
        if (!sameTarget(target, attachment.target)) {
          await runtimeUnavailable(connectionId, attachment, status);
          return;
        }
        update(status, null, { attachment });
      } catch {
        if (!isCurrentAction(started)) return;
        const status = await client.status().catch(() => ({ state: "status_unavailable" } as const));
        if (!isCurrentAction(started)) return;
        update(status, null, { issue: "runtime_unavailable" });
      } finally {
        if (starting === reconnecting) starting = null;
      }
    },

    terminalUnavailable,

    bindTerminal(attachment: WifiAttachment, terminal: WifiTerminal) {
      const id = connection();
      if (!id || view.observer.attachment !== attachment || stream) return;
      terminal.reset(attachment);
      const binding = { terminal, sequence: 0, reading: false };
      stream = binding;
      return {
        async pull() {
          if (stream !== binding || binding.reading) return;
          binding.reading = true;
          const observedAcquisition = view.control.phase === "held" || view.control.phase === "sending"
            ? controlAcquisition : null;
          try {
            const batch = await client.read(id, attachment.scope);
            if (stream !== binding) return;
            if (!sameScope(attachment.scope, batch.scope)
              || !batch.chunks.every(({ sequence }, index) => sequence === binding.sequence + index + 1)) {
              await runtimeUnavailable(id, attachment);
              return;
            }
            if (!batch.controlGranted && observedAcquisition === controlAcquisition &&
              (view.control.phase === "held" || view.control.phase === "sending")) {
              updateControl(readOnlyControl);
            }
            for (const { sequence, bytes, geometry } of batch.chunks) {
              if (stream !== binding) return;
              if (geometry) {
                // CAN ends any partial escape from the retired grid. RIS
                // resets the existing terminal before the fresh PTY redraw.
                await terminal.write(Uint8Array.of(0x18, 0x1b, 0x63));
                if (stream !== binding) return;
                terminal.resize(geometry.cols, geometry.rows);
              } else {
                await terminal.write(bytes);
              }
              binding.sequence = sequence;
            }
          } catch (error) {
            if (stream === binding && error !== "busy") await runtimeUnavailable(id, attachment);
          } finally {
            binding.reading = false;
          }
        },
        dispose() {
          if (stream === binding) void terminalUnavailable(attachment);
        },
      };
    },
  };
}

const phoneMessages = {
  disconnected: "З’єднання з Mac відсутнє. Введіть адресу й порт, показані на Mac.",
  connecting: "Підключаємося до Mac…",
  pairing_pending: "Звірте відбиток із кодом на Mac. Підтверджуйте лише повний збіг.",
  awaiting_mac_approval: "Дочекайтеся схвалення на Mac.",
  saving_host_pin: "Зберігаємо підтвердження пари…",
  connected: "Пару підтверджено. iPhone підключено до Mac.",
  pairing_ended: "Сполучення відхилено або перервано. Перевірте Mac і повторіть підключення.",
  protocol_rejected: "З’єднання відхилено. Перевірте адресу й повторіть підключення.",
  reconnect: "З’єднання втрачено. Перевірте поточну адресу Mac і підключіться знову.",
  unreachable: "Mac недоступний. Перевірте Wi-Fi й порт на Mac. У налаштуваннях iPhone увімкніть «Локальна мережа» для Remote Sessions і повторіть підключення.",
  host_pin_changed: "Збережений ключ Mac не збігається. Перевірте адресу Mac або створіть пару заново зі звіркою відбитка.",
  key_store_unavailable: "Не вдалося отримати доступ до сховища ключів iPhone. Розблокуйте iPhone і повторіть підключення.",
  invalid_endpoint: "Введіть приватну IPv4-адресу й порт з екрана Mac.",
  status_unavailable: "Стан підключення не підтверджено. Повторіть підключення за поточною адресою Mac.",
} satisfies Record<PhoneViewStatus["state"], string>;

const controlMessages = {
  denied: "Mac не надав керування.",
  busy: "Mac ще обробляє попередній запит керування.",
};
const inputMessages = {
  accepted: "Mac прийняв введення.",
  rejected: "Mac відхилив введення.",
  unknown: "Доставку попереднього введення не підтверджено.",
  busy: "Mac ще обробляє попередній запит.",
};

export function wifiPhonePresentation(view: WifiPhoneView) {
  const { status, action, observer, control, inputReceipt } = view;
  const active = phoneActive(status);
  return {
    message: action === "disconnect" ? "Роз’єднуємо…" : action === "confirm" ? "Надсилаємо підтвердження…" : phoneMessages[status.state],
    connectLabel: status.state === "disconnected" ? "Підключитися" : "Повторити підключення",
    canConnect: !active && action === null,
    canDisconnect: active && action !== "connect",
    canRepair: canRepairPhone(view),
    pollStatus: active && action === null,
    runtimeAccess: observer.page || observer.attachment ? "observer" : "pending_review",
    controlMessage: control.notice ? controlMessages[control.notice] : null,
    inputMessage: inputReceipt ? inputMessages[inputReceipt] : null,
  } as const;
}
