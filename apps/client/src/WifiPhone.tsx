import { useEffect, useState } from "react";
import { createWifiPhoneFlow, wifiPhonePresentation } from "./wifi-client.ts";
import type { WifiPhoneStatus, WifiPhoneView } from "./wifi-client.ts";

const runtimeNotices = {
  pending_review: "Доступ до запущених процесів очікує на перевірку.",
} as const;

export function WifiPhone({ initialStatus }: { readonly initialStatus: WifiPhoneStatus }) {
  const [endpoint, setEndpoint] = useState("");
  const [view, setView] = useState<WifiPhoneView>({ status: initialStatus, action: null });
  const [flow] = useState(() => createWifiPhoneFlow(initialStatus, setView));
  const { status, action } = view;
  const presentation = wifiPhonePresentation(view);

  useEffect(() => {
    if (!wifiPhonePresentation(view).pollStatus) return;
    const timer = setTimeout(() => void flow.refresh(), 750);
    return () => clearTimeout(timer);
  }, [flow, view]);

  return <div className="app">
    <header className="titlebar"><strong>Remote Sessions</strong></header>
    <main style={{ padding: "16px 18px", maxWidth: "32rem" }}>
      <h1 style={{ fontSize: "1.25rem" }}>Підключення до Mac через Wi-Fi</h1>
      <form onSubmit={event => {
        event.preventDefault();
        if (document.visibilityState === "visible") void flow.connect(endpoint.trim());
      }}>
        <label htmlFor="wifi-phone-address">Адреса й порт Mac</label>
        <input id="wifi-phone-address" type="text" value={endpoint}
          style={{ display: "block", width: "100%", minHeight: 44, fontSize: 16, marginTop: 6 }}
          placeholder="192.168.1.12:7332" maxLength={21} readOnly={!presentation.canConnect}
          autoCapitalize="none" autoCorrect="off" autoComplete="off" spellCheck={false}
          aria-describedby="wifi-phone-status" onChange={event => setEndpoint(event.currentTarget.value)} />
        <p id="wifi-phone-status" role="status">{presentation.message}</p>
        <div className="terminal-controls">
          {presentation.canConnect && <button type="submit" disabled={!endpoint.trim()}>{presentation.connectLabel}</button>}
          {presentation.canRepair && <button type="button" disabled={!endpoint.trim()} onClick={() => {
            if (document.visibilityState === "visible") void flow.connect(endpoint.trim(), "repair");
          }}>Створити пару заново</button>}
          {presentation.canDisconnect && <button type="button" onClick={() => void flow.disconnect()}>Від’єднатися</button>}
        </div>
      </form>
      {status.state === "pairing_pending" && <div key={status.attempt_id} style={{ marginTop: 16 }}>
        <p>Відбиток <code>{status.fingerprint}</code></p>
        <div className="terminal-controls">
          <button type="button" disabled={action === "confirm"}
            onClick={flow.confirmationHandler(status.attempt_id, status.fingerprint)}>Підтвердити відбиток</button>
        </div>
      </div>}
      {status.state === "awaiting_mac_approval" && <p>Відбиток <code>{status.fingerprint}</code></p>}
      <p className="input-note" style={{ paddingInline: 0 }}>{runtimeNotices[presentation.runtimeAccess]}</p>
    </main>
  </div>;
}
