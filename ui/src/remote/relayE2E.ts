import type { CandidateEndpoint } from "../lib/directPathUpgrade";
import { dialRelay, homeRelayOf, hostRouteKind, type HomeRelayFields, type HomeRelayRoute } from "../lib/homeRelay";
import type { HostEndpoint } from "../state/remoteHostStore";
import type { AttachKeyPair } from "./accountAttach";
import type { OpenTunnelParams } from "./accountSession";
import type { FetchLikeInit, TunnelResponse, TunnelTransport, TunnelWebSocket } from "./attachTunnel";
import { fetchWithDeadline, remoteApiUrl, remoteSocketUrl, SocketTicketError } from "./remoteClient";

/** Typed code for a relay host this client cannot encrypt to (no attach key, e.g. paired by PIN). */
export const REPAIR_REQUIRED = "REPAIR_REQUIRED";
/** The relay's refusal of a plaintext proxy request (HTTP 426). */
export const E2E_REQUIRED = "E2E_REQUIRED";
/**
 * Client-side refusal of a host route this client sends only inside a paired end-to-end channel,
 * when no encrypted relay tunnel is registered for it.
 */
export const E2E_CHANNEL_REQUIRED = "E2E_CHANNEL_REQUIRED";

export const RELAY_REPAIR_MESSAGE =
  "This device was paired with a PIN, so relay traffic to this machine is not end-to-end encrypted. Re-pair it through your Ferryx account to encrypt it.";

export class RelayRepairRequiredError extends Error {
  readonly code = REPAIR_REQUIRED;
  constructor(message: string = RELAY_REPAIR_MESSAGE) {
    super(message);
    this.name = "RelayRepairRequiredError";
  }
}

/** A typed failure to allocate or open an end-to-end encrypted relay session. */
export class RelayE2EError extends Error {
  readonly code: string;
  readonly status?: number;
  constructor(code: string, message: string, status?: number) {
    super(message);
    this.name = "RelayE2EError";
    this.code = code;
    this.status = status;
  }
}

export const CLIENT_BUILD_HEADER = "X-Ferryx-Client-Build";
/**
 * Response header a relay that understands `?e2e=1` sends on every `/attach/session` answer.
 * With it present, a 4xx is a real refusal (typed RelayE2EError) rather than E2E_UNSUPPORTED.
 */
export const RELAY_E2E_AWARE_HEADER = "x-ferryx-relay-e2e";
/** Typed code for a relay that predates device-token `?e2e=1` allocation; never a plaintext downgrade. */
export const E2E_UNSUPPORTED = "E2E_UNSUPPORTED";

/** The build identity sent to the relay so it can tell which clients still use plaintext. */
export function clientBuild(): string {
  return typeof __FERRYX_BUILD__ === "string" && __FERRYX_BUILD__ ? __FERRYX_BUILD__ : "dev";
}

/** Moves bytes for one machine through an encrypted attach session instead of the relay proxy. */
export interface RelayE2ETransport {
  fetchLike(pathAndQuery: string, init?: FetchLikeInit): Promise<TunnelResponse>;
  openWebSocket(pathAndQuery: string, headers?: Record<string, string>): Promise<TunnelWebSocket>;
  /**
   * A request the host may hold open (a long-poll). The shared HTTP stream serves one request at
   * a time, so a held request there would stall every request behind it; this one rides its own
   * encrypted session instead. Absent means the transport has only the shared stream.
   */
  fetchHeld?(pathAndQuery: string, init?: FetchLikeInit): Promise<TunnelResponse>;
}

const registry = new Map<string, RelayE2ETransport>();

function registryKey(baseUrl: string): string {
  return baseUrl.replace(/\/+$/, "");
}

/** Routes every remoteFetch/remoteOpenSocket for `baseUrl` through `transport`; returns the unregister function. */
export function registerRelayE2E(baseUrl: string, transport: RelayE2ETransport): () => void {
  const key = registryKey(baseUrl);
  registry.set(key, transport);
  return () => {
    if (registry.get(key) === transport) registry.delete(key);
  };
}

export function relayE2EFor(baseUrl: string): RelayE2ETransport | null {
  return registry.get(registryKey(baseUrl)) ?? null;
}

