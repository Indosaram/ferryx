/**
 * Which addresses of a machine a direct route may use, and the authenticated race that picks one.
 * A route wins only when its Noise IK handshake proved the pinned machine attach key.
 */
import { systemClock, type ClockPort } from "./ports";

export type CandidateEndpointType = "lan" | "tailscale" | "relay";

export interface CandidateEndpoint {
  type: CandidateEndpointType;
  url: string;
  /** Higher wins. LAN is expected to outrank Tailscale, which outranks relay. */
  priority: number;
}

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

/** The web/PWA runtime can only reach the host through the relay (mixed-content boundary). */
export function availableTransports(runtime: DirectRuntime): readonly AvailableTransport[] {
  return runtime === "native-mobile" ? ["direct", "relay"] : ["relay"];
}

/** `auto` in the native shell; the web/PWA runtime is locked to `relay`. */
export function defaultTransportPreference(runtime: DirectRuntime): TransportPreference {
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
  runtime: DirectRuntime;
  transportPreference?: TransportPreference;
  timeoutMs?: number;
  clock?: ClockPort;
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
  const { runtime, clock = systemClock } = options;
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
  const probeRoute: ProbeRoute = (candidate, key, signal) => options.probeRoute(candidate, key, signal);
  const controller = new AbortController();
  const cancelDeadline = clock.after(options.timeoutMs ?? DEFAULT_AUTHENTICATED_PROBE_TIMEOUT_MS, () => controller.abort());
  let settled: SettledRoute[];
  try {
    settled = pinned
      ? await Promise.all(direct.map((candidate) => settleRoute(candidate, pinned, probeRoute, controller.signal)))
      : direct.map((candidate) => ({ candidate, ok: false as const, code: "UNAUTHENTICATED" as const }));
  } finally {
    cancelDeadline();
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
      observedAtMs: options.now ? options.now() : clock.now(),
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

/** What says which runtime a page is; `isTauri` is the app shell around the WebView. */
export interface DirectRuntimeEnvironment {
  isTauri: boolean;
  userAgent: string;
  maxTouchPoints?: number;
}

/** The native mobile shell is Tauri on iOS/iPadOS/Android; desktop Tauri and browsers are `web`. */
export function classifyDirectRuntime(env: DirectRuntimeEnvironment): DirectRuntime {
  if (!env.isTauri) return "web";
  const ua = env.userAgent;
  const mobile = /\b(?:android|iphone|ipad|ipod)\b/i.test(ua)
    || (/\bmacintosh\b/i.test(ua) && (env.maxTouchPoints ?? 0) > 1);
  return mobile ? "native-mobile" : "web";
}
