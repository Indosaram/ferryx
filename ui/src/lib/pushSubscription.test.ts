import { afterEach, describe, expect, it, vi } from "vitest";

/**
 * The native iOS shell cannot be produced by `isMobileCompanion`'s build-time flag inside a
 * test, so the runtime module and the Tauri bridge are both replaced. `vi.hoisted` is required
 * because `vi.mock` factories are lifted above the imports they replace.
 */
const nativeShellState = vi.hoisted(() => ({
  mobile: false,
  permission: (async () => null) as () => Promise<unknown>,
  ensureSealKey: vi.fn(async (_grant: string): Promise<unknown> => "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8"),
  resetSeqLedger: vi.fn(async (_grant: string): Promise<void> => undefined),
}));

vi.mock("./clientRuntime", () => ({
  isMobileCompanion: () => nativeShellState.mobile,
  isIosCompanion: () => nativeShellState.mobile,
  isDesktopShell: (hasTauri: boolean) => hasTauri && !nativeShellState.mobile,
}));

vi.mock("@tauri-apps/api/core", () => ({
  invoke: (command: string, args?: Record<string, unknown>) => {
    if (command === "request_push_permission") {
      return nativeShellState.permission();
    }
    if (command === "cmd_mobile_ensure_push_seal_key") {
      return nativeShellState.ensureSealKey(String(args?.grant ?? ""));
    }
    if (command === "cmd_mobile_reset_push_seq_ledger") {
      return nativeShellState.resetSeqLedger(String(args?.grant ?? ""));
    }
    return Promise.reject(new Error(`unexpected command ${command}`));
  },
  isTauri: () => true,
}));

import {
  disablePhoneAlerts,
  enablePhoneAlerts,
  readPhoneAlertState,
  remotePushGrantStorageKey,
  resetMobilePushSeqLedger,
  updatePhoneAlertPreferences,
  type PhoneAlertPreferences,
} from "./pushSubscription";
import wireVectors from "../../../contracts/notification-wire-vectors.json";

afterEach(() => {
  vi.unstubAllGlobals();
  localStorage.clear();
  nativeShellState.mobile = false;
  nativeShellState.permission = async () => null;
  nativeShellState.ensureSealKey.mockReset();
  nativeShellState.ensureSealKey.mockImplementation(async () => wireVectors.sealedPush.masterKeyB64url);
  nativeShellState.resetSeqLedger.mockReset();
  nativeShellState.resetSeqLedger.mockResolvedValue(undefined);
});

