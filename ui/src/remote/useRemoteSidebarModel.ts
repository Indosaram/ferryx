// The remote's sidebar per machine, read from that machine's desktop. Same contract as the
// supervisor feed: subscribe first, then fetch; refetch only on change events or when the
// connection is replaced, never on a timer.
import { useEffect, useMemo, useRef, useState } from "react";

import type { SidebarLiveSignals, SidebarModel, SidebarProjectNode, SidebarWorktreeNode } from "../components/sidebar/sidebarModel";
import { worktreeSortableId } from "../components/sidebar/sidebarRows";
import type { AttentionBySessionId } from "../lib/supervisorPanel/sessionAttention";
import type { HostPlatform } from "../lib/platform";
import { remoteSidebarSignals, type RemoteSidebarSelection, type RemoteSidebarSupervisor } from "./remoteSidebarLive";
import { loadRemoteSidebar, SIDEBAR_OFFLINE, type RemoteSidebarResult, type SidebarFetch } from "./remoteSidebarSource";
import { normalizeRemotePath, type RemoteSessionInventory, type RemoteSessionInventoryEntry } from "./remoteSessionInventory";
import type { LaneLifecycleModel } from "../lib/sidebarPersistence";
import { isResyncBoundaryFrame } from "./remoteSupervisor";
import { HOST_UNKNOWN, isHostUnknownError, userFacingError } from "../lib/userFacingError";
import { tr } from "../mail/app/i18n/language";
import { applyLaneLifecycleModel, parsePanelFrame } from "./supervisorPanel/panelModel";

export const SIDEBAR_CHANGED_FRAME = "sidebarChanged";

/**
 * One machine: the direct gateway, an account machine's tunnel, or a paired host behind the
 * relay's /host/{machineId} base. `fetchLike` carries the device token; `subscribe` delivers
 * every /api/v1/events frame. Change `connectionId` when the transport is replaced (a reconnect).
 */
export type RemoteSidebarMachine = {
  readonly machineId: string;
  readonly platform: HostPlatform;
  readonly label: string;
  /** Null while no connection to the machine is open: nothing is fetched or subscribed. */
  readonly fetchLike: SidebarFetch | null;
  readonly subscribe: (handler: (frame: unknown) => void) => () => void;
  readonly connectionId?: string;
  readonly inventory: RemoteSessionInventory | null;
  readonly selection: RemoteSidebarSelection | null;
  /** Presence says offline, or the last connect failed: the only cases worded as unreachable. */
  readonly unreachable?: boolean;
  /** The list shown while unconnected before any model loaded (built from discovery). */
  readonly fallback?: SidebarModel | null;
  /** Live worktree inventory already discovered for this machine (used to surface external/unloaded worktrees without extra sidebar fetches). */
  readonly discovered?: SidebarModel | null;
};

/** `disconnected`: online but no connection is open; the last or fallback list stays, unworded. */
export type RemoteSidebarState = "loading" | "ok" | "disconnected" | "offline" | "error";

export type RemoteSidebarSection = {
  readonly machineId: string;
  readonly platform: HostPlatform;
  /** The machine name the section is headed with when an account has several machines. */
  readonly label: string;
  readonly state: RemoteSidebarState;
  /** The last model that loaded; kept while a refetch fails so the section does not blank. */
  readonly model: SidebarModel | null;
  /** Session signals for sidebarLiveState; the view applies its filter when deriving live state. */
  readonly signals: SidebarLiveSignals | null;
  /** Running/known sessions on this machine, used by phone Home to let users pick sessions directly under each worktree. */
  readonly sessions?: readonly RemoteSessionInventoryEntry[];
  readonly error: { code: string; message: string } | null;
};

type Settled = Pick<RemoteSidebarSection, "state" | "model" | "error">;

function unreachableError(): { code: string; message: string } {
  return {
    code: SIDEBAR_OFFLINE,
    message: tr("This computer is not reachable", "이 컴퓨터에 연결할 수 없습니다."),
  };
}

/** A machine with no open connection: never fetched, so its state comes from presence alone. */
function unconnected(machine: RemoteSidebarMachine, previous: Settled | undefined): Settled {
  const model = previous?.model ?? machine.fallback ?? null;
  if (machine.unreachable) return { state: "offline", model, error: unreachableError() };
  return model ? { state: "disconnected", model, error: null } : { state: "loading", model: null, error: null };
}

