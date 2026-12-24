import { requestNativePushPermission } from "./tauri";
import { isMobileCompanion } from "./clientRuntime";
import { remotePhoneAlertsStorageKey } from "./storageKeys";

/** What the native shell returns: the APNs token and the environment it was minted for. */
type NativePushRegistration = { token: string; sandbox: boolean };

export type PhoneFinishedMode = "off" | "longTurns" | "everyTurn";

/** What the gateway pushes to this phone; sent with the device token and on every change. */
export type PhoneAlertPreferences = {
  phoneNeedsInput: boolean;
  phoneFinishedMode: PhoneFinishedMode;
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

/** The "Phone alerts" tap: asks for permission (only here) and registers the APNs token. */
export async function enablePhoneAlerts(
  request: PushRequest,
  preferences: PhoneAlertPreferences,
  hostId: string,
): Promise<PhoneAlertState> {
  if (!isMobileCompanion()) return "unsupported";
  let registration: NativePushRegistration | null;
  try {
    registration = await requestNativePushPermission();
  } catch {
    return "error";
  }
  if (!registration?.token) return "error";
  try {
    // `sandbox` must match the environment the token was minted for: a development build's
    // token only exists on the APNs sandbox, and posting it to production answers
    // `BadDeviceToken`, which the gateway treats as dead and drops.
    const res = await request(
      "/api/v1/push/apns",
      jsonPost({ token: registration.token, sandbox: registration.sandbox, ...preferences }),
    );
    if (!res.ok) return "error";
    localStorage.setItem(remotePhoneAlertsStorageKey(hostId), "1");
    return "enabled";
  } catch {
    return "error";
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
