import type { CandidateEndpoint } from "./directRoute";
import { dialRelay, homeRelayOf, hostRouteKind, type HomeRelayFields, type HomeRelayRoute } from "./homeRelay";
import { systemClock, type ClockPort, type FetchPort } from "./ports";
import type { FetchLikeInit, TunnelResponse, TunnelTransport, TunnelWebSocket } from "./tunnel";

/** Typed code for a relay host this client cannot encrypt to (no attach key stored). */
export const REPAIR_REQUIRED = "REPAIR_REQUIRED";
/** The relay's refusal of a plaintext proxy request (HTTP 426). */
export const E2E_REQUIRED = "E2E_REQUIRED";
/**
 * Client-side refusal of a host route this client sends only inside a paired end-to-end channel,
 * when no encrypted relay tunnel is registered for it.
 */
export const E2E_CHANNEL_REQUIRED = "E2E_CHANNEL_REQUIRED";

export const RELAY_REPAIR_MESSAGE =
  "This machine was added with a method Ferryx no longer supports. Add it again with your Ferryx account.";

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

/** Moves bytes for one machine through an encrypted attach session instead of the relay proxy. */
export interface RelayE2ETransport {
  fetchLike(pathAndQuery: string, init?: FetchLikeInit): Promise<TunnelResponse>;
  openWebSocket(pathAndQuery: string, headers?: Record<string, string>): Promise<TunnelWebSocket>;
}

export interface AttachKeyPair {
  publicKey: string;
  privateKey: string;
}

/** One dial of the end-to-end attach: which relay session, which machine, and with whose key. */
export interface OpenTunnelParams {
  relayOrigin: string;
  machineId: string;
  enrollmentEpoch: string | number;
  machineAttachPublicKey: string;
  localKeyPair: AttachKeyPair;
  sessionId: string;
  /** Gives up the handshake; an open tunnel is not affected. */
  signal?: AbortSignal;
  /** Called when a WebSocket of the open tunnel is closed because nothing answers any more. */
  onSilent?: () => void;
}

type OpenedTunnel = { transport: TunnelTransport; close: () => void };

