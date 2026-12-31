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

/** The only words a person reads while the supervisor is out of touch. */
export function reconnectingText(): string {
  return tr("Reconnecting…", "다시 연결하는 중…");
}

/** How long after an unanswered read the next one starts. */
export const RECONNECT_RETRY_MS = 3_000;

/** Repeats `attempt` while `active`, each one after the last has settled so a slow answer still lands. */
export function useReconnectRetry(active: boolean, attempt: () => Promise<unknown>): void {
  const attemptRef = useRef(attempt);
  attemptRef.current = attempt;
  useEffect(() => {
    if (!active) return;
    let timer: ReturnType<typeof setTimeout> | undefined;
    let stopped = false;
    const next = () => {
      if (stopped) return;
      timer = setTimeout(() => void attemptRef.current().then(next, next), RECONNECT_RETRY_MS);
    };
    next();
    return () => {
      stopped = true;
      clearTimeout(timer);
    };
  }, [active]);
}
