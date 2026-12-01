import assert from "node:assert/strict";
import test from "node:test";
import { localDiagnostics, sessionDiagnostic } from "./local-product.ts";
import type { LocalServiceStatus } from "./local-product.ts";
import type { DesktopSessionHistoryRow } from "./local-client.ts";

test("W3 actionable diagnostics", () => {
  const service: LocalServiceStatus = {
    setup: "complete", agent_ready: true, tmux_binary_ready: true, tmux_binary_version: "3.8",
    tmux_server_ready: true, tmux_server_version: "3.8", catalog_ready: true,
    can_setup: false, can_repair: true, issue: null,
  };
  const id = "11111111-1111-4111-8111-111111111111";
  const row: DesktopSessionHistoryRow = {
    session_id: id, runtime_id: id, provider: "codex", workspace_id: id, workspace_label: "Workspace",
    display_name: "Saved session", origin: "managed", observation: "running", operation_id: id,
    source_id: null, original_owner: null, title_revision: 0, can_stop: true, stop_operation: null,
  };
  const history = { rows: [row], fault: null };
  const ready = { claude_code: "ready", codex: "ready" } as const;
  const diagnostics = localDiagnostics(service, ready, history, true);
  assert.deepEqual(diagnostics.providers, { claude_code: "Готовий", codex: "Готовий" });
  assert.equal(diagnostics.tmux.ready, true);
  assert.equal(diagnostics.actions.repair, true);
  assert.equal(sessionDiagnostic(row, null, true).available, true);
  const partial = localDiagnostics(service, { ...ready, codex: "missing" }, history, true);
  assert.equal(partial.providers.claude_code, "Готовий");
  assert.match(partial.providers.codex, /Недоступний/);
  const mismatch = localDiagnostics({ ...service, tmux_server_version: "3.7" }, ready, history, true);
  assert.deepEqual(mismatch.tmux, { binary: "3.8", server: "3.7", mismatch: true, ready: false });
  const fault = localDiagnostics(service, ready, { ...history, fault: "History unavailable" }, true);
  assert.equal(fault.rows, history.rows);
  assert.equal(fault.service, service);
  assert.deepEqual(fault.providers, diagnostics.providers);
  assert.equal(fault.tmux.ready, true);
  assert.equal(fault.actions.historyRecheck, true);
  assert.deepEqual(sessionDiagnostic(row, fault.historyFault, true), { available: false, status: "unavailable" });
  const ambiguous = localDiagnostics({ ...service, setup: "blocked", can_repair: false, issue: "label_occupied" },
    null, history, false);
  assert.deepEqual(ambiguous.actions, { setup: false, repair: false, recheck: true, historyRecheck: false });
});
