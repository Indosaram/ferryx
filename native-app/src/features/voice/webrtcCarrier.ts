import type { Clock, RandomBytesProvider, TimerHandle } from "./clock";
import {
  DirectPathError,
  type CarrierCloseEvent,
  type CarrierEvents,
  type CarrierStateSnapshot,
  type DataChannelLike,
  type DirectRouteFailureReason,
  type IceServerConfig,
  type PeerConnectionFactory,
  type PeerConnectionLike,
  type RelayFetchTransport,
  type WebRtcAnswer,
  type WebRtcOffer,
} from "./webrtcCarrierTypes";

export const WEBRTC_OFFER_PATH = "/api/v1/direct/webrtc/offer";
export const DATA_CHANNEL_LABEL = "ferryx";
export const DATA_CHANNEL_CHUNK_BYTES = 16 * 1024;
export const DATA_CHANNEL_HIGH_WATER_BYTES = 1024 * 1024;
export const DATA_CHANNEL_LOW_WATER_BYTES = 256 * 1024;
export const ICE_GATHER_BUDGET_MS = 1500;
export const CARRIER_CLOSE_CODE = 1006;

/**
 * CHECK: Offer POST timeout and ICE disconnected grace period are NOT SHOWN in
 * the contract (the contract notes their absence as defects). Defaults can be
 * overridden via negotiation options.
 */
export const DEFAULT_OFFER_TIMEOUT_MS = 10_000;
export const DEFAULT_ICE_DISCONNECTED_GRACE_MS = 5_000;
export const DEFAULT_MAX_PENDING_FRAMES = 64;

export function isWebRtcAvailable(
  globalObj: { readonly RTCPeerConnection?: unknown } = globalThis,
): boolean {
  return typeof globalObj.RTCPeerConnection === "function";
}

const BASE64URL_ALPHABET =
  "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

export function encodeBase64Url(bytes: Uint8Array): string {
  let output = "";
  let i = 0;
  for (; i + 2 < bytes.length; i += 3) {
    const n = (bytes[i]! << 16) | (bytes[i + 1]! << 8) | bytes[i + 2]!;
    output +=
      BASE64URL_ALPHABET[(n >>> 18) & 63]! +
      BASE64URL_ALPHABET[(n >>> 12) & 63]! +
      BASE64URL_ALPHABET[(n >>> 6) & 63]! +
      BASE64URL_ALPHABET[n & 63]!;
  }
  const remaining = bytes.length - i;
  if (remaining === 1) {
    const n = bytes[i]! << 16;
    output +=
      BASE64URL_ALPHABET[(n >>> 18) & 63]! +
      BASE64URL_ALPHABET[(n >>> 12) & 63]!;
  } else if (remaining === 2) {
    const n = (bytes[i]! << 16) | (bytes[i + 1]! << 8);
    output +=
      BASE64URL_ALPHABET[(n >>> 18) & 63]! +
      BASE64URL_ALPHABET[(n >>> 12) & 63]! +
      BASE64URL_ALPHABET[(n >>> 6) & 63]!;
  }
  return output;
}

export function createSessionNonce(random: RandomBytesProvider): string {
  const bytes = random.getRandomBytes(16);
  if (bytes.length !== 16) {
    throw new DirectPathError(
      "attach_failed",
      `Expected 16 random bytes for sessionNonce, got ${bytes.length}`,
    );
  }
  return encodeBase64Url(bytes);
}

/**
 * Maps non-2xx offer responses to a route failure reason per the contract.
 * CHECK: Precedence checks `details.reason === "udp_blocked"` before HTTP 429/402
 * and `code`, matching the contract's order.
 */
