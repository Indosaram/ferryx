import type { ActivitySummary } from "../../lib/activity";
import { workspaceName } from "../../lib/branchFilter";
import { projectRootWorktree } from "../../lib/projectIdentity";
import { groupProjects, type ProjectGroup } from "../../lib/projectGrouping";
import { gitRemoteOwner } from "../../lib/gitRemoteOwner";
import type { LaneLifecycleState, LaneOwner, LaneOwnerOf, LanePullRequestView, SidebarLaneLifecycle, WorktreeOrder } from "../../lib/sidebarPersistence";
import { worktreeLifecycleIdentity } from "../../lib/sidebarPersistence";
import { groupMemberSections, groupSectionId, laneOwnerLookup } from "../../lib/accountProjectIdentity";
import type { RegisteredProject } from "../../lib/tauri";
import { worktreeIdentity, type AgentOutcome, type AgentState, type HostConnectivity, type Worktree } from "../../lib/types";
import type { HostPlatform } from "../../lib/platform";
import {
  filterSidebarEntries,
  groupHeaderShowsHost,
  isRemoteWorktreeRow,
  isStandaloneRemoteGroup,
  projectDisplayLabel,
  projectFilterLabels,
  projectHostLabel,
  SIDEBAR_EMPTY_TEXT,
  worktreeLabel,
  worktreeRowHost,
} from "./sidebarLabels";
import { deduplicateSidebarProjects, resolveSshHostToPairedHost } from "./sidebarDedup";
import { MACHINE_STATE_LABELS } from "../../lib/machineStatus";
import { accountMachines, applyOwnerOrder, ownerRowKey, placeByMachine, type AccountKeyOf, type OwnerOrders } from "./ownerOrder";
import { applyWorktreeOrder, groupWorktreesByProject, worktreeSortableId, type SidebarRowsInput } from "./sidebarRows";
import {
  pairedSlotStatus,
  projectAttentionState,
  projectSlot,
  projectStatus,
  summarizeProjectActivity,
  supervisorSlotWins,
  worktreeRowSlot,
  type ProjectSlot,
  type SidebarStatus,
} from "./sidebarSlots";
import type { SidebarSessionSignals } from "./sidebarSessionSignals";
import type { SidebarSlotState } from "./SidebarStateSlot";
import type { SidebarSyncStatus } from "./sidebarSyncStatus";

export type { SidebarStatus } from "./sidebarSlots";

export type SidebarMemberKind = "local" | "ssh" | "paired";

export type SidebarWorktreeNode = {
  key: string;
  workspaceId: string;
  /** Filesystem path on the owning machine; live signals are keyed by it. */
  path: string;
  worktreeSlug: string | null;
  /**
   * The server-owned lifecycle identity of this row (`w:<wsId>/<slug>` or `p:<ws>/<path>`).
   * It is the join key between a rendered row and `lane_lifecycles`, so a pin, snooze, settle or
   * archive survives an app restart instead of living in this window.
   */
  lifecycleKey: string;
  /** The state the server reports, already resolved (`expired snooze` reads `active`). */
  lifecycle: LaneLifecycleState | null;
  lifecycleRevision?: number;
  /** Absent on older published snapshots; no PR reserves no visual space. */
  pullRequest?: LanePullRequestView | null;
  /** The per-worktree pin set folded from `SET_TAB_PINNED`; empty when nothing is pinned. */
  pinnedTabs: string[];
  label: string;
  /** The checked-out branch without `refs/heads/`; absent when detached, unknown or an older snapshot. */
  branch?: string;
  hostLabel: string | null;
  hostPlatform?: HostPlatform | null;
  hostConnectivity?: HostConnectivity | null;
  stale: boolean;
  listingFailure: string | null;
  /**
   * The machine this row lives on, the same for every way of reaching it (local, SSH, paired), so
   * the view can draw one block per machine. Absent on snapshots from older desktops.
   */
  machineKey?: string;
  /** True for a member's own checkout (its repo root); every other row is a worktree. */
  root?: boolean;
};

export type SidebarProjectNode = {
  groupId: string;
  label: string;
  /** Git remote owner (org or user) shown under the label; absent for local-only projects. */
  owner?: string | null;
  hostLabel: string | null;
  members: { workspaceId: string; kind: SidebarMemberKind; machineId: string | null }[];
  primaryWorkspaceId: string;
  status: SidebarStatus | null;
  /** Every label the filter box matches for this project (member folders and host names). */
  filterLabels: string[];
  worktrees: SidebarWorktreeNode[];
  worktreesEmptyHint: string | null;
};

