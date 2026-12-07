import { useCallback, useEffect, useRef, useState } from "react";
import { wifiOwnerClient } from "./wifi-client.ts";
import type { WifiAddress, WifiOwnerRequest, WifiOwnerStatus } from "./wifi-client.ts";

const wifiIssues = {
  address_unavailable: "Вибрана адреса Wi-Fi більше не доступна.",
  already_enabled: "Спочатку вимкніть поточний порт Wi-Fi.",
  bind_failed: "Не вдалося відкрити порт на вибраній адресі.",
  interface_lost: "Підключення Wi-Fi або його адреса змінилися. Порт закрито.",
  listener_failed: "Порт Wi-Fi закрито через помилку з’єднання.",
  key_store_unavailable: "Не вдалося отримати доступ до сховища ключів Mac. Розблокуйте його й повторіть спробу.",
  pairing_unavailable: "Не вдалося перевірити пару. Повторіть перевірку на Mac.",
  pairing_not_pending: "Ця спроба сполучення вже завершилася. Звірте відбиток нової спроби.",
  phone_not_confirmed: "Спочатку підтвердьте збіг відбитка на iPhone.",
  phone_not_paired: "Цей iPhone більше не сполучено.",
} as const;

function wifiAddressKey(address: WifiAddress): string {
  return `${address.interface}/${address.index}/${address.address}`;
}

export function WifiOwner() {
  const [status, setStatus] = useState<WifiOwnerStatus | null>(null);
  const latest = useRef<WifiOwnerStatus | null>(null);
  const [selection, setSelection] = useState("");
  const [busy, setBusy] = useState(false);
  const [unavailable, setUnavailable] = useState(false);
  const mutation = useRef(false);
  const revision = useRef(0);

  const exchange = useCallback(async (request: WifiOwnerRequest) => {
    if (mutation.current) return;
    if (request.op === "approve" || request.op === "deny") {
      const pending = latest.current?.pending;
      if (pending?.handle !== request.handle || pending.fingerprint !== request.fingerprint ||
        (request.op === "approve" && !pending.phoneConfirmed)) return;
    }
    if (request.op === "revoke" && latest.current?.pairedPhone !== request.device_id) return;
    const changing = request.op !== "status";
    if (changing) {
      mutation.current = true;
      setBusy(true);
    }
    const current = ++revision.current;
    try {
      const reply = await wifiOwnerClient(request);
      if (current !== revision.current) return;
      latest.current = reply;
      setStatus(reply);
      setUnavailable(false);
      setSelection(previous => reply.candidates.some(address => wifiAddressKey(address) === previous) ? previous : "");
    } catch {
      if (current === revision.current) {
        latest.current = null;
        setUnavailable(true);
      }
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
  const pending = unavailable ? null : status?.pending;
  const pairedPhone = unavailable ? null : status?.pairedPhone;
  const message = unavailable ? "Не вдалося перевірити стан порту Wi-Fi."
    : endpoint ? `Порт Wi-Fi відкрито · ${endpoint}`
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
    {!unavailable && status?.issue && <small role="status">{wifiIssues[status.issue]}</small>}
    <div className="terminal-controls">
      <button type="button" disabled={busy || unavailable || !!endpoint || !selected}
        onClick={() => selected && void exchange({ op: "enable", selection: selected })}>Увімкнути</button>
      <button type="button" disabled={busy || (!endpoint && !unavailable)}
        onClick={() => void exchange({ op: "disable" })}>Вимкнути</button>
    </div>
    {pending && <div key={pending.handle}>
      <small>Відбиток iPhone · <code>{pending.fingerprint}</code></small>
      <small>{pending.phoneConfirmed ? "Звірте відбиток перед схваленням."
        : "Підтвердьте збіг відбитка на iPhone."}</small>
      <div className="terminal-controls">
        <button type="button" disabled={busy || !pending.phoneConfirmed}
          onClick={() => void exchange({ op: "approve", handle: pending.handle, fingerprint: pending.fingerprint })}>Схвалити</button>
        <button type="button" disabled={busy}
          onClick={() => void exchange({ op: "deny", handle: pending.handle, fingerprint: pending.fingerprint })}>Відхилити</button>
      </div>
    </div>}
    {pairedPhone && <div key={pairedPhone}>
      <small>Сполучений iPhone</small>
      <div className="terminal-controls">
        <button type="button" disabled={busy}
          onClick={() => void exchange({ op: "revoke", device_id: pairedPhone })}>Відкликати доступ iPhone</button>
      </div>
    </div>}
  </section>;
}
