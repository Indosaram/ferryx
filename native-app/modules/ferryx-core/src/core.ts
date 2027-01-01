// The typed API of the Rust cores, over the generated bindings that `index.ts` passes in. Nothing
// here runs the protocol: Rust does the handshake and the encryption.

export type CoreErrorCode =
  | "MACHINE_KEY_CHANGED"
  | "HANDSHAKE_FAILED"
  | "UNAUTHENTICATED"
  | "UNREACHABLE"
  | "TIMEOUT"
  | "INVALID_REQUEST"
  | "ATTACH_STORE_FAILED"
  | "ABORTED"
  | "INTERNAL";

export class FerryxCoreError extends Error {
  override readonly name = "FerryxCoreError";
  constructor(readonly code: CoreErrorCode, message: string) {
    super(message);
  }
}

/** Where a tunnel goes and which machine identity it must prove. */
export interface TunnelParams {
  machineId: string;
  sessionId: string;
  enrollmentEpoch: string;
  pinnedMachineAttachPublicKey: string;
  relayOrigin?: string;
  /** A direct `ws(s)://` route, preferred over the relay. */
  directWsUrl?: string;
}

export interface ProbeRequest {
  origin: string;
  machineId: string;
  enrollmentEpoch: string;
  machineAttachPublicKey: string;
  timeoutMs: number;
}

export interface ProvenRoute {
  rttMs: number;
  machineAttachPublicKey: string;
}

export interface OpenOptions {
  timeoutMs: number;
  signal?: AbortSignal;
}

export interface NativeTunnel {
  read(): Promise<ArrayBuffer | undefined>;
  write(bytes: ArrayBuffer): Promise<void>;
  close(): Promise<void>;
  uniffiDestroy(): void;
}

/** The transport Rust runs a handshake over when JavaScript owns it (a WebRTC data channel). */
export interface NativeByteCarrier {
  receive(): Promise<ArrayBuffer | undefined>;
  send(bytes: ArrayBuffer): Promise<void>;
  close(): void;
}

export interface NativeCore {
  openTunnel(params: TunnelParams, timeoutMs: number): Promise<NativeTunnel>;
  openTunnelOver(params: TunnelParams, carrier: NativeByteCarrier, timeoutMs: number): Promise<NativeTunnel>;
  probeDirectRoute(request: ProbeRequest): Promise<ProvenRoute>;
  attachPublicKey(): Promise<string>;
  forgetMachineKey(machineId: string): Promise<void>;
  x25519(privateKey: ArrayBuffer, publicKey: ArrayBuffer): ArrayBuffer;
  /** The code of a typed error of the bindings, or null for anything else. */
  errorCode(error: unknown): CoreErrorCode | null;
}

/** Unfinished writes a tunnel holds before it gives up; a stalled link would grow them without end. */
export const MAX_WRITE_QUEUE_BYTES = 32 * 1024 * 1024;

/**
 * Makes `settings.reload` end the tunnels first: the native side outlives the JavaScript. A reload
 * the native dev menu starts does not come through here.
 */
export function closeBeforeReload(settings: { reload(reason?: string): void }, closeAll: () => Promise<void>) {
  const reload = settings.reload.bind(settings);
  settings.reload = (reason) => {
    const go = () => reload(reason);
    closeAll().then(go, go);
  };
}

/** The bytes of `view` alone; copies only when it is a part of a larger buffer. */
function exactBuffer(view: Uint8Array): ArrayBuffer {
  const { buffer, byteOffset, byteLength } = view;
  if (buffer instanceof ArrayBuffer && byteOffset === 0 && byteLength === buffer.byteLength) return buffer;
  return view.slice().buffer as ArrayBuffer;
}

/**
 * The decrypted byte stream to one machine. `close` may be called at any time and any number of
 * times; it ends pending reads and writes and frees the native object. Always close a tunnel:
 * garbage collection is not a way to end one.
 */
export interface FerryxTunnel {
  /**
   * The next bytes; empty once the machine has finished the stream or the tunnel was closed. A
   * stream that broke rejects, on this read and on every later one.
   */
  read(): Promise<Uint8Array>;
  write(bytes: Uint8Array): Promise<void>;
  close(): Promise<void>;
  readonly isClosed: boolean;
}