export type SidebarModel = {
  schemaVersion: 1;
  revision: number;
  generatedAt: string;
  source: "desktop" | "inventory";
  projects: SidebarProjectNode[];
  collapsedGroupIds: string[];
  advancedFeatures: boolean;
  /**
   * Every worktree row is listed. When false each machine shows only its checkout and the rest sit
   * behind a per-machine toggle. Absent on older snapshots, which list every row.
   */
  showWorktrees?: boolean;
  emptyState: "noProjects" | null;
  /**
   * Present only while the desktop is not synced (account document or lane holder). Older remote
   * clients ignore it; snapshots from older desktops lack it and render as synced.
   */
  syncStatus?: SidebarSyncStatus;
  /** `false` on a saved desktop model served while no desktop is connected. */
  live?: boolean;
  /** Set only on a published snapshot: the desktop's live-only signals at publish time. */
  signals?: SidebarSessionSignals;
};

export type SidebarModelInput = SidebarRowsInput & {
  readonly source: SidebarModel["source"];
  readonly generatedAt: string;
  /** The daemon assigns the published revision; builders pass 0 unless they own one. */
  readonly revision?: number;
  /**
   * The pre-server order, still read from `localStorage` before the one-time import lands.
   * Ignored for any workspace the server model already orders.
   */
  readonly worktreeOrder: WorktreeOrder;
  /** The owner daemons' orders by workspace id; they win over `worktreeOrder`. */
  readonly ownerOrders?: OwnerOrders;
  /** Present while the account document is the project list; its order places a group's machines. */
  readonly accountKeyOf?: AccountKeyOf;
  /**
   * The server-owned order (`workspaceId -> lifecycle keys`). This is the authority: a workspace
   * present here is ordered by it and `worktreeOrder` is never consulted for that workspace, so
   * the two cannot fight. An absent map (a build with no hub) falls back to `worktreeOrder`.
   * Within one machine's rows `ownerOrders` wins over it (`orderRowsByHolder`).
   */
  readonly laneOrder?: Readonly<Record<string, readonly string[]>>;
  /** Each row's server state and folded pin set, keyed by lifecycle key. */
  readonly laneLifecycles?: Readonly<Record<string, SidebarLaneLifecycle>>;
  /**
   * Each project's lane owner by viewer workspace id (`laneOwnersOf`), present only once the
   * holder answered with key format 2. Rows are then keyed `<machineId>~<workspaceId>` and each
   * group is ordered under `groupSectionId`; absent, every key and section id is the legacy one.
   */
  readonly laneOwners?: Readonly<Record<string, LaneOwner>>;
  readonly collapsedGroupIds: ReadonlySet<string>;
  readonly advancedFeatures: boolean;
  /** The owner's "Show worktrees in the sidebar" choice; builders without one list every row. */
  readonly showWorktrees?: boolean;
  readonly listingFailures: Readonly<Record<string, string>>;
  /** Why the sidebar is not synced; absent when it is. */
  readonly syncStatus?: SidebarSyncStatus;
};

/**
 * A worktree row's lifecycle key, from the same function the model uses, so the drag handler and
 * the builder cannot disagree about which row a key names.
 */
export function worktreeLifecycleKey(row: Worktree, workspaceId: string, ownerOf?: LaneOwnerOf): string {
  return worktreeLifecycleIdentity(row, workspaceId, ownerOf).worktreeKey;
}

function memberKind(project: RegisteredProject): SidebarMemberKind {
  if (project.target?.kind === "ssh") return "ssh";
  return project.target?.kind === "pairedDaemon" ? "paired" : "local";
}

export const sameRoot = (a: string, b: string) =>
  a.replace(/\\/g, "/").replace(/\/+$/, "").toLowerCase() === b.replace(/\\/g, "/").replace(/\/+$/, "").toLowerCase();

/** The paired host a project lives on: its own host, or the one its SSH host resolves to. */
export function projectPairedHostId(project: RegisteredProject, sshToPaired: ReadonlyMap<string, string>): string | undefined {
  const target = project.target;
  if (!target || target.kind === "local") return undefined;
  return target.kind === "pairedDaemon" ? target.hostId : sshToPaired.get(target.hostId);
}

/**
 * One key per machine whichever way it is reached: a paired host keys on its machine id, and an
 * SSH host that resolves to a paired host takes that host's key, so both land in one block.
 */
