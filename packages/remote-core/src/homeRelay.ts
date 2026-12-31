/** The relay that serves a machine: its canonical relay, or the home node the canonical relay named. */
import { systemClock, type ClockPort } from "./ports";

/**
 * The relay node that serves a machine now. Both fields are absent while it is on its canonical
 * relay (`relayOrigin`), and in a canonical answer their absence clears a saved route.
 */
export interface HomeRelayFields {
  homeOrigin?: string;
  /** Up to 2^53 - 1, so never treat it as a 32-bit integer. */
  routeEpoch?: number;
}

export type HomeRelay = Required<HomeRelayFields>;

/**
 * Returns the canonical origin when it may receive account credentials: https, or http
 * only for loopback hosts, with no userinfo, path, query or hash. Otherwise null.
 */
export function normalizeAccountOrigin(value: unknown): string | null {
  if (typeof value !== "string") return null;
  const trimmed = value.trim().replace(/\/+$/, "");
  if (!trimmed) return null;
  try {
    const url = new URL(trimmed);
    const validProtocol = url.protocol === "https:" || (url.protocol === "http:" && isLoopbackHost(url.hostname));
    if (!validProtocol || url.username || url.password || (url.pathname !== "/" && url.pathname !== "") || url.search || url.hash) {
      return null;
    }
    return url.origin;
  } catch {
    return null;
  }
}

/** Whether a URL's `hostname`, which the parser has normalized, is loopback. */
function isLoopbackHost(hostname: string): boolean {
  return hostname === "localhost" || hostname === "[::1]" || /^127(\.\d+){3}$/.test(hostname);
}

/** A node's origin in its one spelling, where a fully qualified `host.` is `host`; otherwise null. */
function normalizeNodeOrigin(value: unknown): string | null {
  if (typeof value !== "string" || value !== value.trim() || !URL.canParse(value)) return null;
  const url = new URL(value);
  if (url.hostname.endsWith(".")) {
    url.hostname = url.hostname.replace(/\.+$/, "");
    // The setter ignores an empty name, so a host of dots only keeps its dot.
    if (url.hostname.endsWith(".")) return null;
  }
  if (url.protocol !== "https:" && !(url.protocol === "http:" && isLoopbackHost(url.hostname))) return null;
  // `href` still shows user info, a path, a query or a fragment, an empty query included.
  return url.href === `${url.origin}/` ? url.origin : null;
}

/** Where an origin leads: every loopback host is one place, and a trailing dot changes nothing. */
function endpointOf(origin: string): { loopback: boolean; address: string } {
  const url = new URL(origin);
  const hostname = url.hostname.replace(/\.+$/, "");
  const loopback = isLoopbackHost(hostname);
  return { loopback, address: `${loopback ? "loopback" : hostname}:${url.port || (url.protocol === "https:" ? 443 : 80)}` };
}

/**
 * The home relay in a canonical answer, or null when there is none to dial. `homeOrigin` must be an
 * https origin other than the canonical relay, or http when both are loopback. The rules are those
 * of `check_home_relay` in Rust; ui/src/lib/__fixtures__/homeRelay.cases.json is the table both must pass.
 */
export function homeRelayOf(value: unknown, relayOrigin: string): HomeRelay | null {
  if (!value || typeof value !== "object") return null;
  const { homeOrigin: rawOrigin, routeEpoch } = value as Record<string, unknown>;
  const homeOrigin = normalizeNodeOrigin(rawOrigin);
  if (!homeOrigin || !URL.canParse(relayOrigin)) return null;
  const canonical = endpointOf(relayOrigin);
  if (endpointOf(homeOrigin).address === canonical.address) return null;
  if (homeOrigin.startsWith("http:") && !canonical.loopback) return null;
  if (typeof routeEpoch !== "number" || !Number.isSafeInteger(routeEpoch) || routeEpoch < 1) return null;
  return { homeOrigin, routeEpoch };
}

/** The route to keep after a canonical answer: a newer one replaces it, an answer without one clears it. */
export function nextHomeRelay(saved: HomeRelay | null, answered: HomeRelay | null): HomeRelay | null {
  return saved && answered && answered.routeEpoch <= saved.routeEpoch ? saved : answered;
}

