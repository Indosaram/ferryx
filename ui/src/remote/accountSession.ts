import { sha256 } from "@noble/hashes/sha2.js";
import { safeRandomUUID } from "../lib/uuid";
import {
  buildAttachSocketUrl,
  getOrCreateAttachKey,
  type AttachKeyPair,
} from "./accountAttach";
import {
  createTunnelTransport,
  openAccountTunnel,
  TunnelError,
  type FetchLikeInit,
  type TunnelTransport,
  type TunnelWebSocket,
} from "./attachTunnel";
import { openTunnelMux } from "./tunnelMux";
import {
  DirectPathError,
  negotiateWebRtcCarrier,
  tunnelOfferSignal,
  webRtcAvailable,
  type CreatePeerConnection,
} from "./webrtcCarrier";
import {
  createDirectUpgradeController,
  DIRECT_RELAY_STANDBY_MS,
  isDirectPathEnabled,
  parseDirectWebRtcCapabilities,
  type DirectLink,
  type DirectRouteStats,
  type DirectUpgradeController,
} from "../lib/directPathUpgrade";
import { getMigratedItem, getOrCreateInstallationId } from "../lib/storageKeys";
import { suggestDeviceName } from "./deviceIdentity";
import { HOST_UNKNOWN, isHostUnknownError } from "../lib/userFacingError";
import {
  clearRemoteAuthToken,
  getRemoteAuthToken,
  setRemoteAuthToken,
} from "../lib/remoteClient";
import { DEFAULT_RELAY_ORIGIN } from "../lib/pairedHostInventory";
import {
  accountHomeRelayRoute,
  dialRelay,
  homeRelayOf,
  normalizeAccountOrigin,
  type HomeRelayFields,
} from "../lib/homeRelay";
import type { AccountProjectEntry } from "../lib/accountProjectIdentity";

export { homeRelayOf, normalizeAccountOrigin, type HomeRelayFields };

export const ACCOUNT_TOKEN_HOST_ID = "account";

export class AccountSessionError extends Error {
  readonly code: string;
  readonly status?: number;
  readonly details?: unknown;

  constructor(code: string, message: string, status?: number, details?: unknown) {
    super(message);
    this.name = "AccountSessionError";
    this.code = code;
    this.status = status;
    this.details = details;
  }
}

/**
 * Structured plan-limit contract shared with the account service. Callers branch
 * on these codes only; error message text is never pattern-matched.
 */
export const PLAN_LIMIT_REACHED = "PLAN_LIMIT_REACHED";
export const REMOTE_SUSPENDED = "REMOTE_SUSPENDED";
/** Exact WebSocket close reason the relay sends when it stops a suspended account. */
export const REMOTE_SUSPENDED_CLOSE_REASON = "REMOTE_SUSPENDED";

export type PlanLimitCode = typeof PLAN_LIMIT_REACHED | typeof REMOTE_SUSPENDED;

/** Displayable limit state; every field besides `code` is optional and only ever
 *  filled from server-provided structure (or the stored entitlement fallback). */
export interface PlanLimitState {
  readonly code: PlanLimitCode;
  readonly plan?: string;
  readonly status?: string;
  readonly limit?: number;
  readonly used?: number;
  readonly graceEndsAt?: number;
  readonly stoppedAt?: number;
}

/** Last entitlement values seen for an account, reused when a WS close carries
 *  only the REMOTE_SUSPENDED reason and no details. */
export interface AccountEntitlementSnapshot {
  readonly plan?: string;
  readonly status?: string;
  readonly graceEndsAt?: number;
  readonly stoppedAt?: number;
}

export const ACCOUNT_ENTITLEMENT_STORAGE_KEY = "ferryx.account.entitlement";

export interface LoginRequestResponse {
  loginHandle: string;
}

export interface LoginPollResponse {
  status: "pending" | "approved";
  token?: string;
  accountId?: string;
  email?: string;
}

export interface LoginConsumeResponse {
  token: string;
  accountId: string;
  email: string;
}

export interface AccountMachineView extends HomeRelayFields {
  machineRecordId: string;
  machineId: string;
  displayName: string;
  publicKey: string;
  attachPublicKey: string;
  relayOrigin: string;
  platform: string;
  online: boolean;
  enrollmentEpoch: string | number;
  lastSeenAt: number;
}

export interface AccountGrantRequest {
  machineRecordId: string;
  enrollmentEpoch: string;
  deviceLabel: string;
  installationId: string;
  grantScope: "mirror" | "machine";
  attachPublicKey: string;
}

export interface AccountGrantResponse extends HomeRelayFields {
  grantId: string;
  machineId: string;
  relayOrigin: string;
  pairingToken: string;
  machineAttachPublicKey: string;
  grantScope: "mirror" | "machine";
  expiresAt: number;
}

export interface AllocateSessionResponse extends HomeRelayFields {
  sessionId: string;
}

export interface PairExchangeResponse extends HomeRelayFields {
  token: string;
  device: {
    id: string;
    name: string;
    createdAt?: number;
    lastUsedAt?: number;
    accessScope?: string;
    permission?: string;
  };
  machineId: string;
  displayName: string;
}

export interface OpenTunnelParams {
  relayOrigin: string;
  machineId: string;
  enrollmentEpoch: string | number;
  machineAttachPublicKey: string;
  localKeyPair: AttachKeyPair;
  sessionId: string;
  /** Gives up the handshake; an open tunnel is not affected. */
  signal?: AbortSignal;
  /** Called when a WebSocket of the open tunnel is closed because nothing answers any more. */
  onSilent?: () => void;
}

/** Replaces the raw home fields of a canonical answer with the checked pair, or with neither. */
function withHomeRelay<T extends object>(data: T, relayOrigin: string): T & HomeRelayFields {
  const { homeOrigin: _homeOrigin, routeEpoch: _routeEpoch, ...rest } = data as T & HomeRelayFields;
  return { ...rest, ...homeRelayOf(data, relayOrigin) } as T & HomeRelayFields;
}

/** An invalid origin falls back to the default account origin so it never receives a token. */
function cleanOrigin(origin: string): string {
  const trimmed = typeof origin === "string" ? origin.trim() : "";
  const candidate = trimmed || (typeof window !== "undefined" ? window.location.origin : "");
  return normalizeAccountOrigin(candidate) ?? DEFAULT_RELAY_ORIGIN;
}

const ACCOUNT_REQUEST_TIMEOUT_MS = 15_000;
const ERROR_BODY_MAX_CHARS = 200;

async function fetchWithTimeout(
  url: string,
  init: RequestInit = {},
  timeoutMs: number = ACCOUNT_REQUEST_TIMEOUT_MS,
): Promise<Response> {
  const controller = new AbortController();
  let timedOut = false;
  const timer = setTimeout(() => {
    timedOut = true;
    controller.abort();
  }, timeoutMs);
  const callerSignal = init.signal ?? null;
  const onCallerAbort = () => controller.abort();
  if (callerSignal) {
    if (callerSignal.aborted) controller.abort();
    else callerSignal.addEventListener("abort", onCallerAbort, { once: true });
  }
  try {
    return await fetch(url, { ...init, signal: controller.signal });
  } catch (err) {
    if (timedOut) {
      throw new AccountSessionError("REQUEST_TIMEOUT", `Account request timed out after ${timeoutMs}ms`);
    }
    throw err;
  } finally {
    clearTimeout(timer);
    callerSignal?.removeEventListener("abort", onCallerAbort);
  }
}

function truncateBody(text: string): string {
  return text.length > ERROR_BODY_MAX_CHARS ? `${text.slice(0, ERROR_BODY_MAX_CHARS)}...` : text;
}

/** Parses a 2xx JSON body; a non-JSON body is a typed INVALID_RESPONSE, never a raw SyntaxError. */
async function readJson(res: Response, what: string): Promise<unknown> {
  try {
    return await res.json();
  } catch {
    throw new AccountSessionError("INVALID_RESPONSE", `${what} response is not valid JSON`, res.status);
  }
}

/** Parses a 2xx JSON object body; a non-JSON or non-object body is a typed INVALID_RESPONSE. */
async function readJsonObject(res: Response, what: string): Promise<Record<string, unknown>> {
  const data = await readJson(res, what);
  if (!data || typeof data !== "object" || Array.isArray(data)) {
    throw new AccountSessionError("INVALID_RESPONSE", `${what} response is not a JSON object`, res.status);
  }
  return data as Record<string, unknown>;
}

function requireStrings(data: Record<string, unknown>, fields: readonly string[], what: string, status?: number): void {
  for (const field of fields) {
    const value = data[field];
    if (typeof value !== "string" || value.length === 0) {
      throw new AccountSessionError("INVALID_RESPONSE", `${what} response missing ${field}`, status);
    }
  }
}

function errorDetails(data: unknown): unknown {
  return data && typeof data === "object" && "details" in data
    ? (data as { details?: unknown }).details
    : undefined;
}

/**
 * The `{code, message, details}` a refused per-machine request carries. A relay that answers a
 * computer it no longer knows with a plain-text body (`unknown host`) reads as HOST_UNKNOWN.
 */
async function machineRefusal(res: Response): Promise<{ code?: string; message?: string; details?: unknown }> {
  let text = "";
  try {
    text = await res.text();
    const data: unknown = JSON.parse(text);
    const record = data && typeof data === "object" ? data as Record<string, unknown> : {};
    const code = typeof record.code === "string" ? record.code.trim() : "";
    const message = typeof record.message === "string" ? record.message.trim() : "";
    return { ...(code ? { code } : {}), ...(message ? { message } : {}), details: errorDetails(record) };
  } catch {
    return isHostUnknownError({ status: res.status, message: text })
      ? { code: HOST_UNKNOWN, message: "The relay no longer knows this computer." }
      : {};
  }
}

function planText(value: unknown): string | undefined {
  return typeof value === "string" && value.trim().length > 0 ? value.trim() : undefined;
}

/** Largest millisecond value `new Date(ms).toISOString()` can render (ECMA-262 Date range). */
const MAX_DATE_MS = 8.64e15;

function planCount(value: unknown): number | undefined {
  return typeof value === "number" && Number.isSafeInteger(value) && value >= 0 ? value : undefined;
}

function planTimestamp(value: unknown): number | undefined {
  if (typeof value !== "number" || !Number.isSafeInteger(value) || value < 0) return undefined;
  const milliseconds = value * 1000;
  return Number.isFinite(milliseconds) && milliseconds <= MAX_DATE_MS ? value : undefined;
}

function sessionFingerprint(token: string): string {
  let hash = 0x811c9dc5;
  for (let index = 0; index < token.length; index += 1) {
    hash ^= token.charCodeAt(index);
    hash = Math.imul(hash, 0x01000193) >>> 0;
  }
  return hash.toString(16).padStart(8, "0");
}

/** Identity separator for the entitlement snapshot: never a second copy of the token. */
function accountSessionFingerprint(): string | null {
  const token = getRemoteAuthToken(ACCOUNT_TOKEN_HOST_ID);
  return token ? sessionFingerprint(token) : null;
}

function planLimitStateFromParts(code: PlanLimitCode, details: unknown): PlanLimitState {
  const record =
    details && typeof details === "object" ? (details as Record<string, unknown>) : {};
  const plan = planText(record.plan);
  const status = planText(record.status);
  const limit = planCount(record.limit);
  const used = planCount(record.used);
  const graceEndsAt = planTimestamp(record.graceEndsAt);
  const stoppedAt = planTimestamp(record.stoppedAt);
  return {
    code,
    ...(plan !== undefined ? { plan } : {}),
    ...(status !== undefined ? { status } : {}),
    ...(limit !== undefined ? { limit } : {}),
    ...(used !== undefined ? { used } : {}),
    ...(graceEndsAt !== undefined ? { graceEndsAt } : {}),
    ...(stoppedAt !== undefined ? { stoppedAt } : {}),
  };
}

function isPlanLimitCode(code: unknown): code is PlanLimitCode {
  return code === PLAN_LIMIT_REACHED || code === REMOTE_SUSPENDED;
}

/**
 * Maps a structured account error to the displayable plan-limit state.
 * Only the two contract codes match; unrelated codes (for example
 * CONCURRENT_ATTACH_SESSION_LIMIT) stay ordinary errors.
 */
export function planLimitStateFromError(err: unknown): PlanLimitState | null {
  if (!err || typeof err !== "object") return null;
  const code = (err as { code?: unknown }).code;
  if (!isPlanLimitCode(code)) return null;
  return planLimitStateFromParts(code, (err as { details?: unknown }).details);
}

/**
 * Maps a WebSocket close event to the suspended state. The relay closes a
 * suspended account's sessions with the exact reason REMOTE_SUSPENDED and no
 * details, so the state stays detail-free instead of inventing timestamps.
 */
