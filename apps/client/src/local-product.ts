import type { DesktopSessionHistoryRow, ProviderReadiness, StopIdentity } from "./local-client.ts";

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

export function historyStopPresentation(row: DesktopSessionHistoryRow, fault: string | null, verifiedRunning: boolean,
  pendingStop?: StopIdentity) {
  const diagnostic = sessionDiagnostic(row, fault, verifiedRunning);
  const stopped = row.stop_operation?.status === "stopped";
  const pending = pendingStop && row.source_id === null && pendingStop.session_id === row.session_id &&
    pendingStop.runtime_id === row.runtime_id ? pendingStop : undefined;
  const refreshOperation = stopped ? undefined : row.stop_operation?.operation ?? pending;
  const runningWhileUnconfirmed = !fault && row.observation === "running" && refreshOperation !== undefined;
  return {
    available: diagnostic.available,
    status: stopped ? "stopped" : runningWhileUnconfirmed ? "running" : diagnostic.status,
    canStop: diagnostic.available && row.can_stop && !refreshOperation,
    refreshOperation,
  } as const;
}
