/**
 * Direct path upgrade: probe candidate endpoints (LAN / Tailscale) and pick the best
 * reachable one so the client can stop paying the relay hop.
 *
 * Browsers reject direct LAN probes for several unrelated reasons that all look the
 * same from JS: Private Network Access (PNA) preflight denial, Mixed Content blocking
 * of an http:// target from an https:// page, missing CORS headers, DNS/connect
 * failures. Every one of those surfaces as a rejected `fetch()` (usually `TypeError`),
 * and an unhandled one would become an uncaught rejection that crashes the upgrade.
 * `probeCandidate` therefore never rejects — it resolves to a reachability verdict.
 *
 * A health probe is credential-free, so it proves only that *something* answers on that
 * address, never that it is the paired machine. Moving traffic off the relay therefore needs
 * the authenticated race (`selectBestDirectCandidate(candidates, { probeRoute, ... })`): each
 * route must complete a Noise IK handshake against the pinned machine attach key. That race
 * runs only in the native mobile shell; an HTTPS web/PWA page cannot open plain `ws://` LAN
 * sockets (mixed content), so it stays on the relay with `PWA_RELAY_ONLY_MIXED_CONTENT`.
 */

export type CandidateEndpointType = "lan" | "tailscale" | "relay";

export interface CandidateEndpoint {
  type: CandidateEndpointType;
  url: string;
  /** Higher wins. LAN is expected to outrank Tailscale, which outranks relay. */
  priority: number;
}

export type ProbeFailureReason =
  | "timeout"
  | "blocked"
  | "network"
  | "http-error";

export interface ProbeResult {
  candidate: CandidateEndpoint;
  ok: boolean;
  /** Wall-clock duration of the probe, in milliseconds. */
  durationMs: number;
  /** Present only when `ok` is false. */
  reason?: ProbeFailureReason;
  /** Human-readable detail for diagnostics; never thrown. */
  detail?: string;
}

export const DEFAULT_PROBE_TIMEOUT_MS = 1500;

const HEALTH_PATH = "/api/v1/health";

/** Only literal private/overlay addresses and loopback may receive direct credentials. */
export function normalizeDirectCandidateOrigin(value: unknown): string | null {
  if (typeof value !== "string") return null;
  try {
    const url = new URL(value);
    if (!['http:', 'https:'].includes(url.protocol) || url.username || url.password
      || url.pathname !== "/" || url.search || url.hash) return null;
    const host = url.hostname;
    if (host === "localhost" || host === "[::1]") return url.origin;
    if (!/^\d+\.\d+\.\d+\.\d+$/.test(host)) return null;
    const [a, b] = host.split(".").map(Number);
    if (a === 10 || a === 127 || (a === 172 && b >= 16 && b <= 31)
      || (a === 192 && b === 168) || (a === 100 && b >= 64 && b <= 127)) {
      return url.origin;
    }
    return null;
  } catch {
    return null;
  }
}

function healthUrl(url: string): string {
  return `${url.replace(/\/+$/, "")}${HEALTH_PATH}`;
}

function now(): number {
  return typeof performance !== "undefined" && typeof performance.now === "function"
    ? performance.now()
    : Date.now();
}

function classifyFailure(error: unknown): ProbeFailureReason {
  const name = (error as { name?: unknown })?.name;
  if (name === "AbortError" || name === "TimeoutError") return "timeout";
  const message = String((error as { message?: unknown })?.message ?? error ?? "");
  // PNA preflight denial, Mixed Content block, and CORS rejection are all reported as
  // opaque TypeErrors whose message (when present) names the policy that fired.
  if (
    /private network|mixed content|cors|cross-origin|access-control|blocked/i.test(
      message,
    )
  ) {
    return "blocked";
  }
  return "network";
}

/**
 * Sends a health request to `candidate` and resolves with a verdict. Never rejects,
 * and always clears its timer and aborts its in-flight request before resolving.
 */
