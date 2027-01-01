/**
 * WebRTC DataChannel carrier for the browser/PWA and mobile-webview direct path (D1.3-D1.7).
 *
 * The offer goes to the host's `POST /api/v1/direct/webrtc/offer` through the already open,
 * Noise-encrypted relay tunnel; ICE is non-trickle, so both descriptions carry every candidate.
 * The one ordered, reliable channel then carries the same bytes as an opaque relay session: the
 * Noise IK attach bound to the issued `fxw1|<uuid>` session id, then FXMUX1.
 */
import { systemClock, type ClockPort, type RandomPort } from "./ports";
import { bytesToBase64 } from "./bytes";
import type { TunnelCarrier, TunnelCarrierEvents, TunnelCloseEvent, TunnelTransport } from "./tunnel";

export const DATA_CHANNEL_LABEL = "ferryx";
/** Largest message sent on the channel; every browser's SCTP takes it (the host uses the same). */
export const DATA_CHANNEL_CHUNK_BYTES = 16 * 1024;
/** Above this much unsent data a write waits for `bufferedamountlow`. */
export const DATA_CHANNEL_HIGH_WATER_BYTES = 1024 * 1024;
export const DATA_CHANNEL_LOW_WATER_BYTES = 256 * 1024;
/** Local candidate gathering budget before the offer is sent, as the host bounds its own. */
export const ICE_GATHER_BUDGET_MS = 1500;
export const WEBRTC_OFFER_PATH = "/api/v1/direct/webrtc/offer";

/** Why the direct carrier could not be set up or went away; shown as the route reason. */
export type DirectPathFailureReason =
  | "udp_blocked"
  | "capacity"
  | "suspended"
  | "offer_refused"
  | "ice_failed"
  | "ice_disconnected"
  | "channel_closed"
  | "attach_failed";

export class DirectPathError extends Error {
  readonly reason: DirectPathFailureReason;
  readonly code?: string;
  constructor(reason: DirectPathFailureReason, message: string, code?: string) {
    super(message);
    this.name = "DirectPathError";
    this.reason = reason;
    this.code = code;
  }
}

/** Close codes the carrier reports, so the route reason survives the Noise layer's close. */
const CARRIER_CLOSE_CODE = 1006;

/** The part of an RTCDataChannel this carrier uses. */
export interface DataChannelPort {
  binaryType: string;
  bufferedAmountLowThreshold: number;
  readonly bufferedAmount: number;
  readonly readyState: string;
  addEventListener(type: string, listener: (event: { readonly type: string; readonly data?: unknown }) => void): void;
  send(data: Uint8Array<ArrayBuffer>): void;
  close(): void;
}

/** A session description as the platform hands it back; `createOffer` is typed no narrower. */
export interface SessionDescriptionPort {
  type: "offer" | "answer" | "pranswer" | "rollback";
  sdp?: string;
}

/** The part of an RTCPeerConnection this carrier uses. */
export interface PeerConnectionPort {
  readonly iceConnectionState: string;
  readonly connectionState: string;
  readonly iceGatheringState: string;
  readonly localDescription: { readonly sdp?: string } | null;
  addEventListener(type: string, listener: () => void): void;
  removeEventListener(type: string, listener: () => void): void;
  createDataChannel(label: string, init: { ordered: boolean }): DataChannelPort;
  createOffer(): Promise<SessionDescriptionPort>;
  setLocalDescription(description: SessionDescriptionPort): Promise<void>;
  setRemoteDescription(description: { type: "answer"; sdp: string }): Promise<void>;
  close(): void;
}

export interface PeerConfiguration {
  iceServers: { urls: string[] }[];
}

export type CreatePeerConnection = (configuration: PeerConfiguration) => PeerConnectionPort;

/**
 * Wraps `channel` as a tunnel carrier. Sends are cut into `DATA_CHANNEL_CHUNK_BYTES` messages and
 * `drain` holds the writer while more than `DATA_CHANNEL_HIGH_WATER_BYTES` wait to go out. The
 * carrier closes on the channel's close or on ICE `failed`/`disconnected` (consent freshness), and
 * the close reason names which.
 */