export function planLimitStateFromCloseEvent(event: unknown): PlanLimitState | null {
  if (!event || typeof event !== "object") return null;
  if ((event as { reason?: unknown }).reason !== REMOTE_SUSPENDED_CLOSE_REASON) return null;
  return { code: REMOTE_SUSPENDED };
}

/**
 * Fills a limit state from the last stored entitlement so a close-reason-only
 * suspension can still show the real plan and grace deadline. Values already
 * present on the state always win and missing values stay missing.
 */
export function planLimitStateWithEntitlement(
  state: PlanLimitState,
  snapshot: AccountEntitlementSnapshot | null | undefined,
): PlanLimitState {
  if (!snapshot) return state;
  return {
    code: state.code,
    plan: state.plan ?? snapshot.plan,
    status: state.status ?? snapshot.status,
    limit: state.limit,
    used: state.used,
    graceEndsAt: state.graceEndsAt ?? snapshot.graceEndsAt,
    stoppedAt: state.stoppedAt ?? snapshot.stoppedAt,
  };
}

function accountEntitlementStorageKey(origin: string): string {
  return `${ACCOUNT_ENTITLEMENT_STORAGE_KEY}:${cleanOrigin(origin)}`;
}

export function storeAccountEntitlementSnapshot(
  origin: string,
  snapshot: AccountEntitlementSnapshot,
  storage: Pick<Storage, "setItem"> | null = typeof window !== "undefined" && window.localStorage
    ? window.localStorage
    : null,
): void {
  if (!storage) return;
  const session = accountSessionFingerprint();
  if (!session) return;
  const plan = planText(snapshot.plan);
  const status = planText(snapshot.status);
  const graceEndsAt = planTimestamp(snapshot.graceEndsAt);
  const stoppedAt = planTimestamp(snapshot.stoppedAt);
  const stored = {
    session,
    ...(plan !== undefined ? { plan } : {}),
    ...(status !== undefined ? { status } : {}),
    ...(graceEndsAt !== undefined ? { graceEndsAt } : {}),
    ...(stoppedAt !== undefined ? { stoppedAt } : {}),
  };
  try {
    storage.setItem(accountEntitlementStorageKey(origin), JSON.stringify(stored));
  } catch {
    // Blocked or full storage must never break the connection flow.
  }
}

export function getStoredAccountEntitlementSnapshot(
  origin: string,
  storage: Pick<Storage, "getItem" | "removeItem"> | null = typeof window !== "undefined" && window.localStorage
    ? window.localStorage
    : null,
): AccountEntitlementSnapshot | null {
  if (!storage) return null;
  const key = accountEntitlementStorageKey(origin);
  try {
    const raw = storage.getItem(key);
    if (!raw) return null;
    const parsed: unknown = JSON.parse(raw);
    if (!parsed || typeof parsed !== "object") {
      storage.removeItem(key);
      return null;
    }
    const record = parsed as Record<string, unknown>;
    const session = planText(record.session);
    const current = accountSessionFingerprint();
    if (!session || !current || session !== current) {
      storage.removeItem(key);
      return null;
    }
    const plan = planText(record.plan);
    const status = planText(record.status);
    const graceEndsAt = planTimestamp(record.graceEndsAt);
    const stoppedAt = planTimestamp(record.stoppedAt);
    const snapshot: AccountEntitlementSnapshot = {
      ...(plan !== undefined ? { plan } : {}),
      ...(status !== undefined ? { status } : {}),
      ...(graceEndsAt !== undefined ? { graceEndsAt } : {}),
      ...(stoppedAt !== undefined ? { stoppedAt } : {}),
    };
    return Object.keys(snapshot).length > 0 ? snapshot : null;
  } catch {
    return null;
  }
}

export function clearStoredAccountEntitlementSnapshot(
  origin: string,
  storage: Pick<Storage, "removeItem"> | null = typeof window !== "undefined" && window.localStorage
    ? window.localStorage
    : null,
): void {
  try {
    storage?.removeItem(accountEntitlementStorageKey(origin));
  } catch {
    // Removal failures are not actionable; the stale snapshot only affects display.
  }
}

export function getStoredAccountSessionToken(origin: string = getConfiguredAccountOrigin()): string | null {
  const issuer = typeof window !== "undefined" ? window.localStorage.getItem(ACCOUNT_TOKEN_ORIGIN_KEY) : null;
  if (issuer !== cleanOrigin(origin)) return null;
  return getRemoteAuthToken(ACCOUNT_TOKEN_HOST_ID);
}

export const ACCOUNT_SESSION_CHANGED_EVENT = "ferryx:account-session";
export const ACCOUNT_SESSION_EXPIRED_ORIGIN_KEY = "ferryx.account.sessionExpiredOrigin";

function sessionExpiredStorage(): Storage | null {
  try {
    if (typeof window === "undefined") return null;
    return window.sessionStorage ?? null;
  } catch {
    return null;
  }
}

export function getAccountSessionExpiredOrigin(
  storage: Pick<Storage, "getItem"> | null = sessionExpiredStorage(),
): string | null {
  try {
    const raw = storage?.getItem(ACCOUNT_SESSION_EXPIRED_ORIGIN_KEY);
    return normalizeAccountOrigin(raw);
  } catch {
    return null;
  }
}

export function markAccountSessionExpired(
  origin: string = getConfiguredAccountOrigin(),
  storage: Pick<Storage, "setItem"> | null = sessionExpiredStorage(),
): void {
  const issuer = cleanOrigin(origin);
  try {
    storage?.setItem(ACCOUNT_SESSION_EXPIRED_ORIGIN_KEY, issuer);
  } catch {
    // Blocked or full sessionStorage must never break session cleanup.
  }
  dispatchAccountSessionChanged(issuer);
}

export function clearAccountSessionExpired(
  storage: Pick<Storage, "removeItem"> | null = sessionExpiredStorage(),
): void {
  try {
    storage?.removeItem(ACCOUNT_SESSION_EXPIRED_ORIGIN_KEY);
  } catch {
    // Removal failures are not actionable.
  }
}

function dispatchAccountSessionChanged(origin: string, identityResolved = false): void {
  if (typeof window !== "undefined" && typeof window.dispatchEvent === "function") {
    try {
      window.dispatchEvent(
        new CustomEvent(ACCOUNT_SESSION_CHANGED_EVENT, {
          detail: { origin, identityResolved },
        }),
      );
    } catch {}
  }
}

let lastFingerprint: { token: string; hash: string } | null = null;

/**
 * The account identity cache may name the token but must never carry it: this is what it stores.
 * `getStoredAccount` runs on every render and storage event, so the hash is kept for the last token.
 */
function accountIdentityFingerprint(token: string): string {
  if (lastFingerprint?.token !== token) {
    lastFingerprint = {
      token,
      hash: Array.from(sha256(new TextEncoder().encode(token)), (byte) => byte.toString(16).padStart(2, "0")).join(""),
    };
  }
  return lastFingerprint.hash;
}

export function getStoredAccountId(origin: string = getConfiguredAccountOrigin()): string | null {
  try {
    const token = getStoredAccountSessionToken(origin);
    if (!token || typeof window === "undefined") return null;
    const identity = JSON.parse(window.localStorage.getItem("ferryx.account.identity") ?? "null");
    if (identity?.origin !== cleanOrigin(origin) || typeof identity.accountId !== "string") return null;
    if (identity.tokenHash === accountIdentityFingerprint(token)) return identity.accountId;
    // A record written before the token was hashed proves the same thing, and this read is the
    // only place that can retire it: rewrite it hashed so the plaintext copy stops existing.
    if (identity.token !== token) return null;
    try {
      window.localStorage.setItem("ferryx.account.identity", JSON.stringify({
        tokenHash: accountIdentityFingerprint(token), origin: identity.origin, accountId: identity.accountId,
      }));
    } catch {}
    return identity.accountId;
  } catch {
    return null;
  }
}

export async function resolveStoredAccountId(origin: string, token: string, signal?: AbortSignal): Promise<string | null> {
  const issuer = cleanOrigin(origin);
  const current = () => !signal?.aborted && getStoredAccountSessionToken(issuer) === token;
  if (!current()) return null;
  const cached = getStoredAccountId(issuer);
  if (cached) {
    migrateAccountSessionCache(issuer, token, cached);
    return cached;
  }
  const response = await fetchWithTimeout(`${issuer}/api/account/v1/me`, {
    headers: bearerJson(token),
    signal,
    redirect: "error",
  }).catch((error: unknown) => {
    if (!current()) return null;
    throw error;
  });
  if (!response || !current()) return null;
  if (!response.ok) await throwAccountResponseError(response, "ACCOUNT_IDENTITY_FAILED", "Failed to resolve account identity");
  const identity = await readJsonObject(response, "Account identity");
  requireStrings(identity, ["accountId"], "Account identity", response.status);
  if (!current()) return null;
  const accountId = identity.accountId as string;
  const resolved = getStoredAccountId(issuer);
  if (resolved !== null && resolved !== accountId) return null;
  try {
    window.localStorage.setItem("ferryx.account.identity",
      JSON.stringify({ tokenHash: accountIdentityFingerprint(token), origin: issuer, accountId }));
  } catch (err) {
    console.warn("Failed to persist account identity", err instanceof Error ? err.message : String(err));
    return null;
  }
  migrateAccountSessionCache(issuer, token, accountId);
  dispatchAccountSessionChanged(issuer, true);
  return accountId;
}

/** The signed-in account of the configured origin, when its token and its identity are both stored. */
export function getStoredAccount(): { accountOrigin: string; sessionToken: string; accountId: string } | null {
  const accountOrigin = getConfiguredAccountOrigin();
  const sessionToken = getStoredAccountSessionToken(accountOrigin);
  const accountId = getStoredAccountId(accountOrigin);
  return sessionToken && accountId ? { accountOrigin, sessionToken, accountId } : null;
}

export function storeAccountSessionToken(token: string, origin: string = getConfiguredAccountOrigin(), accountId?: string): void {
  const issuer = cleanOrigin(origin);
  if (getRemoteAuthToken(ACCOUNT_TOKEN_HOST_ID) !== token) {
    clearStoredAccountEntitlementSnapshot(issuer);
  }
  setRemoteAuthToken(token, ACCOUNT_TOKEN_HOST_ID);
  if (typeof window !== "undefined") window.localStorage.setItem(ACCOUNT_TOKEN_ORIGIN_KEY, issuer);
  if (typeof window !== "undefined") {
    try {
      if (accountId) window.localStorage.setItem("ferryx.account.identity",
        JSON.stringify({ tokenHash: accountIdentityFingerprint(token), origin: issuer, accountId }));
      else if (!getStoredAccountId(issuer)) window.localStorage.removeItem("ferryx.account.identity");
    } catch (err) {
      console.warn("Failed to persist account identity", err instanceof Error ? err.message : String(err));
    }
  }
  clearAccountSessionExpired();
  dispatchAccountSessionChanged(issuer);
}

export interface CarAccountMachineCredential {
  readonly machineId: string;
  readonly machineRecordId: string;
  readonly displayName: string;
  readonly enrollmentEpoch: string;
  readonly attachPublicKey: string;
  readonly relayOrigin?: string | null;
  readonly homeRelayOrigin?: string | null;
  readonly online: boolean;
}

export interface DirectCarCredentials {
  readonly mode: "direct";
  readonly baseUrl: string;
  readonly token: string;
  readonly label?: string | null;
}

export interface AccountCarCredentials {
  readonly mode: "account";
  readonly accountOrigin: string;
  readonly relayOrigin: string;
  readonly accountSessionToken: string;
  readonly installationId: string;
  readonly holderMachineId?: string | null;
  readonly botId?: string | null;
  readonly machines: readonly CarAccountMachineCredential[];
}

export type CarCredentials = DirectCarCredentials | AccountCarCredentials;

/** True when running inside the iOS or Android Tauri mobile WebView shell. */
export function isMobileTauriShell(): boolean {
  if (typeof window === "undefined" || !("__TAURI_INTERNALS__" in window)) return false;
  const nav = typeof navigator !== "undefined" ? navigator : null;
  const ua = nav?.userAgent ?? "";
  const platform = nav?.platform ?? "";
  return /iPhone|iPad|iPod|Android/i.test(ua) || /iPhone|iPad|iPod|Android/i.test(platform);
}

/**
 * Mirrors direct-host or signed-in account credentials to the native mobile bridge
 * so CarPlay and Android Auto can reach the supervisor host. No-op outside the mobile Tauri shell.
 */
export function syncCarCredentials(credentials: CarCredentials): void {
  if (!isMobileTauriShell()) return;
  if (credentials.mode === "direct") {
    if (!credentials.baseUrl || !credentials.token) return;
  } else {
    if (
      !credentials.accountOrigin ||
      !credentials.relayOrigin ||
      !credentials.accountSessionToken ||
      !credentials.installationId
    ) {
      return;
    }
  }
  void import("@tauri-apps/api/core")
    .then(({ invoke }) => invoke("sync_car_credentials", { credentials }))
    .catch(() => {});
}

