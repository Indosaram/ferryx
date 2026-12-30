import { afterEach, describe, expect, it, vi } from "vitest";
import { encodeRgbaPng } from "../components/RemoteDesktopPane";
import { RdInputSender, uint8ArrayToBlob, type RdInputEvent } from "./remoteDesktop";

/** Reference naive per-byte Adler-32 over PNG scanlines to assert bit-exact parity. */
function naiveAdler32OverRgbaScanlines(width: number, height: number, rgba: Uint8Array): number {
  const rowBytes = width * 4 + 1;
  const raw = new Uint8Array(rowBytes * height);
  for (let row = 0; row < height; row += 1) {
    raw[row * rowBytes] = 0;
    raw.set(rgba.subarray(row * width * 4, (row + 1) * width * 4), row * rowBytes + 1);
  }
  let a = 1;
  let b = 0;
  for (const byte of raw) {
    a = (a + byte) % 65521;
    b = (b + a) % 65521;
  }
  return ((b << 16) | a) >>> 0;
}

/** Extracts the 4-byte big-endian Adler-32 trailer from the IDAT chunk of `encodeRgbaPng`. */
function extractIdatAdler32(png: Uint8Array): number {
  const view = new DataView(png.buffer, png.byteOffset, png.byteLength);
  // 8-byte PNG signature + 25-byte IHDR chunk = IDAT starts at offset 33.
  const idatLen = view.getUint32(33);
  return view.getUint32(33 + 8 + idatLen - 4);
}

async function flushMicrotasks(): Promise<void> {
  await Promise.resolve();
  await Promise.resolve();
  await Promise.resolve();
}

function readBlobBytes(blob: Blob): Promise<Uint8Array> {
  if (typeof blob.arrayBuffer === "function") {
    return blob.arrayBuffer().then((buf) => new Uint8Array(buf));
  }
  return new Promise<Uint8Array>((resolve, reject) => {
    const reader = new FileReader();
    reader.onload = () => resolve(new Uint8Array(reader.result as ArrayBuffer));
    reader.onerror = () => reject(reader.error ?? new Error("FileReader failed"));
    reader.readAsArrayBuffer(blob);
  });
}

afterEach(() => {
  vi.unstubAllGlobals();
  vi.useRealTimers();
});

describe("Win #1: encodeRgbaPng NMAX Adler-32 parity & benchmark", () => {
  it("produces bit-identical Adler-32 checksums across boundary sizes including >5552 bytes", () => {
    const cases: Array<[number, number]> = [
      [1, 1],
      [16, 16],
      // 37*37*4 + 37 = 5513 (< 5552), 38*38*4 + 38 = 5814 (> 5552)
      [37, 37],
      [38, 38],
      [64, 64],
      [128, 128],
    ];
    for (const [w, h] of cases) {
      const rgba = new Uint8Array(w * h * 4);
      for (let i = 0; i < rgba.length; i += 1) {
        rgba[i] = (i * 37 + 13) & 0xff;
      }
      const png = encodeRgbaPng(w, h, rgba);
      expect(extractIdatAdler32(png)).toBe(naiveAdler32OverRgbaScanlines(w, h, rgba));
    }
  });

  it("10WH_BENCH: measures deferred-modulo Adler-32 PNG encode throughput", () => {
    const w = 64;
    const h = 64;
    const rgba = new Uint8Array(w * h * 4);
    for (let i = 0; i < rgba.length; i += 1) rgba[i] = (i * 17) & 0xff;

    const t0 = performance.now();
    let totalBytes = 0;
    for (let i = 0; i < 200; i += 1) {
      totalBytes += encodeRgbaPng(w, h, rgba).byteLength;
    }
    const elapsedMs = performance.now() - t0;
    expect(totalBytes).toBeGreaterThan(0);
    console.log(
      `10WH_BENCH rd_cursor_png_adler32 size=64x64 iters=200 total_bytes=${totalBytes} elapsed_ms=${elapsedMs.toFixed(3)}`,
    );
  });
});

