import type { TerminalSession } from "../lib/types";
import { DELETED_WORKTREES_STORAGE_KEY } from "../lib/storageKeys";

/**
 * Sessions of worktrees the user deleted that may still have to be closed, per project. Kept across
 * restarts: the project may not be open, or its machine may be offline, when the worktree goes.
 * They are named one by one, never by path: a worktree created again at that path is another one.
 */
const memory = new Map<string, Set<string>>();

function read(): Map<string, Set<string>> {
  try {
    const saved: unknown = JSON.parse(localStorage.getItem(DELETED_WORKTREES_STORAGE_KEY) ?? "[]");
    if (!Array.isArray(saved)) return new Map();
    return new Map((saved as Array<[string, string[]]>).map(([workspaceId, keys]) => [workspaceId, new Set(keys)]));
  } catch (error) {
    console.warn("Could not read the deleted worktrees:", error);
    return new Map(memory);
  }
}

function save(marks: Map<string, Set<string>>): void {
  memory.clear();
  for (const [workspaceId, keys] of marks) memory.set(workspaceId, keys);
  try {
    localStorage.setItem(DELETED_WORKTREES_STORAGE_KEY, JSON.stringify([...marks].map(([id, keys]) => [id, [...keys]])));
  } catch (error) {
    console.warn("Could not save the deleted worktrees:", error);
  }
}

export function deletedWorktreeSessions(workspaceId: string): ReadonlySet<string> {
  return read().get(workspaceId) ?? new Set();
}

export function markDeletedSessions(workspaceId: string, sessionIds: readonly string[]): void {
  if (sessionIds.length === 0) return;
  const marks = read();
  marks.set(workspaceId, new Set([...(marks.get(workspaceId) ?? []), ...sessionIds]));
  save(marks);
}

/** The ids that name one session: its own, its owner's, or the pane's while nothing runs behind it. */
export function deletionIds(session: TerminalSession): string[] {
  return [session.backendSessionId ?? session.id, ...(session.ownerSessionId ? [session.ownerSessionId] : [])];
}

/** For a project that left the list with its sessions closed. */
export function clearDeletedSessions(workspaceId: string): void {
  const marks = read();
  if (marks.delete(workspaceId)) save(marks);
}

export function forgetDeletedSessions(workspaceId: string, ids: Iterable<string>): void {
  const marks = read();
  const left = new Set(marks.get(workspaceId));
  for (const id of ids) left.delete(id);
  if (left.size > 0) marks.set(workspaceId, left);
  else marks.delete(workspaceId);
  save(marks);
}
