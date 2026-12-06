import type { DesktopSessionHistoryRow, ProviderReadiness, StopIdentity } from "./local-client.ts";
import { sameHistoryClaim } from "./session-state.ts";
import type { HistoryClaim } from "./session-state.ts";

type ServiceIssue = "bundle_unavailable" | "tmux_required" | "state_unsafe" | "setup_incomplete" |
  "label_occupied" | "catalog_blocked" | "tmux_unavailable" | "agent_unavailable" |
  "repair_unverified" | "action_busy";

export interface LocalServiceStatus {
  readonly setup: "lab" | "required" | "incomplete" | "complete" | "blocked";
  readonly agent_ready: boolean;
  readonly tmux_binary_ready: boolean;
  readonly tmux_binary_version: string | null;
  readonly tmux_server_ready: boolean;
  readonly tmux_server_version: string | null;
  readonly catalog_ready: boolean;
  readonly can_setup: boolean;
  readonly can_repair: boolean;
  readonly issue: ServiceIssue | null;
}

export function recoveryActions(service: LocalServiceStatus | null) {
  return { setup: service?.can_setup === true, repair: service?.can_repair === true };
}

const providerText = {
  ready: "Готовий",
  missing: "Недоступний · CLI не знайдено",
  not_executable: "Недоступний · CLI не запускається",
  interpreter_unavailable: "Недоступний · інтерпретатор не знайдено",
  unknown: "Не перевірено",
} as const;

export function localDiagnostics(service: LocalServiceStatus | null, providers: ProviderReadiness | null,
  history: { rows: readonly DesktopSessionHistoryRow[] | null; fault: string | null }, canReadHistory: boolean) {
  const binary = service?.tmux_binary_version ?? null;
  const server = service?.tmux_server_version ?? null;
  const mismatch = binary !== null && server !== null && binary !== server;
  return {
    service,
    tmux: { binary, server, mismatch, ready: Boolean(service?.tmux_binary_ready && service.tmux_server_ready && !mismatch) },
    providers: {
      claude_code: providerText[providers?.claude_code ?? "unknown"],
      codex: providerText[providers?.codex ?? "unknown"],
    },
    rows: history.rows ?? [],
    historyFault: history.fault,
    actions: { ...recoveryActions(service), recheck: true, historyRecheck: canReadHistory && history.fault !== null },
  };
}

export function sessionDiagnostic(row: DesktopSessionHistoryRow, fault: string | null, verifiedRunning: boolean) {
  const available = !fault && row.observation === "running" && verifiedRunning;
  const status = row.observation === "confirmed_exited" ? row.observation : available ? "running" : "unavailable";
  return { available, status } as const;
}

export interface StopClaim {
  readonly operation: StopIdentity;
  readonly claim: HistoryClaim;
}

export function matchesStopHistory(row: DesktopSessionHistoryRow | undefined, { claim, operation }: StopClaim): boolean {
  if (!row || row.source_id !== null || !sameHistoryClaim(row, claim) ||
      row.session_id !== operation.session_id || row.runtime_id !== operation.runtime_id) return false;
  const journal = row.stop_operation?.operation;
  return !journal || (journal.session_id === operation.session_id && journal.runtime_id === operation.runtime_id &&
    journal.mutation_id === operation.mutation_id);
}

interface StopPresentationEvidence {
  readonly current: DesktopSessionHistoryRow | undefined;
  readonly pending: StopClaim | undefined;
  readonly fresh: boolean;
  readonly inventoryOmitsTarget: boolean;
}

export function historyStopPresentation(row: DesktopSessionHistoryRow, fault: string | null, verifiedRunning: boolean,
  stop?: StopIdentity | StopPresentationEvidence) {
  const evidence = stop && "current" in stop ? stop : undefined;
  const pending = stop && "mutation_id" in stop && row.source_id === null &&
    stop.session_id === row.session_id && stop.runtime_id === row.runtime_id ? stop : undefined;
  const journal = row.stop_operation;
  const original = evidence?.pending ?? (journal?.status === "unconfirmed" ? { operation: journal.operation, claim: row } : undefined);
  const matchesOriginal = original && matchesStopHistory(row, original);
  const matchesCurrent = original && matchesStopHistory(evidence?.current, original);
  const exact = original && evidence
    ? (!fault && evidence.fresh && matchesOriginal && matchesCurrent ? evidence.current : undefined)
    : row;
  const proof = (original || pending) && exact?.observation === "running" &&
    (!evidence || exact.stop_operation?.status !== "unconfirmed") ? undefined : exact;
  const retainedExit = row.observation === "confirmed_exited" && matchesOriginal && (!evidence?.current || matchesCurrent);
  const diagnosticRow = retainedExit && proof?.observation !== "running" ? row : proof;
  const diagnostic = diagnosticRow ? sessionDiagnostic(diagnosticRow, fault, verifiedRunning)
    : { available: false, status: "unavailable" } as const;
  const runningWithoutInventory = evidence?.inventoryOmitsTarget && original && proof?.observation === "running";
  const stopped = proof?.stop_operation?.status === "stopped";
  const refreshOperation = stopped ? undefined : original?.operation ?? pending;
  return {
    available: diagnostic.available,
    status: stopped ? "stopped" : runningWithoutInventory ? "running" : diagnostic.status,
    canStop: diagnostic.available && row.can_stop && !refreshOperation,
    refreshOperation,
  } as const;
}
