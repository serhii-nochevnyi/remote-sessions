import { useEffect, useLayoutEffect, useRef, useState } from "react";
import type { Terminal as XTerm } from "@xterm/xterm";
import { createWifiPhoneFlow, wifiOrdinaryKeys, wifiPhonePresentation } from "./wifi-client.ts";
import type { WifiAttachment, WifiControlView, WifiPhoneStatus, WifiPhoneView } from "./wifi-client.ts";

const observerIssues = {
  inventory_unavailable: "Не вдалося завантажити сесії.",
  runtime_unavailable: "Цей процес недоступний.",
  pending_review: "Доступ до запущених процесів очікує на перевірку.",
};
const rowStates = { running: "Працює", exited: "Завершено", unavailable: "Недоступно" };
const controlLabels = {
  read_only: "Лише перегляд",
  requesting: "Запитуємо керування…",
  held: "Ви керуєте з iPhone",
  sending: "Надсилаємо введення…",
  releasing: "Відпускаємо керування…",
};
const keyLabels = {
  Backspace: "⌫", ArrowLeft: "←", ArrowRight: "→", ArrowUp: "↑", ArrowDown: "↓",
  Tab: "Tab", Escape: "Esc", Enter: "Enter",
};

function PhoneControls({ attachment, control, canType, flow }: {
  readonly attachment: WifiAttachment;
  readonly control: WifiControlView;
  readonly canType: boolean;
  readonly flow: ReturnType<typeof createWifiPhoneFlow>;
}) {
  const field = useRef<HTMLTextAreaElement>(null);
  const hasControl = control.phase === "held" || control.phase === "sending";

  useLayoutEffect(() => {
    const element = field.current;
    if (!element || !hasControl) return;
    let composing = false;
    let compositionEnd: ReturnType<typeof setTimeout> | undefined;
    const startComposition = (event: CompositionEvent) => {
      if (!event.isTrusted) return;
      clearTimeout(compositionEnd);
      composing = true;
    };
    const endComposition = (event: CompositionEvent) => {
      if (!event.isTrusted) return;
      element.value = "";
      clearTimeout(compositionEnd);
      compositionEnd = setTimeout(() => { composing = false; }, 0);
    };
    const blockEdit = (event: Event) => event.preventDefault();
    const beforeInput = (event: InputEvent) => {
      event.preventDefault();
      if (!composing && document.visibilityState === "visible") void flow.typeText(attachment, event);
    };
    const clearEdit = () => { element.value = ""; };
    element.addEventListener("beforeinput", beforeInput);
    element.addEventListener("compositionstart", startComposition);
    element.addEventListener("compositionend", endComposition);
    element.addEventListener("paste", blockEdit);
    element.addEventListener("drop", blockEdit);
    element.addEventListener("input", clearEdit);
    return () => {
      clearTimeout(compositionEnd);
      element.value = "";
      element.removeEventListener("beforeinput", beforeInput);
      element.removeEventListener("compositionstart", startComposition);
      element.removeEventListener("compositionend", endComposition);
      element.removeEventListener("paste", blockEdit);
      element.removeEventListener("drop", blockEdit);
      element.removeEventListener("input", clearEdit);
    };
  }, [attachment, flow, hasControl]);

  return <section aria-label="Керування з iPhone">
    <p role="status">{controlLabels[control.phase]}</p>
    <div className="terminal-controls">
      {hasControl
        ? <button type="button" disabled={control.phase !== "held"} onClick={event => {
          if (document.visibilityState === "visible") void flow.releaseControl(attachment, event.nativeEvent);
        }}>Відпустити керування</button>
        : <button type="button" disabled={control.phase !== "read_only"} onClick={event => {
          if (document.visibilityState === "visible") void flow.requestControl(attachment, event.nativeEvent);
        }}>Взяти керування</button>}
    </div>
    {hasControl && <div>
      <label htmlFor="wifi-phone-input">Введення в термінал</label>
      <textarea id="wifi-phone-input" ref={field} rows={1} disabled={!canType}
        autoCapitalize="none" autoCorrect="off" autoComplete="off" spellCheck={false}
        style={{ display: "block", width: "100%", minHeight: 44, fontSize: 16, marginTop: 6 }} />
      <div className="terminal-controls">
        {wifiOrdinaryKeys.map(key =>
          <button key={key} type="button" aria-label={key} disabled={!canType} onClick={event => {
            if (document.visibilityState === "visible") void flow.typeKey(attachment, key, event.nativeEvent);
          }}>{keyLabels[key]}</button>)}
      </div>
    </div>}
  </section>;
}