export function mapOfferRefusalReason(
  status: number,
  body: unknown,
): DirectRouteFailureReason {
  if (typeof body === "object" && body !== null) {
    const record = body as Record<string, unknown>;
    const details = record["details"];
    if (
      typeof details === "object" &&
      details !== null &&
      (details as Record<string, unknown>)["reason"] === "udp_blocked"
    ) {
      return "udp_blocked";
    }
    const code = record["code"];
    if (code === "CAPACITY_EXCEEDED" || status === 429) {
      return "capacity";
    }
    if (code === "REMOTE_SUSPENDED" || status === 402) {
      return "suspended";
    }
  } else {
    if (status === 429) {
      return "capacity";
    }
    if (status === 402) {
      return "suspended";
    }
  }
  return "offer_refused";
}

export function parseWebRtcAnswer(raw: unknown): WebRtcAnswer {
  if (typeof raw !== "object" || raw === null) {
    throw new DirectPathError("offer_refused", "WebRTC offer answer is malformed");
  }
  const record = raw as Record<string, unknown>;
  const sdp = record["sdp"];
  const sessionId = record["sessionId"];
  if (
    typeof sdp !== "string" ||
    sdp.trim().length === 0 ||
    typeof sessionId !== "string" ||
    sessionId.trim().length === 0
  ) {
    throw new DirectPathError("offer_refused", "WebRTC offer answer is malformed");
  }
  return { sdp, sessionId };
}

/**
 * Slices a frame sequentially into `DATA_CHANNEL_CHUNK_BYTES` chunks.
 * CHECK: Contract notes zero-byte frame silently dropped as a defect. We emit a
 * single 0-byte chunk so empty frames are not lost; verify that the host FXMUX1
 * reader expects empty DataChannel frames rather than rejecting them.
 */
export function sliceFrameChunks(
  frame: Uint8Array,
  chunkBytes: number = DATA_CHANNEL_CHUNK_BYTES,
): readonly Uint8Array[] {
  if (frame.length === 0) {
    return [new Uint8Array(0)];
  }
  const chunks: Uint8Array[] = [];
  for (let offset = 0; offset < frame.length; offset += chunkBytes) {
    chunks.push(frame.slice(offset, Math.min(offset + chunkBytes, frame.length)));
  }
  return chunks;
}

export function waitForIceGathering(
  peer: PeerConnectionLike,
  clock: Clock,
  budgetMs: number = ICE_GATHER_BUDGET_MS,
  signal?: AbortSignal,
): Promise<void> {
  if (peer.iceGatheringState === "complete" || signal?.aborted) {
    return Promise.resolve();
  }
  return new Promise<void>((resolve) => {
    let settled = false;
    const prevHandler = peer.onicegatheringstatechange;

    const done = (): void => {
      if (settled) {
        return;
      }
      settled = true;
      clock.clearTimeout(timer);
      signal?.removeEventListener("abort", done);
      if (peer.onicegatheringstatechange === onStateChange) {
        peer.onicegatheringstatechange = prevHandler;
      }
      resolve();
    };

    const onStateChange = (): void => {
      prevHandler?.();
      if (peer.iceGatheringState === "complete") {
        done();
      }
    };

    const timer = clock.setTimeout(done, budgetMs);
    signal?.addEventListener("abort", done, { once: true });
    peer.onicegatheringstatechange = onStateChange;
  });
}

type BufferedCarrierEvent =
  | { readonly type: "open" }
  | { readonly type: "message"; readonly data: Uint8Array }
  | { readonly type: "error"; readonly error: unknown }
  | { readonly type: "close"; readonly event: CarrierCloseEvent };

export interface NegotiateWebRtcCarrierOptions {
  readonly peerFactory: PeerConnectionFactory;
  readonly transport: RelayFetchTransport;
  readonly clock: Clock;
  readonly random: RandomBytesProvider;
  readonly deviceToken: string;
  readonly iceServers: readonly IceServerConfig[];
  readonly iceGatherBudgetMs?: number;
  readonly offerTimeoutMs?: number;
  readonly iceDisconnectedGraceMs?: number;
  readonly maxPendingFrames?: number;
  readonly signal?: AbortSignal;
  readonly onClosed?: (reason: DirectRouteFailureReason) => void;
}

