// The account service as the account and machine screens use it. Every failure is a ConnectionError
// with the code of the service; no sentence of the server reaches a screen.
import { ConnectionError } from "../../connection/faults";
import type { AccountSession } from "../../connection/types";
import { type AccountComputer, listComputers, refusal, request, type ServicePorts } from "./wire";

export type { AccountComputer, ServicePorts } from "./wire";

export const DEFAULT_ORIGIN = "https://relay.ferryx.dev";

export type LoginAnswer = { status: "pending" } | { status: "approved"; token: string; accountId: string; email: string | null };

/** What the plan allows. Times are seconds since 1970. */
export type Entitlement = { plan: string; status: string; limit?: number; used?: number; graceEndsAt?: number };

/** A computer that asks to join the account. */
export type JoinRequest = { requestId: string; machineId: string; name: string; platform: string; address: string; expiresAt: number };

type Json = Record<string, unknown>;
const text = (value: unknown): string | undefined => (typeof value === "string" && value.trim() ? value.trim() : undefined);
const count = (value: unknown): number | undefined => (typeof value === "number" && Number.isInteger(value) && value >= 0 ? value : undefined);

export type AccountService = ReturnType<typeof createAccountService>;

export function createAccountService(ports: ServicePorts) {
  async function call(url: string, what: string, init: RequestInit): Promise<Response> {
    const response = await request(ports, url, init);
    if (!response.ok) throw await refusal(response, what);
    return response;
  }

  async function json(response: Response, what: string): Promise<Json> {
    const body: unknown = await response.json().catch(() => null);
    if (typeof body !== "object" || body === null || Array.isArray(body)) throw malformed(what);
    return body as Json;
  }

  const malformed = (what: string) => new ConnectionError("INVALID_RESPONSE", `${what}: the answer is malformed`);
  const post = (body: Json, token?: string): RequestInit => ({
    method: "POST",
    headers: { "Content-Type": "application/json", ...(token ? { Authorization: `Bearer ${token}` } : {}) },
    body: JSON.stringify(body),
  });
  const at = (session: AccountSession, path: string) => `${session.origin}/api/account/v1${path}`;
  const decide = async (session: AccountSession, { requestId }: Pick<JoinRequest, "requestId">, userCode: string, verb: "approve" | "deny") => {
    await call(at(session, `/machine-requests/${encodeURIComponent(requestId)}/${verb}`), "MACHINE_REQUEST_FAILED", post({ userCode }, session.token));
  };

  return {
    /** Mails a sign-in link. The handle is what `pollLogin` asks about. */
    async requestLogin(origin: string, email: string): Promise<string> {
      const what = "LOGIN_REQUEST_FAILED";
      const { loginHandle } = await json(await call(`${origin}/api/account/v1/login/request`, what, post({ email })), what);
      if (typeof loginHandle !== "string" || loginHandle === "") throw malformed(what);
      return loginHandle;
    },

    /** Whether the link was confirmed in a browser. The service gives the session out once. */
    async pollLogin(origin: string, loginHandle: string): Promise<LoginAnswer> {
      const what = "LOGIN_POLL_FAILED";
      const answer = await json(await call(`${origin}/api/account/v1/login/poll`, what, post({ loginHandle })), what);
      if (answer.status === "pending") return { status: "pending" };
      const token = text(answer.token);
      const accountId = text(answer.accountId);
      if (answer.status !== "approved" || !token || !accountId) throw malformed(what);
      return { status: "approved", token, accountId, email: text(answer.email) ?? null };
    },

    async logout(session: AccountSession): Promise<void> {
      await call(at(session, "/logout"), "LOGOUT_FAILED", { method: "POST", headers: { Authorization: `Bearer ${session.token}` } });
    },

    /** Deletes the account for good. The service compares `confirmEmail` with its own address. */
    async deleteAccount(session: AccountSession, confirmEmail: string): Promise<void> {
      const what = "DELETE_ACCOUNT_FAILED";
      const { deleted } = await json(await call(at(session, "/account/delete"), what, post({ confirmEmail }, session.token)), what);
      if (deleted !== true) throw malformed(what);
    },

    async entitlement(session: AccountSession): Promise<Entitlement> {
      const what = "ENTITLEMENT_FAILED";
      const answer = await json(await call(at(session, "/billing/entitlement"), what, { headers: { Authorization: `Bearer ${session.token}` } }), what);
      const [plan, status] = [text(answer.plan), text(answer.status)];
      if (!plan || !status) throw malformed(what);
      return { plan, status, limit: count(answer.machineLimit), used: count(answer.machinesUsed), graceEndsAt: count(answer.graceEndsAt) };
    },

    computers: (session: AccountSession, signal?: AbortSignal): Promise<AccountComputer[]> => listComputers(ports, session, signal),

    async findRequest(session: AccountSession, userCode: string): Promise<JoinRequest> {
      const what = "MACHINE_REQUEST_LOOKUP_FAILED";
      const found = await json(await call(at(session, "/machine-requests/lookup"), what, post({ userCode }, session.token)), what);
      const [requestId, machineId, expiresAt] = [text(found.requestId), text(found.machineId), count(found.expiresAt)];
      if (!requestId || !machineId || expiresAt === undefined) throw malformed(what);
      return { requestId, machineId, expiresAt, name: text(found.displayName) ?? machineId, platform: text(found.platform) ?? "", address: text(found.requesterIp) ?? "" };
    },

    approve: (session: AccountSession, found: JoinRequest, userCode: string) => decide(session, found, userCode, "approve"),
    deny: (session: AccountSession, found: JoinRequest, userCode: string) => decide(session, found, userCode, "deny"),
  };
}
