import * as core from "@ferryx/remote-core/directPathUpgrade";
import * as directRoute from "@ferryx/remote-core/directRoute";
import type {
  AvailableTransport,
  CandidateEndpoint,
  DirectRouteDecision,
  DirectRuntime,
  TransportPreference,
} from "@ferryx/remote-core/directRoute";
import { systemClock } from "@ferryx/remote-core/ports";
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

export {
  DEFAULT_PROBE_TIMEOUT_MS,
  DIRECT_RELAY_STANDBY_MS,
  DIRECT_RETRY_INITIAL_MS,
  DIRECT_RETRY_MAX_MS,
  DIRECT_WEBRTC_CAPABILITY,
  ENDPOINT_REFRESH_INTERVAL_MS,
  fetchCapabilitiesPublishedOrigins,
  parseDirectWebRtcCapabilities,
  sanitizePublishedOrigins,
  type CapabilitiesFetch,
  type DirectLink,
  type DirectRouteStats,
  type DirectUpgradeController,
  type DirectUpgradeOptions,
  type DirectUpgradeRoute,
  type DirectWebRtcCapabilities,
  type EndpointRefreshController,
  type EndpointRefreshControllerOptions,
  type EndpointRefreshTimers,
  type EndpointRefreshVisibility,
  type ProbeFailureReason,
  type ProbeResult,
  type PublishedOriginRecord,
} from "@ferryx/remote-core/directPathUpgrade";

// ---------------------------------------------------------------------------------------------
// This page's ports
// ---------------------------------------------------------------------------------------------

// Every global is looked up per call, so that test fakes installed later still apply.
const probePorts: core.ProbePorts = {
  fetch: (url, init) => fetch(url, init),
  clock: systemClock,
  now: () =>
    typeof performance !== "undefined" && typeof performance.now === "function"
      ? performance.now()
      : Date.now(),
};

const globalTimers: core.EndpointRefreshTimers = {
  setInterval: (callback, ms) => globalThis.setInterval(callback, ms),
  clearInterval: (handle) => globalThis.clearInterval(handle as ReturnType<typeof setInterval>),
};

const documentVisibility: core.EndpointRefreshVisibility = {
  state: () => (typeof document === "undefined" ? "visible" : document.visibilityState),
  subscribe: (listener) => {
    if (typeof document === "undefined") return () => {};
    document.addEventListener("visibilitychange", listener);
    return () => document.removeEventListener("visibilitychange", listener);
  },
};

declare global {
  interface Window {
    __ferryxRouteStats?: core.DirectRouteStats;
  }
}

const upgradePorts: core.DirectUpgradePorts = {
  clock: systemClock,
  warn: (message) => console.warn(message),
  statsSink: {
    publish(stats) {
      if (typeof window !== "undefined") window.__ferryxRouteStats = stats;
    },
    retract(stats) {
      if (typeof window !== "undefined" && window.__ferryxRouteStats === stats) delete window.__ferryxRouteStats;
    },
  },
};

// ---------------------------------------------------------------------------------------------
// Health probes
// ---------------------------------------------------------------------------------------------

export function probeCandidate(
  candidate: CandidateEndpoint,
  timeoutMs?: number,
): Promise<core.ProbeResult> {
  return core.probeCandidate(probePorts, candidate, timeoutMs);
}

export function probeCandidates(
  candidates: readonly CandidateEndpoint[],
  timeoutMs?: number,
): Promise<core.ProbeResult[]> {
  return core.probeCandidates(probePorts, candidates, timeoutMs);
}

