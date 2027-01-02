import type { TunnelTransport, TunnelWebSocket } from "../remote/attachTunnel";
import type { HostRouteState } from "./pairedHostRoute";
import { REMOTE_DIRECT_PATH_STORAGE_KEY } from "./storageKeys";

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
 * sockets (mixed content), so it never dials a LAN candidate (`PWA_RELAY_ONLY_MIXED_CONTENT`).
 * Its direct path is the WebRTC DataChannel instead (`createDirectUpgradeController` below).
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

// ---------------------------------------------------------------------------------------------
// WebRTC direct upgrade (web/PWA and mobile webview, D1.6-D1.7)
// ---------------------------------------------------------------------------------------------

export const DIRECT_WEBRTC_CAPABILITY = "directWebRtcV1";
/** After a switch to direct, the relay tunnel stays open this long as a hot standby. */
export const DIRECT_RELAY_STANDBY_MS = 60_000;
/** Retry backoff after a failed or lost direct path, as the desktop client's (`direct_route.rs`). */
export const DIRECT_RETRY_INITIAL_MS = 30_000;
export const DIRECT_RETRY_MAX_MS = 1_800_000;
const MAX_STUN_SERVERS = 8;

export interface DirectWebRtcCapabilities {
  webRtc: boolean;
  /** `stun:`/`stuns:` URLs the host published; the client has no list of its own. */
  stunServers: string[];
}

/** Reads `directWebRtcV1` and `stunServers` from a `GET /api/v1/capabilities` document. */
export function parseDirectWebRtcCapabilities(document: unknown): DirectWebRtcCapabilities {
  const record = document && typeof document === "object" ? (document as Record<string, unknown>) : {};
  const servers = Array.isArray(record.stunServers) ? record.stunServers : [];
  return {
    webRtc: record[DIRECT_WEBRTC_CAPABILITY] === true,
    stunServers: servers
      .filter((url): url is string => typeof url === "string" && (url.startsWith("stun:") || url.startsWith("stuns:")))
      .slice(0, MAX_STUN_SERVERS),
  };
}

function defaultStorage(): Storage | null {
  try {
    return typeof window === "undefined" ? null : window.localStorage;
  } catch {
    return null;
  }
}

/** The `ferryx.remote.directPath` setting; on unless set to "0". */
export function isDirectPathEnabled(storage: Storage | null = defaultStorage()): boolean {
  return storage?.getItem(REMOTE_DIRECT_PATH_STORAGE_KEY) !== "0";
}

export function setDirectPathEnabled(enabled: boolean, storage: Storage | null = defaultStorage()): void {
  try {
    if (enabled) storage?.removeItem(REMOTE_DIRECT_PATH_STORAGE_KEY);
    else storage?.setItem(REMOTE_DIRECT_PATH_STORAGE_KEY, "0");
  } catch {
    // Storage full or blocked: the setting lasts for this page only.
  }
}

/** The sidebar route model's states this path can be in. */
export type DirectUpgradeRoute = Extract<HostRouteState, "relay" | "attempting" | "direct">;

export interface DirectRouteStats {
  machineId: string;
  route: DirectUpgradeRoute;
  /**
   * Why the route is relay: `disabled`, `webrtc_unavailable`, `unsupported`,
   * `capabilities_failed`, or the reason the last direct attempt failed or ended
   * (`udp_blocked`, `ice_failed`, `channel_closed`, ...). Null while direct or attempting.
   */
  reason: string | null;
  /**
   * The structured cause behind `reason` when one exists, e.g. the `TunnelError` code and HTTP
   * status of a failed capabilities read (`CAPABILITIES_UNAVAILABLE status=401`). Null otherwise.
   */
  reasonDetail: string | null;
  attempts: number;
  successes: number;
  failures: Record<string, number>;
  /** Wall-clock time of the last route change. */
  changedAtMs: number;
  nextRetryAtMs: number | null;
}

/**
 * `<code> status=<status>` from a structured error such as `TunnelError`, so a 401 and a transport
 * drop stay distinguishable; the message for anything unstructured.
 */
