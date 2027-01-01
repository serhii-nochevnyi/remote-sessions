import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { createWifiOwnerClient, createWifiPhoneClient, createWifiPhoneFlow, wifiPhonePresentation } from "./wifi-client.ts";
import type { WifiAttachment, WifiInvoke, WifiPhoneView } from "./wifi-client.ts";

const addressA = "192.168.1.12:7332";
const addressB = "192.168.1.13:7332";
const fingerprintA = "1234-5678-abcd-ef01";
const fingerprintB = "4321-8765-dcba-10fe";
const attemptA = { state: "pairing_pending", attempt_id: "1", fingerprint: fingerprintA } as const;
const attemptB = { state: "pairing_pending", attempt_id: "2", fingerprint: fingerprintB } as const;
const waitingB = { state: "awaiting_mac_approval", fingerprint: fingerprintB } as const;
const closed = { state: "disconnected" } as const;
const trustedGesture = { isTrusted: true };
const connectButton = new EventTarget();
const trustedSubmit = { ...trustedGesture, submitter: connectButton };
const trustedConnectClick = { click: trustedGesture, button: connectButton };

function deferred() {
  let resolve!: (value: unknown) => void;
  let reject!: (reason: unknown) => void;
  const promise = new Promise<unknown>((settle, fail) => { resolve = settle; reject = fail; });
  return { promise, resolve, reject };
}

function fixturePhoneClient(call: WifiInvoke) {
  let rendererEpoch = 1;
  return createWifiPhoneClient(async (command, args) =>
    command === "wifi_phone_begin_renderer" ? ++rendererEpoch : call(command, args));
}

test("W4 Connect requires a trusted foreground form activation", async () => {
  const calls: { command: string; args: Record<string, unknown> | undefined }[] = [];
  const client = fixturePhoneClient(async (command, args) => {
    calls.push({ command, args });
    if (command === "wifi_phone_reserve") return attemptA.attempt_id;
    return attemptA;
  });
  const flow = createWifiPhoneFlow(closed, () => {}, client);

  const syntheticSubmit = Object.assign(new Event("submit"), { submitter: connectButton });
  await flow.connect(addressA, syntheticSubmit, trustedConnectClick, "visible");
  await flow.connect(addressA, trustedSubmit, { click: new Event("click"), button: connectButton }, "visible");
  await flow.connect(addressA, trustedSubmit, null, "visible");
  await flow.connect(addressA, trustedSubmit, trustedConnectClick, "hidden");
  await flow.connect(addressA, { ...trustedSubmit, submitter: new EventTarget() }, trustedConnectClick, "visible");
  await flow.connect(addressA, { ...trustedSubmit, submitter: null }, trustedConnectClick, "visible");
  assert.deepEqual(calls, []);
  assert.deepEqual(flow.view.status, closed);

  const connecting = flow.connect(addressA, trustedSubmit, trustedConnectClick, "visible");
  await flow.connect(addressA, trustedSubmit, trustedConnectClick, "visible");
  await connecting;
  assert.deepEqual(calls, [
    { command: "wifi_phone_reserve", args: { rendererEpoch: 2 } },
    { command: "wifi_phone_connect", args: { request: { endpoint: addressA }, connectionId: "1", rendererEpoch: 2 } },
  ]);
  assert.deepEqual(flow.view.status, attemptA);
});

test("W4 pairing keeps attempts and approval scoped", async () => {
  const calls: { command: string; args: Record<string, unknown> | undefined }[] = [];
  const lateStatusA = deferred();
  const confirmResponseB = deferred();
  let nextAttempt: typeof attemptA | typeof attemptB = attemptA;
  const native: WifiInvoke = async (command, args) => {
    calls.push({ command, args });
    switch (command) {
      case "wifi_phone_reserve": return nextAttempt.attempt_id;
      case "wifi_phone_connect": return nextAttempt;
      case "wifi_phone_disconnect": return closed;
      case "wifi_phone_status": return lateStatusA.promise;
      case "wifi_phone_confirm_fingerprint":
        assert.deepEqual(args, { attemptId: attemptB.attempt_id });
        return confirmResponseB.promise;
      default: throw new Error(command);
    }
  };
  const flow = createWifiPhoneFlow(closed, () => {}, fixturePhoneClient(native));
  const confirmations = () => calls.filter(({ command }) => command === "wifi_phone_confirm_fingerprint");

  await flow.connect(addressA, trustedSubmit, trustedConnectClick, "visible");
  const confirmA = flow.confirmationHandler(attemptA.attempt_id, attemptA.fingerprint);
  const refreshA = flow.refresh();
  assert.deepEqual(calls, [
    { command: "wifi_phone_reserve", args: { rendererEpoch: 2 } },
    { command: "wifi_phone_connect", args: { request: { endpoint: addressA }, connectionId: "1", rendererEpoch: 2 } },
    { command: "wifi_phone_status", args: { connectionId: "1" } },
  ]);
  assert.equal(confirmations().length, 0);

  await flow.disconnect();
  nextAttempt = attemptB;
  await flow.connect(addressB, trustedSubmit, trustedConnectClick, "visible");
  assert.deepEqual(flow.view.status, attemptB);
  const confirmB = flow.confirmationHandler(attemptB.attempt_id, attemptB.fingerprint);
  await confirmA(trustedGesture, "visible");
  await flow.confirmationHandler(attemptA.attempt_id, attemptB.fingerprint)(trustedGesture, "visible");
  assert.equal(confirmations().length, 0);

  const syntheticB = confirmB(new Event("click"), "visible");
  const hiddenB = confirmB(trustedGesture, "hidden");
  assert.equal(confirmations().length, 0);
  assert.equal(flow.view.action, null);
  assert.deepEqual(flow.view.status, attemptB);
  await Promise.all([syntheticB, hiddenB]);

  const firstB = confirmB(trustedGesture, "visible");
  const secondB = confirmB(trustedGesture, "visible");
  assert.deepEqual(confirmations(), [
    { command: "wifi_phone_confirm_fingerprint", args: { attemptId: attemptB.attempt_id } },
  ]);
  assert.equal(flow.view.action, "confirm");
  assert.deepEqual(flow.view.status, attemptB);

  lateStatusA.resolve({ state: "awaiting_mac_approval", fingerprint: fingerprintA });
  await refreshA;
  assert.deepEqual(flow.view.status, attemptB);
  assert.equal(flow.view.action, "confirm");
  assert.equal(wifiPhonePresentation(flow.view).runtimeAccess, "pending_review");

  confirmResponseB.resolve(waitingB);
  await Promise.all([firstB, secondB]);
  assert.deepEqual(flow.view.status, waitingB);
  assert.equal(flow.view.action, null);
  const waiting = wifiPhonePresentation(flow.view);
  assert.match(waiting.message, /Дочекайтеся схвалення на Mac/);
  assert.equal(waiting.runtimeAccess, "pending_review");
  await confirmB(trustedGesture, "visible");
  assert.equal(confirmations().length, 1);
});

test("W4 pairing renders approval, ended attempts, permission advice and pin-mismatch re-pair", async () => {
  const calls: { command: string; args: Record<string, unknown> | undefined }[] = [];
  let status: unknown = closed;
  const reservations = ["2", "3", "4", "5"];
  const client = fixturePhoneClient(async (command, args) => {
    calls.push({ command, args });
    if (command === "wifi_phone_reserve") return reservations.shift();
    return status;
  });
  const initial = await client.probe();
  assert.deepEqual(initial, closed);
  assert.deepEqual(calls, [{ command: "wifi_phone_status", args: undefined }]);
  assert.equal(await fixturePhoneClient(async () => { throw "Command wifi_phone_status not found"; }).probe(), null);
  assert.equal(await fixturePhoneClient(async () => ({ state: "pairing_pending", fingerprint: fingerprintB })).probe(), null);
  assert.equal(await fixturePhoneClient(async () => ({ state: "connected", connectionId: "2" })).probe(), null);

  const flow = createWifiPhoneFlow(initial, () => {}, client);
  status = attemptB;
  await flow.connect(addressB, trustedSubmit, trustedConnectClick, "visible");
  assert.match(wifiPhonePresentation(flow.view).message, /Звірте відбиток/);
  status = waitingB;
  await flow.confirmationHandler(attemptB.attempt_id, attemptB.fingerprint)(trustedGesture, "visible");
  status = { state: "reconnect" };
  await flow.refresh();
  assert.equal(flow.view.status.state, "pairing_ended");
  assert.match(wifiPhonePresentation(flow.view).message, /відхилено або перервано/);
  assert.equal(wifiPhonePresentation(flow.view).connectLabel, "Повторити підключення");

  status = { state: "unreachable", advice: "Check Local Network and retry." };
  await flow.connect(addressA, trustedSubmit, trustedConnectClick, "visible");
  assert.match(wifiPhonePresentation(flow.view).message, /Локальна мережа/);
  assert.equal(wifiPhonePresentation(flow.view).connectLabel, "Повторити підключення");

  status = { state: "host_pin_changed" };
  await flow.connect(addressB, trustedSubmit, trustedConnectClick, "visible");
  assert.equal(wifiPhonePresentation(flow.view).canRepair, true);
  assert.equal("fingerprint" in flow.view.status, false);
  status = { ...attemptB, attempt_id: "5" };
  await flow.repair(addressB, { isTrusted: true });
  status = waitingB;
  await flow.confirmationHandler("5", attemptB.fingerprint)(trustedGesture, "visible");
  status = { state: "saving_host_pin" };
  await flow.refresh();
  assert.equal(flow.view.status.state, "saving_host_pin");
  status = { state: "connected", connectionId: "5" };
  await flow.refresh();
  assert.match(wifiPhonePresentation(flow.view).message, /Пару підтверджено/);
  assert.equal(wifiPhonePresentation(flow.view).runtimeAccess, "pending_review");
  status = closed;
  await flow.disconnect();
  assert.deepEqual(flow.view.status, closed);
  assert.deepEqual(calls.filter(({ command }) => command === "wifi_phone_connect" || command === "wifi_phone_repair"), [
    { command: "wifi_phone_connect", args: { request: { endpoint: addressB }, connectionId: "2", rendererEpoch: 2 } },
    { command: "wifi_phone_connect", args: { request: { endpoint: addressA }, connectionId: "3", rendererEpoch: 3 } },
    { command: "wifi_phone_connect", args: { request: { endpoint: addressB }, connectionId: "4", rendererEpoch: 4 } },
    { command: "wifi_phone_repair", args: { request: { endpoint: addressB }, connectionId: "5", rendererEpoch: 5 } },
  ]);
});