export function frameOf(frame: unknown): Record<string, unknown> | null {
  let value = frame;
  if (typeof frame === "string") {
    try {
      value = JSON.parse(frame);
    } catch (err) {
      if (err instanceof SyntaxError) return null;
      throw err;
    }
  }
  return value !== null && typeof value === "object" && !Array.isArray(value) ? (value as Record<string, unknown>) : null;
}

/**
 * The published model changes only with `sidebarChanged`; a fresh, lagged or restarted socket may
 * have missed one, which the shared boundary decoder names. A model rebuilt from the inventory
 * also goes stale on any inventory change.
 */
function wantsRefetch(frame: unknown, model: SidebarModel | null): boolean {
  const event = frameOf(frame);
  if (event?.type === SIDEBAR_CHANGED_FRAME) return true;
  if (event?.type !== "inventoryInvalidated") return false;
  return isResyncBoundaryFrame(event) || model?.source === "inventory" || model?.live === false;
}

function settle(previous: Settled | undefined, result: RemoteSidebarResult): Settled {
  switch (result.kind) {
    case "ok":
      return { state: "ok", model: result.model, error: null };
    case "error":
      // A computer the relay no longer knows is offline; its raw refusal text is never kept.
      if (isHostUnknownError(result)) {
        return { state: "offline", model: previous?.model ?? null, error: { code: HOST_UNKNOWN, message: userFacingError(result) } };
      }
      return { state: result.code === SIDEBAR_OFFLINE ? "offline" : "error", model: previous?.model ?? null, error: result };
    default: {
      const unreachable: never = result;
      return unreachable;
    }
  }
}

/**
 * Additively merges discovered git worktrees (external/sibling/detached/unloaded worktrees already
 * fetched by machine discovery) into a desktop-published sidebar snapshot without issuing extra
 * `/api/v1/workspace/*` HTTP requests during `loadRemoteSidebar`.
 */
export function mergeDiscoveredSidebarModel(
  published: SidebarModel,
  discovered: SidebarModel | null | undefined,
): SidebarModel {
  if (!discovered) return published;
  const publishedWsIds = new Set<string>();
  for (const project of published.projects) {
    for (const member of project.members) publishedWsIds.add(member.workspaceId);
  }

  let changed = false;
  const nextProjects: SidebarProjectNode[] = published.projects.map((project) => {
    const localMemberIds = new Set(
      project.members.filter((m) => m.kind === "local").map((m) => m.workspaceId),
    );
    if (localMemberIds.size === 0) return project;

    const existingPaths = new Set(
      project.worktrees.map((w) => normalizeRemotePath(w.path)).filter((p): p is string => p !== null),
    );
    const existingSlugs = new Set(
      project.worktrees
        .filter((w) => w.worktreeSlug !== null)
        .map((w) => `${w.workspaceId}\u0000${w.worktreeSlug}`),
    );
    const existingRootWorkspaces = new Set(
      project.worktrees.filter((w) => w.worktreeSlug === null).map((w) => w.workspaceId),
    );

    const additions: SidebarWorktreeNode[] = [];
    for (const discProject of discovered.projects) {
      const syntheticRoot = `/${discProject.label.replace(/[\\/]/g, "_")}`;
      for (const cand of discProject.worktrees) {
        if (!localMemberIds.has(cand.workspaceId)) continue;
        const normCand = normalizeRemotePath(cand.path);
        if (normCand && existingPaths.has(normCand)) continue;
        if (cand.worktreeSlug !== null) {
          const slugKey = `${cand.workspaceId}\u0000${cand.worktreeSlug}`;
          if (existingSlugs.has(slugKey)) continue;
          existingSlugs.add(slugKey);
        } else if (cand.path === syntheticRoot && existingRootWorkspaces.has(cand.workspaceId)) {
          continue;
        }
        if (normCand) existingPaths.add(normCand);
        additions.push({
          ...cand,
          key: worktreeSortableId(project.groupId, cand.path, cand.workspaceId),
          hostLabel: project.hostLabel,
          hostPlatform: null,
          hostConnectivity: null,
        });
      }
    }

    if (additions.length === 0) return project;
    changed = true;
    const mergedWorktrees = [...project.worktrees, ...additions];
    return {
      ...project,
      worktrees: mergedWorktrees,
      worktreesEmptyHint: mergedWorktrees.length === 0 ? project.worktreesEmptyHint : null,
    };
  });

  if (published.signals === undefined) {
    for (const discProject of discovered.projects) {
      if (discProject.members.every((m) => !publishedWsIds.has(m.workspaceId))) {
        changed = true;
        for (const member of discProject.members) publishedWsIds.add(member.workspaceId);
        nextProjects.push(discProject);
      }
    }
  }

  return changed
    ? { ...published, projects: nextProjects, emptyState: nextProjects.length > 0 ? null : published.emptyState }
    : published;
}

