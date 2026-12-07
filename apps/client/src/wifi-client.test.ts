import assert from "node:assert/strict";
import test from "node:test";
import { createWifiOwnerClient, createWifiPhoneClient, createWifiPhoneFlow, wifiPhonePresentation } from "./wifi-client.ts";
import type { WifiInvoke } from "./wifi-client.ts";

const addressA = "192.168.1.12:7332";
const addressB = "192.168.1.13:7332";
const fingerprintA = "1234-5678-abcd-ef01";
const fingerprintB = "4321-8765-dcba-10fe";
const attemptA = { state: "pairing_pending", attempt_id: "1", fingerprint: fingerprintA } as const;
const attemptB = { state: "pairing_pending", attempt_id: "2", fingerprint: fingerprintB } as const;
const waitingB = { state: "awaiting_mac_approval", fingerprint: fingerprintB } as const;
const closed = { state: "disconnected" } as const;

function deferred() {
  let resolve!: (value: unknown) => void;
  const promise = new Promise<unknown>(settle => { resolve = settle; });
  return { promise, resolve };
}

test("W4 pairing keeps attempts and approval scoped", async () => {
  const calls: { command: string; args: Record<string, unknown> | undefined }[] = [];
  const lateStatusA = deferred();
  const confirmResponseB = deferred();
  let nextAttempt: typeof attemptA | typeof attemptB = attemptA;
  const native: WifiInvoke = async (command, args) => {
    calls.push({ command, args });
    switch (command) {
      case "wifi_phone_connect": return nextAttempt;
      case "wifi_phone_disconnect": return closed;
      case "wifi_phone_status": return lateStatusA.promise;
      case "wifi_phone_confirm_fingerprint":
        assert.deepEqual(args, { attemptId: attemptB.attempt_id });
        return confirmResponseB.promise;
      default: throw new Error(command);
    }
  };
  const flow = createWifiPhoneFlow(closed, () => {}, createWifiPhoneClient(native));
  const confirmations = () => calls.filter(({ command }) => command === "wifi_phone_confirm_fingerprint");

  await flow.connect(addressA);
  const confirmA = flow.confirmationHandler(attemptA.attempt_id, attemptA.fingerprint);
  const refreshA = flow.refresh();
  assert.deepEqual(calls, [
    { command: "wifi_phone_connect", args: { request: { endpoint: addressA } } },
    { command: "wifi_phone_status", args: undefined },
  ]);
  assert.equal(confirmations().length, 0);

  await flow.disconnect();
  nextAttempt = attemptB;
  await flow.connect(addressB);
  assert.deepEqual(flow.view.status, attemptB);
  const confirmB = flow.confirmationHandler(attemptB.attempt_id, attemptB.fingerprint);
  await confirmA();
  assert.equal(confirmations().length, 0);

  const firstB = confirmB();
  const secondB = confirmB();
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
});

test("W4 pairing renders approval, ended attempts, permission advice and manual retry", async () => {
  const calls: { command: string; args: Record<string, unknown> | undefined }[] = [];
  let status: unknown = closed;
  const client = createWifiPhoneClient(async (command, args) => {
    calls.push({ command, args });
    return status;
  });
  const initial = await client.probe();
  assert.deepEqual(initial, closed);
  assert.deepEqual(calls, [{ command: "wifi_phone_status", args: undefined }]);
  assert.equal(await createWifiPhoneClient(async () => { throw "Command wifi_phone_status not found"; }).probe(), null);
  assert.equal(await createWifiPhoneClient(async () => ({ state: "pairing_pending", fingerprint: fingerprintB })).probe(), null);

  const flow = createWifiPhoneFlow(initial, () => {}, client);
  status = attemptB;
  await flow.connect(addressB);
  assert.match(wifiPhonePresentation(flow.view).message, /Звірте відбиток/);
  status = waitingB;
  await flow.confirmationHandler(attemptB.attempt_id, attemptB.fingerprint)();
  status = { state: "reconnect" };
  await flow.refresh();
  assert.equal(flow.view.status.state, "pairing_ended");
  assert.match(wifiPhonePresentation(flow.view).message, /відхилено або перервано/);
  assert.equal(wifiPhonePresentation(flow.view).connectLabel, "Повторити підключення");

  status = { state: "unreachable", advice: "Check Local Network and retry." };
  await flow.connect(addressA);
  assert.match(wifiPhonePresentation(flow.view).message, /Локальна мережа/);
  assert.equal(wifiPhonePresentation(flow.view).connectLabel, "Повторити підключення");

  status = { state: "host_pin_changed" };
  await flow.connect(addressB);
  assert.equal(wifiPhonePresentation(flow.view).canRepair, true);
  assert.equal("fingerprint" in flow.view.status, false);
  status = attemptB;
  await flow.connect(addressB, "repair");
  status = waitingB;
  await flow.confirmationHandler(attemptB.attempt_id, attemptB.fingerprint)();
  status = { state: "saving_host_pin" };
  await flow.refresh();
  assert.equal(flow.view.status.state, "saving_host_pin");
  status = { state: "connected" };
  await flow.refresh();
  assert.match(wifiPhonePresentation(flow.view).message, /Пару підтверджено/);
  assert.equal(wifiPhonePresentation(flow.view).runtimeAccess, "pending_review");
  status = closed;
  await flow.disconnect();
  assert.deepEqual(flow.view.status, closed);
  assert.deepEqual(calls.filter(({ command }) => command === "wifi_phone_connect" || command === "wifi_phone_repair"), [
    { command: "wifi_phone_connect", args: { request: { endpoint: addressB } } },
    { command: "wifi_phone_connect", args: { request: { endpoint: addressA } } },
    { command: "wifi_phone_connect", args: { request: { endpoint: addressB } } },
    { command: "wifi_phone_repair", args: { request: { endpoint: addressB } } },
  ]);
});

