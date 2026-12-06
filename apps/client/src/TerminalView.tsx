import { useEffect, useLayoutEffect, useRef, useState } from "react";
import type { RefObject } from "react";
import { FitAddon } from "@xterm/addon-fit";
import { Terminal } from "@xterm/xterm";
import { bindTerminalPaste, bindTerminalProtocol } from "./terminal-protocol";
import { localClient, TerminalViewScope } from "./local-client";
import type { GeometryEvent, TerminalDelivery, TerminalSize, TerminalStatus, TerminalStreamFailure } from "./local-client";
import { acceptMountedRenderer, acknowledgeInitialTerminalGrid, adoptCurrentTerminal, beginRestoredControl, confirmMountedWriter, desiredTerminalMode, explicitClosedReconnect,
  makeRefusedWriterReconnect, mountedControlAttempt, mountedObserverReadiness, mountedTerminalEffect, mountedTerminalEntry, runMountedTerminalStream, TerminalAttachmentIdentityError, terminalProofOnly, terminalStreamAccess,
  updateMountedStream, withRestoredControl } from "./session-state";
import type { ActiveTerminalEffect, BoundTerminal, MountedTerminal, RestoredControl, TerminalBindingState } from "./session-state";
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
}

export function TerminalView({ runtimeId, label, fontSize, mounted, previousBinding, attempt, delivery, detached, currentAttachment, onBinding,
  onReconnectClosed }: TerminalViewProps) {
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
  const [requestingControl, setRequestingControl] = useState(false);
  const controlAttempt = useRef<ReturnType<typeof mountedControlAttempt> | undefined>(undefined);
  const requestControl = useRef<((request: RestoredControl) => void) | null>(null);
  const observerReadiness = useRef<ReturnType<typeof mountedObserverReadiness> | undefined>(undefined);
  const [observerReady, setObserverReady] = useState(false);
  const [retry, setRetry] = useState(0);
  const [, refreshDelivery] = useState(0);
  const { intent, observation, outputOnly } = mounted;
  const activeBinding = activeEffect.current?.binding;
  const entryMode = useRef<ActiveTerminalEffect["mode"] | undefined>(undefined);
  const { mode: activeMode, agent } = mountedTerminalEffect(mounted, activeEffect.current,
    delivery.mayRestore || activeBinding?.restoredControl === true);
  const mode = activeMode && (activeBinding?.restoredControl ? entryMode.current : activeMode);
  useLayoutEffect(() => () => { retainedRenderer.current?.dispose(); }, []);
  useLayoutEffect(() => {
    previousRef.current = previousBinding;
  }, [previousBinding]);
  useLayoutEffect(() => {
    controlAttempt.current?.check();
    updateEligibility.current?.();
  });
  useLayoutEffect(() => {
    delivery.onChange = () => {
      controlAttempt.current?.check();
      if (activeEffect.current?.mode !== "ordinary" || activeEffect.current.binding?.restoredControl) {
        refreshDelivery(value => value + 1);
      }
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
    const initial = currentAttachment(runtimeId, previous, attempt);
    if (mountedTerminalEntry(initial, retainedRenderer.current?.binding, delivery.mayRestore) !== mode) return;
    entryMode.current = mode;
    const attachmentAgent = agent;
    const container = mountedElement;
    let stopMounted: () => void;

    function startStream(
      attachmentMode: ActiveTerminalEffect["mode"],
      previous: BoundTerminal | null,
      upgrade?: RestoredControl,
      admission?: ReturnType<typeof mountedControlAttempt>,
    ) {
      const retainedAtEntry = upgrade ? null : retainedRenderer.current;
      const reopening = retainedAtEntry !== null || initial.reconnectFrom !== undefined;
      const effect: ActiveTerminalEffect = { mode: attachmentMode, agent: attachmentAgent };
      let ownsRenderer = !upgrade;
      const resolve = (binding: BoundTerminal | null) =>
        withRestoredControl(currentAttachment(runtimeId, binding, attempt), ownsRenderer ? undefined : upgrade);
      if (ownsRenderer) activeEffect.current = effect;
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
      let frame = 0;
      let binding: BoundTerminal | undefined;
      let identityChanged = false;
      let proofOnly = false;
      let retained = false;
      let rendererOpened = false;
      let readiness: ReturnType<typeof mountedObserverReadiness> | undefined;
      let confirmation: ReturnType<typeof confirmMountedWriter> | undefined;
      let disposed = false;
      let stale = false;
      let clipboard: ReturnType<typeof bindTerminalPaste> | undefined;
      const detach = (view: string, failure?: TerminalStreamFailure) => localClient.detach(view, failure).catch(() => undefined);
      const current = () => resolve(ownsRenderer ? binding ?? previous : previous);
      const currentIntent = () => {
        const intent = current().intent;
        return !stale && intent?.identity.agentPid === agent ? intent : undefined;
      };
      const access = (): ReturnType<typeof terminalStreamAccess> => binding && !stale && (ownsRenderer || admission?.check())
        ? terminalStreamAccess(current(), binding, attachmentMode, delivery.mayRestore || binding.restoredControl === true) : "stale";

      function report() {
        if (!ownsRenderer) return;
        if (access() === "draining") {
          setStatus("Процес завершився · читаємо останній вивід…");
          return;
        }
        if (confirmation?.recovery) {
          setStatus("Перевіряємо останній вивід · режим перегляду…");
          return;
        }
        if (current().awaitingEvidence) {
          setStatus("Перевіряємо стан сесії · режим перегляду…");
          return;
        }
        if (!routing || !scope.viewId) return;
        const paste = scope.pasteMessage;
        const deliveryIssue = delivery.inputIssue;
        const issue = deliveryIssue === undefined ? inputIssue
          : `Ввід перервано; автоматично не повторюємо.${deliveryIssue ? ` ${deliveryIssue}` : ""}`;
        const owner = routing.status.epoch?.owner;
        const authority = scope.canWrite ? "Ви керуєте" : owner ? `Режим перегляду · керує ${owner.slice(0, 8)}`
          : protocol.inputAvailable ? "Режим перегляду" : "Ввід недоступний";
        if (issue) {
          setStatus(`${authority} · ${issue}${paste ? ` · ${paste}` : ""}`);
          return;
        }
        setStatus(`Наживо · ${authority} · ${geometryText(routing.status)}${resizeUnavailable ? " · зміна розміру недоступна" : ""}${paste ? ` · ${paste}` : ""}`);
      }

      const resize = mountedResize({
        owns: terminal => binding !== undefined && sameTerminal(binding.terminal, terminal) &&
          scope.owns(terminal.view_id) && access() !== "stale",
        canWrite: () => access() === "attached" && scope.canWrite,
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
        inputEligible: () => rendererOpened && !controlAttempt.current &&
          attachmentMode === "ordinary" && access() === "attached",
        paste: {
          stage: localClient.pasteStage,
          commit: localClient.pasteCommit,
          canAcknowledge: view => rendererOpened && ownsRenderer && activeEffect.current === effect &&
            binding?.terminal.view_id === view && access() !== "stale",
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
          report();
        },
        retire(view) {
          confirmation?.stop();
          readiness?.clear();
          if (observerReadiness.current === readiness) {
            observerReadiness.current = undefined;
          }
          if (ownsRenderer) {
            controlAttempt.current?.cancel();
            const draining = current().mode === "draining";
            if (!retained && !proofOnly) {
              if (binding) {
                // @invariant: A retired refused candidate waits for deliberate restoration even after remount.
                const state = identityChanged ? "changed" : draining ? "ended"
                  : confirmation?.refused && !upgrade ? "view-closed" : "retired";
                onBinding(binding, state, binding, attempt);
              } else if (previous && (identityChanged || reopening)) {
                onBinding(previous, identityChanged ? "changed" : "view-closed", previous, attempt);
              }
            }
            if (!retained) activeEffect.current = undefined;
            container.removeAttribute("data-terminal-attached");
            updateEligibility.current = null;
            reconnectCurrent.current = null;
          }
          routing?.close();
          resize.close();
          protocol.pauseInput();
          finishWrite?.();
          observer.disconnect();
          clipboard?.dispose();
          if (view) {
            const pending = detach(view, failure);
            if (ownsRenderer) detached.current = pending;
          }
          admission?.cancel();
          if (retained && binding) retainedRenderer.current = { binding, dispose: disposeRenderer };
          else disposeRenderer();
        },
        reconnect(error) {
          if (!ownsRenderer) return;
          setStatus(`Перепідключення… ${String(error)}`);
          if (upgrade || confirmation?.refused || (reopening && !binding) || identityChanged || !currentIntent()) return;
          reconnect = setTimeout(() => {
            if (currentIntent()) setRetry(value => value + 1);
          }, reconnectDelay.current);
          reconnectDelay.current = Math.min(reconnectDelay.current * 2, 4000);
        },
      }, delivery);
      const protocol = bindTerminalProtocol(terminal, bytes => { void scope.send(bytes); });
      if (ownsRenderer && !reopening && attachmentMode === "ordinary") openRenderer();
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
      const reconnectStream = () => {
        if (confirmation?.refused) {
          if (binding) void reconnectRefused(binding, confirmation);
          return false;
        }
        stale = true;
        scope.setInputEligible(false);
        scope.retire();
        return true;
      };
      const updateStream = () => {
        readiness?.refresh();
        if (binding) {
          const access = updateMountedStream(streamEligibility, confirmation);
          if (access === "draining" || access === "observing" || access === "retaining") {
            report();
          }
        } else if (desiredTerminalMode(currentIntent(), attachmentMode, delivery.mayRestore) !== attachmentMode) {
          scope.setInputEligible(false);
          scope.retire();
        }
      };
      function publishStream() {
        updateEligibility.current = updateStream;
        reconnectCurrent.current = reconnectStream;
        observerReadiness.current = readiness;
      }
      if (ownsRenderer) publishStream();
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
          if (ownsRenderer) setStatus("Підключення…");
          const candidate = await adoptCurrentTerminal(runtimeId, previous, attachmentMode, expected => {
            const mounted = resolve(expected);
            return stale || (admission && !admission.check()) || (mounted.intent && mounted.intent.identity.agentPid !== agent) ? { mode: "missing" } : mounted;
          }, () => delivery.mayRestore, scope, accepted => {
            if (upgrade) {
              binding = accepted;
              return true;
            }
            proofOnly = terminalProofOnly(current(), attachmentMode, delivery.mayRestore);
            if (!onBinding(accepted, proofOnly ? "proved" : "bound", previous, attempt)) return false;
            effect.binding = binding = accepted;
            previousRef.current = accepted;
            return true;
          }, detached.current, localClient, admission?.cancelled);
          if (!candidate) {
            if (scope.active) scope.retire({ error: Error("Очікуємо підтвердження термінала") });
            return;
          }
          const { attachment } = candidate;
          if (proofOnly) {
            scope.retire();
            return;
          }
          if (!scope.owns(attachment.view_id) || updateMountedStream(streamEligibility) === "stale") return;
          const ordered = new OrderedGeometry(attachment.status);
          routing = ordered;
          confirmation = confirmMountedWriter(candidate, attachmentMode, current, () => delivery.mayRestore,
            streamEligibility, report, localClient, admission && (() => {
              const accepted = candidate.binding;
              if (!admission.admit(() => onBinding(accepted, "bound", previous, attempt))) return false;
              stopMounted();
              ownsRenderer = true;
              activeEffect.current = effect;
              effect.binding = accepted;
              previousRef.current = accepted;
              stopMounted = stop;
              publishStream();
              return true;
            }));
          readiness = mountedObserverReadiness(candidate.binding, current, ready => {
            if (observerReadiness.current === readiness) setObserverReady(ready);
          });
          if (ownsRenderer) publishStream();
          await runMountedTerminalStream({
            ...streamEligibility, binding: candidate.binding, routing: ordered, sink, confirmation, observerReadiness: readiness,
            waitForWriterAdmission: upgrade !== undefined, inventory: localClient.inventory,
            admissionCancelled: admission?.cancelled,
            acceptRenderer() {
              if (rendererOpened) return true;
              if (!acceptMountedRenderer(current(), candidate.binding, attachmentMode, delivery.mayRestore,
                retainedAtEntry?.binding, retainedRenderer.current?.binding,
                () => onBinding(candidate.binding, "rendered", candidate.binding, attempt))) return false;
              retainedAtEntry?.dispose();
              retainedRenderer.current = null;
              if (!upgrade) terminal.resize(attachment.cols, attachment.rows);
              if (upgrade || reopening || attachmentMode === "observer") openRenderer();
              rendererOpened = true;
              container.setAttribute("data-terminal-attached", "");
              resize.scheduleLayout();
              return true;
            },
            read(view) {
              streamStage = "read_response";
              return localClient.read(view);
            },
            acknowledgeInitialGrid(status) {
              streamStage = "grid_ack_response";
              return acknowledgeInitialTerminalGrid(status, rendererId, terminal.textarea === document.activeElement);
            },
            consume(view, chunk, render) {
              streamStage = "geometry_routing";
              if (!chunk.writable) revokeMutations();
              return protocol.consume(scope, view, chunk, () => {
                if (!chunk.writable) report();
                return render();
              });
            },
            rendered(chunk) {
              if (access() === "attached" && resize.observe(chunk)) {
                resizeUnavailable = false;
              }
              if (chunk.geometry) resizeUnavailable = false;
              reconnectDelay.current = 500;
              report();
              void resize.propose();
            },
            eof(state) {
              retained = onBinding(candidate.binding, state, candidate.binding, attempt);
            },
            closed() { failure = "stream_closed"; },
          });
        } catch (error) {
          if (!scope.active) return;
          if (binding && updateMountedStream(streamEligibility) === "stale") return;
          if (error instanceof TerminalAttachmentIdentityError) identityChanged = error.replacement;
          failure = streamFailure(error, streamStage);
          scope.retire({ error });
        }
      }
      function stop() {
        clearTimeout(reconnect);
        stale = true;
        scope.retire();
        if (!retained) disposeRenderer();
      }
      void stream();
      return stop;
    }

    stopMounted = startStream(mode, previous);
    requestControl.current = request => {
      if (controlAttempt.current || activeEffect.current?.binding !== request.observer) return;
      let stopCandidate: (() => void) | undefined;
      const admission = mountedControlAttempt(request,
        () => currentAttachment(runtimeId, request.observer, attempt), () => delivery.mayRestore, admitted => {
          if (controlAttempt.current !== admission) return;
          controlAttempt.current = undefined;
          if (!admitted) stopCandidate?.();
          setRequestingControl(false);
        });
      controlAttempt.current = admission;
      setRequestingControl(true);
      observerReadiness.current?.clear();
      stopCandidate = startStream("ordinary", request.observer, request, admission);
    };
    return () => {
      requestControl.current = null;
      controlAttempt.current?.cancel();
      stopMounted();
      activeEffect.current = undefined;
    };
  }, [runtimeId, mode, agent, attempt, retry, currentAttachment, delivery, detached, onBinding, onReconnectClosed]);
  const displayStatus = mounted.mode === "completed" ? "Процес завершився · режим перегляду"
    : mounted.mode === "view-closed" && !intent ? "Потік термінала закрито · режим перегляду"
    : intent || (observation && mode) || outputOnly ? status : "Очікуємо підтвердження термінала…";
  return <><div className="stream-status" role="status"><span>{displayStatus}</span>
    {!requestingControl && observerReady && beginRestoredControl(mounted, observerReadiness.current, delivery.mayRestore) &&
      <button type="button" onClick={() => {
        const readiness = observerReadiness.current;
        const observer = activeEffect.current?.binding;
        if (!observer || !readiness || controlAttempt.current) return;
        const current = currentAttachment(runtimeId, observer, attempt);
        readiness.refresh(current);
        const request = beginRestoredControl(current, readiness, delivery.mayRestore);
        if (!request) return;
        element.current?.focus();
        requestControl.current?.(request);
      }}>Запросити керування</button>}
    <button type="button"
    disabled={requestingControl || intent?.reconnect === true || (!intent && !explicitClosedReconnect(mounted))} onClick={() => {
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
