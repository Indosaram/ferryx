import {
  encodeFrame,
  FrameDecoder,
  attachPrologue,
  createNoiseInitiator,
  MAX_ATTACH_PLAINTEXT,
  type NoiseInitiatorConfig,
} from "./attachFraming";
import { createNoisePrimitives } from "./noisePrimitives";
import {
  DEFAULT_AUTHENTICATED_PROBE_TIMEOUT_MS,
  raceAuthenticatedDirectRoute,
  type AuthenticatedProbeFailureCode,
  type AuthenticatedProbeVerdict,
  type CandidateEndpoint,
  type DirectRouteDecision,
  type DirectRuntime,
  type ProbeRoute,
  type TransportPreference,
} from "../lib/directPathUpgrade";

export const WS_CONNECTING = 0;
export const WS_OPEN = 1;
export const WS_CLOSING = 2;
export const WS_CLOSED = 3;

const CRLF = new Uint8Array([0x0d, 0x0a]);
const CRLF_CRLF = new Uint8Array([0x0d, 0x0a, 0x0d, 0x0a]);
const WS_GUID = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

/**
 * Hard cap on one inbound tunnel WebSocket frame and on a reassembled fragmented message.
 * The attach layer bounds each encrypted chunk to MAX_ATTACH_FRAME, but a gateway WebSocket
 * message spans many chunks: the largest gateway routes accept 4 MiB messages and terminal
 * replays carry a 512 KiB ring, so 16 MiB leaves headroom while refusing the 4 GiB the
 * 64-bit length field allows.
 */
export const MAX_TUNNEL_WS_MESSAGE_BYTES = 16 * 1024 * 1024;
/** RFC 6455 5.5: control frames carry at most 125 payload bytes and are never fragmented. */
export const MAX_WS_CONTROL_PAYLOAD = 125;
/** Per-request deadline for the tunnel HTTP shim (headers and body). */
export const DEFAULT_TUNNEL_REQUEST_TIMEOUT_MS = 30_000;
/** Cap on the response status line + headers (and on a chunk-size line). */
export const MAX_TUNNEL_RESPONSE_HEADER_BYTES = 64 * 1024;
/** Cap on a response body, whatever its framing. */
export const MAX_TUNNEL_RESPONSE_BODY_BYTES = 16 * 1024 * 1024;
/** How long a watched socket may receive nothing before it is pinged. */
export const SOCKET_QUIET_MS = 20_000;
/**
 * How long the ping may stay unanswered. A daemon answers between two reads of the socket, and it
 * can wait up to 10 s for a program that does not take its input.
 */
export const SOCKET_ANSWER_MS = 20_000;
/** A timer this late means that the page was throttled or suspended, so its wait proves nothing. */
export const SOCKET_TIMER_SLACK_MS = 2_000;

