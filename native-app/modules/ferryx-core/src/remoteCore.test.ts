import { nativeProbeRoute } from "../../../../packages/remote-core/src/nativeDirectRoute";
import type { TunnelCarrier, TunnelCarrierEvents } from "../../../../packages/remote-core/src/tunnel";

import { FerryxCoreError } from "./core";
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
  expect(await bytes.receive()).toBeUndefined();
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

test("ICE giving up rejects, after the bytes that arrived, and a closed channel is an end", async () => {
  for (const [reason, broken] of [["ice_disconnected", true], ["channel_closed", false]] as const) {
    const { carrier, events } = fakeCarrier();
    const bytes = byteCarrier(carrier);
    events().open();
    events().message(new ArrayBuffer(1));
    events().close({ code: 4000, reason, wasClean: false });
    expect(await bytes.receive()).toHaveProperty("byteLength", 1);
    if (broken) await expect(bytes.receive()).rejects.toMatchObject({ code: "UNREACHABLE" });
    else expect(await bytes.receive()).toBeUndefined();
    await expect(bytes.send(new ArrayBuffer(1))).rejects.toBeInstanceOf(FerryxCoreError);
  }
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
