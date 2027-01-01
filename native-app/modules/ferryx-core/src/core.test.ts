import { closeBeforeReload, createFerryxCore, FerryxCoreError, MAX_WRITE_QUEUE_BYTES, type NativeCore, type NativeTunnel } from "./core";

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

test("a stream that broke never reads as finished", async () => {
  const { tunnel, reads, handle } = await opened();
  // The second read ends in "no more bytes", not in an error of its own.
  handle.close = async () => {};
  const first = tunnel.read();
  const second = tunnel.read();
  reads[0]!.reject(new NativeRefusal("broken"));
  await expect(first).rejects.toMatchObject({ code: "MACHINE_KEY_CHANGED" });
  reads[1]!.resolve(undefined);
  await expect(second).rejects.toMatchObject({ code: "MACHINE_KEY_CHANGED" });
  await expect(tunnel.read()).rejects.toMatchObject({ code: "MACHINE_KEY_CHANGED" });
  expect(tunnel.isClosed).toBe(true);
});

test("a broken stream frees the native object without being asked", async () => {
  const { tunnel, reads, handle } = await opened();
  const read = tunnel.read();
  reads[0]!.reject(new NativeRefusal("broken"));
  await expect(read).rejects.toBeInstanceOf(FerryxCoreError);
  await tunnel.close();
  expect([handle.closes, handle.destroys]).toEqual([1, 1]);
});

test("writes that pile up on a stalled link end the tunnel instead of growing", async () => {
  const fake = fakeTunnel();
  fake.handle.write = () => new Promise(() => {});
  const core = createFerryxCore(fakeNative({ openTunnel: async () => fake.handle }));
  const tunnel = await core.openTunnel(PARAMS, { timeoutMs: 1000 });
  void tunnel.write(new Uint8Array(MAX_WRITE_QUEUE_BYTES));
  await expect(tunnel.write(new Uint8Array(1))).rejects.toMatchObject({ code: "UNREACHABLE" });
  expect(fake.handle.closes).toBe(1);
});

test("closing everything ends open tunnels and rejects those still opening", async () => {
  const { core, handle } = await opened();
  let carrierCloses = 0;
  const pending = createFerryxCore(fakeNative({ openTunnelOver: () => new Promise(() => {}) }));
  const opening = pending.openTunnelOver(
    PARAMS,
    { receive: async () => undefined, send: async () => {}, close: () => void (carrierCloses += 1) },
    { timeoutMs: 1000 },
  );
  await Promise.all([core.closeAll(), pending.closeAll()]);
  await expect(opening).rejects.toMatchObject({ code: "ABORTED" });
  expect([handle.closes, carrierCloses]).toEqual([1, 1]);
});

test("an empty frame is not the end of the stream", async () => {
  const { tunnel, reads } = await opened();
  const read = tunnel.read();
  reads[0]!.resolve(new ArrayBuffer(0));
  for (let turn = 0; turn < 10; turn += 1) await Promise.resolve();
  reads[1]!.resolve(new Uint8Array([7]).buffer);
  expect(await read).toEqual(new Uint8Array([7]));
  expect(tunnel.isClosed).toBe(false);
});

test("a reload waits for every tunnel to close, and happens even if one fails", async () => {
  const order: string[] = [];
  const settings = { reload: (reason?: string) => void order.push(`reload ${reason}`) };
  closeBeforeReload(settings, async () => {
    order.push("closed");
    throw new Error("one tunnel failed to close");
  });
  settings.reload("hmr");
  for (let turn = 0; turn < 10; turn += 1) await Promise.resolve();
  expect(order).toEqual(["closed", "reload hmr"]);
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
