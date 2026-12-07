import { invoke } from "@tauri-apps/api/core";

export type WifiInvoke = (command: string, args?: Record<string, unknown>) => Promise<unknown>;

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

export function createWifiOwnerClient(call: WifiInvoke = invoke) {
  return async (request: WifiOwnerRequest): Promise<WifiOwnerStatus> =>
    parseWifiOwnerStatus(await call("wifi_owner_listener", { request }));
}

export const wifiOwnerClient = createWifiOwnerClient();

export type WifiPhoneStatus =
  | { readonly state: "pairing_pending"; readonly fingerprint: string; readonly attempt_id: string }
  | { readonly state: "awaiting_mac_approval"; readonly fingerprint: string }
  | { readonly state: "connecting" | "saving_host_pin" | "connected" | "key_store_unavailable" | "host_pin_changed"
      | "unreachable" | "protocol_rejected" | "reconnect" | "disconnected" };

function parseWifiPhoneStatus(value: unknown): WifiPhoneStatus {
  const { state, fingerprint: code, attempt_id, advice } = record(value);
  switch (state) {
    case "pairing_pending":
      if (matches(code, fingerprint) && matches(attempt_id, /^[A-Za-z0-9_-]{1,64}$/)) {
        return { state, fingerprint: code, attempt_id };
      }
      break;
    case "awaiting_mac_approval":
      if (matches(code, fingerprint)) return { state, fingerprint: code };
      break;
    case "unreachable":
      if (typeof advice === "string" && advice.length > 0 && advice.length <= 512) return { state };
      break;
    case "connecting":
    case "saving_host_pin":
    case "connected":
    case "key_store_unavailable":
    case "host_pin_changed":
    case "protocol_rejected":
    case "reconnect":
    case "disconnected":
      return { state };
  }
  throw new Error("Invalid Wi-Fi phone status");
}

export function createWifiPhoneClient(call: WifiInvoke = invoke) {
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
  };
}

export const wifiPhoneClient = createWifiPhoneClient();

const disconnected = { state: "disconnected" } as const;

type PhoneViewStatus = WifiPhoneStatus | { readonly state: "invalid_endpoint" | "status_unavailable" | "pairing_ended" };
type PhoneAction = "connect" | "confirm" | "disconnect" | null;
export type WifiPhoneView = { readonly status: PhoneViewStatus; readonly action: PhoneAction };

function phoneActive(status: PhoneViewStatus): boolean {
  return status.state === "connecting" || status.state === "pairing_pending" ||
    status.state === "awaiting_mac_approval" || status.state === "saving_host_pin" || status.state === "connected";
}

export function createWifiPhoneFlow(initial: WifiPhoneStatus, onChange: (view: WifiPhoneView) => void, client = wifiPhoneClient) {
  let view: WifiPhoneView = { status: initial, action: null };

  function update(status: PhoneViewStatus, action: PhoneAction = null) {
    view = { status, action };
    onChange(view);
    return view;
  }

  return {
    get view() { return view; },

    async connect(endpoint: string, mode: "connect" | "repair" = "connect") {
      if (view.action || phoneActive(view.status) || (mode === "repair" && view.status.state !== "host_pin_changed")) return;
      if (!wifiEndpoint(endpoint)) {
        update({ state: "invalid_endpoint" });
        return;
      }
      const started = update({ state: "connecting" }, "connect");
      try {
        const status = await client[mode](endpoint);
        if (view === started) update(status);
      } catch (error) {
        if (view === started) update({ state: error === "invalid_endpoint" ? "invalid_endpoint" : "status_unavailable" });
      }
    },

    async disconnect() {
      if (view.action === "connect" || view.action === "disconnect" || !phoneActive(view.status)) return;
      const started = update(disconnected, "disconnect");
      try {
        const status = await client.disconnect();
        if (view === started) update(status.state === "disconnected" ? status : { state: "status_unavailable" });
      } catch {
        if (view === started) update({ state: "status_unavailable" });
      }
    },

    async refresh() {
      const observed = view;
      if (observed.action || !phoneActive(observed.status)) return;
      try {
        const status = await client.status();
        if (view !== observed) return;
        const wasPairing = observed.status.state === "pairing_pending" ||
          observed.status.state === "awaiting_mac_approval" || observed.status.state === "saving_host_pin";
        update(status.state === "reconnect" && wasPairing ? { state: "pairing_ended" } : status);
      } catch {
        if (view === observed) update({ state: "status_unavailable" });
      }
    },

    confirmationHandler(attemptId: string, displayedFingerprint: string) {
      return async () => {
        const { status, action } = view;
        if (action || status.state !== "pairing_pending" || status.attempt_id !== attemptId ||
          status.fingerprint !== displayedFingerprint) return;
        const confirming = update(status, "confirm");
        try {
          const result = await client.confirm(attemptId);
          if (view !== confirming) return;
          update(result.state === "awaiting_mac_approval" && result.fingerprint === displayedFingerprint
            ? result : { state: "status_unavailable" });
        } catch (error) {
          if (view === confirming) update({ state: error === "stale_attempt" ? "pairing_ended" : "status_unavailable" });
        }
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

export function wifiPhonePresentation({ status, action }: WifiPhoneView) {
  const active = phoneActive(status);
  return {
    message: action === "disconnect" ? "Роз’єднуємо…" : action === "confirm" ? "Надсилаємо підтвердження…" : phoneMessages[status.state],
    connectLabel: status.state === "disconnected" ? "Підключитися" : "Повторити підключення",
    canConnect: !active && action === null,
    canDisconnect: active && action !== "connect",
    canRepair: status.state === "host_pin_changed" && action === null,
    pollStatus: active && action === null,
    runtimeAccess: "pending_review",
  } as const;
}