test("W4 pairing drops a late confirmation reply after disconnect", async () => {
  const response = deferred();
  let nextAttempt: typeof attemptA | typeof attemptB = attemptA;
  const client = createWifiPhoneClient(async command => {
    switch (command) {
      case "wifi_phone_connect": return nextAttempt;
      case "wifi_phone_disconnect": return closed;
      case "wifi_phone_confirm_fingerprint": return response.promise;
      default: throw new Error(command);
    }
  });
  const flow = createWifiPhoneFlow(closed, () => {}, client);
  await flow.connect(addressA);
  const confirmingA = flow.confirmationHandler(attemptA.attempt_id, attemptA.fingerprint)();
  await flow.disconnect();
  nextAttempt = attemptB;
  await flow.connect(addressB);
  response.resolve({ state: "awaiting_mac_approval", fingerprint: fingerprintA });
  await confirmingA;
  assert.deepEqual(flow.view.status, attemptB);
  assert.equal(wifiPhonePresentation(flow.view).runtimeAccess, "pending_review");
});

test("W4 pairing rejects confirmation for a superseded fingerprint", async () => {
  const calls: string[] = [];
  const client = createWifiPhoneClient(async command => {
    calls.push(command);
    return { ...attemptB, fingerprint: fingerprintA };
  });
  const flow = createWifiPhoneFlow(attemptB, () => {}, client);
  const confirmDisplayed = flow.confirmationHandler(attemptB.attempt_id, attemptB.fingerprint);

  await flow.refresh();
  assert.deepEqual(flow.view.status, { ...attemptB, fingerprint: fingerprintA });
  await confirmDisplayed();

  assert.deepEqual(calls, ["wifi_phone_status"]);
  assert.equal(wifiPhonePresentation(flow.view).runtimeAccess, "pending_review");
});

test("W4 pairing validates the private Mac endpoint before connecting", async () => {
  const endpoints: unknown[] = [];
  const client = createWifiPhoneClient(async (command, args) => {
    assert.equal(command, "wifi_phone_connect");
    endpoints.push(args?.request);
    return closed;
  });
  const flow = createWifiPhoneFlow(closed, () => {}, client);

  for (const endpoint of ["172.15.0.1:7332", "172.32.0.1:7332", "127.0.0.1:7332", "192.168.01.12:7332", "10.0.0.1:65536"]) {
    await flow.connect(endpoint);
    assert.equal(flow.view.status.state, "invalid_endpoint");
    assert.equal(wifiPhonePresentation(flow.view).canConnect, true);
  }
  assert.deepEqual(endpoints, []);

  for (const endpoint of ["10.0.0.1:1", "172.16.0.1:7332", "172.31.0.1:65535", addressB]) {
    await flow.connect(endpoint);
    assert.deepEqual(endpoints[endpoints.length - 1], { endpoint });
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
    ...listener, pairedPhone: device, pending: null,
  });
  assert.deepEqual(requests, [
    { op: "status" }, { op: "enable", selection }, { op: "approve", handle, fingerprint: fingerprintA },
    { op: "deny", handle, fingerprint: fingerprintA }, { op: "revoke", device_id: device },
  ]);
  reply = { ...listener, pairing_handle: handle, pairing_phone_confirmed: true };
  await assert.rejects(client({ op: "status" }), /Invalid Wi-Fi owner status/);
});