/** Clears native CarPlay / Android Auto credentials. No-op outside the mobile Tauri shell. */
export function clearCarCredentials(): void {
  if (!isMobileTauriShell()) return;
  void import("@tauri-apps/api/core")
    .then(({ invoke }) => invoke("clear_car_credentials"))
    .catch(() => {});
}

/**
 * Thin compatibility wrapper for direct-mode car credentials sync.
 */
export function writeCarPlayCredentials(baseUrl: string, token: string, label?: string | null): void {
  if (!baseUrl || !token) return;
  syncCarCredentials({ mode: "direct", baseUrl, token, ...(label ? { label } : {}) });
}

/** Thin compatibility wrapper for clearing native car credentials. */
export function clearCarPlayCredentials(): void {
  clearCarCredentials();
}

/** Tauri command (mobile shell) that forgets the native direct-route pin for one machine. */
export const CLEAR_MACHINE_ATTACH_PIN_COMMAND = "clear_machine_attach_pin";

/**
 * Forgets the mobile shell's native pin of `machineId`'s attach key (`attach_bridge.rs`), so the
 * direct route and preview trust the key the next sign-in proves. Called only when the user
 * chooses to sign in again after MACHINE_KEY_CHANGED. No-op outside a Tauri shell.
 */
export function clearNativeMachineAttachPin(machineId: string): void {
  if (typeof window === "undefined" || !("__TAURI_INTERNALS__" in window)) return;
  void import("@tauri-apps/api/core")
    .then(({ invoke }) => invoke(CLEAR_MACHINE_ATTACH_PIN_COMMAND, { machineId }))
    .catch((error: unknown) => console.warn("Failed to clear the native machine attach pin", error));
}

export function clearStoredAccountSessionToken(): void {
  const storage = typeof window !== "undefined" ? window.localStorage : null;
  const issuer = storage?.getItem(ACCOUNT_TOKEN_ORIGIN_KEY) ?? null;
  clearRemoteAuthToken(ACCOUNT_TOKEN_HOST_ID);
  storage?.removeItem(ACCOUNT_TOKEN_ORIGIN_KEY);
  storage?.removeItem("ferryx.account.identity");
  if (typeof window !== "undefined") {
    clearAccountPreferredSessions();
    clearAccountLastSelectedTarget();
  }
  if (issuer) clearStoredAccountEntitlementSnapshot(issuer);
  clearCarCredentials();
  dispatchAccountSessionChanged(issuer ?? getConfiguredAccountOrigin());
}

export const ACCOUNT_ORIGIN_STORAGE_KEY = "ferryx.account.origin";
export const ACCOUNT_TOKEN_ORIGIN_KEY = "ferryx.account.tokenOrigin";

export function getStoredAccountTokenOrigin(): string | null {
  if (typeof window === "undefined" || !window.localStorage) return null;
  return window.localStorage.getItem(ACCOUNT_TOKEN_ORIGIN_KEY);
}

export function getStoredAccountOrigin(
  storage: (Pick<Storage, "getItem" | "setItem"> & Partial<Pick<Storage, "removeItem">>) | null = typeof window !== "undefined" && window.localStorage ? window.localStorage : null,
): string | null {
  const fromStorage = getMigratedItem(ACCOUNT_ORIGIN_STORAGE_KEY, storage);
  // A stored origin that may not receive credentials is ignored (default origin applies).
  return normalizeAccountOrigin(fromStorage);
}

export function storeAccountOrigin(
  origin: string,
  storage: Pick<Storage, "setItem"> | null = typeof window !== "undefined" && window.localStorage ? window.localStorage : null,
): void {
  const normalized = normalizeAccountOrigin(origin);
  if (!normalized) {
    throw new AccountSessionError(
      "INVALID_ACCOUNT_ORIGIN",
      "Account origin must be https (http only for localhost) without credentials, path, query or hash.",
    );
  }
  storage?.setItem(ACCOUNT_ORIGIN_STORAGE_KEY, normalized);
}

export function clearStoredAccountOrigin(
  storage: Pick<Storage, "removeItem"> | null = typeof window !== "undefined" && window.localStorage ? window.localStorage : null,
): void {
  storage?.removeItem(ACCOUNT_ORIGIN_STORAGE_KEY);
}

export function getConfiguredAccountOrigin(
  storage: (Pick<Storage, "getItem" | "setItem"> & Partial<Pick<Storage, "removeItem">>) | null = typeof window !== "undefined" && window.localStorage ? window.localStorage : null,
): string {
  const stored = getStoredAccountOrigin(storage);
  if (stored) return stored;
  return DEFAULT_RELAY_ORIGIN;
}

/**
 * The account API is served by the relay deployment, not by whatever origin
 * happens to host this client: the desktop app serves the remote client from
 * its own embedded server, which mounts no account router, so posting login to
 * the page origin answers 404 and no magic link can ever be requested. The
 * default is the product default relay origin (single source of truth).
 */
export const DEFAULT_ACCOUNT_ORIGIN = DEFAULT_RELAY_ORIGIN;

export const ACCOUNT_ORIGIN_PROBE_STORAGE_KEY = "ferryx.account.origin.probe";

const ACCOUNT_ORIGIN_HEALTH_PATH = "/api/account/v1/health";

/** In-flight probes: concurrent callers share one probe per origin per session. */
const accountOriginProbes = new Map<string, Promise<string>>();

function accountOriginProbeStorage(): Storage | null {
  try {
    if (typeof window === "undefined") return null;
    return window.sessionStorage ?? null;
  } catch {
    // Blocked or disabled session storage must not fail origin resolution.
    return null;
  }
}

/**
 * Resolves the origin that serves the account API for a page loaded from
 * `pageOrigin`. A 2xx health probe keeps `cleanOrigin(pageOrigin)`; a confirmed
 * 404 falls back to {@link DEFAULT_ACCOUNT_ORIGIN} (e.g. desktop local server).
 * Transient network or server errors retain candidate origin without caching fallback.
 * Caches positive candidate or confirmed 404 in sessionStorage. Never throws.
 */
export async function resolveAccountOrigin(pageOrigin: string): Promise<string> {
  const requested = typeof pageOrigin === "string" ? pageOrigin.trim() : "";
  if (!requested) return DEFAULT_ACCOUNT_ORIGIN;

  const candidate = normalizeAccountOrigin(requested);
  if (!candidate) return DEFAULT_ACCOUNT_ORIGIN;

  const cacheKey = `${ACCOUNT_ORIGIN_PROBE_STORAGE_KEY}:${candidate}`;
  const storage = accountOriginProbeStorage();
  try {
    const cached = storage?.getItem(cacheKey);
    // Cached candidate is trusted and fast; if a previous bug or transient failure cached
    // a fallback different from the candidate, re-probe safely to recover poisoned state.
    if (cached && cached.trim().length > 0 && cached.trim() === candidate) {
      return cached.trim();
    }
  } catch {
    // Unreadable storage: fall through to the probe.
  }

  const inFlight = accountOriginProbes.get(candidate);
  if (inFlight) return inFlight;

  const probe = (async (): Promise<string> => {
    let resolved = candidate;
    let shouldCache = false;
    try {
      const res = await fetchWithTimeout(`${candidate}${ACCOUNT_ORIGIN_HEALTH_PATH}`);
      if (res.ok) {
        resolved = candidate;
        shouldCache = true;
      } else if (res.status === 404) {
        resolved = DEFAULT_ACCOUNT_ORIGIN;
        shouldCache = true;
      }
    } catch {
      // Transient network failure or timeout: retains candidate and shouldCache=false
    } finally {
      // A failed or timed-out probe never stays cached; the next call probes again.
      accountOriginProbes.delete(candidate);
    }
    if (shouldCache) {
      try {
        storage?.setItem(cacheKey, resolved);
      } catch {
        // A full or blocked sessionStorage must not change the resolved origin.
      }
    }
    return resolved;
  })();
  accountOriginProbes.set(candidate, probe);
  return probe;
}

export async function requestLogin(
  origin: string,
  email: string,
): Promise<LoginRequestResponse> {
  const url = `${cleanOrigin(origin)}/api/account/v1/login/request`;
  const res = await fetchWithTimeout(url, {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ email: email.trim() }),
  });

  if (!res.ok) {
    let code = "LOGIN_REQUEST_FAILED";
    let message = `Login request failed (${res.status})`;
    if (res.status === 429) {
      code = "RATE_LIMITED";
      message = "Too many login requests. Please try again later.";
    } else if (res.status === 400) {
      code = "INVALID_EMAIL";
      message = "Invalid email address.";
    } else if (res.status === 503) {
      code = "MAIL_FAILED";
      message = "Failed to deliver login email.";
    }
    try {
      const data = await res.json();
      if (data?.code) code = data.code;
      if (data?.message) message = data.message;
    } catch {}
    throw new AccountSessionError(code, message, res.status);
  }

  const data = await readJsonObject(res, "Login request");
  if (typeof data.loginHandle !== "string" || !data.loginHandle) {
    throw new AccountSessionError("INVALID_RESPONSE", "Malformed login request response from server", res.status);
  }
  return data as unknown as LoginRequestResponse;
}

export async function pollLogin(
  origin: string,
  loginHandle: string,
): Promise<LoginPollResponse> {
  const url = `${cleanOrigin(origin)}/api/account/v1/login/poll`;
  const res = await fetchWithTimeout(url, {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ loginHandle: loginHandle.trim() }),
  });

  if (!res.ok) {
    let code = "LOGIN_POLL_FAILED";
    let message = `Failed to poll login status (${res.status})`;
    try {
      const data = await res.json();
      if (data?.code) code = data.code;
      if (data?.message) message = data.message;
    } catch {}
    throw new AccountSessionError(code, message, res.status);
  }

  const data = await readJsonObject(res, "Login poll");
  if (data.status !== "pending" && data.status !== "approved") {
    throw new AccountSessionError("INVALID_RESPONSE", "Login poll response has an unknown status", res.status);
  }
  if (data.status === "approved") requireStrings(data, ["token"], "Login poll", res.status);
  // Note: Callers decide whether and when to store the session token.
  return data as unknown as LoginPollResponse;
}

export const TERMINAL_LOGIN_POLL_ERROR_CODES = new Set([
  "LOGIN_HANDLE_INVALID",
  "LOGIN_CODE_USED",
  "LOGIN_CODE_EXPIRED",
  "LOGIN_CODE_EXPIRED_OR_UNKNOWN",
]);

export const TERMINAL_LOGIN_POLL_HTTP_STATUSES = new Set([400, 401, 403, 404]);

/**
 * Distinguishes terminal poll errors (invalid handle, expired or already-used code, 4xx)
 * from transient failures (network failures, fetch TypeError, 5xx server errors).
 *
 * Why this matters: once the user opens the magic link in their email or browser,
 * the login code may already be consumed server-side. Stopping the poll loop on
 * a transient network blip would abandon an already-approved/consumed login and
 * force the user to request a whole new link.
 */
export function isTerminalLoginPollError(err: unknown): boolean {
  if (err instanceof AccountSessionError) {
    if (TERMINAL_LOGIN_POLL_ERROR_CODES.has(err.code)) {
      return true;
    }
    if (err.status !== undefined && TERMINAL_LOGIN_POLL_HTTP_STATUSES.has(err.status)) {
      return true;
    }
    return false;
  }
  if (err && typeof err === "object") {
    const code =
      "code" in err && typeof (err as { code: unknown }).code === "string"
        ? (err as { code: string }).code
        : undefined;
    if (code && TERMINAL_LOGIN_POLL_ERROR_CODES.has(code)) {
      return true;
    }
    const status =
      "status" in err && typeof (err as { status: unknown }).status === "number"
        ? (err as { status: number }).status
        : undefined;
    if (status !== undefined && TERMINAL_LOGIN_POLL_HTTP_STATUSES.has(status)) {
      return true;
    }
  }
  return false;
}

export async function consumeLogin(
  origin: string,
  token: string,
): Promise<LoginConsumeResponse> {
  const url = `${cleanOrigin(origin)}/api/account/v1/login/consume`;
  const res = await fetchWithTimeout(url, {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ code: token.trim() }),
  });

  if (!res.ok) {
    let code = "LOGIN_CONSUME_FAILED";
    let message = `Failed to consume login token (${res.status})`;
    if (res.status === 401) {
      code = "UNAUTHORIZED";
      message = "Login code is invalid or expired.";
    }
    try {
      const data = await res.json();
      if (data?.code) code = data.code;
      if (data?.message) message = data.message;
    } catch {}
    throw new AccountSessionError(code, message, res.status);
  }

  const raw = await readJsonObject(res, "Login consume");
  requireStrings(raw, ["token"], "Login consume", res.status);
  const data = raw as unknown as LoginConsumeResponse;

  storeAccountSessionToken(data.token, origin, data.accountId);
  return data;
}

