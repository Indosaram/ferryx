import type { LaneOwner, SidebarLaneLifecycle, WorktreeOrder } from "../lib/sidebarPersistence";
import { getCachedSshHosts } from "../lib/sshHosts";
import type { RegisteredProject, Worktree } from "../lib/types";
import type { SidebarHost } from "../components/sidebar/sidebarLabels";
import { buildSidebarModelWithRows, listVisibleSidebarNodes } from "../components/sidebar/sidebarModel";
import { remoteHostStore, type RemoteHostState } from "./remoteHostStore";
import { workspaceViewStore } from "./workspaceViewSync";
import { getAccountSidebarView } from "../lib/accountSidebarView";
import type { OwnerOrders } from "../components/sidebar/ownerOrder";

export type ShortcutLadderInput = {
  projects: RegisteredProject[];
  activeProjectId: string;
  activeWorktrees: Worktree[];
  /** Currently focused worktree path; stays visible even while child worktrees are collapsed. */
  activeWorktreePath?: string | null;
  inactiveProjectWorktrees?: Record<string, Worktree[]>;
  /** The sidebar's local drag order; digits follow the rendered row order, not arrival order. */
  worktreeOrder?: WorktreeOrder;
  /** The owner daemons' orders; the followed ones when omitted, as the sidebar renders. */
  ownerOrders?: OwnerOrders;
  /** The server lane order, which wins over `worktreeOrder` for a workspace it covers. */
  laneOrder?: Readonly<Record<string, readonly string[]>>;
  /** Each row's lifecycle (`pinned` stays visible; `settled`/`snoozed`/`archived` hide outside search). */
  laneLifecycles?: Readonly<Record<string, SidebarLaneLifecycle>>;
  /** Each project's lane owner once the holder answered with key format 2, as the sidebar keys its rows. */
  laneOwners?: Readonly<Record<string, LaneOwner>>;
  /** Project groups currently collapsed in the sidebar; hidden groups never consume digits. */
  collapsedGroupIds?: ReadonlySet<string>;
  /** Whether child worktree rows are globally expanded (`true` when omitted for pure callers). */
  showWorktrees?: boolean;
  /** Per-machine `> N worktrees` toggles currently opened in the sidebar view. */
  openMachines?: ReadonlySet<string>;
  /** Current `Filter worktrees` search query in the sidebar. */
  filterQuery?: string;
  hosts?: readonly SidebarHost[];
  remoteState?: RemoteHostState;
  protectedWorkspaceIds?: ReadonlySet<string>;
};

const LADDER_SIZE = 9;

const UNSUPPORTED_REACHABILITY = () => ({ supported: false as const, entry: null });

/**
 * The ordered worktree rows behind Cmd+1..9.
 *
 * Derived from the exact same visibility pipeline `SidebarView` renders (`buildSidebarModelWithRows`
 * -> `listVisibleSidebarNodes`), with local and remote projects treated identically:
 * - Collapsed project groups, collapsed `> N worktrees` machine toggles, lifecycle-hidden rows
 *   (`settled`/`snoozed`/`archived`), and rows excluded by the active filter query never consume a
 *   digit.
 * - Visible rows receive `Cmd+1..9` strictly top to bottom with no remote-only pinning or per-group
 *   quota skipping visible local rows.
 */
export type ShortcutTarget = {
  readonly worktree: Worktree;
  readonly workspaceId: string;
};

/**
 * Visible shortcut targets paired with the owning project workspace id from the sidebar model, so
 * selecting an external-path worktree of an inactive project still switches to that project even
 * when its branch does not carry a managed `<prefix>/<wsId>/<slug>` name.
 */
export function listShortcutTargets({
  projects,
  activeProjectId,
  activeWorktrees,
  activeWorktreePath,
  inactiveProjectWorktrees = {},
  worktreeOrder = {},
  ownerOrders = workspaceViewStore.getSnapshot().orders,
  laneOrder,
  laneLifecycles,
  laneOwners,
  collapsedGroupIds = new Set(),
  showWorktrees = true,
  openMachines,
  filterQuery = "",
  hosts,
  remoteState,
  protectedWorkspaceIds,
}: ShortcutLadderInput): ShortcutTarget[] {
  const resolvedHosts = hosts ?? getCachedSshHosts() ?? [];
  const resolvedRemoteState = remoteState ?? remoteHostStore.getState();
  const accountKeyOf = getAccountSidebarView()?.keyOf;
  const { model, worktreeByKey } = buildSidebarModelWithRows({
    source: "desktop",
    generatedAt: "",
    projects,
    activeProjectId,
    worktrees: activeWorktrees,
    inactiveProjectWorktrees,
    hosts: resolvedHosts,
    remoteState: resolvedRemoteState,
    reachability: UNSUPPORTED_REACHABILITY,
    protectedWorkspaceIds,
    worktreeOrder,
    ownerOrders,
    ...(accountKeyOf ? { accountKeyOf } : {}),
    ...(laneOrder ? { laneOrder } : {}),
    ...(laneLifecycles ? { laneLifecycles } : {}),
    ...(laneOwners ? { laneOwners } : {}),
    collapsedGroupIds,
    advancedFeatures: false,
    showWorktrees,
    listingFailures: {},
  });

  const visibleNodes = listVisibleSidebarNodes(model, {
    filterQuery,
    openMachines,
    isRowActive: (node, project) =>
      Boolean(
        activeWorktreePath
        && project.members.some((member) => member.workspaceId === activeProjectId)
        && node.path === activeWorktreePath
        && node.workspaceId === activeProjectId,
      ),
  });

  const ladder: ShortcutTarget[] = [];
  for (const node of visibleNodes) {
    const row = worktreeByKey.get(node.key);
    if (!row) continue;
    if (ladder.some((candidate) => candidate.worktree.path === row.path && (candidate.worktree.workspaceId ?? "") === (row.workspaceId ?? ""))) {
      continue;
    }
    ladder.push({ worktree: row, workspaceId: node.workspaceId });
    if (ladder.length >= LADDER_SIZE) break;
  }
  return ladder;
}

export function listShortcutWorktrees(input: ShortcutLadderInput): Worktree[] {
  return listShortcutTargets(input).map((entry) => entry.worktree);
}

/** Stable identity for debug receipts; never used for navigation. */
export function describeLadderRow(row: Worktree | undefined): string | null {
  return row ? `${row.workspaceId ?? "local"}:${row.path}` : null;
}