function isRelayHostUrl(url: string): boolean {
  const trimmed = url.trim();
  if (!trimmed) return false;
  // Protocol-relative paths (e.g. `//host/...`) can escape origin parsing and leak credentials.
  if (trimmed.startsWith("//")) return true;
  const fallbackOrigin =
    typeof globalThis !== "undefined" && typeof globalThis.location?.origin === "string"
      ? globalThis.location.origin
      : "http://invalid.local";
  try {
    const parsed = new URL(trimmed, fallbackOrigin);
    let decoded: string;
    try {
      decoded = decodeURIComponent(parsed.pathname);
    } catch {
      // Malformed percent-encoding fails closed so it can never bypass the `/host/` gate.
      return true;
    }
    const normalized = decoded.replace(/\/+/g, "/").toLowerCase();
    return normalized === "/host" || normalized.startsWith("/host/");
  } catch {
    // Unparseable URL fails closed.
    return true;
  }
}

function headerRecord(headers: HeadersInit | undefined): Record<string, string> {
  if (!headers) return {};
  if (headers instanceof Headers || Array.isArray(headers)) {
    const out: Record<string, string> = {};
    new Headers(headers).forEach((value, key) => {
      out[key] = value;
    });
    return out;
  }
  const out: Record<string, string> = {};
  for (const [key, value] of Object.entries(headers)) out[key] = String(value);
  return out;
}

async function bodyBytes(body: BodyInit | null | undefined): Promise<Uint8Array | string | undefined> {
  if (body === null || body === undefined) return undefined;
  if (typeof body === "string") return body;
  if (body instanceof Uint8Array) return body;
  if (body instanceof ArrayBuffer) return new Uint8Array(body);
  if (ArrayBuffer.isView(body)) return new Uint8Array(body.buffer, body.byteOffset, body.byteLength);
  if (body instanceof URLSearchParams) return body.toString();
  return new Uint8Array(await new Response(body).arrayBuffer());
}

function tunnelResponse(raw: TunnelResponse): Response {
  const nullBody = raw.status === 204 || raw.status === 205 || raw.status === 304;
  if (nullBody) return new Response(null, { status: raw.status, headers: raw.headers });
  // The tunnel hands over a fresh, exclusively owned body: wrap it as a view instead of copying
  // (up to 16 MiB). Only a SharedArrayBuffer-backed body, which BodyInit rejects, is copied.
  const { buffer, byteOffset, byteLength } = raw.body;
  const body = buffer instanceof ArrayBuffer ? new Uint8Array(buffer, byteOffset, byteLength) : raw.body.slice();
  return new Response(body, { status: raw.status, headers: raw.headers });
}

function errorCode(data: unknown): string | null {
  if (!data || typeof data !== "object") return null;
  const record = data as { code?: unknown; error?: { code?: unknown } };
  if (typeof record.code === "string") return record.code;
  if (record.error && typeof record.error === "object" && typeof record.error.code === "string") return record.error.code;
  return null;
}

async function throwIfE2ERequired(response: Response): Promise<void> {
  if (response.status !== 426) return;
  let code: string | null = null;
  try {
    code = errorCode(await response.clone().json());
  } catch {
    code = null;
  }
  if (code === E2E_REQUIRED) throw new RelayRepairRequiredError();
}

/**
 * One host API request. A base registered with registerRelayE2E is reached only inside its
 * encrypted tunnel; any other base uses plain fetch, tagged with the client build on relay
 * `/host/` URLs. A relay refusing plaintext (426 E2E_REQUIRED) rejects with RelayRepairRequiredError.
 */
export async function remoteFetch(baseUrl: string, path: string, init: RequestInit = {}): Promise<Response> {
  return remoteFetchOn(baseUrl, path, init, false);
}

/**
 * remoteFetch for a request the host holds open until it has news (a long-poll). Inside an
 * encrypted tunnel it rides a session of its own, so it never queues the requests behind it, and
 * it gets `timeoutMs` instead of the shared stream's default deadline. Plain fetch runs each
 * request on its own connection already, so it only needs the longer deadline.
 */
export async function remoteFetchHeld(
  baseUrl: string,
  path: string,
  init: RequestInit = {},
  timeoutMs: number,
): Promise<Response> {
  return remoteFetchOn(baseUrl, path, init, true, timeoutMs);
}

