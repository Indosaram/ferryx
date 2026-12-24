/** The relay that serves a machine: its canonical relay, or the home node the canonical relay named. */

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
 * Mirrors normalizeRelayOrigin in ./pairedHostInventory.
 */
export function normalizeAccountOrigin(value: unknown): string | null {
  if (typeof value !== "string") return null;
  const trimmed = value.trim().replace(/\/+$/, "");
  if (!trimmed) return null;
  try {
    const url = new URL(trimmed);
    const isLoopback = url.hostname === "localhost" || url.hostname === "127.0.0.1" || url.hostname === "::1" || url.hostname === "[::1]";
    const validProtocol = url.protocol === "https:" || (url.protocol === "http:" && isLoopback);
    if (!validProtocol || url.username || url.password || (url.pathname !== "/" && url.pathname !== "") || url.search || url.hash) {
      return null;
    }
    return url.origin;
  } catch {
    return null;
  }
}

function isLoopbackOrigin(origin: string): boolean {
  return ["localhost", "127.0.0.1", "[::1]"].includes(new URL(origin).hostname);
}

/**
 * The home relay in a canonical answer, or null when there is none to dial. `homeOrigin` must be an
 * https origin other than the canonical relay, or http when both are loopback.
 */
export function homeRelayOf(value: unknown, relayOrigin: string): HomeRelay | null {
  if (!value || typeof value !== "object") return null;
  const { homeOrigin: rawOrigin, routeEpoch } = value as Record<string, unknown>;
  const homeOrigin = normalizeAccountOrigin(rawOrigin);
  const canonical = normalizeAccountOrigin(relayOrigin);
  if (!homeOrigin || !canonical || homeOrigin === canonical) return null;
  if (homeOrigin.startsWith("http:") && !isLoopbackOrigin(canonical)) return null;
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
 * reached or is no relay (any more), or it does not have the machine. A refused bearer is asked
 * again too, because only the canonical relay may sign a client out. Nothing of a request was sent
 * when one of these stops a dial.
 */
const RESOLVE_CODES: ReadonlySet<unknown> = new Set([
  "HOME_RELAY_MOVED",
  "MACHINE_OFFLINE",
  "RELAY_UNREACHABLE",
  "RELAY_TIMEOUT",
  "REQUEST_TIMEOUT",
  "E2E_UNSUPPORTED",
  "ALLOCATE_SESSION_NOT_FOUND",
  "UNAUTHORIZED",
  "WEBSOCKET_ERROR",
  "PREMATURE_CLOSE",
  "HANDSHAKE_TIMEOUT",
]);

function resolvesAtCanonicalRelay(error: unknown): boolean {
  // fetch rejects with a TypeError when the relay cannot be reached.
  return error instanceof TypeError || RESOLVE_CODES.has((error as { code?: unknown } | null)?.code);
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
 * Allocates an attach session and opens it, on the home node when the machine has one. When that
 * node fails to give a session, the canonical relay is asked once: its answer replaces or clears
 * the route, and its session is used, because it belongs to the relay that was asked. Only the
 * dial is repeated. A request that ran on an opened session never is.
 */
export async function dialRelay<T>(dial: {
  relayOrigin: string;
  route: HomeRelayRoute;
  allocate(origin: string): Promise<{ sessionId: string } & HomeRelayFields>;
  open(origin: string, sessionId: string): T | Promise<T>;
}): Promise<T> {
  const home = dial.route.current();
  if (home) {
    try {
      const { sessionId } = await dial.allocate(home.homeOrigin);
      return await dial.open(home.homeOrigin, sessionId);
    } catch (error) {
      if (!resolvesAtCanonicalRelay(error)) throw error;
    }
  }
  const session = await dial.allocate(dial.relayOrigin);
  dial.route.answered(homeRelayOf(session, dial.relayOrigin));
  return dial.open(dial.relayOrigin, session.sessionId);
}