function PhoneTerminal({ attachment, flow }: {
  readonly attachment: WifiAttachment;
  readonly flow: ReturnType<typeof createWifiPhoneFlow>;
}) {
  const container = useRef<HTMLDivElement>(null);
  const [grid, setGrid] = useState({ cols: attachment.cols, rows: attachment.rows });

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
          setGrid({ cols, rows });
          terminal = new Terminal({
            cols, rows, disableStdin: true, fontSize: 13, lineHeight: 1.25, scrollback: 2000,
            fontFamily: "Menlo, Monaco, monospace", screenReaderMode: true,
            theme: { background: "#111a21", foreground: "#d9e6e2" },
            linkHandler: { activate() {} },
          });
          terminal.open(element);
        },
        resize(cols, rows) {
          terminal?.resize(cols, rows);
          setGrid({ cols, rows });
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

  return <section aria-label="Вивід термінала">
    <p>Сітка {grid.cols}×{grid.rows}</p>
    <div ref={container} className="live-terminal" style={{ maxHeight: "55dvh", background: "#111a21" }} />
    <details>
      <summary>Ідентифікатори перегляду</summary>
      <dl>
        <dt>Session</dt><dd><code>{attachment.target.sessionId}</code></dd>
        <dt>Runtime</dt><dd><code>{attachment.target.runtimeId}</code></dd>
        <dt>View</dt><dd><code>{attachment.scope.viewId}</code></dd>
        <dt>Епоха підключення</dt><dd><code>{attachment.scope.epoch}</code></dd>
      </dl>
    </details>
  </section>;
}