test("W4 deliberate same-Mac re-pair forces a fresh fingerprint after disconnect", async () => {
  const connected = { state: "connected", connectionId: "1" } as const;
  const calls: string[] = [];
  const startingRepair = deferred();
  const reservations = ["1", "2"];
  let observed: unknown = waitingB;
  const client = fixturePhoneClient(async (command, args) => {
    calls.push(command);
    switch (command) {
      case "wifi_phone_reserve": return reservations.shift();
      case "wifi_phone_connect":
      case "wifi_phone_repair":
        assert.deepEqual(args, {
          request: { endpoint: addressA }, connectionId: command === "wifi_phone_connect" ? "1" : "2",
          rendererEpoch: command === "wifi_phone_connect" ? 2 : 3,
        });
        return command === "wifi_phone_connect" ? connected : startingRepair.promise;
      case "wifi_phone_disconnect": return closed;
      case "wifi_phone_status": return observed;
      case "wifi_phone_confirm_fingerprint":
        assert.deepEqual(args, { attemptId: attemptB.attempt_id });
        return waitingB;
      default: throw new Error(command);
    }
  });
  const flow = createWifiPhoneFlow({ state: "connected", connectionId: "0" }, () => {}, client, 1);
  const gesture = { isTrusted: true };
  assert.equal(wifiPhonePresentation(flow.view).canRepair, false);
  await flow.repair(addressA, gesture);
  assert.deepEqual(calls, []);

  await flow.disconnect();
  assert.equal(wifiPhonePresentation(flow.view).canConnect, true);
  assert.equal(wifiPhonePresentation(flow.view).canRepair, true);
  await flow.repair(addressA, { isTrusted: false });
  await flow.connect(addressA, trustedSubmit, trustedConnectClick, "visible");
  assert.deepEqual(flow.view.status, connected);
  assert.deepEqual(calls, ["wifi_phone_disconnect", "wifi_phone_reserve", "wifi_phone_connect"]);

  await flow.disconnect();
  await flow.repair("invalid", gesture);
  assert.equal(flow.view.status.state, "invalid_endpoint");
  const repair = flow.repair(addressA, gesture);
  assert.equal(wifiPhonePresentation(flow.view).canRepair, false);
  await flow.repair(addressA, gesture);
  startingRepair.resolve(attemptB);
  await repair;
  assert.deepEqual(flow.view.status, attemptB);
  await flow.loadInitialPage(connected.connectionId);
  await flow.confirmationHandler(attemptB.attempt_id, fingerprintA)(trustedGesture, "visible");
  assert.deepEqual(calls.slice(3), ["wifi_phone_disconnect", "wifi_phone_reserve", "wifi_phone_repair"]);

  await flow.confirmationHandler(attemptB.attempt_id, attemptB.fingerprint)(trustedGesture, "visible");
  await flow.refresh();
  assert.deepEqual(flow.view.status, waitingB);
  assert.equal(wifiPhonePresentation(flow.view).runtimeAccess, "pending_review");
  observed = { state: "connected", connectionId: "2" };
  await flow.refresh();
  assert.deepEqual(flow.view.status, observed);
  assert.equal(flow.view.control.phase, "read_only");
});

test("W4 post-restart matching pin attaches to the same Session and Runtime with a fresh View", async () => {
  const target = { sessionId: "a".repeat(32), runtimeId: "b".repeat(32) };
  const row = { ...target, provider: "claude_code", state: "running" };
  const originalScope = { viewId: "c".repeat(32), epoch: "d".repeat(32) };
  const freshScope = { viewId: "e".repeat(32), epoch: "f".repeat(32) };
  const calls: string[] = [];
  const client = fixturePhoneClient(async (command, args) => {
    calls.push(command);
    switch (command) {
      case "wifi_phone_reserve": return "2";
      case "wifi_phone_connect":
        assert.deepEqual(args, { request: { endpoint: addressB }, connectionId: "2", rendererEpoch: 2 });
        return { state: "connected", connectionId: "2" };
      case "wifi_phone_inventory": return { rows: [row] };
      case "wifi_phone_attach":
        assert.deepEqual(args, { connectionId: "2", target });
        return { target, scope: freshScope, rows: 24, cols: 80, readOnly: true };
      default: throw new Error(command);
    }
  });
  const relaunched = createWifiPhoneFlow(closed, () => {}, client);
  assert.equal(relaunched.view.canReconnect, false);
  await relaunched.connect(addressB, trustedSubmit, trustedConnectClick, "visible");
  await relaunched.loadInitialPage("2");
  const selected = relaunched.view.observer.page?.rows[0];
  assert.ok(selected);
  await relaunched.select(selected);
  const attached = relaunched.view.observer.attachment;
  assert.deepEqual(attached?.target, target);
  assert.deepEqual(attached?.scope, freshScope);
  assert.notEqual(attached?.scope.viewId, originalScope.viewId);
  assert.notEqual(attached?.scope.epoch, originalScope.epoch);
  assert.equal(relaunched.view.control.phase, "read_only");
  assert.deepEqual(calls, ["wifi_phone_reserve", "wifi_phone_connect", "wifi_phone_inventory", "wifi_phone_attach"]);
});

test("W4 pairing drops a late confirmation reply while a newer confirmation is pending", async t => {
  for (const outcome of ["awaiting Mac approval", "stale attempt"] as const) {
    await t.test(outcome, async () => {
      const responseA = deferred();
      const responseB = deferred();
      const confirmations: unknown[] = [];
      let nextAttempt: typeof attemptA | typeof attemptB = attemptA;
      const client = fixturePhoneClient(async (command, args) => {
        switch (command) {
          case "wifi_phone_reserve": return nextAttempt.attempt_id;
          case "wifi_phone_connect": return nextAttempt;
          case "wifi_phone_disconnect": return closed;
          case "wifi_phone_confirm_fingerprint":
            confirmations.push(args);
            return args?.attemptId === attemptA.attempt_id ? responseA.promise : responseB.promise;
          default: throw new Error(command);
        }
      });
      const flow = createWifiPhoneFlow(closed, () => {}, client);
      await flow.connect(addressA, trustedSubmit, trustedConnectClick, "visible");
      const confirmingA = flow.confirmationHandler(attemptA.attempt_id, attemptA.fingerprint)(trustedGesture, "visible");
      assert.equal(flow.view.action, "confirm");
      await flow.disconnect();
      nextAttempt = attemptB;
      await flow.connect(addressB, trustedSubmit, trustedConnectClick, "visible");
      const confirmingB = flow.confirmationHandler(attemptB.attempt_id, attemptB.fingerprint)(trustedGesture, "visible");
      assert.deepEqual(confirmations, [{ attemptId: attemptA.attempt_id }, { attemptId: attemptB.attempt_id }]);

      if (outcome === "stale attempt") responseA.reject("stale_attempt");
      else responseA.resolve({ state: "awaiting_mac_approval", fingerprint: fingerprintA });
      await confirmingA;
      assert.deepEqual(flow.view.status, attemptB);
      assert.equal(flow.view.action, "confirm");
      assert.equal(wifiPhonePresentation(flow.view).runtimeAccess, "pending_review");

      responseB.resolve(waitingB);
      await confirmingB;
      assert.deepEqual(flow.view.status, waitingB);
      assert.equal(flow.view.action, null);
      assert.equal(wifiPhonePresentation(flow.view).runtimeAccess, "pending_review");
    });
  }
});

test("W4 pairing rejects confirmation for a superseded fingerprint", async () => {
  const calls: string[] = [];
  const client = fixturePhoneClient(async command => {
    calls.push(command);
    return { ...attemptB, fingerprint: fingerprintA };
  });
  const flow = createWifiPhoneFlow(attemptB, () => {}, client, 1);
  const confirmDisplayed = flow.confirmationHandler(attemptB.attempt_id, attemptB.fingerprint);

  await flow.refresh();
  assert.deepEqual(flow.view.status, { ...attemptB, fingerprint: fingerprintA });
  await confirmDisplayed(trustedGesture, "visible");

  assert.deepEqual(calls, ["wifi_phone_status"]);
  assert.equal(wifiPhonePresentation(flow.view).runtimeAccess, "pending_review");
});

test("W4 fingerprint confirmation cannot promote the phone directly to connected", async () => {
  const calls: string[] = [];
  const client = fixturePhoneClient(async command => {
    calls.push(command);
    return { state: "connected", connectionId: "2" };
  });
  const flow = createWifiPhoneFlow(attemptB, () => {}, client, 1);
  const confirm = flow.confirmationHandler(attemptB.attempt_id, attemptB.fingerprint);

  await confirm(trustedGesture, "visible");

  assert.deepEqual(calls, ["wifi_phone_confirm_fingerprint", "wifi_phone_disconnect"]);
  assert.deepEqual(flow.view.status, { state: "status_unavailable" });
  assert.equal(wifiPhonePresentation(flow.view).runtimeAccess, "pending_review");
});

test("W4 pairing validates the private Mac endpoint before connecting", async () => {
  const endpoints: unknown[] = [];
  const client = fixturePhoneClient(async (command, args) => {
    if (command === "wifi_phone_reserve") return String(endpoints.length + 1);
    if (command === "wifi_phone_disconnect") return closed;
    assert.equal(command, "wifi_phone_connect");
    endpoints.push(args?.request);
    return closed;
  });
  const flow = createWifiPhoneFlow(closed, () => {}, client);

  for (const endpoint of ["172.15.0.1:7332", "172.32.0.1:7332", "127.0.0.1:7332", "192.168.01.12:7332", "10.0.0.1:65536"]) {
    await flow.connect(endpoint, trustedSubmit, trustedConnectClick, "visible");
    assert.equal(flow.view.status.state, "invalid_endpoint");
    assert.equal(wifiPhonePresentation(flow.view).canConnect, true);
  }
  assert.deepEqual(endpoints, []);

  for (const endpoint of ["10.0.0.1:1", "172.16.0.1:7332", "172.31.0.1:65535", addressB]) {
    await flow.connect(endpoint, trustedSubmit, trustedConnectClick, "visible");
    assert.deepEqual(endpoints[endpoints.length - 1], { endpoint });
  }
});