export type RemoteSidebarModelInput = {
  readonly machines: readonly RemoteSidebarMachine[];
  /**
   * Account mode: every desktop of the account publishes every account project, so a project a
   * section lists through a paired member is dropped there when its machine has a section of its own.
   */
  readonly accountMode?: boolean;
  /** Each machine's hub supervisor, by machine id; drives the "supervisor typing" row slot. */
  readonly supervisors?: Readonly<Record<string, RemoteSidebarSupervisor>>;
  /** Each machine's daemon attention groups by backend session id (its supervisor panel snapshot). */
  readonly attention?: Readonly<Record<string, AttentionBySessionId>>;
  /** Changing it refetches every machine's sidebar, e.g. after this client deleted a worktree. */
  readonly refreshKey?: number;
};

/**
 * Each member's filter labels, in member order, as `projectFilterLabels` wrote them: a local member
 * adds its folder, any other its folder and host. Null when the snapshot does not line up.
 */
function memberFilterLabels(project: SidebarProjectNode): Map<string, readonly string[]> | null {
  const width = (kind: SidebarProjectNode["members"][number]["kind"]) => (kind === "local" ? 1 : 2);
  if (project.members.reduce((total, member) => total + width(member.kind), 0) !== project.filterLabels.length) return null;
  const labels = new Map<string, readonly string[]>();
  let at = 0;
  for (const member of project.members) {
    labels.set(member.workspaceId, project.filterLabels.slice(at, at + width(member.kind)));
    at += width(member.kind);
  }
  return labels;
}

/**
 * Drops from one machine's model the paired members (and their rows) whose machine has its own
 * section, so each project appears once, under the machine that owns it. A project left with no
 * member is dropped entirely; a paired member whose machine has no section stays. The header's
 * label, host, status and filter labels then describe the members that are left.
 */
export function dropMembersShownElsewhere(model: SidebarModel, sectionMachineId: string, sectionIds: ReadonlySet<string>): SidebarModel {
  let changed = false;
  const projects: SidebarProjectNode[] = [];
  for (const project of model.projects) {
    const elsewhere = new Set(project.members
      .filter((member) => member.kind === "paired" && member.machineId !== null
        && member.machineId !== sectionMachineId && sectionIds.has(member.machineId))
      .map((member) => member.workspaceId));
    if (elsewhere.size === 0) {
      projects.push(project);
      continue;
    }
    changed = true;
    const members = project.members.filter((member) => !elsewhere.has(member.workspaceId));
    if (members.length === 0) continue;
    const primaryDropped = elsewhere.has(project.primaryWorkspaceId);
    const primary = primaryDropped ? members[0]! : members.find((member) => member.workspaceId === project.primaryWorkspaceId) ?? members[0]!;
    const labels = memberFilterLabels(project);
    const [folder, host = null] = labels?.get(primary.workspaceId) ?? [];
    // A lone paired or SSH member names its host in the header (`groupHeaderShowsHost`).
    const showHost = members.length === 1 && primary.kind !== "local";
    projects.push({
      ...project,
      members,
      primaryWorkspaceId: primary.workspaceId,
      label: folder === undefined ? project.label : showHost && host ? `${folder} (${host})` : folder,
      // The host and the paired status were the dropped primary's; a snapshot carries neither for
      // the member that takes its place.
      hostLabel: primaryDropped ? (host ?? null) : project.hostLabel,
      status: primaryDropped ? null : project.status,
      filterLabels: labels ? members.flatMap((member) => labels.get(member.workspaceId) ?? []) : [project.label],
      worktrees: project.worktrees.filter((node) => !elsewhere.has(node.workspaceId)),
    });
  }
  if (!changed) return model;
  const kept = new Set(projects.map((project) => project.groupId));
  return {
    ...model,
    projects,
    collapsedGroupIds: model.collapsedGroupIds.filter((groupId) => kept.has(groupId)),
    emptyState: projects.length > 0 ? null : "noProjects",
  };
}