export interface RelayE2EDeps {
  fetch?: FetchPort;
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

/** What the host app supplies; `Socket` is its own WebSocket type. */
export interface RelayE2EPorts<Socket> {
  clock?: ClockPort;
  /** Plain HTTP to a relay, used only for the session allocation. */
  fetch: FetchPort;
  /** Plain HTTP to a host outside any relay, bounded by the app's request deadline. */
  fetchWithDeadline: FetchPort;
  /** The URL of a host API path; a page served by that host may keep it relative. */
  apiUrl(baseUrl: string, path: string): string;
  /** The origin relative URLs resolve against, or null when the app has none. */
  pageOrigin(): string | null;
  /** Trades `token` for a single-use ticket and returns the socket URL that carries it. */
  ticketedSocketUrl(baseUrl: string, path: string, token: string, signal?: AbortSignal): Promise<string>;
  /** The HTTP status of a refused ticket, or null when `error` is anything else. */
  ticketRefusalStatus(error: unknown): number | null;
  openSocket(url: string): Socket;
  /** Runs the Noise IK attach on an allocated relay session. */
  openTunnel(params: OpenTunnelParams): Promise<OpenedTunnel>;
  /** The build identity sent to the relay so it can tell which clients still use plaintext. */
  clientBuild(): string;
}

function registryKey(baseUrl: string): string {
  return baseUrl.replace(/\/+$/, "");
}

function isRelayHostUrl(url: string, pageOrigin: string | null): boolean {
  const trimmed = url.trim();
  if (!trimmed) return false;
  // Protocol-relative paths (e.g. `//host/...`) can escape origin parsing and leak credentials.
  if (trimmed.startsWith("//")) return true;
  try {
    const parsed = new URL(trimmed, pageOrigin ?? "http://invalid.local");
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

const NO_HOME_ROUTE: HomeRelayRoute = { current: () => null, answered: () => {} };

export type RelayE2E<Socket> = ReturnType<typeof createRelayE2E<Socket>>;

/** The app's one relay client: a registry of encrypted transports and the requests that use it. */
export function createRelayE2E<Socket>(ports: RelayE2EPorts<Socket>) {
  const clock = ports.clock ?? systemClock;
  const registry = new Map<string, RelayE2ETransport>();
  const isRelay = (url: string) => isRelayHostUrl(url, ports.pageOrigin());

  /** Routes every remoteFetch/remoteOpenSocket for `baseUrl` through `transport`; returns the unregister function. */
  function registerRelayE2E(baseUrl: string, transport: RelayE2ETransport): () => void {
    const key = registryKey(baseUrl);
    registry.set(key, transport);
    return () => {
      if (registry.get(key) === transport) registry.delete(key);
    };
  }

  function relayE2EFor(baseUrl: string): RelayE2ETransport | null {
    return registry.get(registryKey(baseUrl)) ?? null;
  }

  /**
   * One host API request. A base registered with registerRelayE2E is reached only inside its
   * encrypted tunnel; any other base uses plain fetch, tagged with the client build on relay
   * `/host/` URLs. A relay refusing plaintext (426 E2E_REQUIRED) rejects with RelayRepairRequiredError.
   */
  async function remoteFetch(baseUrl: string, path: string, init: RequestInit = {}): Promise<Response> {
    const e2e = relayE2EFor(baseUrl);
    if (e2e) {
      init.signal?.throwIfAborted();
      const raw = await e2e.fetchLike(path, {
        method: init.method,
        headers: headerRecord(init.headers),
        body: await bodyBytes(init.body),
        signal: init.signal ?? undefined,
      });
      init.signal?.throwIfAborted();
      return tunnelResponse(raw);
    }
    const url = ports.apiUrl(baseUrl, path);
    // Plaintext relay proxy routes are dropped: any `/host/...` base or resolved target without a
    // registered Noise IK E2E transport fails closed client-side before sending plaintext traffic.
    if (path.trim().startsWith("//") || isRelay(baseUrl) || isRelay(url)) {
      throw new RelayRepairRequiredError();
    }
    const response = await ports.fetchWithDeadline(url, init);
    await throwIfE2ERequired(response);
    return response;
  }

  /**
   * A host request that must never travel as plaintext relay HTTP (history search, device logs,
   * git writes, Mail): like [`remoteFetch`], but sent only through the Noise IK transport
   * registered for `baseUrl`, and refused with a typed `E2E_CHANNEL_REQUIRED` error when none is
   * registered.
   */
  async function remoteFetchE2E(baseUrl: string, path: string, init: RequestInit = {}): Promise<Response> {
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
  async function remoteSocketTarget(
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
    if (path.trim().startsWith("//") || isRelay(baseUrl) || isRelay(ports.apiUrl(baseUrl, path))) {
      throw new RelayRepairRequiredError();
    }
    let url: string;
    // Tickets bind the path; a query (terminal geometry) rides on the socket URL itself.
    try {
      url = await ports.ticketedSocketUrl(baseUrl, path, token, signal);
    } catch (error) {
      if (ports.ticketRefusalStatus(error) === 426) throw new RelayRepairRequiredError();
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
  async function remoteOpenSocket(
    baseUrl: string,
    target: string,
    token: string,
    signal?: AbortSignal,
  ): Promise<Socket | TunnelWebSocket> {
    const opened = await remoteSocketTarget(baseUrl, target, token, signal);
    return typeof opened === "string" ? ports.openSocket(opened) : opened;
  }

  /**
   * `POST {relay}/api/v1/attach/session?e2e=1`; failures are typed and bounded by a deadline. The
   * bearer authorizes the allocation only; everything after it is encrypted to the machine.
   */
  async function allocateE2ESession(
    relayOrigin: string,
    bearer: string,
    machineId: string,
    fetchImpl: FetchPort = (url, init) => ports.fetch(url, init),
    signal?: AbortSignal,
  ): Promise<{ sessionId: string } & HomeRelayFields> {
    const controller = new AbortController();
    const abort = () => controller.abort();
    const cancelDeadline = clock.after(E2E_ALLOCATION_TIMEOUT_MS, abort);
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
            [CLIENT_BUILD_HEADER]: ports.clientBuild(),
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
      cancelDeadline();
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

  /**
   * Encrypted transport to one relay-paired machine. HTTP shares one attach session, opened lazily
   * and reopened once it closes; every WebSocket gets its own fresh attach session.
   */
  function openRelayE2ETransport(params: OpenRelayE2ETransportParams): RelayE2EConnection {
    const fetchImpl: FetchPort = (url, init) => (params.deps?.fetch ? params.deps.fetch(url, init) : ports.fetch(url, init));
    const openTunnelImpl: typeof ports.openTunnel = (tunnel) =>
      params.deps?.openTunnel ? params.deps.openTunnel(tunnel) : ports.openTunnel(tunnel);
    const attachKey = Promise.resolve(params.attachKey);
    // A key that cannot be created surfaces on the first request, never as an unhandled rejection.
    attachKey.catch(() => {});
    let closed = false;
    let http: OpenedTunnel | null = null;
    let opening: Promise<OpenedTunnel> | null = null;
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
      if (allocationFailure !== null && clock.now() < allocationBlockedUntil) throw allocationFailure;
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
        }, clock);
      } catch (error) {
        if (isPermanentRelayE2EFailure(error)) {
          allocationBlockedUntil = Number.POSITIVE_INFINITY;
          allocationFailure = error;
        } else if (error instanceof RelayE2EError && BACKOFF_CODES.has(error.code)) {
          allocationBackoffMs = allocationBackoffMs === 0
            ? E2E_ALLOCATION_BACKOFF_INITIAL_MS
            : Math.min(allocationBackoffMs * 2, E2E_ALLOCATION_BACKOFF_MAX_MS);
          allocationBlockedUntil = clock.now() + allocationBackoffMs;
          allocationFailure = error;
        }
        throw error;
      }
    };

    /** The shared HTTP session, opened lazily and reopened once it closes. */
    const httpTunnel = async (): Promise<OpenedTunnel> => {
      assertOpen();
      if (http && http.transport.isClosed !== true) return http;
      http = null;
      if (!opening) {
        opening = openSession()
          .then((tunnel) => {
            if (closed) {
              tunnel.close();
              throw new RelayE2EError("CONNECTION_CLOSED", "Encrypted relay connection has been closed");
            }
            http = tunnel;
            return tunnel;
          })
          .finally(() => {
            opening = null;
          });
      }
      return opening;
    };

    return {
      async fetchLike(pathAndQuery: string, init?: FetchLikeInit): Promise<TunnelResponse> {
        const tunnel = await httpTunnel();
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
        http?.close();
        http = null;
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

  return {
    registerRelayE2E,
    relayE2EFor,
    remoteFetch,
    remoteFetchE2E,
    remoteSocketTarget,
    remoteOpenSocket,
    allocateE2ESession,
    openRelayE2ETransport,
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

/** The fields of a stored host that decide its route. */
export interface RelayHostRecord extends HomeRelayFields {
  relayOrigin?: string;
  machineId?: string;
  attachPublicKey?: string;
  enrollmentEpoch?: string;
}

/**
 * How traffic to `host` travels: "direct" when not through a relay, "e2e" when the relay only
 * carries ciphertext, REPAIR_REQUIRED for a relay host this client holds no attach info for. A
 * home node is a relay like the canonical one; an origin that is neither a relay of the host nor
 * its verified direct route is refused (see hostRouteKind).
 */
export function relayE2EState(
  host: RelayHostRecord | null,
  transportUrl: string,
  verifiedDirectOrigin: string | null = null,
): "direct" | "e2e" | typeof REPAIR_REQUIRED {
  if (!host || hostRouteKind(host, transportUrl, verifiedDirectOrigin) === "direct") return "direct";
  if (!host.attachPublicKey || host.enrollmentEpoch === undefined) return REPAIR_REQUIRED;
  return "e2e";
}