test("W4 inventory review hold keeps the same phone connection available", async () => {
  const connected = { state: "connected", connectionId: "20" } as const;
  const approvedInventory = deferred();
  const inventoryCalls: unknown[] = [];
  const client = fixturePhoneClient(async (command, args) => {
    if (command === "wifi_phone_status") return connected;
    assert.equal(command, "wifi_phone_inventory");
    inventoryCalls.push(args);
    if (inventoryCalls.length === 1) throw "pending_review";
    return approvedInventory.promise;
  });
  const flow = createWifiPhoneFlow(connected, () => {}, client, 1);

  await flow.loadInitialPage(connected.connectionId);
  const held = flow.view;
  assert.deepEqual(held.status, connected);
  assert.equal(held.observer.issue, "pending_review");
  assert.equal(held.observer.page, null);
  assert.equal(held.observer.attachment, null);
  assert.equal(wifiPhonePresentation(held).runtimeAccess, "pending_review");
  assert.equal(wifiPhonePresentation(held).canDisconnect, true);

  await flow.refresh();
  await flow.loadInitialPage(connected.connectionId);
  assert.equal(inventoryCalls.length, 1);
  const retry = flow.firstPage();
  assert.equal(flow.view.observer.issue, "pending_review");
  assert.equal(flow.view.observer.busy, true);
  approvedInventory.resolve({ rows: [] });
  await retry;

  assert.deepEqual(inventoryCalls, [{ connectionId: "20" }, { connectionId: "20" }]);
  assert.deepEqual(flow.view.status, connected);
  assert.equal(flow.view.observer.issue, null);
  assert.deepEqual(flow.view.observer.page?.rows, []);
  assert.equal(wifiPhonePresentation(flow.view).runtimeAccess, "observer");
});

test("phone refreshes an initially empty inventory on the same connection", async () => {
  const source = readFileSync(new URL("./WifiPhone.tsx", import.meta.url), "utf8");
  assert.match(source, /observer\.page && !observer\.laterPage && <button[^\n]*disabled=\{observer\.busy\}[^\n]*onClick=\{\(\) => void flow\.firstPage\(\)\}/);

  const connected = { state: "connected", connectionId: "20" } as const;
  const runtime = {
    sessionId: "1".repeat(32), runtimeId: "2".repeat(32), provider: "codex", state: "running",
  };
  const inventoryCalls: unknown[] = [];
  let rows: (typeof runtime)[] = [];
  const client = fixturePhoneClient(async (command, args) => {
    assert.equal(command, "wifi_phone_inventory");
    inventoryCalls.push(args);
    return { rows };
  });
  const flow = createWifiPhoneFlow(connected, () => {}, client, 1);
  const view = () => flow.view;

  await flow.loadInitialPage(connected.connectionId);
  assert.deepEqual(view().observer.page?.rows, []);
  assert.equal(view().observer.laterPage, false);

  rows = [runtime];
  await flow.firstPage();

  assert.deepEqual(view().observer.page?.rows, [runtime]);
  assert.equal(view().observer.laterPage, false);
  assert.deepEqual(view().status, connected);
  assert.deepEqual(inventoryCalls, [{ connectionId: "20" }, { connectionId: "20" }]);
});

test("W4 observer reset discards stale View output", async () => {
  const firstId = "10";
  const freshId = "11";
  const bufferedId = "12";
  const connected = { state: "connected", connectionId: firstId };
  const hexId = (id: number) => id.toString(16).padStart(32, "0");
  const nextCursor = "0123456789abcdef".repeat(4);
  const firstPage = Array.from({ length: 32 }, (_, index) => ({
    sessionId: hexId(index + 1), runtimeId: hexId(index + 101), provider: "codex", state: "running",
  }));
  const target = { sessionId: hexId(33), runtimeId: hexId(133) };
  const oldScope = { viewId: hexId(201), epoch: hexId(202) };
  const freshScope = { viewId: hexId(203), epoch: hexId(204) };
  const bufferedScope = { viewId: hexId(205), epoch: hexId(206) };
  const attached = { target, scope: oldScope, cols: 120, rows: 36, readOnly: true };
  const fresh = { ...attached, scope: freshScope };
  const nextPage = deferred();
  const lateInventory = deferred();
  const oldPull = deferred();
  const calls: { command: string; args: Record<string, unknown> | undefined }[] = [];
  let holdInventory = false;
  let transportDropped = false;
  let nextId = firstId;
  let reconnectId = freshId;
  let reconnectAttachment = fresh;
  let oldRead = 0;
  let freshRead = 0;
  const chunk = (scope: typeof oldScope, sequence: number, bytes: number[]) =>
    ({ scope, chunks: [{ sequence, bytes }], controlGranted: false });
  const native: WifiInvoke = async (command, args) => {
    calls.push({ command, args });
    switch (command) {
      case "wifi_phone_reserve": return nextId;
      case "wifi_phone_connect": return { ...connected, connectionId: args?.connectionId };
      case "wifi_phone_inventory":
        if (holdInventory) return lateInventory.promise;
        return args?.cursor === undefined ? { rows: firstPage, nextCursor } : nextPage.promise;
      case "wifi_phone_attach": return attached;
      case "wifi_phone_read":
        if (transportDropped) throw "unavailable";
        if (args?.connectionId === bufferedId) {
          return {
            scope: bufferedScope,
            controlGranted: false,
            chunks: [{ sequence: 1, bytes: [65] }, { sequence: 2, bytes: [66] }],
          };
        }
        if (args?.connectionId === firstId) {
          return ++oldRead === 1 ? chunk(oldScope, 1, [27, 91]) : oldPull.promise;
        }
        return ++freshRead === 1 ? chunk(freshScope, 1, [27, 91, 72, 0xc3, 0xa9])
          : chunk({ ...freshScope, epoch: oldScope.epoch }, 2, [255]);
      case "wifi_phone_detach":
        if (transportDropped) throw "unavailable";
        return null;
      case "wifi_phone_status": return { state: "reconnect" };
      case "wifi_phone_disconnect": return closed;
      case "wifi_phone_reconnect": return { connectionId: reconnectId, attachment: reconnectAttachment };
      default: throw new Error(command);
    }
  };
  const bridge = fixturePhoneClient(native);
  const updates: WifiPhoneView[] = [];
  const flow = createWifiPhoneFlow(closed, value => updates.push(value), bridge);
  const view = () => flow.view;
  const lastCall = () => calls[calls.length - 1];
  const rendered: unknown[] = [];
  const terminal = (label: string) => ({
    reset(view: WifiAttachment) { rendered.push([label, "reset", view]); },
    resize(cols: number, rows: number) { rendered.push([label, "grid", cols, rows]); },
    async write(bytes: Uint8Array) { rendered.push([label, "bytes", bytes]); },
    dispose() { rendered.push([label, "dispose"]); },
  });

  await flow.connect(addressA, trustedSubmit, trustedConnectClick, "visible");
  await flow.loadInitialPage(freshId);
  await flow.loadInitialPage(firstId);
  await flow.loadInitialPage(firstId);
  assert.deepEqual(view().observer.page?.rows, firstPage);
  assert.equal(view().observer.page?.nextCursor, nextCursor);
  await assert.rejects(bridge.inventory(firstId, nextCursor.toUpperCase()), /Invalid Wi-Fi inventory cursor/);
  const more = flow.moreSessions();
  await flow.moreSessions();
  assert.deepEqual(calls.filter(({ command }) => command === "wifi_phone_inventory"), [
    { command: "wifi_phone_inventory", args: { connectionId: firstId } },
    { command: "wifi_phone_inventory", args: { connectionId: firstId, cursor: nextCursor } },
  ]);
  nextPage.resolve({ rows: [{ ...target, provider: "claude_code", state: "running" }] });
  await more;
  const page = view().observer.page;
  assert.equal(page?.rows.length, 1);
  assert.equal(page?.nextCursor, undefined);
  assert.equal(view().observer.laterPage, true);
  await flow.firstPage();
  assert.equal(view().observer.page?.rows.length, 32);
  assert.equal(view().observer.laterPage, false);
  await flow.moreSessions();
  const row = view().observer.page?.rows[0];
  assert.ok(row);
  await flow.select(row);
  assert.deepEqual(lastCall(), { command: "wifi_phone_attach", args: { connectionId: firstId, target } });
  const firstAttachment = view().observer.attachment;
  assert.ok(firstAttachment);
  assert.deepEqual(firstAttachment, attached);
  const old = flow.bindTerminal(firstAttachment, terminal("old"));
  assert.ok(old);
  await old.pull();
  const stale = old.pull();
  await old.pull();
  assert.deepEqual(calls.filter(({ command }) => command === "wifi_phone_read"), [
    { command: "wifi_phone_read", args: { connectionId: firstId, scope: oldScope } },
    { command: "wifi_phone_read", args: { connectionId: firstId, scope: oldScope } },
  ]);

  await flow.disconnect();
  assert.equal(view().observer.page, null);
  assert.equal(view().observer.attachment, null);
  assert.equal(view().canReconnect, true);
  const reconnectCalls = () => calls.filter(({ command }) => command === "wifi_phone_reconnect");
  await flow.reconnect("127.0.0.1:7332", trustedGesture, "visible");
  assert.deepEqual(reconnectCalls(), []);
  assert.deepEqual(view().status, { state: "invalid_endpoint" });
  assert.equal(view().canReconnect, true);
  const reconnectStart = updates.length;
  await flow.reconnect(addressA, new Event("click"), "visible");
  await flow.reconnect(addressA, trustedGesture, "hidden");
  assert.deepEqual(reconnectCalls(), []);
  assert.equal(updates.length, reconnectStart);
  nextId = freshId;
  const reconnecting = flow.reconnect(addressA, trustedGesture, "visible");
  await flow.reconnect(addressA, trustedGesture, "visible");
  await reconnecting;
  assert.deepEqual(reconnectCalls(), [
    { command: "wifi_phone_reconnect", args: { request: { endpoint: addressA }, target, connectionId: freshId, rendererEpoch: 3 } },
  ]);
  assert.deepEqual(updates.slice(reconnectStart).map(({ status, observer }) => [status.state, observer.attachment]), [
    ["connecting", null],
    ["connected", fresh],
  ]);
  const reattached = view().observer.attachment;
  assert.ok(reattached);
  assert.deepEqual(reattached, fresh);
  const current = flow.bindTerminal(reattached, terminal("fresh"));
  assert.ok(current);
  await current.pull();
  assert.deepEqual(lastCall(), { command: "wifi_phone_read", args: { connectionId: freshId, scope: freshScope } });
  oldPull.resolve(chunk(oldScope, 2, [255]));
  await stale;
  assert.deepEqual<unknown[]>(rendered, [
    ["old", "reset", attached],
    ["old", "bytes", Uint8Array.of(27, 91)],
    ["old", "dispose"],
    ["fresh", "reset", fresh],
    ["fresh", "bytes", Uint8Array.of(27, 91, 72, 0xc3, 0xa9)],
  ]);

  await current.pull();
  assert.equal(view().observer.attachment, null);
  assert.equal(view().observer.issue, "runtime_unavailable");
  assert.deepEqual(rendered[rendered.length - 1], ["fresh", "dispose"]);
  assert.deepEqual(lastCall(), { command: "wifi_phone_detach", args: { connectionId: freshId, scope: freshScope } });
  assert.equal(rendered.filter(entry => Array.isArray(entry) && entry[1] === "bytes").length, 2);

  await flow.disconnect();
  reconnectId = "14";
  nextId = reconnectId;
  reconnectAttachment = { ...fresh, target: { ...target, runtimeId: hexId(134) } };
  await flow.reconnect(addressA, trustedGesture, "visible");
  assert.equal(view().observer.attachment, null);
  assert.equal(view().observer.issue, "runtime_unavailable");
  const mismatchCall = lastCall();
  await flow.loadInitialPage(reconnectId);
  assert.equal(lastCall(), mismatchCall);
  assert.equal(view().observer.issue, "runtime_unavailable");

  holdInventory = true;
  const stalePage = flow.firstPage();
  assert.deepEqual(lastCall(), { command: "wifi_phone_inventory", args: { connectionId: reconnectId } });
  await flow.disconnect();
  nextId = "15";
  await flow.connect(addressA, trustedSubmit, trustedConnectClick, "visible");
  lateInventory.resolve({ rows: firstPage, nextCursor });
  await stalePage;
  assert.equal(view().observer.page, null);
  assert.equal(view().canReconnect, false);
  assert.equal(wifiPhonePresentation(view()).runtimeAccess, "pending_review");

  holdInventory = false;
  await flow.firstPage();
  await flow.moreSessions();
  const droppedRow = view().observer.page?.rows[0];
  assert.ok(droppedRow);
  await flow.select(droppedRow);
  const droppedAttachment = view().observer.attachment;
  assert.ok(droppedAttachment);
  const dropped = flow.bindTerminal(droppedAttachment, terminal("dropped"));
  assert.ok(dropped);
  transportDropped = true;
  await dropped.pull();
  assert.deepEqual(view().status, { state: "reconnect" });
  assert.equal(view().observer.page, null);
  assert.equal(view().observer.attachment, null);
  assert.equal(view().canReconnect, true);
  assert.deepEqual(rendered[rendered.length - 1], ["dropped", "dispose"]);

  transportDropped = false;
  reconnectId = bufferedId;
  nextId = reconnectId;
  reconnectAttachment = { ...attached, scope: bufferedScope };
  await flow.reconnect(addressA, trustedGesture, "visible");
  const bufferedAttachment = view().observer.attachment;
  assert.ok(bufferedAttachment);
  const writeStarted = deferred();
  const finishWrite = deferred();
  const buffered = flow.bindTerminal(bufferedAttachment, {
    ...terminal("buffered"),
    async write(bytes) {
      rendered.push(["buffered", "bytes", bytes]);
      writeStarted.resolve(undefined);
      await finishWrite.promise;
    },
  });
  assert.ok(buffered);
  const bufferPull = buffered.pull();
  await writeStarted.promise;
  await flow.terminalUnavailable(droppedAttachment);
  assert.equal(view().observer.attachment, bufferedAttachment);
  await flow.disconnect();
  finishWrite.resolve(undefined);
  await bufferPull;
  assert.deepEqual(rendered.slice(-3), [
    ["buffered", "reset", reconnectAttachment],
    ["buffered", "bytes", Uint8Array.of(65)],
    ["buffered", "dispose"],
  ]);
  assert.equal(view().observer.attachment, null);

  reconnectId = "13";
  nextId = reconnectId;
  reconnectAttachment = { ...attached, scope: { viewId: hexId(207), epoch: hexId(208) } };
  await flow.reconnect(addressA, trustedGesture, "visible");
  const closingAttachment = view().observer.attachment;
  assert.ok(closingAttachment);
  const closing = flow.bindTerminal(closingAttachment, terminal("closing"));
  assert.ok(closing);
  closing.dispose();
  assert.deepEqual(lastCall(), {
    command: "wifi_phone_detach", args: { connectionId: reconnectId, scope: closingAttachment.scope },
  });
  assert.equal(view().observer.attachment, null);
  assert.equal(flow.bindTerminal(closingAttachment, terminal("remount")), undefined);
});