export function useRemoteSidebarModel({ machines, accountMode = false, supervisors, attention, refreshKey = 0 }: RemoteSidebarModelInput): RemoteSidebarSection[] {
  const machinesRef = useRef(machines);
  machinesRef.current = machines;
  const [settled, setSettled] = useState<Record<string, Settled>>({});
  const settledRef = useRef(settled);
  settledRef.current = settled;
  const key = `${refreshKey}\u0002${machines.map((m) => `${m.machineId}\u0000${m.connectionId ?? ""}`).join("\u0001")}`;

  useEffect(() => {
    const cleanups: Array<() => void> = [];
    for (const machine of machinesRef.current) {
      const { machineId } = machine;
      if (!machine.fetchLike) continue;
      let alive = true;
      let inFlight = false;
      let again = false;
      let lifecycle: LaneLifecycleModel | null = null;
      // A change during a fetch queues exactly one follow-up fetch instead of racing a second.
      const refetch = async () => {
        if (inFlight) {
          again = true;
          return;
        }
        inFlight = true;
        try {
          do {
            again = false;
            const current = machinesRef.current.find((m) => m.machineId === machineId) ?? machine;
            if (!current.fetchLike) return;
            let result: RemoteSidebarResult;
            try {
              result = await loadRemoteSidebar(current.fetchLike, (saved) => {
                // First load only: later reads keep the current model until the new one is whole.
                if (alive) setSettled((prev) => prev[machineId]?.model
                  ? prev
                  : { ...prev, [machineId]: settle(prev[machineId], { kind: "ok", model: saved }) });
              });
            } catch (err) {
              // A bug in the builder must not wedge this machine: the next change event retries.
              result = { kind: "error", code: "LOAD_FAILED", message: err instanceof Error ? err.message : String(err) };
            }
            if (!alive) return;
            const racedLifecycle = lifecycle;
            setSettled((prev) => {
              const next = settle(prev[machineId], result);
              return { ...prev, [machineId]: next.model && racedLifecycle
                ? { ...next, model: applyLaneLifecycleModel(next.model, racedLifecycle) }
                : next };
            });
          } while (again);
        } finally {
          inFlight = false;
        }
      };
      const unsubscribe = machine.subscribe((frame) => {
        const event = parsePanelFrame(frame);
        if (event?.type === "panel.lanes") {
          // A late frame with an older revision must not undo a newer model.
          if (event.model.revision < (lifecycle?.revision ?? -Infinity)) return;
          // The frame is the complete model (archived rows are omitted), so it replaces the raced
          // copy outright; merging would re-stamp deleted/archived rows onto every refetch.
          lifecycle = event.model;
          setSettled((previous) => {
            const current = previous[machineId];
            return current?.model
              ? { ...previous, [machineId]: { ...current, model: applyLaneLifecycleModel(current.model, event.model) } }
              : previous;
          });
          return;
        }
        if (wantsRefetch(frame, settledRef.current[machineId]?.model ?? null)) void refetch();
      });
      void refetch();
      cleanups.push(() => {
        alive = false;
        unsubscribe();
      });
    }
    return () => {
      for (const cleanup of cleanups) cleanup();
    };
  }, [key]);

  return useMemo(
    () => {
      const sectionIds = new Set(machines.map((m) => m.machineId));
      return machines.map((m): RemoteSidebarSection => {
        const entry = m.fetchLike
          ? settled[m.machineId] ?? { state: "loading", model: null, error: null }
          : unconnected(m, settled[m.machineId]);
        const merged = entry.model ? mergeDiscoveredSidebarModel(entry.model, m.discovered) : null;
        const baseModel = merged && accountMode ? dropMembersShownElsewhere(merged, m.machineId, sectionIds) : merged;
        // The gateway's OS says nothing about SSH/paired machines behind it. Older
        // snapshots lack per-row metadata; only those downstream rows get unknown.
        const model = baseModel ? {
          ...baseModel,
          projects: baseModel.projects.map((project) => ({
            ...project,
            worktrees: project.worktrees.map((node) => {
              const member = project.members.find((member) => member.workspaceId === node.workspaceId);
              const downstream = member?.kind === "ssh" || member?.kind === "paired"
                || node.workspaceId.startsWith("ssh:") || node.workspaceId.startsWith("daemon:");
              return downstream
                ? { ...node, hostPlatform: node.hostPlatform ?? "unknown" }
                : { ...node, hostLabel: null, hostPlatform: null, hostConnectivity: null };
            }),
          })),
        } : null;
        return {
          machineId: m.machineId,
          platform: m.platform,
          label: m.label,
          ...entry,
          model,
          signals: baseModel ? remoteSidebarSignals(baseModel, m.inventory, m.selection, supervisors?.[m.machineId] ?? null, attention?.[m.machineId]) : null,
          sessions: m.inventory?.entries ?? [],
        };
      });
    },
    [accountMode, machines, settled, supervisors, attention],
  );
}
