import {
  DEFAULT_AUTHENTICATED_PROBE_TIMEOUT_MS,
  raceAuthenticatedDirectRoute,
  type AuthenticatedProbeFailureCode,
  type AuthenticatedProbeVerdict,
  type AuthenticatedRaceOptions,
  type CandidateEndpoint,
  type DirectRouteDecision,
  type ProbeRoute,
} from "./directRoute";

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

export interface NativeDirectRouteRaceOptions extends Omit<AuthenticatedRaceOptions, "probeRoute" | "pinnedAttachPubKey"> {
  candidates: readonly CandidateEndpoint[];
  machineId: string;
  enrollmentEpoch: string;
  machineAttachPublicKey: string;
  nativeDirectProbe: NativeDirectProbe;
}

/** Races the host's direct routes through the app's native Noise IK probe. */
export function raceNativeDirectRoute(options: NativeDirectRouteRaceOptions): Promise<DirectRouteDecision> {
  return raceAuthenticatedDirectRoute(options.candidates, {
    probeRoute: nativeProbeRoute((request, signal) => options.nativeDirectProbe(request, signal), {
      machineId: options.machineId,
      enrollmentEpoch: options.enrollmentEpoch,
      timeoutMs: options.timeoutMs,
    }),
    pinnedAttachPubKey: options.machineAttachPublicKey,
    runtime: options.runtime,
    transportPreference: options.transportPreference,
    timeoutMs: options.timeoutMs,
    clock: options.clock,
    now: options.now && (() => options.now!()),
  });
}