export class DirectWebRtcCarrier {
  readonly sessionId: string;
  private readonly peer: PeerConnectionLike;
  private readonly channel: DataChannelLike;
  private readonly clock: Clock;
  private readonly iceDisconnectedGraceMs: number;
  private readonly maxPendingFrames: number;
  private readonly onClosed?: (reason: DirectRouteFailureReason) => void;

  private events: CarrierEvents | null = null;
  private readonly bufferedEvents: BufferedCarrierEvent[] = [];
  private readonly drainWaiters: Array<{
    readonly resolve: () => void;
    readonly reject: (error: DirectPathError) => void;
  }> = [];
  private readonly pendingOutboundQueue: Array<{
    readonly frame: Uint8Array;
    readonly resolve: () => void;
    readonly reject: (error: DirectPathError) => void;
  }> = [];

  private closed = false;
  private closeReason: DirectRouteFailureReason | null = null;
  private iceGraceTimer: TimerHandle | null = null;
  private flushingQueue = false;

  constructor(params: {
    readonly sessionId: string;
    readonly peer: PeerConnectionLike;
    readonly channel: DataChannelLike;
    readonly clock: Clock;
    readonly iceDisconnectedGraceMs: number;
    readonly maxPendingFrames: number;
    readonly onClosed?: (reason: DirectRouteFailureReason) => void;
  }) {
    this.sessionId = params.sessionId;
    this.peer = params.peer;
    this.channel = params.channel;
    this.clock = params.clock;
    this.iceDisconnectedGraceMs = params.iceDisconnectedGraceMs;
    this.maxPendingFrames = params.maxPendingFrames;
    this.onClosed = params.onClosed;

    this.channel.bufferedAmountLowThreshold = DATA_CHANNEL_LOW_WATER_BYTES;

    this.channel.onopen = () => {
      if (this.closed) {
        return;
      }
      this.emitOrBuffer({ type: "open" });
      void this.flushPendingOutboundQueue();
    };

    this.channel.onmessage = (event) => {
      if (this.closed) {
        return;
      }
      const raw: unknown = event.data;
      let bytes: Uint8Array;
      if (raw instanceof Uint8Array) {
        bytes = raw;
      } else if (raw instanceof ArrayBuffer) {
        bytes = new Uint8Array(raw);
      } else if (ArrayBuffer.isView(raw)) {
        bytes = new Uint8Array(raw.buffer, raw.byteOffset, raw.byteLength);
      } else {
        this.emitOrBuffer({
          type: "error",
          error: new DirectPathError(
            "attach_failed",
            "Unexpected non-binary DataChannel message",
          ),
        });
        return;
      }
      this.emitOrBuffer({ type: "message", data: bytes });
    };

    this.channel.onerror = (error) => {
      if (this.closed) {
        return;
      }
      this.emitOrBuffer({ type: "error", error });
    };

    this.channel.onclose = () => {
      this.finish("channel_closed");
    };

    this.channel.onbufferedamountlow = () => {
      this.wakeDrainWaitersIfLow();
    };

    this.peer.oniceconnectionstatechange = () => {
      this.handleIceStateChange();
    };

    this.peer.onconnectionstatechange = () => {
      this.handleConnectionStateChange();
    };

    this.handleConnectionStateChange();
    this.handleIceStateChange();

    if (!this.closed) {
      if (this.channel.readyState === "open") {
        this.emitOrBuffer({ type: "open" });
      } else if (this.channel.readyState === "closed") {
        this.finish("channel_closed");
      }
    }
  }

  getState(): CarrierStateSnapshot {
    let lifecycle: CarrierStateSnapshot["lifecycle"];
    if (this.closed) {
      lifecycle = "closed";
    } else if (this.iceGraceTimer !== null) {
      lifecycle = "ice_disconnected_grace";
    } else if (this.channel.readyState === "open") {
      lifecycle = "open";
    } else {
      lifecycle = "connecting";
    }
    return {
      lifecycle,
      sessionId: this.sessionId,
      closeReason: this.closeReason,
      pendingOutboundCount: this.pendingOutboundQueue.length,
    };
  }

