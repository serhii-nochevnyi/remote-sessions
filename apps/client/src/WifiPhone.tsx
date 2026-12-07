import { useEffect, useRef, useState } from "react";
import type { Terminal as XTerm } from "@xterm/xterm";
import { createWifiPhoneFlow, wifiPhonePresentation } from "./wifi-client.ts";
import type { WifiAttachment, WifiPhoneStatus, WifiPhoneView } from "./wifi-client.ts";

const observerIssues = {
  inventory_unavailable: "Не вдалося завантажити сесії.",
  runtime_unavailable: "Цей процес недоступний.",
  pending_review: "Доступ до запущених процесів очікує на перевірку.",
};
const rowStates = { running: "Працює", exited: "Завершено", unavailable: "Недоступно" };

function PhoneTerminal({ attachment, flow }: {
  readonly attachment: WifiAttachment;
  readonly flow: ReturnType<typeof createWifiPhoneFlow>;
}) {
  const container = useRef<HTMLDivElement>(null);

  useEffect(() => {
    const element = container.current;
    if (!element) return;
    let terminal: XTerm | undefined;
    let finishWrite: (() => void) | undefined;
    let disposed = false;
    let timer: ReturnType<typeof setTimeout> | undefined;
    let disposeBinding: (() => void) | undefined;
    const disposeTerminal = () => {
      if (disposed) return;
      disposed = true;
      clearTimeout(timer);
      terminal?.dispose();
      terminal = undefined;
      finishWrite?.();
      finishWrite = undefined;
    };
    const mount = async () => {
      const [{ Terminal }] = await Promise.all([
        import("@xterm/xterm"),
        import("@xterm/xterm/css/xterm.css"),
      ]);
      if (disposed) return;
      const binding = flow.bindTerminal(attachment, {
        reset({ cols, rows }) {
          terminal = new Terminal({
            cols, rows, disableStdin: true, fontSize: 13, lineHeight: 1.25, scrollback: 2000,
            fontFamily: "Menlo, Monaco, monospace", screenReaderMode: true,
            theme: { background: "#111a21", foreground: "#d9e6e2" },
            linkHandler: { activate() {} },
          });
          terminal.open(element);
        },
        write(bytes) {
          return new Promise<void>(resolve => {
            if (!terminal) {
              resolve();
              return;
            }
            finishWrite = resolve;
            terminal.write(bytes, () => {
              finishWrite = undefined;
              resolve();
            });
          });
        },
        dispose: disposeTerminal,
      });
      if (!binding) return;
      disposeBinding = binding.dispose;
      const pull = async () => {
        await binding.pull();
        if (!disposed) timer = setTimeout(pull, 50);
      };
      timer = setTimeout(pull, 0);
    };
    void mount().catch(() => {
      if (disposed) return;
      disposeTerminal();
      void flow.terminalUnavailable(attachment);
    });
    return () => {
      disposeBinding?.();
      disposeTerminal();
    };
  }, [attachment, flow]);

  return <section aria-label="Термінал у режимі перегляду">
    <p role="status">Лише перегляд · Сітка {attachment.cols}×{attachment.rows}</p>
    <div ref={container} className="live-terminal" style={{ maxHeight: "55dvh", background: "#111a21" }} />
  </section>;
}

export function WifiPhone({ initialStatus }: { readonly initialStatus: WifiPhoneStatus }) {
  const [endpoint, setEndpoint] = useState("");
  const [snapshot, setView] = useState<WifiPhoneView | null>(null);
  const [flow] = useState(() => createWifiPhoneFlow(initialStatus, setView));
  const view = snapshot ?? flow.view;
  const { status, action, observer, canReconnect } = view;
  const presentation = wifiPhonePresentation(view);
  const connectionId = status.state === "connected" ? status.connectionId : null;

  useEffect(() => {
    if (!wifiPhonePresentation(view).pollStatus) return;
    const timer = setTimeout(() => void flow.refresh(), 750);
    return () => clearTimeout(timer);
  }, [flow, view]);

  useEffect(() => {
    const disconnect = () => { void flow.disconnect(); };
    const visibilityChanged = () => {
      if (document.visibilityState !== "visible") disconnect();
    };
    document.addEventListener("visibilitychange", visibilityChanged);
    window.addEventListener("pagehide", disconnect);
    visibilityChanged();
    return () => {
      document.removeEventListener("visibilitychange", visibilityChanged);
      window.removeEventListener("pagehide", disconnect);
    };
  }, [flow]);

  useEffect(() => {
    if (connectionId && document.visibilityState === "visible") void flow.loadInitialPage(connectionId);
  }, [flow, connectionId]);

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
          placeholder="192.168.1.12:7332" maxLength={21} readOnly={!presentation.canConnect && !canReconnect}
          autoCapitalize="none" autoCorrect="off" autoComplete="off" spellCheck={false}
          aria-describedby="wifi-phone-status" onChange={event => setEndpoint(event.currentTarget.value)} />
        <p id="wifi-phone-status" role="status">{presentation.message}</p>
        <div className="terminal-controls">
          {presentation.canConnect && <button type="submit" disabled={!endpoint.trim()}>{presentation.connectLabel}</button>}
          {presentation.canRepair && <button type="button" disabled={!endpoint.trim()} onClick={() => {
            if (document.visibilityState === "visible") void flow.connect(endpoint.trim(), "repair");
          }}>Створити пару заново</button>}
          {canReconnect && <button type="button" disabled={!endpoint.trim()} onClick={() => {
            if (document.visibilityState === "visible") void flow.reconnect(endpoint.trim());
          }}>Підключитися до того ж процесу</button>}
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
      {observer.issue && <p role="status">{observerIssues[observer.issue]}</p>}
      {presentation.runtimeAccess === "pending_review" && observer.issue !== "pending_review" &&
        <p className="input-note" style={{ paddingInline: 0 }}>{observerIssues.pending_review}</p>}
      {status.state === "connected" && (observer.attachment
        ? <>
          <PhoneTerminal attachment={observer.attachment} flow={flow} />
          <div className="terminal-controls">
            <button type="button" onClick={() => void flow.detach()}>Закрити перегляд</button>
          </div>
        </>
        : <section aria-label="Керовані сесії" aria-busy={observer.busy}>
          {observer.page && <>
            <h2>Керовані сесії</h2>
            {observer.page.rows.length === 0 && <p>Сесій немає.</p>}
            {observer.page.rows.map(row => <button key={row.sessionId} type="button" className="session-row"
              disabled={observer.busy || row.state !== "running" || !row.runtimeId} onClick={() => void flow.select(row)}>
              <strong>{row.provider === "codex" ? "Codex" : "Claude Code"} · {row.sessionId.slice(0, 8)}</strong>
              <span>{rowStates[row.state]}</span>
            </button>)}
          </>}
          <div className="terminal-controls">
            {!observer.page && <button type="button" disabled={observer.busy} onClick={() => void flow.firstPage()}>
              Переглянути сесії
            </button>}
            {observer.laterPage && <button type="button" disabled={observer.busy} onClick={() => void flow.firstPage()}>
              Перша сторінка
            </button>}
            {observer.page?.nextCursor && <button type="button" disabled={observer.busy} onClick={() => void flow.moreSessions()}>
              Більше сесій
            </button>}
          </div>
        </section>)}
    </main>
  </div>;
}
