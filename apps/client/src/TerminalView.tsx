import { useEffect, useLayoutEffect, useRef, useState } from "react";
import type { RefObject } from "react";
import { FitAddon } from "@xterm/addon-fit";
import { Terminal } from "@xterm/xterm";
import { bindTerminalPaste, bindTerminalProtocol } from "./terminal-protocol";
import { localClient, TerminalViewScope } from "./local-client";
import type { GeometryEvent, TerminalDelivery, TerminalSize, TerminalStatus, TerminalStreamFailure } from "./local-client";
import { acceptMountedRenderer, acknowledgeRestoredGrid, adoptCurrentTerminal, confirmMountedWriter, desiredTerminalMode, explicitClosedReconnect,
  makeRefusedWriterReconnect, mountedTerminalEffect, mountedTerminalEntry, runMountedTerminalStream, TerminalAttachmentIdentityError, terminalProofOnly, terminalStreamAccess,
  updateMountedStream } from "./session-state";
import type { ActiveTerminalEffect, BoundTerminal, MountedTerminal, TerminalBindingState } from "./session-state";
import { GeometryBoundaryError, mountedResize, OrderedGeometry, sameTerminal } from "./terminal-geometry";
import "@xterm/xterm/css/xterm.css";

function geometryText(status: TerminalStatus): string {
  const { cols, rows } = status.committed.size;
  const provider = status.provider;
  const measured = provider ? `розмір процесу ${provider.size.cols}×${provider.size.rows}` : "розмір процесу недоступний";
  const pending = status.observation === "pending" ? " · зміна триває" : "";
  return `Сітка ${cols}×${rows} · ${measured}${pending}`;
}

function streamFailure(error: unknown, stage: TerminalStreamFailure): TerminalStreamFailure {
  if (error instanceof GeometryBoundaryError) return error.reason;
  if (!(error instanceof Error)) return stage;
  switch (error.message) {
    case "Потік перервано": return "stream_closed";
    case "Стан термінала змінився": return "terminal_status_changed";
    case "Розміри відображення не збігаються": return "renderer_grid_mismatch";
    case "Підтвердження розміру застаріло": return "stale_grid_ack";
    case "Не вдалося обробити вивід термінала": return "renderer_write_timeout";
    default: return stage;
  }
}

interface TerminalViewProps {
  readonly runtimeId: string;
  readonly label: string;
  readonly fontSize: number;
  readonly mounted: MountedTerminal;
  readonly previousBinding: BoundTerminal | null;
  readonly attempt: number;
  readonly delivery: TerminalDelivery;
  readonly detached: RefObject<Promise<void>>;
  readonly currentAttachment: (id: string, previous: BoundTerminal | null, attempt: number) => MountedTerminal;
  readonly onBinding: (binding: BoundTerminal, state: TerminalBindingState | "rendered", previous: BoundTerminal | null, attempt: number) => boolean;
  readonly onReconnectClosed: (id: string, binding: BoundTerminal, attempt: number) => void;
  readonly onRequestControl: (observer: BoundTerminal, attempt: number) => boolean;
  readonly onReleaseControl: (observer: BoundTerminal) => void;
}