  /**
   * Defect fix: replays all buffered `open`, `message`, `error`, and `close`
   * events in arrival order instead of dropping events before `listen()`.
   */
  listen(next: CarrierEvents): void {
    this.events = next;
    while (this.bufferedEvents.length > 0 && this.events === next) {
      const event = this.bufferedEvents.shift()!;
      this.dispatchEvent(next, event);
    }
  }

  /**
   * Sends a frame in sequential 16 KiB chunks with 1 MiB / 256 KiB backpressure.
   * CHECK: Outbound queueing while channel is still `"connecting"` is added to
   * support offline/pre-open sends; verify whether callers prefer immediate throw.
   */
  async send(frame: Uint8Array): Promise<void> {
    if (this.closed) {
      throw new DirectPathError(
        this.closeReason ?? "channel_closed",
        "Cannot send on closed WebRTC carrier",
      );
    }

    if (
      this.channel.readyState !== "open" &&
      this.pendingOutboundQueue.length >= this.maxPendingFrames
    ) {
      throw new DirectPathError(
        "capacity",
        "Outbound carrier queue is full while connecting",
      );
    }

    const promise = new Promise<void>((resolve, reject) => {
      this.pendingOutboundQueue.push({ frame, resolve, reject });
    });

    if (this.channel.readyState === "open") {
      void this.flushPendingOutboundQueue();
    }

    return promise;
  }

  close(reason: DirectRouteFailureReason = "channel_closed"): void {
    this.finish(reason);
  }

  private async sendImmediate(frame: Uint8Array): Promise<void> {
    const chunks = sliceFrameChunks(frame, DATA_CHANNEL_CHUNK_BYTES);
    for (const chunk of chunks) {
      if (this.closed) {
        throw new DirectPathError(
          this.closeReason ?? "channel_closed",
          "WebRTC carrier closed during send",
        );
      }
      if (this.channel.bufferedAmount >= DATA_CHANNEL_HIGH_WATER_BYTES) {
        await this.waitForDrain();
      }
      if (this.closed) {
        throw new DirectPathError(
          this.closeReason ?? "channel_closed",
          "WebRTC carrier closed before chunk send",
        );
      }
      this.channel.send(chunk);
    }
  }

  private waitForDrain(): Promise<void> {
    if (this.channel.bufferedAmount <= DATA_CHANNEL_LOW_WATER_BYTES) {
      return Promise.resolve();
    }
    return new Promise<void>((resolve, reject) => {
      this.drainWaiters.push({ resolve, reject });
    });
  }

  private wakeDrainWaitersIfLow(): void {
    if (this.channel.bufferedAmount > DATA_CHANNEL_LOW_WATER_BYTES) {
      return;
    }
    const waiters = this.drainWaiters.splice(0, this.drainWaiters.length);
    for (const waiter of waiters) {
      waiter.resolve();
    }
  }

  private async flushPendingOutboundQueue(): Promise<void> {
    if (this.flushingQueue || this.closed || this.channel.readyState !== "open") {
      return;
    }
    this.flushingQueue = true;
    try {
      while (
        this.pendingOutboundQueue.length > 0 &&
        !this.closed &&
        this.channel.readyState === "open"
      ) {
        const entry = this.pendingOutboundQueue.shift()!;
        try {
          await this.sendImmediate(entry.frame);
          entry.resolve();
        } catch (err) {
          const directErr =
            err instanceof DirectPathError
              ? err
              : new DirectPathError(
                  this.closeReason ?? "channel_closed",
                  err instanceof Error ? err.message : "Failed to send queued frame",
                );
          entry.reject(directErr);
        }
      }
    } finally {
      this.flushingQueue = false;
    }
  }

  /**
   * Defect fix: allows ICE consent recovery during brief mobile handoffs instead
   * of tearing down immediately on `iceConnectionState === "disconnected"`.
   */
  private handleConnectionStateChange(): void {
    if (this.closed) {
      return;
    }
    if (this.peer.connectionState === "failed") {
      this.finish("ice_failed");
    } else if (this.peer.connectionState === "closed") {
      this.finish("channel_closed");
    }
  }