export async function listMachines(
  origin: string,
  sessionToken: string,
): Promise<AccountMachineView[]> {
  const url = `${cleanOrigin(origin)}/api/account/v1/machines`;
  const res = await fetchWithTimeout(url, {
    headers: { Authorization: `Bearer ${sessionToken}` },
  });

  if (!res.ok) {
    let code = "LIST_MACHINES_FAILED";
    let message = `Failed to list account machines (${res.status})`;
    let details: unknown;
    try {
      const data = await res.json();
      if (typeof data?.code === "string" && data.code.trim().length > 0) {
        code = data.code.trim();
      }
      if (typeof data?.message === "string" && data.message.trim().length > 0) {
        message = data.message.trim();
      }
      details = errorDetails(data);
    } catch {}
    if (code === "UNAUTHORIZED" && res.status !== 401) {
      code = "LIST_MACHINES_FAILED";
    }
    if (res.status === 401 && code === "UNAUTHORIZED") {
      message = "Account session expired or unauthorized.";
    }
    throw new AccountSessionError(code, message, res.status, details);
  }

  let data: unknown;
  try {
    data = await res.json();
  } catch {
    throw new AccountSessionError("INVALID_RESPONSE", "Machine list response is not valid JSON", res.status);
  }
  if (!Array.isArray(data)) {
    throw new AccountSessionError("INVALID_RESPONSE", "Expected machine list array", res.status);
  }
  for (const item of data) {
    if (!item || typeof item !== "object") {
      throw new AccountSessionError("INVALID_RESPONSE", "Machine list entry is not an object", res.status);
    }
    requireStrings(item as Record<string, unknown>, ["machineId", "machineRecordId"], "Machine list", res.status);
  }
  return (data as AccountMachineView[]).map((machine) => {
    const view = withHomeRelay(machine, machine.relayOrigin || cleanOrigin(origin));
    accountHomeRelayRoute(cleanOrigin(origin), view.machineId).answered(homeRelayOf(view, view.relayOrigin));
    return view;
  });
}

export async function requestGrant(
  origin: string,
  sessionToken: string,
  machine: AccountMachineView,
  attachPublicKey: string,
  options?: {
    grantScope?: "mirror" | "machine";
    deviceLabel?: string;
    installationId?: string;
  },
): Promise<AccountGrantResponse> {
  const machineRecordId = machine.machineRecordId;
  const url = `${cleanOrigin(origin)}/api/account/v1/machines/${encodeURIComponent(machineRecordId)}/grants`;
  const payload: AccountGrantRequest = {
    machineRecordId,
    enrollmentEpoch: String(machine.enrollmentEpoch),
    deviceLabel: options?.deviceLabel ?? suggestDeviceName(),
    installationId: options?.installationId ?? getOrCreateInstallationId(),
    grantScope: options?.grantScope ?? "mirror",
    attachPublicKey,
  };

  const res = await fetchWithTimeout(url, {
    method: "POST",
    headers: {
      "Content-Type": "application/json",
      Authorization: `Bearer ${sessionToken}`,
    },
    body: JSON.stringify(payload),
  });

  if (!res.ok) {
    let code = "GRANT_FAILED";
    let message = `Failed to request machine grant (${res.status})`;
    if (res.status === 404) {
      code = "MACHINE_NOT_FOUND";
      message = "Machine not found on this account.";
    } else if (res.status === 409) {
      code = "ACCOUNT_ENROLLMENT_EPOCH_MISMATCH";
      message = "Machine re-enrolled since machine view was fetched.";
    }
    const { code: refusedCode, message: refusedMessage, details } = await machineRefusal(res);
    if (refusedCode) code = refusedCode;
    if (refusedMessage) message = refusedMessage;
    if (code === "UNAUTHORIZED" && res.status !== 401) {
      code = "GRANT_FAILED";
    }
    if (res.status === 401 && code === "UNAUTHORIZED") {
      message = "Account session expired or unauthorized.";
    }
    throw new AccountSessionError(code, message, res.status, details);
  }

  const data = await readJsonObject(res, "Grant");
  requireStrings(data, ["pairingToken", "machineAttachPublicKey"], "Grant", res.status);
  if (data.relayOrigin !== undefined && data.relayOrigin !== null && data.relayOrigin !== "") {
    const relayOrigin = normalizeAccountOrigin(data.relayOrigin);
    if (!relayOrigin) {
      throw new AccountSessionError("INVALID_RELAY_ORIGIN", "Grant response carries an invalid relay origin", res.status);
    }
    data.relayOrigin = relayOrigin;
  }
  const grant = data as unknown as AccountGrantResponse;
  const answer = withHomeRelay(grant, grant.relayOrigin || cleanOrigin(origin));
  accountHomeRelayRoute(cleanOrigin(origin), machine.machineId).answered(homeRelayOf(answer, answer.relayOrigin));
  return answer;
}

export async function allocateSession(
  origin: string,
  sessionToken: string,
  machineId: string,
  signal?: AbortSignal,
): Promise<AllocateSessionResponse> {
  const url = `${cleanOrigin(origin)}/api/v1/attach/session`;
  const res = await fetchWithTimeout(url, {
    method: "POST",
    headers: {
      "Content-Type": "application/json",
      Authorization: `Bearer ${sessionToken}`,
    },
    body: JSON.stringify({ machineId }),
    signal,
  });

  if (!res.ok) {
    let code = "ALLOCATE_SESSION_FAILED";
    let message = `Failed to allocate attach session (${res.status})`;
    if (res.status === 404) {
      code = "ALLOCATE_SESSION_NOT_FOUND";
      message = "Attach session allocation endpoint not found (HTTP 404). Backend relay update may be pending.";
    }
    const { code: refusedCode, message: refusedMessage, details } = await machineRefusal(res);
    if (refusedCode === "MACHINE_OFFLINE") {
      code = "MACHINE_OFFLINE";
      message = refusedMessage ?? "Target machine is offline.";
    } else if (refusedCode) {
      code = refusedCode;
      if (refusedMessage) message = refusedMessage;
    }
    if (code === "UNAUTHORIZED" && res.status !== 401) {
      code = "ALLOCATE_SESSION_FAILED";
    }
    if (res.status === 401 && code === "UNAUTHORIZED") {
      message = "Unauthorized to allocate attach session.";
    }
    throw new AccountSessionError(code, message, res.status, details);
  }

  const data = await readJsonObject(res, "Attach session allocation");
  requireStrings(data, ["sessionId"], "Attach session allocation", res.status);
  return withHomeRelay(data as unknown as AllocateSessionResponse, cleanOrigin(origin));
}

const MACHINE_ATTACH_KEY_PIN_PREFIX = "ferryx.account.machine_attach_key_pin.";

interface MachineAttachKeyPin {
  enrollmentEpoch: string;
  attachPublicKey: string;
}

/**
 * Trust-on-first-use pin of a machine's attach key, keyed by machineId. The key may only
 * change together with a newer enrollment epoch (the server bumps the epoch on every
 * re-enrollment and rejects grants for a stale epoch); a key change within the same
 * epoch is refused with MACHINE_KEY_CHANGED.
 */
export function verifyMachineAttachKeyPin(
  machineId: string,
  enrollmentEpoch: string | number,
  attachPublicKey: string,
): void {
  if (typeof window === "undefined" || !window.localStorage) return;
  const key = `${MACHINE_ATTACH_KEY_PIN_PREFIX}${encodeURIComponent(machineId)}`;
  const epoch = String(enrollmentEpoch);
  let pinned: MachineAttachKeyPin | null = null;
  try {
    const raw = window.localStorage.getItem(key);
    if (raw) {
      const parsed = JSON.parse(raw);
      if (parsed && typeof parsed.enrollmentEpoch === "string" && typeof parsed.attachPublicKey === "string") {
        pinned = parsed;
      }
    }
  } catch {
    pinned = null;
  }
  if (pinned && pinned.attachPublicKey !== attachPublicKey && !isNewerEpoch(epoch, pinned.enrollmentEpoch)) {
    throw new AccountSessionError(
      "MACHINE_KEY_CHANGED",
      "The machine's attach key changed without a re-enrollment. Refusing to connect.",
      undefined,
      { machineId, enrollmentEpoch: epoch, pinnedEnrollmentEpoch: pinned.enrollmentEpoch },
    );
  }
  if (pinned && pinned.attachPublicKey === attachPublicKey && pinned.enrollmentEpoch === epoch) return;
  try {
    window.localStorage.setItem(key, JSON.stringify({ enrollmentEpoch: epoch, attachPublicKey }));
  } catch (err) {
    console.warn("Failed to persist machine attach key pin", err instanceof Error ? err.message : String(err));
  }
}

function isNewerEpoch(next: string, pinned: string): boolean {
  const decimal = /^(0|[1-9][0-9]*)$/;
  if (decimal.test(next) && decimal.test(pinned)) return BigInt(next) > BigInt(pinned);
  return next !== pinned;
}

/**
 * Not `async` on purpose: it returns openAccountTunnel's own promise, so the caller holds the
 * open tunnel in the microtask after it opens. An async wrapper that returns a promise adds two
 * more, and an owner that closes in between (a suspension right after a worktree opened) could
 * not reach the tunnel yet. Validation failures still arrive as a rejection.
 */
export function openTunnel(
  params: OpenTunnelParams,
): Promise<{ transport: TunnelTransport; close: () => void }> {
  const relayOrigin = normalizeAccountOrigin(params.relayOrigin);
  if (!relayOrigin) {
    return Promise.reject(new AccountSessionError("INVALID_RELAY_ORIGIN", "Relay origin must be https (http only for localhost)"));
  }
  let socketUrl: string;
  try {
    verifyMachineAttachKeyPin(params.machineId, params.enrollmentEpoch, params.machineAttachPublicKey);
    socketUrl = buildAttachSocketUrl(
      relayOrigin,
      params.sessionId,
      params.localKeyPair,
    );
  } catch (error) {
    return Promise.reject(error);
  }
  return openAccountTunnel({
    socketUrl,
    machineId: params.machineId,
    enrollmentEpoch: String(params.enrollmentEpoch),
    machineAttachPublicKey: params.machineAttachPublicKey,
    localKeyPair: params.localKeyPair,
    sessionId: params.sessionId,
    signal: params.signal,
    onSilent: params.onSilent,
  });
}

export async function redeemInTunnel(
  transport: TunnelTransport,
  pairingToken: string,
  deviceName: string,
  installationId?: string,
): Promise<PairExchangeResponse> {
  const payload = {
    code: pairingToken,
    deviceName,
    ...(installationId ? { installationId } : {}),
  };

  const res = await transport.fetchLike("/api/v1/pair/exchange", {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(payload),
  });

  const text = new TextDecoder().decode(res.body);
  if (res.status < 200 || res.status >= 300) {
    let code = "PAIR_EXCHANGE_FAILED";
    let message = `Redemption inside tunnel failed (${res.status})`;
    let details: unknown;
    try {
      const data = JSON.parse(text);
      if (data?.code) code = data.code;
      if (data?.message) message = data.message;
      details = errorDetails(data);
    } catch {
      if (text) message = truncateBody(text);
    }
    throw new AccountSessionError(code, message, res.status, details);
  }

  let data: unknown;
  try {
    data = JSON.parse(text);
  } catch {
    throw new AccountSessionError("INVALID_RESPONSE", "Redemption response is not valid JSON", res.status);
  }
  if (!data || typeof data !== "object" || Array.isArray(data)) {
    throw new AccountSessionError("INVALID_RESPONSE", "Redemption response is not a JSON object", res.status);
  }
  requireStrings(data as Record<string, unknown>, ["token"], "Redemption", res.status);
  return data as PairExchangeResponse;
}

/**
 * Throws the structured account error carried by a non-2xx response. The server's
 * {code,message,details} wins; UNAUTHORIZED is honoured only with HTTP 401 so a gateway
 * cannot sign the user out with a stray code.
 */
async function throwAccountResponseError(res: Response, fallbackCode: string, fallbackMessage: string): Promise<never> {
  let code = fallbackCode;
  let message = `${fallbackMessage} (${res.status})`;
  let details: unknown;
  try {
    const data = await res.json();
    if (typeof data?.code === "string" && data.code.trim().length > 0) {
      code = data.code.trim();
    }
    if (typeof data?.message === "string" && data.message.trim().length > 0) {
      message = data.message.trim();
    }
    details = errorDetails(data);
  } catch {}
  if (code === "UNAUTHORIZED" && res.status !== 401) {
    code = fallbackCode;
  }
  if (res.status === 401 && code === "UNAUTHORIZED") {
    message = "Account session expired or unauthorized.";
  }
  throw new AccountSessionError(code, message, res.status, details);
}

