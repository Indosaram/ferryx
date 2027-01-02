import {
  getMigratedItem,
  WORKTREE_AUTO_TURN_CHECKPOINTS_STORAGE_KEY,
} from "./storageKeys";
import type { WorktreeCheckpoint } from "./tauri";
import type { WorktreeIdentity } from "./types";

export const AUTO_TURN_CHECKPOINT_PREFIX = "turn:";
export const AUTO_PRE_RESTORE_CHECKPOINT_PREFIX = "auto-pre-restore:";

export type WorktreeCheckpointKind = "manual" | "turn" | "safety";

export function classifyWorktreeCheckpoint(
  checkpoint: Pick<WorktreeCheckpoint, "label">,
): WorktreeCheckpointKind {
  if (checkpoint.label.startsWith(AUTO_TURN_CHECKPOINT_PREFIX)) return "turn";
  if (checkpoint.label.startsWith(AUTO_PRE_RESTORE_CHECKPOINT_PREFIX)) return "safety";
  return "manual";
}

export function formatCheckpointDisplayLabel(
  checkpoint: Pick<WorktreeCheckpoint, "label">,
): string {
  const kind = classifyWorktreeCheckpoint(checkpoint);
  if (kind === "turn") {
    const suffix = checkpoint.label.slice(AUTO_TURN_CHECKPOINT_PREFIX.length).trim();
    return suffix ? suffix : "auto turn";
  }
  if (kind === "safety") {
    const targetId = checkpoint.label.slice(AUTO_PRE_RESTORE_CHECKPOINT_PREFIX.length).trim();
    return targetId ? `Before restoring ${targetId}` : "Pre-restore safety";
  }
  return checkpoint.label || "checkpoint";
}

export function formatCheckpointTimestamp(createdMs: number, nowMs = Date.now()): string {
  if (!Number.isFinite(createdMs) || createdMs <= 0) return "";
  const deltaMs = nowMs - createdMs;
  if (deltaMs >= 0 && deltaMs < 60_000) return "just now";
  if (deltaMs >= 0 && deltaMs < 3_600_000) return `${Math.floor(deltaMs / 60_000)}m ago`;
  if (deltaMs >= 0 && deltaMs < 86_400_000) return `${Math.floor(deltaMs / 3_600_000)}h ago`;
  try {
    return new Date(createdMs).toLocaleString(undefined, {
      month: "short",
      day: "numeric",
      hour: "2-digit",
      minute: "2-digit",
    });
  } catch {
    return String(createdMs);
  }
}

export function isLocalManagedWorktree(
  workspaceId: string | null | undefined,
  worktree: WorktreeIdentity | null | undefined,
): worktree is WorktreeIdentity {
  if (!workspaceId || !worktree) return false;
  if (workspaceId.startsWith("ssh:") || workspaceId.startsWith("daemon:")) return false;
  return Boolean(worktree.wsId.trim() && worktree.slug.trim());
}

export function readAutoTurnCheckpointsEnabled(): boolean {
  try {
    const raw = getMigratedItem(WORKTREE_AUTO_TURN_CHECKPOINTS_STORAGE_KEY);
    if (raw === null) return true;
    const normalized = raw.trim().toLowerCase();
    if (normalized === "false" || normalized === "0" || normalized === "off") return false;
    return true;
  } catch {
    return true;
  }
}

export function writeAutoTurnCheckpointsEnabled(enabled: boolean): void {
  try {
    window.localStorage.setItem(
      WORKTREE_AUTO_TURN_CHECKPOINTS_STORAGE_KEY,
      enabled ? "true" : "false",
    );
  } catch {
    // ignore storage errors in private/restricted contexts
  }
}

export function parseTurnTimestampMs(timestamp: string | number | undefined): number | null {
  if (typeof timestamp === "number") {
    return Number.isFinite(timestamp) && timestamp > 0 ? timestamp : null;
  }
  if (typeof timestamp === "string" && timestamp.trim().length > 0) {
    const numeric = Number(timestamp);
    if (Number.isFinite(numeric) && numeric > 0) return numeric;
    const parsed = Date.parse(timestamp);
    return Number.isFinite(parsed) && parsed > 0 ? parsed : null;
  }
  return null;
}

export type TurnCheckpointCandidate = {
  readonly id: string;
  readonly role: "user" | "assistant" | "system";
  readonly timestamp?: string | number;
};

/**
 * Matches automatic `turn:` checkpoints to chat turns by exact turn id first, then by closest
 * timestamp within `windowMs`. Each checkpoint is assigned to at most one turn so consecutive
 * turns never duplicate the same rewind button.
 */
export function matchCheckpointsToTurns<T extends TurnCheckpointCandidate>(
  messages: readonly T[],
  checkpoints: readonly WorktreeCheckpoint[],
  windowMs = 15_000,
): Map<string, WorktreeCheckpoint> {
  const turnCheckpoints = checkpoints.filter(
    (cp) => classifyWorktreeCheckpoint(cp) === "turn",
  );
  const result = new Map<string, WorktreeCheckpoint>();
  if (turnCheckpoints.length === 0 || messages.length === 0) return result;

  const usedCheckpointRefs = new Set<string>();
  const nonSystemMessages = messages.filter((msg) => msg.role !== "system");

  // Pass 1: exact id suffix match (`turn:<id>` or `turn:<agent>:<id>`).
  for (const msg of nonSystemMessages) {
    const exact = turnCheckpoints.find(
      (cp) =>
        !usedCheckpointRefs.has(cp.refName) &&
        (cp.label === `${AUTO_TURN_CHECKPOINT_PREFIX}${msg.id}` ||
          cp.label.endsWith(`:${msg.id}`)),
    );
    if (exact) {
      result.set(msg.id, exact);
      usedCheckpointRefs.add(exact.refName);
    }
  }

  // Pass 2: greedy nearest timestamp pairing within `windowMs`.
  type Pair = {
    readonly messageId: string;
    readonly checkpoint: WorktreeCheckpoint;
    readonly delta: number;
    readonly roleRank: number;
  };
  const candidates: Pair[] = [];
  for (const msg of nonSystemMessages) {
    if (result.has(msg.id)) continue;
    const msgMs = parseTurnTimestampMs(msg.timestamp);
    if (msgMs === null) continue;
    // Prefer matching the user prompt that started the turn over the assistant reply on ties.
    const roleRank = msg.role === "user" ? 0 : 1;
    for (const cp of turnCheckpoints) {
      if (usedCheckpointRefs.has(cp.refName)) continue;
      const delta = Math.abs(cp.createdMs - msgMs);
      if (delta <= windowMs) {
        candidates.push({ messageId: msg.id, checkpoint: cp, delta, roleRank });
      }
    }
  }

  candidates.sort(
    (a, b) =>
      a.delta - b.delta ||
      a.roleRank - b.roleRank ||
      b.checkpoint.createdMs - a.checkpoint.createdMs,
  );

  for (const pair of candidates) {
    if (result.has(pair.messageId) || usedCheckpointRefs.has(pair.checkpoint.refName)) {
      continue;
    }
    result.set(pair.messageId, pair.checkpoint);
    usedCheckpointRefs.add(pair.checkpoint.refName);
  }

  return result;
}
