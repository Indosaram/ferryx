import {
  encodeFrame,
  FrameDecoder,
  attachPrologue,
  createNoiseInitiator,
  MAX_ATTACH_PLAINTEXT,
  type NoiseInitiatorConfig,
} from "./attachFraming";
import { createNoisePrimitives } from "./noisePrimitives";
import { webCrypto } from "./platformPorts";
import { base64ToBytes, sliceBytes } from "@ferryx/remote-core/bytes";
import * as directRoute from "@ferryx/remote-core/nativeDirectRoute";
import {
  attachTunnelRefusalCode,
  AttachTunnelRefusedError,
  TunnelError,
  type TunnelByteStream,
  type TunnelCarrier,
  type TunnelCloseEvent,
  type TunnelTransport,
} from "@ferryx/remote-core/tunnel";
import * as tunnelTransport from "@ferryx/remote-core/tunnelTransport";
import { detectDirectRuntime, type DirectRouteDecision, type DirectRuntime } from "../lib/directPathUpgrade";

/**
 * The browser half of a machine tunnel: the Noise IK attach that turns a carrier into the byte
 * stream every other layer runs on. Everything above and beside it is in `@ferryx/remote-core`
 * and re-exported here.
 */
export * from "@ferryx/remote-core/tunnel";
export {
  DEFAULT_TUNNEL_REQUEST_TIMEOUT_MS,
  MAX_TUNNEL_RESPONSE_BODY_BYTES,
  MAX_TUNNEL_RESPONSE_HEADER_BYTES,
  MAX_TUNNEL_WS_MESSAGE_BYTES,
  MAX_WS_CONTROL_PAYLOAD,
  SOCKET_ANSWER_MS,
  SOCKET_QUIET_MS,
  SOCKET_TIMER_SLACK_MS,
} from "@ferryx/remote-core/tunnelTransport";
export {
  NATIVE_DIRECT_PROBE_COMMAND,
  nativeProbeRoute,
  type NativeDirectProbe,
  type NativeDirectProbeRequest,
  type NativeDirectProbeResponse,
} from "@ferryx/remote-core/nativeDirectRoute";

/** HTTP and WebSocket over `stream`, with the browser's crypto; see the package's function. */
export function createTunnelTransport(stream: TunnelByteStream, onSilent?: () => void): TunnelTransport {
  return tunnelTransport.createTunnelTransport(stream, { crypto: webCrypto, onSilent });
}

/** Today's relay carrier: the browser WebSocket, with every frame sent exactly as before. */
export function webSocketCarrier(socketUrl: string): TunnelCarrier {
  const ws = new WebSocket(socketUrl);
  ws.binaryType = "arraybuffer";
  return {
    listen(events) {
      ws.onopen = () => events.open();
      ws.onmessage = (event) => events.message(event.data);
      // A browser WebSocket error event carries no detail; String(event) would only say "[object Event]".
      ws.onerror = () => events.error("WebSocket connection failed");
      ws.onclose = (event: TunnelCloseEvent) => events.close(event);
    },
    send: (frame) => ws.send(frame),
    close: () => ws.close(),
  };
}

export interface OpenAccountTunnelOpts {
  /** The relay attach socket; required unless `carrier` supplies another carrier. */
  socketUrl?: string;
  /** Opens the carrier the attach handshake runs on; defaults to a WebSocket to `socketUrl`. */
  carrier?: () => TunnelCarrier;
  machineId: string;
  enrollmentEpoch: string;
  machineAttachPublicKey: string;
  localKeyPair: {
    publicKey: string;
    privateKey: string;
  };
  /**
   * Session ID for the attach channel prologue.
   *
   * REQUIRED: For phone / browser connections through the relay opaque tunnel
   * (wss://<relay>/tunnel/opaque/{sessionId}), the session ID is allocated by the relay
   * and must match the session ID used by the daemon's paired responder half in
   * its prologue: `ferryx-attach-v1:{machineId}:{sessionId}:{enrollmentEpoch}`.
   * (The literal string "direct" was only used for direct /api/v1/attach machine connections).
   */
  sessionId: string;
  /** Gives up the handshake; an open tunnel is not affected. */
  signal?: AbortSignal;
  /** Watches each WebSocket of the tunnel for silence; see createTunnelTransport. */
  onSilent?: () => void;
}