function bearerJson(sessionToken: string): Record<string, string> {
  return {
    "Content-Type": "application/json",
    Authorization: `Bearer ${sessionToken}`,
  };
}

function requireNumbers(data: Record<string, unknown>, fields: readonly string[], what: string, status?: number): void {
  for (const field of fields) {
    if (typeof data[field] !== "number" || !Number.isFinite(data[field] as number)) {
      throw new AccountSessionError("INVALID_RESPONSE", `${what} response missing ${field}`, status);
    }
  }
}

/** Typed refusals of the install-key and machine-request endpoints (see the onboarding plan). */
export const INSTALL_KEY_LIMIT = "INSTALL_KEY_LIMIT";
export const MACHINE_REQUEST_FOREIGN_ACCOUNT = "MACHINE_REQUEST_FOREIGN_ACCOUNT";
export const MACHINE_REQUEST_DECIDED = "MACHINE_REQUEST_DECIDED";
export const MACHINE_REQUEST_EXPIRED = "MACHINE_REQUEST_EXPIRED";
export const ACCOUNT_MACHINE_CLAIMED = "ACCOUNT_MACHINE_CLAIMED";

export interface InstallKeyCommands {
  sh: string;
  ps1: string;
}

export interface IssueInstallKeyResponse {
  keyId: string;
  /** fxk_ secret; shown exactly once and never stored by the client. */
  key: string;
  /** Unix seconds. */
  expiresAt: number;
  installCommand: InstallKeyCommands;
}

export interface InstallKeyView {
  keyId: string;
  label: string | null;
  createdAt: number;
  expiresAt: number;
  consumedAt?: number | null;
  consumedMachineId?: string | null;
}

export interface MachineRequestView {
  requestId: string;
  machineId: string;
  displayName: string;
  platform: string;
  appVersion: string;
  requesterIp: string;
  /** Unix seconds. */
  createdAt: number;
  /** Unix seconds. */
  expiresAt: number;
}

/** A pending request listed for the signed-in owner; the user code is what approve/deny bind to. */
export interface PendingMachineRequest extends MachineRequestView {
  userCode: string;
}

export interface ApproveMachineRequestResponse {
  machineId: string;
}

function validateMachineRequest(item: unknown, what: string, status: number): MachineRequestView {
  if (!item || typeof item !== "object" || Array.isArray(item)) {
    throw new AccountSessionError("INVALID_RESPONSE", `${what} entry is not an object`, status);
  }
  const data = item as Record<string, unknown>;
  requireStrings(data, ["requestId", "machineId"], what, status);
  requireNumbers(data, ["expiresAt"], what, status);
  return {
    requestId: data.requestId as string,
    machineId: data.machineId as string,
    displayName: typeof data.displayName === "string" ? data.displayName : "",
    platform: typeof data.platform === "string" ? data.platform : "",
    appVersion: typeof data.appVersion === "string" ? data.appVersion : "",
    requesterIp: typeof data.requesterIp === "string" ? data.requesterIp : "unknown",
    createdAt: typeof data.createdAt === "number" ? data.createdAt : 0,
    expiresAt: data.expiresAt as number,
  };
}

/** Normalizes a user-typed approval code to the server's XXXX-XXXX form. */
export function normalizeUserCode(value: string): string {
  const compact = value.toUpperCase().replace(/[^A-Z0-9]/g, "");
  return compact.length === 8 ? `${compact.slice(0, 4)}-${compact.slice(4)}` : compact;
}

export async function issueInstallKey(
  origin: string,
  sessionToken: string,
  options: { label?: string; ttlSecs?: number } = {},
): Promise<IssueInstallKeyResponse> {
  const url = `${cleanOrigin(origin)}/api/account/v1/install-keys`;
  const body: Record<string, unknown> = {};
  if (options.label !== undefined) body.label = options.label;
  if (options.ttlSecs !== undefined) body.ttlSecs = options.ttlSecs;
  const res = await fetchWithTimeout(url, {
    method: "POST",
    headers: bearerJson(sessionToken),
    body: JSON.stringify(body),
  });
  if (!res.ok) await throwAccountResponseError(res, "INSTALL_KEY_FAILED", "Failed to issue install key");

  const data = await readJsonObject(res, "Install key");
  requireStrings(data, ["keyId", "key"], "Install key", res.status);
  requireNumbers(data, ["expiresAt"], "Install key", res.status);
  const command = data.installCommand;
  if (!command || typeof command !== "object" || Array.isArray(command)) {
    throw new AccountSessionError("INVALID_RESPONSE", "Install key response missing installCommand", res.status);
  }
  requireStrings(command as Record<string, unknown>, ["sh", "ps1"], "Install key command", res.status);
  return data as unknown as IssueInstallKeyResponse;
}

export async function listInstallKeys(origin: string, sessionToken: string): Promise<InstallKeyView[]> {
  const url = `${cleanOrigin(origin)}/api/account/v1/install-keys`;
  const res = await fetchWithTimeout(url, {
    headers: { Authorization: `Bearer ${sessionToken}` },
  });
  if (!res.ok) await throwAccountResponseError(res, "LIST_INSTALL_KEYS_FAILED", "Failed to list install keys");

  let data: unknown;
  try {
    data = await res.json();
  } catch {
    throw new AccountSessionError("INVALID_RESPONSE", "Install key list response is not valid JSON", res.status);
  }
  if (!Array.isArray(data)) {
    throw new AccountSessionError("INVALID_RESPONSE", "Expected install key list array", res.status);
  }
  for (const item of data) {
    if (!item || typeof item !== "object") {
      throw new AccountSessionError("INVALID_RESPONSE", "Install key list entry is not an object", res.status);
    }
    requireStrings(item as Record<string, unknown>, ["keyId"], "Install key list", res.status);
  }
  return data as InstallKeyView[];
}

export async function revokeInstallKey(origin: string, sessionToken: string, keyId: string): Promise<void> {
  const url = `${cleanOrigin(origin)}/api/account/v1/install-keys/${encodeURIComponent(keyId)}/revoke`;
  const res = await fetchWithTimeout(url, {
    method: "POST",
    headers: { Authorization: `Bearer ${sessionToken}` },
  });
  if (!res.ok) await throwAccountResponseError(res, "REVOKE_INSTALL_KEY_FAILED", "Failed to revoke install key");
}

/** Removes a machine from the account (`POST .../machines/{id}/revoke`, 204 on success). */
export async function revokeMachine(origin: string, sessionToken: string, machineRecordId: string): Promise<void> {
  const url = `${cleanOrigin(origin)}/api/account/v1/machines/${encodeURIComponent(machineRecordId)}/revoke`;
  const res = await fetchWithTimeout(url, {
    method: "POST",
    headers: { Authorization: `Bearer ${sessionToken}` },
  });
  if (!res.ok) await throwAccountResponseError(res, "REVOKE_MACHINE_FAILED", "Failed to remove the machine from the account");
}

export async function listPendingMachineRequests(
  origin: string,
  sessionToken: string,
): Promise<PendingMachineRequest[]> {
  const url = `${cleanOrigin(origin)}/api/account/v1/machine-requests`;
  const res = await fetchWithTimeout(url, {
    headers: { Authorization: `Bearer ${sessionToken}` },
  });
  if (!res.ok) await throwAccountResponseError(res, "LIST_MACHINE_REQUESTS_FAILED", "Failed to list machine requests");

  let data: unknown;
  try {
    data = await res.json();
  } catch {
    throw new AccountSessionError("INVALID_RESPONSE", "Machine request list response is not valid JSON", res.status);
  }
  if (!Array.isArray(data)) {
    throw new AccountSessionError("INVALID_RESPONSE", "Expected machine request list array", res.status);
  }
  return data.map((item) => {
    const view = validateMachineRequest(item, "Machine request list", res.status);
    requireStrings(item as Record<string, unknown>, ["userCode"], "Machine request list", res.status);
    return { ...view, userCode: (item as { userCode: string }).userCode };
  });
}

export async function lookupMachineRequest(
  origin: string,
  sessionToken: string,
  userCode: string,
): Promise<MachineRequestView> {
  const url = `${cleanOrigin(origin)}/api/account/v1/machine-requests/lookup`;
  const res = await fetchWithTimeout(url, {
    method: "POST",
    headers: bearerJson(sessionToken),
    body: JSON.stringify({ userCode: normalizeUserCode(userCode) }),
  });
  if (!res.ok) await throwAccountResponseError(res, "MACHINE_REQUEST_LOOKUP_FAILED", "Failed to look up machine request");

  const data = await readJsonObject(res, "Machine request");
  return validateMachineRequest(data, "Machine request", res.status);
}

export async function approveMachineRequest(
  origin: string,
  sessionToken: string,
  requestId: string,
  userCode: string,
): Promise<ApproveMachineRequestResponse> {
  const url = `${cleanOrigin(origin)}/api/account/v1/machine-requests/${encodeURIComponent(requestId)}/approve`;
  const res = await fetchWithTimeout(url, {
    method: "POST",
    headers: bearerJson(sessionToken),
    body: JSON.stringify({ userCode: normalizeUserCode(userCode) }),
  });
  if (!res.ok) await throwAccountResponseError(res, "MACHINE_REQUEST_APPROVE_FAILED", "Failed to approve machine request");

  const data = await readJsonObject(res, "Machine request approval");
  requireStrings(data, ["machineId"], "Machine request approval", res.status);
  return { machineId: data.machineId as string };
}

export async function denyMachineRequest(
  origin: string,
  sessionToken: string,
  requestId: string,
  userCode: string,
): Promise<void> {
  const url = `${cleanOrigin(origin)}/api/account/v1/machine-requests/${encodeURIComponent(requestId)}/deny`;
  const res = await fetchWithTimeout(url, {
    method: "POST",
    headers: bearerJson(sessionToken),
    body: JSON.stringify({ userCode: normalizeUserCode(userCode) }),
  });
  if (!res.ok) await throwAccountResponseError(res, "MACHINE_REQUEST_DENY_FAILED", "Failed to deny machine request");
}

export interface OpenAccountWebSocketParams {
  relayUrl: string;
  accountSessionToken: string;
  machine: AccountMachineView;
  deviceToken: string;
  pathAndQuery: string;
  attachKey?: AttachKeyPair | null;
  /**
   * Checked after each step that waits; once it returns false the open stops with
   * CONNECTION_CLOSED, closing the tunnel it already has, so nothing opens for an owner that
   * gave up (a closed connection, a suspended account).
   */
  isAlive?: () => boolean;
  /**
   * Receives the tunnel's close as soon as the tunnel is open, while the socket upgrade is still
   * pending, so an owner that closes meanwhile can close it right away. Calling it more than
   * once, or alongside the returned socket's close, closes the tunnel once.
   */
  onTunnel?: (closeTunnel: () => void) => void;
}

/** CONNECTION_CLOSED: the owner of an in-flight open gave up before it finished. */
function connectionClosed(): AccountSessionError {
  return new AccountSessionError("CONNECTION_CLOSED", "Account connection has been closed");
}

type AccountTunnel = { transport: TunnelTransport; close: () => void };

/**
 * Opens an attach tunnel to an account machine, on its home node when it has one (see dialRelay).
 * `onOpen` runs in the microtask after the tunnel opened, so its owner can close it from then on.
 */
function openMachineTunnel<T>(
  params: Pick<OpenAccountWebSocketParams, "relayUrl" | "accountSessionToken" | "machine">,
  attachKey: AttachKeyPair,
  alive: () => boolean,
  onOpen: (tunnel: AccountTunnel) => T,
): Promise<T> {
  const { relayUrl, accountSessionToken, machine } = params;
  return dialRelay({
    relayOrigin: relayUrl,
    machineId: machine.machineId,
    route: accountHomeRelayRoute(relayUrl, machine.machineId),
    allocate: async (origin, signal) => {
      if (!alive()) throw connectionClosed();
      return allocateSession(origin, accountSessionToken, machine.machineId, signal);
    },
    open: async (origin, sessionId, signal, onSilent) => {
      if (!alive()) throw connectionClosed();
      const tunnel = await openTunnel({
        relayOrigin: origin === relayUrl ? machine.relayOrigin || relayUrl : origin,
        machineId: machine.machineId,
        enrollmentEpoch: machine.enrollmentEpoch,
        machineAttachPublicKey: machine.attachPublicKey,
        localKeyPair: attachKey,
        sessionId,
        signal,
        onSilent,
      });
      // The dial went on without this tunnel, so its owner must never hear of it.
      if (signal?.aborted) {
        tunnel.close();
        throw connectionClosed();
      }
      return onOpen(tunnel);
    },
  });
}

