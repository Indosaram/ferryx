/**
 * FXMUX1 client: many gateway byte streams over one Noise-encrypted attach stream, the client half
 * of `crates/ferryx-remote-core/src/relay_mux.rs`. The WebRTC direct path opens one DataChannel per machine
 * and carries every HTTP request and WebSocket of that machine on it, instead of one host session
 * per socket.
 *
 * Every decrypted Noise message is exactly one mux frame: `u32 BE channel | u8 kind | payload`.
 * `TunnelByteStream.write` encrypts at most `MAX_ATTACH_PLAINTEXT` bytes as one message and `read`
 * yields one decrypted message, so a frame never spans two messages.
 */
import { systemClock, type ClockPort } from "./ports";
import { TunnelError, type TunnelByteStream } from "./tunnel";

export const RELAY_MUX_HELLO = new TextEncoder().encode("FXMUX1\r\n");
export const RELAY_MUX_HELLO_OK = new TextEncoder().encode("FXMUX1OK\r\n");
/** Largest Data payload, as the host chunks its own. */
export const RELAY_MUX_SEGMENT = 32 * 1024;
export const RELAY_MUX_PING_INTERVAL_MS = 15_000;
/** No inbound frame for this long means the carrier is gone even if it never said so. */
export const RELAY_MUX_SILENCE_LIMIT_MS = 45_000;
export const RELAY_MUX_HELLO_TIMEOUT_MS = 10_000;
/**
 * Unread bytes one channel may hold, the host's `INBOUND_HIGH_WATER` (`webrtc_direct.rs`) for the
 * same direction. FXMUX1 has no credit window and DataChannel `message` events cannot be paused,
 * so a channel whose reader falls this far behind is closed with `MUX_CHANNEL_OVERFLOW` instead of
 * buffering without bound; the other channels and the session carry on.
 */
export const RELAY_MUX_CHANNEL_HIGH_WATER = 1024 * 1024;

const MUX_HEADER_BYTES = 5;

export const MuxKind = { Open: 1, Data: 2, Close: 3, Ping: 4, Pong: 5 } as const;
type MuxKindValue = (typeof MuxKind)[keyof typeof MuxKind];

export function encodeMuxFrame(channel: number, kind: MuxKindValue, payload: Uint8Array = new Uint8Array(0)): Uint8Array {
  const frame = new Uint8Array(MUX_HEADER_BYTES + payload.length);
  new DataView(frame.buffer).setUint32(0, channel, false);
  frame[4] = kind;
  frame.set(payload, MUX_HEADER_BYTES);
  return frame;
}

export function decodeMuxFrame(bytes: Uint8Array): { channel: number; kind: MuxKindValue; payload: Uint8Array } | null {
  if (bytes.length < MUX_HEADER_BYTES) return null;
  const kind = bytes[4];
  if (kind < MuxKind.Open || kind > MuxKind.Pong) return null;
  const channel = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength).getUint32(0, false);
  return { channel, kind: kind as MuxKindValue, payload: bytes.subarray(MUX_HEADER_BYTES) };
}

export interface TunnelMux {
  /** A fresh gateway connection on the host, as its own byte stream. */
  openChannel(): TunnelByteStream;
  /** Resolves once the session is over, with the error that ended it (null for a clean close). */
  readonly closed: Promise<Error | null>;
  readonly isClosed: boolean;
  close(): void;
}

interface ChannelState {
  queue: Uint8Array[];
  queuedBytes: number;
  waiter: { resolve: (bytes: Uint8Array) => void; reject: (error: Error) => void } | null;
  remoteClosed: boolean;
  localClosed: boolean;
  /** Set when the channel was closed for overflowing its queue; `read` rejects with it. */
  error: Error | null;
}

function equalBytes(a: Uint8Array, b: Uint8Array): boolean {
  if (a.length !== b.length) return false;
  for (let i = 0; i < a.length; i += 1) if (a[i] !== b[i]) return false;
  return true;
}

export interface TunnelMuxOptions {
  pingIntervalMs?: number;
  silenceLimitMs?: number;
  helloTimeoutMs?: number;
  clock?: ClockPort;
}

/**
 * Sends `FXMUX1`, waits for `FXMUX1OK` and runs the client side of the mux on `stream`. A host
 * that answers anything else (an old host forwards the hello to HTTP and answers 400) is refused
 * with `MUX_UNSUPPORTED`, and the stream is closed.
 */
