export type WifiInvoke = (command: string, args?: Record<string, unknown>) => Promise<unknown>;

let tauriInvoke: WifiInvoke | undefined;
const invokeNative: WifiInvoke = async (command, args) => {
  const invoke = tauriInvoke ??= (await import("@tauri-apps/api/core")).invoke;
  return invoke(command, args);
};

export type WifiAddress = { readonly interface: string; readonly index: number; readonly address: string };
export type WifiOwnerRequest = { readonly op: "status" | "disable" }
  | { readonly op: "enable"; readonly selection: WifiAddress }
  | { readonly op: "approve" | "deny"; readonly handle: string; readonly fingerprint: string }
  | { readonly op: "revoke"; readonly device_id: string };
export type WifiOwnerGeneration = { readonly instance: string; readonly revision: number };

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
  readonly pairingUnconfirmed: boolean;
  readonly generation?: WifiOwnerGeneration;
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
    candidates, endpoint, issue, owner_generation: ownerGeneration, pairing_handle: handle, pairing_fingerprint: code,
    pairing_phone_confirmed: phoneConfirmed, paired_phone: pairedPhone, pairing_unconfirmed: pairingUnconfirmed,
  } = record(value);
  const normalizedPairingUnconfirmed = pairingUnconfirmed === undefined ? false : pairingUnconfirmed;
  let pending: WifiOwnerStatus["pending"] = null;
  if (matches(handle, uuid) && matches(code, fingerprint) && typeof phoneConfirmed === "boolean") {
    pending = { handle, fingerprint: code, phoneConfirmed };
  } else if (handle !== undefined || code !== undefined || phoneConfirmed !== false) {
    throw new Error("Invalid Wi-Fi owner status");
  }
  if (!Array.isArray(candidates) || typeof normalizedPairingUnconfirmed !== "boolean"
    || (endpoint !== null && !wifiEndpoint(endpoint))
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
  const status = {
    candidates: addresses,
    endpoint,
    issue,
    pending,
    pairedPhone: pairedPhone ?? null,
    pairingUnconfirmed: normalizedPairingUnconfirmed,
  };
  if (ownerGeneration === undefined) return status;
  const { instance, revision } = record(ownerGeneration);
  if (!matches(instance, uuid) || !boundedInt(revision, 0, Number.MAX_SAFE_INTEGER)) {
    throw new Error("Invalid Wi-Fi owner status");
  }
  return { ...status, generation: { instance, revision } };
}

export function createWifiOwnerClient(call: WifiInvoke = invokeNative) {
  return async (request: WifiOwnerRequest, ownerGeneration?: WifiOwnerGeneration): Promise<WifiOwnerStatus> => {
    const args = ownerGeneration ? { request, ownerGeneration } : { request };
    const reply = parseWifiOwnerStatus(await call("wifi_owner_listener", args));
    const generation = reply.generation;
    if (request.op === "enable" && ownerGeneration && (!generation ||
      generation.instance !== ownerGeneration.instance || generation.revision !== ownerGeneration.revision)) {
      throw new Error("Wi-Fi owner action was interrupted");
    }
    return reply;
  };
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
  return {
    async beginRenderer() {
      const rendererEpoch = await call("wifi_phone_begin_renderer");
      if (!boundedInt(rendererEpoch, 1, 0xffff_ffff)) throw new Error("Invalid Wi-Fi renderer epoch");
      return rendererEpoch;
    },
    async reserve(rendererEpoch: number) {
      const id = await call("wifi_phone_reserve", { rendererEpoch });
      if (!matches(id, attempt)) throw new Error("Invalid Wi-Fi connection ID");
      return id;
    },
    async status(connectionId: string) {
      let timer: ReturnType<typeof setTimeout> | undefined;
      try {
        const status = await Promise.race([
          call("wifi_phone_status", { connectionId }),
          new Promise<never>((_, reject) => {
            timer = setTimeout(() => reject(new Error("Wi-Fi phone status timed out")), 2250);
          }),
        ]);
        const parsed = parseWifiPhoneStatus(status);
        const reported = statusEpoch(parsed);
        if (reported && reported !== connectionId) throw new Error("Invalid Wi-Fi connection ID");
        return parsed;
      } finally {
        clearTimeout(timer);
      }
    },
    async probe() {
      try {
        const status = parseWifiPhoneStatus(await call("wifi_phone_status"));
        return status.state === "disconnected" ? status : null;
      } catch {
        return null;
      }
    },
    connect: async (endpoint: string, connectionId: string, rendererEpoch: number) =>
      parseWifiPhoneStatus(await call("wifi_phone_connect", { request: { endpoint }, connectionId, rendererEpoch })),
    repair: async (endpoint: string, connectionId: string, rendererEpoch: number) =>
      parseWifiPhoneStatus(await call("wifi_phone_repair", { request: { endpoint }, connectionId, rendererEpoch })),
    async disconnect(rendererEpoch: number) {
      await call("wifi_phone_disconnect", { rendererEpoch });
    },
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
    async reconnect(endpoint: string, target: WifiTarget, connectionId: string, rendererEpoch: number) {
      const response = record(await call("wifi_phone_reconnect", { request: { endpoint }, target, connectionId, rendererEpoch }));
      if (response.connectionId !== connectionId) throw new Error("Invalid Wi-Fi connection ID");
      const { attachment } = response;
      return { connectionId, attachment: parseWifiAttachment(attachment) };
    },
  };
}