function machineKey(project: RegisteredProject, input: SidebarModelInput, sshToPaired: ReadonlyMap<string, string>): string {
  const target = project.target;
  if (!target || target.kind === "local") return "local";
  const pairedHostId = projectPairedHostId(project, sshToPaired);
  if (pairedHostId === undefined) return `ssh:${target.hostId}`;
  const machineId = input.remoteState.hosts[pairedHostId]?.machineId;
  return machineId ? `machine:${machineId}` : `paired:${pairedHostId}`;
}

function worktreeNode(groupId: string, row: Worktree, input: SidebarModelInput, label = worktreeLabel(row), ownerOf?: LaneOwnerOf): SidebarWorktreeNode {
  const workspaceId = row.workspaceId ?? groupId;
  const identity = worktreeIdentity(row);
  // A managed worktree keys on the branch's own workspace id, so the key does not depend on which
  // project group happens to render the row; anything else keys on the row's workspace and path.
  const lifecycleKey = worktreeLifecycleIdentity(row, groupId, ownerOf).worktreeKey;
  const lifecycle = input.laneLifecycles?.[lifecycleKey];
  return {
    key: worktreeSortableId(groupId, row.path, row.workspaceId),
    workspaceId,
    path: row.path,
    worktreeSlug: identity?.slug ?? null,
    lifecycleKey,
    lifecycle: lifecycle?.state ?? null,
    ...(lifecycle?.pullRequest ? { pullRequest: lifecycle.pullRequest } : {}),
    pinnedTabs: [...(lifecycle?.pinnedTabs ?? [])],
    label,
    ...(row.branch ? { branch: row.branch.replace(/^refs\/heads\//, "") } : {}),
    hostLabel: worktreeRowHost(row) ?? null,
    hostPlatform: row.hostPlatform ?? null,
    hostConnectivity: row.hostConnectivity ?? null,
    stale: Boolean(row.stale || row.freshness?.stale),
    listingFailure: input.listingFailures[workspaceId] ?? null,
  };
}

function statusNode(slot: ReturnType<typeof projectStatus>): SidebarStatus | null {
  if (!slot) return null;
  return slot.title === undefined ? slot.status : { ...slot.status, title: slot.title };
}

function projectNode(group: ProjectGroup, rows: readonly Worktree[], input: SidebarModelInput, ownerOf?: LaneOwnerOf): SidebarProjectNode {
  const project = group.primaryProject;
  const hostLabel = projectHostLabel(project, input);
  const target = project.target;
  const paired = target?.kind === "pairedDaemon"
    ? {
        staleSummary: rows.find((row) => row.stale || row.freshness?.stale)?.hostSummary,
        ...pairedSlotStatus(target.hostId, input.remoteState, input.reachability(target.hostId), input.route?.(target.hostId)),
      }
    : null;
  const isSshOffline = target?.kind === "ssh" && input.sshOffline?.(target.hostId) === true;
  const standalone = isStandaloneRemoteGroup(group);
  const root = rows.find((row) => row.path === project.repoRoot && (row.workspaceId ?? project.workspaceId) === project.workspaceId)
    ?? projectRootWorktree(project, hostLabel ?? undefined);
  const sshToPaired = resolveSshHostToPairedHost(input.hosts, input.remoteState);
  const placed = (row: Worktree, node: SidebarWorktreeNode): SidebarWorktreeNode => {
    const member = group.memberProjects.find((candidate) => candidate.workspaceId === (row.workspaceId ?? project.workspaceId))
      ?? project;
    return { ...node, machineKey: machineKey(member, input, sshToPaired), root: sameRoot(row.path, member.repoRoot) };
  };
  // A lone SSH project is one root row named after the folder, never a managed slug.
  const worktrees = standalone
    ? [{ ...placed(root, worktreeNode(group.groupId, root, input, workspaceName(root), ownerOf)), root: true }]
    : rows.map((row) => placed(row, worktreeNode(group.groupId, row, input, undefined, ownerOf)));
  return {
    groupId: group.groupId,
    label: projectDisplayLabel(project, hostLabel, groupHeaderShowsHost(group)),
    owner: gitRemoteOwner(project.gitRemote),
    hostLabel,
    members: group.memberProjects.map((member) => ({
      workspaceId: member.workspaceId,
      kind: memberKind(member),
      machineId: member.target?.kind === "pairedDaemon" ? (input.remoteState.hosts[member.target.hostId]?.machineId ?? null) : null,
    })),
    primaryWorkspaceId: project.workspaceId,
    // An unreachable SSH machine reads like an unreachable paired one, not like a broken listing.
    status: statusNode(isSshOffline
      ? projectStatus({ listingFailure: undefined, paired: { label: MACHINE_STATE_LABELS.offline, connected: false, checking: false, reason: null } })
      : projectStatus({ listingFailure: input.listingFailures[project.workspaceId], paired })),
    filterLabels: projectFilterLabels(group, input),
    worktrees,
    worktreesEmptyHint: worktrees.length === 0 ? SIDEBAR_EMPTY_TEXT.noWorktrees : null,
  };
}

const laneOrderRanks = new WeakMap<readonly string[], ReadonlyMap<string, number>>();

function sectionRank(keys: readonly string[] | undefined): ReadonlyMap<string, number> | null {
  if (!keys || keys.length === 0) return null;
  const cached = laneOrderRanks.get(keys);
  if (cached) return cached;
  const rank = new Map(keys.map((key, index) => [key, index] as const));
  laneOrderRanks.set(keys, rank);
  return rank;
}

/**
 * Where one sidebar group's server order lives. `section` is the one it is read from and written
 * to (`groupSectionId`); `fallbackSections` are the group's other member sections in id order,
 * which rank the rows the group section does not; `ownerOf` keys each row the way the hub stores
 * it. Before key format 2 the section is the primary's plain id and there are no fallbacks.
 */
export type LaneOrderScope = {
  readonly section: string;
  readonly fallbackSections: readonly string[];
  readonly ownerOf?: LaneOwnerOf;
};

/** One group's scope: machine-qualified when `ownerOf` is given, the legacy plain section otherwise. */
export function laneOrderScope(
  group: Pick<ProjectGroup, "primaryProject" | "memberProjects">,
  ownerOf?: LaneOwnerOf,
): LaneOrderScope {
  const section = groupSectionId(group, ownerOf);
  return {
    section,
    fallbackSections: groupMemberSections(group, ownerOf).filter((member) => member !== section),
    ...(ownerOf ? { ownerOf } : {}),
  };
}

// Ranks stay below this per section, so a group-section rank always sorts before a fallback one.
const LANE_RANK_TIER = 2 ** 24;

/**
 * One project's rows in the server's section order.
 *
 * Rows ranked in the group's section come first, in that order; rows it does not rank are ranked
 * by the group's other member sections, in section id order and then server position. Rows the
 * server ranks nowhere keep the order `rows` arrived in (the stable local order
 * `applyWorktreeOrder` produced), so a fresh checkout appears at the end instead of anywhere.
 */
export function applyLaneOrder(
  rows: Worktree[],
  workspaceId: string,
  laneOrder: Readonly<Record<string, readonly string[]>> | undefined,
  scope: LaneOrderScope = { section: workspaceId, fallbackSections: [] },
): Worktree[] {
  if (!laneOrder || rows.length < 2) return rows;
  const ranks = [scope.section, ...scope.fallbackSections].map((section) => sectionRank(laneOrder[section]));
  if (ranks.every((rank) => rank === null)) return rows;
  const rowRank = (row: Worktree) => {
    const key = worktreeLifecycleKey(row, workspaceId, scope.ownerOf);
    for (let tier = 0; tier < ranks.length; tier += 1) {
      const index = ranks[tier]?.get(key);
      if (index !== undefined) return tier * LANE_RANK_TIER + index;
    }
    return Number.MAX_SAFE_INTEGER;
  };
  const rowRanks = new Map(rows.map((row) => [row, rowRank(row)] as const));
  let previousRank = -1;
  let ordered = true;
  for (const row of rows) {
    const value = rowRanks.get(row) ?? Number.MAX_SAFE_INTEGER;
    if (value < previousRank) ordered = false;
    previousRank = value;
  }
  if (ordered) return rows;
  return [...rows].sort((left, right) =>
    (rowRanks.get(left) ?? Number.MAX_SAFE_INTEGER) - (rowRanks.get(right) ?? Number.MAX_SAFE_INTEGER),
  );
}

/**
 * One project group's rows in the order the sidebar renders them: the server lane order where it
 * has one for the group, otherwise the local drag order, with unordered rows in a stable
 * (workspace, path) order. Anything that numbers rows by position (Cmd+1..9) must use this, or
 * its numbers drift whenever a refresh returns rows in a different arrival order.
 *
 * Whenever `laneOrder` provides a non-empty order for `scope.section` or any
 * `scope.fallbackSections`, the local `worktreeOrder` is suppressed for the group so server
 * ordering remains the single source of truth across Desktop, `Cmd+1..9`, and Remote sync.
 */
export function orderSidebarRows(
  rows: readonly Worktree[],
  workspaceId: string,
  order: {
    readonly worktreeOrder?: WorktreeOrder;
    readonly laneOrder?: Readonly<Record<string, readonly string[]>>;
    readonly scope?: LaneOrderScope;
  },
): Worktree[] {
  const scope = order.scope ?? { section: workspaceId, fallbackSections: [] };
  const serverCoversGroup = Boolean(
    order.laneOrder &&
    [scope.section, ...scope.fallbackSections].some((section) => (order.laneOrder?.[section]?.length ?? 0) > 0),
  );
  const localOrder: WorktreeOrder = serverCoversGroup ? {} : (order.worktreeOrder ?? {});
  const local = applyWorktreeOrder(new Map([[workspaceId, [...rows]]]), localOrder).get(workspaceId) ?? [];
  return applyLaneOrder(local, workspaceId, order.laneOrder, scope);
}

/** Whether this desktop shows the row before its unpinned ones. */
export function isPinnedLane(lifecycle: SidebarLaneLifecycle | undefined): boolean {
  return lifecycle?.state === "pinned" || (lifecycle?.state === "active" && (lifecycle.pinnedTabs?.length ?? 0) > 0);
}

/**
 * The orders this desktop's hub holds from earlier builds, as owner keys per member workspace, for
 * owners that store none yet. The hub gives a pinned, settled or snoozed row the next free position
 * and records no drag, so only rows without such a state count as ordered by one.
 */
export function hubOrdersByOwner(
  rowsByGroup: ReadonlyMap<string, Worktree[]>,
  projects: readonly RegisteredProject[],
  laneOrder: Readonly<Record<string, readonly string[]>> | undefined,
  scopes: ReadonlyMap<string, LaneOrderScope>,
  laneLifecycles?: Readonly<Record<string, SidebarLaneLifecycle>>,
): Record<string, string[]> {
  const orders: Record<string, string[]> = {};
  if (!laneOrder) return orders;
  for (const [groupId, rows] of rowsByGroup) {
    const scope = scopes.get(groupId) ?? { section: groupId, fallbackSections: [] };
    const ranked = new Set([scope.section, ...scope.fallbackSections].flatMap((section) => laneOrder[section] ?? []));
    const placed = applyLaneOrder(rows, groupId, laneOrder, scope);
    for (const memberId of new Set(rows.map((row) => row.workspaceId ?? groupId))) {
      const members = placed.filter((row) => (row.workspaceId ?? groupId) === memberId);
      const dragged = members.filter((row) => {
        const key = worktreeLifecycleKey(row, groupId, scope.ownerOf);
        const lifecycle = laneLifecycles?.[key];
        return ranked.has(key) && (lifecycle?.state ?? "active") === "active" && !isPinnedLane(lifecycle);
      });
      if (dragged.length < 2) continue;
      const repoRoot = projects.find((project) => project.workspaceId === memberId)?.repoRoot;
      orders[memberId] = members.map((row) => ownerRowKey(row, repoRoot));
    }
  }
  return orders;
}

/**
 * One project's rows in the order of whoever holds it. Within one machine's rows its owner's
 * document decides. The account document places a group's machines; without it (signed out, or a
 * machine outside it) the hub's order places their rows among each other.
 */
export function orderRowsByHolder(
  rows: Worktree[],
  workspaceId: string,
  projects: readonly RegisteredProject[],
  ownerOrders: OwnerOrders | undefined,
  laneOrder: Readonly<Record<string, readonly string[]>> | undefined,
  scope?: LaneOrderScope,
  laneLifecycles?: Readonly<Record<string, SidebarLaneLifecycle>>,
  accountKeyOf?: AccountKeyOf,
): Worktree[] {
  const isPinned = (row: Worktree) => isPinnedLane(laneLifecycles?.[worktreeLifecycleKey(row, workspaceId, scope?.ownerOf)]);
  const placed = applyLaneOrder(rows, workspaceId, laneOrder, scope);
  const owned = ownerOrders ? applyOwnerOrder(placed, workspaceId, projects, ownerOrders, isPinned) : placed;
  const machines = accountMachines(rows, workspaceId, projects, accountKeyOf);
  return machines ? placeByMachine(owned, workspaceId, machines, isPinned) : owned;
}

export type SidebarModelWithRows = {
  readonly model: SidebarModel;
  readonly worktreeByKey: Map<string, Worktree>;
};

/**
 * Builds the sidebar model alongside the exact `Worktree` payload each rendered node key selects,
 * so `Sidebar` click handling, `ShortcutHints`, and `Cmd+1..9` share one row table.
 */
export function buildSidebarModelWithRows(input: SidebarModelInput): SidebarModelWithRows {
  const dedupedProjects = deduplicateSidebarProjects(input.projects, input.hosts, input.remoteState, input.protectedWorkspaceIds);
  const groups = groupProjects(dedupedProjects);
  const naturalByProject = groupWorktreesByProject({ ...input, projects: dedupedProjects });
  const ownerOf = laneOwnerLookup(input.laneOwners);
  const worktreeByKey = new Map<string, Worktree>();
  const projects = groups.map((group) => {
    const workspaceId = group.primaryProject.workspaceId;
    const scope = laneOrderScope(group, ownerOf);
    const serverCoversGroup = Boolean(
      input.laneOrder &&
      [scope.section, ...scope.fallbackSections].some((section) => (input.laneOrder?.[section]?.length ?? 0) > 0),
    );
    const localOrder: WorktreeOrder = serverCoversGroup ? {} : input.worktreeOrder;
    const localRows = applyWorktreeOrder(new Map([[workspaceId, [...(naturalByProject.get(workspaceId) ?? [])]]]), localOrder).get(workspaceId) ?? [];
    const orderedRows = orderRowsByHolder(localRows, workspaceId, dedupedProjects,
      input.ownerOrders, input.laneOrder, scope, input.laneLifecycles, input.accountKeyOf);
    const node = projectNode(group, orderedRows, input, ownerOf);
    if (isStandaloneRemoteGroup(group)) {
      const standaloneNode = node.worktrees[0];
      if (standaloneNode) {
        const root = orderedRows.find((row) =>
          row.path === group.primaryProject.repoRoot
          && (row.workspaceId ?? workspaceId) === workspaceId)
          ?? projectRootWorktree(group.primaryProject, node.hostLabel ?? undefined);
        worktreeByKey.set(standaloneNode.key, root.workspaceId === workspaceId ? root : { ...root, workspaceId });
      }
    } else {
      for (const row of orderedRows) {
        worktreeByKey.set(worktreeSortableId(group.groupId, row.path, row.workspaceId), row);
      }
    }
    return node;
  });
  return {
    model: {
      schemaVersion: 1,
      revision: input.revision ?? 0,
      generatedAt: input.generatedAt,
      source: input.source,
      projects,
      collapsedGroupIds: projects.map((node) => node.groupId).filter((id) => input.collapsedGroupIds.has(id)),
      advancedFeatures: input.advancedFeatures,
      showWorktrees: input.showWorktrees ?? true,
      emptyState: input.projects.length === 0 ? "noProjects" : null,
      ...(input.syncStatus ? { syncStatus: input.syncStatus } : {}),
    },
    worktreeByKey,
  };
}

/** The sidebar as the desktop renders it: groups, order, labels, rows and static states. */
export function buildSidebarModel(input: SidebarModelInput): SidebarModel {
  return buildSidebarModelWithRows(input).model;
}

/** Active rows; a search can still find hidden (settled, snoozed, archived) rows to reopen them. */
export function filterSidebarModel(model: SidebarModel, query: string) {
  const searching = query.trim() !== "";
  return filterSidebarEntries(
    model.projects.map((node) => ({
      group: node,
      rows: node.worktrees.filter((row) =>
        searching || (row.lifecycle !== "settled" && row.lifecycle !== "snoozed" && row.lifecycle !== "archived"),
      ),
    })),
    query,
    { project: (node) => node.filterLabels, row: (row) => row.label },
  );
}

export function worktreeActivityKey(workspaceId: string, path: string): string {
  return `${workspaceId}\0${path}`;
}

/** One machine's rows inside a project: what stays on screen and what the toggle reveals. */
export type SidebarMachineBlock = {
  readonly machineKey: string;
  /** Every row of the machine in sidebar order; `shown` and `hidden` partition it. */
  readonly rows: readonly SidebarWorktreeNode[];
  readonly shown: readonly SidebarWorktreeNode[];
  readonly hidden: readonly SidebarWorktreeNode[];
};

/**
 * Splits a project's rows into one block per machine, in the order each machine first appears.
 * A machine's own checkout always shows; its worktrees stay hidden unless `keepVisible` says so
 * (the open row, a pinned row, a search hit). Rows from a snapshot that predates `machineKey`
 * all show, since there is no way to tell a checkout from a worktree there.
 */
export function sidebarMachineBlocks(
  rows: readonly SidebarWorktreeNode[],
  keepVisible: (node: SidebarWorktreeNode) => boolean,
): SidebarMachineBlock[] {
  const blocks = new Map<string, SidebarWorktreeNode[]>();
  for (const node of rows) {
    const key = node.machineKey ?? "";
    const block = blocks.get(key);
    if (block) block.push(node);
    else blocks.set(key, [node]);
  }
  return [...blocks].map(([machineKey, machineRows]) => {
    const visible = (node: SidebarWorktreeNode) => node.machineKey === undefined || node.root === true || keepVisible(node);
    return {
      machineKey,
      rows: machineRows,
      shown: machineRows.filter(visible),
      hidden: machineRows.filter((node) => !visible(node)),
    };
  });
}

export function sidebarMachineToggleId(groupId: string, machineKey: string): string {
  return `${groupId}\0${machineKey}`;
}

export type SidebarVisibleMachineBlock = SidebarMachineBlock & {
  readonly toggleId: string;
  readonly open: boolean;
  readonly visible: readonly SidebarWorktreeNode[];
};

export type SidebarVisibleProjectSection = {
  readonly project: SidebarProjectNode;
  readonly rows: readonly SidebarWorktreeNode[];
  readonly expanded: boolean;
  readonly blocks: readonly SidebarVisibleMachineBlock[];
};

export type SidebarVisibilityOptions = {
  readonly filterQuery?: string;
  readonly openMachines?: ReadonlySet<string>;
  readonly isRowActive?: (node: SidebarWorktreeNode, project: SidebarProjectNode) => boolean;
};

/**
 * Resolves each visible project section and machine block using the exact rules `SidebarView`
 * paints on screen: lifecycle hiding (`settled`/`snoozed`/`archived` outside search), filter query
 * matching + `forceExpanded`, collapsed project groups, and per-machine `> N worktrees` toggles.
 */
export function resolveVisibleSidebarSections(
  model: SidebarModel,
  options: SidebarVisibilityOptions = {},
): SidebarVisibleProjectSection[] {
  const filterQuery = options.filterQuery ?? "";
  const searching = filterQuery.trim() !== "";
  const listAll = model.showWorktrees !== false;
  const collapsed = new Set(model.collapsedGroupIds);
  const entries = filterSidebarModel(model, filterQuery);
  return entries.map(({ group: project, rows, forceExpanded }) => {
    const expanded = forceExpanded || !collapsed.has(project.groupId);
    // When every worktree is shown (showWorktrees on, or active search), there are no
    // per-machine `> N worktrees` toggles: preserve the flat cross-machine row order
    // so interleaved worktrees across machines stay where the user dragged them.
    const blocks: SidebarVisibleMachineBlock[] = listAll || searching
      ? [{
          machineKey: "",
          rows,
          shown: rows,
          hidden: [],
          toggleId: sidebarMachineToggleId(project.groupId, ""),
          open: false,
          visible: rows,
        }]
      : sidebarMachineBlocks(
          rows,
          (node) =>
            options.isRowActive?.(node, project) === true
            || node.lifecycle === "pinned",
        ).map((block) => {
          const toggleId = sidebarMachineToggleId(project.groupId, block.machineKey);
          const open = options.openMachines?.has(toggleId) === true;
          return {
            ...block,
            toggleId,
            open,
            visible: open ? block.rows : block.shown,
          };
        });
    return { project, rows, expanded, blocks };
  });
}

/** Every worktree node currently exposed in the sidebar tree, top to bottom. */
export function listVisibleSidebarNodes(
  model: SidebarModel,
  options: SidebarVisibilityOptions = {},
): SidebarWorktreeNode[] {
  const visible: SidebarWorktreeNode[] = [];
  for (const section of resolveVisibleSidebarSections(model, options)) {
    if (!section.expanded) continue;
    for (const block of section.blocks) {
      visible.push(...block.visible);
    }
  }
  return visible;
}

export type SidebarLiveSignals = {
  readonly activityByWorktreePath?: Readonly<Record<string, ActivitySummary | undefined>>;
  /** Workspace-scoped activity keyed by `worktreeActivityKey(workspaceId, path)`. Prevents cross-machine path collisions and enables paired (`daemon:`) rows. */
  readonly activityByWorktreeKey?: Readonly<Record<string, ActivitySummary | undefined>>;
  readonly unreadWorktreePaths?: Readonly<Record<string, boolean>>;
  readonly unreadWorktreeKeys?: Readonly<Record<string, boolean>>;
  readonly agentStateByPath?: Readonly<Record<string, AgentState | undefined>>;
  readonly activeWorkspaceId?: string;
  readonly activePath?: string;
  readonly isSupervisorTyping?: (worktreePath: string) => boolean;
};

/**
 * `outcome` is set only while the row shows an unseen completion whose program said how it ended;
 * focusing the pane marks the completion seen, which drops it.
 */
export type SidebarRowLive = { active: boolean; slot: SidebarSlotState; supervisorTyping: boolean; outcome?: AgentOutcome };

export type SidebarLive = {
  rows: Record<string, SidebarRowLive>;
  projects: Record<string, ProjectSlot>;
};

const isPairedNode = (node: { readonly workspaceId?: string | undefined }) => Boolean(node.workspaceId?.startsWith("daemon:"));

export function lookupWorktreeActivity(
  node: { readonly path: string; readonly workspaceId?: string | undefined },
  signals: Pick<SidebarLiveSignals, "activityByWorktreePath" | "activityByWorktreeKey">,
): ActivitySummary | undefined {
  if (node.workspaceId) {
    const scoped = signals.activityByWorktreeKey?.[worktreeActivityKey(node.workspaceId, node.path)];
    if (scoped !== undefined) return scoped;
  }
  return isPairedNode(node) ? undefined : signals.activityByWorktreePath?.[node.path];
}

export function lookupWorktreeUnread(
  node: { readonly path: string; readonly workspaceId?: string | undefined },
  signals: Pick<SidebarLiveSignals, "unreadWorktreePaths" | "unreadWorktreeKeys">,
): boolean {
  if (node.workspaceId) {
    const scoped = signals.unreadWorktreeKeys?.[worktreeActivityKey(node.workspaceId, node.path)];
    if (scoped !== undefined) return Boolean(scoped);
  }
  return !isPairedNode(node) && Boolean(signals.unreadWorktreePaths?.[node.path]);
}

/**
 * One worktree row's live state. Paired rows ignore path-only local signals (preventing a local
 * terminal at the same absolute path from lighting up a paired machine row), while still reading
 * their own workspace-scoped activity keyed by `worktreeActivityKey(workspaceId, path)`.
 */
export function worktreeRowLive(
  node: { readonly path: string; readonly workspaceId?: string | undefined },
  active: boolean,
  signals: SidebarLiveSignals,
): SidebarRowLive {
  const paired = isPairedNode(node);
  const summary = lookupWorktreeActivity(node, signals);
  const unread = !active && Boolean(summary?.hasUnread || lookupWorktreeUnread(node, signals));
  const slot = worktreeRowSlot({ activitySummary: summary, unread, agentState: paired ? undefined : signals.agentStateByPath?.[node.path] });
  const typing = signals.isSupervisorTyping?.(node.path) ?? false;
  const outcome = (slot === "done" || slot === "unread" || slot === "failed") ? summary?.outcome : undefined;
  return { active, slot, supervisorTyping: supervisorSlotWins(slot, isRemoteWorktreeRow(node), typing), ...(outcome ? { outcome } : {}) };
}

/**
 * The sidebar's live state, the only place either app derives it: per-row state and per-project
 * slot. Project slots count only what the filter box leaves visible.
 */
export function sidebarLiveState(model: SidebarModel, signals: SidebarLiveSignals, filterQuery: string): SidebarLive {
  const rows: Record<string, SidebarRowLive> = {};
  const projects: Record<string, ProjectSlot> = {};
  for (const project of model.projects) {
    const activeGroup = project.members.some((member) => member.workspaceId === signals.activeWorkspaceId);
    for (const node of project.worktrees) {
      const active = activeGroup && node.path === signals.activePath && node.workspaceId === signals.activeWorkspaceId;
      rows[node.key] = worktreeRowLive(node, active, signals);
    }
  }
  for (const { group: project, rows: visible } of filterSidebarModel(model, filterQuery)) {
    const activity = summarizeProjectActivity(
      visible,
      signals.activityByWorktreePath,
      signals.unreadWorktreePaths,
      signals.activityByWorktreeKey,
      signals.unreadWorktreeKeys,
    );
    const { status } = project;
    const statusSlot = status ? { status: { kind: status.kind, label: status.label }, title: status.title, connected: status.kind === "online" } : null;
    projects[project.groupId] = projectSlot({ status: statusSlot, activity, attentionState: projectAttentionState(activity) });
  }
  return { rows, projects };
}