export function WifiPhone({ initialStatus }: { readonly initialStatus: WifiPhoneStatus }) {
  const [endpoint, setEndpoint] = useState("");
  const [snapshot, setView] = useState<WifiPhoneView | null>(null);
  const [flow] = useState(() => createWifiPhoneFlow(initialStatus, setView));
  const connectActivation = useRef<{ click: MouseEvent; button: HTMLButtonElement } | null>(null);
  const view = snapshot ?? flow.view;
  const { status, action, observer, control, canReconnect } = view;
  const presentation = wifiPhonePresentation(view);
  const connectionId = status.state === "connected" ? status.connectionId : null;

  useEffect(() => {
    if (!presentation.pollStatus) return;
    const timer = setInterval(() => { void flow.refresh(); }, 750);
    return () => clearInterval(timer);
  }, [flow, presentation.pollStatus]);

  useLayoutEffect(() => {
    let pageAvailable = true;
    const retire = () => {
      connectActivation.current = null;
      void flow.setRendererActive(false);
    };
    const visibilityChanged = () => {
      if (pageAvailable && document.visibilityState === "visible") flow.setRendererActive(true);
      else retire();
    };
    const pageHidden = () => {
      pageAvailable = false;
      retire();
    };
    const pageShown = () => {
      pageAvailable = true;
      visibilityChanged();
    };
    document.addEventListener("visibilitychange", visibilityChanged);
    window.addEventListener("pagehide", pageHidden);
    window.addEventListener("pageshow", pageShown);
    visibilityChanged();
    return () => {
      retire();
      document.removeEventListener("visibilitychange", visibilityChanged);
      window.removeEventListener("pagehide", pageHidden);
      window.removeEventListener("pageshow", pageShown);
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
        const activation = connectActivation.current;
        connectActivation.current = null;
        void flow.connect(endpoint.trim(), event.nativeEvent, activation, document.visibilityState);
      }}>
        <label htmlFor="wifi-phone-address">Адреса й порт Mac</label>
        <input id="wifi-phone-address" type="text" value={endpoint}
          style={{ display: "block", width: "100%", minHeight: 44, fontSize: 16, marginTop: 6 }}
          placeholder="192.168.1.12:7332" maxLength={21} readOnly={!presentation.canConnect && !canReconnect}
          autoCapitalize="none" autoCorrect="off" autoComplete="off" spellCheck={false}
          aria-describedby="wifi-phone-status" onChange={event => setEndpoint(event.currentTarget.value)} />
        <p id="wifi-phone-status" role="status">{presentation.message}</p>
        <div className="terminal-controls">
          {presentation.canConnect && <button type="submit" disabled={!endpoint.trim()} onClick={event => {
            event.preventDefault();
            if (!event.nativeEvent.isTrusted || document.visibilityState !== "visible") return;
            const button = event.currentTarget;
            connectActivation.current = { click: event.nativeEvent, button };
            try {
              button.form?.requestSubmit(button);
            } finally {
              connectActivation.current = null;
            }
          }}>{presentation.connectLabel}</button>}
          {presentation.canRepair && <button type="button" disabled={!endpoint.trim()}
            aria-describedby="wifi-phone-repair-note" onClick={event => {
              if (document.visibilityState === "visible") void flow.repair(endpoint.trim(), event.nativeEvent);
            }}>Створити пару заново</button>}
          {canReconnect && <button type="button" disabled={!endpoint.trim()} onClick={event => {
            void flow.reconnect(endpoint.trim(), event.nativeEvent, document.visibilityState);
          }}>Підключитися до того ж процесу</button>}
          {presentation.canDisconnect && <button type="button" onClick={() => void flow.disconnect()}>Від’єднатися</button>}
        </div>
        {presentation.canRepair && <p id="wifi-phone-repair-note" className="input-note">
          Створення пари заново видалить збережений ключ Mac із цього iPhone. Знову звірте відбиток і схваліть підключення на Mac.
        </p>}
      </form>
      {status.state === "pairing_pending" && <div key={status.attempt_id} style={{ marginTop: 16 }}>
        <p>Відбиток <code>{status.fingerprint}</code></p>
        <div className="terminal-controls">
          <button type="button" disabled={action === "confirm"}
            onClick={event => {
              void flow.confirmationHandler(status.attempt_id, status.fingerprint)(event.nativeEvent, document.visibilityState);
            }}>Підтвердити відбиток</button>
        </div>
      </div>}
      {status.state === "awaiting_mac_approval" && <p>Відбиток <code>{status.fingerprint}</code></p>}
      {observer.issue && <p role="status">{observerIssues[observer.issue]}</p>}
      {presentation.controlMessage && <p role="status">{presentation.controlMessage}</p>}
      {presentation.inputMessage && <p role="status">{presentation.inputMessage}</p>}
      {presentation.runtimeAccess === "pending_review" && observer.issue !== "pending_review" &&
        <p className="input-note" style={{ paddingInline: 0 }}>{observerIssues.pending_review}</p>}
      {status.state === "connected" && (observer.attachment
        ? <>
          <PhoneTerminal attachment={observer.attachment} flow={flow} />
          <PhoneControls key={observer.attachment.scope.epoch} attachment={observer.attachment}
            control={control} canType={view.canType} flow={flow} />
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
              {observer.issue === "pending_review" ? "Перевірити доступ" : "Переглянути сесії"}
            </button>}
            {observer.laterPage && <button type="button" disabled={observer.busy} onClick={() => void flow.firstPage()}>
              Перша сторінка
            </button>}
            {observer.page && !observer.laterPage && <button type="button" disabled={observer.busy} onClick={() => void flow.firstPage()}>
              Оновити сесії
            </button>}
            {observer.page?.nextCursor && <button type="button" disabled={observer.busy} onClick={() => void flow.moreSessions()}>
              Більше сесій
            </button>}
          </div>
        </section>)}
    </main>
  </div>;
}
