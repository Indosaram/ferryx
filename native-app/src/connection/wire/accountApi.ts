// The account calls a connection needs: the computer list, one grant, the relay session and the
// pointer to the last session. They are missing in packages/remote-core, because the current app
// still keeps them next to its browser storage (ui/src/remote/accountSession.ts).
import { accountHomeRelayRoute, homeRelayOf, normalizeAccountOrigin } from "../../../../packages/remote-core/src/homeRelay";
import type { ClockPort, FetchPort } from "../../../../packages/remote-core/src/ports";

import { ConnectionError } from "../faults";
import type { AccountSession, ContinuityPointer, SessionTarget } from "../types";

export const ACCOUNT_REQUEST_TIMEOUT_MS = 15_000;

export interface ApiPorts {
  fetch: FetchPort;
  clock: ClockPort;
}

export interface AccountComputer {
  machineId: string;
  machineRecordId: string;
  enrollmentEpoch: string;
  relayOrigin?: string;
  online: boolean;
  /** For the machine list: what people call it, its system and when it was there last, in seconds since 1970. */
  name?: string;
  platform?: string;
  lastSeenAt?: number;
}

export interface Grant {
  pairingToken: string;
  machineAttachPublicKey: string;
  relayOrigin?: string;
}

type Json = Record<string, unknown>;

const isObject = (value: unknown): value is Json => typeof value === "object" && value !== null && !Array.isArray(value);
const text = (value: unknown): string | undefined => (typeof value === "string" && value.trim() ? value.trim() : undefined);

function seconds(value: unknown): number | undefined {
  const number = typeof value === "string" ? Number(value) : value;
  return typeof number === "number" && Number.isFinite(number) && number > 0 ? Math.ceil(number) : undefined;
}

/** The typed error of a refused answer. The server's sentence stays out of it. */
export async function refusal(response: Response, fallback: string): Promise<ConnectionError> {
  const body = await response.text().catch(() => "");
  let data: Json = {};
  try {
    const parsed: unknown = JSON.parse(body);
    if (isObject(parsed)) data = parsed;
  } catch {
    // A relay that no longer knows the computer answers in plain text.
    if (response.status === 404 && /unknown host/i.test(body)) data = { code: "HOST_UNKNOWN" };
  }
  const details = isObject(data.details) ? data.details : {};
  // A home relay without this endpoint is passed over for the canonical one by this code.
  const untyped = fallback === "ALLOCATE_SESSION_FAILED" && response.status === 404 ? "ALLOCATE_SESSION_NOT_FOUND" : fallback;
  let code = text(data.code) ?? untyped;
  // Only the service ends a session, and it does so with 401.
  if (code === "UNAUTHORIZED" && response.status !== 401) code = fallback;
  const retryAfter = seconds(response.headers?.get("retry-after")) ?? seconds(details.retryAfterSeconds) ?? seconds(details.retryAfter);
  return new ConnectionError(code, `${fallback} (${response.status})`, response.status, retryAfter, details);
}

/** An origin a session token may go to. */
export function accountOrigin(session: AccountSession): string {
  const origin = normalizeAccountOrigin(session.origin);
  if (!origin) throw new ConnectionError("INVALID_RELAY_ORIGIN", "the account origin is not https");
  return origin;
}

export async function request(ports: ApiPorts, url: string, init: RequestInit): Promise<Response> {
  const abort = new AbortController();
  const stop = () => abort.abort();
  let late = false;
  const cancel = ports.clock.after(ACCOUNT_REQUEST_TIMEOUT_MS, () => {
    late = true;
    stop();
  });
  if (init.signal?.aborted) stop();
  init.signal?.addEventListener("abort", stop, { once: true });
  try {
    return await ports.fetch(url, { ...init, signal: abort.signal, redirect: "error" });
  } catch (error) {
    if (late) throw new ConnectionError("REQUEST_TIMEOUT", "the account service did not answer in time");
    throw error;
  } finally {
    cancel();
    init.signal?.removeEventListener("abort", stop);
  }
}

async function call(ports: ApiPorts, session: AccountSession, path: string, what: string, init: RequestInit = {}): Promise<unknown> {
  const response = await request(ports, `${accountOrigin(session)}${path}`, {
    ...init,
    headers: { Authorization: `Bearer ${session.token}`, ...(init.body ? { "Content-Type": "application/json" } : {}) },
  });
  if (!response.ok) throw await refusal(response, what);
  return response.json().catch(() => {
    throw new ConnectionError("INVALID_RESPONSE", `${what}: the answer is not JSON`, response.status);
  });
}

const malformed = (what: string) => new ConnectionError("INVALID_RESPONSE", `${what}: the answer is malformed`);

/** Remembers the home relay of a computer as the canonical relay names it. */
function noteHome(session: AccountSession, machineId: string, answer: Json, relayOrigin: string | undefined): void {
  const origin = accountOrigin(session);
  accountHomeRelayRoute(origin, machineId).answered(homeRelayOf(answer, relayOrigin ?? origin));
}

function relayOriginOf(answer: Json, what: string): string | undefined {
  if (answer.relayOrigin === undefined || answer.relayOrigin === null || answer.relayOrigin === "") return undefined;
  const origin = normalizeAccountOrigin(answer.relayOrigin as string);
  if (!origin) throw malformed(what);
  return origin;
}

