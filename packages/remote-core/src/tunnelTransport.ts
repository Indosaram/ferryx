import { bytesToBase64, concatBytes, sliceBytes } from "./bytes";
import { systemClock, type ClockPort, type RandomPort, type TunnelCryptoPort } from "./ports";
import {
  sanitizeAttachRefusalDetail,
  TunnelError,
  WS_CLOSED,
  WS_CLOSING,
  WS_OPEN,
  type FetchLikeInit,
  type TunnelByteStream,
  type TunnelCloseEvent,
  type TunnelErrorEvent,
  type TunnelMessageEvent,
  type TunnelResponse,
  type TunnelTransport,
  type TunnelWebSocket,
} from "./tunnel";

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

const READ_BUFFER_DETACH_MIN_BYTES = 64 * 1024;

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

function encodeClientFrame(random: RandomPort, opcode: number, payload: Uint8Array): Uint8Array {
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

  const mask = random.randomBytes(4);
  frame.set(mask, offset);
  offset += 4;

  for (let i = 0; i < len; i++) {
    frame[offset + i] = payload[i] ^ mask[i % 4];
  }

  return frame;
}

export interface TunnelTransportOptions {
  crypto: TunnelCryptoPort;
  clock?: ClockPort;
  /** Watches each WebSocket of the transport for silence; called right before it is closed for that. */
  onSilent?: () => void;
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
 * With `options.onSilent`, a WebSocket that receives nothing for a while is pinged, and one that does not
 * answer either is closed as an abnormal closure, right after `onSilent` was called.
 */
export function createTunnelTransport(stream: TunnelByteStream, options: TunnelTransportOptions): TunnelTransport {
  const { crypto, clock = systemClock } = options;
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
      let cancelDeadline: () => void = () => {};
      const finish = (complete: () => void) => {
        if (settled) return;
        settled = true;
        signal?.removeEventListener("abort", onAbort);
        // An in-flight request keeps its deadline until the response has drained.
        if (!started || workDone) cancelDeadline();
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
      cancelDeadline = clock.after(timeoutMs, () => {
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
      });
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
            cancelDeadline();
            finish(() => resolve(value));
          },
          (err) => {
            workDone = true;
            cancelDeadline();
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
  ): Promise<{ code: string | null; detail?: string; takeoverSupported?: boolean }> {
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
      return { code: value.code, ...(detail ? { detail } : {}), takeoverSupported };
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
    const keyBytes = crypto.randomBytes(16);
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
      const { code, detail, takeoverSupported } = await readUpgradeRefusal(status, resHeaders);
      const wait = Number(resHeaders["retry-after"]);
      const retryAfterSeconds = wait > 0 ? wait : undefined;
      if (code !== null) {
        // The message stays fixed text: `detail` is a server-supplied name, and an Error message
        // reaches consoles and generic error surfaces that never sanitize it.
        throw new TunnelError(code, `server returned status ${status} (${code})`, status, detail, takeoverSupported, retryAfterSeconds);
      }
      throw new TunnelError("WEBSOCKET_UPGRADE_FAILED", `server returned status ${status}`, status, undefined, false, retryAfterSeconds);
    }

    const acceptExpectedRaw = new TextEncoder().encode(secWebSocketKey + WS_GUID);
    const expectedAccept = bytesToBase64(await crypto.sha1(acceptExpectedRaw));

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

    return createTunnelWebSocketInstance(stream, initialBuffer, crypto, clock, options.onSilent);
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
function watchForSilence(
  clock: ClockPort,
  ping: () => void,
  onSilent: () => void,
): { heard(): void; stop(): void } {
  let cancel: () => void = () => {};
  const heard = () => {
    cancel();
    cancel = clock.after(SOCKET_QUIET_MS, probe);
  };
  const probe = () => {
    const due = clock.now() + SOCKET_ANSWER_MS;
    cancel = clock.after(SOCKET_ANSWER_MS, () => {
      if (clock.now() - due > SOCKET_TIMER_SLACK_MS) probe();
      else onSilent();
    });
    ping();
  };
  heard();
  return { heard, stop: () => cancel() };
}

function createTunnelWebSocketInstance(
  stream: TunnelByteStream,
  initialBuffer: Uint8Array,
  random: RandomPort,
  clock: ClockPort,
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
    clock,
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
    const frame = encodeClientFrame(random, opcode, payload);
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
