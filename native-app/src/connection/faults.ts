import type { Fault, FaultCode, PlanLimit } from "./types";

/** A typed failure of this layer. The message is for logs only. */
export class ConnectionError extends Error {
  override readonly name = "ConnectionError";
  constructor(
    readonly code: string,
    message: string,
    readonly status?: number,
    readonly retryAfterSeconds?: number,
    /** What the service added to its refusal. */
    readonly details?: Readonly<Record<string, unknown>>,
  ) {
    super(message);
  }
}

const CODES: Readonly<Record<string, FaultCode>> = {
  MACHINE_KEY_CHANGED: "MACHINE_KEY_CHANGED",
  ACCOUNT_MISMATCH: "ACCOUNT_MISMATCH",
  PLAN_LIMIT: "PLAN_LIMIT",
  PLAN_LIMIT_REACHED: "PLAN_LIMIT",
  REMOTE_SUSPENDED: "PLAN_LIMIT",
  RATE_LIMITED: "RATE_LIMITED",
  DIRECT_ROUTE_UNAVAILABLE: "DIRECT_ROUTE_UNAVAILABLE",
  MACHINE_OFFLINE: "MACHINE_OFFLINE",
  MACHINE_NOT_FOUND: "MISSING_MACHINE",
  MACHINE_REVOKED: "MISSING_MACHINE",
  HOST_UNKNOWN: "MISSING_MACHINE",
  MISSING_MACHINE: "MISSING_MACHINE",
  REPAIR_REQUIRED: "REPAIR_REQUIRED",
  E2E_REQUIRED: "REPAIR_REQUIRED",
  DEVICE_REVOKED: "REPAIR_REQUIRED",
  // The computer finished the handshake but does not know this phone's key.
  UNAUTHENTICATED: "REPAIR_REQUIRED",
  PAIRING_REFUSED: "REPAIR_REQUIRED",
  ATTACH_STORE_FAILED: "ATTACH_STORE_FAILED",
  // None of these changes by asking again: one side speaks what the other does not.
  ALLOCATE_SESSION_NOT_FOUND: "UPDATE_REQUIRED",
  INVALID_RELAY_ORIGIN: "UPDATE_REQUIRED",
  INVALID_REQUEST: "UPDATE_REQUIRED",
  SCHEMA_INCOMPATIBLE: "UPDATE_REQUIRED",
  E2E_UNSUPPORTED: "UPDATE_REQUIRED",
  UPDATE_REQUIRED: "UPDATE_REQUIRED",
  UNSUPPORTED: "UPDATE_REQUIRED",
  DAEMON_UPDATE_REQUIRED: "UPDATE_REQUIRED",
  DAEMON_UPGRADE_REQUIRED: "UPDATE_REQUIRED",
};

function planOf(code: unknown, details: unknown): PlanLimit {
  const { plan, limit, used, graceEndsAt, stoppedAt } = (details ?? {}) as Record<string, unknown>;
  const numbers = Object.entries({ limit, used, graceEndsAt, stoppedAt }).filter(([, value]) => Number.isSafeInteger(value) && Number(value) >= 0);
  return { suspended: code === "REMOTE_SUSPENDED", ...(typeof plan === "string" && plan ? { plan } : {}), ...Object.fromEntries(numbers) };
}

/** The one reason an error stands for. Anything unknown is a transport error, which is retried. */
export function faultOf(error: unknown): Fault {
  const { code, status, retryAfterSeconds, details } = (error ?? {}) as Partial<Record<"code" | "status" | "retryAfterSeconds" | "details", unknown>>;
  const known = typeof code === "string" ? CODES[code] : undefined;
  const wait = typeof retryAfterSeconds === "number" && retryAfterSeconds > 0 ? { retryAfterSeconds } : {};
  if (known === "RATE_LIMITED" || (known === undefined && status === 429)) return { code: "RATE_LIMITED", ...wait };
  if (known === "PLAN_LIMIT") return { code: known, plan: planOf(code, details) };
  if (known) return { code: known };
  // A proxy in between also answers 401 and uses the word; only the service says both.
  if (code === "UNAUTHORIZED" && status === 401) return { code: "UNAUTHORIZED" };
  if (status === 402) return { code: "PLAN_LIMIT", plan: planOf(code, details) };
  if (status === 403) return { code: "ACCOUNT_MISMATCH" };
  return { code: "TRANSPORT_ERROR", ...wait };
}

/** Faults that waiting can end. Every other one needs the person, so it is never retried alone. */
export function isTransient({ code }: Fault): boolean {
  return code === "TRANSPORT_ERROR" || code === "MACHINE_OFFLINE" || code === "RATE_LIMITED" || code === "ATTACH_STORE_FAILED";
}