export function dataChannelCarrier(
  channel: DataChannelPort,
  peer?: PeerConnectionPort,
  onClosed?: (reason: DirectPathFailureReason) => void,
): TunnelCarrier {
  channel.binaryType = "arraybuffer";
  channel.bufferedAmountLowThreshold = DATA_CHANNEL_LOW_WATER_BYTES;
  let events: TunnelCarrierEvents | null = null;
  let closed = false;
  let closeEvent: TunnelCloseEvent | null = null;
  const drainWaiters = new Set<() => void>();

  const finish = (reason: DirectPathFailureReason) => {
    if (closed) return;
    closed = true;
    for (const wake of drainWaiters) wake();
    drainWaiters.clear();
    const event: TunnelCloseEvent = { code: CARRIER_CLOSE_CODE, reason, wasClean: false };
    closeEvent = event;
    try {
      channel.close();
    } catch {
      // Already closed; nothing else to release.
    }
    peer?.close();
    onClosed?.(reason);
    events?.close(event);
  };

  channel.addEventListener("open", () => events?.open());
  channel.addEventListener("message", (event) => {
    if (!closed) events?.message(event.data as ArrayBuffer | string);
  });
  channel.addEventListener("error", () => events?.error("datachannel error"));
  channel.addEventListener("close", () => finish("channel_closed"));
  channel.addEventListener("bufferedamountlow", () => {
    for (const wake of drainWaiters) wake();
    drainWaiters.clear();
  });
  if (peer) {
    peer.addEventListener("iceconnectionstatechange", () => {
      if (peer.iceConnectionState === "failed") finish("ice_failed");
      else if (peer.iceConnectionState === "disconnected") finish("ice_disconnected");
    });
    peer.addEventListener("connectionstatechange", () => {
      if (peer.connectionState === "failed") finish("ice_failed");
    });
  }

  return {
    listen(next) {
      events = next;
      // The channel may have died before anyone listened.
      const missed = closeEvent;
      if (missed) queueMicrotask(() => next.close(missed));
      if (channel.readyState === "open") queueMicrotask(() => events?.open());
    },
    send(frame: Uint8Array) {
      if (closed || channel.readyState !== "open") {
        throw new DirectPathError("channel_closed", "INVALID_STATE: DataChannel is not open");
      }
      for (let offset = 0; offset < frame.length; offset += DATA_CHANNEL_CHUNK_BYTES) {
        channel.send(frame.slice(offset, offset + DATA_CHANNEL_CHUNK_BYTES));
      }
    },
    drain(): Promise<void> {
      if (closed || channel.bufferedAmount <= DATA_CHANNEL_HIGH_WATER_BYTES) return Promise.resolve();
      return new Promise((resolve) => drainWaiters.add(resolve));
    },
    close() {
      finish("channel_closed");
    },
  };
}

function waitForGathering(peer: PeerConnectionPort, budgetMs: number, clock: ClockPort): Promise<void> {
  if (peer.iceGatheringState === "complete") return Promise.resolve();
  return new Promise((resolve) => {
    const done = () => {
      cancelBudget();
      peer.removeEventListener("icegatheringstatechange", onChange);
      resolve();
    };
    const onChange = () => {
      if (peer.iceGatheringState === "complete") done();
    };
    // Whatever was gathered by then goes into the offer; the host's own candidates still race.
    const cancelBudget = clock.after(budgetMs, done);
    peer.addEventListener("icegatheringstatechange", onChange);
  });
}

function randomNonce(random: RandomPort): string {
  return bytesToBase64(random.randomBytes(16)).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
}

export interface WebRtcOffer {
  sdp: string;
  sessionNonce: string;
}

export interface WebRtcAnswer {
  sdp: string;
  sessionId: string;
}

