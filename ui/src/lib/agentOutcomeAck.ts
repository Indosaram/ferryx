import { noteAck } from "./recoveryPerf";
import { acknowledgeAgentOutcome, isStructuredIpcError } from "./tauri";

const KEYS_PER_SESSION = 8;
const RETRY_BASE_MS = 2_000;
const MAX_ATTEMPTS = 5;

type AckState = "inflight" | "done" | "stopped";

let sessions = new Map<string, Map<string, AckState>>();
const retryTimers = new Set<ReturnType<typeof setTimeout>>();

/**
 * Identifies one agent outcome: the daemon episode when known, else the outcome and its completion
 * time. `null` means there is no outcome to acknowledge.
 */
export function agentOutcomeKey(input: {
  episodeId?: string | null;
  outcome?: string | null;
  completedAtMs?: number | null;
}): string | null {
  if (input.episodeId) return input.episodeId;
  if (input.outcome && input.completedAtMs != null) return `${input.outcome}:${input.completedAtMs}`;
  return null;
}

function setState(backendSessionId: string, key: string, state: AckState): void {
  // An evicted key stays evicted: a late result must not push out a newer outcome.
  const keys = sessions.get(backendSessionId);
  if (keys?.has(key)) keys.set(key, state);
}

function send(backendSessionId: string, key: string, episodeId: string | null | undefined, attempt: number): void {
  noteAck(backendSessionId, "sent");
  let pending: Promise<void>;
  try {
    pending = Promise.resolve(acknowledgeAgentOutcome(backendSessionId, episodeId));
  } catch (error) {
    // A missing native bridge throws synchronously; it is retried like any other transient failure.
    pending = Promise.reject(error);
  }
  pending.then(
    () => {
      noteAck(backendSessionId, "ok");
      setState(backendSessionId, key, "done");
    },
    (error: unknown) => {
      const code = isStructuredIpcError(error) ? error.code : undefined;
      noteAck(backendSessionId, "error", code);
      if (code === "SESSION_NOT_FOUND" || attempt >= MAX_ATTEMPTS) {
        setState(backendSessionId, key, "stopped");
        return;
      }
      const timer = setTimeout(() => {
        retryTimers.delete(timer);
        send(backendSessionId, key, episodeId, attempt + 1);
      }, RETRY_BASE_MS * 2 ** (attempt - 1));
      retryTimers.add(timer);
    },
  );
}

/**
 * Tells the daemon the user has seen this outcome, once per `key`: repeat calls for an outcome that
 * is sent, acknowledged or given up on are skipped. A transient failure retries after 2, 4, 8 and
 * 16 s; a session the daemon no longer knows is not retried.
 */
export function acknowledgeOutcomeOnce(backendSessionId: string, key: string | null, episodeId?: string | null): void {
  if (key === null) return;
  let keys = sessions.get(backendSessionId);
  if (keys?.has(key)) {
    noteAck(backendSessionId, "skipped");
    return;
  }
  if (!keys) {
    keys = new Map();
    sessions.set(backendSessionId, keys);
  }
  keys.set(key, "inflight");
  if (keys.size > KEYS_PER_SESSION) keys.delete(keys.keys().next().value as string);
  send(backendSessionId, key, episodeId, 1);
}

export function resetAgentOutcomeAcksForTest(): void {
  for (const timer of retryTimers) clearTimeout(timer);
  retryTimers.clear();
  sessions = new Map();
}