export const wifiPhoneClient = createWifiPhoneClient();

const disconnected = { state: "disconnected" } as const;

type PhoneViewStatus = WifiPhoneStatus | { readonly state: "invalid_endpoint" | "status_unavailable" | "pairing_ended" };
type PhoneAction = "connect" | "confirm" | "reconnect" | null;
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
  readonly canType: boolean;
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

function statusEpoch(status: PhoneViewStatus) {
  if (status.state === "connected") return status.connectionId;
  if (status.state === "pairing_pending") return status.attempt_id;
  return null;
}

export function createWifiPhoneFlow(initial: WifiPhoneStatus, onChange: (view: WifiPhoneView) => void,
  client = wifiPhoneClient, initialRendererEpoch: number | null = null) {
  let view: WifiPhoneView = {
    status: initial, action: null, observer: emptyObserver, control: readOnlyControl, inputReceipt: null,
    canType: false, canReconnect: false,
  };
  let remembered: WifiTarget | null = null;
  let epoch = statusEpoch(initial);
  let rendererEpoch = initialRendererEpoch;
  let rendererActive = true;
  let refreshing: { readonly id: string } | null = null;
  let stream: { readonly terminal: WifiTerminal; sequence: number; reading: boolean } | null = null;
  let controlAcquisition = 0;
  const pendingInputs = new Set<WifiAttachment>();
  let latestInput = 0;

  const connection = () => rendererActive && view.status.state === "connected" ? epoch : null;
  const isCurrentAction = (started: WifiPhoneView) =>
    rendererActive && view.status === started.status && view.action === started.action;

  function update(status: PhoneViewStatus, action: PhoneAction = null, observer: Partial<ObserverView> = {}) {
    const next = status.state === "connected" ? status.connectionId : null;
    const current = view.status.state === "connected" ? view.status.connectionId : null;
    const currentObserver = current === next ? view.observer : emptyObserver;
    return publish(status, action, { ...currentObserver, ...observer });
  }

  function publish(status: PhoneViewStatus, action: PhoneAction, observer: ObserverView,
    control = view.control, inputReceipt = view.inputReceipt) {
    if (observer.attachment !== view.observer.attachment) {
      retireTerminal();
      control = readOnlyControl;
    }
    const attachment = observer.attachment;
    const canType = rendererActive && status.state === "connected" && !action &&
      control.phase === "held" && attachment !== null && !pendingInputs.has(attachment);
    view = { status, action, observer, control, inputReceipt, canType,
      canReconnect: remembered !== null && !action && !phoneActive(status) };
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
    if (!id || !view.canType || pendingInputs.has(attachment)) return;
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

  async function detachView(id: string, attachment: WifiAttachment, status = view.status,
    issue: ObserverView["issue"] = "runtime_unavailable") {
    update(status, null, { attachment: null, busy: true, issue });
    try {
      await client.detach(id, attachment.scope);
    } catch (error) {
      if (connection() !== id) return;
      if (error !== "view_retired") {
        await retire({ state: "reconnect" }, { issue: "runtime_unavailable" });
        return;
      }
    }
    if (connection() === id) updateObserver({ busy: false });
  }

  function viewRetired(id: string, attachment: WifiAttachment) {
    if (connection() === id && view.observer.attachment === attachment) {
      updateObserver({ attachment: null, issue: "runtime_unavailable" });
    }
  }

  async function terminalUnavailable(attachment: WifiAttachment) {
    const id = connection();
    if (id && view.observer.attachment === attachment) await detachView(id, attachment);
  }

  async function retire(status: PhoneViewStatus, observer: Partial<ObserverView> = {}) {
    const retiredRenderer = rendererEpoch;
    rendererEpoch = null;
    epoch = null;
    const retirement = retiredRenderer === null ? undefined : client.disconnect(retiredRenderer).catch(() => {});
    update(status, null, observer);
    await retirement;
  }

  async function reserve(started: WifiPhoneView) {
    const currentRenderer = await client.beginRenderer();
    if (!isCurrentAction(started)) return;
    rendererEpoch = currentRenderer;
    const id = await client.reserve(currentRenderer);
    if (!isCurrentAction(started)) return;
    epoch = id;
    return { id, rendererEpoch: currentRenderer };
  }

  function applyStatus(id: string, status: WifiPhoneStatus) {
    const reported = statusEpoch(status);
    if ((reported && reported !== id) || (connection() === id && status.state !== "connected" && phoneActive(status))) {
      return retire({ state: "status_unavailable" });
    }
    if (!phoneActive(status)) return retire(status);
    update(status);
  }

  function disconnect() {
    if (epoch || view.action || view.status.state !== "disconnected") return retire(disconnected);
  }

  async function startConnection(endpoint: string, start: typeof client.connect) {
    if (!rendererActive || view.action || phoneActive(view.status)) return;
    if (!wifiEndpoint(endpoint)) {
      update({ state: "invalid_endpoint" });
      return;
    }
    remembered = null;
    view = { ...view, observer: emptyObserver };
    const started = update({ state: "connecting" }, "connect");
    try {
      const reserved = await reserve(started);
      if (!reserved || !isCurrentAction(started)) return;
      const { id, rendererEpoch } = reserved;
      const status = await start(endpoint, id, rendererEpoch);
      if (isCurrentAction(started)) await applyStatus(id, status);
    } catch (error) {
      if (isCurrentAction(started)) await retire({ state: error === "invalid_endpoint" ? "invalid_endpoint" : "status_unavailable" });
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

    setRendererActive(active: boolean) {
      rendererActive = active;
      if (!active) return disconnect();
    },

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
        } else if (error === "view_retired") {
          viewRetired(id, attachment);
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
        } else if (error === "view_retired") {
          viewRetired(id, attachment);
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
      const id = epoch;
      if (!rendererActive || !id || refreshing?.id === id || !phoneActive(observed.status)) return;
      const request = { id };
      refreshing = request;
      try {
        const status = await client.status(id);
        if (epoch !== id) return;
        if (phoneActive(status) && (!isCurrentAction(observed) || observed.action)) return;
        const state = view.status.state;
        const wasPairing = state === "pairing_pending" || state === "awaiting_mac_approval" || state === "saving_host_pin";
        if (status.state === "reconnect" && wasPairing) await retire({ state: "pairing_ended" });
        else await applyStatus(id, status);
      } catch {
        if (epoch === id) await retire({ state: "status_unavailable" });
      } finally {
        if (refreshing === request) refreshing = null;
      }
    },

    confirmationHandler(attemptId: string, displayedFingerprint: string) {
      return async (gesture: WifiTrustedGesture, visibility: DocumentVisibilityState) => {
        const { status, action } = view;
        if (!rendererActive || !isForegroundGesture(gesture, visibility) || action || status.state !== "pairing_pending" ||
          status.attempt_id !== attemptId || status.fingerprint !== displayedFingerprint) return;
        const confirming = update(status, "confirm");
        try {
          const result = await client.confirm(attemptId);
          if (!isCurrentAction(confirming)) return;
          if (result.state === "awaiting_mac_approval" && result.fingerprint === displayedFingerprint) update(result);
          else await retire({ state: "status_unavailable" });
        } catch (error) {
          if (isCurrentAction(confirming)) await retire({ state: error === "stale_attempt" ? "pairing_ended" : "status_unavailable" });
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
          await detachView(id, attached);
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
      await detachView(id, attachment, view.status, null);
    },

    async reconnect(endpoint: string, gesture: WifiTrustedGesture, visibility: DocumentVisibilityState) {
      if (!rendererActive || !isForegroundGesture(gesture, visibility) || !view.canReconnect || !remembered) return;
      if (!wifiEndpoint(endpoint)) {
        update({ state: "invalid_endpoint" });
        return;
      }
      const target = remembered;
      view = { ...view, observer: emptyObserver };
      const started = update({ state: "connecting" }, "reconnect");
      try {
        const reserved = await reserve(started);
        if (!reserved || !isCurrentAction(started)) return;
        const { connectionId, attachment } = await client.reconnect(endpoint, target, reserved.id, reserved.rendererEpoch);
        if (!isCurrentAction(started)) return;
        const status = { state: "connected", connectionId } as const;
        if (!sameTarget(target, attachment.target)) {
          await detachView(connectionId, attachment, status);
          return;
        }
        update(status, null, { attachment });
      } catch (error) {
        const id = epoch;
        if (!isCurrentAction(started)) return;
        const status = id ? await client.status(id).catch(() => null) : null;
        if (!isCurrentAction(started)) return;
        if (status?.state === "connected" && status.connectionId === id &&
          (error === "pending_review" || error === "unavailable" || error === "busy")) {
          update(status, null, { issue: error === "pending_review" ? "pending_review" : "runtime_unavailable" });
          return;
        }
        await retire(status && !phoneActive(status) ? status : { state: "status_unavailable" },
          { issue: "runtime_unavailable" });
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
              await detachView(id, attachment);
              return;
            }
            if (!batch.controlGranted && observedAcquisition === controlAcquisition &&
              (view.control.phase === "held" || view.control.phase === "sending")) {
              updateControl(readOnlyControl);
            }
            for (const { sequence, bytes, geometry } of batch.chunks) {
              if (stream !== binding) return;
              if (geometry) {
                await terminal.write(Uint8Array.of(0x18, 0x1b, 0x63));
                if (stream !== binding) return;
                terminal.resize(geometry.cols, geometry.rows);
              } else {
                await terminal.write(bytes);
              }
              binding.sequence = sequence;
            }
          } catch (error) {
            if (stream !== binding) return;
            if (error === "view_retired") viewRetired(id, attachment);
            else if (error !== "busy") await detachView(id, attachment);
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
    message: action === "confirm" ? "Надсилаємо підтвердження…" : phoneMessages[status.state],
    connectLabel: status.state === "disconnected" ? "Підключитися" : "Повторити підключення",
    canConnect: !active && action === null,
    canDisconnect: active && action !== "connect",
    canRepair: canRepairPhone(view),
    pollStatus: active,
    runtimeAccess: observer.page || observer.attachment ? "observer" : "pending_review",
    controlMessage: control.notice ? controlMessages[control.notice] : null,
    inputMessage: inputReceipt ? inputMessages[inputReceipt] : null,
  } as const;
}