/** The host's structured refusal (`{ code, message, details }`) mapped to a route reason. */
function refusalReason(status: number, body: unknown): DirectPathFailureReason {
  const record = body && typeof body === "object" ? (body as Record<string, unknown>) : {};
  const details = record.details && typeof record.details === "object" ? (record.details as Record<string, unknown>) : {};
  if (details.reason === "udp_blocked") return "udp_blocked";
  if (record.code === "CAPACITY_EXCEEDED" || status === 429) return "capacity";
  if (record.code === "REMOTE_SUSPENDED" || status === 402) return "suspended";
  return "offer_refused";
}

/** Posts the offer through `transport` (the relay attach tunnel) with the device bearer. */
export function tunnelOfferSignal(transport: Pick<TunnelTransport, "fetchLike">, deviceToken: string) {
  return async (offer: WebRtcOffer): Promise<WebRtcAnswer> => {
    const response = await transport.fetchLike(WEBRTC_OFFER_PATH, {
      method: "POST",
      headers: { Authorization: `Bearer ${deviceToken}`, "Content-Type": "application/json" },
      body: JSON.stringify(offer),
    });
    let body: unknown = null;
    try {
      body = JSON.parse(new TextDecoder().decode(response.body));
    } catch {
      body = null;
    }
    if (response.status < 200 || response.status >= 300) {
      const code = body && typeof body === "object" ? (body as { code?: unknown }).code : undefined;
      throw new DirectPathError(
        refusalReason(response.status, body),
        `WebRTC offer refused (${response.status})`,
        typeof code === "string" ? code : undefined,
      );
    }
    const answer = body as Partial<WebRtcAnswer> | null;
    if (!answer || typeof answer.sdp !== "string" || typeof answer.sessionId !== "string" || !answer.sessionId) {
      throw new DirectPathError("offer_refused", "WebRTC offer answer is malformed");
    }
    return { sdp: answer.sdp, sessionId: answer.sessionId };
  };
}

export interface WebRtcCarrierSession {
  /** The host's `fxw1|<uuid>` id; the attach prologue binds to it. */
  readonly sessionId: string;
  readonly carrier: TunnelCarrier;
  /** Resolves with the reason once the channel or its ICE path is gone. */
  readonly closed: Promise<DirectPathFailureReason>;
  close(): void;
}

export interface NegotiateWebRtcOptions {
  /** `stun:` URLs from the host's capabilities; never a list built into the client. */
  iceServers: readonly string[];
  signal: (offer: WebRtcOffer) => Promise<WebRtcAnswer>;
  createPeerConnection: CreatePeerConnection;
  random: RandomPort;
  gatherBudgetMs?: number;
  clock?: ClockPort;
}

/** Creates the peer and its one ordered reliable channel, and exchanges descriptions. */
export async function negotiateWebRtcCarrier(options: NegotiateWebRtcOptions): Promise<WebRtcCarrierSession> {
  const peer = options.createPeerConnection({
    iceServers: options.iceServers.length > 0 ? [{ urls: [...options.iceServers] }] : [],
  });
  try {
    const channel = peer.createDataChannel(DATA_CHANNEL_LABEL, { ordered: true });
    let markClosed!: (reason: DirectPathFailureReason) => void;
    const closed = new Promise<DirectPathFailureReason>((resolve) => {
      markClosed = resolve;
    });
    const carrier = dataChannelCarrier(channel, peer, markClosed);
    await peer.setLocalDescription(await peer.createOffer());
    await waitForGathering(peer, options.gatherBudgetMs ?? ICE_GATHER_BUDGET_MS, options.clock ?? systemClock);
    const sdp = peer.localDescription?.sdp;
    if (!sdp) throw new DirectPathError("ice_failed", "no local description");
    const answer = await options.signal({ sdp, sessionNonce: randomNonce(options.random) });
    await peer.setRemoteDescription({ type: "answer", sdp: answer.sdp });
    return { sessionId: answer.sessionId, carrier, closed, close: () => carrier.close() };
  } catch (error) {
    peer.close();
    throw error;
  }
}