async function remoteFetchOn(
  baseUrl: string,
  path: string,
  init: RequestInit,
  held: boolean,
  timeoutMs?: number,
): Promise<Response> {
  const e2e = relayE2EFor(baseUrl);
  if (e2e) {
    init.signal?.throwIfAborted();
    const request: FetchLikeInit = {
      method: init.method,
      headers: headerRecord(init.headers),
      body: await bodyBytes(init.body),
      signal: init.signal ?? undefined,
      ...(timeoutMs === undefined ? {} : { timeoutMs }),
    };
    const raw = held && e2e.fetchHeld ? await e2e.fetchHeld(path, request) : await e2e.fetchLike(path, request);
    init.signal?.throwIfAborted();
    return tunnelResponse(raw);
  }
  const url = remoteApiUrl(baseUrl, path);
  // Plaintext relay proxy routes are dropped: any `/host/...` base or resolved target without a
  // registered Noise IK E2E transport fails closed client-side before sending plaintext traffic.
  if (path.trim().startsWith("//") || isRelayHostUrl(baseUrl) || isRelayHostUrl(url)) {
    throw new RelayRepairRequiredError();
  }
  const response = await fetchWithDeadline(url, init, timeoutMs);
  await throwIfE2ERequired(response);
  return response;
}

/**
 * A host request that must never travel as plaintext relay HTTP (history search, device logs,
 * git writes, Mail): like [`remoteFetch`], but sent only through the Noise IK transport
 * registered for `baseUrl`, and refused with a typed `E2E_CHANNEL_REQUIRED` error when none is
 * registered.
 */
export async function remoteFetchE2E(baseUrl: string, path: string, init: RequestInit = {}): Promise<Response> {
  if (!relayE2EFor(baseUrl)) {
    throw new RelayE2EError(E2E_CHANNEL_REQUIRED, "This request is only sent over an end-to-end encrypted channel.");
  }
  return remoteFetch(baseUrl, path, init);
}

/**
 * Where one host WebSocket comes from: an open socket inside the registered tunnel (bearer in the
 * tunnel), or a single-use ticketed URL the caller dials itself. Returning the URL lets the caller
 * construct the native socket and attach its handlers in the same tick, so no early frame is lost.
 */
export async function remoteSocketTarget(
  baseUrl: string,
  target: string,
  token: string,
  signal?: AbortSignal,
): Promise<string | TunnelWebSocket> {
  const e2e = relayE2EFor(baseUrl);
  if (e2e) {
    return await e2e.openWebSocket(target, { Authorization: `Bearer ${token}` });
  }
  const queryAt = target.indexOf("?");
  const path = queryAt === -1 ? target : target.slice(0, queryAt);
  if (path.trim().startsWith("//") || isRelayHostUrl(baseUrl) || isRelayHostUrl(remoteApiUrl(baseUrl, path))) {
    throw new RelayRepairRequiredError();
  }
  let url: string;
  // Tickets bind the path; a query (terminal geometry) rides on the socket URL itself.
  try {
    url = await remoteSocketUrl(baseUrl, path, token, signal);
  } catch (error) {
    if (error instanceof SocketTicketError && error.status === 426) throw new RelayRepairRequiredError();
    throw error;
  }
  if (queryAt !== -1) {
    const socketUrl = new URL(url);
    for (const [key, value] of new URLSearchParams(target.slice(queryAt + 1))) socketUrl.searchParams.set(key, value);
    url = socketUrl.toString();
  }
  signal?.throwIfAborted();
  return url;
}

/** One host WebSocket: inside the registered tunnel (bearer in the tunnel) or by a single-use ticket. */
export async function remoteOpenSocket(
  baseUrl: string,
  target: string,
  token: string,
  signal?: AbortSignal,
): Promise<WebSocket | TunnelWebSocket> {
  const opened = await remoteSocketTarget(baseUrl, target, token, signal);
  return typeof opened === "string" ? new WebSocket(opened) : opened;
}

type OpenedTunnel = { transport: TunnelTransport; close: () => void };

export interface RelayE2EDeps {
  fetch?: typeof fetch;
  openTunnel?: (params: OpenTunnelParams) => Promise<OpenedTunnel>;
}

export interface OpenRelayE2ETransportParams {
  /** The canonical relay. */
  relayOrigin: string;
  /** The machine's home route, read at every dial; absent keeps every dial on `relayOrigin`. */
  route?: HomeRelayRoute;
  machineId: string;
  enrollmentEpoch: string | number;
  machineAttachPublicKey: string;
  /** The device attach key; a promise is awaited on first use, so registration never waits for it. */
  attachKey: AttachKeyPair | Promise<AttachKeyPair>;
  /** Device token (or account session token) authorizing the `?e2e=1` allocation. */
  bearer: string;
  deps?: RelayE2EDeps;
}

