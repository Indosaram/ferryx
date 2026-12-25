import { afterEach, describe, expect, it, vi } from "vitest";

import { attachPrologue, decodeFrames, encodeFrame, MAX_ATTACH_FRAME, MAX_ATTACH_PLAINTEXT } from "./attachFraming";
import { openAccountTunnel } from "./attachTunnel";
import { createNoisePrimitives } from "./noisePrimitives";
import { concatAll, TestNoiseResponder } from "./__fixtures__/noiseResponder";
import { FakeDataChannel } from "./__fixtures__/fakeDirectHost";
import { DATA_CHANNEL_CHUNK_BYTES, DATA_CHANNEL_HIGH_WATER_BYTES, dataChannelCarrier } from "./webrtcCarrier";

const MACHINE_ID = "machine-webrtc";
const EPOCH = "3";
/** The relay's WebSocket message limit for a client session (`MAX_MESSAGE_SIZE` in relay_server.rs). */
const RELAY_MAX_MESSAGE_BYTES = 65_536;

function toBase64(bytes: Uint8Array): string {
  let binary = "";
  for (const byte of bytes) binary += String.fromCharCode(byte);
  return btoa(binary);
}

/**
 * Index of the first differing byte, or -1 when `a` and `b` are equal. `toEqual` walks a typed
 * array element by element through its generic equality, which costs seconds at 1 MiB.
 */
function firstDifference(a: Uint8Array, b: Uint8Array): number {
  if (a.length !== b.length) return Math.min(a.length, b.length);
  for (let i = 0; i < a.length; i += 1) if (a[i] !== b[i]) return i;
  return -1;
}

function pattern(length: number): Uint8Array {
  const bytes = new Uint8Array(length);
  for (let i = 0; i < length; i += 1) bytes[i] = (i * 31 + 7) & 0xff;
  return bytes;
}

async function keyPairs() {
  const primitives = createNoisePrimitives();
  const host = await primitives.generateEphemeralKey();
  const device = await primitives.generateEphemeralKey();
  return {
    host,
    device,
    localKeyPair: { publicKey: toBase64(device.publicKey), privateKey: toBase64(device.privateKey) },
    machineAttachPublicKey: toBase64(host.publicKey),
  };
}

/** Feeds carrier bytes to a Noise responder and collects what the initiator sent, decrypted. */
function responderPeer(keys: Awaited<ReturnType<typeof keyPairs>>, sessionId: string, reply: (frame: Uint8Array) => void) {
  const responder = new TestNoiseResponder(
    createNoisePrimitives(),
    keys.host.privateKey,
    keys.host.publicKey,
    attachPrologue(MACHINE_ID, sessionId, EPOCH),
  );
  const plaintext: Uint8Array[] = [];
  const waiters: { done: (received: Uint8Array[]) => boolean; resolve: () => void }[] = [];
  let rx: Uint8Array = new Uint8Array(0);
  let handshaken = false;
  let chain: Promise<void> = Promise.resolve();
  return {
    responder,
    plaintext,
    /** Resolves once the decrypted messages satisfy `done`. */
    until(done: (received: Uint8Array[]) => boolean): Promise<void> {
      if (done(plaintext)) return Promise.resolve();
      return new Promise((resolve) => waiters.push({ done, resolve }));
    },
    receive(bytes: Uint8Array) {
      chain = chain.then(async () => {
        rx = concatAll([rx, bytes]);
        const { messages, rest } = decodeFrames(rx);
        rx = new Uint8Array(rest);
        for (const message of messages) {
          if (!handshaken) {
            const { msg2 } = await responder.accept(message, () => true);
            handshaken = true;
            reply(encodeFrame(msg2));
          } else {
            plaintext.push(await responder.decrypt(message));
            for (const waiter of waiters.filter((candidate) => candidate.done(plaintext))) {
              waiters.splice(waiters.indexOf(waiter), 1);
              waiter.resolve();
            }
          }
        }
      });
    },
  };
}

class RecordingWebSocket {
  static instances: RecordingWebSocket[] = [];
  static onCreate: ((socket: RecordingWebSocket) => void) | null = null;
  binaryType = "blob";
  readyState = 0;
  readonly sent: Uint8Array[] = [];
  onopen: (() => void) | null = null;
  onmessage: ((event: { data: ArrayBuffer | string }) => void) | null = null;
  onerror: ((event: unknown) => void) | null = null;
  onclose: ((event: unknown) => void) | null = null;
  onSend: ((bytes: Uint8Array) => void) | null = null;

  constructor(readonly url: string) {
    RecordingWebSocket.instances.push(this);
    RecordingWebSocket.onCreate?.(this);
    queueMicrotask(() => {
      this.readyState = 1;
      this.onopen?.();
    });
  }

  send(data: Uint8Array) {
    const bytes = new Uint8Array(data);
    this.sent.push(bytes);
    this.onSend?.(bytes);
  }

  close() {
    this.readyState = 3;
  }
}