test("W4 a retired View returns to session selection on the same connection", async () => {
  const status = { state: "connected", connectionId: "1" } as const;
  const target = { sessionId: "1".repeat(32), runtimeId: "2".repeat(32) };
  const firstScope = { viewId: "3".repeat(32), epoch: "4".repeat(32) };
  const secondScope = { ...firstScope, epoch: "5".repeat(32) };
  const calls: { command: string; args: Record<string, unknown> | undefined }[] = [];
  let scope = firstScope;
  const client = fixturePhoneClient(async (command, args) => {
    calls.push({ command, args });
    switch (command) {
      case "wifi_phone_inventory": return { rows: [{ ...target, provider: "codex", state: "running" }] };
      case "wifi_phone_attach": return { target, scope, cols: 80, rows: 24, readOnly: true };
      case "wifi_phone_request_control": return true;
      case "wifi_phone_read":
        assert.deepEqual(args, { connectionId: "1", scope });
        if (scope === firstScope) throw "view_retired";
        return { scope, controlGranted: false, chunks: [{ sequence: 1, bytes: [65] }] };
      case "wifi_phone_detach": throw "view_retired";
      default: throw new Error(command);
    }
  });
  const flow = createWifiPhoneFlow(status, () => {}, client, 1);
  const rendered: unknown[] = [];
  const terminal = {
    reset(attachment: WifiAttachment) { rendered.push(attachment.scope); },
    resize() {},
    async write(bytes: Uint8Array) { rendered.push(bytes); },
    dispose() { rendered.push("dispose"); },
  };

  await flow.firstPage();
  const page = flow.view.observer.page;
  const row = page?.rows[0];
  assert.ok(row);
  await flow.select(row);
  const first = flow.view.observer.attachment;
  assert.ok(first);
  await flow.requestControl(first, trustedGesture);
  assert.equal(flow.view.canType, true);
  const retired = flow.bindTerminal(first, terminal);
  assert.ok(retired);
  await retired.pull();

  assert.deepEqual(flow.view.status, status);
  assert.equal(flow.view.observer.page, page);
  assert.equal(flow.view.observer.attachment, null);
  assert.equal(flow.view.observer.issue, "runtime_unavailable");
  assert.equal(flow.view.control.phase, "read_only");
  assert.equal(flow.view.canType, false);
  assert.equal(flow.view.canReconnect, false);
  assert.deepEqual(rendered, [firstScope, "dispose"]);
  assert.deepEqual(calls.map(({ command }) => command), [
    "wifi_phone_inventory", "wifi_phone_attach", "wifi_phone_request_control", "wifi_phone_read",
  ]);

  scope = secondScope;
  await flow.select(row);
  assert.deepEqual(calls[calls.length - 1], { command: "wifi_phone_attach", args: { connectionId: "1", target } });
  const second = flow.view.observer.attachment;
  assert.ok(second);
  assert.equal(flow.view.observer.issue, null);
  assert.equal(flow.view.control.phase, "read_only");
  const current = flow.bindTerminal(second, terminal);
  assert.ok(current);
  await retired.pull();
  retired.dispose();
  await current.pull();
  assert.equal(flow.view.observer.attachment, second);
  assert.deepEqual(rendered, [firstScope, "dispose", secondScope, Uint8Array.of(65)]);

  await flow.detach();
  assert.deepEqual(flow.view.status, status);
  assert.equal(flow.view.observer.attachment, null);
  assert.equal(flow.view.observer.busy, false);
  assert.deepEqual(calls[calls.length - 1], {
    command: "wifi_phone_detach", args: { connectionId: "1", scope: secondScope },
  });
});

test("W4 Close View waits for overflow cleanup with a terminal read pending", async t => {
  for (const outcome of ["view_retired", "unavailable"] as const) {
    await t.test(outcome, async () => {
      const status = { state: "connected", connectionId: "1" } as const;
      const target = { sessionId: "1".repeat(32), runtimeId: "2".repeat(32) };
      const oldScope = { viewId: "3".repeat(32), epoch: "4".repeat(32) };
      const freshScope = { ...oldScope, epoch: "5".repeat(32) };
      const pendingRead = deferred();
      const pendingDetach = deferred();
      const calls: [string, unknown][] = [];
      let scope = oldScope;
      const client = fixturePhoneClient(async (command, args) => {
        calls.push([command, args]);
        switch (command) {
          case "wifi_phone_inventory": return { rows: [{ ...target, provider: "codex", state: "running" }] };
          case "wifi_phone_attach": return { target, scope, cols: 80, rows: 24, readOnly: true };
          case "wifi_phone_read": return pendingRead.promise;
          case "wifi_phone_detach": return pendingDetach.promise;
          case "wifi_phone_disconnect": return closed;
          default: assert.fail(command);
        }
      });
      const flow = createWifiPhoneFlow(status, () => {}, client, 1);
      await flow.firstPage();
      const row = flow.view.observer.page?.rows[0];
      assert.ok(row);
      await flow.select(row);
      const attachment = flow.view.observer.attachment;
      assert.ok(attachment);
      let disposed = 0;
      const terminal = flow.bindTerminal(attachment, {
        reset() {},
        resize() { assert.fail("retired terminal resized"); },
        async write() { assert.fail("retired terminal received output"); },
        dispose() { disposed += 1; },
      });
      assert.ok(terminal);
      const reading = terminal.pull();
      const closing = flow.detach();
      assert.equal(flow.view.observer.attachment, null);
      assert.equal(flow.view.observer.busy, true);
      assert.equal(disposed, 1);
      await flow.firstPage();
      await flow.select(row);
      assert.deepEqual(calls, [
        ["wifi_phone_inventory", { connectionId: "1" }],
        ["wifi_phone_attach", { connectionId: "1", target }],
        ["wifi_phone_read", { connectionId: "1", scope: oldScope }],
        ["wifi_phone_detach", { connectionId: "1", scope: oldScope }],
      ]);

      pendingDetach.reject(outcome);
      await closing;
      assert.equal(flow.view.observer.busy, false);
      if (outcome === "view_retired") {
        assert.deepEqual(flow.view.status, status);
        assert.equal(flow.view.observer.issue, null);
        scope = freshScope;
        await flow.firstPage();
        const freshRow = flow.view.observer.page?.rows[0];
        assert.ok(freshRow);
        await flow.select(freshRow);
        assert.deepEqual(calls.slice(4), [
          ["wifi_phone_inventory", { connectionId: "1" }],
          ["wifi_phone_attach", { connectionId: "1", target }],
        ]);
      } else {
        assert.deepEqual(flow.view.status, { state: "reconnect" });
        assert.deepEqual(calls.slice(4), [["wifi_phone_disconnect", { rendererEpoch: 1 }]]);
      }
      pendingRead.reject(outcome);
      await reading;
      assert.deepEqual(flow.view.observer.attachment, outcome === "view_retired"
        ? { target, scope: freshScope, cols: 80, rows: 24, readOnly: true }
        : null);
      assert.equal(disposed, 1);
      assert.equal(calls.length, outcome === "view_retired" ? 6 : 5);
    });
  }
});

