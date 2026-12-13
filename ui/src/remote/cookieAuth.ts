/**
 * Loopback cookie-session client mode (IS-21).
 *
 * A browser opened from the desktop on `127.0.0.1` / `[::1]` holds no bearer token: the gateway
 * issued an `HttpOnly` session cookie and a readable double-submit CSRF value
 * (`src-tauri/src/remote/web_login.rs`). Every transport boundary takes a `RemoteAuthCredential`,
 * so a request either carries `Authorization: Bearer` (paired device / account tunnel) or rides
 * the same-origin cookie with `X-Ferryx-Csrf` on state-changing methods - never both.
 *
 * The cookie session lives in memory only: it is never written to localStorage or
 * sessionStorage, and a `401` clears it so the shell returns to the sign-in page.
 */

export type RemoteAuthCredential =
  | { readonly mode: "bearer"; readonly token: string }
  | { readonly mode: "cookie"; readonly deviceId: string; readonly csrfToken: string };

/** Mirrors `CSRF_HEADER` in `src-tauri/src/remote/web_login.rs` (header names are case-insensitive). */
export const CSRF_HEADER = "X-Ferryx-Csrf";
/** Mirrors `WEB_LOGIN_SESSION_PATH` in `src-tauri/src/remote/web_login.rs`. */
export const WEB_LOGIN_SESSION_PATH = "/api/v1/web-login/session";

/** The answer of `GET /api/v1/web-login/session` for a valid loopback cookie. */
export interface CookieSession {
  readonly mode: "cookie";
  readonly deviceId: string;
  readonly csrfToken: string;
  readonly expiresAtMs: number;
}

/** Typed refusal for a request made with a cookie-session stand-in after the session ended. */
export class CookieSessionExpiredError extends Error {
  readonly code = "UNAUTHORIZED";
  readonly status = 401;
  constructor() {
    super("The browser session ended. Sign in again from Ferryx on this computer.");
    this.name = "CookieSessionExpiredError";
  }
}

const STATE_CHANGING_METHODS = new Set(["POST", "PUT", "PATCH", "DELETE"]);
const DEVICE_ID_PATTERN = /^[A-Za-z0-9._:-]{1,128}$/;
const CSRF_TOKEN_PATTERN = /^[A-Za-z0-9_-]{16,256}$/;
/**
 * Prefix of the in-memory stand-in the shell keys its requests by while a cookie session is
 * active. It is never sent: every transport boundary resolves it to the cookie credential and
 * strips the `Authorization` header that names it.
 */
const COOKIE_SESSION_LABEL_PREFIX = "ferryx-cookie-session:";

export function isLoopbackHostname(hostname: string): boolean {
  return hostname === "127.0.0.1" || hostname === "::1" || hostname === "[::1]";
}

/** The page's hostname; empty outside a browser. */
export function currentPageHostname(): string {
  return typeof window === "undefined" ? "" : window.location.hostname;
}

export function isStateChangingMethod(method: string | undefined): boolean {
  return STATE_CHANGING_METHODS.has((method ?? "GET").toUpperCase());
}

/** Parses the session answer; anything that is not an authenticated cookie session is `null`. */
export function parseCookieSession(raw: unknown): CookieSession | null {
  if (!raw || typeof raw !== "object" || Array.isArray(raw)) return null;
  const body = raw as Record<string, unknown>;
  if (body.authenticated !== true || body.mode !== "cookie") return null;
  const { deviceId, csrfToken, expiresAtMs } = body;
  if (typeof deviceId !== "string" || !DEVICE_ID_PATTERN.test(deviceId)) return null;
  if (typeof csrfToken !== "string" || !CSRF_TOKEN_PATTERN.test(csrfToken)) return null;
  if (typeof expiresAtMs !== "number" || !Number.isFinite(expiresAtMs) || expiresAtMs <= 0) return null;
  return { mode: "cookie", deviceId, csrfToken, expiresAtMs };
}

/**
 * The one boot probe: `GET /api/v1/web-login/session` with the same-origin cookie. Any failure
 * (no cookie, network error, malformed answer) is `null`, and the caller shows sign-in.
 */
export async function probeCookieSession(
  fetchImpl: typeof fetch = (input, init) => fetch(input, init),
  signal?: AbortSignal,
): Promise<CookieSession | null> {
  let response: Response;
  try {
    response = await fetchImpl(WEB_LOGIN_SESSION_PATH, {
      method: "GET",
      credentials: "same-origin",
      cache: "no-store",
      headers: { Accept: "application/json" },
      signal,
    });
  } catch {
    return null;
  }
  if (response.status !== 200) return null;
  try {
    return parseCookieSession(await response.json());
  } catch {
    return null;
  }
}