export interface RelayE2EConnection extends RelayE2ETransport {
  close(): void;
  readonly isClosed: boolean;
}

const E2E_ALLOCATION_TIMEOUT_MS = 15_000;
/** Backoff for a failed allocation the relay will keep failing (machine offline, rate limited). */
export const E2E_ALLOCATION_BACKOFF_INITIAL_MS = 2_000;
export const E2E_ALLOCATION_BACKOFF_MAX_MS = 30_000;
const BACKOFF_CODES = new Set(["MACHINE_OFFLINE", "RATE_LIMITED"]);
/**
 * Allocation refusals no retry can fix: a revoked device token (re-pair) or a relay too old to
 * carry ciphertext (update the relay). The transport caches them for its lifetime, and a caller
 * stops reconnecting and shows the reason instead.
 */
const PERMANENT_CODES: ReadonlySet<string> = new Set(["UNAUTHORIZED", E2E_UNSUPPORTED]);

/** True for a typed allocation failure that retrying cannot fix (see PERMANENT_CODES). */
export function isPermanentRelayE2EFailure(error: unknown): error is RelayE2EError {
  return error instanceof RelayE2EError && PERMANENT_CODES.has(error.code);
}

/**
 * `POST {relay}/api/v1/attach/session?e2e=1`; failures are typed and bounded by a deadline. The
 * bearer authorizes the allocation only; everything after it is encrypted to the machine.
 */
export async function allocateE2ESession(
  relayOrigin: string,
  bearer: string,
  machineId: string,
  fetchImpl: typeof fetch = fetch,
  signal?: AbortSignal,
): Promise<{ sessionId: string } & HomeRelayFields> {
  const controller = new AbortController();
  const abort = () => controller.abort();
  const timer = setTimeout(abort, E2E_ALLOCATION_TIMEOUT_MS);
  signal?.addEventListener("abort", abort, { once: true });
  const timedOut = () =>
    new RelayE2EError("RELAY_TIMEOUT", `Encrypted session allocation timed out after ${E2E_ALLOCATION_TIMEOUT_MS}ms`);
  let response: Response;
  let data: unknown = null;
  try {
    try {
      response = await fetchImpl(`${relayOrigin.replace(/\/+$/, "")}/api/v1/attach/session?e2e=1`, {
        method: "POST",
        headers: {
          Authorization: `Bearer ${bearer}`,
          "Content-Type": "application/json",
          [CLIENT_BUILD_HEADER]: clientBuild(),
        },
        body: JSON.stringify({ machineId }),
        signal: controller.signal,
      });
    } catch (error) {
      if (controller.signal.aborted) throw timedOut();
      // fetch rejects with a TypeError when the relay itself cannot be reached (DNS, TLS, CORS).
      if (error instanceof TypeError) {
        throw new RelayE2EError("RELAY_UNREACHABLE", `Encrypted session allocation could not reach the relay: ${error.message}`);
      }
      throw error;
    }
    // The deadline covers the body too: a stalled body is a timeout, not a hang.
    try {
      data = await response.json();
    } catch {
      if (controller.signal.aborted) throw timedOut();
      data = null;
    }
  } finally {
    clearTimeout(timer);
    signal?.removeEventListener("abort", abort);
  }
  if (!response.ok) {
    const code = errorCode(data);
    if (code === E2E_REQUIRED || response.status === 426) throw new RelayRepairRequiredError();
    // A relay that understands `?e2e=1` says so in a header; its 401 is an auth denial
    // (sign out / repair), never a reason to downgrade.
    const e2eAware = response.headers?.get(RELAY_E2E_AWARE_HEADER) === "1";
    if (e2eAware && response.status === 401) {
      throw new RelayE2EError("UNAUTHORIZED", "Encrypted session allocation was refused (401)", 401);
    }
    // An old relay without that header (400, 404, 405, or any 401 - an old account relay answers
    // a device token with 401 {"code":"UNAUTHORIZED"}) cannot carry ciphertext: a typed
    // E2E_UNSUPPORTED error, never a plaintext downgrade.
    if (
      !e2eAware
      && (response.status === 400 || response.status === 401 || response.status === 404 || response.status === 405)
    ) {
      throw new RelayE2EError(
        E2E_UNSUPPORTED,
        `Relay does not support encrypted sessions (${response.status})`,
        response.status,
      );
    }
    throw new RelayE2EError(
      code ?? "ALLOCATE_SESSION_FAILED",
      `Encrypted session allocation failed (${response.status})`,
      response.status,
    );
  }
  const sessionId = data && typeof data === "object" ? (data as { sessionId?: unknown }).sessionId : undefined;
  if (typeof sessionId !== "string" || !sessionId) {
    throw new RelayE2EError("INVALID_RESPONSE", "Encrypted session allocation returned no session id", response.status);
  }
  return { sessionId, ...homeRelayOf(data, relayOrigin) };
}