export async function openTunnelMux(stream: TunnelByteStream, options: TunnelMuxOptions = {}): Promise<TunnelMux> {
  const clock = options.clock ?? systemClock;
  const pingIntervalMs = options.pingIntervalMs ?? RELAY_MUX_PING_INTERVAL_MS;
  const silenceLimitMs = options.silenceLimitMs ?? RELAY_MUX_SILENCE_LIMIT_MS;
  await stream.write(RELAY_MUX_HELLO);
  let cancelHello: () => void = () => {};
  const reply = await Promise.race([
    stream.read(),
    new Promise<null>((resolve) => {
      cancelHello = clock.after(options.helloTimeoutMs ?? RELAY_MUX_HELLO_TIMEOUT_MS, () => resolve(null));
    }),
  ]).finally(() => cancelHello());
  if (reply === null || !equalBytes(reply, RELAY_MUX_HELLO_OK)) {
    stream.close();
    throw new TunnelError("MUX_UNSUPPORTED", reply === null ? "no FXMUX1 answer in time" : "host did not acknowledge FXMUX1");
  }

  const channels = new Map<number, ChannelState>();
  let nextChannel = 1;
  let ended = false;
  let endError: Error | null = null;
  let resolveClosed!: (error: Error | null) => void;
  const closed = new Promise<Error | null>((resolve) => {
    resolveClosed = resolve;
  });
  let lastInbound = clock.now();
  // Frames go out one at a time so a channel's Data never overtakes its Open.
  let writeChain: Promise<void> = Promise.resolve();

  const end = (error: Error | null) => {
    if (ended) return;
    ended = true;
    endError = error;
    stopPing();
    stream.close();
    for (const state of channels.values()) {
      state.remoteClosed = true;
      const waiter = state.waiter;
      state.waiter = null;
      if (waiter) {
        if (error) waiter.reject(error);
        else waiter.resolve(new Uint8Array(0));
      }
    }
    channels.clear();
    resolveClosed(error);
  };

  const send = (frame: Uint8Array): Promise<void> => {
    const next = writeChain.then(() => {
      if (ended) throw endError ?? new TunnelError("STREAM_CLOSED", "mux session closed");
      return stream.write(frame);
    });
    writeChain = next.catch((error: unknown) => {
      end(error instanceof Error ? error : new Error(String(error)));
    });
    return next;
  };

  const stopPing = clock.every(pingIntervalMs, () => {
    if (clock.now() - lastInbound >= silenceLimitMs) {
      end(new TunnelError("MUX_SILENT", `no frame from the host for ${silenceLimitMs}ms`));
      return;
    }
    void send(encodeMuxFrame(0, MuxKind.Ping)).catch(() => {});
  });

  const deliver = (id: number, state: ChannelState, bytes: Uint8Array) => {
    if (state.error) return;
    if (state.waiter) {
      const waiter = state.waiter;
      state.waiter = null;
      waiter.resolve(bytes);
    } else if (state.queuedBytes + bytes.length > RELAY_MUX_CHANNEL_HIGH_WATER) {
      // Fail this channel locally rather than drop bytes from the middle of its stream, and send
      // Close. FXMUX1 Close is a half-close on the host (it stops writing to the gateway), so Data
      // the host still sends for this channel is discarded here, not buffered.
      state.queue = [];
      state.queuedBytes = 0;
      state.error = new TunnelError(
        "MUX_CHANNEL_OVERFLOW",
        `channel ${id} held more than ${RELAY_MUX_CHANNEL_HIGH_WATER} unread bytes`,
      );
      state.remoteClosed = true;
      if (state.localClosed) channels.delete(id);
      else void send(encodeMuxFrame(id, MuxKind.Close)).catch(() => {});
    } else {
      state.queue.push(bytes);
      state.queuedBytes += bytes.length;
    }
  };

  void (async () => {
    try {
      for (;;) {
        const message = await stream.read();
        if (message.length === 0) {
          end(null);
          return;
        }
        lastInbound = clock.now();
        const frame = decodeMuxFrame(message);
        if (!frame) {
          end(new TunnelError("MUX_PROTOCOL", "malformed mux frame"));
          return;
        }
        if (frame.kind === MuxKind.Ping) {
          void send(encodeMuxFrame(0, MuxKind.Pong, frame.payload)).catch(() => {});
          continue;
        }
        const state = channels.get(frame.channel);
        if (!state) continue;
        if (frame.kind === MuxKind.Data) {
          if (!state.remoteClosed && frame.payload.length > 0) deliver(frame.channel, state, frame.payload);
        } else if (frame.kind === MuxKind.Close) {
          state.remoteClosed = true;
          deliver(frame.channel, state, new Uint8Array(0));
          if (state.localClosed) channels.delete(frame.channel);
        }
      }
    } catch (error) {
      end(error instanceof Error ? error : new Error(String(error)));
    }
  })();

  return {
    openChannel(): TunnelByteStream {
      if (ended) throw endError ?? new TunnelError("STREAM_CLOSED", "mux session closed");
      const id = nextChannel;
      nextChannel += 1;
      const state: ChannelState = {
        queue: [],
        queuedBytes: 0,
        waiter: null,
        remoteClosed: false,
        localClosed: false,
        error: null,
      };
      channels.set(id, state);
      void send(encodeMuxFrame(id, MuxKind.Open)).catch(() => {});
      const closeLocal = () => {
        if (state.localClosed) return;
        state.localClosed = true;
        if (state.remoteClosed) channels.delete(id);
        else if (!ended) void send(encodeMuxFrame(id, MuxKind.Close)).catch(() => {});
        const waiter = state.waiter;
        state.waiter = null;
        waiter?.resolve(new Uint8Array(0));
      };
      return {
        async write(bytes: Uint8Array): Promise<void> {
          if (state.localClosed || state.remoteClosed || ended) {
            throw new TunnelError("STREAM_CLOSED", "cannot write to closed stream");
          }
          for (let offset = 0; offset < bytes.length; offset += RELAY_MUX_SEGMENT) {
            await send(encodeMuxFrame(id, MuxKind.Data, bytes.subarray(offset, offset + RELAY_MUX_SEGMENT)));
          }
        },
        read(): Promise<Uint8Array> {
          const queued = state.queue.shift();
          if (queued) {
            state.queuedBytes -= queued.length;
            return Promise.resolve(queued);
          }
          if (state.error && !state.localClosed) return Promise.reject(state.error);
          if (state.localClosed || state.remoteClosed) {
            return endError && !state.localClosed ? Promise.reject(endError) : Promise.resolve(new Uint8Array(0));
          }
          return new Promise((resolve, reject) => {
            state.waiter = { resolve, reject };
          });
        },
        close: closeLocal,
        get isClosed(): boolean {
          return state.localClosed || state.remoteClosed || ended;
        },
      };
    },
    closed,
    get isClosed(): boolean {
      return ended;
    },
    close(): void {
      end(null);
    },
  };
}