function describeCapabilitiesError(error: unknown): string {
  const { code, status, message } = (error ?? {}) as { code?: unknown; status?: unknown; message?: unknown };
  if (typeof code === "string") return typeof status === "number" ? `${code} status=${status}` : code;
  return typeof message === "string" ? message : String(error);
}

/** An authenticated direct path: HTTP and new sockets ride it while it lives. */
export interface DirectLink {
  readonly transport: TunnelTransport;
  openWebSocket(pathAndQuery: string, headers?: Record<string, string>): Promise<TunnelWebSocket>;
  /** Resolves with the failure reason once the path is gone. */
  readonly closed: Promise<string>;
  close(): void;
}

export interface DirectUpgradeOptions {
  machineId: string;
  enabled?: () => boolean;
  webRtcAvailable?: () => boolean;
  /** The host's capabilities, read over the relay tunnel. */
  readCapabilities: () => Promise<DirectWebRtcCapabilities>;
  /** Offers over the relay tunnel, opens the DataChannel and completes the pinned-key attach. */
  openDirect: (stunServers: readonly string[]) => Promise<DirectLink>;
  /** Called on every switch; `link` is the direct path, or null for the relay. */
  onSwitch?: (link: DirectLink | null) => void;
  /** Publishes the stats as `window.__ferryxRouteStats` for QA. */
  publishStats?: boolean;
  now?: () => number;
}

export interface DirectUpgradeController {
  start(): void;
  /** Re-reads `enabled`: off drops a live direct path, on starts one again. */
  refresh(): void;
  readonly link: DirectLink | null;
  stats(): DirectRouteStats;
  subscribe(listener: (stats: DirectRouteStats) => void): () => void;
  dispose(): void;
}

declare global {
  interface Window {
    __ferryxRouteStats?: DirectRouteStats;
  }
}

function failureReason(error: unknown): string {
  const reason = (error as { reason?: unknown } | null)?.reason;
  if (typeof reason === "string" && reason) return reason;
  const code = (error as { code?: unknown } | null)?.code;
  return typeof code === "string" && code ? code.toLowerCase() : "attach_failed";
}

/**
 * Moves one machine connection from the relay to a WebRTC direct path once the relay tunnel is
 * up, and back the moment the direct path fails. The relay is never dropped before the direct
 * path is authenticated (the caller swaps traffic only in `onSwitch`). A failed or lost path is
 * retried after 30 s, doubling to 30 min, and a success resets the backoff.
 */