/**
 * With a timeout (or nothing) this is the package's credential-free health check. With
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
  timeoutOrOptions?: number | AuthenticatedRaceOptions,
): Promise<CandidateEndpoint | null | DirectRouteDecision> {
  if (typeof timeoutOrOptions === "object") {
    return raceAuthenticatedDirectRoute(candidates, timeoutOrOptions);
  }
  return core.selectReachableDirectCandidate(probePorts, candidates, timeoutOrOptions);
}

// ---------------------------------------------------------------------------------------------
// Authenticated direct route race: the package's rules, with this page's runtime as the default
// ---------------------------------------------------------------------------------------------

export {
  canonicalAttachKey,
  DEFAULT_AUTHENTICATED_PROBE_TIMEOUT_MS,
  DIRECT_ROUTE_UNAVAILABLE,
  isTransportPreference,
  MACHINE_KEY_CHANGED,
  normalizeAuthenticatedDirectOrigin,
  normalizeDirectCandidateOrigin,
  normalizeMdnsCandidateOrigin,
  PWA_RELAY_ONLY_MIXED_CONTENT,
  type AuthenticatedProbeFailureCode,
  type AuthenticatedProbeVerdict,
  type AvailableTransport,
  type CachedDirectRoute,
  type CandidateEndpoint,
  type CandidateEndpointType,
  type DirectRouteDecision,
  type DirectRouteRelayReason,
  type DirectRuntime,
  type ProbeRoute,
  type RejectedDirectRoute,
  type TransportPreference,
} from "@ferryx/remote-core/directRoute";

export type DirectRuntimeEnvironment = directRoute.DirectRuntimeEnvironment;

function currentRuntimeEnvironment(): DirectRuntimeEnvironment {
  const scope = globalThis as { isTauri?: unknown; __TAURI_INTERNALS__?: unknown };
  const nav = typeof navigator === "undefined" ? undefined : navigator;
  return {
    isTauri: scope.isTauri === true || scope.__TAURI_INTERNALS__ !== undefined,
    userAgent: nav?.userAgent ?? "",
    maxTouchPoints: nav?.maxTouchPoints ?? 0,
  };
}

/** See the package's rule; without `env` it reads this page. */
export function detectDirectRuntime(env: DirectRuntimeEnvironment = currentRuntimeEnvironment()): DirectRuntime {
  return directRoute.classifyDirectRuntime(env);
}

/** The web/PWA runtime can only reach the host through the relay (mixed-content boundary). */
export function availableTransports(runtime: DirectRuntime = detectDirectRuntime()): readonly AvailableTransport[] {
  return directRoute.availableTransports(runtime);
}

/** `auto` in the native shell; the web/PWA runtime is locked to `relay`. */
export function defaultTransportPreference(runtime: DirectRuntime = detectDirectRuntime()): TransportPreference {
  return directRoute.defaultTransportPreference(runtime);
}

export interface AuthenticatedRaceOptions extends Omit<directRoute.AuthenticatedRaceOptions, "runtime"> {
  runtime?: DirectRuntime;
}

/** See the package's function; without `runtime` it races as the runtime this page is in. */
export function raceAuthenticatedDirectRoute(
  candidates: readonly CandidateEndpoint[],
  options: AuthenticatedRaceOptions,
): Promise<DirectRouteDecision> {
  return directRoute.raceAuthenticatedDirectRoute(candidates, {
    ...options,
    runtime: options.runtime ?? detectDirectRuntime(),
  });
}

// ---------------------------------------------------------------------------------------------
// Endpoint refresh, the direct path setting and the WebRTC upgrade, over this page
// ---------------------------------------------------------------------------------------------

export function createEndpointRefreshController(
  options: core.EndpointRefreshControllerOptions,
): core.EndpointRefreshController {
  return core.createEndpointRefreshController({
    ...options,
    timers: options.timers ?? globalTimers,
    visibility: options.visibility ?? documentVisibility,
  });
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
  return core.readDirectPathEnabled(storage, REMOTE_DIRECT_PATH_STORAGE_KEY);
}

export function setDirectPathEnabled(enabled: boolean, storage: Storage | null = defaultStorage()): void {
  core.writeDirectPathEnabled(storage, REMOTE_DIRECT_PATH_STORAGE_KEY, enabled);
}

export function createDirectUpgradeController(options: core.DirectUpgradeOptions): core.DirectUpgradeController {
  return core.createDirectUpgradeController(options, upgradePorts);
}