/** Whether `origin` is a relay of this host, so that only encrypted traffic may go there. */
export function isRelayOrigin(host: HomeRelayFields & { relayOrigin?: string }, origin: string): boolean {
  if (!host.relayOrigin) return false;
  return origin === host.relayOrigin || origin === homeRelayOf(host, host.relayOrigin)?.homeOrigin;
}

/**
 * Failures of a home node that its canonical relay may answer better: the node could not be
 * reached in time or is no relay (any more), it does not have the machine, or it gave no session.
 * Nothing of a request was sent when one of these stops a dial.
 */
const RESOLVE_CODES: ReadonlySet<unknown> = new Set([
  "HOME_RELAY_MOVED",
  "MACHINE_OFFLINE",
  "RELAY_UNREACHABLE",
  "RELAY_TIMEOUT",
  "REQUEST_TIMEOUT",
  "E2E_UNSUPPORTED",
  "ALLOCATE_SESSION_NOT_FOUND",
  "INVALID_RESPONSE",
  "WEBSOCKET_ERROR",
  "PREMATURE_CLOSE",
  "HANDSHAKE_TIMEOUT",
  "HOME_RELAY_TIMEOUT",
]);

/** A node's decision about this client, whatever its code: another relay is not asked to overrule it. */
const FINAL_STATUSES: ReadonlySet<unknown> = new Set([401, 402, 403, 429]);

function resolvesAtCanonicalRelay(error: unknown): boolean {
  // fetch rejects with a TypeError when the relay cannot be reached.
  if (error instanceof TypeError) return true;
  const { code, status } = (error ?? {}) as { code?: unknown; status?: unknown };
  if (FINAL_STATUSES.has(status)) return false;
  // A node that lost its control relay answers 5xx while the canonical relay still serves.
  return RESOLVE_CODES.has(code) || (typeof status === "number" && status >= 500);
}

/** What a dial fails with when nothing answered it at all. */
const UNREACHABLE_CODES: ReadonlySet<unknown> = new Set(["RELAY_UNREACHABLE", "RELAY_TIMEOUT", "REQUEST_TIMEOUT"]);

/** Whether the canonical relay is out of reach: no answer, or only a 5xx that is not about the machine. */
function isOutOfReach(error: unknown): boolean {
  if (error instanceof TypeError) return true;
  const { code, status } = (error ?? {}) as { code?: unknown; status?: unknown };
  return UNREACHABLE_CODES.has(code) || (code !== "MACHINE_OFFLINE" && typeof status === "number" && status >= 500);
}

/** A transport origin that is neither a relay of the host nor its verified direct route. */
export class RelayOriginRefusedError extends Error {
  readonly code = "RELAY_ORIGIN_REFUSED";
  constructor() {
    super("This address is not a relay or a verified direct route of the computer.");
    this.name = "RelayOriginRefusedError";
  }
}

/**
 * Whether `transportUrl` reaches `host` through a relay or directly. A relay host is reached
 * directly only on `verifiedDirectOrigin`, the origin that proved the machine's key; any other
 * origin is refused here, before a credential is sent to it.
 */
export function hostRouteKind(
  host: (HomeRelayFields & { relayOrigin?: string; machineId?: string }) | null,
  transportUrl: string,
  verifiedDirectOrigin: string | null,
): "relay" | "direct" {
  if (!host?.relayOrigin || !host.machineId) return "direct";
  const origin = URL.canParse(transportUrl) ? new URL(transportUrl).origin : null;
  if (origin !== null && isRelayOrigin(host, origin)) return "relay";
  if (origin === null || origin !== verifiedDirectOrigin) throw new RelayOriginRefusedError();
  return "direct";
}

/** Where the route of one machine is kept between dials. */
export interface HomeRelayRoute {
  current(): HomeRelay | null;
  /** Takes the route of a canonical answer; null when the answer named none. */
  answered(home: HomeRelay | null): void;
}

/** The home of each account machine as the canonical relay last named it, for every connection of this page. */
const accountHomes = new Map<string, HomeRelay | null>();

export function accountHomeRelayRoute(relayUrl: string, machineId: string): HomeRelayRoute {
  const key = `${relayUrl.replace(/\/+$/, "")}\u0000${machineId}`;
  return {
    current: () => accountHomes.get(key) ?? null,
    answered: (home) => void accountHomes.set(key, nextHomeRelay(accountHomes.get(key) ?? null, home)),
  };
}

