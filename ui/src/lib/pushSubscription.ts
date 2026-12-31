import { invoke, isTauri } from "@tauri-apps/api/core";

import { requestNativePushPermission } from "./tauri";
import { isMobileCompanion } from "./clientRuntime";
import { remotePhoneAlertsStorageKey } from "./storageKeys";

/** What the native shell returns: the APNs token and the environment it was minted for. */
type NativePushRegistration = { token: string; sandbox: boolean };

export type PhoneFinishedMode = "off" | "longTurns" | "everyTurn";
export type AlertLoudness = "passive" | "active" | "timeSensitive";

export type LoudnessOverrides = {
  decision?: AlertLoudness;
  finished?: AlertLoudness;
  error?: AlertLoudness;
};

/** Wire payload for `phoneLoudness`: explicit `null` clears a stored override back to default. */
export type LoudnessOverridesPatch = {
  decision?: AlertLoudness | null;
  finished?: AlertLoudness | null;
  error?: AlertLoudness | null;
};

/** What the gateway pushes to this phone; sent with the device token and on every change. */
export type PhoneAlertPreferences = {
  phoneNeedsInput: boolean;
  phoneFinishedMode: PhoneFinishedMode;
  phoneErrorEnabled?: boolean;
  phoneLoudness?: LoudnessOverridesPatch;
};

/** One gateway request (path relative to the gateway, bearer already attached by the caller). */
export type PushRequest = (path: string, init?: RequestInit) => Promise<Response>;

export type PhoneAlertState = "unsupported" | "disabled" | "enabled" | "error";

export function jsonPost(body: unknown): RequestInit {
  return { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify(body) };
}

/** Where push stands for one host, read from the remembered opt-in without ever prompting. */
export async function readPhoneAlertState(hostId: string): Promise<PhoneAlertState> {
  if (!isMobileCompanion()) return "unsupported";
  return localStorage.getItem(remotePhoneAlertsStorageKey(hostId)) === null ? "disabled" : "enabled";
}

/** Drops a host's remembered opt-in, for when this phone stops holding that host's device token. */
export function forgetPhoneAlerts(hostId: string): void {
  localStorage.removeItem(remotePhoneAlertsStorageKey(hostId));
}

const REMOTE_PUSH_GRANT_PREFIX = "ferryx.remote.pushGrant.";

/** Per-host cached push grant (`ferryx.remote.pushGrant.<hostId>`) so re-enable can send `sealKeyB64` atomically. */
export function remotePushGrantStorageKey(hostId: string): string {
  return `${REMOTE_PUSH_GRANT_PREFIX}${hostId}`;
}

function readCachedPushGrant(hostId: string): string | null {
  try {
    const raw = localStorage.getItem(remotePushGrantStorageKey(hostId));
    const trimmed = raw?.trim() ?? "";
    return trimmed.length > 0 ? trimmed : null;
  } catch {
    return null;
  }
}

function writeCachedPushGrant(hostId: string, grant: string): void {
  try {
    localStorage.setItem(remotePushGrantStorageKey(hostId), grant);
  } catch {
    // ignore disabled/full storage
  }
}

/** Ensures a 32-byte per-grant E2EE seal key in native mobile storage and returns base64url. */
export async function ensureMobilePushSealKey(grant: string): Promise<string | null> {
  if (!isTauri()) return null;
  const trimmedGrant = grant.trim();
  if (!trimmedGrant) return null;
  const raw = await invoke<unknown>("cmd_mobile_ensure_push_seal_key", { grant: trimmedGrant });
  if (typeof raw === "string" && raw.trim().length > 0) {
    return raw.trim();
  }
  if (raw && typeof raw === "object" && "sealKeyB64" in raw) {
    const value = (raw as { sealKeyB64?: unknown }).sealKeyB64;
    if (typeof value === "string" && value.trim().length > 0) {
      return value.trim();
    }
  }
  return null;
}

/** Clears the mobile replay-sequence ledger entry for `grant` (best-effort in mobile Tauri runtime). */
export async function resetMobilePushSeqLedger(grant: string): Promise<void> {
  if (!isTauri() || !isMobileCompanion()) return;
  const trimmedGrant = grant.trim();
  if (!trimmedGrant) return;
  await invoke<void>("cmd_mobile_reset_push_seq_ledger", { grant: trimmedGrant });
}

function failureReason(error: unknown): string {
  if (error instanceof Error) return error.message;
  if (typeof error === "string") return error;
  if (typeof error === "object" && error !== null && "message" in error) return String(error.message);
  return "";
}

async function refusalReason(res: Response): Promise<string> {
  const body = (await res.text().catch(() => "")).trim().slice(0, 140);
  return body || `the computer answered HTTP ${res.status}`;
}

/**
 * The "Phone alerts" tap: asks for permission (only here) and registers the APNs token.
 * `onFailure` gets the reason behind an `"error"` result, when there is one to name.
 */
