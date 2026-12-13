import { invoke } from "@tauri-apps/api/core";
import { toIpcError } from "./tauri";
import type { StructuredIpcError } from "./types";

/**
 * Older background services (todo 11): daemon generations from earlier Ferryx versions that the
 * running daemon still routes sessions to, or that idle with none. Retiring one is always the
 * owner's explicit choice; every refusal is told apart by its structured `code` alone.
 */
export type PredecessorInfo = {
  pid: number;
  /** Process start time; echoed back so a reused pid is never retired. */
  start: number;
  version: string | null;
  /** The sessions this generation runs itself. */
  sessionIds: string[];
  rssBytes: number | null;
};

export type RetireSessionOutcome = "drained" | "restored" | "failed";

export type RetireSessionResult = {
  sessionId: string;
  outcome: RetireSessionOutcome;
  code: string | null;
  details?: Record<string, unknown>;
};

export const PREDECESSOR_UNSUPPORTED = "UNSUPPORTED";
export const SESSIONS_CHANGED = "SESSIONS_CHANGED";
/** A request the daemon may have received before the connection failed (its 120 s budget ran out,
 * or the socket dropped): `IO_ERROR` with `details.type` `ambiguousDelivery` (`client.rs`). */
const AMBIGUOUS_DELIVERY_CODE = "IO_ERROR";
const AMBIGUOUS_DELIVERY_TYPE = "ambiguousDelivery";

export type ListPredecessorsResult =
  | { status: "ok"; predecessors: PredecessorInfo[] }
  | { status: "unsupported" }
  | { status: "error"; error: StructuredIpcError };

export type RetirePredecessorResult =
  | { status: "ok"; results: RetireSessionResult[] }
  | { status: "unsupported" }
  /** The generation's own sessions differ from the confirmed ones; nothing was done. */
  | { status: "sessionsChanged"; sessionIds: string[] | null }
  /** The request may have reached the daemon but no answer came back: the outcome is unknown. */
  | { status: "unknown" }
  | { status: "refused"; error: StructuredIpcError };

export async function listPredecessors(): Promise<ListPredecessorsResult> {
  try {
    const predecessors = await invoke<PredecessorInfo[]>("cmd_daemon_predecessors");
    return { status: "ok", predecessors };
  } catch (raw) {
    const error = toIpcError(raw);
    if (error.code === PREDECESSOR_UNSUPPORTED) return { status: "unsupported" };
    return { status: "error", error };
  }
}

/** Sent once with exactly the sessions the owner confirmed; never retried. */
export async function retirePredecessor(
  pid: number,
  start: number,
  sessionIds: string[],
): Promise<RetirePredecessorResult> {
  try {
    const results = await invoke<RetireSessionResult[]>("cmd_daemon_retire_predecessor", {
      pid,
      start,
      confirmSessions: sessionIds,
    });
    return { status: "ok", results };
  } catch (raw) {
    const error = toIpcError(raw);
    if (error.code === PREDECESSOR_UNSUPPORTED) return { status: "unsupported" };
    if (error.code === AMBIGUOUS_DELIVERY_CODE && error.details?.type === AMBIGUOUS_DELIVERY_TYPE) {
      return { status: "unknown" };
    }
    if (error.code === SESSIONS_CHANGED) {
      const ids = error.details?.sessionIds;
      return {
        status: "sessionsChanged",
        sessionIds: Array.isArray(ids) && ids.every((id) => typeof id === "string") ? ids : null,
      };
    }
    return { status: "refused", error };
  }
}