const NO_HOME_ROUTE: HomeRelayRoute = { current: () => null, answered: () => {} };

/**
 * Encrypted transport to one relay-paired machine. HTTP shares one attach session, opened lazily
 * and reopened once it closes; every WebSocket gets its own fresh attach session.
 */
export function openRelayE2ETransport(params: OpenRelayE2ETransportParams): RelayE2EConnection {
  const fetchImpl = params.deps?.fetch ?? ((input: RequestInfo | URL, init?: RequestInit) => fetch(input, init));
  // Loaded on first use: remoteClient re-exports this module, and a static import would pull the
  // account/inventory modules into every importer of remoteClient.
  const openTunnelImpl = params.deps?.openTunnel
    ?? (async (tunnelParams: OpenTunnelParams) => (await import("./accountSession")).openTunnel(tunnelParams));
  const attachKey = Promise.resolve(params.attachKey);
  // A key that cannot be created surfaces on the first request, never as an unhandled rejection.
  attachKey.catch(() => {});
  let closed = false;
  const sockets = new Set<{ socket: TunnelWebSocket; tunnel: OpenedTunnel }>();
  // Negative cache: while the relay says the machine is offline or we are rate limited, every
  // poll gets the cached rejection instead of another POST (which would only earn a 429).
  let allocationBackoffMs = 0;
  let allocationBlockedUntil = 0;
  let allocationFailure: unknown = null;

  const assertOpen = () => {
    if (closed) throw new RelayE2EError("CONNECTION_CLOSED", "Encrypted relay connection has been closed");
  };

  const openSession = async (): Promise<OpenedTunnel> => {
    const localKeyPair = await attachKey;
    if (allocationFailure !== null && Date.now() < allocationBlockedUntil) throw allocationFailure;
    try {
      return await dialRelay({
        relayOrigin: params.relayOrigin,
        machineId: params.machineId,
        route: params.route ?? NO_HOME_ROUTE,
        allocate: async (origin, signal) => {
          assertOpen();
          return allocateE2ESession(origin, params.bearer, params.machineId, fetchImpl, signal);
        },
        open: (origin, sessionId, signal, onSilent) => {
          allocationBackoffMs = 0;
          allocationFailure = null;
          assertOpen();
          return openTunnelImpl({
            relayOrigin: origin,
            machineId: params.machineId,
            enrollmentEpoch: params.enrollmentEpoch,
            machineAttachPublicKey: params.machineAttachPublicKey,
            localKeyPair,
            sessionId,
            signal,
            onSilent,
          });
        },
        close: (tunnel) => tunnel.close(),
      });
    } catch (error) {
      if (isPermanentRelayE2EFailure(error)) {
        allocationBlockedUntil = Number.POSITIVE_INFINITY;
        allocationFailure = error;
      } else if (error instanceof RelayE2EError && BACKOFF_CODES.has(error.code)) {
        allocationBackoffMs = allocationBackoffMs === 0
          ? E2E_ALLOCATION_BACKOFF_INITIAL_MS
          : Math.min(allocationBackoffMs * 2, E2E_ALLOCATION_BACKOFF_MAX_MS);
        allocationBlockedUntil = Date.now() + allocationBackoffMs;
        allocationFailure = error;
      }
      throw error;
    }
  };

  /** One HTTP session, opened lazily and reopened once it closes. */
  const lane = () => {
    let tunnel: OpenedTunnel | null = null;
    let opening: Promise<OpenedTunnel> | null = null;
    return {
      async get(): Promise<OpenedTunnel> {
        assertOpen();
        if (tunnel && tunnel.transport.isClosed !== true) return tunnel;
        tunnel = null;
        if (!opening) {
          opening = openSession()
            .then((opened) => {
              if (closed) {
                opened.close();
                throw new RelayE2EError("CONNECTION_CLOSED", "Encrypted relay connection has been closed");
              }
              tunnel = opened;
              return opened;
            })
            .finally(() => {
              opening = null;
            });
        }
        return opening;
      },
      close(): void {
        tunnel?.close();
        tunnel = null;
      },
    };
  };
  // Ordinary requests share one session. Requests the host holds open (long-polls) get a
  // second one, so a quiet poll never sits in front of a send or a sidebar read.
  const http = lane();
  const held = lane();

  return {
    async fetchLike(pathAndQuery: string, init?: FetchLikeInit): Promise<TunnelResponse> {
      const tunnel = await http.get();
      return tunnel.transport.fetchLike(pathAndQuery, init);
    },
    async fetchHeld(pathAndQuery: string, init?: FetchLikeInit): Promise<TunnelResponse> {
      const tunnel = await held.get();
      return tunnel.transport.fetchLike(pathAndQuery, init);
    },
    async openWebSocket(pathAndQuery: string, headers?: Record<string, string>): Promise<TunnelWebSocket> {
      assertOpen();
      const tunnel = await openSession();
      if (closed) {
        tunnel.close();
        assertOpen();
      }
      let socket: TunnelWebSocket;
      try {
        socket = await tunnel.transport.openWebSocket(pathAndQuery, headers);
      } catch (error) {
        tunnel.close();
        throw error;
      }
      // close() ran during the upgrade: it no longer tracks this socket, so release it here.
      if (closed) {
        try {
          socket.close();
        } finally {
          tunnel.close();
        }
        assertOpen();
      }
      for (const entry of sockets) if (entry.socket.readyState === 3) sockets.delete(entry);
      sockets.add({ socket, tunnel });
      return socket;
    },
    close(): void {
      if (closed) return;
      closed = true;
      http.close();
      held.close();
      for (const entry of sockets) {
        try {
          entry.socket.close();
        } catch {
          /* the tunnel close below still releases it */
        }
        entry.tunnel.close();
      }
      sockets.clear();
    },
    get isClosed(): boolean {
      return closed;
    },
  };
}