export async function listComputers(ports: ApiPorts, session: AccountSession, signal?: AbortSignal): Promise<AccountComputer[]> {
  const rows = await call(ports, session, "/api/account/v1/machines", "LIST_MACHINES_FAILED", { signal });
  if (!Array.isArray(rows)) throw malformed("LIST_MACHINES_FAILED");
  return rows.map((row: unknown) => {
    if (!isObject(row)) throw malformed("LIST_MACHINES_FAILED");
    const machineId = text(row.machineId);
    const machineRecordId = text(row.machineRecordId);
    if (!machineId || !machineRecordId || row.enrollmentEpoch === undefined || row.enrollmentEpoch === null) throw malformed("LIST_MACHINES_FAILED");
    const relayOrigin = relayOriginOf(row, "LIST_MACHINES_FAILED");
    noteHome(session, machineId, row, relayOrigin);
    const shown = { name: text(row.displayName), platform: text(row.platform), lastSeenAt: seconds(row.lastSeenAt) };
    return { machineId, machineRecordId, enrollmentEpoch: String(row.enrollmentEpoch), relayOrigin, online: row.online !== false, ...shown };
  });
}

/** Answers this young serve every connection that asks. */
const LIST_FRESH_MS = 5_000;

/**
 * The computer list of the account in use, read once for all connections that want it at about the
 * same time. One that gives up does not take the answer from the others.
 */
export function createComputerList(ports: ApiPorts) {
  let last: { session: AccountSession; at: number; rows: Promise<AccountComputer[]> } | null = null;
  return async (session: AccountSession, signal: AbortSignal, fresh = false): Promise<AccountComputer[]> => {
    const now = ports.clock.now();
    if (fresh || !last || last.session.token !== session.token || last.session.origin !== session.origin || now - last.at >= LIST_FRESH_MS) {
      const mine = { session, at: now, rows: listComputers(ports, session) };
      last = mine;
      mine.rows.then(
        () => void (mine.at = ports.clock.now()),
        () => {
          if (last === mine) last = null;
        },
      );
    }
    const { rows } = last;
    signal.throwIfAborted();
    return new Promise((resolve, reject) => {
      const stop = () => reject(signal.reason);
      signal.addEventListener("abort", stop, { once: true });
      rows.then(resolve, reject).finally(() => signal.removeEventListener("abort", stop));
    });
  };
}

/** Asks for one pairing of this phone with a computer of the account. */
export async function requestGrant(
  ports: ApiPorts,
  session: AccountSession,
  computer: AccountComputer,
  attachPublicKey: string,
  signal?: AbortSignal,
): Promise<Grant> {
  const answer = await call(ports, session, `/api/account/v1/machines/${encodeURIComponent(computer.machineRecordId)}/grants`, "GRANT_FAILED", {
    method: "POST",
    signal,
    body: JSON.stringify({
      machineRecordId: computer.machineRecordId,
      enrollmentEpoch: computer.enrollmentEpoch,
      deviceLabel: session.deviceName,
      installationId: session.installationId,
      grantScope: "machine",
      attachPublicKey,
    }),
  });
  if (!isObject(answer)) throw malformed("GRANT_FAILED");
  const pairingToken = text(answer.pairingToken);
  const machineAttachPublicKey = text(answer.machineAttachPublicKey);
  if (!pairingToken || !machineAttachPublicKey) throw malformed("GRANT_FAILED");
  const relayOrigin = relayOriginOf(answer, "GRANT_FAILED");
  noteHome(session, computer.machineId, answer, relayOrigin);
  return { pairingToken, machineAttachPublicKey, relayOrigin };
}

function pointerOf(value: unknown): ContinuityPointer | null {
  if (value === null) return null;
  if (!isObject(value) || !Number.isSafeInteger(value.revision) || (value.revision as number) < 1) throw malformed("CONTINUITY");
  const field = (name: string) => {
    const item = value[name];
    if (item !== null && !text(item)) throw malformed("CONTINUITY");
    return item as string | null;
  };
  const pointer = { machineId: field("machineId"), workspaceId: field("workspaceId"), worktreeSlug: field("worktreeSlug"), sessionId: field("sessionId") };
  const named = [pointer.machineId, pointer.workspaceId, pointer.sessionId].filter((item) => item !== null).length;
  if (named !== 3 && (named !== 0 || pointer.worktreeSlug !== null)) throw malformed("CONTINUITY");
  return { ...pointer, revision: value.revision as number };
}

/** The last session of the account; null when there is none or the service has no such record. */
export async function readContinuity(ports: ApiPorts, session: AccountSession, signal?: AbortSignal): Promise<ContinuityPointer | null> {
  try {
    return pointerOf(await call(ports, session, "/api/account/v1/continuity", "CONTINUITY_READ_FAILED", { signal }));
  } catch (error) {
    if (error instanceof ConnectionError && error.status === 404) return null;
    throw error;
  }
}

export async function writeContinuity(
  ports: ApiPorts,
  session: AccountSession,
  expectedRevision: number,
  target: SessionTarget,
  signal?: AbortSignal,
): Promise<ContinuityPointer> {
  const body = JSON.stringify({ expectedRevision, ...target });
  const pointer = pointerOf(await call(ports, session, "/api/account/v1/continuity", "CONTINUITY_WRITE_FAILED", { method: "PUT", body, signal }));
  if (!pointer) throw malformed("CONTINUITY_WRITE_FAILED");
  return pointer;
}