describe("tunnel carriers", () => {
  afterEach(() => {
    RecordingWebSocket.instances = [];
    RecordingWebSocket.onCreate = null;
    vi.unstubAllGlobals();
  });

  it("ws carrier unchanged", async () => {
    const keys = await keyPairs();
    const sessionId = "relay-session-1";
    vi.stubGlobal("WebSocket", RecordingWebSocket);
    const peer = responderPeer(keys, sessionId, (frame) =>
      RecordingWebSocket.instances[0].onmessage?.({ data: frame.slice().buffer }));
    RecordingWebSocket.onCreate = (created) => {
      created.onSend = (bytes) => peer.receive(bytes);
    };
    const tunnel = await openAccountTunnel({
      socketUrl: `wss://relay.example.test/tunnel/opaque/${sessionId}`,
      machineId: MACHINE_ID,
      enrollmentEpoch: EPOCH,
      machineAttachPublicKey: keys.machineAttachPublicKey,
      localKeyPair: keys.localKeyPair,
      sessionId,
    });
    const socket = RecordingWebSocket.instances[0];

    const payload = pattern(100 * 1024);
    await tunnel.stream!.write(payload);
    await peer.until((received) => received.length === 2);

    // The relay WebSocket is opened exactly as before: one URL, binary frames as ArrayBuffers.
    expect(RecordingWebSocket.instances).toHaveLength(1);
    expect(socket.url).toBe(`wss://relay.example.test/tunnel/opaque/${sessionId}`);
    expect(socket.binaryType).toBe("arraybuffer");
    // One send per Noise frame, never cut: handshake, then 100 KiB as MAX_ATTACH_PLAINTEXT chunks.
    expect(socket.sent).toHaveLength(3);
    for (const sent of socket.sent) {
      const { messages, rest } = decodeFrames(sent);
      expect(messages).toHaveLength(1);
      expect(rest).toHaveLength(0);
      expect(sent.length).toBeLessThanOrEqual(RELAY_MAX_MESSAGE_BYTES);
    }
    expect(peer.plaintext[0]).toHaveLength(MAX_ATTACH_PLAINTEXT);
    expect(firstDifference(concatAll(peer.plaintext), payload)).toBe(-1);
    tunnel.close();
  });

  it("webrtc carrier chunks and reassembles 1 MiB", async () => {
    const keys = await keyPairs();
    const sessionId = "fxw1|4b0f1c9e-1d2a-4c55-9a0e-2b7f0c3d9e11";
    const channel = new FakeDataChannel("ferryx", true);
    const peer = responderPeer(keys, sessionId, (frame) => {
      for (let offset = 0; offset < frame.length; offset += DATA_CHANNEL_CHUNK_BYTES) {
        channel.deliver(frame.subarray(offset, offset + DATA_CHANNEL_CHUNK_BYTES));
      }
    });
    channel.onSend = (bytes) => peer.receive(bytes);
    channel.open();

    const tunnel = await openAccountTunnel({
      carrier: () => dataChannelCarrier(channel as unknown as RTCDataChannel),
      machineId: MACHINE_ID,
      enrollmentEpoch: EPOCH,
      machineAttachPublicKey: keys.machineAttachPublicKey,
      localKeyPair: keys.localKeyPair,
      sessionId,
    });

    // Client to host: every DataChannel message is at most 16 KiB and the host reassembles 1 MiB.
    const upstream = pattern(1024 * 1024);
    await tunnel.stream!.write(upstream);
    await peer.until((received) => received.reduce((total, bytes) => total + bytes.length, 0) === upstream.length);
    expect(channel.sent.length).toBeGreaterThan(64);
    expect(Math.max(...channel.sent.map((message) => message.length))).toBeLessThanOrEqual(DATA_CHANNEL_CHUNK_BYTES);
    expect(firstDifference(concatAll(peer.plaintext), upstream)).toBe(-1);

    // Host to client: 1 MiB in host-sized frames, cut into 16 KiB messages, reads back intact.
    const downstream = pattern(1024 * 1024).reverse();
    for (let offset = 0; offset < downstream.length; offset += MAX_ATTACH_FRAME) {
      const ciphertext = await peer.responder.encrypt(downstream.subarray(offset, offset + MAX_ATTACH_FRAME));
      const frame = encodeFrame(ciphertext);
      for (let at = 0; at < frame.length; at += DATA_CHANNEL_CHUNK_BYTES) {
        channel.deliver(frame.subarray(at, at + DATA_CHANNEL_CHUNK_BYTES));
      }
    }
    const received: Uint8Array[] = [];
    let total = 0;
    while (total < downstream.length) {
      const chunk = await tunnel.stream!.read();
      expect(chunk.length).toBeGreaterThan(0);
      received.push(chunk);
      total += chunk.length;
    }
    expect(firstDifference(concatAll(received), downstream)).toBe(-1);

    // Backpressure: above the high-water mark a write waits for `bufferedamountlow`.
    channel.bufferedAmount = DATA_CHANNEL_HIGH_WATER_BYTES + 1;
    const sentBefore = channel.sent.length;
    const forward = channel.onSend;
    const sentOne = new Promise<void>((resolve) => {
      channel.onSend = (bytes) => {
        forward?.(bytes);
        resolve();
      };
    });
    let written = false;
    const blocked = tunnel.stream!.write(pattern(10)).then(() => {
      written = true;
    });
    await sentOne;
    expect(channel.sent.length).toBe(sentBefore + 1);
    await Promise.resolve();
    expect(written).toBe(false);
    channel.bufferedAmount = 0;
    channel.dispatchEvent(new Event("bufferedamountlow"));
    await blocked;
    expect(written).toBe(true);
    tunnel.close();
  });
});