test("W4 deliberate input rejects stale or untrusted actions", async () => {
  const hexId = (id: number) => id.toString(16).padStart(32, "0");
  const target = { sessionId: hexId(1), runtimeId: hexId(2) };
  const attached = { target, scope: { viewId: hexId(3), epoch: hexId(4) }, cols: 80, rows: 24, readOnly: true };
  const fresh = { ...attached, scope: { viewId: hexId(5), epoch: hexId(6) } };
  const calls: { command: string; args: Record<string, unknown> | undefined }[] = [];
  let grant = deferred();
  let receipt = deferred();
  let controlGranted = false;
  let outputRead = false;
  let pendingRead: ReturnType<typeof deferred> | undefined;
  const client = fixturePhoneClient(async (command, args) => {
    calls.push({ command, args });
    switch (command) {
      case "wifi_phone_reserve": return "2";
      case "wifi_phone_inventory": return { rows: [{ ...target, provider: "codex", state: "running" }] };
      case "wifi_phone_attach": return attached;
      case "wifi_phone_request_control": return grant.promise;
      case "wifi_phone_type": {
        const result = await receipt.promise;
        if (result === "busy") throw result;
        return result;
      }
      case "wifi_phone_release_control":
      case "wifi_phone_detach": return undefined;
      case "wifi_phone_read": {
        if (pendingRead) return pendingRead.promise;
        const chunks = outputRead ? [] : [{ sequence: 1, bytes: [27, 91, 54, 110] }];
        outputRead = true;
        return { scope: attached.scope, controlGranted, chunks };
      }
      case "wifi_phone_disconnect": return closed;
      case "wifi_phone_reconnect": return { connectionId: "2", attachment: fresh };
      default: throw new Error(command);
    }
  });
  const flow = createWifiPhoneFlow({ state: "connected", connectionId: "1" }, () => {}, client, 1);
  const view = () => flow.view;
  const trusted = { isTrusted: true };
  const text = (data: string, inputType = "insertText") => ({ ...trusted, data, inputType, isComposing: false });
  const actions = () => calls.filter(({ command }) =>
    ["wifi_phone_request_control", "wifi_phone_type", "wifi_phone_release_control"].includes(command));
  const lastAction = () => {
    const recorded = actions();
    return recorded[recorded.length - 1];
  };
  const sends = () => actions().filter(({ command }) => command === "wifi_phone_type");
  const acquire = async (attachment: WifiAttachment) => {
    grant = deferred();
    const request = flow.requestControl(attachment, trusted);
    grant.resolve(true);
    await request;
  };
  await flow.firstPage();
  const row = view().observer.page?.rows[0];
  assert.ok(row);
  await flow.select(row);
  const first = view().observer.attachment;
  assert.ok(first);
  assert.equal(view().control.phase, "read_only");
  await flow.typeText(first, text("a"));
  await flow.requestControl(first, { isTrusted: false });
  assert.equal(actions().length, 0);

  const denied = flow.requestControl(first, trusted);
  grant.resolve(false);
  await denied;
  assert.deepEqual(view().control, { phase: "read_only", notice: "denied" });
  grant = deferred();
  const taking = flow.requestControl(first, trusted);
  assert.equal(view().control.phase, "requesting");
  await flow.requestControl(first, trusted);
  await flow.typeText(first, text("a"));
  assert.equal(sends().length, 0);
  grant.resolve(true);
  await taking;
  assert.equal(view().control.phase, "held");

  for (const gesture of [
    { ...text("a"), isTrusted: false }, { ...text("a"), isComposing: true },
    text("a", "insertFromPaste"), text("a", "insertFromDrop"), text("a", "insertCompositionText"),
    text("a", "insertFromComposition"), text("a", "insertReplacementText"),
    text(""), text("ab"), text("\u001b"), text("\u0085"), text("\ud800"),
  ]) await flow.typeText(first, gesture);
  await flow.typeKey(first, "ArrowUp", { isTrusted: false });
  await flow.typeKey(first, "Ctrl+C", trusted);
  await flow.releaseControl(first, { isTrusted: false });
  assert.equal(sends().length, 0);
  assert.equal(view().control.phase, "held");

  assert.equal(view().canType, true);
  const accepted = flow.typeText(first, text("🙂"));
  assert.equal(view().control.phase, "sending");
  assert.equal(view().canType, false);
  await flow.typeText(first, text("b"));
  assert.deepEqual(sends(), [{
    command: "wifi_phone_type", args: { connectionId: "1", scope: first.scope, action: { kind: "scalar", value: "🙂" } },
  }]);
  receipt.resolve("accepted");
  await accepted;
  assert.equal(sends().length, 1);
  assert.equal(view().control.phase, "held");
  assert.equal(view().canType, true);
  assert.equal(view().inputReceipt, "accepted");

  receipt = deferred();
  const busy = flow.typeKey(first, "ArrowUp", trusted);
  receipt.resolve("busy");
  await busy;
  assert.equal(view().control.phase, "held");
  assert.equal(view().inputReceipt, "busy");
  assert.deepEqual(lastAction()?.args?.action, { kind: "key", value: "ArrowUp" });

  receipt = deferred();
  const rejected = flow.typeText(first, text("в"));
  receipt.resolve("rejected");
  await rejected;
  assert.equal(view().control.phase, "read_only");
  assert.equal(view().inputReceipt, "rejected");
  await flow.typeText(first, text("c"));
  assert.equal(sends().length, 3);

  await acquire(first);
  await flow.releaseControl(first, trusted);
  assert.deepEqual(lastAction(), {
    command: "wifi_phone_release_control", args: { connectionId: "1", scope: first.scope },
  });
  assert.equal(view().control.phase, "read_only");
  await acquire(first);
  receipt = deferred();
  const unknown = flow.typeText(first, text("d"));
  receipt.resolve("unknown");
  await unknown;
  assert.equal(view().control.phase, "read_only");
  assert.equal(view().inputReceipt, "unknown");
  assert.equal(sends().length, 4);

  await acquire(first);
  const rendered: Uint8Array[] = [];
  const terminal = flow.bindTerminal(first, {
    reset() {},
    resize() {},
    async write(bytes) { rendered.push(bytes); },
    dispose() {},
  });
  assert.ok(terminal);
  controlGranted = true;
  await terminal.pull();
  assert.deepEqual(rendered, [Uint8Array.of(27, 91, 54, 110)]);
  assert.equal(view().control.phase, "held");
  assert.equal(sends().length, 4);

  pendingRead = deferred();
  const lossRead = terminal.pull();
  receipt = deferred();
  const lost = flow.typeText(first, text("e"));
  pendingRead.resolve({ scope: first.scope, controlGranted: false, chunks: [] });
  await lossRead;
  assert.equal(view().control.phase, "read_only");
  assert.equal(view().inputReceipt, null);
  await flow.typeText(first, text("f"));
  receipt.resolve("accepted");
  await lost;
  assert.equal(view().control.phase, "read_only");
  assert.equal(view().inputReceipt, "accepted");
  assert.equal(sends().length, 5);

  await acquire(first);
  pendingRead = deferred();
  const staleRead = terminal.pull();
  await flow.releaseControl(first, trusted);
  await acquire(first);
  pendingRead.resolve({ scope: first.scope, controlGranted: false, chunks: [] });
  await staleRead;
  assert.deepEqual(view().control, { phase: "held", notice: null });

  receipt = deferred();
  const late = flow.typeText(first, text("g"));
  await flow.disconnect();
  assert.equal(view().inputReceipt, null);
  const count = actions().length;
  await flow.reconnect(addressA, trustedGesture, "visible");
  const current = view().observer.attachment;
  assert.ok(current);
  assert.deepEqual(current.scope, fresh.scope);
  await flow.requestControl(first, trusted);
  await flow.releaseControl(first, trusted);
  await flow.typeText(first, text("g"));
  await flow.typeText(current, text("h"));
  receipt.resolve("accepted");
  await late;
  assert.equal(actions().length, count);
  assert.equal(view().control.phase, "read_only");
  assert.equal(view().inputReceipt, "accepted");
  await acquire(current);
  assert.deepEqual(lastAction(), {
    command: "wifi_phone_request_control", args: { connectionId: "2", scope: fresh.scope },
  });
  assert.deepEqual(view().control, { phase: "held", notice: null });
});

