import { DELETED_WORKTREES_STORAGE_KEY } from "../lib/storageKeys";

/**
 * Worktrees the user deleted whose sessions may still have to be closed, per project. Kept across
 * restarts: the project may not be open, or its machine may be offline, when the worktree goes.
 * `key` is the canonical worktree path.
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

export function deletedWorktreeKeys(workspaceId: string): ReadonlySet<string> {
  return read().get(workspaceId) ?? new Set();
}

export function markDeletedWorktree(workspaceId: string, key: string): void {
  const marks = read();
  marks.set(workspaceId, new Set([...(marks.get(workspaceId) ?? []), key]));
  save(marks);
}

export function forgetDeletedWorktrees(workspaceId: string, keys: Iterable<string>): void {
  const marks = read();
  const left = new Set(marks.get(workspaceId));
  for (const key of keys) left.delete(key);
  if (left.size > 0) marks.set(workspaceId, left);
  else marks.delete(workspaceId);
  save(marks);
}