export async function openAccountWebSocket(
  params: OpenAccountWebSocketParams,
): Promise<TunnelWebSocket> {
  const alive = params.isAlive ?? (() => true);
  const attachKey = params.attachKey ?? (await getOrCreateAttachKey());
  if (!attachKey) {
    throw new AccountSessionError("ATTACH_KEY_UNSUPPORTED", "Failed to get or create attach key");
  }

  let tunnelClosed = false;
  const tunnel = await openMachineTunnel(params, attachKey, alive, (opened) => {
    const close = () => {
      if (tunnelClosed) return;
      tunnelClosed = true;
      opened.close();
    };
    params.onTunnel?.(close);
    return { transport: opened.transport, close };
  });
  if (!alive() || tunnelClosed) {
    tunnel.close();
    throw connectionClosed();
  }

  try {
    const ws = await tunnel.transport.openWebSocket(params.pathAndQuery, {
      Authorization: `Bearer ${params.deviceToken}`,
    });

    const origClose = ws.close.bind(ws);
    let isCleaningUp = false;
    let isCleanedUp = false;

    const cleanup = () => {
      if (isCleaningUp || isCleanedUp) return;
      isCleaningUp = true;
      try {
        tunnel.close();
      } finally {
        isCleaningUp = false;
        isCleanedUp = true;
      }
    };

    ws.close = (code?: number, reason?: string) => {
      if (isCleaningUp || isCleanedUp) {
        origClose(code, reason);
        return;
      }
      try {
        origClose(code, reason);
      } finally {
        cleanup();
      }
    };

    let userOnClose: ((event: any) => void) | null = null;
    let observedClose: { event: any } | null = null;
    let deliveredClose = false;
    const wsProto = Object.getPrototypeOf(ws);
    const origSetOnClose =
      Object.getOwnPropertyDescriptor(ws, "onclose")?.set ||
      (wsProto ? Object.getOwnPropertyDescriptor(wsProto, "onclose")?.set : undefined);

    if (origSetOnClose) {
      const deliverUserClose = () => {
        if (deliveredClose || !observedClose || !userOnClose) return;
        deliveredClose = true;
        userOnClose(observedClose.event);
      };
      origSetOnClose.call(ws, (event: any) => {
        observedClose = { event };
        cleanup();
        deliverUserClose();
      });
      Object.defineProperty(ws, "onclose", {
        configurable: true,
        enumerable: true,
        get() {
          return userOnClose;
        },
        set(handler: ((event: any) => void) | null) {
          userOnClose = handler;
          // Deferred so an onmessage assigned in the same tick flushes buffered frames first.
          if (observedClose && userOnClose && !deliveredClose) {
            queueMicrotask(deliverUserClose);
          }
        },
      });
    } else {
      let currentHandler = ws.onclose;
      Object.defineProperty(ws, "onclose", {
        configurable: true,
        enumerable: true,
        get() {
          return currentHandler;
        },
        set(handler: ((event: any) => void) | null) {
          currentHandler = (event: any) => {
            cleanup();
            if (handler) handler(event);
          };
        },
      });
      if (currentHandler) {
        ws.onclose = currentHandler;
      }
    }

    return ws;
  } catch (err) {
    tunnel.close();
    throw err;
  }
}

export interface AccountConnection {
  /** Today's route for HTTP: the WebRTC direct path once it is up, else the relay tunnel. */
  readonly transport: TunnelTransport;
  readonly httpTransport: TunnelTransport;
  readonly machine: AccountMachineView;
  readonly deviceToken: string;
  openWebSocket(pathAndQuery: string): Promise<TunnelWebSocket>;
  close(): void;
  /** True once this connection or its tunnel transport has closed (for example a relay idle drop). */
  readonly isClosed: boolean;
  /** The direct-path route and its last reason; null when this connection never upgrades. */
  routeStats(): DirectRouteStats | null;
  subscribeRoute(listener: (stats: DirectRouteStats) => void): () => void;
  /** Applies a changed `ferryx.remote.directPath` setting to this live connection. */
  refreshDirectPath(): void;
}

/** Terminal sockets move to the direct path by reconnecting through their own redial path. */
const TERMINAL_SOCKET_PREFIX = "/api/v1/terminal/";
/** Close code for a relay socket replaced by the direct path (RFC 6455 1012, service restart). */
export const ROUTE_SWITCH_CLOSE_CODE = 1012;
export const ROUTE_SWITCH_CLOSE_REASON = "ROUTE_SWITCH";

export interface OpenAccountDirectLinkParams {
  /** The relay tunnel the offer travels through; the gateway admits it only there (D1.12). */
  relay: Pick<TunnelTransport, "fetchLike">;
  deviceToken: string;
  machine: AccountMachineView;
  attachKey: AttachKeyPair;
  stunServers: readonly string[];
  createPeerConnection?: CreatePeerConnection;
}

/**
 * Opens the WebRTC direct path to an account machine: the offer over the relay tunnel, the
 * DataChannel, the Noise IK attach against the pinned machine key bound to the host's
 * `fxw1|<uuid>` session id, then FXMUX1 so every request and socket shares the one channel.
 */
export async function openAccountDirectLink(params: OpenAccountDirectLinkParams): Promise<DirectLink> {
  const session = await negotiateWebRtcCarrier({
    iceServers: params.stunServers,
    signal: tunnelOfferSignal(params.relay, params.deviceToken),
    createPeerConnection: params.createPeerConnection,
  });
  let mux: Awaited<ReturnType<typeof openTunnelMux>>;
  try {
    const tunnel = await openAccountTunnel({
      carrier: () => session.carrier,
      machineId: params.machine.machineId,
      enrollmentEpoch: String(params.machine.enrollmentEpoch),
      machineAttachPublicKey: params.machine.attachPublicKey,
      localKeyPair: params.attachKey,
      sessionId: session.sessionId,
    });
    mux = await openTunnelMux(tunnel.stream!);
  } catch (error) {
    session.close();
    throw new DirectPathError(
      "attach_failed",
      `direct attach failed: ${error instanceof Error ? error.message : String(error)}`,
      error instanceof TunnelError ? error.code : undefined,
    );
  }
  let http = createTunnelTransport(mux.openChannel());
  const closed = Promise.race([session.closed, mux.closed.then(() => "channel_closed" as const)]);
  return {
    get transport() {
      // A request that timed out closes its channel; the next one gets a fresh channel.
      if (http.isClosed && !mux.isClosed) http = createTunnelTransport(mux.openChannel());
      return http;
    },
    async openWebSocket(pathAndQuery, headers) {
      const channel = createTunnelTransport(mux.openChannel());
      try {
        return await channel.openWebSocket(pathAndQuery, headers);
      } catch (error) {
        channel.close();
        throw error;
      }
    },
    closed,
    close() {
      mux.close();
      session.close();
    },
  };
}

// Hosts that refused `/api/v1/workspace/projects?scope=auto`, keyed by the transport's `fetchLike`.
// A connection's routed transport aliases the relay tunnel it was built on, so both share one answer.
const autoScopeUnsupportedFetch = new WeakSet<object>();
const autoScopeAliases = new WeakMap<object, object>();

function autoScopeKey(transport: Pick<TunnelTransport, "fetchLike">): object {
  return autoScopeAliases.get(transport.fetchLike) ?? transport.fetchLike;
}

export function isAutoScopeUnsupported(transport: Pick<TunnelTransport, "fetchLike">): boolean {
  return autoScopeUnsupportedFetch.has(autoScopeKey(transport));
}

export function markAutoScopeUnsupported(transport: Pick<TunnelTransport, "fetchLike">): void {
  autoScopeUnsupportedFetch.add(autoScopeKey(transport));
}

export function createAccountConnection(params: {
  relayUrl: string;
  accountSessionToken: string;
  machine: AccountMachineView;
  deviceToken: string;
  httpTransport: TunnelTransport;
  httpClose: () => void;
  attachKey?: AttachKeyPair | null;
  /**
   * `false` keeps this connection on the relay. Tests inject a peer factory, or the whole direct
   * path opener when the carrier is not what they exercise.
   */
  directPath?: false | {
    createPeerConnection?: CreatePeerConnection;
    openDirect?: (stunServers: readonly string[]) => Promise<DirectLink>;
  };
}): AccountConnection {
  const openSockets = new Map<TunnelWebSocket, { path: string; direct: boolean }>();
  // Tunnels of sockets still opening: close() reaches them too, so a socket whose upgrade
  // resolves after the connection closed never leaves its tunnel open.
  const pendingTunnels = new Set<() => void>();
  let isClosed = false;

  // The relay HTTP tunnel. It stays open for DIRECT_RELAY_STANDBY_MS after a switch to direct,
  // then closes, and is reopened when the direct path fails or a request needs it.
  let relay: { transport: TunnelTransport; close: () => void } | null = {
    transport: params.httpTransport,
    close: params.httpClose,
  };
  let relayOpening: Promise<{ transport: TunnelTransport; close: () => void }> | null = null;
  let relayReopenFailed = false;
  // The relay dropped the tunnel and no replacement has opened yet. The connection keeps reporting
  // closed meanwhile, as it did while it still held the dead transport, so a resume replaces it.
  let relayDropped = false;
  let standbyTimer: ReturnType<typeof setTimeout> | null = null;

  const clearStandby = () => {
    if (standbyTimer !== null) clearTimeout(standbyTimer);
    standbyTimer = null;
  };

  const reopenRelay = (): Promise<{ transport: TunnelTransport; close: () => void }> => {
    if (isClosed) return Promise.reject(connectionClosed());
    relayOpening ??= (async () => {
      const attachKey = params.attachKey ?? (await getOrCreateAttachKey());
      if (!attachKey) throw new AccountSessionError("ATTACH_KEY_UNSUPPORTED", "Failed to get or create attach key");
      const opened = await openMachineTunnel(params, attachKey, () => !isClosed, (tunnel) => tunnel);
      if (isClosed) {
        opened.close();
        throw connectionClosed();
      }
      relay = opened;
      relayReopenFailed = false;
      relayDropped = false;
      return opened;
    })().then(
      (opened) => {
        relayOpening = null;
        return opened;
      },
      (error: unknown) => {
        relayOpening = null;
        relayReopenFailed = true;
        throw error;
      },
    );
    return relayOpening;
  };

  // Synchronous while the relay is open, so a request is queued in the order it was made. A relay
  // tunnel the relay dropped (idle timeout) is released and reopened instead of failing every
  // later request with STREAM_CLOSED.
  const liveRelay = (): { transport: TunnelTransport; close: () => void } | null => {
    if (relay && relay.transport.isClosed === true) {
      const dead = relay;
      relay = null;
      relayDropped = true;
      dead.close();
    }
    return relay;
  };
  const relayFetch = (pathAndQuery: string, init?: FetchLikeInit) => {
    const open = liveRelay();
    return open
      ? open.transport.fetchLike(pathAndQuery, init)
      : reopenRelay().then((opened) => opened.transport.fetchLike(pathAndQuery, init));
  };

  const onSwitch = (link: DirectLink | null) => {
    clearStandby();
    if (link) {
      standbyTimer = setTimeout(() => {
        standbyTimer = null;
        if (controller?.link !== link || !relay) return;
        const standby = relay;
        relay = null;
        standby.close();
      }, DIRECT_RELAY_STANDBY_MS);
      // Open terminals redial through their own reconnect path, which now dials direct.
      for (const [ws, socket] of Array.from(openSockets)) {
        if (!socket.direct && socket.path.startsWith(TERMINAL_SOCKET_PREFIX)) {
          try {
            ws.close(ROUTE_SWITCH_CLOSE_CODE, ROUTE_SWITCH_CLOSE_REASON);
          } catch {}
        }
      }
      return;
    }
    // Back to the relay: sockets on the lost path close with it and redial over the relay.
    if (!relay && !isClosed) void reopenRelay().catch(() => {});
  };

  const directPath = params.directPath ?? {};
  const controller: DirectUpgradeController | null = directPath === false
    ? null
    : createDirectUpgradeController({
      machineId: params.machine.machineId,
      enabled: () => isDirectPathEnabled(),
      webRtcAvailable: () =>
        directPath.createPeerConnection !== undefined || directPath.openDirect !== undefined || webRtcAvailable(),
      readCapabilities: async () => {
        const response = await relayFetch("/api/v1/capabilities", {
          headers: { Authorization: `Bearer ${params.deviceToken}` },
        });
        if (response.status < 200 || response.status >= 300) {
          throw new TunnelError("CAPABILITIES_UNAVAILABLE", `HTTP ${response.status}`, response.status);
        }
        return parseDirectWebRtcCapabilities(JSON.parse(new TextDecoder().decode(response.body)));
      },
      openDirect: directPath.openDirect ?? (async (stunServers) => {
        const attachKey = params.attachKey ?? (await getOrCreateAttachKey());
        if (!attachKey) throw new DirectPathError("attach_failed", "no attach key");
        return openAccountDirectLink({
          relay: { fetchLike: relayFetch },
          deviceToken: params.deviceToken,
          machine: params.machine,
          attachKey,
          stunServers,
          createPeerConnection: directPath.createPeerConnection,
        });
      }),
      onSwitch,
      publishStats: true,
    });

  const track = (ws: TunnelWebSocket, path: string, direct: boolean): TunnelWebSocket => {
    openSockets.set(ws, { path, direct });
    const prevClose = ws.close.bind(ws);
    let socketClosed = false;
    ws.close = (code?: number, reason?: string) => {
      if (!socketClosed) {
        socketClosed = true;
        openSockets.delete(ws);
      }
      prevClose(code, reason);
    };
    return ws;
  };

  const routed: TunnelTransport = {
    fetchLike(pathAndQuery, init) {
      const link = controller?.link;
      return link ? link.transport.fetchLike(pathAndQuery, init) : relayFetch(pathAndQuery, init);
    },
    openWebSocket(pathAndQuery, headers) {
      const link = controller?.link;
      if (link) return link.openWebSocket(pathAndQuery, headers);
      const open = liveRelay();
      return open
        ? open.transport.openWebSocket(pathAndQuery, headers)
        : reopenRelay().then((opened) => opened.transport.openWebSocket(pathAndQuery, headers));
    },
    close() {
      connection.close();
    },
    get isClosed(): boolean {
      if (isClosed) return true;
      if (controller?.link) return false;
      return relay ? relay.transport.isClosed === true : relayDropped || (relayReopenFailed && relayOpening === null);
    },
  };

  autoScopeAliases.set(routed.fetchLike, autoScopeKey(params.httpTransport));

  const connection: AccountConnection = {
    transport: routed,
    httpTransport: routed,
    machine: params.machine,
    deviceToken: params.deviceToken,
    async openWebSocket(pathAndQuery: string): Promise<TunnelWebSocket> {
      if (isClosed) {
        throw new AccountSessionError("CONNECTION_CLOSED", "Account connection has been closed");
      }
      const link = controller?.link;
      if (link) {
        const ws = await link.openWebSocket(pathAndQuery, { Authorization: `Bearer ${params.deviceToken}` });
        if (isClosed) {
          try {
            ws.close();
          } catch {}
          throw new AccountSessionError("CONNECTION_CLOSED", "Account connection has been closed");
        }
        return track(ws, pathAndQuery, true);
      }
      const pending: { closeTunnel: (() => void) | null } = { closeTunnel: null };
      let ws: TunnelWebSocket;
      try {
        ws = await openAccountWebSocket({
          relayUrl: params.relayUrl,
          accountSessionToken: params.accountSessionToken,
          machine: params.machine,
          deviceToken: params.deviceToken,
          pathAndQuery,
          attachKey: params.attachKey,
          isAlive: () => !isClosed,
          onTunnel: (close) => {
            pending.closeTunnel = close;
            pendingTunnels.add(close);
          },
        });
      } finally {
        if (pending.closeTunnel) pendingTunnels.delete(pending.closeTunnel);
      }
      if (isClosed) {
        // Closed while the upgrade was pending: close() already closed this tunnel.
        try {
          ws.close();
        } catch {}
        throw new AccountSessionError("CONNECTION_CLOSED", "Account connection has been closed");
      }
      return track(ws, pathAndQuery, false);
    },
    close() {
      if (isClosed) return;
      isClosed = true;
      clearStandby();
      controller?.dispose();
      const current = relay;
      relay = null;
      current?.close();
      for (const ws of Array.from(openSockets.keys())) {
        try {
          ws.close();
        } catch {}
      }
      openSockets.clear();
      for (const closeTunnel of Array.from(pendingTunnels)) {
        try {
          closeTunnel();
        } catch {}
      }
      pendingTunnels.clear();
    },
    get isClosed(): boolean {
      return routed.isClosed === true;
    },
    routeStats: () => controller?.stats() ?? null,
    subscribeRoute: (listener) => controller?.subscribe(listener) ?? (() => {}),
    refreshDirectPath: () => controller?.refresh(),
  };
  controller?.start();
  return connection;
}

