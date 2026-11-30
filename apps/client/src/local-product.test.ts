import assert from "node:assert/strict";
import test from "node:test";
import type { DecodedHistoryRow, HistoryRow, Inventory } from "./local-client.ts";
import { historyCheckFailedState, providerFreshnessMs, serviceDiagnostics, serviceReady, sessionDiagnostics, viewControl } from "./local-product.ts";
import { restoredTerminalPanel } from "./session-state.ts";
import type { LocalServiceStatus, ProviderSample } from "./local-product.ts";

test("W3 actionable diagnostics", () => {
  const status: LocalServiceStatus = {
    setup: "complete", agent_ready: true, catalog_ready: true,
    tmux_binary_ready: true, tmux_binary_version: "3.8", tmux_server_version: "3.8",
    can_repair: false, can_setup: false, issue: null,
  };
  const providers: ProviderSample = {
    observedAt: 100, reply: { result: "provider_readiness", claude_code: "ready", codex: "ready" },
  };
  const ready = serviceDiagnostics(status, providers, 100, false, false);
  assert.equal(ready.agent, "Працює");
  assert.equal(ready.tmux, "Готовий · tmux 3.8");
  assert.deepEqual(ready.providers, { claude_code: "Готовий", codex: "Готовий" });
  assert.equal(ready.recheck, false);
  assert.equal(ready.repair, false);

  const partial: ProviderSample = {
    ...providers, reply: { result: "provider_readiness", claude_code: "ready", codex: "missing" },
  };
  const mismatch = { ...status, tmux_server_version: "3.9a" };
  assert.equal(serviceReady(mismatch), false);
  const diagnostics = serviceDiagnostics(mismatch, partial, 100, false, false);
  assert.equal(diagnostics.tmux, "Не готовий");
  assert.match(diagnostics.tmuxVersions ?? "", /3\.8.*3\.9a/);
  assert.deepEqual(diagnostics.providers, { claude_code: "Готовий", codex: "CLI не знайдено" });
  assert.equal(diagnostics.recheck, true);
  assert.equal(serviceDiagnostics(status, partial, 99, false, false).providers.claude_code, "Не перевірено");
  assert.equal(serviceDiagnostics(status, partial, 100 + providerFreshnessMs, false, false).providers.claude_code, "Не перевірено");

  const interrupted = serviceDiagnostics({ ...status, agent_ready: false, can_repair: true }, partial, 100, true, false);
  assert.equal(interrupted.agent, "Недоступний");
  assert.equal(interrupted.tmux, ready.tmux);
  assert.equal(interrupted.providers.claude_code, "Не перевірено");
  assert.equal(interrupted.recheck, true);
  assert.equal(interrupted.repair, true);
  const blocked = serviceDiagnostics({ ...status, agent_ready: false, setup: "blocked", can_repair: true, can_setup: true, issue: "repair_unverified" }, null, 100, true, false);
  assert.equal(blocked.setup, false);
  assert.equal(blocked.repair, false);
  assert.equal(blocked.recheck, true);
  assert.equal(serviceDiagnostics({ ...status, setup: "required", agent_ready: false, can_setup: true }, null, 100, false, false).setup, true);
  assert.equal(serviceDiagnostics(status, providers, 100, false, true).recheck, true);

  const row: DecodedHistoryRow = {
    session_id: "session", runtime_id: "runtime", workspace_id: "workspace", operation_id: "operation",
    display_name: "Saved session", provider: "codex", workspace_label: "Workspace",
    title_revision: 1, origin: "managed", observation: "running", original_owner: null,
    can_stop: true, unresolved_stop: null,
  };
  const runtime = {
    runtime_id: "runtime", session_id: "session", workspace_id: "workspace", operation_id: "operation",
    origin: "managed", command: "codex", pane_id: "%1", pane_pid: 45, exited: false, width: 80, height: 24,
  } as const;
  const inventory: Inventory = { agent_pid: 10, runtimes: [runtime] };
  assert.deepEqual(sessionDiagnostics(row, true, inventory), { runtime: "Працює", open: true, stop: true });
  const stopping: HistoryRow = {
    ...row, unresolved_stop: {
      identity: { session_id: "session", runtime_id: "runtime", mutation_id: "stop" }, disposition: "unknown",
    },
  };
  assert.deepEqual(sessionDiagnostics(stopping, true, inventory), { runtime: "Працює", open: false, stop: false });
  const unavailable = { runtime: "Тимчасово недоступна", open: false, stop: false };
  const rows = [row];
  const failed = historyCheckFailedState({ rows, fault: false });
  assert.equal(failed.rows, rows);
  assert.deepEqual(sessionDiagnostics(row, !failed.fault, inventory), unavailable);
  assert.deepEqual(sessionDiagnostics(row, true, null), unavailable);
  assert.equal(row.observation, "running");
  assert.equal(sessionDiagnostics({ ...row, observation: "confirmed_exited" }, false, null).runtime, "Завершена");

  const enrolled: HistoryRow = { ...row, origin: "enrolled_w1", can_stop: false };
  assert.deepEqual(sessionDiagnostics(enrolled, true, inventory), unavailable);
  const original = { ...enrolled, original_owner: { agent_pid: 42, runtime } };
  assert.deepEqual(sessionDiagnostics(original, true, null), { runtime: "Працює", open: true, stop: false });
  assert.deepEqual(sessionDiagnostics(original, false, inventory), unavailable);
  const observer = restoredTerminalPanel({ open: ["runtime"], active: "runtime" }, "runtime", {
    runtime, identity: { agentPid: 10, sessionId: "session", operationId: "operation", workspaceId: "workspace" },
  }, undefined, 1, undefined);
  assert.equal(viewControl(observer), "Режим перегляду");
  assert.equal(viewControl({ mode: "offline" }), "Перегляд не підключено");
  assert.equal(viewControl({ mode: "live", key: "ordinary-stream" }), null);
});