export async function probeCandidate(
  candidate: CandidateEndpoint,
  timeoutMs: number = DEFAULT_PROBE_TIMEOUT_MS,
): Promise<ProbeResult> {
  const startedAt = now();
  const origin = normalizeDirectCandidateOrigin(candidate.url);
  if (!origin) return { candidate, ok: false, durationMs: 0, reason: "blocked" };
  const controller = new AbortController();
  let timedOut = false;
  const timer = setTimeout(() => {
    timedOut = true;
    controller.abort();
  }, timeoutMs);

  try {
    const response = await fetch(healthUrl(origin), {
      method: "GET",
      signal: controller.signal,
      cache: "no-store",
      credentials: "omit",
      redirect: "error",
      mode: "cors",
    });
    if (!response?.ok) {
      return {
        candidate,
        ok: false,
        durationMs: now() - startedAt,
        reason: "http-error",
        detail: `HTTP ${response?.status ?? "unknown"}`,
      };
    }
    return { candidate, ok: true, durationMs: now() - startedAt };
  } catch (error) {
    const reason = timedOut ? "timeout" : classifyFailure(error);
    return {
      candidate,
      ok: false,
      durationMs: now() - startedAt,
      reason,
      detail: String((error as { message?: unknown })?.message ?? error ?? reason),
    };
  } finally {
    clearTimeout(timer);
    // Releases the socket when we bailed out on an HTTP error rather than a timeout.
    if (!controller.signal.aborted) controller.abort();
  }
}

/** Probes every non-relay candidate concurrently and reports each verdict. */
export async function probeCandidates(
  candidates: readonly CandidateEndpoint[],
  timeoutMs: number = DEFAULT_PROBE_TIMEOUT_MS,
): Promise<ProbeResult[]> {
  const direct = candidates.filter((candidate) => candidate.type !== "relay");
  return Promise.all(direct.map((candidate) => probeCandidate(candidate, timeoutMs)));
}

/**
 * Probes all direct candidates concurrently and returns the highest-priority reachable
 * one, or `null` when none is reachable — in which case the caller stays on the relay.
 * Ties on priority are broken by the faster probe.
 *
 * With a timeout (or nothing) this is the credential-free health check: it reports
 * reachability only and must never be used to move traffic off the relay. With
 * `AuthenticatedRaceOptions` it runs the authenticated route race instead (see
 * `raceAuthenticatedDirectRoute`) and resolves to a `DirectRouteDecision`.
 */
export function selectBestDirectCandidate(
  candidates: readonly CandidateEndpoint[],
  timeoutMs?: number,
): Promise<CandidateEndpoint | null>;
export function selectBestDirectCandidate(
  candidates: readonly CandidateEndpoint[],
  options: AuthenticatedRaceOptions,
): Promise<DirectRouteDecision>;
export async function selectBestDirectCandidate(
  candidates: readonly CandidateEndpoint[],
  timeoutOrOptions: number | AuthenticatedRaceOptions = DEFAULT_PROBE_TIMEOUT_MS,
): Promise<CandidateEndpoint | null | DirectRouteDecision> {
  if (typeof timeoutOrOptions === "object") {
    return raceAuthenticatedDirectRoute(candidates, timeoutOrOptions);
  }
  const results = await probeCandidates(candidates, timeoutOrOptions);
  const reachable = results.filter((result) => result.ok);
  if (reachable.length === 0) return null;
  reachable.sort((a, b) => {
    if (b.candidate.priority !== a.candidate.priority) {
      return b.candidate.priority - a.candidate.priority;
    }
    return a.durationMs - b.durationMs;
  });
  return reachable[0].candidate;
}

// ---------------------------------------------------------------------------------------------
// Authenticated direct route race (native mobile shell only)
// ---------------------------------------------------------------------------------------------

/** Per-host transport choice. `direct` never falls back to the relay; `relay` never probes. */
export type TransportPreference = "auto" | "relay" | "direct";

/** `native-mobile` is the Tauri iOS/Android shell; everything else is the HTTPS web/PWA page. */
export type DirectRuntime = "native-mobile" | "web";

export type AvailableTransport = "relay" | "direct";

export const PWA_RELAY_ONLY_MIXED_CONTENT = "PWA_RELAY_ONLY_MIXED_CONTENT";
export const DIRECT_ROUTE_UNAVAILABLE = "DIRECT_ROUTE_UNAVAILABLE";
export const MACHINE_KEY_CHANGED = "MACHINE_KEY_CHANGED";

/** Bound on one authenticated race: a Noise IK round trip plus a TCP/WebSocket connect. */
export const DEFAULT_AUTHENTICATED_PROBE_TIMEOUT_MS = 2500;

const TRANSPORT_PREFERENCES: readonly TransportPreference[] = ["auto", "relay", "direct"];

export function isTransportPreference(value: unknown): value is TransportPreference {
  return typeof value === "string" && (TRANSPORT_PREFERENCES as readonly string[]).includes(value);
}