describe("pushSubscription on the native iOS shell", () => {
  function nativeShell(permission: () => Promise<unknown>, requests: string[]) {
    nativeShellState.mobile = true;
    nativeShellState.permission = permission;
    const request = vi.fn(async (path: string) => {
      requests.push(path);
      return new Response(null, { status: 204 });
    });
    return request;
  }

  it("registers an APNs token instead of a Web Push subscription", async () => {
    const requests: string[] = [];
    const request = nativeShell(async () => ({ token: "ab".repeat(32), sandbox: true }), requests);

    await expect(
      enablePhoneAlerts(request as never, { phoneNeedsInput: true, phoneFinishedMode: "longTurns" }, "host-a"),
    ).resolves.toBe("enabled");

    expect(requests).toEqual(["/api/v1/push/apns"]);
    const sent = JSON.parse(
      String((request as unknown as { mock: { calls: [string, RequestInit][] } }).mock.calls[0][1].body),
    );
    expect(sent).toMatchObject({
      token: "ab".repeat(32),
      // The sandbox flag must travel with the token, or a development build is sent to
      // production and APNs answers BadDeviceToken.
      sandbox: true,
      phoneNeedsInput: true,
      phoneFinishedMode: "longTurns",
    });
  });

  it("reports an error when the native shell returns no token", async () => {
    const requests: string[] = [];
    const request = nativeShell(async () => null, requests);

    await expect(
      enablePhoneAlerts(request as never, { phoneNeedsInput: true, phoneFinishedMode: "off" }, "host-a"),
    ).resolves.toBe("error");
    expect(requests).toEqual([]);
  });

  it("reports an error when the permission prompt is refused", async () => {
    const requests: string[] = [];
    const request = nativeShell(async () => {
      throw new Error("notifications were not allowed");
    }, requests);

    await expect(
      enablePhoneAlerts(request as never, { phoneNeedsInput: true, phoneFinishedMode: "off" }, "host-a"),
    ).resolves.toBe("error");
    expect(requests).toEqual([]);
  });

  it("removes the APNs token when the owner turns alerts off", async () => {
    // The iOS shell has no local subscription to unsubscribe, so the token row on the gateway is
    // the only thing that can stop the alerts; skipping it left the phone alerting after opt-out.
    const requests: string[] = [];
    const request = nativeShell(async () => ({ token: "ab".repeat(32), sandbox: true }), requests);

    await expect(disablePhoneAlerts(request as never, "host-a")).resolves.toBe("disabled");
    expect(requests).toEqual(["/api/v1/push/apns/unsubscribe"]);
  });

  it("remembers the opt-in per host until it is turned off", async () => {
    const request = nativeShell(async () => ({ token: "ab".repeat(32), sandbox: true }), []);

    await enablePhoneAlerts(request as never, { phoneNeedsInput: true, phoneFinishedMode: "off" }, "host-a");
    await expect(readPhoneAlertState("host-a")).resolves.toBe("enabled");
    await expect(readPhoneAlertState("host-b")).resolves.toBe("disabled");

    await disablePhoneAlerts(request as never, "host-a");
    await expect(readPhoneAlertState("host-a")).resolves.toBe("disabled");
  });

  it("keeps reporting the outage when the gateway refuses the APNs removal", async () => {
    nativeShellState.mobile = true;
    const request = vi.fn(async () => new Response(null, { status: 500 }));
    await expect(disablePhoneAlerts(request as never, "host-a")).resolves.toBe("error");
    expect(request).toHaveBeenCalledWith("/api/v1/push/apns/unsubscribe", expect.objectContaining({ method: "POST" }));
  });

  it("provisions the per-grant E2EE seal key when /api/v1/push/apns returns a grant", async () => {
    nativeShellState.mobile = true;
    nativeShellState.permission = async () => ({ token: "ab".repeat(32), sandbox: false });
    const calls: Array<{ path: string; body: unknown }> = [];
    const request = vi.fn(async (path: string, init?: RequestInit) => {
      calls.push({ path, body: init?.body ? JSON.parse(String(init.body)) : null });
      if (path === "/api/v1/push/apns") {
        return new Response(JSON.stringify({ ok: true, grant: "dev-grant-01" }), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        });
      }
      return new Response(JSON.stringify({ ok: true, grant: "dev-grant-01" }), {
        status: 200,
        headers: { "Content-Type": "application/json" },
      });
    });

    await expect(
      enablePhoneAlerts(
        request as never,
        {
          phoneNeedsInput: true,
          phoneFinishedMode: "longTurns",
          phoneErrorEnabled: true,
          phoneLoudness: wireVectors.notificationSettings.phoneLoudness as PhoneAlertPreferences["phoneLoudness"],
        },
        "host-a",
      ),
    ).resolves.toBe("enabled");

    expect(nativeShellState.ensureSealKey).toHaveBeenCalledWith("dev-grant-01");
    expect(nativeShellState.resetSeqLedger).toHaveBeenCalledWith("dev-grant-01");
    expect(calls.map((c) => c.path)).toEqual(["/api/v1/push/apns", "/api/v1/push/seal-key"]);
    expect(calls[1].body).toEqual({ sealKeyB64: wireVectors.sealedPush.masterKeyB64url });
    expect(localStorage.getItem(remotePushGrantStorageKey("host-a"))).toBe("dev-grant-01");
    await expect(readPhoneAlertState("host-a")).resolves.toBe("enabled");
  });

  it("rolls back APNs registration and does not remember opt-in when seal-key upload fails", async () => {
    nativeShellState.mobile = true;
    nativeShellState.permission = async () => ({ token: "ab".repeat(32), sandbox: true });
    const paths: string[] = [];
    const request = vi.fn(async (path: string) => {
      paths.push(path);
      if (path === "/api/v1/push/apns") {
        return new Response(JSON.stringify({ ok: true, grant: "dev-grant-01" }), { status: 200 });
      }
      if (path === "/api/v1/push/seal-key") {
        return new Response(null, { status: 500 });
      }
      return new Response(null, { status: 204 });
    });

    await expect(
      enablePhoneAlerts(request as never, { phoneNeedsInput: true, phoneFinishedMode: "longTurns" }, "host-a"),
    ).resolves.toBe("error");
    expect(paths).toEqual(["/api/v1/push/apns", "/api/v1/push/seal-key", "/api/v1/push/apns/unsubscribe"]);
    expect(localStorage.getItem(remotePushGrantStorageKey("host-a"))).toBeNull();
    await expect(readPhoneAlertState("host-a")).resolves.toBe("disabled");
  });

  it("rolls back APNs registration when ensureMobilePushSealKey returns null or throws", async () => {
    nativeShellState.mobile = true;
    nativeShellState.permission = async () => ({ token: "ab".repeat(32), sandbox: true });
    nativeShellState.ensureSealKey.mockResolvedValueOnce(null);
    const paths: string[] = [];
    const request = vi.fn(async (path: string) => {
      paths.push(path);
      if (path === "/api/v1/push/apns") {
        return new Response(JSON.stringify({ ok: true, grant: "dev-grant-01" }), { status: 200 });
      }
      return new Response(null, { status: 204 });
    });

    await expect(
      enablePhoneAlerts(request as never, { phoneNeedsInput: true, phoneFinishedMode: "longTurns" }, "host-a"),
    ).resolves.toBe("error");
    expect(paths).toEqual(["/api/v1/push/apns", "/api/v1/push/apns/unsubscribe"]);
    await expect(readPhoneAlertState("host-a")).resolves.toBe("disabled");

    paths.length = 0;
    nativeShellState.ensureSealKey.mockRejectedValueOnce(new Error("keychain locked"));
    await expect(
      enablePhoneAlerts(request as never, { phoneNeedsInput: true, phoneFinishedMode: "longTurns" }, "host-a"),
    ).resolves.toBe("error");
    expect(paths).toEqual(["/api/v1/push/apns", "/api/v1/push/apns/unsubscribe"]);
    await expect(readPhoneAlertState("host-a")).resolves.toBe("disabled");
  });

  it("sends sealKeyB64 atomically in /api/v1/push/apns on re-enable when grant is already cached", async () => {
    nativeShellState.mobile = true;
    nativeShellState.permission = async () => ({ token: "ab".repeat(32), sandbox: false });
    const calls: Array<{ path: string; body: unknown }> = [];
    const request = vi.fn(async (path: string, init?: RequestInit) => {
      calls.push({ path, body: init?.body ? JSON.parse(String(init.body)) : null });
      if (path === "/api/v1/push/apns" || path === "/api/v1/push/seal-key") {
        return new Response(JSON.stringify({ ok: true, grant: "dev-grant-01" }), { status: 200 });
      }
      return new Response(null, { status: 204 });
    });

    // First enable learns and caches the grant and resets the replay ledger.
    await expect(
      enablePhoneAlerts(request as never, { phoneNeedsInput: true, phoneFinishedMode: "longTurns" }, "host-a"),
    ).resolves.toBe("enabled");
    expect(nativeShellState.resetSeqLedger).toHaveBeenCalledTimes(1);

    await expect(disablePhoneAlerts(request as never, "host-a")).resolves.toBe("disabled");
    calls.length = 0;
    nativeShellState.ensureSealKey.mockClear();
    nativeShellState.resetSeqLedger.mockClear();

    // Re-enable uses cached grant to prefetch key and send sealKeyB64 atomically in /api/v1/push/apns.
    await expect(
      enablePhoneAlerts(request as never, { phoneNeedsInput: true, phoneFinishedMode: "longTurns" }, "host-a"),
    ).resolves.toBe("enabled");
    expect(nativeShellState.ensureSealKey).toHaveBeenCalledWith("dev-grant-01");
    expect(calls).toHaveLength(1);
    expect(calls[0]).toEqual({
      path: "/api/v1/push/apns",
      body: expect.objectContaining({
        token: "ab".repeat(32),
        sandbox: false,
        sealKeyB64: wireVectors.sealedPush.masterKeyB64url,
      }),
    });
    expect(nativeShellState.resetSeqLedger).not.toHaveBeenCalled();
  });

  it("rotates seal key and resets seq ledger when returned grant differs from cached grant", async () => {
    nativeShellState.mobile = true;
    nativeShellState.permission = async () => ({ token: "ab".repeat(32), sandbox: false });
    localStorage.setItem(remotePushGrantStorageKey("host-a"), "old-grant-01");
    nativeShellState.ensureSealKey.mockImplementation(async (grant: string) =>
      grant === "new-grant-02" ? "new-seal-key-b64" : wireVectors.sealedPush.masterKeyB64url,
    );

    const calls: Array<{ path: string; body: unknown }> = [];
    const request = vi.fn(async (path: string, init?: RequestInit) => {
      calls.push({ path, body: init?.body ? JSON.parse(String(init.body)) : null });
      return new Response(JSON.stringify({ ok: true, grant: "new-grant-02" }), { status: 200 });
    });

    await expect(
      enablePhoneAlerts(request as never, { phoneNeedsInput: true, phoneFinishedMode: "longTurns" }, "host-a"),
    ).resolves.toBe("enabled");

    expect(calls.map((c) => c.path)).toEqual(["/api/v1/push/apns", "/api/v1/push/seal-key"]);
    expect(calls[1].body).toEqual({ sealKeyB64: "new-seal-key-b64" });
    expect(nativeShellState.resetSeqLedger).toHaveBeenCalledWith("new-grant-02");
    // The ledger is reset before the gateway takes the new key and restarts its sequence.
    expect(nativeShellState.resetSeqLedger.mock.invocationCallOrder[0]).toBeLessThan(
      request.mock.invocationCallOrder[1],
    );
    expect(localStorage.getItem(remotePushGrantStorageKey("host-a"))).toBe("new-grant-02");
  });

  it("resetMobilePushSeqLedger invokes cmd_mobile_reset_push_seq_ledger in the mobile Tauri runtime", async () => {
    await resetMobilePushSeqLedger("dev-grant-01");
    expect(nativeShellState.resetSeqLedger).not.toHaveBeenCalled();

    nativeShellState.mobile = true;
    await resetMobilePushSeqLedger("  dev-grant-01  ");
    expect(nativeShellState.resetSeqLedger).toHaveBeenCalledWith("dev-grant-01");

    nativeShellState.resetSeqLedger.mockRejectedValueOnce(new Error("ledger locked"));
    await expect(resetMobilePushSeqLedger("dev-grant-01")).rejects.toThrow("ledger locked");
  });
});

