// Panes the supervisor's hub launched (its own session, a channel's, a worker's or a job's), as the
// daemon names them in its session listings (`rolePane`). Such a pane belongs to the hub: a client
// shows it, and closing its tab only hides it; only the hub, or the owner's "Stop supervisor",
// ends its process.
import { ROLE_PANES_HIDDEN_STORAGE_KEY } from "./storageKeys";

export type PaneRole = "supervisor" | "channel" | "worker" | "job";

export type RolePane = {
  readonly role: PaneRole;
  /** The name it was launched with: a channel's address, a worker's or job's task. */
  readonly name?: string;
};

const ROLES: readonly PaneRole[] = ["supervisor", "channel", "worker", "job"];

/** The wire `rolePane`; anything else (an older host sends none) is no role pane. */
export function parseRolePane(value: unknown): RolePane | null {
  if (!value || typeof value !== "object" || Array.isArray(value)) return null;
  const { role, name } = value as { role?: unknown; name?: unknown };
  if (typeof role !== "string" || !ROLES.includes(role as PaneRole)) return null;
  const trimmed = typeof name === "string" ? name.trim() : "";
  return trimmed ? { role: role as PaneRole, name: trimmed } : { role: role as PaneRole };
}

const ROLE_FALLBACK: Record<PaneRole, string> = {
  supervisor: "Supervisor",
  channel: "Channel",
  worker: "Worker",
  job: "Job",
};

/**
 * The row and tab name: "Supervisor" for the supervisor, else the name it was launched with (a
 * channel by its address). `computer` names the machine of a role pane another computer runs.
 */
export function rolePaneLabel(pane: RolePane, computer?: string | null): string {
  const own = pane.role === "supervisor" ? ROLE_FALLBACK.supervisor : (pane.name ?? ROLE_FALLBACK[pane.role]);
  const where = computer?.trim();
  return where ? `${own} · ${where}` : own;
}

/**
 * Which pane this is across restarts: a resumed or restarted supervisor (or the same channel's,
 * worker's or job's pane) gets a new terminal session but keeps this key, so it replaces its old
 * row instead of adding one, and stays hidden when its tab was closed.
 */
export function rolePaneKey(pane: RolePane): string {
  return pane.role === "supervisor" ? "supervisor" : `${pane.role}:${pane.name ?? ""}`;
}

export function readHiddenRolePanes(): Set<string> {
  try {
    const raw = window.localStorage.getItem(ROLE_PANES_HIDDEN_STORAGE_KEY);
    const parsed: unknown = raw ? JSON.parse(raw) : [];
    return new Set(Array.isArray(parsed) ? parsed.filter((key): key is string => typeof key === "string") : []);
  } catch {
    return new Set();
  }
}

function writeHiddenRolePanes(keys: ReadonlySet<string>): void {
  try {
    window.localStorage.setItem(ROLE_PANES_HIDDEN_STORAGE_KEY, JSON.stringify([...keys]));
  } catch {
    // A full or blocked store keeps the choice for this window only.
  }
}

/** Closing a role pane's tab: the pane stays hidden until it is opened again. */
export function hideRolePane(pane: RolePane): void {
  const hidden = readHiddenRolePanes();
  hidden.add(rolePaneKey(pane));
  writeHiddenRolePanes(hidden);
}

export function showRolePane(pane: RolePane): void {
  const hidden = readHiddenRolePanes();
  if (hidden.delete(rolePaneKey(pane))) writeHiddenRolePanes(hidden);
}

function named(labels: readonly string[]): { readonly names: string; readonly one: boolean } {
  return { names: labels.join(", "), one: labels.length === 1 };
}

/**
 * Told when a worktree is archived, settled or snoozed while role panes run in it: nothing
 * stops them, and what they finish still reaches the owner. Null without one.
 */
export function rolePanesKeepWorking(labels: readonly string[]): string | null {
  if (labels.length === 0) return null;
  const { names, one } = named(labels);
  return `${names} ${one ? "is" : "are"} still working here and ${one ? "keeps" : "keep"} running; the result still reaches you.`;
}

/** Why a worktree with role panes running in it cannot be deleted. Null without one. */
export function rolePanesBlockDelete(labels: readonly string[]): string | null {
  if (labels.length === 0) return null;
  const { names, one } = named(labels);
  return `${names} ${one ? "is" : "are"} still working in this worktree for the supervisor. Delete it once that work has ended.`;
}