/**
 * The time a home node gets for the allocation and the handshake together. A terminal gives up on
 * a dial after 10 s, and the canonical relay needs its share of that.
 */
export const HOME_ATTEMPT_MS = 4_000;
/** How long a home that failed is passed over, so that later dials do not wait for it again. */
export const HOME_HOLD_MS = 60_000;

/** The home that failed last for each machine, shared by every connection of this page. */
const failedHomes = new Map<string, { home: HomeRelay; until: number }>();

function isSameHome(a: HomeRelay, b: HomeRelay | null): boolean {
  return a.homeOrigin === b?.homeOrigin && a.routeEpoch === b.routeEpoch;
}

interface RelayDial<T> {
  relayOrigin: string;
  machineId: string;
  route: HomeRelayRoute;
  /** `signal` aborts when the time of a home attempt is over; a canonical dial has none. */
  allocate(origin: string, signal?: AbortSignal): Promise<{ sessionId: string } & HomeRelayFields>;
  /**
   * `onSilent` is for the opened connection, and only a home has it: call it when nothing answers
   * there any more and the connection is closed for that, so that the next dial avoids the home.
   */
  open(origin: string, sessionId: string, signal?: AbortSignal, onSilent?: () => void): T | Promise<T>;
  /** Releases what `open` gave after `signal` had aborted. Absent when there is nothing to release. */
  close?(late: T): void;
}

async function dialHome<T>(dial: RelayDial<T>, origin: string, onSilent: () => void, clock: ClockPort): Promise<T> {
  const attempt = new AbortController();
  let cancelDeadline: () => void = () => {};
  const timedOut = new Promise<never>((_, reject) => {
    cancelDeadline = clock.after(HOME_ATTEMPT_MS, () => {
      reject(Object.assign(new Error(`The home relay gave no session in ${HOME_ATTEMPT_MS}ms`), { code: "HOME_RELAY_TIMEOUT" }));
      attempt.abort();
    });
  });
  const opened = async () => {
    const { sessionId } = await dial.allocate(origin, attempt.signal);
    attempt.signal.throwIfAborted();
    const session = await dial.open(origin, sessionId, attempt.signal, onSilent);
    // The caller has moved on, so nobody else would close it.
    if (attempt.signal.aborted) dial.close?.(session);
    return session;
  };
  try {
    return await Promise.race([opened(), timedOut]);
  } finally {
    cancelDeadline();
  }
}

/**
 * Allocates an attach session and opens it, on the home node when the machine has one. When that
 * node fails to give a session, the canonical relay is asked once: its answer replaces or clears
 * the route, and its session is used, because it belongs to the relay that was asked. The failed
 * home is then passed over until the route changes or, once HOME_HOLD_MS are over, a canonical
 * answer names it again. A canonical relay that is out of reach cannot serve instead, so then the
 * next dial tries the home again. Only the dial is repeated. A request that ran on an opened
 * session never is.
 */
export async function dialRelay<T>(dial: RelayDial<T>, clock: ClockPort = systemClock): Promise<T> {
  const key = `${dial.relayOrigin}\u0000${dial.machineId}`;
  const home = dial.route.current();
  const passedOver = failedHomes.get(key);
  let homeError: unknown;
  if (home && !(passedOver && isSameHome(passedOver.home, home))) {
    const passOver = () => void failedHomes.set(key, { home, until: clock.now() + HOME_HOLD_MS });
    try {
      return await dialHome(dial, home.homeOrigin, passOver, clock);
    } catch (error) {
      if (!resolvesAtCanonicalRelay(error)) throw error;
      passOver();
      homeError = error;
    }
  }
  const session = await dial.allocate(dial.relayOrigin).catch((error: unknown) => {
    if (!isOutOfReach(error)) throw error;
    failedHomes.delete(key);
    // The node did answer: it has been without its control relay for too long to admit anyone.
    throw (homeError as { code?: unknown } | undefined)?.code === "ACCOUNT_UNAVAILABLE" ? homeError : error;
  });
  dial.route.answered(homeRelayOf(session, dial.relayOrigin));
  const failed = failedHomes.get(key);
  if (failed && (clock.now() >= failed.until || !isSameHome(failed.home, dial.route.current()))) failedHomes.delete(key);
  return dial.open(dial.relayOrigin, session.sessionId);
}