export interface DirectRuntimeEnvironment {
  isTauri: boolean;
  userAgent: string;
  maxTouchPoints?: number;
}

function currentRuntimeEnvironment(): DirectRuntimeEnvironment {
  const scope = globalThis as { isTauri?: unknown; __TAURI_INTERNALS__?: unknown };
  const nav = typeof navigator === "undefined" ? undefined : navigator;
  return {
    isTauri: scope.isTauri === true || scope.__TAURI_INTERNALS__ !== undefined,
    userAgent: nav?.userAgent ?? "",
    maxTouchPoints: nav?.maxTouchPoints ?? 0,
  };
}

/** The native mobile shell is Tauri on iOS/iPadOS/Android; desktop Tauri and browsers are `web`. */
export function detectDirectRuntime(env: DirectRuntimeEnvironment = currentRuntimeEnvironment()): DirectRuntime {
  if (!env.isTauri) return "web";
  const ua = env.userAgent;
  const mobile = /\b(?:android|iphone|ipad|ipod)\b/i.test(ua)
    || (/\bmacintosh\b/i.test(ua) && (env.maxTouchPoints ?? 0) > 1);
  return mobile ? "native-mobile" : "web";
}

/** The web/PWA runtime can only reach the host through the relay (mixed-content boundary). */
export function availableTransports(runtime: DirectRuntime = detectDirectRuntime()): readonly AvailableTransport[] {
  return runtime === "native-mobile" ? ["direct", "relay"] : ["relay"];
}

/** `auto` in the native shell; the web/PWA runtime is locked to `relay`. */
export function defaultTransportPreference(runtime: DirectRuntime = detectDirectRuntime()): TransportPreference {
  return runtime === "native-mobile" ? "auto" : "relay";
}