export async function enablePhoneAlerts(
  request: PushRequest,
  preferences: PhoneAlertPreferences,
  hostId: string,
  onFailure?: (reason: string) => void,
): Promise<PhoneAlertState> {
  if (!isMobileCompanion()) return "unsupported";
  const fail = (reason: string): PhoneAlertState => {
    if (reason) onFailure?.(reason);
    return "error";
  };
  let registration: NativePushRegistration | null;
  try {
    registration = await requestNativePushPermission();
  } catch (error) {
    return fail(failureReason(error));
  }
  if (!registration?.token) return "error";

  const cachedGrant = readCachedPushGrant(hostId);
  let prefetchedSealKeyB64: string | null = null;
  if (cachedGrant !== null) {
    try {
      prefetchedSealKeyB64 = await ensureMobilePushSealKey(cachedGrant);
    } catch (error) {
      return fail(failureReason(error));
    }
    if (!prefetchedSealKeyB64) return "error";
  }

  let apnsRegistered = false;
  const rollbackApns = async () => {
    if (!apnsRegistered) return;
    apnsRegistered = false;
    await request("/api/v1/push/apns/unsubscribe", { method: "POST" }).catch(() => {});
  };

  try {
    // `sandbox` must match the environment the token was minted for: a development build's
    // token only exists on the APNs sandbox, and posting it to production answers
    // `BadDeviceToken`, which the gateway treats as dead and drops.
    const apnsBody = prefetchedSealKeyB64 !== null
      ? { token: registration.token, sandbox: registration.sandbox, ...preferences, sealKeyB64: prefetchedSealKeyB64 }
      : { token: registration.token, sandbox: registration.sandbox, ...preferences };
    const res = await request("/api/v1/push/apns", jsonPost(apnsBody));
    if (!res.ok) return fail(await refusalReason(res));
    apnsRegistered = true;

    const rawBody = await res.text().catch(() => "");
    let grant: string | null = null;
    if (rawBody.trim().length > 0) {
      try {
        const parsed = JSON.parse(rawBody) as { grant?: unknown };
        if (typeof parsed?.grant === "string" && parsed.grant.trim().length > 0) {
          grant = parsed.grant.trim();
        }
      } catch {
        // Non-JSON 2xx response; preserve backwards-compatible registration.
      }
    }
    if (grant !== null) {
      const sentMatchingSealKeyAtomically =
        cachedGrant !== null && grant === cachedGrant && prefetchedSealKeyB64 !== null;
      if (!sentMatchingSealKeyAtomically) {
        const sealKeyB64 = await ensureMobilePushSealKey(grant);
        if (!sealKeyB64) {
          await rollbackApns();
          return "error";
        }
        // The gateway restarts its sequence as soon as it takes the new key, so the ledger is
        // reset first: a push sealed in between would otherwise be refused as a replay.
        await resetMobilePushSeqLedger(grant);
        const sealRes = await request("/api/v1/push/seal-key", jsonPost({ sealKeyB64 }));
        if (!sealRes.ok) {
          const reason = await refusalReason(sealRes);
          await rollbackApns();
          return fail(reason);
        }
        writeCachedPushGrant(hostId, grant);
      } else {
        writeCachedPushGrant(hostId, grant);
      }
    }
    localStorage.setItem(remotePhoneAlertsStorageKey(hostId), "1");
    return "enabled";
  } catch (error) {
    await rollbackApns();
    return fail(failureReason(error));
  }
}

/** Removes this device's token on the gateway; the token row is the only record of the opt-in. */
export async function disablePhoneAlerts(request: PushRequest, hostId: string): Promise<PhoneAlertState> {
  if (!isMobileCompanion()) return "unsupported";
  try {
    const res = await request("/api/v1/push/apns/unsubscribe", { method: "POST" });
    if (!res.ok) return "error";
    forgetPhoneAlerts(hostId);
    return "disabled";
  } catch {
    return "error";
  }
}

export async function updatePhoneAlertPreferences(
  request: PushRequest,
  preferences: PhoneAlertPreferences,
): Promise<boolean> {
  try {
    const res = await request("/api/v1/push/preferences", jsonPost(preferences));
    return res.ok;
  } catch {
    return false;
  }
}

/**
 * Mutes or unmutes phone push for one session (`<hostId>:<backendSessionId>`) on the gateway.
 * The session stays in the panel; only its decision pushes stop. Resolves false when the gateway
 * refused (not paired, no Control permission, malformed ref) or could not be reached, so the
 * caller keeps showing the real state.
 */
export async function muteSessionPush(request: PushRequest, sessionRef: string, muted: boolean): Promise<boolean> {
  try {
    const res = await request("/api/v1/push/session-mute", jsonPost({ sessionRef, muted }));
    return res.ok;
  } catch {
    return false;
  }
}

export type PhoneTestResult = { ok: true; delivered: number } | { ok: false; message: string };

export async function sendPhoneTestAlert(request: PushRequest): Promise<PhoneTestResult> {
  try {
    const res = await request("/api/v1/push/test", { method: "POST" });
    if (!res.ok) {
      const reason = (await res.text().catch(() => "")).slice(0, 140);
      return { ok: false, message: reason || `Test alert failed (HTTP ${res.status}).` };
    }
    const body = (await res.json()) as { delivered?: unknown };
    return { ok: true, delivered: typeof body.delivered === "number" ? body.delivered : 0 };
  } catch (error) {
    return { ok: false, message: error instanceof Error ? error.message : "Test alert failed." };
  }
}