export function createDirectUpgradeController(options: DirectUpgradeOptions): DirectUpgradeController {
  const now = options.now ?? Date.now;
  const listeners = new Set<(stats: DirectRouteStats) => void>();
  let link: DirectLink | null = null;
  let disposed = false;
  let started = false;
  let retryTimer: ReturnType<typeof setTimeout> | null = null;
  let retryDelayMs = DIRECT_RETRY_INITIAL_MS;
  let stunServers: readonly string[] = [];
  let stats: DirectRouteStats = {
    machineId: options.machineId,
    route: "relay",
    reason: null,
    reasonDetail: null,
    attempts: 0,
    successes: 0,
    failures: {},
    changedAtMs: now(),
    nextRetryAtMs: null,
  };

  const publish = (next: Partial<DirectRouteStats>) => {
    const routeChanged = next.route !== undefined && next.route !== stats.route;
    // A new reason drops the previous reason's detail unless it brings its own.
    const detail = next.reason !== undefined && next.reasonDetail === undefined ? { reasonDetail: null } : {};
    stats = { ...stats, ...detail, ...next, ...(routeChanged ? { changedAtMs: now() } : {}) };
    if (options.publishStats && typeof window !== "undefined") window.__ferryxRouteStats = stats;
    for (const listener of listeners) listener(stats);
  };

  // Every begin(), refresh(off) and dispose() starts a new generation. A result from an older
  // generation is closed on arrival and never installed, so at most one link is ever live.
  let generation = 0;
  const current = (gen: number) => !disposed && gen === generation;

  const scheduleRetry = (gen: number, retry: (gen: number) => Promise<void>) => {
    if (!current(gen)) return;
    const delay = retryDelayMs;
    retryDelayMs = Math.min(retryDelayMs * 2, DIRECT_RETRY_MAX_MS);
    publish({ nextRetryAtMs: now() + delay });
    retryTimer = setTimeout(() => {
      retryTimer = null;
      void retry(gen);
    }, delay);
  };

  const fail = (gen: number, reason: string) => {
    publish({
      route: "relay",
      reason,
      failures: { ...stats.failures, [reason]: (stats.failures[reason] ?? 0) + 1 },
    });
    scheduleRetry(gen, attempt);
  };

  const attempt = async (gen: number): Promise<void> => {
    if (!current(gen)) return;
    if (!(options.enabled?.() ?? true)) {
      publish({ route: "relay", reason: "disabled", nextRetryAtMs: null });
      return;
    }
    publish({ route: "attempting", reason: null, attempts: stats.attempts + 1, nextRetryAtMs: null });
    let opened: DirectLink;
    try {
      opened = await options.openDirect(stunServers);
    } catch (error) {
      if (current(gen)) fail(gen, failureReason(error));
      return;
    }
    if (!current(gen) || !(options.enabled?.() ?? true)) {
      opened.close();
      if (current(gen)) publish({ route: "relay", reason: "disabled" });
      return;
    }
    link = opened;
    retryDelayMs = DIRECT_RETRY_INITIAL_MS;
    publish({ route: "direct", reason: null, successes: stats.successes + 1 });
    options.onSwitch?.(opened);
    void opened.closed.then((reason) => {
      if (disposed || link !== opened) return;
      link = null;
      // Traffic goes back to the relay first; tear down the link (so a mux-side close also
      // releases the underlying RTCPeerConnection/DataChannel), then record stats and retry.
      options.onSwitch?.(null);
      opened.close();
      fail(gen, reason);
    });
  };

  const begin = async (gen: number): Promise<void> => {
    if (!current(gen)) return;
    if (!(options.enabled?.() ?? true)) {
      publish({ reason: "disabled" });
      return;
    }
    if (!(options.webRtcAvailable?.() ?? true)) {
      publish({ reason: "webrtc_unavailable" });
      return;
    }
    let capabilities: DirectWebRtcCapabilities;
    try {
      capabilities = await options.readCapabilities();
    } catch (error) {
      // A transient read error is retried on the same backoff as a failed attempt.
      if (current(gen)) {
        const reasonDetail = describeCapabilitiesError(error);
        console.warn(`direct path: capabilities read failed: ${reasonDetail}`);
        publish({ reason: "capabilities_failed", reasonDetail });
        scheduleRetry(gen, begin);
      }
      return;
    }
    if (!current(gen)) return;
    // An old host never sees a request for a route it does not have.
    if (!capabilities.webRtc) {
      publish({ reason: "unsupported" });
      return;
    }
    stunServers = capabilities.stunServers;
    await attempt(gen);
  };

  const dropLink = () => {
    if (retryTimer !== null) clearTimeout(retryTimer);
    retryTimer = null;
    const live = link;
    link = null;
    return live;
  };

  return {
    start() {
      if (started || disposed) return;
      started = true;
      publish({});
      void begin(generation);
    },
    refresh() {
      if (disposed || !started) return;
      if (options.enabled?.() ?? true) {
        if (stats.reason !== "disabled") return;
        retryDelayMs = DIRECT_RETRY_INITIAL_MS;
        generation += 1;
        void begin(generation);
        return;
      }
      generation += 1;
      const live = dropLink();
      if (live) {
        options.onSwitch?.(null);
        live.close();
      }
      publish({ route: "relay", reason: "disabled", nextRetryAtMs: null });
    },
    get link() {
      return link;
    },
    stats: () => stats,
    subscribe(listener) {
      listeners.add(listener);
      return () => listeners.delete(listener);
    },
    dispose() {
      if (disposed) return;
      disposed = true;
      generation += 1;
      dropLink()?.close();
      listeners.clear();
      if (options.publishStats && typeof window !== "undefined" && window.__ferryxRouteStats === stats) {
        delete window.__ferryxRouteStats;
      }
    },
  };
}