  private handleIceStateChange(): void {
    if (this.closed) {
      return;
    }
    const iceState = this.peer.iceConnectionState;
    if (iceState === "failed") {
      this.finish("ice_failed");
      return;
    }
    if (iceState === "closed") {
      this.finish("channel_closed");
      return;
    }
    if (iceState === "disconnected") {
      if (this.iceGraceTimer === null) {
        this.iceGraceTimer = this.clock.setTimeout(() => {
          this.iceGraceTimer = null;
          if (
            !this.closed &&
            this.peer.iceConnectionState !== "connected" &&
            this.peer.iceConnectionState !== "completed"
          ) {
            this.finish("ice_disconnected");
          }
        }, this.iceDisconnectedGraceMs);
      }
      return;
    }
    if (iceState === "connected" || iceState === "completed") {
      this.clearIceGraceTimer();
    }
  }

  private clearIceGraceTimer(): void {
    if (this.iceGraceTimer !== null) {
      this.clock.clearTimeout(this.iceGraceTimer);
      this.iceGraceTimer = null;
    }
  }

  private emitOrBuffer(event: BufferedCarrierEvent): void {
    if (this.events !== null) {
      this.dispatchEvent(this.events, event);
    } else {
      this.bufferedEvents.push(event);
    }
  }

  private dispatchEvent(target: CarrierEvents, event: BufferedCarrierEvent): void {
    switch (event.type) {
      case "open":
        target.open();
        break;
      case "message":
        target.message(event.data);
        break;
      case "error":
        target.error(event.error);
        break;
      case "close":
        target.close(event.event);
        break;
    }
  }

  private finish(reason: DirectRouteFailureReason): void {
    if (this.closed) {
      return;
    }
    this.closed = true;
    this.closeReason = reason;
    this.clearIceGraceTimer();

    const closeErr = new DirectPathError(reason, `WebRTC carrier closed: ${reason}`);

    const waiters = this.drainWaiters.splice(0, this.drainWaiters.length);
    for (const waiter of waiters) {
      waiter.reject(closeErr);
    }

    const queued = this.pendingOutboundQueue.splice(
      0,
      this.pendingOutboundQueue.length,
    );
    for (const entry of queued) {
      entry.reject(closeErr);
    }

    try {
      this.channel.close();
    } catch {
      // Ignore close errors during teardown.
    }
    try {
      this.peer.close();
    } catch {
      // Ignore close errors during teardown.
    }

    this.onClosed?.(reason);

    const closeEvent: CarrierCloseEvent = {
      code: CARRIER_CLOSE_CODE,
      wasClean: false,
      reason,
    };
    this.emitOrBuffer({ type: "close", event: closeEvent });
  }
}

/**
 * Runs the full negotiation sequence in strict contract order:
 * createDataChannel -> createOffer -> setLocalDescription -> waitForGathering
 * -> POST /api/v1/direct/webrtc/offer -> setRemoteDescription.
 */