/**
 * Whether a relay-paired host's WebView traffic may move to an authenticated direct route.
 * The native probe proves the machine key on its own socket only; the WebView's own requests,
 * bearer included, then travel outside the Noise channel. So such a host leaves the encrypted
 * relay path only for a TLS origin or a Tailscale (WireGuard) overlay address; a plain http://
 * LAN origin would carry the bearer in cleartext. A host paired without a relay keeps its route.
 */
export function directCandidateKeepsTrafficPrivate(relayPaired: boolean, candidate: CandidateEndpoint): boolean {
  if (!relayPaired) return true;
  let url: URL;
  try {
    url = new URL(candidate.url);
  } catch {
    return false;
  }
  if (url.protocol === "https:") return true;
  return candidate.type === "tailscale" && isTailscaleAddress(url.hostname);
}

/** A literal IPv4 address in Tailscale's 100.64.0.0/10 range. */
function isTailscaleAddress(hostname: string): boolean {
  if (!/^\d+\.\d+\.\d+\.\d+$/.test(hostname)) return false;
  const [a, b] = hostname.split(".").map(Number);
  return a === 100 && b >= 64 && b <= 127;
}

/**
 * How traffic to `host` travels: "direct" when not through a relay, "e2e" when the relay only
 * carries ciphertext, REPAIR_REQUIRED for a relay host this client holds no attach info for. A
 * home node is a relay like the canonical one; an origin that is neither a relay of the host nor
 * its verified direct route is refused (see hostRouteKind).
 */
export function relayE2EState(
  host: HostEndpoint | null,
  transportUrl: string,
  verifiedDirectOrigin: string | null = null,
): "direct" | "e2e" | typeof REPAIR_REQUIRED {
  if (!host || hostRouteKind(host, transportUrl, verifiedDirectOrigin) === "direct") return "direct";
  if (!host.attachPublicKey || host.enrollmentEpoch === undefined) return REPAIR_REQUIRED;
  return "e2e";
}