function hashAccountCacheIdentity(identity: readonly string[]): string {
  return Array.from(sha256(new TextEncoder().encode(JSON.stringify(identity))),
    (byte) => byte.toString(16).padStart(2, "0")).join("");
}

function accountCacheValue(raw: string | null): { value: string | null; intent: boolean } {
  if (raw !== null) {
    try {
      const parsed = JSON.parse(raw);
      if (parsed?.accountCacheIntent === 1 && typeof parsed.id === "string" && typeof parsed.value === "string") {
        return { value: parsed.value, intent: true };
      }
    } catch {}
  }
  return { value: raw, intent: false };
}

type AccountCacheReceipt = { source: string; destination: string; previous: string | null; consumed: boolean };

function accountCacheReceipt(raw: string | null): AccountCacheReceipt | null {
  if (raw === null) return null;
  try {
    const parsed = JSON.parse(raw);
    if (parsed && typeof parsed === "object" && typeof parsed.source === "string" &&
      typeof parsed.destination === "string" && (parsed.previous === null || typeof parsed.previous === "string") &&
      typeof parsed.consumed === "boolean") {
      return parsed;
    }
  } catch {}
  return null;
}

function writeAccountCacheValue(origin: string, key: string, value: string): void {
  const storage = window.localStorage;
  const token = getStoredAccountSessionToken(origin);
  const source = token === null ? key : key.replace(accountCacheScope(origin), hashAccountCacheIdentity(["session", token]));
  const pendingSource = storage.getItem(source);
  const receiptKey = `ferryx.account.cache_migration.${hashAccountCacheIdentity([source])}`;
  const receipt = accountCacheReceipt(storage.getItem(receiptKey));
  const previous = storage.getItem(key);
  const existing = accountCacheValue(previous);
  // An identical write is skipped only where it cannot erase migration knowledge: a
  // pending source must still be written so its fresh intent id marks this destination
  // as edited, which is what stops migration replaying that older source over it.
  if (existing.intent && existing.value === value &&
    (key === source ? receipt?.source !== pendingSource : pendingSource === null)) return;
  // A receipt only records this source generation when it names the exact pending
  // source. A receipt left over from an earlier generation must be rebound: its
  // `previous` snapshot no longer describes this destination, so migration would
  // otherwise replay that older source value over the intent written here.
  if (key !== source && pendingSource !== null && receipt?.source !== pendingSource) {
    storage.setItem(receiptKey, JSON.stringify({ source: pendingSource, destination: key, previous, consumed: false }));
  }
  // crypto.randomUUID throws outside a secure context, and this cache write sits inside a
  // try/catch whose failure silently drops the record: a plain-HTTP origin would then never
  // remember a last target and never clear a stale one. The helper falls back to getRandomValues.
  storage.setItem(key, JSON.stringify({ accountCacheIntent: 1, id: safeRandomUUID(), value }));
}

// The pre-v2 origin-only keys do not identify the writer. Keep those values intact;
// a successful /me today does not establish who selected a pane on this browser before.
// Only the exact session scope may be promoted to its authenticated account.
function migrateAccountSessionCache(origin: string, token: string, accountId: string): void {
  const sourceScope = hashAccountCacheIdentity(["session", token]);
  const destinationScope = hashAccountCacheIdentity(["account", accountId]);
  const encodedOrigin = encodeURIComponent(origin);
  try {
    const storage = window.localStorage;
    const sources: [string, string][] = [];
    const lastSource = `ferryx.account.last_target.v2.${encodedOrigin}.${sourceScope}`;
    const preferredPrefix = `ferryx.account.preferred_session.v2.${encodedOrigin}.${sourceScope}.`;
    for (let index = 0; index < storage.length; index++) {
      const key = storage.key(index);
      if (key === lastSource) {
        sources.push([key, `ferryx.account.last_target.v2.${encodedOrigin}.${destinationScope}`]);
      } else if (key?.startsWith(preferredPrefix)) {
        sources.push([key, `ferryx.account.preferred_session.v2.${encodedOrigin}.${destinationScope}.${key.slice(preferredPrefix.length)}`]);
      }
    }
    for (const [source, destination] of sources) {
      // Receipts bind an exact source generation to one account destination. Persist
      // before copying so a retry cannot replay it over a subsequent account edit.
      if (getStoredAccountSessionToken(origin) !== token || getStoredAccountId(origin) !== accountId) return;
      try {
        const raw = storage.getItem(source);
        if (raw === null) continue;
        const decoded = accountCacheValue(raw);
        const value = decoded.value;
        if (value === null) continue;
        const receiptKey = `ferryx.account.cache_migration.${hashAccountCacheIdentity([source])}`;
        const storedReceipt = storage.getItem(receiptKey);
        let receipt = accountCacheReceipt(storedReceipt);
        if (storedReceipt !== null && receipt === null) {
          // Neither side may be touched: without a trustworthy `previous` snapshot the
          // destination edit cannot be honoured, and dropping the source would discard
          // the pending selection outright.
          console.warn("Ignoring malformed account session cache migration receipt");
          continue;
        }
        if (receipt?.source === raw && receipt.destination !== destination) continue;
        if (receipt === null || receipt.source !== raw) {
          receipt = { source: raw, destination, previous: storage.getItem(destination), consumed: false };
          storage.setItem(receiptKey, JSON.stringify(receipt));
        }
        if (!receipt.consumed) {
          const existing = storage.getItem(destination);
          if ((decoded.intent || receipt.previous === null) && existing === receipt.previous && existing !== value) {
            storage.setItem(destination, value);
          }
          storage.setItem(receiptKey, JSON.stringify({ ...receipt, consumed: true }));
        }
        storage.removeItem(source);
      } catch (err) {
        console.warn("Failed to migrate account session cache", err instanceof Error ? err.message : String(err));
      }
    }
  } catch (err) {
    console.warn("Failed to enumerate account session cache", err instanceof Error ? err.message : String(err));
  }
}

function accountCacheScope(relayUrl: string): string {
  const accountId = getStoredAccountId(relayUrl);
  const token = getStoredAccountSessionToken(relayUrl);
  // Separate identity domains: an account literally named "session:<token>" must
  // never collide with a legacy login. SHA-256 bounds keys without exposing either.
  const identity = accountId !== null ? ["account", accountId]
    : token !== null ? ["session", token] : ["signed-out"];
  return hashAccountCacheIdentity(identity);
}

function makeAccountPreferredSessionKey(relayUrl: string, machineId: string, workspaceId: string, slug?: string | null): string {
  return `ferryx.account.preferred_session.v2.${encodeURIComponent(cleanOrigin(relayUrl))}.${accountCacheScope(relayUrl)}.${encodeURIComponent(machineId)}.${encodeURIComponent(workspaceId)}.${encodeURIComponent(slug ?? "")}`;
}

export function getAccountPreferredSessionId(relayUrl: string, machineId: string, workspaceId: string, slug?: string | null): string | null {
  try {
    const raw = typeof window === "undefined" ? null : accountCacheValue(window.localStorage.getItem(makeAccountPreferredSessionKey(relayUrl, machineId, workspaceId, slug))).value;
    return raw && raw.trim().length > 0 ? raw.trim() : null;
  } catch (err) {
    console.warn("Failed to read account preferred session", err instanceof Error ? err.message : String(err));
    return null;
  }
}

export function setAccountPreferredSessionId(relayUrl: string, machineId: string, workspaceId: string, slug: string | null | undefined, sessionId: string): void {
  try {
    if (typeof window !== "undefined" && window.localStorage) {
      const key = makeAccountPreferredSessionKey(relayUrl, machineId, workspaceId, slug);
      writeAccountCacheValue(relayUrl, key, sessionId);
    }
  } catch (err) {
    console.warn("Failed to set account preferred session", err instanceof Error ? err.message : String(err));
  }
}

export function clearAccountPreferredSessions(): void {
  try {
    if (typeof window !== "undefined" && window.localStorage) {
      const storage = window.localStorage;
      const toRemove: string[] = [];
      for (let i = 0; i < storage.length; i++) {
        const key = storage.key(i);
        if (key && (key.startsWith("ferryx.account.preferred_session.") || key.startsWith("ferryx.account.last_target.") || key.startsWith("ferryx.account.cache_migration."))) {
          toRemove.push(key);
        }
      }
      for (const key of toRemove) {
        storage.removeItem(key);
      }
    }
  } catch (err) {
    console.warn("Failed to clear account preferred sessions", err instanceof Error ? err.message : String(err));
  }
}

export interface AccountLastSelectedTarget {
  machineId: string;
  workspaceId: string;
  worktreeSlug?: string | null;
  worktreeLabel?: string | null;
  worktreePath?: string | null;
  sessionId?: string | null;
}

