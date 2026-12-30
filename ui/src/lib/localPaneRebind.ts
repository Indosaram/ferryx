/**
 * Follows local panes to the sessions the local daemon restored them as. A daemon without pane
 * continuity names none, so its panes keep the client's own recovery. Nothing is ever spawned.
 */
import type { WorkspaceAction } from "../state/workspaceStore";
import { findReplacementRow } from "./paneContinuity";
import type { LiveSessionInventory, LiveSessionInventoryItem } from "./sessionPersistence";
import { isStandbyBackendSessionId } from "./sessionLifecycle";
import { formatRecoveryKey } from "./sessionRecovery";
import { replacementSessionId } from "./tauri";
import type { PaneContinuity, PersistedWorkspaceSession, TerminalSession } from "./types";

export type LocalPaneRow = {
  sessionId: string;
  daemonEpoch?: string | number | null;
  incarnation?: string | null;
  running?: boolean;
  continuity?: PaneContinuity | null;
};

/** A replacement the daemon named for one id, for chains a row's `recoveredFrom` does not reach. */
export type NamedReplacement = { from: string; to: string };

/** The id a local pane's process is, or was last, known under. */
export function localPaneSessionId(
  session: Pick<TerminalSession, "backendSessionId" | "lastBackendSessionId">,
): string | null {
  const id = session.backendSessionId ?? session.lastBackendSessionId ?? null;
  return id && !isStandbyBackendSessionId(id) ? id : null;
}

function sameContinuity(a: PaneContinuity | null | undefined, b: PaneContinuity): boolean {
  return a?.state === b.state && a.owned === b.owned && a.reason === b.reason && a.recoveredFrom === b.recoveredFrom;
}

/** The store change one local pane needs to match the daemon's rows, or null. */
export function planLocalPaneUpdate(
  session: TerminalSession,
  rows: readonly LocalPaneRow[],
  named?: NamedReplacement,
): WorkspaceAction | null {
  const paneId = localPaneSessionId(session);
  if (!paneId) return null;
  const row = (named?.from === paneId ? rows.find((candidate) => candidate.sessionId === named.to) : undefined) ??
    findReplacementRow(rows, paneId) ??
    rows.find((candidate) => candidate.sessionId === paneId);
  if (!row?.continuity) return null;
  const moved = row.sessionId !== paneId;
  // The same id can carry a new process after the user's Retry.
  const started = session.continuity?.state === "restoring" && row.continuity.state !== "restoring";
  const revived = row.running !== false && (session.backendSessionId === null || started ||
    Boolean(session.incarnation && row.incarnation && session.incarnation !== row.incarnation));
  if (row.running !== false && (moved || revived)) {
    const incarnation = row.incarnation ?? null;
    return {
      type: "REBIND_SESSION_BACKEND",
      sessionId: session.id,
      backendSessionId: row.sessionId,
      daemonEpoch: row.daemonEpoch == null ? null : String(row.daemonEpoch),
      incarnation,
      continuity: row.continuity,
      // A pane reopened as a plain shell no longer runs its agent.
      clearAgent: row.continuity.state === "interrupted" || row.continuity.state === "failed",
      recoveryKey: formatRecoveryKey({
        kind: "local",
        frontendSessionId: session.id,
        backendSessionId: row.sessionId,
        expectedIncarnation: incarnation,
      }),
    };
  }
  if (sameContinuity(session.continuity, row.continuity)) return null;
  return {
    type: "PANE_CONTINUITY",
    sessionId: session.id,
    backendSessionId: session.backendSessionId,
    continuity: row.continuity,
    reconnecting: row.continuity.state === "restoring" && session.backendSessionId !== null,
  };
}

/** The longest the restore waits for one replacement answer; recovery follows a later one. */
export const REPLACEMENT_LOOKUP_DEADLINE_MS = 1_000;

function withinDeadline<Value>(answer: Promise<Value>): Promise<Value> {
  return new Promise((resolve, reject) => {
    const timer = setTimeout(() => reject(new Error("The daemon did not answer in time.")), REPLACEMENT_LOOKUP_DEADLINE_MS);
    answer.then(resolve, reject).finally(() => clearTimeout(timer));
  });
}

/**
 * Startup only: a saved id the daemon no longer lists, and that no row says it recovered, is asked
 * for once. A named replacement is added to the inventory so the saved pane restores as it,
 * including one whose process is not started yet.
 */
export async function resolveReplacedSessions(
  workspaceId: string,
  persisted: PersistedWorkspaceSession,
  inventory: LiveSessionInventory | null,
  describe: (sessionId: string) => Promise<unknown>,
): Promise<LiveSessionInventory | null> {
  const workspace = persisted.workspaces?.[workspaceId];
  if (!Array.isArray(inventory) || !workspace || (workspace.target && workspace.target.kind !== "local") ||
      workspaceId.startsWith("ssh:") || workspaceId.startsWith("daemon:") ||
      // A daemon that restores panes lists every one of them, restoring or ended included, so one
      // that lists nothing has no replacement to name.
      inventory.length === 0) {
    return inventory;
  }
  const rows = (inventory as LiveSessionInventoryItem[]).filter(
    (item): item is Exclude<LiveSessionInventoryItem, string> => typeof item !== "string",
  );
  const unlisted = Object.values(workspace.terminalSessions ?? {})
    .map((session) => session.backendSessionId)
    .filter((id): id is string => typeof id === "string" && id !== "" && !isStandbyBackendSessionId(id) &&
      !rows.some((row) => row.sessionId === id) && !findReplacementRow(rows, id));
  const added = await Promise.all(unlisted.map(async (id) => {
    try {
      await withinDeadline(describe(id));
      return null;
    } catch (error) {
      const replacement = replacementSessionId(error);
      if (!replacement) return null;
      const listed = rows.find((row) => row.sessionId === replacement);
      const continuity: PaneContinuity = listed?.continuity ?? { state: "restoring", owned: true };
      return {
        ...(listed ?? { sessionId: replacement, running: false }),
        continuity: { ...continuity, recoveredFrom: id },
      };
    }
  }));
  return [...(inventory as LiveSessionInventoryItem[]), ...added.flatMap((row) => (row ? [row] : []))];
}