test("W4 input receipt survives detach and disconnect, and idle grant loss stays read-only", async () => {
  const hexId = (id: number) => id.toString(16).padStart(32, "0");
  const target = { sessionId: hexId(1), runtimeId: hexId(2) };
  let nextViewId = 3;
  let nextConnectionId = 2;
  const attach = () => ({
    target, scope: { viewId: hexId(nextViewId++), epoch: hexId(nextViewId++) }, cols: 80, rows: 24, readOnly: true,
  });
  let inputResponse: unknown = "accepted";
  const sends: unknown[] = [];
  const client = fixturePhoneClient(async (command, args) => {
    switch (command) {
      case "wifi_phone_reserve": return String(nextConnectionId++);
      case "wifi_phone_inventory": return { rows: [{ ...target, provider: "codex", state: "running" }] };
      case "wifi_phone_attach": return attach();
      case "wifi_phone_request_control": return true;
      case "wifi_phone_read": return { scope: args?.scope, controlGranted: false, chunks: [] };
      case "wifi_phone_type":
        sends.push(args?.action);
        return inputResponse;
      case "wifi_phone_detach": return undefined;
      case "wifi_phone_disconnect": return closed;
      case "wifi_phone_reconnect": return { connectionId: args?.connectionId, attachment: attach() };
      default: throw new Error(command);
    }
  });
  const flow = createWifiPhoneFlow({ state: "connected", connectionId: "1" }, () => {}, client, 1);
  const view = () => flow.view;
  const trusted = { isTrusted: true };
  const inputMessage = () => wifiPhonePresentation(view()).inputMessage;
  const currentAttachment = () => {
    const attachment = view().observer.attachment;
    assert.ok(attachment);
    return attachment;
  };
  await flow.firstPage();
  const row = view().observer.page?.rows[0];
  assert.ok(row);
  await flow.select(row);
  const first = currentAttachment();
  const terminal = flow.bindTerminal(first, { reset() {}, resize() {}, async write() {}, dispose() {} });
  assert.ok(terminal);

  await flow.requestControl(first, trusted);
  await terminal.pull();
  assert.equal(view().control.phase, "read_only");
  assert.equal(inputMessage(), null);
  await flow.typeKey(first, "ArrowUp", trusted);
  assert.equal(sends.length, 0);

  await flow.requestControl(first, trusted);
  await flow.typeKey(first, "ArrowUp", trusted);
  assert.equal(inputMessage(), "Mac прийняв введення.");
  await terminal.pull();
  assert.equal(view().control.phase, "read_only");
  assert.equal(inputMessage(), "Mac прийняв введення.");
  await flow.requestControl(first, trusted);
  assert.equal(view().control.phase, "held");
  await flow.detach();
  assert.equal(view().observer.attachment, null);
  assert.equal(view().control.phase, "read_only");
  assert.equal(inputMessage(), "Mac прийняв введення.");

  await flow.select(row);
  const second = currentAttachment();
  assert.equal(view().control.phase, "read_only");
  await flow.typeKey(second, "ArrowDown", trusted);
  await flow.requestControl(second, trusted);
  assert.equal(view().control.phase, "held");
  assert.equal(sends.length, 1);
  await flow.typeKey(second, "ArrowDown", trusted);
  await flow.disconnect();
  assert.equal(view().control.phase, "read_only");
  assert.equal(inputMessage(), "Mac прийняв введення.");

  for (const receipt of ["accepted", "rejected", "unknown", null]) {
    await flow.reconnect(addressA, trustedGesture, "visible");
    const attachment = currentAttachment();
    assert.equal(view().control.phase, "read_only");
    await flow.typeKey(attachment, "ArrowLeft", trusted);
    await flow.requestControl(attachment, trusted);
    const pendingReceipt = deferred();
    inputResponse = pendingReceipt.promise;
    const input = flow.typeKey(attachment, "ArrowLeft", trusted);
    await flow.disconnect();
    assert.equal(view().control.phase, "read_only");
    assert.equal(inputMessage(), null);
    await flow.typeKey(attachment, "ArrowLeft", trusted);
    if (receipt === null) pendingReceipt.reject(new Error("Native response unavailable"));
    else pendingReceipt.resolve(receipt);
    await input;
    assert.equal(view().inputReceipt, receipt ?? "unknown");
    assert.equal(view().control.phase, "read_only");
  }
  assert.equal(sends.length, 6);

  await flow.reconnect(addressA, trustedGesture, "visible");
  const retiring = currentAttachment();
  await flow.requestControl(retiring, trusted);
  const lateReceipt = deferred();
  inputResponse = lateReceipt.promise;
  const late = flow.typeKey(retiring, "ArrowLeft", trusted);
  await flow.disconnect();
  await flow.reconnect(addressA, trustedGesture, "visible");
  const fresh = currentAttachment();
  await flow.requestControl(fresh, trusted);
  inputResponse = "accepted";
  assert.equal(await flow.typeKey(fresh, "ArrowRight", trusted), "accepted");
  lateReceipt.resolve("rejected");
  assert.equal(await late, "rejected");
  assert.equal(view().inputReceipt, "accepted");
  assert.equal(view().control.phase, "held");
  assert.equal(sends.length, 8);
});

test("W4 reconnect settles two input attempts independently while the current receipt is pending", async () => {
  const target = { sessionId: "1".repeat(32), runtimeId: "2".repeat(32) };
  const attachment = (id: string) => ({
    target, scope: { viewId: id.repeat(32), epoch: "5".repeat(32) }, cols: 80, rows: 24, readOnly: true,
  });
  const first = attachment("3");
  const second = attachment("4");
  const oldReceipt = deferred();
  const currentReceipt = deferred();
  const sends: (Record<string, unknown> | undefined)[] = [];
  const client = fixturePhoneClient(async (command, args) => {
    switch (command) {
      case "wifi_phone_reserve": return "2";
      case "wifi_phone_inventory": return { rows: [{ ...target, provider: "codex", state: "running" }] };
      case "wifi_phone_attach": return first;
      case "wifi_phone_request_control": return true;
      case "wifi_phone_disconnect": return closed;
      case "wifi_phone_reconnect": return { connectionId: "2", attachment: second };
      case "wifi_phone_type":
        sends.push(args);
        return args?.connectionId === "1" ? oldReceipt.promise : currentReceipt.promise;
      default: throw new Error(command);
    }
  });
  const trusted = { isTrusted: true };
  const flow = createWifiPhoneFlow({ state: "connected", connectionId: "1" }, () => {}, client, 1);
  await flow.firstPage();
  const row = flow.view.observer.page?.rows[0];
  assert.ok(row);
  await flow.select(row);
  const oldView = flow.view.observer.attachment;
  assert.ok(oldView);
  await flow.requestControl(oldView, trusted);
  const older = flow.typeKey(oldView, "ArrowLeft", trusted);
  await flow.disconnect();
  await flow.reconnect(addressA, trustedGesture, "visible");
  const currentView = flow.view.observer.attachment;
  assert.ok(currentView);
  await flow.requestControl(currentView, trusted);
  const newer = flow.typeKey(currentView, "ArrowRight", trusted);
  oldReceipt.resolve("rejected");
  assert.equal(await older, "rejected");
  assert.equal(flow.view.control.phase, "sending");
  assert.equal(flow.view.inputReceipt, null);
  currentReceipt.resolve("accepted");
  assert.equal(await newer, "accepted");
  assert.equal(flow.view.control.phase, "held");
  assert.equal(flow.view.inputReceipt, "accepted");
  assert.deepEqual(sends, [
    { connectionId: "1", scope: first.scope, action: { kind: "key", value: "ArrowLeft" } },
    { connectionId: "2", scope: second.scope, action: { kind: "key", value: "ArrowRight" } },
  ]);
});

test("W4 observer grid is applied in order without replacing the View or invoking resize", async () => {
  const target = { sessionId: "1".repeat(32), runtimeId: "2".repeat(32) };
  const scope = { viewId: "3".repeat(32), epoch: "4".repeat(32) };
  const calls: string[] = [];
  let batch: unknown = {
    scope, controlGranted: false, chunks: [
      { sequence: 1, bytes: [65] },
      { sequence: 2, geometry: { cols: 90, rows: 27 } },
      { sequence: 3, bytes: [66] },
    ],
  };
  const client = fixturePhoneClient(async command => {
    calls.push(command);
    switch (command) {
      case "wifi_phone_inventory": return { rows: [{ ...target, provider: "codex", state: "running" }] };
      case "wifi_phone_attach": return { target, scope, cols: 80, rows: 24, readOnly: true };
      case "wifi_phone_read": return batch;
      case "wifi_phone_detach": return undefined;
      default: throw new Error(command);
    }
  });
  const flow = createWifiPhoneFlow({ state: "connected", connectionId: "1" }, () => {}, client, 1);
  await flow.firstPage();
  const row = flow.view.observer.page?.rows[0];
  assert.ok(row);
  await flow.select(row);
  const attachment = flow.view.observer.attachment;
  assert.ok(attachment);
  const rendered: unknown[] = [];
  const started = deferred();
  const finish = deferred();
  const terminal = flow.bindTerminal(attachment, {
    reset() { rendered.push("reset"); },
    resize(cols, rows) { rendered.push([cols, rows]); },
    async write(bytes) {
      rendered.push(bytes.length === 1 ? bytes[0] : [...bytes]);
      if (bytes[0] === 65) {
        started.resolve(undefined);
        await finish.promise;
      }
    },
    dispose() { rendered.push("dispose"); },
  });
  assert.ok(terminal);
  const read = terminal.pull();
  await started.promise;
  assert.deepEqual(rendered, ["reset", 65]);
  finish.resolve(undefined);
  await read;
  assert.deepEqual(rendered, ["reset", 65, [0x18, 0x1b, 0x63], [90, 27], 66]);
  assert.equal(flow.view.observer.attachment, attachment);
  assert.deepEqual(attachment.scope, scope);
  assert.deepEqual(attachment.target, target);
  assert.equal(flow.view.control.phase, "read_only");

  for (const chunk of [
    { sequence: 4, geometry: { cols: 501, rows: 27 } },
    { sequence: 4, geometry: { cols: 91, rows: 27 }, bytes: [1] },
  ]) {
    batch = { scope, controlGranted: false, chunks: [chunk] };
    await assert.rejects(client.read("1", scope), /Invalid Wi-Fi observer grid/);
  }
  batch = {
    scope: { ...scope, epoch: "5".repeat(32) }, controlGranted: false,
    chunks: [{ sequence: 4, geometry: { cols: 91, rows: 27 } }],
  };
  await terminal.pull();
  assert.deepEqual(rendered, ["reset", 65, [0x18, 0x1b, 0x63], [90, 27], 66, "dispose"]);
  assert.equal(flow.view.observer.attachment, null);
  assert.deepEqual(calls, [
    "wifi_phone_inventory", "wifi_phone_attach", "wifi_phone_read", "wifi_phone_read", "wifi_phone_read",
    "wifi_phone_read", "wifi_phone_detach",
  ]);
});

