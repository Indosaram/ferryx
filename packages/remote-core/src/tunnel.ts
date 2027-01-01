/**
 * The byte stream, HTTP and WebSocket shapes of one machine tunnel, its typed errors, and the
 * carrier under it. The Noise layer that turns a carrier into a `TunnelByteStream` belongs to the
 * host app: ui runs it in TypeScript, the native app in Rust.
 */

export const WS_CONNECTING = 0;
export const WS_OPEN = 1;
export const WS_CLOSING = 2;
export const WS_CLOSED = 3;

export interface TunnelByteStream {
  write(bytes: Uint8Array): Promise<void>;
  read(): Promise<Uint8Array>;
  close(): void;
  /** True once the underlying socket is gone; a closed stream never reopens. */
  readonly isClosed?: boolean;
}

export interface TunnelResponse {
  status: number;
  headers: Record<string, string>;
  body: Uint8Array;
}

export interface FetchLikeInit {
  method?: string;
  headers?: Record<string, string>;
  body?: Uint8Array | string;
  /**
   * Aborts the request. HTTP/1.1 cannot cancel one response on a shared stream, so an abort
   * after the request was written rejects the caller while the response is drained and dropped.
   */
  signal?: AbortSignal;
  /** Deadline in ms; defaults to DEFAULT_TUNNEL_REQUEST_TIMEOUT_MS. */
  timeoutMs?: number;
}

export interface TunnelMessageEvent {
  data: Uint8Array | string;
}

export interface TunnelCloseEvent {
  code: number;
  reason: string;
  wasClean: boolean;
}

/** WebSocket close code (1008 Policy Violation) the relay uses to refuse an attach. */
export const ATTACH_REFUSAL_CLOSE_CODE = 1008;

/** Exact close reasons the relay sends with 1008; mirrors the account-service codes. */
export type AttachTunnelRefusalCode = "REMOTE_SUSPENDED" | "PLAN_LIMIT_REACHED";

/**
 * Maps a pre-handshake close to a structured plan refusal. Only close code 1008 with a
 * reason exactly equal to a contract code matches; any other close stays a premature close.
 */
export function attachTunnelRefusalCode(
  event: Partial<TunnelCloseEvent> | null | undefined,
): AttachTunnelRefusalCode | null {
  if (!event || event.code !== ATTACH_REFUSAL_CLOSE_CODE) return null;
  if (event.reason === "REMOTE_SUSPENDED" || event.reason === "PLAN_LIMIT_REACHED") {
    return event.reason;
  }
  return null;
}

/** Rejection for a relay refusal; `code` is the structured contract code callers branch on. */
export class AttachTunnelRefusedError extends Error {
  readonly code: AttachTunnelRefusalCode;

  constructor(code: AttachTunnelRefusalCode) {
    super(`ATTACH_TUNNEL_REFUSED: ${code}`);
    this.name = "AttachTunnelRefusedError";
    this.code = code;
  }
}

export interface TunnelErrorEvent {
  error?: unknown;
  message?: string;
}

export const MAX_ATTACH_REFUSAL_DETAIL_CHARS = 120;

/**
 * Folds untrusted refusal text into one bounded display line: C0/C1 controls, bidi overrides and
 * isolates, zero-width characters and line breaks become spaces, whitespace collapses, and the
 * result is cut on a code-point boundary. The refusal code is matched on the raw first line
 * instead, so a hostile holder name can only lose its own characters here.
 */
export function sanitizeAttachRefusalDetail(raw: string): string {
  const collapsed = raw
    .replace(/[\u0000-\u001f\u007f-\u009f\u061c\u200b-\u200c\u200e-\u200f\u202a-\u202e\u2060-\u206f\ufeff]+/g, " ")
    .replace(/\s+/g, " ")
    .trim();
  return Array.from(collapsed).slice(0, MAX_ATTACH_REFUSAL_DETAIL_CHARS).join("").trim();
}

/** Structured tunnel failure: callers branch on `code` (and `status` for an HTTP upgrade refusal). */
export class TunnelError extends Error {
  readonly code: string;
  readonly status?: number;
  /** Server-supplied display text (e.g. the device holding a terminal). Never identity proof. */
  readonly detail?: string;
  constructor(code: string, message: string, status?: number, detail?: string, readonly takeoverSupported = false, readonly retryAfterSeconds?: number) {
    super(`${code}: ${message}`);
    this.name = "TunnelError";
    this.code = code;
    this.status = status;
    this.detail = detail;
  }
}

export interface TunnelWebSocket {
  send(data: Uint8Array | string): void;
  close(code?: number, reason?: string): void;
  readyState: number;
  binaryType: string;
  onopen: ((event: Event) => void) | null;
  onmessage: ((event: TunnelMessageEvent) => void) | null;
  onerror: ((event: TunnelErrorEvent) => void) | null;
  onclose: ((event: TunnelCloseEvent) => void) | null;
}

export interface TunnelTransport {
  fetchLike(
    pathAndQuery: string,
    init?: FetchLikeInit,
  ): Promise<TunnelResponse>;
  openWebSocket(
    pathAndQuery: string,
    headers?: Record<string, string>,
  ): Promise<TunnelWebSocket>;
  close(): void;
  /** True once the transport or its stream has closed; callers must reacquire, not reuse. */
  readonly isClosed?: boolean;
}

/** What a tunnel carrier reports to the Noise layer above it. */
export interface TunnelCarrierEvents {
  open(): void;
  message(data: ArrayBuffer | string): void;
  error(detail: string): void;
  close(event: TunnelCloseEvent): void;
}

/**
 * The message carrier under the Noise and framing layers (D1.6): the relay WebSocket, or a WebRTC
 * DataChannel to the host. Both deliver binary messages in order, and the encrypted byte stream
 * above never depends on where one message ends.
 */
export interface TunnelCarrier {
  /** Installs the tunnel's handlers. Called once, right after the carrier is created. */
  listen(events: TunnelCarrierEvents): void;
  send(frame: Uint8Array): void;
  close(): void;
  /** Resolves once the carrier can take more bytes. A WebSocket buffers without limit and has none. */
  drain?(): Promise<void>;
}