describe("why phone alerts could not be turned on", () => {
  const prefs = { phoneNeedsInput: true, phoneFinishedMode: "off" } as const;

  it("names the native error", async () => {
    nativeShellState.mobile = true;
    nativeShellState.permission = async () => { throw new Error("notifications were not allowed"); };
    const onFailure = vi.fn();
    await expect(enablePhoneAlerts(vi.fn(), prefs, "host-a", onFailure)).resolves.toBe("error");
    expect(onFailure).toHaveBeenCalledWith("notifications were not allowed");
  });

  it("names the computer's refusal", async () => {
    nativeShellState.mobile = true;
    nativeShellState.permission = async () => ({ token: "a".repeat(64), sandbox: false });
    const onFailure = vi.fn();
    const request = vi.fn(async () => new Response("", { status: 403 }));
    await expect(enablePhoneAlerts(request, prefs, "host-a", onFailure)).resolves.toBe("error");
    expect(onFailure).toHaveBeenCalledWith("the computer answered HTTP 403");
  });
});

describe("phone alerts outside the native shell and preferences", () => {
  it("reports unsupported outside the mobile companion without touching Web Push", async () => {
    await expect(readPhoneAlertState("host-a")).resolves.toBe("unsupported");
    await expect(
      enablePhoneAlerts(vi.fn(), { phoneNeedsInput: true, phoneFinishedMode: "longTurns" }, "host-a"),
    ).resolves.toBe("unsupported");
    await expect(disablePhoneAlerts(vi.fn(), "host-a")).resolves.toBe("unsupported");
  });

  it("posts preference changes including phoneErrorEnabled and phoneLoudness matching wire vectors", async () => {
    const request = vi.fn(async () => new Response(null, { status: 204 }));
    const prefs: PhoneAlertPreferences = {
      phoneNeedsInput: wireVectors.notificationSettings.phoneNeedsInput,
      phoneFinishedMode: wireVectors.notificationSettings.phoneFinishedMode as PhoneAlertPreferences["phoneFinishedMode"],
      phoneErrorEnabled: wireVectors.notificationSettings.phoneErrorEnabled,
      phoneLoudness: wireVectors.notificationSettings.phoneLoudness as PhoneAlertPreferences["phoneLoudness"],
    };
    await expect(updatePhoneAlertPreferences(request, prefs)).resolves.toBe(true);
    expect(request).toHaveBeenCalledWith("/api/v1/push/preferences", expect.objectContaining({
      method: "POST",
      body: JSON.stringify(prefs),
    }));
  });
});