test("W4 late input receipt resolves after detach without restoring control or replaying input", async () => {
  const target = { sessionId: "1".repeat(32), runtimeId: "2".repeat(32) };
  const sends: unknown[] = [];
  let nextView = 3;
  let pending = deferred();
  const client = fixturePhoneClient(async (command, args) => {
    switch (command) {
      case "wifi_phone_inventory": return { rows: [{ ...target, provider: "codex", state: "running" }] };
      case "wifi_phone_attach": return {
        target, scope: { viewId: String(nextView++).repeat(32), epoch: "a".repeat(32) },
        cols: 80, rows: 24, readOnly: true,
      };
      case "wifi_phone_request_control": return true;
      case "wifi_phone_type":
        sends.push(args?.action);
        return pending.promise;
      case "wifi_phone_detach": return undefined;
      default: throw new Error(command);
    }
  });
  const flow = createWifiPhoneFlow({ state: "connected", connectionId: "1" }, () => {}, client, 1);
  const trusted = { isTrusted: true };
  await flow.firstPage();
  const row = flow.view.observer.page?.rows[0];
  assert.ok(row);
  for (const receipt of ["accepted", "rejected", "unknown"]) {
    pending = deferred();
    await flow.select(row);
    const attachment = flow.view.observer.attachment;
    assert.ok(attachment);
    await flow.requestControl(attachment, trusted);
    const input = flow.typeKey(attachment, "ArrowUp", trusted);
    await flow.detach();
    assert.equal(flow.view.inputReceipt, null);
    await flow.typeKey(attachment, "ArrowUp", trusted);
    pending.resolve(receipt);
    await input;
    assert.equal(flow.view.inputReceipt, receipt);
    assert.equal(flow.view.observer.attachment, null);
    assert.equal(flow.view.control.phase, "read_only");
  }
  assert.deepEqual(sends, Array.from({ length: 3 }, () => ({ kind: "key", value: "ArrowUp" })));
});

test("remembered Runtime Attach refusal settles against the reserved connection status", async t => {
  const target = { sessionId: "1".repeat(32), runtimeId: "2".repeat(32) };
  const nextTarget = { ...target, runtimeId: "3".repeat(32) };
  const original = { target, scope: { viewId: "4".repeat(32), epoch: "5".repeat(32) }, cols: 80, rows: 24, readOnly: true };
  const fresh = { ...original, target: nextTarget, scope: { viewId: "6".repeat(32), epoch: "7".repeat(32) } };
  const connected = { state: "connected", connectionId: "2" } as const;
  const cases = [
    { name: "review hold", error: "pending_review", status: connected, issue: "pending_review" },
    { name: "Runtime unavailable", error: "unavailable", status: connected, issue: "runtime_unavailable" },
    { name: "Attach busy", error: "busy", status: connected, issue: "runtime_unavailable" },
    { name: "transport loss", error: "unavailable", status: { state: "reconnect" }, retired: "reconnect" },
    { name: "different connection", error: "pending_review", status: { ...connected, connectionId: "3" }, retired: "status_unavailable" },
    { name: "untyped failure", error: new Error("bridge failed"), status: connected, retired: "status_unavailable" },
  ] as const;

  for (const scenario of cases) {
    await t.test(scenario.name, async () => {
      const calls: [string, unknown][] = [];
      const client = fixturePhoneClient(async (command, args) => {
        calls.push([command, args]);
        switch (command) {
          case "wifi_phone_reserve": return "2";
          case "wifi_phone_inventory": {
            const listed = args?.connectionId === "1" ? target : nextTarget;
            return { rows: [{ ...listed, provider: "codex", state: "running" }] };
          }
          case "wifi_phone_attach": return args?.connectionId === "1" ? original : fresh;
          case "wifi_phone_disconnect": return closed;
          case "wifi_phone_reconnect": throw scenario.error;
          case "wifi_phone_status": return scenario.status;
          default: assert.fail(command);
        }
      });
      const flow = createWifiPhoneFlow({ state: "connected", connectionId: "1" }, () => {}, client, 1);
      const view = () => flow.view;
      await flow.firstPage();
      const row = view().observer.page?.rows[0];
      assert.ok(row);
      await flow.select(row);
      assert.deepEqual(view().observer.attachment, original);
      await flow.disconnect();
      calls.length = 0;

      await flow.reconnect(addressA, trustedGesture, "visible");

      const reconnectCalls = [
        ["wifi_phone_reserve", { rendererEpoch: 2 }],
        ["wifi_phone_reconnect", { request: { endpoint: addressA }, connectionId: "2", rendererEpoch: 2, target }],
        ["wifi_phone_status", { connectionId: "2" }],
      ];
      assert.equal(view().action, null);
      assert.equal(view().observer.busy, false);
      assert.equal(view().observer.page, null);
      assert.equal(view().observer.attachment, null);
      assert.equal(view().control.phase, "read_only");
      if ("retired" in scenario) {
        assert.deepEqual(view().status, { state: scenario.retired });
        assert.equal(view().observer.issue, "runtime_unavailable");
        assert.equal(view().canReconnect, true);
        await flow.firstPage();
        assert.deepEqual(calls, [...reconnectCalls, ["wifi_phone_disconnect", { rendererEpoch: 2 }]]);
        return;
      }

      assert.deepEqual(view().status, connected);
      assert.equal(view().observer.issue, scenario.issue);
      assert.equal(view().canReconnect, false);
      assert.equal(wifiPhonePresentation(view()).canDisconnect, true);
      assert.deepEqual(calls, reconnectCalls);

      await flow.firstPage();
      const nextRow = view().observer.page?.rows[0];
      assert.ok(nextRow);
      assert.equal(view().observer.issue, null);
      await flow.select(nextRow);
      assert.deepEqual(view().status, connected);
      assert.deepEqual(view().observer.attachment, fresh);
      assert.deepEqual(calls, [
        ...reconnectCalls,
        ["wifi_phone_inventory", { connectionId: "2" }],
        ["wifi_phone_attach", { connectionId: "2", target: nextTarget }],
      ]);
    });
  }
});

test("W4 renderer loss retires only its connection and preserves its input receipt", async t => {
  const target = { sessionId: "1".repeat(32), runtimeId: "2".repeat(32) };
  const attachment = (id: string) => ({
    target, scope: { viewId: id.repeat(32), epoch: id.repeat(32) }, cols: 80, rows: 24, readOnly: true,
  });
  for (const loss of ["hidden", "bridge failure", "invalid status", "different epoch"] as const) {
    await t.test(loss, async () => {
      const oldStatus = deferred();
      const oldReceipt = deferred();
      const freshReceipt = deferred();
      const retirement = deferred();
      const calls: [string, unknown][] = [];
      let nativeId: string | null = "1";
      const client = fixturePhoneClient(async (command, args) => {
        calls.push([command, args]);
        const id = args?.connectionId;
        switch (command) {
          case "wifi_phone_status":
            if (id === undefined) return closed;
            if (id === "1") return oldStatus.promise;
            return { state: "connected", connectionId: nativeId };
          case "wifi_phone_reserve": return "2";
          case "wifi_phone_connect":
            assert.equal(id, "2");
            nativeId = "2";
            return { state: "connected", connectionId: id };
          case "wifi_phone_disconnect":
            assert.deepEqual(args, { rendererEpoch: 1 });
            await retirement.promise;
            if (nativeId === "1") nativeId = null;
            return closed;
          case "wifi_phone_inventory":
            assert.equal(id, nativeId);
            return { rows: [{ ...target, provider: "codex", state: "running" }] };
          case "wifi_phone_attach":
            assert.equal(id, nativeId);
            assert.ok(typeof id === "string");
            return attachment(id);
          case "wifi_phone_read":
            assert.deepEqual(args, { connectionId: "2", scope: attachment("2").scope });
            return { scope: args?.scope, controlGranted: false, chunks: [{ sequence: 1, bytes: [27, 91, 72, 65] }] };
          case "wifi_phone_request_control":
            assert.equal(id, nativeId);
            return true;
          case "wifi_phone_type":
            return id === "1" ? oldReceipt.promise : freshReceipt.promise;
          default: assert.fail(command);
        }
      });
      const old = createWifiPhoneFlow({ state: "connected", connectionId: "1" }, () => {}, client, 1);
      async function select(flow: typeof old) {
        await flow.firstPage();
        const row = flow.view.observer.page?.rows[0];
        assert.ok(row);
        await flow.select(row);
        const attached = flow.view.observer.attachment;
        assert.ok(attached);
        return attached;
      }

      const original = await select(old);
      await old.requestControl(original, trustedGesture);
      const input = old.typeKey(original, "Enter", trustedGesture);
      const polling = old.refresh();
      let hiding: Promise<void> | undefined;
      switch (loss) {
        case "hidden": hiding = old.setRendererActive(false); break;
        case "bridge failure": oldStatus.reject(new Error("bridge closed")); break;
        case "invalid status": oldStatus.resolve({ state: "connected" }); break;
        case "different epoch": oldStatus.resolve({ state: "connected", connectionId: "2" }); break;
      }
      await new Promise<void>(resolve => setImmediate(resolve));
      assert.ok(calls.some(([command]) => command === "wifi_phone_disconnect"));
      assert.equal(old.view.observer.attachment, null);
      assert.equal(old.view.control.phase, "read_only");
      await old.refresh();
      await old.requestControl(original, trustedGesture);
      await old.typeKey(original, "ArrowUp", trustedGesture);
      await old.detach();

      const successorStatus = await client.probe();
      assert.deepEqual(successorStatus, closed);
      assert.ok(successorStatus);
      const successor = createWifiPhoneFlow(successorStatus, () => {}, client);
      const successorView = () => successor.view;
      await successor.connect(addressA, trustedSubmit, trustedConnectClick, "visible");
      const fresh = await select(successor);
      assert.deepEqual(fresh.target, original.target);
      assert.notDeepEqual(fresh.scope, original.scope);
      const rendered: unknown[] = [];
      const terminal = successor.bindTerminal(fresh, {
        reset(view) { rendered.push(view); },
        resize() { assert.fail("Unexpected resize"); },
        async write(bytes) { rendered.push([...bytes]); },
        dispose() { assert.fail("Unexpected disposal"); },
      });
      assert.ok(terminal);
      await terminal.pull();
      assert.deepEqual(rendered, [fresh, [27, 91, 72, 65]]);
      await successor.requestControl(fresh, trustedGesture);
      assert.equal(successorView().control.phase, "held");
      const freshInput = successor.typeKey(fresh, "ArrowRight", trustedGesture);

      if (loss === "hidden") oldStatus.resolve({ state: "connected", connectionId: "2" });
      retirement.resolve(undefined);
      await Promise.all([hiding, polling]);
      if (loss === "hidden") {
        freshReceipt.resolve("rejected");
        assert.equal(await freshInput, "rejected");
        assert.equal(old.view.inputReceipt, null);
      }
      oldReceipt.resolve("accepted");
      assert.equal(await input, "accepted");
      assert.equal(old.view.inputReceipt, "accepted");
      assert.equal(old.view.control.phase, "read_only");
      assert.equal(old.view.status.state, loss === "hidden" ? "disconnected" : "status_unavailable");
      if (loss !== "hidden") {
        assert.equal(successorView().inputReceipt, null);
        assert.equal(successorView().control.phase, "sending");
        freshReceipt.resolve("rejected");
        assert.equal(await freshInput, "rejected");
      }
      await successor.refresh();
      assert.equal(nativeId, "2");
      assert.equal(successorView().observer.attachment, fresh);
      assert.equal(successorView().inputReceipt, "rejected");
      assert.equal(successorView().control.phase, "read_only");
      assert.deepEqual(calls.filter(([command]) => command === "wifi_phone_type"), [
        ["wifi_phone_type", { connectionId: "1", scope: original.scope, action: { kind: "key", value: "Enter" } }],
        ["wifi_phone_type", { connectionId: "2", scope: fresh.scope, action: { kind: "key", value: "ArrowRight" } }],
      ]);
      assert.deepEqual(calls.filter(([command]) => command === "wifi_phone_disconnect"), [
        ["wifi_phone_disconnect", { rendererEpoch: 1 }],
      ]);
    });
  }
});

