// The one place the desktop calls buildSidebarModel. The Sidebar renders this hook's model and
// desktopSidebarSync publishes this hook's model, so a builder input added for one reaches the
// other. Only the persisted state (order, collapsed set) differs in where it is read from: the
// Sidebar holds it in React state, the publisher reads storage because the Sidebar may be closed.
import { useEffect, useMemo, useReducer, useSyncExternalStore } from "react";

import { useAdvancedFeatures } from "../../lib/advancedFeatures";
import { useSidebarShowWorktrees } from "../../lib/generalSettings";
import { isMachineOffline, sshMachineKey, subscribeMachineContact } from "../../lib/machineContact";
import { getPairedHostReachability, subscribePairedHostReachability } from "../../lib/pairedHostReachability";
import { getPairedHostRoute, subscribePairedHostRoute } from "../../lib/pairedHostRoute";
import { getPairedHostPlatforms, resolvePairedHostPlatform, subscribePairedHostPlatforms } from "../../lib/pairedHostPlatform";
import type { RunTarget as ProjectTarget } from "../../lib/scopedContracts";
import { useTailscaleTargetsByHost } from "../../lib/tailscaleDiscovery";
import type { LaneOwner, SidebarLaneLifecycle, WorktreeOrder } from "../../lib/sidebarPersistence";
import { resolveSshHostPlatform, subscribeSshHosts, useSshHosts } from "../../lib/sshHosts";
import type { RegisteredProject } from "../../lib/tauri";
import type { ActiveAgent, AgentState, Worktree } from "../../lib/types";
import { remoteHostStore } from "../../state/remoteHostStore";
import { worktreeListingFailureStore } from "../../state/worktreeListingFailures";
import type { AccountKeyOf, OwnerOrders } from "./ownerOrder";
import { buildSidebarModel } from "./sidebarModel";
import type { SidebarSyncStatus } from "./sidebarSyncStatus";

export function agentStatesByPath(agents: Iterable<readonly [string, Pick<ActiveAgent, "state">]>): Record<string, AgentState> {
  return Object.fromEntries([...agents].map(([path, agent]) => [path, agent.state]));
}

const isSshHostOffline = (hostId: string): boolean => isMachineOffline(sshMachineKey(hostId));

export type DesktopSidebarSource = {
  readonly projects: RegisteredProject[];
  readonly activeProjectId: string | undefined;
  readonly worktrees: readonly Worktree[];
  readonly inactiveProjectWorktrees: Readonly<Record<string, Worktree[]>> | undefined;
  /** Why the sidebar is not synced (`sidebarSyncStatus`); absent when it is. */
  readonly syncStatus?: SidebarSyncStatus;
  /** SSH workspace IDs with live PTYs that must stay visible during holdover. */
  readonly protectedWorkspaceIds?: ReadonlySet<string>;
};

export type DesktopSidebarPersisted = {
  /** The pre-import `localStorage` order; ignored for any workspace the server orders. */
  readonly worktreeOrder: WorktreeOrder;
  readonly collapsedGroupIds: ReadonlySet<string>;
  /** The owner daemons' orders by workspace id (`SidebarModelInput.ownerOrders`). */
  readonly ownerOrders?: OwnerOrders;
  /** The account document's keys while it is the project list (`SidebarModelInput.accountKeyOf`). */
  readonly accountKeyOf?: AccountKeyOf;
  /**
   * The server-owned section order (`workspaceId -> lifecycle keys`). The sidebar reads its
   * order from here, so a drag outlives this window. Absent before the first server read (or
   * without a hub), which keeps the local order as the fallback.
   */
  readonly laneOrder?: Readonly<Record<string, readonly string[]>>;
  /** Per-row server state and folded pin set, keyed by lifecycle key. */
  readonly laneLifecycles?: Readonly<Record<string, SidebarLaneLifecycle>>;
  /** Each project's lane owner once the holder answered with key format 2 (`SidebarModelInput.laneOwners`). */
  readonly laneOwners?: Readonly<Record<string, LaneOwner>>;
};

/** Rows input (for drag-and-drop grouping) and the model, from the live desktop stores. */
export function useSidebarModel(source: DesktopSidebarSource, persisted: DesktopSidebarPersisted) {
  const { projects, activeProjectId, worktrees, inactiveProjectWorktrees, syncStatus, protectedWorkspaceIds } = source;
  const { hosts } = useSshHosts();
  const remoteState = useSyncExternalStore(remoteHostStore.subscribe, remoteHostStore.getState);
  const listingFailures = useSyncExternalStore(worktreeListingFailureStore.subscribe, worktreeListingFailureStore.getState);
  const advancedFeatures = useAdvancedFeatures();
  const showWorktrees = useSidebarShowWorktrees();
  const platforms = useSyncExternalStore(subscribePairedHostPlatforms, getPairedHostPlatforms, getPairedHostPlatforms);
  const tailscaleTargets = useTailscaleTargetsByHost();
  // Paired rows read reachability non-reactively, so rebuild whenever it changes.
  const [reachabilityVersion, bumpReachability] = useReducer((version: number) => version + 1, 0);
  useEffect(() => {
    const unsubReach = subscribePairedHostReachability(bumpReachability);
    const unsubRoute = subscribePairedHostRoute(bumpReachability);
    const unsubSsh = subscribeSshHosts(bumpReachability);
    const unsubContact = subscribeMachineContact(bumpReachability);
    return () => { unsubReach(); unsubRoute(); unsubSsh(); unsubContact(); };
  }, []);
  const rowsInput = useMemo(
    () => ({ worktrees, projects, activeProjectId, inactiveProjectWorktrees, hosts, remoteState, reachability: getPairedHostReachability, sshOffline: isSshHostOffline, route: getPairedHostRoute,
      ...(protectedWorkspaceIds ? { protectedWorkspaceIds } : {}),
      hostPlatformFor: (target: ProjectTarget) => {
        if (target.kind === "ssh") return resolveSshHostPlatform(target.hostId, tailscaleTargets.get(target.hostId), hosts);
        if (target.kind === "pairedDaemon") {
          return resolvePairedHostPlatform(target.hostId, remoteState.hosts[target.hostId]?.generation, platforms);
        }
        return null;
      },
    }),
    // eslint-disable-next-line react-hooks/exhaustive-deps -- reachabilityVersion invalidates the store reads inside
    [activeProjectId, hosts, inactiveProjectWorktrees, projects, worktrees, remoteState, reachabilityVersion, platforms, tailscaleTargets, protectedWorkspaceIds],
  );
  const { worktreeOrder, ownerOrders, accountKeyOf, collapsedGroupIds, laneOrder, laneLifecycles, laneOwners } = persisted;
  const model = useMemo(() => buildSidebarModel({
    ...rowsInput,
    source: "desktop",
    generatedAt: "",
    worktreeOrder,
    ...(ownerOrders ? { ownerOrders } : {}),
    ...(accountKeyOf ? { accountKeyOf } : {}),
    ...(laneOrder ? { laneOrder } : {}),
    ...(laneLifecycles ? { laneLifecycles } : {}),
    ...(laneOwners ? { laneOwners } : {}),
    collapsedGroupIds,
    advancedFeatures,
    showWorktrees,
    listingFailures,
    ...(syncStatus ? { syncStatus } : {}),
  }), [accountKeyOf, advancedFeatures, collapsedGroupIds, laneLifecycles, laneOrder, laneOwners, listingFailures, ownerOrders, rowsInput, showWorktrees, syncStatus, worktreeOrder]);
  return { model, rowsInput };
}
