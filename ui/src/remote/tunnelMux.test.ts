import { describe, expect, it } from "vitest";

import type { TunnelByteStream } from "./attachTunnel";
import {
  decodeMuxFrame,
  encodeMuxFrame,
  MuxKind,
  openTunnelMux,
  RELAY_MUX_CHANNEL_HIGH_WATER,
  RELAY_MUX_HELLO,
  RELAY_MUX_HELLO_OK,
  RELAY_MUX_SEGMENT,
} from "./tunnelMux";

/** A carrier the test feeds frame by frame, recording every frame the mux writes. */
function fakeCarrier() {
  const inbound: Uint8Array[] = [];
  let reader: ((bytes: Uint8Array) => void) | null = null;
  const written: Uint8Array[] = [];
  let onWrite: ((bytes: Uint8Array) => void) | null = null;
  const stream: TunnelByteStream = {
    async write(bytes) {
      written.push(bytes.slice());
      onWrite?.(bytes);
    },
    read() {
      const next = inbound.shift();
      if (next) return Promise.resolve(next);
      return new Promise((resolve) => {
        reader = resolve;
      });
    },
    close() {},
  };
  return {
    stream,
    written,
    push(bytes: Uint8Array) {
      const waiting = reader;
      reader = null;
      if (waiting) waiting(bytes);
      else inbound.push(bytes);
    },
    /** Resolves with the first frame written from now on that matches `kind` on `channel`. */
    nextFrame(channel: number, kind: number): Promise<Uint8Array> {
      return new Promise((resolve) => {
        onWrite = (bytes) => {
          const frame = decodeMuxFrame(bytes);
          if (frame?.channel === channel && frame.kind === kind) {
            onWrite = null;
            resolve(bytes);
          }
        };
      });
    },
  };
}

async function openMux() {
  const carrier = fakeCarrier();
  carrier.push(RELAY_MUX_HELLO_OK);
  const mux = await openTunnelMux(carrier.stream);
  return { carrier, mux };
}

function dataFrames(channel: number, total: number): Uint8Array[] {
  const frames: Uint8Array[] = [];
  for (let sent = 0; sent < total; sent += RELAY_MUX_SEGMENT) {
    frames.push(encodeMuxFrame(channel, MuxKind.Data, new Uint8Array(Math.min(RELAY_MUX_SEGMENT, total - sent))));
  }
  return frames;
}

describe("tunnelMux inbound bound", () => {
  it("holds exactly the high-water mark of unread bytes for a channel", async () => {
    const { carrier, mux } = await openMux();
    const channel = mux.openChannel();
    const marker = mux.openChannel();
    for (const frame of dataFrames(1, RELAY_MUX_CHANNEL_HIGH_WATER)) carrier.push(frame);
    // Frames are decoded in order, so once the marker channel reads its byte, channel 1 holds all
    // RELAY_MUX_CHANNEL_HIGH_WATER bytes unread.
    carrier.push(encodeMuxFrame(2, MuxKind.Data, new Uint8Array([1])));
    expect(Array.from(await marker.read())).toEqual([1]);
    const kinds = () => carrier.written.slice(1).map((bytes) => decodeMuxFrame(bytes)?.kind);
    // Only the hello and the two Opens went out: a full queue did not close the channel.
    expect(carrier.written[0]).toEqual(RELAY_MUX_HELLO);
    expect(kinds()).toEqual([MuxKind.Open, MuxKind.Open]);

    carrier.push(encodeMuxFrame(1, MuxKind.Close));
    let received = 0;
    for (;;) {
      const bytes = await channel.read();
      if (bytes.length === 0) break;
      received += bytes.length;
    }
    expect(received).toBe(RELAY_MUX_CHANNEL_HIGH_WATER);
    expect(kinds()).toEqual([MuxKind.Open, MuxKind.Open]);
    mux.close();
  });

  it("closes a channel whose reader falls past the high-water mark and keeps the session", async () => {
    const { carrier, mux } = await openMux();
    const stalled = mux.openChannel();
    const closeSent = carrier.nextFrame(1, MuxKind.Close);
    for (const frame of dataFrames(1, RELAY_MUX_CHANNEL_HIGH_WATER + 1)) carrier.push(frame);
    await closeSent;

    await expect(stalled.read()).rejects.toMatchObject({ code: "MUX_CHANNEL_OVERFLOW" });
    expect(stalled.isClosed).toBe(true);
    await expect(stalled.write(new Uint8Array([1]))).rejects.toMatchObject({ code: "STREAM_CLOSED" });

    // The session and its other channels are unaffected.
    expect(mux.isClosed).toBe(false);
    const other = mux.openChannel();
    carrier.push(encodeMuxFrame(2, MuxKind.Data, new Uint8Array([7, 8])));
    expect(Array.from(await other.read())).toEqual([7, 8]);
    mux.close();
  });
});
