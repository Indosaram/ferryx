// Losing touch with the supervisor, or its move to another computer, is never told to the person as
// an error: every surface shows one reconnecting spinner and keeps asking until it answers. This
// is where a refusal is recognised as that, by its code and never by its text.
import { useEffect, useRef } from "react";

import { tr } from "../mail/app/i18n/language";

const CONNECTION_CODES: ReadonlySet<string> = new Set([
  "DAEMON_UNAVAILABLE",
  "HOLDER_UNREACHABLE",
  "HOST_UNAVAILABLE",
  "MACHINE_OFFLINE",
  "MEMORY_UNAVAILABLE",
  "MHC_NOT_RUNNING",
  "NETWORK_ERROR",
  "OFFLINE",
  "PAIRED_HOST_UNAVAILABLE",
  "PAIRED_PROXY_UNAVAILABLE",
  "STALE_SUPERVISOR_FENCE",
  "SUPERVISOR_HOLDER_OUTDATED",
  "SUPERVISOR_HOLDER_REPAIR_REQUIRED",
  "SUPERVISOR_HOLDER_UNREACHABLE",
  "SUPERVISOR_HUB_NOT_STARTED",
  "SUPERVISOR_HUB_STARTING",
  "SUPERVISOR_LEASE_LOST",
  "SUPERVISOR_MOVE_PENDING",
  "SUPERVISOR_NOT_HOLDER",
  "SUPERVISOR_NOT_HOSTED",
  "SUPERVISOR_RELAY_UNREACHABLE",
  "SUPERVISOR_STANDBY",
  "SUPERVISOR_SWITCHING",
  "SUPERVISOR_UNAVAILABLE",
  "TIMEOUT",
  "TRANSPORT_ERROR",
  "UNREACHABLE",
  // A route that answered without a refusal of its own.
  "HTTP_500",
  "HTTP_502",
  "HTTP_503",
  "HTTP_504",
]);

/** Whether `error` only says that the supervisor is out of touch or moving; waiting is the answer. */
export function isSupervisorConnectionFailure(error: unknown): boolean {
  const code = error && typeof error === "object" ? (error as { readonly code?: unknown }).code : null;
  return typeof code === "string" && CONNECTION_CODES.has(code);
}

const UPDATE_REQUIRED_CODES: ReadonlySet<string> = new Set([
  "SUPERVISOR_HOLDER_OUTDATED",
  "DAEMON_UPDATE_REQUIRED",
  "DAEMON_UPGRADE_REQUIRED",
  "SSH_DAEMON_UPGRADE_REQUIRED",
  "UPDATE_REQUIRED",
]);

const REPAIR_REQUIRED_CODES: ReadonlySet<string> = new Set([
  "SUPERVISOR_HOLDER_REPAIR_REQUIRED",
  "REPAIR_REQUIRED",
  "RD_REPAIR_REQUIRED",
]);

export type SupervisorActionNeeded = {
  readonly kind: "update" | "pair";
  readonly hostLabel: string | null;
};

function readActionHostLabel(error: object): string | null {
  const details = (error as { readonly details?: unknown }).details;
  if (!details || typeof details !== "object") return null;
  const record = details as Record<string, unknown>;
  for (const key of ["hostLabel", "host_label", "computerLabel", "machineLabel", "holderLabel", "label", "name"]) {
    const value = record[key];
    if (typeof value === "string" && value.trim().length > 0) return value.trim();
  }
  return null;
}

/** Recognises refusals that waiting cannot fix: the supervisor's computer needs an update or a fresh pairing. */
export function supervisorActionNeeded(error: unknown): SupervisorActionNeeded | null {
  if (!error || typeof error !== "object") return null;
  const record = error as { readonly code?: unknown; readonly details?: unknown };
  const code = typeof record.code === "string" ? record.code : null;
  if (code && UPDATE_REQUIRED_CODES.has(code)) return { kind: "update", hostLabel: readActionHostLabel(record) };
  if (code && REPAIR_REQUIRED_CODES.has(code)) return { kind: "pair", hostLabel: readActionHostLabel(record) };
  return null;
}

/** Plain one-sentence instruction for an action that waiting cannot fix. */
export function supervisorActionText(action: SupervisorActionNeeded): string {
  const target = action.hostLabel ?? tr("the supervisor's computer", "수퍼바이저 컴퓨터");
  return action.kind === "update"
    ? tr(`Update Ferryx on ${target}.`, `${target}에서 Ferryx를 업데이트하세요.`)
    : tr(`Pair ${target} again.`, `${target}을(를) 다시 페어링하세요.`);
}

/** The only words a person reads while the supervisor is out of touch. */
export function reconnectingText(): string {
  return tr("Reconnecting…", "다시 연결하는 중…");
}

/** How long after an unanswered read the next one starts. */
export const RECONNECT_RETRY_MS = 3_000;
const RECONNECT_RETRY_MAX_MS = 30_000;

/** Repeats `attempt` while `active` with capped backoff, each one after the last has settled so a slow answer still lands. */
export function useReconnectRetry(active: boolean, attempt: () => Promise<unknown>): void {
  const attemptRef = useRef(attempt);
  attemptRef.current = attempt;
  useEffect(() => {
    if (!active) return;
    let timer: ReturnType<typeof setTimeout> | undefined;
    let stopped = false;
    let attemptIndex = 0;
    const next = () => {
      if (stopped) return;
      const delay = Math.min(RECONNECT_RETRY_MS * 2 ** Math.min(attemptIndex, 4), RECONNECT_RETRY_MAX_MS);
      attemptIndex += 1;
      timer = setTimeout(() => void attemptRef.current().then(next, next), delay);
    };
    next();
    return () => {
      stopped = true;
      clearTimeout(timer);
    };
  }, [active]);
}