describe("Win #2: RdInputSender rAF coalescing & discrete barrier flush", () => {
  it("coalesces 1000Hz pointermove bursts per animation frame while flushing discrete barriers immediately", async () => {
    const frames: FrameRequestCallback[] = [];
    const cancelled = new Set<number>();
    let nextId = 0;
    vi.stubGlobal("requestAnimationFrame", (cb: FrameRequestCallback) => {
      const id = ++nextId;
      frames.push((ts) => {
        if (!cancelled.has(id)) cb(ts);
      });
      return id;
    });
    vi.stubGlobal("cancelAnimationFrame", (id: number) => {
      cancelled.add(id);
    });

    const batches: RdInputEvent[][] = [];
    const send = vi.fn((_: string, events: RdInputEvent[]) => {
      batches.push(events);
      return Promise.resolve();
    });

    const sender = new RdInputSender("rd-coalesce", send);
    // Simulate 16 moves within a single 16ms frame (1000Hz mouse).
    for (let i = 1; i <= 16; i += 1) {
      sender.push({ kind: "mouseMove", x: i / 16, y: 0.5 });
    }
    // Must NOT have called IPC synchronously before the frame tick.
    expect(send).not.toHaveBeenCalled();

    // Flush the animation frame: all 16 moves collapse into 1 IPC call with the latest position.
    const cb = frames.shift();
    expect(cb).toBeDefined();
    cb?.(16);
    await flushMicrotasks();
    expect(send).toHaveBeenCalledTimes(1);
    expect(batches[0]).toEqual([{ kind: "mouseMove", x: 1, y: 0.5 }]);

    // Now push 10 moves followed by a discrete click (mouseButton): must flush IMMEDIATELY
    // in exact order with zero added frame latency, cancelling the scheduled rAF.
    for (let i = 1; i <= 10; i += 1) {
      sender.push({ kind: "mouseMove", x: i / 10, y: 0.25 });
    }
    expect(send).toHaveBeenCalledTimes(1);
    sender.push({ kind: "mouseButton", button: 0, down: true });
    expect(send).toHaveBeenCalledTimes(2);
    expect(batches[1]).toEqual([
      { kind: "mouseMove", x: 1, y: 0.25 },
      { kind: "mouseButton", button: 0, down: true },
    ]);

    // Stale cancelled rAF must be a no-op.
    while (frames.length > 0) frames.shift()?.(32);
    await flushMicrotasks();
    expect(send).toHaveBeenCalledTimes(2);

    // Key and unicodeText barriers also flush immediately.
    sender.push({ kind: "relativeMove", dx: 3, dy: -2 });
    sender.push({ kind: "relativeMove", dx: 4, dy: 5 });
    sender.push({ kind: "key", code: "Enter", down: true });
    expect(send).toHaveBeenCalledTimes(3);
    expect(batches[2]).toEqual([
      { kind: "relativeMove", dx: 7, dy: 3 },
      { kind: "key", code: "Enter", down: true },
    ]);

    await flushMicrotasks();
    sender.push({ kind: "wheel", dx: 0, dy: 12, discrete: false });
    sender.push({ kind: "unicodeText", text: "hi" });
    expect(send).toHaveBeenCalledTimes(4);
    expect(batches[3]).toEqual([
      { kind: "wheel", dx: 0, dy: 12, discrete: false },
      { kind: "unicodeText", text: "hi" },
    ]);

    sender.close();
  });

  it("cancels pending rAF on close, handles IPC errors cleanly, and falls back when rAF is absent", async () => {
    // 1. close() cancels pending rAF without sending.
    const frames: FrameRequestCallback[] = [];
    const cancelled = new Set<number>();
    let nextId = 0;
    vi.stubGlobal("requestAnimationFrame", (cb: FrameRequestCallback) => {
      const id = ++nextId;
      frames.push((ts) => {
        if (!cancelled.has(id)) cb(ts);
      });
      return id;
    });
    vi.stubGlobal("cancelAnimationFrame", (id: number) => {
      cancelled.add(id);
    });

    const onError = vi.fn();
    const send = vi.fn(() => Promise.resolve());
    const sender = new RdInputSender("rd-close", send, onError);
    sender.push({ kind: "mouseMove", x: 0.1, y: 0.1 });
    sender.close();
    while (frames.length > 0) frames.shift()?.(16);
    expect(send).not.toHaveBeenCalled();

    // 2. Fallback timer when requestAnimationFrame is unavailable.
    vi.useFakeTimers();
    vi.stubGlobal("requestAnimationFrame", undefined);
    vi.stubGlobal("cancelAnimationFrame", undefined);
    const fallbackBatches: RdInputEvent[][] = [];
    let failFirst = true;
    const fallbackSend = vi.fn((_: string, events: RdInputEvent[]) => {
      fallbackBatches.push(events);
      if (failFirst) {
        failFirst = false;
        return Promise.reject(new Error("transient ipc failure"));
      }
      return Promise.resolve();
    });
    const fallbackSender = new RdInputSender("rd-fallback", fallbackSend, onError);
    fallbackSender.push({ kind: "mouseMove", x: 0.1, y: 0.2 });
    fallbackSender.push({ kind: "mouseMove", x: 0.3, y: 0.4 });
    expect(fallbackSend).not.toHaveBeenCalled();
    await vi.advanceTimersByTimeAsync(10);
    expect(fallbackSend).toHaveBeenCalledTimes(1);
    expect(onError).toHaveBeenCalledTimes(1);
    expect(fallbackBatches[0]).toEqual([{ kind: "mouseMove", x: 0.3, y: 0.4 }]);

    // Subsequent event still drains after a failed batch.
    fallbackSender.push({ kind: "key", code: "Escape", down: true });
    expect(fallbackSend).toHaveBeenCalledTimes(2);
    fallbackSender.close();
  });

  it("10WH_BENCH: measures 1000Hz mouseMove IPC call reduction across 20 frames", async () => {
    const frames: FrameRequestCallback[] = [];
    vi.stubGlobal("requestAnimationFrame", (cb: FrameRequestCallback) => {
      frames.push(cb);
      return frames.length;
    });
    vi.stubGlobal("cancelAnimationFrame", () => undefined);

    let ipcCalls = 0;
    const sender = new RdInputSender("rd-bench", () => {
      ipcCalls += 1;
      return Promise.resolve();
    });

    const eventsPerFrame = 16;
    const totalFrames = 20;
    const totalEvents = eventsPerFrame * totalFrames;
    for (let f = 0; f < totalFrames; f += 1) {
      for (let e = 0; e < eventsPerFrame; e += 1) {
        sender.push({ kind: "mouseMove", x: (f * eventsPerFrame + e) / totalEvents, y: 0.5 });
      }
      while (frames.length > 0) frames.shift()?.((f + 1) * 16.67);
      await flushMicrotasks();
    }
    sender.close();

    expect(ipcCalls).toBe(totalFrames);
    console.log(
      `10WH_BENCH rd_input_sender_1000hz events=${totalEvents} ipc_calls=${ipcCalls} reduction=${(totalEvents / ipcCalls).toFixed(1)}x`,
    );
  });
});