test("W4 renderer loss fences delayed Reserve and Start before successor Start", async t => {
  for (const delayed of ["Reserve admission", "Reserve reply", "Start admission"] as const) {
    await t.test(delayed, async () => {
      const oldCommand = deferred();
      const resumeOld = deferred();
      const successorReserved = deferred();
      const successorReply = deferred();
      const retirement = deferred();
      const commands: [string, unknown][] = [];
      const startedRenderers: number[] = [];
      let issued = 0;
      let latest = 0;
      let reserved = 0;
      let oldAdmitted = false;
      const client = createWifiPhoneClient(async (command, args) => {
        commands.push([command, args]);
        if (command === "wifi_phone_begin_renderer") return ++issued;
        const renderer = args?.rendererEpoch;
        assert.ok(typeof renderer === "number");
        switch (command) {
          case "wifi_phone_reserve":
            if (renderer === 1 && delayed === "Reserve admission") {
              oldCommand.resolve(undefined);
              await resumeOld.promise;
            }
            if (renderer <= latest) throw "stale_attempt";
            latest = reserved = renderer;
            if (renderer === 1) {
              oldAdmitted = true;
              if (delayed === "Reserve reply") {
                oldCommand.resolve(undefined);
                await resumeOld.promise;
              }
            } else {
              successorReserved.resolve(undefined);
              await successorReply.promise;
            }
            return String(renderer);
          case "wifi_phone_connect":
            if (renderer === 1 && delayed === "Start admission") {
              oldCommand.resolve(undefined);
              await resumeOld.promise;
            }
            if (renderer !== reserved) throw "stale_attempt";
            assert.equal(args?.connectionId, String(reserved));
            startedRenderers.push(renderer);
            reserved = 0;
            return { state: "connected", connectionId: args?.connectionId };
          case "wifi_phone_disconnect":
            await retirement.promise;
            latest = Math.max(latest, renderer);
            if (reserved <= renderer) reserved = 0;
            return closed;
          default: assert.fail(command);
        }
      });

      const old = createWifiPhoneFlow(closed, ({ status }) => {
        if (status.state === "disconnected") {
          assert.deepEqual(commands[commands.length - 1], ["wifi_phone_disconnect", { rendererEpoch: 1 }]);
        }
      }, client);
      const starting = old.connect(addressA, trustedSubmit, trustedConnectClick, "visible");
      await oldCommand.promise;
      const hiding = old.setRendererActive(false);
      assert.deepEqual(old.view.status, closed);

      const successor = createWifiPhoneFlow(closed, () => {}, client);
      const next = successor.connect(addressB, trustedSubmit, trustedConnectClick, "visible");
      await successorReserved.promise;
      resumeOld.resolve(undefined);
      await starting;
      assert.equal(oldAdmitted, delayed !== "Reserve admission");
      assert.deepEqual(old.view.status, closed);
      assert.equal(reserved, 2);
      assert.deepEqual(startedRenderers, []);
      retirement.resolve(undefined);
      await hiding;
      assert.equal(reserved, 2);
      successorReply.resolve(undefined);
      await next;

      assert.deepEqual(successor.view.status, { state: "connected", connectionId: "2" });
      assert.deepEqual(startedRenderers, [2]);
      assert.deepEqual(commands, [
        ["wifi_phone_begin_renderer", undefined],
        ["wifi_phone_reserve", { rendererEpoch: 1 }],
        ...(delayed === "Start admission" ? [
          ["wifi_phone_connect", { connectionId: "1", rendererEpoch: 1, request: { endpoint: addressA } }],
        ] : []),
        ["wifi_phone_disconnect", { rendererEpoch: 1 }],
        ["wifi_phone_begin_renderer", undefined],
        ["wifi_phone_reserve", { rendererEpoch: 2 }],
        ["wifi_phone_connect", { connectionId: "2", rendererEpoch: 2, request: { endpoint: addressB } }],
      ]);
    });
  }
});

test("W4 renderer loss before epoch issuance cannot send Reserve after the reply", async () => {
  const issued = deferred();
  const calls: string[] = [];
  const client = createWifiPhoneClient(async command => {
    calls.push(command);
    return issued.promise;
  });
  const flow = createWifiPhoneFlow(closed, () => {}, client);
  const connecting = flow.connect(addressA, trustedSubmit, trustedConnectClick, "visible");
  await flow.setRendererActive(false);
  issued.resolve(1);
  await connecting;
  assert.deepEqual(flow.view.status, closed);
  assert.deepEqual(calls, ["wifi_phone_begin_renderer"]);
});

test("W4 a failed status poll retires the epoch while a bridge action is pending", async t => {
  for (const action of ["connect", "confirm"] as const) {
    await t.test(action, async () => {
      const started = deferred();
      const reply = deferred();
      const retired: unknown[] = [];
      let reservations = 0;
      const client = fixturePhoneClient(async (command, args) => {
        switch (command) {
          case "wifi_phone_reserve": return String(++reservations);
          case "wifi_phone_connect":
            if (args?.connectionId === "2") return attemptB;
            if (action === "confirm") return attemptA;
            started.resolve(undefined);
            return reply.promise;
          case "wifi_phone_confirm_fingerprint":
            started.resolve(undefined);
            return reply.promise;
          case "wifi_phone_status":
            assert.deepEqual(args, { connectionId: "1" });
            throw new Error("bridge closed");
          case "wifi_phone_disconnect":
            retired.push(args);
            return closed;
          default: assert.fail(command);
        }
      });
      const flow = createWifiPhoneFlow(closed, () => {}, client);
      const connecting = flow.connect(addressA, trustedSubmit, trustedConnectClick, "visible");
      if (action === "confirm") await connecting;
      const pending = action === "connect" ? connecting :
        flow.confirmationHandler(attemptA.attempt_id, fingerprintA)(trustedGesture, "visible");
      await started.promise;
      assert.equal(flow.view.action, action);

      await flow.refresh();
      assert.deepEqual(flow.view.status, { state: "status_unavailable" });
      assert.equal(flow.view.action, null);
      assert.deepEqual(retired, [{ rendererEpoch: 2 }]);

      await flow.connect(addressB, trustedSubmit, trustedConnectClick, "visible");
      reply.resolve(action === "connect" ? { state: "connected", connectionId: "1" } :
        { state: "awaiting_mac_approval", fingerprint: fingerprintA });
      await pending;
      assert.deepEqual(flow.view.status, attemptB);
      assert.deepEqual(retired, [{ rendererEpoch: 2 }]);
    });
  }
});

test("W4 owner commands carry the live peer handle, fingerprint and paired device", async () => {
  const handle = "073d81f7-5658-45e8-a3f1-065f8be389da";
  const device = "c6096398-53b5-48a5-b1cd-c99b993d3f72";
  const selection = { interface: "en0", index: 7, address: "192.168.1.12" };
  const listener = { candidates: [selection], endpoint: addressA, issue: null };
  let reply: unknown = {
    ...listener, pairing_handle: handle, pairing_fingerprint: fingerprintA, pairing_phone_confirmed: false,
  };
  const requests: unknown[] = [];
  const client = createWifiOwnerClient(async (command, args) => {
    assert.equal(command, "wifi_owner_listener");
    requests.push(args?.request);
    return reply;
  });

  const pending = await client({ op: "status" });
  assert.deepEqual(pending.pending, { handle, fingerprint: fingerprintA, phoneConfirmed: false });
  await client({ op: "enable", selection });
  await client({ op: "approve", handle, fingerprint: fingerprintA });
  await client({ op: "deny", handle, fingerprint: fingerprintA });
  reply = { ...listener, paired_phone: device, pairing_phone_confirmed: false };
  assert.deepEqual(await client({ op: "revoke", device_id: device }), {
    ...listener, pairedPhone: device, pairingUnconfirmed: false, pending: null,
  });
  assert.deepEqual(requests, [
    { op: "status" }, { op: "enable", selection }, { op: "approve", handle, fingerprint: fingerprintA },
    { op: "deny", handle, fingerprint: fingerprintA }, { op: "revoke", device_id: device },
  ]);
  reply = { ...listener, pairing_handle: handle, pairing_phone_confirmed: true };
  await assert.rejects(client({ op: "status" }), /Invalid Wi-Fi owner status/);
});
