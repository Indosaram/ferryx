export type DirectRouteFailureReason =
  | "udp_blocked"
  | "capacity"
  | "suspended"
  | "offer_refused"
  | "ice_failed"
  | "ice_disconnected"
  | "channel_closed"
  | "attach_failed";

export class DirectPathError extends Error {
  readonly reason: DirectRouteFailureReason;

  constructor(reason: DirectRouteFailureReason, message: string) {
    super(message);
    this.name = "DirectPathError";
    this.reason = reason;
  }
}

export interface WebRtcOffer {
  readonly sdp: string;
  readonly sessionNonce: string;
}

export interface WebRtcAnswer {
  readonly sdp: string;
  readonly sessionId: string;
}

/**
 * `stun:` URLs from the host's capabilities; never built into the client.
 */
export interface IceServerConfig {
  readonly urls: string | readonly string[];
}

export interface SessionDescriptionInitLike {
  readonly type: "offer" | "answer";
  readonly sdp: string;
}

export type IceGatheringStateLike = "new" | "gathering" | "complete";
export type IceConnectionStateLike =
  | "new"
  | "checking"
  | "connected"
  | "completed"
  | "disconnected"
  | "failed"
  | "closed";
export type PeerConnectionStateLike =
  | "new"
  | "connecting"
  | "connected"
  | "disconnected"
  | "failed"
  | "closed";
export type DataChannelReadyStateLike =
  | "connecting"
  | "open"
  | "closing"
  | "closed";

export interface DataChannelLike {
  readonly label: string;
  readonly readyState: DataChannelReadyStateLike;
  binaryType: string;
  bufferedAmount: number;
  bufferedAmountLowThreshold: number;
  onopen: (() => void) | null;
  onmessage: ((event: { readonly data: ArrayBuffer | Uint8Array }) => void) | null;
  onerror: ((event: unknown) => void) | null;
  onclose: (() => void) | null;
  onbufferedamountlow: (() => void) | null;
  send(data: ArrayBuffer | Uint8Array): void;
  close(): void;
}

export interface PeerConnectionLike {
  readonly iceGatheringState: IceGatheringStateLike;
  readonly iceConnectionState: IceConnectionStateLike;
  readonly connectionState: PeerConnectionStateLike;
  readonly localDescription: SessionDescriptionInitLike | null;
  onicegatheringstatechange: (() => void) | null;
  oniceconnectionstatechange: (() => void) | null;
  onconnectionstatechange: (() => void) | null;
  createDataChannel(
    label: string,
    init: { readonly ordered: boolean },
  ): DataChannelLike;
  createOffer(): Promise<SessionDescriptionInitLike>;
  setLocalDescription(desc: SessionDescriptionInitLike): Promise<void>;
  setRemoteDescription(desc: SessionDescriptionInitLike): Promise<void>;
  close(): void;
}

export interface PeerConnectionFactory {
  create(config: { readonly iceServers: readonly IceServerConfig[] }): PeerConnectionLike;
}

export interface FetchLikeRequest {
  readonly method: "POST";
  readonly headers: Readonly<Record<string, string>>;
  readonly body: string;
  readonly signal?: AbortSignal;
}

export interface FetchLikeResponse {
  readonly status: number;
  json(): Promise<unknown>;
}

/**
 * Relay tunnel transport passed into carrier negotiation.
 */
export interface RelayFetchTransport {
  fetchLike(path: string, init: FetchLikeRequest): Promise<FetchLikeResponse>;
}

export interface CarrierCloseEvent {
  readonly code: number;
  readonly wasClean: boolean;
  readonly reason: DirectRouteFailureReason;
}

export interface CarrierEvents {
  readonly open: () => void;
  readonly message: (data: Uint8Array) => void;
  readonly error: (error: unknown) => void;
  readonly close: (event: CarrierCloseEvent) => void;
}

export type CarrierLifecycleState =
  | "connecting"
  | "open"
  | "ice_disconnected_grace"
  | "closed";

export interface CarrierStateSnapshot {
  readonly lifecycle: CarrierLifecycleState;
  readonly sessionId: string;
  readonly closeReason: DirectRouteFailureReason | null;
  readonly pendingOutboundCount: number;
}
