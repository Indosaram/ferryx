import { nativeProbeRoute } from "../../../../packages/remote-core/src/nativeDirectRoute";
import type { TunnelCarrier, TunnelCarrierEvents } from "../../../../packages/remote-core/src/tunnel";

import { FerryxCoreError } from "./core";
import { dataChannelCarrier } from "../../../../packages/remote-core/src/webrtcCarrier";
import { byteCarrier, nativeDirectProbe, tunnelCryptoPort } from "./remoteCore";

function fakeCarrier() {
  let events: TunnelCarrierEvents | undefined;
  const sent: Uint8Array[] = [];
  const carrier: TunnelCarrier & { closes: number } = {
    closes: 0,
    listen: (next) => void (events = next),
    send: (frame) => void sent.push(frame),
    close: () => void (carrier.closes += 1),
  };
  return { carrier, sent, events: () => events! };
}

type Channel = Parameters<typeof dataChannelCarrier>[0];

test("a carrier holds sends until it is open and hands messages over in order", async () => {
  const { carrier, sent, events } = fakeCarrier();
  const bytes = byteCarrier(carrier);
  const sending = bytes.send(new Uint8Array([9]).buffer);
  expect(sent).toHaveLength(0);
  events().open();
  await sending;
  expect(sent).toEqual([new Uint8Array([9])]);
  events().message(new Uint8Array([1]).buffer);
  events().message(new Uint8Array([2]).buffer);
  events().close({ code: 1000, reason: "", wasClean: true });
  expect(new Uint8Array((await bytes.receive())!)).toEqual(new Uint8Array([1]));
  expect(new Uint8Array((await bytes.receive())!)).toEqual(new Uint8Array([2]));
  // The other side closed, so what follows is not a finished stream.
  await expect(bytes.receive()).rejects.toMatchObject({ code: "UNREACHABLE" });
});

test("closing a carrier releases a waiting receive and a send that never saw it open", async () => {
  const { carrier } = fakeCarrier();
  const bytes = byteCarrier(carrier);
  const receiving = bytes.receive();
  const sending = bytes.send(new ArrayBuffer(1));
  bytes.close();
  expect(await receiving).toBeUndefined();
  await expect(sending).rejects.toBeInstanceOf(FerryxCoreError);
});

test("every close this side did not start rejects, after the bytes that arrived", async () => {
  for (const reason of ["ice_disconnected", "ice_failed", "channel_closed"] as const) {
    const { carrier, events } = fakeCarrier();
    const bytes = byteCarrier(carrier);
    events().open();
    events().message(new ArrayBuffer(1));
    events().close({ code: 4000, reason, wasClean: false });
    expect(await bytes.receive()).toHaveProperty("byteLength", 1);
    await expect(bytes.receive()).rejects.toMatchObject({ code: "UNREACHABLE" });
    await expect(bytes.send(new ArrayBuffer(1))).rejects.toBeInstanceOf(FerryxCoreError);
  }
});

/** The patched channel of react-native-webrtc over libwebrtc's send queue. */
function queueChannel() {
  const LIMIT = 16 * 1024 * 1024;
  const listeners = new Map<string, ((event: { data?: unknown }) => void)[]>();
  const emit = (type: string) => listeners.get(type)?.forEach((listener) => listener({}));
  const channel = {
    binaryType: "",
    readyState: "open",
    bufferedAmount: 0,
    bufferedAmountLowThreshold: 0,
    peak: 0,
    addEventListener: (type: string, listener: (event: { data?: unknown }) => void) =>
      void listeners.set(type, [...(listeners.get(type) ?? []), listener]),
    send(data: Uint8Array) {
      // A send the queue cannot take fails, and the native patch then closes the channel.
      if (channel.bufferedAmount + data.byteLength > LIMIT) return channel.close();
      channel.bufferedAmount += data.byteLength;
      channel.peak = Math.max(channel.peak, channel.bufferedAmount);
    },
    /** The link took everything queued. */
    flush() {
      channel.bufferedAmount = 0;
      emit("bufferedamountlow");
    },
    close() {
      if (channel.readyState === "closed") return;
      channel.readyState = "closed";
      emit("close");
    },
  };
  return channel;
}

test("a stalled link holds the writer below the queue limit", async () => {
  const channel = queueChannel();
  const bytes = byteCarrier(dataChannelCarrier(channel as unknown as Channel));
  let sent = 0;
  const writing = (async () => {
    for (; sent < 32; sent += 1) await bytes.send(new ArrayBuffer(1024 * 1024));
  })();
  for (let turn = 0; turn < 100; turn += 1) await Promise.resolve();
  expect(sent).toBeLessThan(3);
  while (sent < 32) {
    channel.flush();
    await Promise.resolve();
  }
  await writing;
  expect(channel.peak).toBeLessThan(3 * 1024 * 1024);
  expect(channel.readyState).toBe("open");
});

test("a send the queue refuses, and a close while waiting to drain, both throw", async () => {
  for (const size of [17 * 1024 * 1024, 2 * 1024 * 1024]) {
    const channel = queueChannel();
    const bytes = byteCarrier(dataChannelCarrier(channel as unknown as Channel));
    const sending = bytes.send(new ArrayBuffer(size));
    const refused = expect(sending).rejects.toBeInstanceOf(FerryxCoreError);
    for (let turn = 0; turn < 10; turn += 1) await Promise.resolve();
    channel.close();
    await refused;
  }
});

test("a channel that died before the tunnel took it fails at once", async () => {
  const channel = queueChannel();
  const carrier = dataChannelCarrier(channel as unknown as Channel);
  channel.close();
  await expect(byteCarrier(carrier).receive()).rejects.toMatchObject({ code: "UNREACHABLE" });
});

test("a carrier that outruns the handshake is closed, not buffered without limit", () => {
  const { carrier, events } = fakeCarrier();
  byteCarrier(carrier, 4);
  events().message(new ArrayBuffer(5));
  expect(carrier.closes).toBe(1);
});

test("the probe port gives the package's race a proof or a typed refusal", async () => {
  const request = { url: "http://host:1", type: "lan" as const, priority: 0 };
  const signal = new AbortController().signal;
  const proven = nativeProbeRoute(
    nativeDirectProbe({ probeDirectRoute: async () => ({ rttMs: 3, machineAttachPublicKey: "key" }) }),
    { machineId: "m1", enrollmentEpoch: "1" },
  );
  expect(await proven(request, "key", signal)).toEqual({ ok: true, rttMs: 3, authenticatedAttachPublicKey: "key" });
  const refused = nativeProbeRoute(
    nativeDirectProbe({
      probeDirectRoute: () => Promise.reject(new FerryxCoreError("MACHINE_KEY_CHANGED", "changed")),
    }),
    { machineId: "m1", enrollmentEpoch: "1" },
  );
  expect(await refused(request, "key", signal)).toMatchObject({ ok: false, code: "MACHINE_KEY_CHANGED" });
});

test("random bytes come from the platform in chunks it accepts", () => {
  const sizes: number[] = [];
  const port = tunnelCryptoPort({
    getRandomBytes: (length) => (sizes.push(length), new Uint8Array(length)),
    sha1: async () => new ArrayBuffer(20),
  });
  expect(port.randomBytes(2500)).toHaveLength(2500);
  expect(sizes).toEqual([1024, 1024, 452]);
});