export function TerminalView({ runtimeId, label, fontSize, mounted, previousBinding, attempt, delivery, detached, currentAttachment, onBinding,
  onReconnectClosed, onRequestControl, onReleaseControl }: TerminalViewProps) {
  const element = useRef<HTMLDivElement>(null);
  const font = useRef(fontSize);
  const updateFont = useRef<((size: number) => void) | null>(null);
  const reconnectDelay = useRef(500);
  const previousRef = useRef(previousBinding);
  const activeEffect = useRef<ActiveTerminalEffect | undefined>(undefined);
  const updateEligibility = useRef<(() => void) | null>(null);
  const reconnectCurrent = useRef<(() => boolean) | null>(null);
  const retainedRenderer = useRef<{ binding: BoundTerminal; dispose: () => void } | null>(null);
  const [status, setStatus] = useState("Підключення…");
  const [observerReady, setObserverReady] = useState(false);
  const [retry, setRetry] = useState(0);
  const [, refreshDelivery] = useState(0);
  const { intent, observation, outputOnly } = mounted;
  const restoreSelection = intent?.restore?.selection;
  const control = intent?.restore?.control;
  const { mode, agent } = mountedTerminalEffect(mounted, activeEffect.current, delivery.mayRestore);
  useLayoutEffect(() => () => { retainedRenderer.current?.dispose(); }, []);
  useLayoutEffect(() => {
    previousRef.current = previousBinding;
  }, [previousBinding]);
  useLayoutEffect(() => {
    updateEligibility.current?.();
  }, [mounted, attempt]);
  useLayoutEffect(() => {
    delivery.onChange = () => {
      if (activeEffect.current?.mode !== "ordinary") refreshDelivery(value => value + 1);
    };
    return () => { delivery.onChange = undefined; };
  }, [delivery]);
  useEffect(() => {
    font.current = fontSize;
    updateFont.current?.(fontSize);
  }, [fontSize]);
  useEffect(() => {
    const mountedElement = element.current;
    if (!mountedElement || !mode || agent === undefined) return;
    const previous = previousRef.current;
    const retainedAtEntry = retainedRenderer.current;
    const initial = currentAttachment(runtimeId, previous, attempt);
    const reopening = retainedAtEntry !== null || initial.reconnectFrom !== undefined;
    if (mountedTerminalEntry(initial, retainedAtEntry?.binding, delivery.mayRestore) !== mode) return;
    const attachmentMode = mode;
    const restoredControl = attachmentMode === "ordinary" ? control : undefined;
    const effect: ActiveTerminalEffect = { mode: attachmentMode, agent };
    activeEffect.current = effect;
    const container = mountedElement;
    const rendererId = crypto.randomUUID();
    const terminal = new Terminal({ disableStdin: true, fontSize: font.current, lineHeight: 1.25,
      fontFamily: "Menlo, Monaco, monospace", screenReaderMode: true, scrollback: 2000,
      theme: { background: "#111a21", foreground: "#d9e6e2" } });
    const fit = new FitAddon();
    terminal.loadAddon(fit);

    let routing: OrderedGeometry | undefined;
    let resizeUnavailable = false;
    let inputIssue: string | undefined;
    let finishWrite: (() => void) | undefined;
    let reconnect: ReturnType<typeof setTimeout> | undefined;
    let controlTimeout: ReturnType<typeof setTimeout> | undefined;
    let grantedOwner: string | undefined;
    let frame = 0;
    let binding: BoundTerminal | undefined;
    let identityChanged = false;
    let proofOnly = false;
    let retained = false;
    let rendererOpened = false;
    let confirmation: ReturnType<typeof confirmMountedWriter> | undefined;
    let disposed = false;
    let stale = false;
    let clipboard: ReturnType<typeof bindTerminalPaste> | undefined;
    const detach = (view: string, failure?: TerminalStreamFailure) => localClient.detach(view, failure).catch(() => undefined);
    const current = (expected = binding ?? previous): MountedTerminal => {
      const latest = currentAttachment(runtimeId, expected, attempt);
      return latest.intent?.restore?.selection === restoreSelection &&
        (!restoredControl || latest.intent?.restore?.control === restoredControl) ? latest : { mode: "missing" };
    };
    const currentIntent = () => {
      const intent = current().intent;
      return !stale && intent?.identity.agentPid === agent ? intent : undefined;
    };
    const access = (): ReturnType<typeof terminalStreamAccess> => binding && !stale
      ? terminalStreamAccess(current(), binding, attachmentMode, delivery.mayRestore) : "stale";

    function report() {
      if (confirmation?.recovery) {
        setStatus("Перевіряємо останній вивід · режим перегляду…");
        return;
      }
      if (current().mode === "draining") {
        setStatus("Процес завершився · читаємо останній вивід…");
        return;
      }
      if (!routing || !scope.viewId) return;
      const paste = scope.pasteMessage;
      const deliveryIssue = delivery.inputIssue;
      const issue = deliveryIssue === undefined ? inputIssue
        : `Ввід перервано; автоматично не повторюємо.${deliveryIssue ? ` ${deliveryIssue}` : ""}`;
      if (issue) {
        setStatus(paste ? `${issue} · ${paste}` : issue);
        return;
      }
      const owner = scope.canWrite ? "Ви керуєте"
        : (restoreSelection !== undefined && routing.status.epoch && routing.status.epoch.owner !== grantedOwner)
          ? "Режим перегляду · керує інший переглядач" : "Режим перегляду";
      const inputStatus = !protocol.inputAvailable ? " · ввід недоступний" : "";
      setStatus(`Наживо · ${owner}${inputStatus} · ${geometryText(routing.status)}${resizeUnavailable ? " · зміна розміру недоступна" : ""}${paste ? ` · ${paste}` : ""}`);
    }

    function abandonControl() {
      if (!restoredControl) return;
      scope.setInputEligible(false);
      scope.retire();
    }

    const resize = mountedResize({
      owns: terminal => binding !== undefined && sameTerminal(binding.terminal, terminal) &&
        scope.owns(terminal.view_id) && access() !== "stale",
      canWrite: () => scope.canWrite,
      ordered: () => routing,
      invoke: localClient.resize,
      scheduleLayout: () => { frame = requestAnimationFrame(layout); },
      cancelLayout: () => cancelAnimationFrame(frame),
      settled(unavailable) {
        resizeUnavailable = unavailable;
        report();
      },
    });

    function layout() {
      if (!routing || !scope.canWrite || !container.clientWidth || !container.clientHeight) return;
      const size = fit.proposeDimensions();
      if (!size || !Number.isFinite(size.cols) || !Number.isFinite(size.rows)) return;
      void resize.offer({ cols: Math.min(500, Math.max(2, size.cols)), rows: Math.min(200, Math.max(2, size.rows)) });
    }

    const setRendererFont = (size: number) => {
      terminal.options.fontSize = size;
      resize.scheduleLayout();
    };
    const observer = new ResizeObserver(resize.scheduleLayout);
    function openRenderer() {
      terminal.options.fontSize = font.current;
      terminal.open(container);
      if (document.activeElement === container) terminal.focus();
      updateFont.current = setRendererFont;
      observer.observe(container);
      clipboard = bindTerminalPaste(container, bytes => { void scope.paste(bytes); });
    }

    function revokeMutations() {
      resize.suspend();
      protocol.pauseInput();
    }

    function disposeRenderer() {
      if (disposed) return;
      disposed = true;
      protocol.dispose();
      if (updateFont.current === setRendererFont) updateFont.current = null;
      if (terminal.textarea && terminal.textarea === document.activeElement && container.isConnected) container.focus();
      terminal.dispose();
    }

    let streamStage: TerminalStreamFailure = "attachment_setup";
    let failure: TerminalStreamFailure | undefined;
    const scope = new TerminalViewScope({
      input: (viewId, data, incarnation) => localClient.input({ viewId, data, incarnation }),
      inputEligible: () => rendererOpened && attachmentMode === "ordinary" && access() === "attached" &&
        (!restoredControl || (routing !== undefined && routing.applied === routing.status.committed.revision)),
      paste: {
        stage: localClient.pasteStage,
        commit: localClient.pasteCommit,
        ack: localClient.pasteAck,
        changed() {
          if (!scope.canWrite) protocol.pauseInput();
          report();
        },
      },
      inputFailure(error) {
        revokeMutations();
        if (error === undefined && !delivery.held) inputIssue = "Ввід завеликий. Перепідключіть термінал перед продовженням.";
        report();
      },
      grantRejected() {
        if (resize.grantRejected()) protocol.pauseInput();
        if (grantedOwner) abandonControl();
        report();
      },
      retire(view) {
        confirmation?.stop();
        clearTimeout(controlTimeout);
        if (restoredControl) onReleaseControl(restoredControl);
        if (attachmentMode === "observer" && restoreSelection !== undefined) setObserverReady(false);
        const draining = current().mode === "draining";
        if (!retained) {
          if (!proofOnly) {
            if (binding) {
              // @invariant: A retired refused candidate waits for deliberate restoration even after remount.
              const state = identityChanged ? "changed" : draining ? "ended"
                : confirmation?.refused ? "view-closed" : "retired";
              onBinding(binding, state, binding, attempt);
            } else if (previous && (identityChanged || reopening)) {
              onBinding(previous, identityChanged ? "changed" : "view-closed", previous, attempt);
            }
          }
          activeEffect.current = undefined;
        }
        container.removeAttribute("data-terminal-attached");
        updateEligibility.current = null;
        reconnectCurrent.current = null;
        routing?.close();
        resize.close();
        protocol.pauseInput();
        finishWrite?.();
        observer.disconnect();
        clipboard?.dispose();
        if (view) detached.current = detach(view, failure);
        if (retained && binding) retainedRenderer.current = { binding, dispose: disposeRenderer };
        else disposeRenderer();
      },
      reconnect(error) {
        setStatus(`Перепідключення… ${String(error)}`);
        if (confirmation?.refused || (reopening && !binding) || identityChanged || !currentIntent()) return;
        reconnect = setTimeout(() => {
          if (currentIntent()) setRetry(value => value + 1);
        }, reconnectDelay.current);
        reconnectDelay.current = Math.min(reconnectDelay.current * 2, 4000);
      },
    }, delivery);
    const protocol = bindTerminalProtocol(terminal, bytes => { void scope.send(bytes); });
    if (!reopening && attachmentMode === "ordinary") openRenderer();
    const streamEligibility = { scope, access, revokeMutations, identityChanged() { identityChanged = true; } };
    const reconnectRefused = makeRefusedWriterReconnect(scope,
      expected => !stale && activeEffect.current === effect && binding === expected ? current() : { mode: "missing" },
      () => delivery.mayRestore, accepted => {
        retained = onBinding(accepted, "view-closed", accepted, attempt);
        if (!retained) return false;
        scope.retire();
        onReconnectClosed(runtimeId, accepted, attempt);
        return true;
      }, localClient);
    reconnectCurrent.current = () => {
      if (confirmation?.refused) {
        if (binding) void reconnectRefused(binding, confirmation);
        return false;
      }
      stale = true;
      scope.setInputEligible(false);
      scope.retire();
      return true;
    };
    updateEligibility.current = () => {
      if (binding) {
        const access = updateMountedStream(streamEligibility, confirmation);
        if (access === "draining" || access === "observing") report();
      } else if (desiredTerminalMode(currentIntent(), attachmentMode, delivery.mayRestore) !== attachmentMode) {
        scope.setInputEligible(false);
        scope.retire();
      }
    };
    const sink = {
      write: (data: readonly number[]) => new Promise<void>((resolve, reject) => {
        const timer = setTimeout(() => {
          if (finishWrite === parsed) finishWrite = undefined;
          reject(Error("Не вдалося обробити вивід термінала"));
        }, 1500);
        const parsed = () => {
          clearTimeout(timer);
          if (finishWrite === parsed) finishWrite = undefined;
          resolve();
        };
        finishWrite = parsed;
        terminal.write(Uint8Array.from(data), parsed);
      }),
      resize: (size: TerminalSize) => {
        terminal.resize(size.cols, size.rows);
        return { cols: terminal.cols, rows: terminal.rows };
      },
      acknowledge: (event: GeometryEvent, size: TerminalSize) => {
        streamStage = "grid_ack_response";
        return localClient.acknowledgeGrid(event.status.terminal.view_id, {
          renderer_id: rendererId,
          epoch: event.status.epoch,
          revision: event.status.committed.revision,
          size,
          focused: terminal.textarea === document.activeElement,
        });
      },
    };
    async function stream() {
      try {
        setStatus("Підключення…");
        setObserverReady(false);
        if (restoredControl) controlTimeout = setTimeout(abandonControl, 10_000);
        const candidate = await adoptCurrentTerminal(runtimeId, previous, attachmentMode, expected => {
          const mounted = current(expected);
          return stale || (mounted.intent && mounted.intent.identity.agentPid !== agent) ? { mode: "missing" } : mounted;
        }, () => delivery.mayRestore, scope, accepted => {
          proofOnly = terminalProofOnly(current(), attachmentMode, delivery.mayRestore);
          if (!onBinding(accepted, proofOnly ? "proved" : "bound", previous, attempt)) return false;
          effect.binding = binding = accepted;
          previousRef.current = accepted;
          return true;
        }, detached.current, localClient);
        if (!candidate) {
          if (restoredControl) abandonControl();
          if (scope.active) scope.retire({ error: Error("Очікуємо підтвердження термінала") });
          return;
        }
        const { attachment, binding: accepted } = candidate;
        if (proofOnly) {
          scope.retire();
          return;
        }
        if (!scope.owns(attachment.view_id) || updateMountedStream(streamEligibility) === "stale") return;
        const ordered = new OrderedGeometry(attachment.status);
        routing = ordered;
        if (restoredControl) {
          terminal.resize(attachment.cols, attachment.rows);
          await acknowledgeRestoredGrid(attachment.status, { renderer_id: rendererId,
            size: { cols: terminal.cols, rows: terminal.rows }, focused: terminal.textarea === document.activeElement,
          });
          if (updateMountedStream(streamEligibility) === "stale") return;
        }
        confirmation = confirmMountedWriter(candidate, attachmentMode, current, () => delivery.mayRestore,
          streamEligibility, report, localClient, onReleaseControl);
        function acceptRenderer() {
          if (rendererOpened) return true;
          if (!acceptMountedRenderer(current(), accepted, attachmentMode, delivery.mayRestore,
            retainedAtEntry?.binding, retainedRenderer.current?.binding,
            () => onBinding(accepted, "rendered", accepted, attempt))) return false;
          retainedAtEntry?.dispose();
          retainedRenderer.current = null;
          terminal.resize(attachment.cols, attachment.rows);
          if (reopening || attachmentMode === "observer") openRenderer();
          rendererOpened = true;
          if (attachmentMode === "observer" && restoreSelection !== undefined) setObserverReady(true);
          container.setAttribute("data-terminal-attached", "");
          resize.scheduleLayout();
          return true;
        }
        if (attachmentMode === "observer" && restoreSelection !== undefined) {
          if (!acceptRenderer()) {
            scope.retire();
            return;
          }
          report();
        }
        await runMountedTerminalStream({
          ...streamEligibility, binding: candidate.binding, routing: ordered, sink, confirmation,
          inventory: localClient.inventory,
          acceptRenderer,
          read(view) {
            streamStage = "read_response";
            return localClient.read(view);
          },
          consume(view, chunk, render) {
            streamStage = "geometry_routing";
            return protocol.consume(scope, view, chunk, render);
          },
          rendered(chunk) {
            if (restoredControl) {
              const owner = ordered.status.epoch?.owner;
              if (scope.canWrite && owner) {
                grantedOwner = owner;
                clearTimeout(controlTimeout);
              } else if (grantedOwner && owner !== grantedOwner) {
                abandonControl();
                return;
              }
            }
            if (access() === "attached" && resize.observe(chunk)) {
              resizeUnavailable = false;
            }
            if (chunk.geometry) resizeUnavailable = false;
            reconnectDelay.current = 500;
            report();
            void resize.propose();
          },
          eof(state) {
            if (restoreSelection !== undefined) {
              setStatus("Потік термінала закрито · режим перегляду");
            } else retained = onBinding(candidate.binding, state, candidate.binding, attempt);
          },
          closed() { failure = "stream_closed"; },
        });
      } catch (error) {
        if (!scope.active) return;
        if (binding && updateMountedStream(streamEligibility) === "stale") return;
        if (restoredControl) {
          abandonControl();
          return;
        }
        if (error instanceof TerminalAttachmentIdentityError) identityChanged = error.replacement;
        failure = streamFailure(error, streamStage);
        scope.retire({ error });
      }
    }
    void stream();
    return () => {
      clearTimeout(reconnect);
      clearTimeout(controlTimeout);
      stale = true;
      scope.retire();
      if (!retained) disposeRenderer();
      activeEffect.current = undefined;
    };
  }, [runtimeId, mode, agent, attempt, retry, restoreSelection, control, currentAttachment, delivery, detached,
    onBinding, onReconnectClosed, onReleaseControl]);
  const displayStatus = mounted.mode === "completed" ? "Процес завершився · режим перегляду"
    : mounted.mode === "view-closed" && !intent ? "Потік термінала закрито · режим перегляду"
    : intent || (observation && mode) || outputOnly ? status : "Очікуємо підтвердження термінала…";
  return <><div className="stream-status" role="status"><span>{displayStatus}</span>
    {intent?.restore && !control && <button type="button" disabled={!observerReady || intent.mode !== "live" || !delivery.mayRestore}
      onClick={() => {
        const observer = activeEffect.current?.mode === "observer" ? activeEffect.current.binding : undefined;
        if (observer && onRequestControl(observer, attempt)) element.current?.focus();
      }}>Запросити керування</button>}
    <button type="button"
    disabled={intent?.reconnect === true || (!intent && !explicitClosedReconnect(mounted))} onClick={() => {
    const current = currentAttachment(runtimeId, previousRef.current, attempt);
    const closedBinding = explicitClosedReconnect(current);
    if (closedBinding) {
      element.current?.focus();
      onReconnectClosed(runtimeId, closedBinding, attempt);
      return;
    }
    if (!current.intent || current.intent.reconnect) return;
    element.current?.focus();
    if (reconnectCurrent.current && !reconnectCurrent.current()) return;
    setRetry(value => value + 1);
  }}>Перепідключити</button></div>
    <div className="terminal-view"><div className="live-terminal" ref={element} role="region" aria-label={label} tabIndex={0} /></div></>;
}
