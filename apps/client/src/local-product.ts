import type { DecodedHistoryRow, HistoryRow, Inventory, ProviderReadiness, ProviderReadinessReply } from "./local-client.ts";
import type { MountedTerminal } from "./session-state.ts";
import { historyRuntime, originalHistoryOwner } from "./session-state.ts";

export const serviceIssues = {
  bundle_unavailable: "Ресурси локальних служб недоступні. Відкрийте встановлений Remote Sessions і повторіть перевірку.",
  tmux_required: "Потрібен tmux 3.8. Установіть його в стандартний каталог або ~/.local/bin і повторіть перевірку.",
  state_unsafe: "Не вдалося підтвердити локальні файли служб. Перевірте доступ до папок Application Support і LaunchAgents та повторіть перевірку.",
  setup_incomplete: "Налаштування локальних служб не завершено. Повторіть налаштування або перевірку.",
  label_occupied: "Не вдалося підтвердити реєстрацію локальних служб. Перевірте стан служб і повторіть перевірку.",
  catalog_blocked: "Сховище сесій недоступне. Перевірте доступ до локального сховища й повторіть перевірку.",
  tmux_unavailable: "Виділений tmux не готовий. Повторіть перевірку його стану.",
  agent_unavailable: "Агент недоступний. Повторіть перевірку або відновіть локальну службу; запис сесії та процеси tmux збережено.",
  repair_unverified: "Не вдалося підтвердити відновлення агента. Повторіть перевірку стану локальних служб.",
  action_busy: "Локальні служби вже налаштовуються. Дочекайтеся завершення й повторіть перевірку.",
} as const;

export interface LocalServiceStatus {
  readonly setup: "lab" | "required" | "incomplete" | "complete" | "blocked";
  readonly agent_ready: boolean;
  readonly tmux_binary_ready: boolean;
  readonly tmux_binary_version: string | null;
  readonly tmux_server_version: string | null;
  readonly catalog_ready: boolean;
  readonly can_setup: boolean;
  readonly can_repair: boolean;
  readonly issue: keyof typeof serviceIssues | null;
}

export const serviceLoading = "Перевіряємо локальні служби…";
export const historyLoading = "Завантажуємо історію сесій…";
export const historyCheckFailed = "Не вдалося перевірити історію сесій. Збережені записи залишаються в списку.";
export const historyUnavailable = "Тимчасово недоступна";
export const providerFreshnessMs = 12_000;

export interface HistoryState {
  readonly rows: readonly DecodedHistoryRow[] | null;
  readonly fault: boolean;
}

export function historyCheckFailedState(previous: HistoryState): HistoryState {
  return previous.fault ? previous : { ...previous, fault: true };
}

export interface ProviderSample {
  readonly observedAt: number;
  readonly reply: ProviderReadinessReply;
}

const providerLabels: Record<ProviderReadiness | "unknown", string> = {
  ready: "Готовий",
  missing: "CLI не знайдено",
  not_executable: "CLI непридатний до запуску",
  interpreter_unavailable: "Інтерпретатор недоступний",
  unknown: "Не перевірено",
};

function tmuxReady(status: LocalServiceStatus | null): boolean {
  return status?.tmux_binary_ready === true && status.tmux_binary_version === "3.8" && status.tmux_server_version === "3.8";
}

export function serviceReady(status: LocalServiceStatus | null): boolean {
  return status?.setup === "lab" || (status?.setup === "complete" && status.agent_ready &&
    tmuxReady(status) && status.catalog_ready && status.issue === null);
}

export function serviceDiagnostics(
  status: LocalServiceStatus | null,
  providers: ProviderSample | null,
  now: number,
  historyFault: boolean,
  inventoryFault: boolean,
) {
  const sample = status?.agent_ready && providers && now >= providers.observedAt &&
    now - providers.observedAt < providerFreshnessMs
    && providers.reply.result === "provider_readiness" ? providers.reply : null;
  const claude = sample?.claude_code ?? "unknown";
  const codex = sample?.codex ?? "unknown";
  const ready = tmuxReady(status);
  const binary = status?.tmux_binary_version;
  const server = status?.tmux_server_version;
  return {
    agent: status?.agent_ready ? "Працює"
      : status?.setup === "required" || status?.setup === "incomplete" ? "Потрібне налаштування" : "Недоступний",
    tmux: ready ? "Готовий · tmux 3.8" : "Не готовий",
    tmuxVersions: ready || (!binary && !server) ? null
      : `Програма · ${binary ?? "Не перевірено"} / Сервер · ${server ?? "Не перевірено"}`,
    providers: { claude_code: providerLabels[claude], codex: providerLabels[codex] },
    setup: (status?.setup === "required" || status?.setup === "incomplete") && status.can_setup,
    repair: status?.can_repair === true && status.setup !== "blocked" && !status.agent_ready,
    recheck: !serviceReady(status) || claude !== "ready" || codex !== "ready" || historyFault || inventoryFault,
  };
}

export function sessionDiagnostics(row: HistoryRow, historyAvailable: boolean, inventory: Inventory | null) {
  const running = historyAvailable && (row.origin === "enrolled_w1"
    ? originalHistoryOwner(row) !== null : historyRuntime(row, inventory) !== undefined);
  return {
    runtime: runtimeStatus(row.observation === "confirmed_exited", running),
    open: running && !row.unresolved_stop,
    stop: running && row.origin !== "enrolled_w1" && row.can_stop === true && !row.unresolved_stop,
  };
}

export function runtimeStatus(exited: boolean, running: boolean): string {
  return exited ? "Завершена" : running ? "Працює" : historyUnavailable;
}

export function viewControl(mounted: MountedTerminal | undefined): string | null {
  if (!mounted?.key) return "Перегляд не підключено";
  if (mounted.intent?.restore && !mounted.intent.restore.control) return "Режим перегляду";
  return null;
}
