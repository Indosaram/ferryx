import type { TerminalActivity } from "./activity";
import { noteAck } from "./recoveryPerf";
import { acknowledgeAgentOutcome, isStructuredIpcError } from "./tauri";

const KEYS_PER_SESSION = 8;
const RETRY_BASE_MS = 2_000;
const MAX_ATTEMPTS = 5;

type AckState = "inflight" | "done" | "stopped";

/** One acknowledgement round for a key. Its identity is the round's token: a late result only
 * touches the map while the map still holds this same round. */
type AckRound = { state: AckState };

let sessions = new Map<string, Map<string, AckRound>>();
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

/**
 * Identifies an outcome the user may not have seen when the activity carries no daemon key (screen-rule
 * activity has no episode or completion time). Used as the fallback to [`agentOutcomeKey`].
 */
export function localOutcomeAckKey(activity: TerminalActivity | undefined): string | null {
  if (!activity) return null;
  const unseen = activity.state === "done" || activity.state === "waiting" || activity.failed === true || activity.outcome != null;
  return unseen ? `local:${activity.state}:${activity.outcome ?? ""}:${activity.episodeAtMs ?? ""}` : null;
}

function isCurrent(backendSessionId: string, key: string, round: AckRound): boolean {
  // An evicted or replaced round is stale: its late result must not touch a newer round's entry.
  return sessions.get(backendSessionId)?.get(key) === round;
}

function send(
  backendSessionId: string,
  key: string,
  round: AckRound,
  episodeId: string | null | undefined,
  attempt: number,
): void {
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
      if (isCurrent(backendSessionId, key, round)) round.state = "done";
    },
    (error: unknown) => {
      const code = isStructuredIpcError(error) ? error.code : undefined;
      noteAck(backendSessionId, "error", code);
      if (code === "SESSION_NOT_FOUND") {
        if (isCurrent(backendSessionId, key, round)) round.state = "stopped";
        return;
      }
      if (attempt >= MAX_ATTEMPTS) {
        // Give up this round but forget the key, so a later focus or input starts one new round.
        // Only this round's entry: a key evicted and added again belongs to a newer round.
        if (isCurrent(backendSessionId, key, round)) sessions.get(backendSessionId)?.delete(key);
        return;
      }
      const timer = setTimeout(() => {
        retryTimers.delete(timer);
        send(backendSessionId, key, round, episodeId, attempt + 1);
      }, RETRY_BASE_MS * 2 ** (attempt - 1));
      retryTimers.add(timer);
    },
  );
}

/**
 * Tells the daemon the user has seen this outcome, once per `key`: repeat calls for an outcome that
 * is in flight, acknowledged or gone from the daemon are skipped, and refresh its recency. A transient
 * failure retries after 2, 4, 8 and 16 s; after the fifth the key is forgotten, so the next trigger
 * starts a new bounded round. A session the daemon no longer knows is never retried.
 */
export function acknowledgeOutcomeOnce(backendSessionId: string, key: string | null, episodeId?: string | null): void {
  if (key === null) return;
  let keys = sessions.get(backendSessionId);
  const known = keys?.get(key);
  if (keys && known !== undefined) {
    keys.delete(key);
    keys.set(key, known);
    noteAck(backendSessionId, "skipped");
    return;
  }
  if (!keys) {
    keys = new Map();
    sessions.set(backendSessionId, keys);
  }
  const round: AckRound = { state: "inflight" };
  keys.set(key, round);
  if (keys.size > KEYS_PER_SESSION) keys.delete(keys.keys().next().value as string);
  send(backendSessionId, key, round, episodeId, 1);
}

export function resetAgentOutcomeAcksForTest(): void {
  for (const timer of retryTimers) clearTimeout(timer);
  retryTimers.clear();
  sessions = new Map();
}
