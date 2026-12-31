import { nativeProbeRoute } from "../../../../packages/remote-core/src/nativeDirectRoute";
import type { TunnelCarrier, TunnelCarrierEvents } from "../../../../packages/remote-core/src/tunnel";

import { createFerryxCore, FerryxCoreError, type NativeCore, type NativeTunnel } from "./core";
import { byteCarrier, nativeDirectProbe, tunnelCryptoPort } from "./remoteCore";

const PARAMS = {
  machineId: "m1",
  sessionId: "direct",
  enrollmentEpoch: "1",
  pinnedMachineAttachPublicKey: "key",
};

class NativeRefusal extends Error {}

/** A tunnel whose reads and opens the test settles by hand. */
function fakeTunnel() {
  const reads: { resolve: (bytes: ArrayBuffer | undefined) => void; reject: (error: Error) => void }[] = [];
  const written: ArrayBuffer[] = [];
  const handle: NativeTunnel & { closes: number; destroys: number } = {
    closes: 0,
    destroys: 0,
    read: () => new Promise((resolve, reject) => reads.push({ resolve, reject })),
    write: async (bytes) => void written.push(bytes),
    async close() {
      handle.closes += 1;
      for (const read of reads.splice(0)) read.reject(new NativeRefusal("closed"));
    },
    uniffiDestroy: () => void (handle.destroys += 1),
  };
  return { handle, reads, written };
}

function fakeNative(overrides: Partial<NativeCore>): NativeCore {
  const unused = () => Promise.reject(new Error("not used"));
  return {
    openTunnel: unused,
    openTunnelOver: unused,
    probeDirectRoute: unused,
    attachPublicKey: unused,
    forgetMachineKey: unused,
    x25519: () => new ArrayBuffer(0),
    errorCode: (error) => (error instanceof NativeRefusal ? "MACHINE_KEY_CHANGED" : null),
    ...overrides,
  };
}

async function opened() {
  const fake = fakeTunnel();
  const core = createFerryxCore(fakeNative({ openTunnel: async () => fake.handle }));
  return { ...fake, core, tunnel: await core.openTunnel(PARAMS, { timeoutMs: 1000 }) };
}

test("a refusal keeps the code of the native error", async () => {
  const core = createFerryxCore(fakeNative({ openTunnel: () => Promise.reject(new NativeRefusal("no")) }));
  await expect(core.openTunnel(PARAMS, { timeoutMs: 1000 })).rejects.toMatchObject({ code: "MACHINE_KEY_CHANGED" });
});

test("an error the bindings do not type is internal", async () => {
  const core = createFerryxCore(fakeNative({ openTunnel: () => Promise.reject(new Error("boom")) }));
  await expect(core.openTunnel(PARAMS, { timeoutMs: 1000 })).rejects.toMatchObject({ code: "INTERNAL" });
});

test("the end of the stream reads as no bytes and closes the tunnel for reuse", async () => {
  const { tunnel, reads } = await opened();
  const read = tunnel.read();
  reads[0]!.resolve(undefined);
  expect(await read).toHaveLength(0);
  expect(tunnel.isClosed).toBe(true);
});

test("a write of part of a buffer sends that part alone", async () => {
  const { tunnel, written } = await opened();
  await tunnel.write(new Uint8Array([1, 2, 3, 4]).subarray(1, 3));
  expect(new Uint8Array(written[0]!)).toEqual(new Uint8Array([2, 3]));
});

test("close ends a waiting read, happens once and frees the object once", async () => {
  const { tunnel, handle } = await opened();
  const read = tunnel.read();
  await Promise.all([tunnel.close(), tunnel.close()]);
  await tunnel.close();
  expect(await read).toHaveLength(0);
  expect(await tunnel.read()).toHaveLength(0);
  await expect(tunnel.write(new Uint8Array([1]))).rejects.toMatchObject({ code: "UNREACHABLE" });
  expect([handle.closes, handle.destroys]).toEqual([1, 1]);
});

test("a tunnel that opens after its caller gave up is closed", async () => {
  const fake = fakeTunnel();
  let finish: (handle: NativeTunnel) => void = () => {};
  const core = createFerryxCore(
    fakeNative({ openTunnel: () => new Promise((resolve) => (finish = resolve)) }),
  );
  const abort = new AbortController();
  const opening = core.openTunnel(PARAMS, { timeoutMs: 1000, signal: abort.signal });
  abort.abort();
  await expect(opening).rejects.toMatchObject({ code: "ABORTED" });
  const destroyed = new Promise<void>((resolve) => (fake.handle.uniffiDestroy = resolve));
  finish(fake.handle);
  await destroyed;
  expect(fake.handle.closes).toBe(1);
});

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

test("a carrier that outruns the handshake is closed, not buffered without limit", () => {
  const { carrier, events } = fakeCarrier();
  byteCarrier(carrier, 4);
  events().message(new ArrayBuffer(5));
  expect(carrier.closes).toBe(1);
});

test("the probe port gives the package's race a proof or a typed refusal", async () => {
  const request = { url: "http://host:1", type: "lan" as const };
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