export async function openAccountTunnel(
  opts: OpenAccountTunnelOpts,
): Promise<{ transport: TunnelTransport; stream?: TunnelByteStream; close(): void }> {
  if (!opts.socketUrl && !opts.carrier) {
    throw new TunnelError("MISSING_SOCKET_URL", "socketUrl is required");
  }
  if (!opts.machineId) {
    throw new TunnelError("MISSING_MACHINE_ID", "machineId is required");
  }
  if (!opts.sessionId) {
    throw new TunnelError("MISSING_SESSION_ID", "sessionId is required");
  }
  if (!opts.enrollmentEpoch) {
    throw new TunnelError("MISSING_ENROLLMENT_EPOCH", "enrollmentEpoch is required");
  }

  let localPriv: Uint8Array;
  let localPub: Uint8Array;
  let remotePub: Uint8Array;

  try {
    if (!opts.localKeyPair?.privateKey || !opts.localKeyPair?.publicKey || !opts.machineAttachPublicKey) {
      throw new TunnelError("MISSING_KEYS", "localKeyPair (publicKey, privateKey) and machineAttachPublicKey are required");
    }
    localPriv = base64ToBytes(opts.localKeyPair.privateKey);
    localPub = base64ToBytes(opts.localKeyPair.publicKey);
    remotePub = base64ToBytes(opts.machineAttachPublicKey);

    if (localPriv.length !== 32 || localPub.length !== 32 || remotePub.length !== 32) {
      throw new TunnelError("INVALID_KEY_LENGTH", "X25519 keys must be exactly 32 bytes");
    }
  } catch (err) {
    throw new TunnelError("ATTACH_KEY_INVALID", err instanceof Error ? err.message : String(err));
  }

  const prologue = attachPrologue(opts.machineId, opts.sessionId, opts.enrollmentEpoch);
  const primitives = createNoisePrimitives();
  const config: NoiseInitiatorConfig = {
    localPrivateKey: localPriv,
    remotePublicKey: remotePub,
    prologue,
  };

  const initiator = createNoiseInitiator(primitives, config);

  opts.signal?.throwIfAborted();
  const ws = opts.carrier ? opts.carrier() : webSocketCarrier(opts.socketUrl!);

  const HANDSHAKE_TIMEOUT_MS = 10000;

  let handshakeComplete = false;
  let timeoutId: ReturnType<typeof setTimeout> | null = null;

  const incomingQueue: Uint8Array[] = [];
  let pendingReadResolve: ((bytes: Uint8Array) => void) | null = null;
  let pendingReadReject: ((err: Error) => void) | null = null;
  let isClosed = false;
  let socketError: Error | null = null;
  const rxDecoder = new FrameDecoder();
  // Every inbound event (message, error, close) runs on this chain so plaintext reaches
  // readers in arrival order even if AEAD decrypts settle out of order, and a close or
  // error never overtakes a message that arrived before it.
  let incomingChain: Promise<void> = Promise.resolve();

  function enqueueIncoming(task: () => Promise<void> | void) {
    incomingChain = incomingChain.then(task).catch((err) => {
      failTerminal(err instanceof Error ? err : new Error(String(err)));
    });
  }

  /**
   * The one terminal path after the handshake: records the first error, marks the stream
   * closed, closes the socket, and wakes a pending read (rejecting it when an error caused
   * the termination, otherwise resolving it with EOF).
   */
  function failTerminal(err: Error | null) {
    if (err && !socketError) socketError = err;
    if (isClosed) return;
    isClosed = true;
    rxDecoder.clear();
    try {
      ws.close();
    } catch {
      // The socket is already closing; nothing else to release.
    }
    const resolve = pendingReadResolve;
    const reject = pendingReadReject;
    pendingReadResolve = null;
    pendingReadReject = null;
    if (socketError) {
      reject?.(socketError);
    } else {
      resolve?.(new Uint8Array(0));
    }
  }

  function pushPlaintext(bytes: Uint8Array) {
    if (bytes.length === 0) return;
    if (pendingReadResolve) {
      const resolve = pendingReadResolve;
      pendingReadResolve = null;
      pendingReadReject = null;
      resolve(bytes);
    } else {
      incomingQueue.push(bytes);
    }
  }

  async function handleIncomingEncryptedBytes(raw: Uint8Array) {
    if (isClosed) return;
    rxDecoder.push(raw);
    const messages = rxDecoder.pullFrames();
    for (const ciphertext of messages) {
      const plaintext = await initiator.decrypt(ciphertext);
      pushPlaintext(plaintext);
    }
  }

  await new Promise<void>((resolve, reject) => {
    timeoutId = setTimeout(() => {
      if (!handshakeComplete) {
        ws.close();
        reject(new TunnelError("HANDSHAKE_TIMEOUT", "handshake timed out after 10000ms"));
      }
    }, HANDSHAKE_TIMEOUT_MS);
    opts.signal?.addEventListener("abort", () => {
      if (handshakeComplete) return;
      if (timeoutId) clearTimeout(timeoutId);
      ws.close();
      reject(new TunnelError("HANDSHAKE_ABORTED", "the caller gave up the handshake"));
    }, { once: true });

    const onOpen = async () => {
      try {
        const msg1 = await initiator.createHandshakeMessage1();
        const frame1 = encodeFrame(msg1);
        ws.send(frame1);
      } catch (err) {
        if (timeoutId) clearTimeout(timeoutId);
        ws.close();
        reject(err instanceof Error ? err : new Error(String(err)));
      }
    };

    const onMessage = (data: ArrayBuffer | string) => {
      if (handshakeComplete) {
        if (typeof data === "string") {
          enqueueIncoming(() => {
            throw new TunnelError("NON_BINARY_MESSAGE", "received non-binary WebSocket message");
          });
          return;
        }
        const bytes = new Uint8Array(data);
        enqueueIncoming(() => handleIncomingEncryptedBytes(bytes));
        return;
      }
      enqueueIncoming(() => handleHandshakeMessage(data));
    };

    const handleHandshakeMessage = async (data: ArrayBuffer | string) => {
      if (handshakeComplete) {
        // A message queued behind message 2 is ordinary transport data.
        if (typeof data === "string") {
          throw new TunnelError("NON_BINARY_MESSAGE", "received non-binary WebSocket message");
        }
        await handleIncomingEncryptedBytes(new Uint8Array(data));
        return;
      }
      if (typeof data === "string") {
        if (timeoutId) clearTimeout(timeoutId);
        ws.close();
        reject(new TunnelError("NON_BINARY_MESSAGE", "received non-binary WebSocket message during handshake"));
        return;
      }

      rxDecoder.push(new Uint8Array(data));
      try {
        const msg2 = rxDecoder.pullFrame();
        if (msg2 !== null) {
          await initiator.processHandshakeMessage2(msg2);
          handshakeComplete = true;
          if (timeoutId) clearTimeout(timeoutId);

          const trailing = rxDecoder.pullFrames();
          for (const ct of trailing) {
            const pt = await initiator.decrypt(ct);
            pushPlaintext(pt);
          }

          resolve();
        }
      } catch (err) {
        if (timeoutId) clearTimeout(timeoutId);
        rxDecoder.clear();
        ws.close();
        reject(err instanceof Error ? err : new Error(String(err)));
      }
    };

    const onError = (detail: string) => {
      const err = new TunnelError("WEBSOCKET_ERROR", detail);
      if (!handshakeComplete) {
        if (timeoutId) clearTimeout(timeoutId);
        socketError = err;
        reject(err);
        return;
      }
      enqueueIncoming(() => failTerminal(err));
    };

    const onClose = (event: TunnelCloseEvent) => {
      if (!handshakeComplete) {
        if (timeoutId) clearTimeout(timeoutId);
        isClosed = true;
        const refusal = attachTunnelRefusalCode(event);
        reject(
          refusal
            ? new AttachTunnelRefusedError(refusal)
            : new TunnelError("PREMATURE_CLOSE", "socket closed before handshake completed"),
        );
        return;
      }
      enqueueIncoming(() => failTerminal(null));
    };

    ws.listen({ open: onOpen, message: onMessage, error: onError, close: onClose });
  });
  if (opts.signal?.aborted) {
    ws.close();
    throw new TunnelError("HANDSHAKE_ABORTED", "the caller gave up the handshake");
  }

  const tunnelByteStream: TunnelByteStream = {
    get isClosed(): boolean {
      return isClosed;
    },
    async write(plaintext: Uint8Array): Promise<void> {
      if (isClosed) {
        throw new TunnelError("STREAM_CLOSED", "cannot write to closed stream");
      }
      if (plaintext.length === 0) return;

      let offset = 0;
      while (offset < plaintext.length) {
        const chunkSize = Math.min(plaintext.length - offset, MAX_ATTACH_PLAINTEXT);
        const chunk = sliceBytes(plaintext, offset, offset + chunkSize);
        offset += chunkSize;

        const ciphertext = await initiator.encrypt(chunk);
        const frame = encodeFrame(ciphertext);
        ws.send(frame);
        if (ws.drain) await ws.drain();
      }
    },

    async read(): Promise<Uint8Array> {
      if (incomingQueue.length > 0) {
        return incomingQueue.shift()!;
      }
      if (socketError) {
        throw socketError;
      }
      if (isClosed) {
        return new Uint8Array(0);
      }
      return new Promise<Uint8Array>((resolve, reject) => {
        pendingReadResolve = resolve;
        pendingReadReject = reject;
      });
    },

    close(): void {
      failTerminal(null);
    },
  };

  const transport = createTunnelTransport(tunnelByteStream, opts.onSilent);
  return {
    transport,
    stream: tunnelByteStream,
    close: () => tunnelByteStream.close(),
  };
}

