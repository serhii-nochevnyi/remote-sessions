import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { historyStopPresentation, localDiagnostics, sessionDiagnostic } from "./local-product.ts";
import type { LocalServiceStatus } from "./local-product.ts";
import type { DesktopSessionHistoryRow, StopIdentity } from "./local-client.ts";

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

test("History shows Running and refreshes the original unconfirmed Stop", () => {
  const operation: StopIdentity = {
    session_id: "11111111-1111-4111-8111-111111111111",
    runtime_id: "22222222-2222-4222-8222-222222222222",
    mutation_id: "33333333-3333-4333-8333-333333333333",
  };
  const row: DesktopSessionHistoryRow = {
    session_id: operation.session_id, runtime_id: operation.runtime_id, provider: "codex",
    workspace_id: operation.session_id, workspace_label: "Workspace", display_name: "Saved session",
    origin: "managed", observation: "running", operation_id: "44444444-4444-4444-8444-444444444444",
    source_id: null, original_owner: null, title_revision: 0, can_stop: true, stop_operation: null,
  };
  const ready = { available: true, status: "running", canStop: true, refreshOperation: undefined };
  const pending = { ...ready, canStop: false, refreshOperation: operation };
  const otherRuntime = { ...operation, runtime_id: "55555555-5555-4555-8555-555555555555" };
  assert.deepEqual(historyStopPresentation(row, null, true), ready);
  assert.deepEqual(historyStopPresentation(row, null, true, operation), pending);
  assert.deepEqual(historyStopPresentation(row, null, true, otherRuntime), ready);

  const refreshed: DesktopSessionHistoryRow = {
    ...row, can_stop: false, stop_operation: { operation, status: "unconfirmed" },
  };
  const otherMutation = { ...operation, mutation_id: "66666666-6666-4666-8666-666666666666" };
  assert.deepEqual(historyStopPresentation(refreshed, null, true, otherMutation), pending);
  assert.deepEqual(historyStopPresentation(refreshed, null, false), { ...pending, available: false });
  assert.deepEqual(historyStopPresentation(refreshed, "History unavailable", true),
    { ...pending, available: false, status: "unavailable" });
  assert.deepEqual(historyStopPresentation({ ...refreshed, observation: "unavailable" }, null, true),
    { ...pending, available: false, status: "unavailable" });
  const settled: DesktopSessionHistoryRow = {
    ...refreshed, observation: "confirmed_exited", stop_operation: { operation, status: "stopped" },
  };
  assert.deepEqual(historyStopPresentation(settled, null, false, operation),
    { available: false, status: "stopped", canStop: false, refreshOperation: undefined });
});

test("the History row renders the presentation and refreshes Stop status only", () => {
  const app = readFileSync(new URL("./App.tsx", import.meta.url), "utf8");
  const row = app.match(/\{group\.rows\.map\(saved => \{([\s\S]*?)\n\s*\}\)\}/)?.[1];
  assert.ok(row);
  assert.match(row, /const \{ available, status, canStop, refreshOperation \} = historyStopPresentation\(row, history\.fault,[\s\S]+pendingStops\.get\(row\.session_id\)\);/);
  assert.match(row, /<small>\{historyProvider\(row\)\}[^\n]*<\/small>\s+<small>\{historyStatus\[status\]\}<\/small>/);
  assert.match(row, /\{canStop &&\s+<button type="button"[^\n]*\n\s+onClick=\{event => openSessionAction\("stop", row, event\.currentTarget\)\}>[^<]+<\/button>\}/);
  assert.match(row, /\{refreshOperation && <div>\s+<p role="status">\{stopUnconfirmed\}<\/p>\s+<button type="button" onClick=\{\(\) => void readStop\(refreshOperation, false\)\}>[^<]+<\/button>\s+<\/div>\}/);
});
