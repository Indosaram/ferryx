import { afterEach, describe, expect, it, vi } from "vitest";
import {
  activeCookieSession,
  authorizeRequestInit,
  cookieCredentialForHeaders,
  CookieSessionExpiredError,
  cookieSessionLabel,
  credentialOrNull,
  CSRF_HEADER,
  expireCookieSession,
  isLoopbackHostname,
  noteCookieSessionResponse,
  onCookieSessionExpired,
  parseCookieSession,
  probeCookieSession,
  resolveCredential,
  setActiveCookieSession,
  shouldProbeCookieSession,
  WEB_LOGIN_SESSION_PATH,
  type CookieSession,
} from "./cookieAuth";

const SESSION: CookieSession = {
  mode: "cookie",
  deviceId: "web-device-1",
  csrfToken: "csrf-token-abcdefghijklmnop",
  expiresAtMs: 1_900_000_000_000,
};

function answer(status: number, body: unknown): Response {
  return { status, ok: status >= 200 && status < 300, json: async () => body } as unknown as Response;
}

afterEach(() => {
  setActiveCookieSession(null);
});

describe("cookie session boot decision", () => {
  it("probes only on a loopback, non-relay page with no stored token", () => {
    const base = { pageIsRelay: false, hasStoredDeviceToken: false, hasStoredAccountToken: false };
    expect(shouldProbeCookieSession({ ...base, hostname: "127.0.0.1" })).toBe(true);
    expect(shouldProbeCookieSession({ ...base, hostname: "::1" })).toBe(true);
    expect(shouldProbeCookieSession({ ...base, hostname: "localhost" })).toBe(false);
    expect(shouldProbeCookieSession({ ...base, hostname: "192.168.1.20" })).toBe(false);
    expect(shouldProbeCookieSession({ ...base, hostname: "127.0.0.1", pageIsRelay: true })).toBe(false);
    expect(shouldProbeCookieSession({ ...base, hostname: "127.0.0.1", hasStoredDeviceToken: true })).toBe(false);
    expect(shouldProbeCookieSession({ ...base, hostname: "127.0.0.1", hasStoredAccountToken: true })).toBe(false);
  });

  it("treats only the IPv4 and IPv6 loopback literals as loopback", () => {
    expect(isLoopbackHostname("127.0.0.1")).toBe(true);
    expect(isLoopbackHostname("[::1]")).toBe(true);
    expect(isLoopbackHostname("127.0.0.2")).toBe(false);
  });
});

describe("cookie session probe", () => {
  it("reads the session same-origin and uncached, and parses an authenticated cookie answer", async () => {
    const fetchImpl = vi.fn<typeof fetch>(async () => answer(200, { authenticated: true, ...SESSION }));
    await expect(probeCookieSession(fetchImpl)).resolves.toEqual(SESSION);
    const [path, init] = fetchImpl.mock.calls[0];
    expect(path).toBe(WEB_LOGIN_SESSION_PATH);
    expect(init).toMatchObject({ method: "GET", credentials: "same-origin", cache: "no-store" });
  });

  it("answers null for a 401, a network failure, or a malformed body", async () => {
    await expect(probeCookieSession(async () => answer(401, {}))).resolves.toBeNull();
    await expect(probeCookieSession(async () => { throw new TypeError("offline"); })).resolves.toBeNull();
    await expect(probeCookieSession(async () => answer(200, { authenticated: true, mode: "bearer" }))).resolves.toBeNull();
  });

  it("rejects a session whose CSRF token or device id is not well formed", () => {
    expect(parseCookieSession({ authenticated: true, ...SESSION, csrfToken: "short" })).toBeNull();
    expect(parseCookieSession({ authenticated: true, ...SESSION, deviceId: "../evil" })).toBeNull();
    expect(parseCookieSession({ authenticated: false, ...SESSION })).toBeNull();
  });
});

describe("request authorization", () => {
  it("adds the CSRF header to a cookie mutation, sends the same-origin cookie and strips any bearer", () => {
    const init = authorizeRequestInit(
      { mode: "cookie", deviceId: SESSION.deviceId, csrfToken: SESSION.csrfToken },
      { method: "POST", headers: { Authorization: "Bearer leaked", "Content-Type": "application/json" } },
    );
    expect(init.credentials).toBe("same-origin");
    expect(init.headers).toEqual({ "Content-Type": "application/json", [CSRF_HEADER]: SESSION.csrfToken });
  });

  it("sends no CSRF header on a cookie read", () => {
    const init = authorizeRequestInit({ mode: "cookie", deviceId: SESSION.deviceId, csrfToken: SESSION.csrfToken }, { method: "GET" });
    expect(init.headers).toEqual({});
  });

  it("sets the bearer and drops a stray CSRF header in bearer mode", () => {
    const init = authorizeRequestInit({ mode: "bearer", token: "tok" }, { method: "DELETE", headers: [[CSRF_HEADER, "x"]] });
    expect(init.headers).toEqual({ Authorization: "Bearer tok" });
    expect(init.credentials).toBeUndefined();
  });
});

describe("cookie session label", () => {
  it("resolves the label to the active cookie credential and never to a bearer", () => {
    setActiveCookieSession(SESSION);
    const label = cookieSessionLabel(SESSION);
    expect(resolveCredential(label)).toEqual({ mode: "cookie", deviceId: SESSION.deviceId, csrfToken: SESSION.csrfToken });
    expect(cookieCredentialForHeaders({ Authorization: `Bearer ${label}` })).toMatchObject({ mode: "cookie" });
    expect(cookieCredentialForHeaders({ Authorization: "Bearer device-token" })).toBeNull();
    expect(resolveCredential("device-token")).toEqual({ mode: "bearer", token: "device-token" });
  });

  it("a label whose session ended throws, and credentialOrNull answers null", () => {
    const label = cookieSessionLabel(SESSION);
    expect(() => resolveCredential(label)).toThrow(CookieSessionExpiredError);
    expect(credentialOrNull(label)).toBeNull();
    expect(credentialOrNull(null)).toBeNull();
  });

  it("a 401 to a cookie request ends the session once and tells every listener", () => {
    setActiveCookieSession(SESSION);
    const listener = vi.fn();
    const unsubscribe = onCookieSessionExpired(listener);
    noteCookieSessionResponse({ mode: "bearer", token: "tok" }, 401);
    expect(activeCookieSession()).toEqual(SESSION);
    noteCookieSessionResponse({ mode: "cookie", deviceId: SESSION.deviceId, csrfToken: SESSION.csrfToken }, 403);
    expect(activeCookieSession()).toEqual(SESSION);
    noteCookieSessionResponse({ mode: "cookie", deviceId: SESSION.deviceId, csrfToken: SESSION.csrfToken }, 401);
    expireCookieSession();
    expect(activeCookieSession()).toBeNull();
    expect(listener).toHaveBeenCalledTimes(1);
    unsubscribe();
  });
});