type InvokeFn = (command: string, args: Record<string, unknown>) => Promise<unknown>;

/**
 * The production adapter: invokes `native_direct_probe`. Tauri cannot cancel an in-flight
 * command, so an abort settles the probe immediately and the late native answer is ignored.
 */
export function createTauriNativeDirectProbe(invokeFn?: InvokeFn): directRoute.NativeDirectProbe {
  return async (request, signal) => {
    const invoke: InvokeFn = invokeFn ?? (await import("@tauri-apps/api/core")).invoke;
    if (signal.aborted) return { ok: false, code: "TIMEOUT" };
    return new Promise<directRoute.NativeDirectProbeResponse>((resolve) => {
      const onAbort = () => resolve({ ok: false, code: "TIMEOUT" });
      signal.addEventListener("abort", onAbort, { once: true });
      invoke(directRoute.NATIVE_DIRECT_PROBE_COMMAND, { request }).then(
        (answer) => {
          signal.removeEventListener("abort", onAbort);
          resolve(answer as directRoute.NativeDirectProbeResponse);
        },
        (error: unknown) => {
          signal.removeEventListener("abort", onAbort);
          const code = (error as { code?: unknown })?.code;
          resolve({ ok: false, code: typeof code === "string" ? code : "UNREACHABLE" });
        },
      );
    });
  };
}

export interface NativeDirectRouteRaceOptions
  extends Omit<directRoute.NativeDirectRouteRaceOptions, "runtime" | "nativeDirectProbe"> {
  runtime?: DirectRuntime;
  /** Injectable for tests; defaults to the `native_direct_probe` Tauri command. */
  nativeDirectProbe?: directRoute.NativeDirectProbe;
}

/**
 * Races the host's direct routes through the native Noise IK probe. The web/PWA runtime never
 * reaches the probe (see `raceAuthenticatedDirectRoute`), so the Tauri module is loaded only in
 * the native shell.
 */
export function raceNativeDirectRoute(options: NativeDirectRouteRaceOptions): Promise<DirectRouteDecision> {
  return directRoute.raceNativeDirectRoute({
    ...options,
    runtime: options.runtime ?? detectDirectRuntime(),
    nativeDirectProbe: options.nativeDirectProbe ?? createTauriNativeDirectProbe(),
  });
}