const WS_CLOSE_PROTOCOL_ERROR = 1002;
const WS_CLOSE_MESSAGE_TOO_BIG = 1009;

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
  /** The takeover by which the holder got the terminal, 0 when nobody took it; an older machine leaves it out. */
  readonly takenGeneration?: number;
  constructor(code: string, message: string, status?: number, detail?: string, readonly takeoverSupported = false, takenGeneration?: number) {
    super(`${code}: ${message}`);
    this.name = "TunnelError";
    this.code = code;
    this.status = status;
    this.detail = detail;
    this.takenGeneration = takenGeneration;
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

const READ_BUFFER_DETACH_MIN_BYTES = 64 * 1024;

function sliceBytes(arr: Uint8Array, start: number, end?: number): Uint8Array {
  const actualEnd = end !== undefined ? end : arr.length;
  const len = Math.max(0, actualEnd - start);
  const out = new Uint8Array(len);
  out.set(arr.subarray(start, actualEnd));
  return out;
}

function concatBytes(...arrays: Uint8Array[]): Uint8Array {
  const totalLength = arrays.reduce((sum, a) => sum + a.length, 0);
  const result = new Uint8Array(totalLength);
  let offset = 0;
  for (const arr of arrays) {
    result.set(arr, offset);
    offset += arr.length;
  }
  return result;
}

function findSubarray(haystack: Uint8Array, needle: Uint8Array, fromIndex = 0): number {
  if (needle.length === 0) return 0;
  if (haystack.length < needle.length) return -1;
  const max = haystack.length - needle.length;
  for (let i = fromIndex; i <= max; i++) {
    let match = true;
    for (let j = 0; j < needle.length; j++) {
      if (haystack[i + j] !== needle[j]) {
        match = false;
        break;
      }
    }
    if (match) return i;
  }
  return -1;
}

function bytesToBase64(bytes: Uint8Array): string {
  let binary = "";
  for (let i = 0; i < bytes.length; i++) {
    binary += String.fromCharCode(bytes[i]);
  }
  return btoa(binary);
}

function base64ToBytes(base64: string): Uint8Array {
  const binary = atob(base64);
  const bytes = new Uint8Array(binary.length);
  for (let i = 0; i < binary.length; i++) {
    bytes[i] = binary.charCodeAt(i);
  }
  return bytes;
}

function getRandomBytes(count: number): Uint8Array {
  const buf = new Uint8Array(count);
  crypto.getRandomValues(buf);
  return buf;
}

/** A receive-side violation that fails the WebSocket with a specific close code. */
class WsFailure extends Error {
  readonly closeCode: number;
  readonly closeReason: string;
  constructor(closeCode: number, closeReason: string, message: string) {
    super(message);
    this.closeCode = closeCode;
    this.closeReason = closeReason;
  }
}

function encodeClosePayload(code: number, reason?: string): Uint8Array {
  const reasonBytes = reason ? new TextEncoder().encode(reason) : new Uint8Array(0);
  const payload = new Uint8Array(2 + reasonBytes.length);
  const view = new DataView(payload.buffer, payload.byteOffset, 2);
  view.setUint16(0, code, false);
  payload.set(reasonBytes, 2);
  return payload;
}

function encodeClientFrame(opcode: number, payload: Uint8Array): Uint8Array {
  const len = payload.length;
  let headerSize = 2;
  let lenType = 0;

  if (len < 126) {
    headerSize += 4;
    lenType = 0;
  } else if (len <= 65535) {
    headerSize += 2 + 4;
    lenType = 1;
  } else {
    headerSize += 8 + 4;
    lenType = 2;
  }

  const frame = new Uint8Array(headerSize + len);
  frame[0] = 0x80 | (opcode & 0x0f);

  let offset = 2;
  if (lenType === 0) {
    frame[1] = 0x80 | len;
  } else if (lenType === 1) {
    frame[1] = 0x80 | 126;
    const view = new DataView(frame.buffer, frame.byteOffset, headerSize);
    view.setUint16(2, len, false);
    offset = 4;
  } else {
    frame[1] = 0x80 | 127;
    const view = new DataView(frame.buffer, frame.byteOffset, headerSize);
    view.setBigUint64(2, BigInt(len), false);
    offset = 10;
  }

  const mask = getRandomBytes(4);
  frame.set(mask, offset);
  offset += 4;

  for (let i = 0; i < len; i++) {
    frame[offset + i] = payload[i] ^ mask[i % 4];
  }

  return frame;
}

/**
 * BYTE STREAM DISPATCH & OWNERSHIP ARCHITECTURE:
 *
 * Both HTTP/1.1 requests (`fetchLike`) and WebSocket connections (`openWebSocket`) share
 * a single `TunnelByteStream` connected to the remote gateway.
 *
 * 1. Request Serialization:
 *    HTTP/1.1 requests are strictly serialized through an internal promise queue so that
 *    never more than one request or handshake is in flight over the byte stream.
 *
 * 2. Response Buffer Splitting:
 *    When reading responses, incoming chunks from `stream.read()` are buffered into an internal
 *    `readBuffer`. The parser consumes only the bytes required for the current response
 *    (headers + body via Content-Length or Chunked transfer-encoding), leaving any trailing
 *    bytes in `readBuffer` for the next sequential request.
 *
 * 3. 101 Switching Protocols Stream Handover:
 *    When `openWebSocket` initiates an upgrade request, it verifies the HTTP 101 response
 *    and Sec-WebSocket-Accept header. Once validated, the byte stream belongs PERMANENTLY
 *    and EXCLUSIVELY to the `TunnelWebSocket` until it closes. Any residual bytes remaining
 *    in `readBuffer` after the 101 headers are passed to the WebSocket receiver loop as the
 *    initial incoming frame bytes. Any subsequent calls to `fetchLike` or `openWebSocket`
 *    fail immediately with `STREAM_UPGRADED`.
 *
 * With `onSilent`, a WebSocket that receives nothing for a while is pinged, and one that does not
 * answer either is closed as an abnormal closure, right after `onSilent` was called.
 */
export function createTunnelTransport(stream: TunnelByteStream, onSilent?: () => void): TunnelTransport {
  let readBuffer: Uint8Array = new Uint8Array(0);
  let isUpgraded = false;
  let isClosed = false;

  let requestQueue: Promise<unknown> = Promise.resolve();
  let markClosed!: () => void;
  /** Resolves once the transport is closed, so the queue never waits on a dead stream. */
  const closedSignal = new Promise<void>((resolve) => {
    markClosed = resolve;
  });

  /** Closes the shared stream: after a timeout, abort, parse failure or cap violation its framing is unknown. */
  function failTransport() {
    if (isClosed) return;
    isClosed = true;
    markClosed();
    stream.close();
  }

  function tooLarge(code: string, message: string): TunnelError {
    failTransport();
    return new TunnelError(code, message);
  }

  /**
   * Queues one request on the shared stream. Its deadline and abort listener start at enqueue,
   * so time spent behind other requests counts: a request still waiting when either fires is
   * rejected and skipped (never sent). An abort of a request already on the wire rejects the
   * caller only: its response is still read and discarded so the shared stream stays in sync.
   * Only the deadline (or a parse failure) closes the stream, since its framing is then unknown.
   */
  function schedule<T>(
    work: () => Promise<T>,
    timeoutMs: number,
    signal?: AbortSignal,
  ): Promise<T> {
    if (signal?.aborted) {
      return Promise.reject(new TunnelError("HTTP_ABORTED", "request aborted before it was sent"));
    }
    return new Promise<T>((resolve, reject) => {
      let settled = false;
      let started = false;
      let workDone = false;
      let timer: ReturnType<typeof setTimeout> | undefined;
      const finish = (complete: () => void) => {
        if (settled) return;
        settled = true;
        signal?.removeEventListener("abort", onAbort);
        // An in-flight request keeps its deadline until the response has drained.
        if (!started || workDone) clearTimeout(timer);
        complete();
      };
      const onAbort = () =>
        finish(() =>
          reject(
            new TunnelError(
              "HTTP_ABORTED",
              started ? "request aborted; its response is discarded" : "request aborted before it was sent",
            ),
          ),
        );
      timer = setTimeout(() => {
        if (started && !workDone) failTransport();
        finish(() =>
          reject(
            new TunnelError(
              "HTTP_TIMEOUT",
              started
                ? `no complete response within ${timeoutMs}ms; tunnel stream closed`
                : `request waited ${timeoutMs}ms behind earlier requests`,
            ),
          ),
        );
      }, timeoutMs);
      signal?.addEventListener("abort", onAbort, { once: true });
      const run = async (): Promise<void> => {
        if (settled) return;
        if (isUpgraded) {
          finish(() => reject(new TunnelError("STREAM_UPGRADED", "stream has been handed over to WebSocket")));
          return;
        }
        if (isClosed) {
          finish(() => reject(new TunnelError("STREAM_CLOSED", "transport has been closed")));
          return;
        }
        started = true;
        const outcome = work();
        outcome.then(
          (value) => {
            workDone = true;
            clearTimeout(timer);
            finish(() => resolve(value));
          },
          (err) => {
            workDone = true;
            clearTimeout(timer);
            // Any failure mid-response leaves unknown bytes in the buffer; never reuse the stream.
            failTransport();
            finish(() => reject(err instanceof Error ? err : new Error(String(err))));
          },
        );
        await Promise.race([outcome.then(() => {}, () => {}), closedSignal]);
      };
      requestQueue = requestQueue.then(run, run);
    });
  }

  async function readChunk(): Promise<Uint8Array> {
    const chunk = await stream.read();
    return chunk;
  }

  /** Buffers until readBuffer holds at least minLength bytes; joins chunks once. */
  async function fillTo(minLength: number, onEof: (have: number) => Error): Promise<void> {
    if (readBuffer.length >= minLength) return;
    const parts: Uint8Array[] = [readBuffer];
    let total = readBuffer.length;
    try {
      while (total < minLength) {
        const chunk = await readChunk();
        if (chunk.length === 0) throw onEof(total);
        parts.push(chunk);
        total += chunk.length;
      }
    } finally {
      readBuffer = concatBytes(...parts);
    }
  }

  /** Returns the index of needle in readBuffer, reading more (at most limit bytes) as needed. */
  async function readUntil(
    needle: Uint8Array,
    limit: number,
    onEof: () => Error,
    onLimit: () => Error,
  ): Promise<number> {
    let index = findSubarray(readBuffer, needle);
    while (index === -1) {
      if (readBuffer.length > limit) throw onLimit();
      const from = Math.max(0, readBuffer.length - (needle.length - 1));
      const chunk = await readChunk();
      if (chunk.length === 0) throw onEof();
      readBuffer = concatBytes(readBuffer, chunk);
      index = findSubarray(readBuffer, needle, from);
    }
    if (index > limit) throw onLimit();
    return index;
  }

  /**
   * Advances readBuffer without copying per chunk, detaching only when a tiny tail
   * would otherwise pin a large backing ArrayBuffer.
   */
  function advanceReadBuffer(consumed: number): void {
    const rest = readBuffer.subarray(consumed);
    if (rest.length === 0) {
      readBuffer = new Uint8Array(0);
    } else if (
      rest.buffer.byteLength >= READ_BUFFER_DETACH_MIN_BYTES &&
      rest.length * 4 < rest.buffer.byteLength
    ) {
      readBuffer = sliceBytes(rest, 0);
    } else {
      readBuffer = rest;
    }
  }

  async function parseHeaders(): Promise<{ status: number; headers: Record<string, string> }> {
    const headerEndIndex = await readUntil(
      CRLF_CRLF,
      MAX_TUNNEL_RESPONSE_HEADER_BYTES,
      () => new TunnelError("HTTP_PREMATURE_CLOSE", "stream closed while reading headers"),
      () =>
        tooLarge("HTTP_HEADERS_TOO_LARGE", `response headers exceed ${MAX_TUNNEL_RESPONSE_HEADER_BYTES} bytes`),
    );

    const headerBytes = readBuffer.subarray(0, headerEndIndex);
    const headerText = new TextDecoder("utf-8").decode(headerBytes);
    advanceReadBuffer(headerEndIndex + 4);
    const lines = headerText.split("\r\n");
    if (lines.length === 0) {
      throw new TunnelError("HTTP_MALFORMED_RESPONSE", "empty status line");
    }

    const statusLine = lines[0];
    const statusMatch = statusLine.match(/^HTTP\/1\.[01]\s+(\d{3})(?:\s+.*)?$/i);
    if (!statusMatch) {
      throw new TunnelError("HTTP_MALFORMED_STATUS_LINE", statusLine);
    }
    const status = parseInt(statusMatch[1], 10);

    const headers: Record<string, string> = {};
    for (let i = 1; i < lines.length; i++) {
      const line = lines[i];
      if (!line) continue;
      const colon = line.indexOf(":");
      if (colon === -1) continue;
      const name = line.substring(0, colon).trim().toLowerCase();
      const value = line.substring(colon + 1).trim();
      headers[name] = headers[name] !== undefined ? `${headers[name]}, ${value}` : value;
    }

    return { status, headers };
  }

  async function parseBody(status: number, headers: Record<string, string>): Promise<Uint8Array> {
    if (status < 200 || status === 204 || status === 304) {
      return new Uint8Array(0);
    }

    const transferEncoding = headers["transfer-encoding"]?.toLowerCase();
    if (transferEncoding && transferEncoding.includes("chunked")) {
      const chunks: Uint8Array[] = [];
      let bodyBytes = 0;
      const textDecoder = new TextDecoder("utf-8");

      while (true) {
        const crlfIndex = await readUntil(
          CRLF,
          MAX_TUNNEL_RESPONSE_HEADER_BYTES,
          () => new TunnelError("HTTP_PREMATURE_CLOSE", "stream closed while reading chunk size"),
          () => tooLarge("HTTP_CHUNK_SIZE_LINE_TOO_LARGE", "chunk-size line exceeds header cap"),
        );

        const sizeStr = textDecoder.decode(readBuffer.subarray(0, crlfIndex)).split(";")[0].trim();
        advanceReadBuffer(crlfIndex + 2);
        const chunkSize = parseInt(sizeStr, 16);
        if (isNaN(chunkSize) || chunkSize < 0) {
          throw new TunnelError("HTTP_INVALID_CHUNK_SIZE", `'${sizeStr}'`);
        }

        if (chunkSize === 0) {
          let trailerEnd = findSubarray(readBuffer, CRLF);
          while (trailerEnd === -1) {
            const next = await readChunk();
            if (next.length === 0) break;
            readBuffer = concatBytes(readBuffer, next);
            trailerEnd = findSubarray(readBuffer, CRLF);
          }
          if (trailerEnd !== -1) {
            if (trailerEnd === 0) {
              advanceReadBuffer(2);
            } else {
              let doubleCrlf = findSubarray(readBuffer, CRLF_CRLF);
              while (doubleCrlf === -1) {
                const next = await readChunk();
                if (next.length === 0) break;
                readBuffer = concatBytes(readBuffer, next);
                doubleCrlf = findSubarray(readBuffer, CRLF_CRLF);
              }
              if (doubleCrlf !== -1) {
                advanceReadBuffer(doubleCrlf + 4);
              }
            }
          }
          break;
        }

        bodyBytes += chunkSize;
        if (bodyBytes > MAX_TUNNEL_RESPONSE_BODY_BYTES) {
          throw tooLarge("HTTP_BODY_TOO_LARGE", `chunked body exceeds ${MAX_TUNNEL_RESPONSE_BODY_BYTES} bytes`);
        }
        await fillTo(
          chunkSize + 2,
          () => new TunnelError("HTTP_PREMATURE_CLOSE", "stream closed while reading chunk data"),
        );

        if (readBuffer[chunkSize] !== 0x0d || readBuffer[chunkSize + 1] !== 0x0a) {
          throw new TunnelError("HTTP_MALFORMED_CHUNK", "missing CRLF after chunk data");
        }
        // concatBytes(...chunks) copies every chunk into the returned buffer, so a view suffices here.
        chunks.push(readBuffer.subarray(0, chunkSize));
        advanceReadBuffer(chunkSize + 2);
      }

      return concatBytes(...chunks);
    }

    if (headers["content-length"] !== undefined) {
      const len = parseInt(headers["content-length"], 10);
      if (isNaN(len) || len < 0) {
        throw new TunnelError("HTTP_INVALID_CONTENT_LENGTH", `'${headers["content-length"]}'`);
      }
      if (len > MAX_TUNNEL_RESPONSE_BODY_BYTES) {
        throw tooLarge(
          "HTTP_BODY_TOO_LARGE",
          `content-length ${len} exceeds ${MAX_TUNNEL_RESPONSE_BODY_BYTES} bytes`,
        );
      }
      await fillTo(len, (have) => new TunnelError("HTTP_PREMATURE_CLOSE", `expected ${len} bytes, got ${have}`));
      const body = sliceBytes(readBuffer, 0, len);
      advanceReadBuffer(len);
      return body;
    }

    if (headers["connection"]?.toLowerCase() === "close") {
      const parts: Uint8Array[] = [readBuffer];
      let total = readBuffer.length;
      while (true) {
        if (total > MAX_TUNNEL_RESPONSE_BODY_BYTES) {
          throw tooLarge("HTTP_BODY_TOO_LARGE", `body exceeds ${MAX_TUNNEL_RESPONSE_BODY_BYTES} bytes`);
        }
        const next = await readChunk();
        if (next.length === 0) break;
        parts.push(next);
        total += next.length;
      }
      const body = concatBytes(...parts);
      if (body.length > MAX_TUNNEL_RESPONSE_BODY_BYTES) {
        throw tooLarge("HTTP_BODY_TOO_LARGE", `body exceeds ${MAX_TUNNEL_RESPONSE_BODY_BYTES} bytes`);
      }
      readBuffer = new Uint8Array(0);
      return body;
    }

    // Neither length nor chunked framing: the body bytes would be parsed as the next response.
    throw new TunnelError("HTTP_DESYNC", "response has neither content-length nor chunked framing");
  }

  async function doFetch(
    pathAndQuery: string,
    init?: FetchLikeInit,
  ): Promise<TunnelResponse> {
    const method = (init?.method || "GET").toUpperCase();
    const callerHeaders = init?.headers || {};

    let hasHost = false;
    let hasConnection = false;
    let hasContentLength = false;
    for (const k of Object.keys(callerHeaders)) {
      const lk = k.toLowerCase();
      if (lk === "host") hasHost = true;
      if (lk === "connection") hasConnection = true;
      if (lk === "content-length") hasContentLength = true;
    }

    let bodyBytes: Uint8Array | null = null;
    if (init?.body !== undefined) {
      if (typeof init.body === "string") {
        bodyBytes = new TextEncoder().encode(init.body);
      } else {
        bodyBytes = init.body;
      }
    }

    let reqStr = `${method} ${pathAndQuery} HTTP/1.1\r\n`;
    if (!hasHost) {
      reqStr += "Host: localhost\r\n";
    }
    if (!hasConnection) {
      reqStr += "Connection: keep-alive\r\n";
    }

    for (const [k, v] of Object.entries(callerHeaders)) {
      if (bodyBytes !== null && k.toLowerCase() === "content-length") continue;
      reqStr += `${k}: ${v}\r\n`;
    }

    if (bodyBytes !== null && !hasContentLength) {
      reqStr += `Content-Length: ${bodyBytes.length}\r\n`;
    } else if (bodyBytes !== null && hasContentLength) {
      reqStr += `Content-Length: ${bodyBytes.length}\r\n`;
    }

    reqStr += "\r\n";
    const headerBytes = new TextEncoder().encode(reqStr);
    const fullRequest = bodyBytes ? concatBytes(headerBytes, bodyBytes) : headerBytes;

    await stream.write(fullRequest);

    const { status, headers } = await parseHeaders();
    const body = await parseBody(status, headers);
    return { status, headers, body };
  }

  /**
   * Reads the refusal body of a failed upgrade. The gateway answers an occupancy or epoch
   * refusal before upgrading, so the typed code exists only there; without it the UI cannot
   * tell "someone else holds this terminal" from "your session expired", which are opposite
   * user actions. New gateways return typed JSON for occupancy; older ones put the code on
   * the first line. In both formats the holder is untrusted display text, never authority.
   */
  async function readUpgradeRefusal(
    status: number,
    resHeaders: Record<string, string>,
  ): Promise<{ code: string | null; detail?: string; takeoverSupported?: boolean; takenGeneration?: number }> {
    let refusal = "";
    try {
      const body = await parseBody(status, resHeaders);
      refusal = new TextDecoder("utf-8").decode(body);
    } catch {
      // An unreadable body must not mask the status.
      return { code: null };
    }
    if (resHeaders["content-type"]?.split(";", 1)[0]?.trim().toLowerCase() === "application/json") {
      let value: unknown;
      try { value = JSON.parse(refusal); } catch { return { code: null }; }
      if (status !== 409 || !value || typeof value !== "object" ||
        !("code" in value) || value.code !== "CONTROL_CONFLICT") return { code: null };
      const details = "details" in value ? value.details : null;
      const holder = details && typeof details === "object" && "holder" in details ? details.holder : null;
      const detail = typeof holder === "string" ? sanitizeAttachRefusalDetail(holder) : "";
      const takeoverSupported = !!details && typeof details === "object" &&
        "takeover" in details && details.takeover === true;
      const taken = details && typeof details === "object" && "takenGeneration" in details ? details.takenGeneration : undefined;
      return { code: value.code, ...(detail ? { detail } : {}), takeoverSupported,
        ...(typeof taken === "number" ? { takenGeneration: taken } : {}) };
    }
    const [firstLine, ...detailLines] = refusal.trimStart().split("\n");
    const code = (firstLine ?? "").trim();
    if (!/^[A-Z][A-Z0-9_]{2,63}$/.test(code)) return { code: null };
    const detail = sanitizeAttachRefusalDetail(detailLines.join(" "));
    return detail ? { code, detail } : { code };
  }

  async function doOpenWebSocket(
    pathAndQuery: string,
    headers?: Record<string, string>,
  ): Promise<TunnelWebSocket> {
    const keyBytes = getRandomBytes(16);
    const secWebSocketKey = bytesToBase64(keyBytes);

    let hasHost = false;
    const callerHeaders = headers || {};
    for (const k of Object.keys(callerHeaders)) {
      if (k.toLowerCase() === "host") hasHost = true;
    }

    let reqStr = `GET ${pathAndQuery} HTTP/1.1\r\n`;
    if (!hasHost) {
      reqStr += "Host: localhost\r\n";
    }
    reqStr += "Upgrade: websocket\r\n";
    reqStr += "Connection: Upgrade\r\n";
    reqStr += `Sec-WebSocket-Key: ${secWebSocketKey}\r\n`;
    reqStr += "Sec-WebSocket-Version: 13\r\n";
    if (pathAndQuery.startsWith("/api/v1/terminal/") &&
      !Object.keys(callerHeaders).some((name) => name.toLowerCase() === "x-ferryx-refusal-format")) {
      reqStr += "X-Ferryx-Refusal-Format: json\r\n";
    }

    for (const [k, v] of Object.entries(callerHeaders)) {
      const lk = k.toLowerCase();
      if (
        lk === "host" ||
        lk === "upgrade" ||
        lk === "connection" ||
        lk === "sec-websocket-key" ||
        lk === "sec-websocket-version"
      ) {
        continue;
      }
      reqStr += `${k}: ${v}\r\n`;
    }
    reqStr += "\r\n";

    await stream.write(new TextEncoder().encode(reqStr));

    const { status, headers: resHeaders } = await parseHeaders();
    if (status !== 101) {
      const { code, detail, takeoverSupported, takenGeneration } = await readUpgradeRefusal(status, resHeaders);
      if (code !== null) {
        // The message stays fixed text: `detail` is a server-supplied name, and an Error message
        // reaches consoles and generic error surfaces that never sanitize it.
        throw new TunnelError(code, `server returned status ${status} (${code})`, status, detail, takeoverSupported, takenGeneration);
      }
      throw new TunnelError("WEBSOCKET_UPGRADE_FAILED", `server returned status ${status}`, status);
    }

    const acceptExpectedRaw = new TextEncoder().encode(secWebSocketKey + WS_GUID);
    const digest = await crypto.subtle.digest("SHA-1", acceptExpectedRaw);
    const expectedAccept = bytesToBase64(new Uint8Array(digest));

    const receivedAccept = resHeaders["sec-websocket-accept"];
    if (receivedAccept !== expectedAccept) {
      throw new TunnelError(
        "WEBSOCKET_ACCEPT_MISMATCH",
        `expected accept header '${expectedAccept}', got '${receivedAccept}'`,
      );
    }

    isUpgraded = true;
    const initialBuffer = readBuffer;
    readBuffer = new Uint8Array(0);

    return createTunnelWebSocketInstance(stream, initialBuffer, onSilent);
  }

  return {
    fetchLike(pathAndQuery: string, init?: FetchLikeInit): Promise<TunnelResponse> {
      return schedule(
        () => doFetch(pathAndQuery, init),
        init?.timeoutMs ?? DEFAULT_TUNNEL_REQUEST_TIMEOUT_MS,
        init?.signal,
      );
    },
    openWebSocket(pathAndQuery: string, headers?: Record<string, string>): Promise<TunnelWebSocket> {
      return schedule(() => doOpenWebSocket(pathAndQuery, headers), DEFAULT_TUNNEL_REQUEST_TIMEOUT_MS);
    },
    close(): void {
      isClosed = true;
      markClosed();
      stream.close();
    },
    get isClosed(): boolean {
      return isClosed || stream.isClosed === true;
    },
  };
}

/**
 * Tells a peer that is gone from one that has nothing to say: after SOCKET_QUIET_MS without a byte
 * it calls `ping`, and after SOCKET_ANSWER_MS more without a byte it calls `onSilent`. A wait
 * that ended late starts again with a new ping, because the answer may still be queued behind it.
 */
function watchForSilence(ping: () => void, onSilent: () => void): { heard(): void; stop(): void } {
  let timer: ReturnType<typeof setTimeout> | undefined;
  const heard = () => {
    clearTimeout(timer);
    timer = setTimeout(probe, SOCKET_QUIET_MS);
  };
  const probe = () => {
    const due = Date.now() + SOCKET_ANSWER_MS;
    timer = setTimeout(() => {
      if (Date.now() - due > SOCKET_TIMER_SLACK_MS) probe();
      else onSilent();
    }, SOCKET_ANSWER_MS);
    ping();
  };
  heard();
  return { heard, stop: () => clearTimeout(timer) };
}

function createTunnelWebSocketInstance(
  stream: TunnelByteStream,
  initialBuffer: Uint8Array,
  onSilent?: () => void,
): TunnelWebSocket {
  let readyState = WS_OPEN;
  let binaryType = "arraybuffer";
  let buffer: Uint8Array = initialBuffer;
  let isClosing = false;

  let onopenCallback: ((event: Event) => void) | null = null;
  let onmessageCallback: ((event: TunnelMessageEvent) => void) | null = null;
  let onerrorCallback: ((event: TunnelErrorEvent) => void) | null = null;
  let oncloseCallback: ((event: TunnelCloseEvent) => void) | null = null;
  // Messages that arrive before the caller assigns onmessage (frames glued to the 101, or read
  // while the socket is still being handed over); flushed in order on assignment.
  let undelivered: TunnelMessageEvent[] = [];
  // A close that happens before the caller assigns onclose (a stream that already ended, or a
  // close frame glued to the 101); replayed on assignment, after any undelivered messages.
  let undeliveredClose: TunnelCloseEvent | null = null;

  let writeQueue: Promise<void> = Promise.resolve();

  // RFC 6455 pings: every daemon's WebSocket library answers them, and no application code sees one.
  const watch = onSilent && watchForSilence(
    () => void sendFrame(0x9, new Uint8Array(0)),
    () => {
      onSilent();
      handleClose(1006, "", false);
    },
  );

  function enqueueWrite(frame: Uint8Array): Promise<void> {
    const next = writeQueue.then(
      () => stream.write(frame),
      () => stream.write(frame),
    ).catch((err) => {
      handleError(err);
    });
    writeQueue = next;
    return next;
  }

  function handleError(err: unknown) {
    if (onerrorCallback) {
      onerrorCallback({ error: err, message: err instanceof Error ? err.message : String(err) });
    }
  }

  function handleClose(code: number, reason: string, wasClean: boolean) {
    if (readyState === WS_CLOSED) return;
    readyState = WS_CLOSED;
    watch?.stop();
    stream.close();
    undeliveredClose = { code, reason, wasClean };
    deliverClose();
  }

  /** Delivers the recorded close once onclose is set and no buffered message is still owed first. */
  function deliverClose() {
    if (!undeliveredClose || !oncloseCallback) return;
    if (onmessageCallback && undelivered.length > 0) return;
    const event = undeliveredClose;
    undeliveredClose = null;
    oncloseCallback(event);
  }

  async function sendFrame(opcode: number, payload: Uint8Array): Promise<void> {
    const frame = encodeClientFrame(opcode, payload);
    return enqueueWrite(frame);
  }

  function deliverMessage(opcode: number, payload: Uint8Array) {
    const event: TunnelMessageEvent = { data: opcode === 0x1 ? new TextDecoder("utf-8").decode(payload) : payload };
    if (!onmessageCallback || undelivered.length > 0) {
      undelivered.push(event);
      return;
    }
    onmessageCallback(event);
  }

  function flushUndelivered() {
    while (onmessageCallback && undelivered.length > 0) {
      const event = undelivered.shift()!;
      onmessageCallback(event);
    }
    deliverClose();
  }

  async function runReceiveLoop() {
    let fragmentedOpcode = 0;
    let fragmentedPayloads: Uint8Array[] = [];
    let fragmentedBytes = 0;

    /**
     * Reads until `buffer` holds at least `minLength` bytes, collecting chunks and joining them
     * once, so a large frame arriving in many chunks is copied once instead of once per chunk.
     * Returns false on EOF.
     */
    const fillBuffer = async (minLength: number): Promise<boolean> => {
      if (buffer.length >= minLength) return true;
      const parts: Uint8Array[] = [buffer];
      let total = buffer.length;
      try {
        while (total < minLength) {
          const chunk = await stream.read();
          if (chunk.length === 0) return false;
          // The read loop may still end one read after the close.
          if (readyState !== WS_CLOSED) watch?.heard();
          parts.push(chunk);
          total += chunk.length;
        }
        return true;
      } finally {
        buffer = parts.length === 1 ? parts[0] : concatBytes(...parts);
      }
    };

    try {
      while (readyState !== WS_CLOSED) {
        if (!(await fillBuffer(2))) {
          handleClose(1006, "Abnormal closure", false);
          return;
        }

        const byte0 = buffer[0];
        const byte1 = buffer[1];
        const fin = (byte0 & 0x80) !== 0;
        const opcode = byte0 & 0x0f;
        const hasMask = (byte1 & 0x80) !== 0;
        let payloadLen = byte1 & 0x7f;
        let headerSize = 2;

        if ((byte0 & 0x70) !== 0) {
          throw new WsFailure(
            WS_CLOSE_PROTOCOL_ERROR,
            "protocol error",
            "PROTOCOL_ERROR: nonzero RSV bits without a negotiated extension",
          );
        }
        if ((opcode & 0x08) !== 0 && (!fin || payloadLen > MAX_WS_CONTROL_PAYLOAD)) {
          throw new WsFailure(
            WS_CLOSE_PROTOCOL_ERROR,
            "protocol error",
            "PROTOCOL_ERROR: control frame is fragmented or longer than 125 bytes",
          );
        }

        if (payloadLen === 126) {
          headerSize += 2;
        } else if (payloadLen === 127) {
          headerSize += 8;
        }
        if (hasMask) {
          headerSize += 4;
        }

        if (!(await fillBuffer(headerSize))) {
          handleClose(1006, "Abnormal closure", false);
          return;
        }

        let offset = 2;
        if (payloadLen === 126) {
          const view = new DataView(buffer.buffer, buffer.byteOffset + offset, 2);
          payloadLen = view.getUint16(0, false);
          offset += 2;
        } else if (payloadLen === 127) {
          const view = new DataView(buffer.buffer, buffer.byteOffset + offset, 8);
          const high = view.getUint32(0, false);
          const low = view.getUint32(4, false);
          if (high !== 0) {
            throw new WsFailure(
              WS_CLOSE_MESSAGE_TOO_BIG,
              "message too big",
              `FRAME_TOO_LARGE: frame exceeds ${MAX_TUNNEL_WS_MESSAGE_BYTES} bytes`,
            );
          }
          payloadLen = low;
          offset += 8;
        }

        const messageBytes = opcode === 0x0 ? fragmentedBytes + payloadLen : payloadLen;
        if (messageBytes > MAX_TUNNEL_WS_MESSAGE_BYTES) {
          throw new WsFailure(
            WS_CLOSE_MESSAGE_TOO_BIG,
            "message too big",
            `FRAME_TOO_LARGE: message exceeds ${MAX_TUNNEL_WS_MESSAGE_BYTES} bytes`,
          );
        }

        let maskKey: Uint8Array | null = null;
        if (hasMask) {
          maskKey = sliceBytes(buffer, offset, offset + 4);
          offset += 4;
        }

        const frameTotalSize = headerSize + payloadLen;
        if (!(await fillBuffer(frameTotalSize))) {
          handleClose(1006, "Abnormal closure", false);
          return;
        }

        // The payload is copied out (callers may keep or read its whole .buffer); the remainder
        // is a view, never another copy.
        const rawPayload = sliceBytes(buffer, offset, offset + payloadLen);
        buffer = buffer.subarray(frameTotalSize);

        let payload: Uint8Array;
        if (hasMask && maskKey) {
          payload = new Uint8Array(rawPayload.length);
          for (let i = 0; i < rawPayload.length; i++) {
            payload[i] = rawPayload[i] ^ maskKey[i % 4];
          }
        } else {
          payload = rawPayload;
        }

        if (opcode === 0x8) {
          let code = 1005;
          let reason = "";
          if (payload.length >= 2) {
            const view = new DataView(payload.buffer, payload.byteOffset, 2);
            code = view.getUint16(0, false);
            if (payload.length > 2) {
              reason = new TextDecoder("utf-8").decode(sliceBytes(payload, 2));
            }
          }
          if (readyState === WS_OPEN && !isClosing) {
            try {
              await sendFrame(0x8, payload);
            } catch {}
          }
          handleClose(code, reason, true);
          return;
        } else if (opcode === 0x9) {
          try {
            await sendFrame(0xA, payload);
          } catch (err) {
            handleError(err);
          }
        } else if (opcode === 0xA) {
        } else if (opcode === 0x0) {
          if (fragmentedOpcode === 0) {
            throw new TunnelError("PROTOCOL_ERROR", "unexpected continuation frame");
          }
          fragmentedPayloads.push(payload);
          fragmentedBytes += payload.length;
          if (fin) {
            const assembled = concatBytes(...fragmentedPayloads);
            const deliverOp = fragmentedOpcode;
            fragmentedOpcode = 0;
            fragmentedPayloads = [];
            fragmentedBytes = 0;
            deliverMessage(deliverOp, assembled);
          }
        } else if (opcode === 0x1 || opcode === 0x2) {
          if (!fin) {
            fragmentedOpcode = opcode;
            fragmentedPayloads = [payload];
            fragmentedBytes = payload.length;
          } else {
            deliverMessage(opcode, payload);
          }
        } else {
          throw new TunnelError("PROTOCOL_ERROR", `unsupported opcode 0x${opcode.toString(16)}`);
        }
      }
    } catch (err) {
      handleError(err);
      if (err instanceof WsFailure) {
        if (readyState === WS_OPEN) {
          readyState = WS_CLOSING;
          isClosing = true;
          await sendFrame(0x8, encodeClosePayload(err.closeCode, err.closeReason));
        }
        handleClose(err.closeCode, err.closeReason, false);
      } else {
        handleClose(1006, "Stream read error", false);
      }
    }
  }

  runReceiveLoop();

  queueMicrotask(() => {
    if (readyState === WS_OPEN && onopenCallback) {
      const event = typeof Event !== "undefined" ? new Event("open") : ({ type: "open" } as Event);
      onopenCallback(event);
    }
  });

  const ws: TunnelWebSocket = {
    send(data: Uint8Array | string): void {
      if (readyState !== WS_OPEN) {
        throw new TunnelError("INVALID_STATE", "WebSocket is not open");
      }
      if (typeof data === "string") {
        const payload = new TextEncoder().encode(data);
        sendFrame(0x1, payload).catch((err) => handleError(err));
      } else {
        sendFrame(0x2, data).catch((err) => handleError(err));
      }
    },
    close(code?: number, reason?: string): void {
      if (readyState === WS_CLOSING || readyState === WS_CLOSED) return;
      readyState = WS_CLOSING;
      isClosing = true;

      const payload = code !== undefined ? encodeClosePayload(code, reason) : new Uint8Array(0);

      sendFrame(0x8, payload).finally(() => {
        handleClose(code ?? 1000, reason ?? "", true);
      });
    },
    get readyState() {
      return readyState;
    },
    get binaryType() {
      return binaryType;
    },
    set binaryType(val: string) {
      binaryType = val;
    },
    get onopen() {
      return onopenCallback;
    },
    set onopen(cb: ((event: Event) => void) | null) {
      onopenCallback = cb;
    },
    get onmessage() {
      return onmessageCallback;
    },
    set onmessage(cb: ((event: TunnelMessageEvent) => void) | null) {
      onmessageCallback = cb;
      flushUndelivered();
    },
    get onerror() {
      return onerrorCallback;
    },
    set onerror(cb: ((event: TunnelErrorEvent) => void) | null) {
      onerrorCallback = cb;
    },
    get onclose() {
      return oncloseCallback;
    },
    set onclose(cb: ((event: TunnelCloseEvent) => void) | null) {
      oncloseCallback = cb;
      // Deferred so an onmessage assigned in the same tick still receives earlier messages first.
      if (undeliveredClose) queueMicrotask(deliverClose);
    },
  };

  return ws;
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

// ---------------------------------------------------------------------------------------------
// Native direct route probe seam
// ---------------------------------------------------------------------------------------------

/** Tauri command (mobile shell) that dials a direct route and runs the Rust Noise IK handshake. */
export const NATIVE_DIRECT_PROBE_COMMAND = "native_direct_probe";

/**
 * Arguments of `native_direct_probe`. The native side dials `origin` over a direct WebSocket
 * outside the WebView (so no mixed-content block applies), runs the attach handshake with the
 * prologue `ferryx-attach-v1:{machineId}:direct:{enrollmentEpoch}` against
 * `machineAttachPublicKey`, and closes the socket. No credential or pairing token is sent.
 */
export interface NativeDirectProbeRequest {
  origin: string;
  machineId: string;
  enrollmentEpoch: string;
  machineAttachPublicKey: string;
  timeoutMs: number;
}

/** What `native_direct_probe` answers; `machineAttachPublicKey` is the key the handshake proved. */
export type NativeDirectProbeResponse =
  | { ok: true; rttMs: number; machineAttachPublicKey: string }
  | { ok: false; code: string; detail?: string };

export type NativeDirectProbe = (
  request: NativeDirectProbeRequest,
  signal: AbortSignal,
) => Promise<NativeDirectProbeResponse>;

type InvokeFn = (command: string, args: Record<string, unknown>) => Promise<unknown>;

/**
 * The production adapter: invokes `native_direct_probe`. Tauri cannot cancel an in-flight
 * command, so an abort settles the probe immediately and the late native answer is ignored.
 */
export function createTauriNativeDirectProbe(invokeFn?: InvokeFn): NativeDirectProbe {
  return async (request, signal) => {
    const invoke: InvokeFn = invokeFn ?? (await import("@tauri-apps/api/core")).invoke;
    if (signal.aborted) return { ok: false, code: "TIMEOUT" };
    return new Promise<NativeDirectProbeResponse>((resolve) => {
      const onAbort = () => resolve({ ok: false, code: "TIMEOUT" });
      signal.addEventListener("abort", onAbort, { once: true });
      invoke(NATIVE_DIRECT_PROBE_COMMAND, { request }).then(
        (answer) => {
          signal.removeEventListener("abort", onAbort);
          resolve(answer as NativeDirectProbeResponse);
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

const NATIVE_PROBE_FAILURE_CODES: readonly AuthenticatedProbeFailureCode[] = [
  "MACHINE_KEY_CHANGED", "HANDSHAKE_FAILED", "UNAUTHENTICATED", "UNREACHABLE", "TIMEOUT",
];

/** Adapts a native probe to the `probeRoute` callback of the authenticated race. */
export function nativeProbeRoute(
  probe: NativeDirectProbe,
  context: { machineId: string; enrollmentEpoch: string; timeoutMs?: number },
): ProbeRoute {
  return async (candidate, pinnedAttachPubKey, signal): Promise<AuthenticatedProbeVerdict> => {
    const answer = await probe({
      origin: candidate.url,
      machineId: context.machineId,
      enrollmentEpoch: context.enrollmentEpoch,
      machineAttachPublicKey: pinnedAttachPubKey,
      timeoutMs: context.timeoutMs ?? DEFAULT_AUTHENTICATED_PROBE_TIMEOUT_MS,
    }, signal);
    if (!answer || typeof answer !== "object") return { ok: false, code: "UNAUTHENTICATED" };
    if (answer.ok === true) {
      return { ok: true, rttMs: answer.rttMs, authenticatedAttachPublicKey: answer.machineAttachPublicKey };
    }
    const code = NATIVE_PROBE_FAILURE_CODES.find((known) => known === answer.code) ?? "HANDSHAKE_FAILED";
    return { ok: false, code, detail: answer.detail };
  };
}

export interface NativeDirectRouteRaceOptions {
  candidates: readonly CandidateEndpoint[];
  machineId: string;
  enrollmentEpoch: string;
  machineAttachPublicKey: string;
  transportPreference?: TransportPreference;
  runtime?: DirectRuntime;
  /** Injectable for tests; defaults to the `native_direct_probe` Tauri command. */
  nativeDirectProbe?: NativeDirectProbe;
  timeoutMs?: number;
  now?: () => number;
}

/**
 * Races the host's direct routes through the native Noise IK probe. The web/PWA runtime never
 * reaches the probe (see `raceAuthenticatedDirectRoute`), so the Tauri module is loaded only in
 * the native shell.
 */
export function raceNativeDirectRoute(options: NativeDirectRouteRaceOptions): Promise<DirectRouteDecision> {
  const probe = options.nativeDirectProbe ?? createTauriNativeDirectProbe();
  return raceAuthenticatedDirectRoute(options.candidates, {
    probeRoute: nativeProbeRoute(probe, {
      machineId: options.machineId,
      enrollmentEpoch: options.enrollmentEpoch,
      timeoutMs: options.timeoutMs,
    }),
    pinnedAttachPubKey: options.machineAttachPublicKey,
    runtime: options.runtime,
    transportPreference: options.transportPreference,
    timeoutMs: options.timeoutMs,
    now: options.now,
  });
}
