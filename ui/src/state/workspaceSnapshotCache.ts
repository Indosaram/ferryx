import type { WorkspaceState } from "./workspaceStore";

const snapshots = new Map<string, WorkspaceState>();
const listeners = new Set<() => void>();
let savedSessionUnread = false;
const companions = new Set<(workspaceId?: string) => void>();

/** What else is kept in memory about a workspace is forgotten with its snapshot. */
export function forgetWithSnapshot(forget: (workspaceId?: string) => void): void {
  companions.add(forget);
}

export function subscribeWorkspaceSnapshots(listener: () => void): () => void {
  listeners.add(listener);
  return () => { listeners.delete(listener); };
}

function notify(): void {
  for (const listener of [...listeners]) listener();
}

/** Set while this start could not read the saved session: a workspace without panes is then unknown, not empty. */
export function setSavedSessionUnread(unread: boolean): void {
  if (savedSessionUnread === unread) return;
  savedSessionUnread = unread;
  notify();
}

export function isSavedSessionUnread(): boolean {
  return savedSessionUnread;
}

export function getWorkspaceSnapshot(workspaceId: string): WorkspaceState | null {
  return snapshots.get(workspaceId) ?? null;
}

export function setWorkspaceSnapshot(workspaceId: string, state: WorkspaceState): void {
  if (snapshots.get(workspaceId) === state) return;
  snapshots.set(workspaceId, state);
  notify();
}

export function listWorkspaceSnapshots(): ReadonlyArray<readonly [string, WorkspaceState]> {
  return [...snapshots.entries()];
}

export function clearWorkspaceSnapshot(workspaceId?: string): void {
  for (const forget of companions) forget(workspaceId);
  if (workspaceId) {
    if (!snapshots.delete(workspaceId)) return;
    notify();
    return;
  }
  savedSessionUnread = false;
  if (snapshots.size === 0) return;
  snapshots.clear();
  notify();
}