/** True for a literal `http(s)://<label>.local[:port]` multicast DNS origin. */
export function normalizeMdnsCandidateOrigin(value: unknown): string | null {
  if (typeof value !== "string") return null;
  try {
    const url = new URL(value);
    if (!["http:", "https:"].includes(url.protocol) || url.username || url.password
      || url.pathname !== "/" || url.search || url.hash) return null;
    const match = /^([a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?)\.local$/.exec(url.hostname);
    if (!match || match[1] === "localhost") return null;
    return url.origin;
  } catch {
    return null;
  }
}

/** Origins the authenticated race may dial: private/overlay literals or an mDNS `.local` name. */
export function normalizeAuthenticatedDirectOrigin(value: unknown): string | null {
  return normalizeDirectCandidateOrigin(value) ?? normalizeMdnsCandidateOrigin(value);
}

export type AuthenticatedProbeFailureCode =
  | typeof MACHINE_KEY_CHANGED
  | "HANDSHAKE_FAILED"
  | "UNAUTHENTICATED"
  | "UNREACHABLE"
  | "TIMEOUT";

/**
 * One route's verdict. Success must name the attach key the Noise IK handshake proved; a
 * verdict without it (for example a plain health response) is treated as unauthenticated.
 */
export type AuthenticatedProbeVerdict =
  | { ok: true; rttMs: number; authenticatedAttachPublicKey: string }
  | { ok: false; code: AuthenticatedProbeFailureCode; detail?: string };

/** Dials `candidate` and completes a Noise IK handshake against `pinnedAttachPubKey`. */
export type ProbeRoute = (
  candidate: CandidateEndpoint,
  pinnedAttachPubKey: string,
  signal: AbortSignal,
) => Promise<AuthenticatedProbeVerdict>;

/** The authenticated winner a host remembers, so the next connect can try it first. */
export interface CachedDirectRoute {
  origin: string;
  kind: string;
  rttMs: number;
  observedAtMs: number;
}

export interface RejectedDirectRoute {
  candidate: CandidateEndpoint;
  code: AuthenticatedProbeFailureCode;
}

export interface AuthenticatedRaceOptions {
  probeRoute: ProbeRoute;
  /** The machine attach public key pinned at pairing; every route must prove it. */
  pinnedAttachPubKey: string;
  runtime?: DirectRuntime;
  transportPreference?: TransportPreference;
  timeoutMs?: number;
  /** Wall clock for `observedAtMs`; injectable for tests. */
  now?: () => number;
}

export type DirectRouteRelayReason =
  | "RELAY_PREFERRED"
  | typeof PWA_RELAY_ONLY_MIXED_CONTENT
  | "NO_AUTHENTICATED_DIRECT_ROUTE"
  | typeof MACHINE_KEY_CHANGED;

export type DirectRouteDecision =
  | { transport: "direct"; candidate: CandidateEndpoint; route: CachedDirectRoute; rejected: RejectedDirectRoute[] }
  | { transport: "relay"; reason: DirectRouteRelayReason; rejected: RejectedDirectRoute[] }
  | {
    transport: "none";
    code: typeof DIRECT_ROUTE_UNAVAILABLE | typeof PWA_RELAY_ONLY_MIXED_CONTENT;
    machineKeyChanged: boolean;
    rejected: RejectedDirectRoute[];
  };

/** Base64 and base64url spellings of the same key compare equal; padding is ignored. */
export function canonicalAttachKey(value: string): string {
  return value.trim().replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
}

function attachKeysEqual(a: string, b: string): boolean {
  const left = canonicalAttachKey(a);
  const right = canonicalAttachKey(b);
  if (left.length === 0 || left.length !== right.length) return false;
  let diff = 0;
  for (let index = 0; index < left.length; index += 1) diff |= left.charCodeAt(index) ^ right.charCodeAt(index);
  return diff === 0;
}

type SettledRoute =
  | { candidate: CandidateEndpoint; ok: true; rttMs: number }
  | { candidate: CandidateEndpoint; ok: false; code: AuthenticatedProbeFailureCode };

function settleRoute(
  candidate: CandidateEndpoint,
  pinned: string,
  probeRoute: ProbeRoute,
  signal: AbortSignal,
): Promise<SettledRoute> {
  return new Promise<SettledRoute>((resolve) => {
    let done = false;
    const finish = (result: SettledRoute) => {
      if (done) return;
      done = true;
      signal.removeEventListener("abort", onAbort);
      resolve(result);
    };
    // A probe that ignores its signal must not hold the race past the deadline.
    const onAbort = () => finish({ candidate, ok: false, code: "TIMEOUT" });
    if (signal.aborted) {
      onAbort();
      return;
    }
    signal.addEventListener("abort", onAbort);
    let pending: Promise<AuthenticatedProbeVerdict>;
    try {
      pending = probeRoute(candidate, pinned, signal);
    } catch {
      finish({ candidate, ok: false, code: "UNREACHABLE" });
      return;
    }
    pending.then((verdict) => {
      if (!verdict || typeof verdict !== "object") {
        finish({ candidate, ok: false, code: "UNAUTHENTICATED" });
      } else if (!verdict.ok) {
        finish({ candidate, ok: false, code: verdict.code });
      } else if (typeof verdict.authenticatedAttachPublicKey !== "string"
        || verdict.authenticatedAttachPublicKey.length === 0) {
        finish({ candidate, ok: false, code: "UNAUTHENTICATED" });
      } else if (!attachKeysEqual(verdict.authenticatedAttachPublicKey, pinned)) {
        finish({ candidate, ok: false, code: MACHINE_KEY_CHANGED });
      } else if (!Number.isFinite(verdict.rttMs) || verdict.rttMs < 0) {
        finish({ candidate, ok: false, code: "UNAUTHENTICATED" });
      } else {
        finish({ candidate, ok: true, rttMs: verdict.rttMs });
      }
    }, () => finish({ candidate, ok: false, code: "UNREACHABLE" }));
  });
}

/**
 * Races every direct candidate through an authenticated Noise IK probe and picks the
 * lowest-RTT route whose handshake proved the pinned machine attach key.
 *
 * - `relay` preference never probes.
 * - The web/PWA runtime never probes (`PWA_RELAY_ONLY_MIXED_CONTENT`); a forced `direct`
 *   there is refused rather than silently served by the relay.
 * - `auto` falls back to the relay when no route authenticates.
 * - `direct` refuses with `DIRECT_ROUTE_UNAVAILABLE`: it never falls back to the relay.
 *
 * A route answering with a different machine key is rejected as `MACHINE_KEY_CHANGED` the
 * moment it answers and is never selected. Probes run concurrently under one deadline; probes
 * still pending at the deadline are aborted and count as `TIMEOUT`.
 */
export async function raceAuthenticatedDirectRoute(
  candidates: readonly CandidateEndpoint[],
  options: AuthenticatedRaceOptions,
): Promise<DirectRouteDecision> {
  const runtime = options.runtime ?? detectDirectRuntime();
  const preference = options.transportPreference ?? defaultTransportPreference(runtime);
  if (runtime !== "native-mobile") {
    return preference === "direct"
      ? { transport: "none", code: PWA_RELAY_ONLY_MIXED_CONTENT, machineKeyChanged: false, rejected: [] }
      : { transport: "relay", reason: PWA_RELAY_ONLY_MIXED_CONTENT, rejected: [] };
  }
  if (preference === "relay") return { transport: "relay", reason: "RELAY_PREFERRED", rejected: [] };

  const seen = new Set<string>();
  const direct: CandidateEndpoint[] = [];
  for (const candidate of candidates) {
    if (candidate.type === "relay") continue;
    const origin = normalizeAuthenticatedDirectOrigin(candidate.url);
    if (!origin || seen.has(origin)) continue;
    seen.add(origin);
    direct.push(origin === candidate.url ? candidate : { ...candidate, url: origin });
  }

  const pinned = options.pinnedAttachPubKey;
  const controller = new AbortController();
  const timer = setTimeout(() => controller.abort(), options.timeoutMs ?? DEFAULT_AUTHENTICATED_PROBE_TIMEOUT_MS);
  let settled: SettledRoute[];
  try {
    settled = pinned
      ? await Promise.all(direct.map((candidate) => settleRoute(candidate, pinned, options.probeRoute, controller.signal)))
      : direct.map((candidate) => ({ candidate, ok: false as const, code: "UNAUTHENTICATED" as const }));
  } finally {
    clearTimeout(timer);
    if (!controller.signal.aborted) controller.abort();
  }

  const rejected: RejectedDirectRoute[] = [];
  let winner: { candidate: CandidateEndpoint; rttMs: number } | null = null;
  for (const result of settled) {
    if (!result.ok) {
      rejected.push({ candidate: result.candidate, code: result.code });
    } else if (!winner || result.rttMs < winner.rttMs
      || (result.rttMs === winner.rttMs && result.candidate.priority > winner.candidate.priority)) {
      winner = { candidate: result.candidate, rttMs: result.rttMs };
    }
  }
  if (winner) {
    const route: CachedDirectRoute = {
      origin: winner.candidate.url,
      kind: winner.candidate.type,
      rttMs: winner.rttMs,
      observedAtMs: (options.now ?? Date.now)(),
    };
    return { transport: "direct", candidate: winner.candidate, route, rejected };
  }
  const machineKeyChanged = rejected.some((entry) => entry.code === MACHINE_KEY_CHANGED);
  if (preference === "direct") {
    return { transport: "none", code: DIRECT_ROUTE_UNAVAILABLE, machineKeyChanged, rejected };
  }
  return {
    transport: "relay",
    reason: machineKeyChanged ? MACHINE_KEY_CHANGED : "NO_AUTHENTICATED_DIRECT_ROUTE",
    rejected,
  };
}

// ---------------------------------------------------------------------------------------------
// Endpoint refresh (every 5 minutes while connected and visible)
// ---------------------------------------------------------------------------------------------

export const ENDPOINT_REFRESH_INTERVAL_MS = 300_000;

/** One `publishedOrigins` row from `GET /api/v1/capabilities`. */
export interface PublishedOriginRecord {
  kind: string;
  origin: string;
  observedAt: number;
}

export interface EndpointRefreshTimers {
  setInterval(callback: () => void, ms: number): unknown;
  clearInterval(handle: unknown): void;
}

export interface EndpointRefreshVisibility {
  state(): string;
  /** Calls `listener` on every visibility change; returns the unsubscribe function. */
  subscribe(listener: () => void): () => void;
}

export interface EndpointRefreshControllerOptions {
  /** Reads the host's current `publishedOrigins` over the authenticated attach transport. */
  fetchPublishedOrigins: (signal: AbortSignal) => Promise<readonly PublishedOriginRecord[]>;
  /** Atomically replaces the stored route hints for this host. */
  replaceHints: (origins: PublishedOriginRecord[]) => void;
  intervalMs?: number;
  timers?: EndpointRefreshTimers;
  visibility?: EndpointRefreshVisibility;
  onError?: (error: unknown) => void;
}

export interface EndpointRefreshController {
  /** Marks the attach session connected or not; refresh runs only while connected. */
  setConnected(connected: boolean): void;
  /** True while connected, visible and not disposed. */
  isActive(): boolean;
  /** Runs one refresh now if active; resolves true when the hints were replaced. */
  refreshNow(): Promise<boolean>;
  dispose(): void;
}

const globalTimers: EndpointRefreshTimers = {
  // Looked up per call so test fake timers installed later still apply.
  setInterval: (callback, ms) => globalThis.setInterval(callback, ms),
  clearInterval: (handle) => globalThis.clearInterval(handle as ReturnType<typeof setInterval>),
};

const documentVisibility: EndpointRefreshVisibility = {
  state: () => (typeof document === "undefined" ? "visible" : document.visibilityState),
  subscribe: (listener) => {
    if (typeof document === "undefined") return () => {};
    document.addEventListener("visibilitychange", listener);
    return () => document.removeEventListener("visibilitychange", listener);
  },
};

/** Keeps only rows whose origin a direct route may use, normalized to the bare origin. */
export function sanitizePublishedOrigins(rows: unknown): PublishedOriginRecord[] {
  if (!Array.isArray(rows)) return [];
  const seen = new Set<string>();
  const out: PublishedOriginRecord[] = [];
  for (const row of rows) {
    if (!row || typeof row !== "object") continue;
    const { kind, origin, observedAt } = row as Record<string, unknown>;
    const normalized = normalizeAuthenticatedDirectOrigin(origin);
    if (typeof kind !== "string" || !normalized || seen.has(normalized)) continue;
    seen.add(normalized);
    out.push({
      kind,
      origin: normalized,
      observedAt: typeof observedAt === "number" && Number.isFinite(observedAt) ? observedAt : 0,
    });
  }
  return out;
}

/**
 * Re-reads the host's published routes every `ENDPOINT_REFRESH_INTERVAL_MS` while the attach
 * session is connected and the page is visible, so a DHCP address change heals without
 * re-pairing. Hidden or disconnected, the interval is cleared and an in-flight read is aborted
 * and its result discarded. A failed read keeps the previous hints.
 */
export function createEndpointRefreshController(options: EndpointRefreshControllerOptions): EndpointRefreshController {
  const timers = options.timers ?? globalTimers;
  const visibility = options.visibility ?? documentVisibility;
  const intervalMs = options.intervalMs ?? ENDPOINT_REFRESH_INTERVAL_MS;
  let connected = false;
  let disposed = false;
  let handle: unknown = null;
  let inflight: AbortController | null = null;
  let generation = 0;

  const isActive = () => !disposed && connected && visibility.state() === "visible";

  const abortInflight = () => {
    generation += 1;
    inflight?.abort();
    inflight = null;
  };

  async function refresh(): Promise<boolean> {
    if (!isActive()) return false;
    abortInflight();
    const token = generation;
    const controller = new AbortController();
    inflight = controller;
    try {
      const rows = await options.fetchPublishedOrigins(controller.signal);
      if (token !== generation || !isActive()) return false;
      options.replaceHints(sanitizePublishedOrigins(rows));
      return true;
    } catch (error) {
      if (token === generation) options.onError?.(error);
      return false;
    } finally {
      if (inflight === controller) inflight = null;
    }
  }

  const sync = () => {
    if (isActive()) {
      if (handle === null) handle = timers.setInterval(() => void refresh(), intervalMs);
      return;
    }
    if (handle !== null) {
      timers.clearInterval(handle);
      handle = null;
    }
    abortInflight();
  };

  const unsubscribe = visibility.subscribe(sync);

  return {
    setConnected(next: boolean) {
      connected = next;
      sync();
    },
    isActive,
    refreshNow: refresh,
    dispose() {
      if (disposed) return;
      disposed = true;
      unsubscribe();
      sync();
    },
  };
}

/** Minimal authenticated fetch shape (the attach tunnel's `fetchLike` or a bearer `fetch`). */
export type CapabilitiesFetch = (
  path: string,
  init: { signal: AbortSignal },
) => Promise<{ status: number; body: Uint8Array | string }>;

/** Reads `publishedOrigins` from `GET /api/v1/capabilities`; a non-2xx answer throws. */
export async function fetchCapabilitiesPublishedOrigins(
  fetchCapabilities: CapabilitiesFetch,
  signal: AbortSignal,
): Promise<PublishedOriginRecord[]> {
  const response = await fetchCapabilities("/api/v1/capabilities", { signal });
  if (response.status < 200 || response.status >= 300) {
    throw new Error(`CAPABILITIES_UNAVAILABLE: HTTP ${response.status}`);
  }
  const text = typeof response.body === "string" ? response.body : new TextDecoder().decode(response.body);
  const parsed = JSON.parse(text) as { publishedOrigins?: unknown } | null;
  return sanitizePublishedOrigins(parsed?.publishedOrigins);
}