export async function negotiateWebRtcCarrier(
  options: NegotiateWebRtcCarrierOptions,
): Promise<DirectWebRtcCarrier> {
  const peer = options.peerFactory.create({ iceServers: options.iceServers });
  let channel: DataChannelLike | null = null;

  const cleanup = (): void => {
    try {
      channel?.close();
    } catch {
      // Ignore cleanup errors.
    }
    try {
      peer.close();
    } catch {
      // Ignore cleanup errors.
    }
  };

  const throwIfAborted = (): void => {
    if (options.signal?.aborted) {
      throw new DirectPathError("offer_refused", "WebRTC negotiation aborted");
    }
  };

  try {
    throwIfAborted();
    channel = peer.createDataChannel(DATA_CHANNEL_LABEL, { ordered: true });
    channel.binaryType = "arraybuffer";

    const offerDesc = await peer.createOffer();
    throwIfAborted();
    await peer.setLocalDescription(offerDesc);
    throwIfAborted();
    await waitForIceGathering(
      peer,
      options.clock,
      options.iceGatherBudgetMs ?? ICE_GATHER_BUDGET_MS,
      options.signal,
    );
    throwIfAborted();

    const localSdp = peer.localDescription?.sdp ?? offerDesc.sdp;
    const payload: WebRtcOffer = {
      sdp: localSdp,
      sessionNonce: createSessionNonce(options.random),
    };

    const answer = await postWebRtcOffer({
      transport: options.transport,
      clock: options.clock,
      deviceToken: options.deviceToken,
      offer: payload,
      timeoutMs: options.offerTimeoutMs ?? DEFAULT_OFFER_TIMEOUT_MS,
      externalSignal: options.signal,
    });
    throwIfAborted();

    await peer.setRemoteDescription({ type: "answer", sdp: answer.sdp });
    throwIfAborted();

    return new DirectWebRtcCarrier({
      sessionId: answer.sessionId,
      peer,
      channel,
      clock: options.clock,
      iceDisconnectedGraceMs:
        options.iceDisconnectedGraceMs ?? DEFAULT_ICE_DISCONNECTED_GRACE_MS,
      maxPendingFrames: options.maxPendingFrames ?? DEFAULT_MAX_PENDING_FRAMES,
      onClosed: options.onClosed,
    });
  } catch (error) {
    cleanup();
    if (error instanceof DirectPathError) {
      throw error;
    }
    throw new DirectPathError(
      "attach_failed",
      error instanceof Error ? error.message : "Failed to negotiate WebRTC carrier",
    );
  }
}

async function postWebRtcOffer(params: {
  readonly transport: RelayFetchTransport;
  readonly clock: Clock;
  readonly deviceToken: string;
  readonly offer: WebRtcOffer;
  readonly timeoutMs: number;
  readonly externalSignal?: AbortSignal;
}): Promise<WebRtcAnswer> {
  const controller = new AbortController();
  let timedOut = false;

  const onExternalAbort = (): void => {
    controller.abort();
  };
  if (params.externalSignal !== undefined) {
    if (params.externalSignal.aborted) {
      throw new DirectPathError("offer_refused", "WebRTC offer aborted");
    }
    params.externalSignal.addEventListener("abort", onExternalAbort, { once: true });
  }

  let timerHandle: TimerHandle | null = null;
  const timeoutPromise = new Promise<never>((_, reject) => {
    timerHandle = params.clock.setTimeout(() => {
      timedOut = true;
      controller.abort();
      reject(new DirectPathError("offer_refused", "WebRTC offer timed out"));
    }, params.timeoutMs);
  });

  try {
    const response = await Promise.race([
      params.transport.fetchLike(WEBRTC_OFFER_PATH, {
        method: "POST",
        headers: {
          Authorization: `Bearer ${params.deviceToken}`,
          "Content-Type": "application/json",
        },
        body: JSON.stringify(params.offer),
        signal: controller.signal,
      }),
      timeoutPromise,
    ]);

    let body: unknown = null;
    try {
      body = await response.json();
    } catch {
      body = null;
    }

    if (response.status < 200 || response.status >= 300) {
      const reason = mapOfferRefusalReason(response.status, body);
      throw new DirectPathError(
        reason,
        `WebRTC offer rejected with status ${response.status}`,
      );
    }

    return parseWebRtcAnswer(body);
  } catch (error) {
    if (error instanceof DirectPathError) {
      throw error;
    }
    if (timedOut) {
      throw new DirectPathError("offer_refused", "WebRTC offer timed out");
    }
    throw new DirectPathError(
      "offer_refused",
      error instanceof Error ? error.message : "WebRTC offer request failed",
    );
  } finally {
    if (timerHandle !== null) {
      params.clock.clearTimeout(timerHandle);
    }
    if (params.externalSignal !== undefined) {
      params.externalSignal.removeEventListener("abort", onExternalAbort);
    }
  }
}