export function shouldProbeCookieSession(input: {
  readonly hostname: string;
  readonly pageIsRelay: boolean;
  readonly hasStoredDeviceToken: boolean;
  readonly hasStoredAccountToken: boolean;
}): boolean {
  return !input.pageIsRelay && !input.hasStoredDeviceToken && !input.hasStoredAccountToken
    && isLoopbackHostname(input.hostname);
}

let activeSession: CookieSession | null = null;
const expiryListeners = new Set<() => void>();

/** Installs (or with `null` clears) the in-memory cookie session. Never persisted. */
export function setActiveCookieSession(session: CookieSession | null): void {
  activeSession = session;
}

export function activeCookieSession(): CookieSession | null {
  return activeSession;
}

export function cookieSessionLabel(session: Pick<CookieSession, "deviceId">): string {
  return `${COOKIE_SESSION_LABEL_PREFIX}${session.deviceId}`;
}

export function isCookieSessionLabel(token: string | null | undefined): boolean {
  return typeof token === "string" && token.startsWith(COOKIE_SESSION_LABEL_PREFIX);
}

/** Subscribe to the end of the cookie session (a `401`); returns the unsubscribe function. */
export function onCookieSessionExpired(listener: () => void): () => void {
  expiryListeners.add(listener);
  return () => {
    expiryListeners.delete(listener);
  };
}

/** Ends the in-memory cookie session and tells every listener once. */
export function expireCookieSession(): void {
  if (activeSession === null) return;
  activeSession = null;
  for (const listener of [...expiryListeners]) listener();
}

/** A `401` answered to a cookie-authenticated request means expiry or an HMAC key rotation. */
export function noteCookieSessionResponse(credential: RemoteAuthCredential, status: number): void {
  if (credential.mode === "cookie" && status === 401) expireCookieSession();
}

/**
 * The credential a token string stands for: the active cookie session for its stand-in label,
 * otherwise a bearer. A label whose session already ended throws `CookieSessionExpiredError`.
 */
export function resolveCredential(token: string | RemoteAuthCredential): RemoteAuthCredential {
  if (typeof token !== "string") return token;
  if (!isCookieSessionLabel(token)) return { mode: "bearer", token };
  const session = activeSession;
  if (session === null || cookieSessionLabel(session) !== token) throw new CookieSessionExpiredError();
  return { mode: "cookie", deviceId: session.deviceId, csrfToken: session.csrfToken };
}

export function credentialOrNull(token: string | null | undefined): RemoteAuthCredential | null {
  if (!token) return null;
  try {
    return resolveCredential(token);
  } catch {
    return null;
  }
}

function headerEntries(headers: HeadersInit | undefined): Array<[string, string]> {
  if (!headers) return [];
  if (headers instanceof Headers || Array.isArray(headers)) {
    const out: Array<[string, string]> = [];
    new Headers(headers).forEach((value, key) => out.push([key, value]));
    return out;
  }
  return Object.entries(headers).map(([key, value]) => [key, String(value)]);
}

export function bearerFromHeaders(headers: HeadersInit | undefined): string | null {
  for (const [key, value] of headerEntries(headers)) {
    if (key.toLowerCase() !== "authorization") continue;
    const match = /^Bearer (.+)$/.exec(value.trim());
    return match ? match[1] : null;
  }
  return null;
}

/**
 * The request `init` authorized by `credential`. A bearer sets `Authorization`; a cookie removes
 * any `Authorization`, sends the same-origin cookie, and adds `X-Ferryx-Csrf` on POST/PUT/PATCH/
 * DELETE. Headers come back as a plain record so callers and seams can read them directly.
 */
export function authorizeRequestInit(credential: RemoteAuthCredential, init: RequestInit = {}): RequestInit {
  const headers: Record<string, string> = {};
  for (const [key, value] of headerEntries(init.headers)) {
    const lower = key.toLowerCase();
    if (lower === "authorization" || lower === CSRF_HEADER.toLowerCase()) continue;
    headers[key] = value;
  }
  if (credential.mode === "bearer") {
    headers.Authorization = `Bearer ${credential.token}`;
    return { ...init, headers };
  }
  if (isStateChangingMethod(init.method)) headers[CSRF_HEADER] = credential.csrfToken;
  return { ...init, headers, credentials: "same-origin" };
}

/**
 * The cookie credential a request built by the shell stands for: its `Authorization` header names
 * the cookie-session label. `null` for any other request, which then travels unchanged.
 */
export function cookieCredentialForHeaders(headers: HeadersInit | undefined): RemoteAuthCredential | null {
  const bearer = bearerFromHeaders(headers);
  if (bearer === null || !isCookieSessionLabel(bearer)) return null;
  return resolveCredential(bearer);
}