describe("Win #3: uint8ArrayToBlob zero-copy JPEG path & SharedArrayBuffer guard", () => {
  it("avoids .slice() copy for ArrayBuffer-backed subarrays and preserves exact bytes", async () => {
    const backing = new Uint8Array(64);
    for (let i = 0; i < backing.length; i += 1) backing[i] = i;
    const view = backing.subarray(17, 49);
    const sliceSpy = vi.spyOn(view, "slice");

    const blob = uint8ArrayToBlob(view, "image/jpeg");
    expect(sliceSpy).not.toHaveBeenCalled();
    expect(blob.type).toBe("image/jpeg");
    expect(blob.size).toBe(32);

    const readBack = await readBlobBytes(blob);
    expect(Array.from(readBack)).toEqual(Array.from(backing.subarray(17, 49)));
  });

  it("falls back safely to .slice() when backed by a SharedArrayBuffer", async () => {
    if (typeof SharedArrayBuffer === "undefined") return;
    const sab = new SharedArrayBuffer(32);
    const view = new Uint8Array(sab, 8, 16);
    for (let i = 0; i < view.length; i += 1) view[i] = 100 + i;
    const sliceSpy = vi.spyOn(view, "slice");

    const blob = uint8ArrayToBlob(view, "image/jpeg");
    expect(sliceSpy).toHaveBeenCalledTimes(1);
    expect(blob.size).toBe(16);
    const readBack = await readBlobBytes(blob);
    expect(Array.from(readBack)).toEqual(Array.from(view));
  });

  it("10WH_BENCH: compares slice()+Blob vs zero-copy uint8ArrayToBlob over 600 1080p frames", () => {
    const frameBytes = new Uint8Array(150 * 1024);
    frameBytes.fill(0xab);
    const sub = frameBytes.subarray(17);

    const tBefore = performance.now();
    for (let i = 0; i < 600; i += 1) {
      new Blob([sub.slice()], { type: "image/jpeg" });
    }
    const beforeMs = performance.now() - tBefore;

    const tAfter = performance.now();
    for (let i = 0; i < 600; i += 1) {
      uint8ArrayToBlob(sub, "image/jpeg");
    }
    const afterMs = performance.now() - tAfter;

    console.log(
      `10WH_BENCH rd_canvas2d_blob_zero_copy frames=600 before_ms=${beforeMs.toFixed(3)} after_ms=${afterMs.toFixed(3)} speedup=${(beforeMs / Math.max(afterMs, 0.001)).toFixed(2)}x`,
    );
  });
});
