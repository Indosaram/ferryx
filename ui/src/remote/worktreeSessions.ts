// Which worktree a session is listed under, and what a phone calls a project and a worktree.
import type { SidebarProjectNode, SidebarWorktreeNode } from "../components/sidebar/sidebarModel";
import { isListedPane, normalizeRemotePath, type RemoteSessionInventoryEntry } from "./remoteSessionInventory";

/**
 * Gives every running session of a machine to exactly one worktree row: the row of its own
 * worktree when the session names one, else the deepest row whose folder holds the session's cwd
 * (a project rooted at the home folder must not claim every session under it), else the row of its
 * workspace. A host reports a cwd inside the workspace relative to it, so the workspace places it.
 * Within a row, sessions that need the person come first, then agents.
 */
export function assignSessionsToWorktrees(
  sessions: readonly RemoteSessionInventoryEntry[] | undefined,
  nodes: readonly SidebarWorktreeNode[],
): Map<string, RemoteSessionInventoryEntry[]> {
  const owned = new Map<string, RemoteSessionInventoryEntry[]>();
  if (!sessions || sessions.length === 0 || nodes.length === 0) return owned;

  type IndexedRow = { readonly node: SidebarWorktreeNode; readonly path: string | null };
  const byWsSlug = new Map<string, IndexedRow>();
  const byPath = new Map<string, IndexedRow>();
  const wsSlugKey = (workspaceId: string, worktreeSlug: string | null) =>
    worktreeSlug === null ? `${workspaceId}\u0000` : `${workspaceId}\u0001${worktreeSlug}`;

  for (const node of nodes) {
    const path = normalizeRemotePath(node.path);
    const row: IndexedRow = { node, path };
    const slugKey = wsSlugKey(node.workspaceId, node.worktreeSlug);
    if (!byWsSlug.has(slugKey)) byWsSlug.set(slugKey, row);
    if (path && !byPath.has(path)) byPath.set(path, row);
  }

  const findDeepestAncestor = (normCwd: string): IndexedRow | undefined => {
    let candidate: string | null = normCwd;
    while (candidate !== null) {
      const hit = byPath.get(candidate);
      if (hit) return hit;
      if (candidate === "/" || /^[a-z]:\/$/.test(candidate)) break;
      const slash = candidate.lastIndexOf("/");
      if (slash < 0) break;
      if (slash === 0) {
        candidate = "/";
      } else if (slash === 2 && candidate[1] === ":") {
        candidate = candidate.slice(0, 3);
      } else if (candidate.startsWith("//") && slash === 1) {
        candidate = "/";
      } else {
        const parent = candidate.slice(0, slash);
        if (parent.startsWith("//")) {
          const shareSlash = parent.indexOf("/", 2);
          if (shareSlash > 2 && parent.lastIndexOf("/") === shareSlash) {
            const uncRoot = byPath.get(`${parent}/`);
            if (uncRoot) return uncRoot;
          }
        }
        candidate = parent;
      }
    }
    return undefined;
  };

  for (const entry of sessions) {
    if (!isListedPane(entry)) continue;
    let owner =
      entry.worktreeSlug !== null
        ? byWsSlug.get(wsSlugKey(entry.workspaceId, entry.worktreeSlug))
        : undefined;
    const home = byWsSlug.get(wsSlugKey(entry.workspaceId, entry.worktreeSlug ?? null));
    if (!owner && byPath.size > 0 && entry.cwd) {
      const normCwd = normalizeRemotePath(entry.cwd);
      if (normCwd !== null && (normCwd.startsWith("/") || /^[a-z]:\//.test(normCwd))) {
        owner = findDeepestAncestor(normCwd);
      } else if (normCwd !== null && home?.path && entry.worktreeSlug === null) {
        const inside = normalizeRemotePath(`${home.path}/${normCwd}`);
        const row = inside === null ? undefined : findDeepestAncestor(inside);
        if (row?.path !== home.path) owner = row;
      }
    }
    owner ??= home;
    if (!owner) continue;
    let list = owned.get(owner.node.key);
    if (!list) {
      list = [];
      owned.set(owner.node.key, list);
    }
    list.push(entry);
  }
  const rank = (entry: RemoteSessionInventoryEntry) => {
    if (entry.activityState === "waiting") return 0;
    if (entry.activityState === "working") return 1;
    if (isAgentSession(entry)) return 2;
    return 3;
  };
  for (const list of owned.values()) {
    if (list.length > 1) list.sort((a, b) => rank(a) - rank(b));
  }
  return owned;
}

export function isAgentSession(entry: RemoteSessionInventoryEntry): boolean {
  return Boolean(entry.agentType && entry.agentType.trim());
}

function pathBasename(path: string): string {
  return path.split(/[\\/]/).filter(Boolean).pop() ?? "";
}

/**
 * The project heading a phone shows: a generated `project-<hash>` name becomes its checkout's
 * folder name, and a desktop's trailing " (<host>)" splits off as a quiet suffix. A long or URL
 * suffix (a relay address) is dropped; filtering still matches the full label.
 */
const GENERATED_PROJECT_LABEL = /^project-[0-9a-f]{12,}/i;

export function phoneProjectLabel(project: SidebarProjectNode): { readonly name: string; readonly host: string | null } {
  if (GENERATED_PROJECT_LABEL.test(project.label)) {
    const node = project.worktrees.find((row) => row.worktreeSlug === null) ?? project.worktrees[0];
    const folder = node ? pathBasename(node.path) : "";
    if (folder) return { name: folder, host: null };
  }
  const suffixed = /^(.*?\S)\s+\(([^()]+)\)$/.exec(project.label);
  if (!suffixed) return { name: project.label, host: null };
  const host = suffixed[2]!.trim();
  return { name: suffixed[1]!, host: host.includes("://") || host.length > 24 ? null : host };
}

/** A root worktree named after its generated project id reads as its checkout folder instead. */
export function phoneWorktreeLabel(node: SidebarWorktreeNode): string {
  return GENERATED_PROJECT_LABEL.test(node.label) ? pathBasename(node.path) || node.label : node.label;
}