export function createFerryxCore(native: NativeCore) {
  /** Open tunnels and tunnels still opening, each with what ends it. */
  const live = new Set<() => Promise<void>>();

  function typed(error: unknown): FerryxCoreError {
    if (error instanceof FerryxCoreError) return error;
    const code = native.errorCode(error);
    const message = error instanceof Error ? error.message : String(error);
    return new FerryxCoreError(code ?? "INTERNAL", code ?? message);
  }

  async function call<T>(work: () => Promise<T>): Promise<T> {
    try {
      return await work();
    } catch (error) {
      throw typed(error);
    }
  }

  function wrap(handle: NativeTunnel): FerryxTunnel {
    let ended = false;
    let failure: FerryxCoreError | null = null;
    let closing: Promise<void> | null = null;
    let queuedBytes = 0;
    const close = () => {
      live.delete(close);
      closing ??= call(() => handle.close()).finally(() => handle.uniffiDestroy());
      return closing;
    };
    /** A broken stream is over for good: keep why, and free the native object. */
    const fail = (error: FerryxCoreError) => {
      failure ??= error;
      close().catch(() => {});
      return failure;
    };
    live.add(close);
    return {
      async read() {
        if (failure) throw failure;
        if (closing || ended) return new Uint8Array(0);
        let bytes: ArrayBuffer | undefined;
        try {
          // A frame may carry no bytes; only the missing value ends the stream.
          do bytes = await handle.read();
          while (bytes?.byteLength === 0 && !closing && !failure);
        } catch (error) {
          if (failure) throw failure;
          if (closing) return new Uint8Array(0);
          throw fail(typed(error));
        }
        if (bytes !== undefined) return new Uint8Array(bytes);
        // An end that arrives after another read failed is not the machine finishing the stream.
        if (failure) throw failure;
        ended = true;
        return new Uint8Array(0);
      },
      async write(bytes) {
        if (closing) throw failure ?? new FerryxCoreError("UNREACHABLE", "the tunnel is closed");
        if (queuedBytes > 0 && queuedBytes + bytes.byteLength > MAX_WRITE_QUEUE_BYTES) {
          throw fail(new FerryxCoreError("UNREACHABLE", "too many writes are waiting on the tunnel"));
        }
        // Taken now: the caller may reuse its buffer while the write waits.
        const buffer = exactBuffer(bytes);
        queuedBytes += buffer.byteLength;
        try {
          // Not behind an await: the writes go out in the order of these calls.
          await call(() => handle.write(buffer));
        } finally {
          queuedBytes -= buffer.byteLength;
        }
      },
      close,
      get isClosed() {
        return ended || failure !== null || closing !== null;
      },
    };
  }

  /** An abort rejects at once; a tunnel that still opens afterwards is closed. */
  function open(start: () => Promise<NativeTunnel>, signal?: AbortSignal, abandon?: () => void): Promise<FerryxTunnel> {
    const aborted = () => new FerryxCoreError("ABORTED", "opening the tunnel was cancelled");
    if (signal?.aborted) {
      abandon?.();
      return Promise.reject(aborted());
    }
    return new Promise((resolve, reject) => {
      let cancelled = false;
      const onAbort = async () => {
        cancelled = true;
        live.delete(onAbort);
        abandon?.();
        reject(aborted());
      };
      live.add(onAbort);
      signal?.addEventListener("abort", onAbort, { once: true });
      call(start).then(
        (handle) => {
          signal?.removeEventListener("abort", onAbort);
          live.delete(onAbort);
          const tunnel = wrap(handle);
          if (cancelled) tunnel.close().catch(() => {});
          else resolve(tunnel);
        },
        (error) => {
          signal?.removeEventListener("abort", onAbort);
          live.delete(onAbort);
          reject(error);
        },
      );
    });
  }

  return {
    openTunnel: (params: TunnelParams, { timeoutMs, signal }: OpenOptions) =>
      open(() => native.openTunnel(params, timeoutMs), signal),
    openTunnelOver: (params: TunnelParams, carrier: NativeByteCarrier, { timeoutMs, signal }: OpenOptions) =>
      // Closing the carrier ends a handshake that is waiting on it.
      open(() => native.openTunnelOver(params, carrier, timeoutMs), signal, () => carrier.close()),
    /**
     * Ends every tunnel, open or opening. Call it before reloading the JavaScript: the native side
     * outlives it, and each tunnel over a carrier holds a thread until it is closed.
     */
    async closeAll(): Promise<void> {
      await Promise.all([...live].map((end) => end()));
    },
    probeDirectRoute: (request: ProbeRequest) => call(() => native.probeDirectRoute(request)),
    attachPublicKey: () => call(() => native.attachPublicKey()),
    forgetMachineKey: (machineId: string) => call(() => native.forgetMachineKey(machineId)),
    x25519(privateKey: Uint8Array, publicKey: Uint8Array): Uint8Array {
      try {
        return new Uint8Array(native.x25519(exactBuffer(privateKey), exactBuffer(publicKey)));
      } catch (error) {
        throw typed(error);
      }
    },
  };
}

export type FerryxCore = ReturnType<typeof createFerryxCore>;