export interface AccountContinuityPointer {
  machineId: string | null;
  workspaceId: string | null;
  worktreeSlug: string | null;
  sessionId: string | null;
  revision: number;
  updatedAt: number;
}

export async function getAccountContinuity(origin: string, token: string, signal?: AbortSignal): Promise<AccountContinuityPointer | null> {
  const response = await fetchWithTimeout(`${cleanOrigin(origin)}/api/account/v1/continuity`, {
    headers: bearerJson(token),
    signal,
    redirect: "error",
  });
  // A gateway predating this optional endpoint cannot have an account pointer.
  // Authentication, transport and server errors must not trigger the device-local fallback.
  if (response.status === 404) return null;
  if (!response.ok) await throwAccountResponseError(response, "CONTINUITY_READ_FAILED", "Failed to read continuity");
  return parseAccountContinuity(await readJson(response, "Continuity"));
}

export function parseAccountContinuity(value: unknown): AccountContinuityPointer | null {
  if (value === null) return null;
  const row = value as AccountContinuityPointer;
  if (!row || typeof row !== "object" || !Number.isSafeInteger(row.revision) || row.revision < 1 ||
    typeof row.updatedAt !== "number" ||
    ![row.machineId, row.workspaceId, row.worktreeSlug, row.sessionId].every((field) => field === null || (typeof field === "string" && field.length > 0)) ||
    !((row.machineId !== null && row.workspaceId !== null && row.sessionId !== null) ||
      [row.machineId, row.workspaceId, row.worktreeSlug, row.sessionId].every((field) => field === null))) {
    throw new AccountSessionError("INVALID_RESPONSE", "Invalid continuity pointer");
  }
  return row;
}

export async function putAccountContinuity(
  origin: string,
  token: string,
  expectedRevision: number,
  target: { machineId: string; workspaceId: string; worktreeSlug: string | null; sessionId: string },
  signal?: AbortSignal,
): Promise<AccountContinuityPointer> {
  const response = await fetchWithTimeout(`${cleanOrigin(origin)}/api/account/v1/continuity`, {
    method: "PUT",
    headers: bearerJson(token),
    body: JSON.stringify({ expectedRevision, ...target }),
    signal,
    redirect: "error",
  });
  if (response.status === 404) throw new AccountSessionError("CONTINUITY_UNSUPPORTED", "This account server does not support continuity", 404);
  if (!response.ok) await throwAccountResponseError(response, "CONTINUITY_WRITE_FAILED", "Failed to publish continuity");
  const pointer = parseAccountContinuity(await readJson(response, "Continuity"));
  if (!pointer) throw new AccountSessionError("INVALID_RESPONSE", "Missing continuity pointer");
  return pointer;
}

/**
 * The account sidebar long-poll budget. The server parks a `GET ?afterRevision=` for up to 25 s,
 * so the 15 s default would cut every quiet park.
 */
export const ACCOUNT_SIDEBAR_REQUEST_TIMEOUT_MS = 35_000;

/** The account-wide sidebar document (`src-tauri/src/account/sidebar_doc.rs` `SidebarDocument`). */
export interface AccountSidebarDocument {
  schemaVersion: 1;
  projects: AccountProjectEntry[];
  collapsedKeys: string[];
  showWorktrees: boolean | null;
  importedMachines: string[];
}

/** The stored document, or revision 0 with no document before the first write. */
export interface AccountSidebarState {
  revision: number;
  document: AccountSidebarDocument | null;
}

export type AccountSidebarAnswer =
  | { kind: "unsupported" }
  | { kind: "unchanged"; revision: number }
  | ({ kind: "state" } & AccountSidebarState);

export function isStringList(value: unknown): value is string[] {
  return Array.isArray(value) && value.every((item) => typeof item === "string");
}

export function isAccountProjectEntry(value: unknown): value is AccountProjectEntry {
  if (!value || typeof value !== "object" || Array.isArray(value)) return false;
  const row = value as Record<string, unknown>;
  return [row.key, row.machineId, row.workspaceId, row.label].every((field) => typeof field === "string") &&
    (row.remoteHash === undefined || typeof row.remoteHash === "string");
}

export function parseAccountSidebarDocument(value: unknown): AccountSidebarDocument {
  const row = value as Record<string, unknown> | null;
  if (!row || typeof row !== "object" || Array.isArray(row) || row.schemaVersion !== 1 ||
    !Array.isArray(row.projects) || !row.projects.every(isAccountProjectEntry) ||
    !isStringList(row.collapsedKeys) || !isStringList(row.importedMachines) ||
    !(row.showWorktrees === null || typeof row.showWorktrees === "boolean")) {
    throw new AccountSessionError("INVALID_RESPONSE", "Invalid account sidebar document");
  }
  return {
    schemaVersion: 1,
    projects: row.projects.map((project) => ({
      key: project.key, machineId: project.machineId, workspaceId: project.workspaceId, label: project.label,
      ...(project.remoteHash !== undefined ? { remoteHash: project.remoteHash } : {}),
    })),
    collapsedKeys: [...row.collapsedKeys],
    showWorktrees: row.showWorktrees,
    importedMachines: [...row.importedMachines],
  };
}

export function parseAccountSidebarState(value: unknown): AccountSidebarState {
  const row = value as Record<string, unknown> | null;
  if (!row || typeof row !== "object" || !Number.isSafeInteger(row.revision) || (row.revision as number) < 0) {
    throw new AccountSessionError("INVALID_RESPONSE", "Invalid account sidebar revision");
  }
  return {
    revision: row.revision as number,
    document: row.document === null ? null : parseAccountSidebarDocument(row.document),
  };
}

/**
 * Reads the account sidebar. With `afterRevision` the server answers at once when its revision
 * differs and otherwise parks for up to 25 s before answering `{"unchanged":true}`. A server
 * without the route (404) is `unsupported`; every other failure throws.
 */
export async function getAccountSidebar(
  origin: string,
  token: string,
  afterRevision: number | null,
  signal?: AbortSignal,
): Promise<AccountSidebarAnswer> {
  const query = afterRevision === null ? "" : `?afterRevision=${afterRevision}`;
  const response = await fetchWithTimeout(`${cleanOrigin(origin)}/api/account/v1/sidebar${query}`, {
    headers: bearerJson(token),
    signal,
    cache: "no-store",
    redirect: "error",
  }, ACCOUNT_SIDEBAR_REQUEST_TIMEOUT_MS);
  if (response.status === 404) return { kind: "unsupported" };
  if (!response.ok) await throwAccountResponseError(response, "SIDEBAR_READ_FAILED", "Failed to read the account sidebar");
  const data = await readJsonObject(response, "Account sidebar");
  if (data.unchanged === true) {
    if (!Number.isSafeInteger(data.revision) || (data.revision as number) < 0) {
      throw new AccountSessionError("INVALID_RESPONSE", "Invalid account sidebar revision", response.status);
    }
    return { kind: "unchanged", revision: data.revision as number };
  }
  return { kind: "state", ...parseAccountSidebarState(data) };
}

/**
 * Compare-and-set write of the account sidebar. A stale `expectedRevision` throws status 409
 * `SIDEBAR_CONFLICT` whose `details.current` is the stored state; a server without the route
 * throws status 404 `SIDEBAR_UNSUPPORTED`.
 */
export async function putAccountSidebar(
  origin: string,
  token: string,
  expectedRevision: number,
  machineId: string,
  document: AccountSidebarDocument,
  signal?: AbortSignal,
): Promise<AccountSidebarState> {
  const response = await fetchWithTimeout(`${cleanOrigin(origin)}/api/account/v1/sidebar`, {
    method: "PUT",
    headers: bearerJson(token),
    body: JSON.stringify({ expectedRevision, machineId, document }),
    signal,
    cache: "no-store",
    redirect: "error",
  });
  if (response.status === 404) throw new AccountSessionError("SIDEBAR_UNSUPPORTED", "This account server does not support the sidebar", 404);
  if (!response.ok) await throwAccountResponseError(response, "SIDEBAR_WRITE_FAILED", "Failed to write the account sidebar");
  return parseAccountSidebarState(await readJson(response, "Account sidebar"));
}

export function makeAccountLastSelectedTargetKey(relayUrl: string): string {
  return `ferryx.account.last_target.v2.${encodeURIComponent(cleanOrigin(relayUrl))}.${accountCacheScope(relayUrl)}`;
}

export function getAccountLastSelectedTarget(relayUrl: string): AccountLastSelectedTarget | null {
  try {
    if (typeof window === "undefined" || !window.localStorage) return null;
    const raw = accountCacheValue(window.localStorage.getItem(makeAccountLastSelectedTargetKey(relayUrl))).value;
    if (!raw) return null;
    const parsed = JSON.parse(raw);
    if (
      !parsed ||
      typeof parsed !== "object" ||
      typeof parsed.machineId !== "string" ||
      !parsed.machineId ||
      typeof parsed.workspaceId !== "string" ||
      !parsed.workspaceId
    ) {
      return null;
    }
    return {
      machineId: parsed.machineId,
      workspaceId: parsed.workspaceId,
      worktreeSlug: typeof parsed.worktreeSlug === "string" ? parsed.worktreeSlug : null,
      worktreeLabel: typeof parsed.worktreeLabel === "string" ? parsed.worktreeLabel : null,
      ...(typeof parsed.worktreePath === "string" && parsed.worktreePath
        ? { worktreePath: parsed.worktreePath }
        : {}),
      ...(typeof parsed.sessionId === "string" ? { sessionId: parsed.sessionId } : {}),
    };
  } catch (err) {
    console.warn("Failed to read account last selected target", err instanceof Error ? err.message : String(err));
    return null;
  }
}

export function setAccountLastSelectedTarget(relayUrl: string, target: AccountLastSelectedTarget): void {
  try {
    if (typeof window !== "undefined" && window.localStorage) {
      const key = makeAccountLastSelectedTargetKey(relayUrl);
      const value = JSON.stringify(target);
      writeAccountCacheValue(relayUrl, key, value);
    }
  } catch (err) {
    console.warn("Failed to set account last selected target", err instanceof Error ? err.message : String(err));
  }
}

export function clearAccountLastSelectedTarget(relayUrl?: string): void {
  try {
    if (typeof window !== "undefined" && window.localStorage) {
      if (relayUrl) {
        // An explicit empty destination prevents a leftover source (for example
        // after a failed removal) from resurrecting a cleared selection.
        const key = makeAccountLastSelectedTargetKey(relayUrl);
        writeAccountCacheValue(relayUrl, key, "");
      } else {
        const storage = window.localStorage;
        const toRemove: string[] = [];
        for (let i = 0; i < storage.length; i++) {
          const key = storage.key(i);
          if (key && key.startsWith("ferryx.account.last_target.")) {
            toRemove.push(key);
          }
        }
        for (const key of toRemove) {
          storage.removeItem(key);
        }
      }
    }
  } catch (err) {
    console.warn("Failed to clear account last selected target", err instanceof Error ? err.message : String(err));
  }
}

export async function logoutAccountSession(origin: string, token: string): Promise<void> {
  if (!token || !origin) return;
  try {
    const res = await fetchWithTimeout(
      `${cleanOrigin(origin)}/api/account/v1/logout`,
      {
        method: "POST",
        headers: {
          Authorization: `Bearer ${token}`,
        },
      },
      5000,
    );
    if (!res.ok) {
      console.warn(`Account session logout returned HTTP ${res.status}`);
    }
  } catch (err) {
    console.warn("Account session logout request failed", err instanceof Error ? err.message : String(err));
  }
}


export const ACCOUNT_CONFIRMATION_MISMATCH = "CONFIRMATION_MISMATCH";
export const ACCOUNT_SUBSCRIPTION_ACTIVE = "SUBSCRIPTION_ACTIVE";

/**
 * Permanently deletes the signed-in account. `confirmEmail` must equal the account email.
 * Failures throw AccountSessionError with the server's code: CONFIRMATION_MISMATCH (400),
 * SUBSCRIPTION_ACTIVE (409), UNAUTHORIZED (401), else DELETE_ACCOUNT_FAILED.
 */
export async function deleteAccount(origin: string, sessionToken: string, confirmEmail: string): Promise<void> {
  const res = await fetchWithTimeout(`${cleanOrigin(origin)}/api/account/v1/account/delete`, {
    method: "POST",
    headers: bearerJson(sessionToken),
    body: JSON.stringify({ confirmEmail }),
  });
  if (!res.ok) await throwAccountResponseError(res, "DELETE_ACCOUNT_FAILED", "Failed to delete account");
  const data = await readJsonObject(res, "Delete account");
  if (data.deleted !== true) {
    throw new AccountSessionError("INVALID_RESPONSE", "Delete account response did not confirm deletion", res.status);
  }
}
