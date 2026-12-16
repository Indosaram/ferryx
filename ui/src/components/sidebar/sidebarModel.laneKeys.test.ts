import { describe, expect, it } from "vitest";

import { groupMemberSections, groupSectionId, laneOwnerLookup, laneOwnersOf } from "../../lib/accountProjectIdentity";
import type { PairedHostReachabilityView } from "../../lib/pairedHostReachability";
import { groupProjects } from "../../lib/projectGrouping";
import { worktreeLifecycleIdentity, type SidebarLaneLifecycle } from "../../lib/sidebarPersistence";
import { createFakeLaneHub, sidebarLaneState } from "../../test/fakeLaneHub";
import {
  AIR_LANE, AIR_ROOT, airViewer, GROUP_SECTION, PRO_LANE, PRO_ROOT, proViewer, QUALIFIED_KEYS, type MachineViewer,
} from "../../test/twoMachineSidebar";
import { buildSidebarModel, laneOrderScope, type SidebarModel, type SidebarModelInput } from "./sidebarModel";

const unsupported: PairedHostReachabilityView = { supported: false, entry: null };

function modelInput(
  viewer: MachineViewer,
  lane: { laneOrder?: Record<string, string[]>; laneLifecycles?: Record<string, SidebarLaneLifecycle> } = {},
  qualified = true,
): SidebarModelInput {
  return {
    source: "desktop",
    generatedAt: "2026-12-16T00:00:00.000Z",
    projects: viewer.projects,
    activeProjectId: viewer.activeProjectId,
    worktrees: viewer.worktrees,
    inactiveProjectWorktrees: viewer.inactiveProjectWorktrees,
    hosts: [],
    remoteState: viewer.remoteState,
    reachability: () => unsupported,
    worktreeOrder: {},
    collapsedGroupIds: new Set(),
    advancedFeatures: true,
    listingFailures: {},
    ...lane,
    ...(qualified ? { laneOwners: laneOwnersOf(viewer.projects, viewer.self, viewer.remoteState) } : {}),
  };
}

const groupKeys = (model: SidebarModel) => model.projects[0]!.worktrees.map((node) => node.lifecycleKey);
const nodeAt = (model: SidebarModel, path: string) => model.projects[0]!.worktrees.find((node) => node.path === path)!;
const ownerOf = (viewer: MachineViewer) => laneOwnerLookup(laneOwnersOf(viewer.projects, viewer.self, viewer.remoteState));

describe("machine-qualified sidebar lane keys", () => {
  it("keys a paired root row and its section the same from its owner and from a peer", () => {
    const air = airViewer();
    const pro = proViewer();
    expect(nodeAt(buildSidebarModel(modelInput(air)), PRO_ROOT.path).lifecycleKey).toBe(QUALIFIED_KEYS.proRoot);
    expect(nodeAt(buildSidebarModel(modelInput(pro)), PRO_ROOT.path).lifecycleKey).toBe(QUALIFIED_KEYS.proRoot);
    // The section a write names is the owner's, never the viewer's `daemon:` id.
    const fromPeer = worktreeLifecycleIdentity({ ...PRO_ROOT, workspaceId: air.pairedWorkspaceId }, "ferryx", ownerOf(air));
    const fromOwner = worktreeLifecycleIdentity(PRO_ROOT, "ferryx-pro", ownerOf(pro));
    expect(fromPeer).toEqual({ workspaceId: "mach-pro~ferryx-pro", worktreeKey: QUALIFIED_KEYS.proRoot });
    expect(fromOwner).toEqual(fromPeer);
  });

  it("orders a mixed-machine group under one section on both viewers even though their primaries differ", () => {
    const air = airViewer();
    const pro = proViewer();
    const airGroup = groupProjects(air.projects)[0]!;
    const proGroup = groupProjects(pro.projects)[0]!;
    expect(airGroup.primaryProject.workspaceId).toBe("ferryx");
    expect(proGroup.primaryProject.workspaceId).toBe("ferryx-pro");
    expect(groupSectionId(airGroup, ownerOf(air))).toBe(GROUP_SECTION);
    expect(groupSectionId(proGroup, ownerOf(pro))).toBe(GROUP_SECTION);
    expect(groupMemberSections(proGroup, ownerOf(pro))).toEqual([GROUP_SECTION, "mach-pro~ferryx-pro"]);
    expect(laneOrderScope(proGroup, ownerOf(pro))).toMatchObject({ section: GROUP_SECTION, fallbackSections: ["mach-pro~ferryx-pro"] });
  });

  it("reads a pin made on A as pinned on B against one hub", async () => {
    const hub = createFakeLaneHub();
    const air = airViewer();
    const target = worktreeLifecycleIdentity({ ...PRO_ROOT, workspaceId: air.pairedWorkspaceId }, "ferryx", ownerOf(air));
    await hub.transport.write({ worktreeKey: target.worktreeKey, workspaceId: target.workspaceId, path: PRO_ROOT.path, action: "pin", pinned: true });

    const lane = sidebarLaneState(await hub.transport.read());
    expect(nodeAt(buildSidebarModel(modelInput(proViewer(), lane)), PRO_ROOT.path).lifecycle).toBe("pinned");
    expect(nodeAt(buildSidebarModel(modelInput(air, lane)), PRO_ROOT.path).lifecycle).toBe("pinned");
  });

  it("shows the merged group in the same row order on both viewers with no drag on either", async () => {
    const hub = createFakeLaneHub();
    // Each machine's rows sit in their own section, as the legacy fill leaves them.
    hub.seed({ worktreeKey: QUALIFIED_KEYS.airLane, workspaceId: GROUP_SECTION, worktreePath: AIR_LANE.path, position: 0 });
    hub.seed({ worktreeKey: QUALIFIED_KEYS.airRoot, workspaceId: GROUP_SECTION, worktreePath: AIR_ROOT.path, position: 1 });
    hub.seed({ worktreeKey: QUALIFIED_KEYS.proLane, workspaceId: "mach-pro~ferryx-pro", worktreePath: PRO_LANE.path, position: 0 });
    hub.seed({ worktreeKey: QUALIFIED_KEYS.proRoot, workspaceId: "mach-pro~ferryx-pro", worktreePath: PRO_ROOT.path, position: 1 });
    const lane = sidebarLaneState(await hub.transport.read());

    const onAir = groupKeys(buildSidebarModel(modelInput(airViewer(), lane)));
    const onPro = groupKeys(buildSidebarModel(modelInput(proViewer(), lane)));
    expect(onAir).toEqual([QUALIFIED_KEYS.airLane, QUALIFIED_KEYS.airRoot, QUALIFIED_KEYS.proLane, QUALIFIED_KEYS.proRoot]);
    expect(onPro).toEqual(onAir);
  });

  it("ranks rows the group section lacks by the other member sections, then the local order", async () => {
    const hub = createFakeLaneHub();
    hub.seed({ worktreeKey: QUALIFIED_KEYS.proRoot, workspaceId: GROUP_SECTION, worktreePath: PRO_ROOT.path, position: 0 });
    hub.seed({ worktreeKey: QUALIFIED_KEYS.proLane, workspaceId: "mach-pro~ferryx-pro", worktreePath: PRO_LANE.path, position: 0 });
    const lane = sidebarLaneState(await hub.transport.read());
    const keys = groupKeys(buildSidebarModel(modelInput(proViewer(), lane)));
    expect(keys.slice(0, 2)).toEqual([QUALIFIED_KEYS.proRoot, QUALIFIED_KEYS.proLane]);
    expect(new Set(keys.slice(2))).toEqual(new Set([QUALIFIED_KEYS.airRoot, QUALIFIED_KEYS.airLane]));
  });

  it("keeps legacy keys and the primary's plain section before key format 2", () => {
    const air = airViewer();
    const model = buildSidebarModel(modelInput(air, {}, false));
    expect(nodeAt(model, PRO_ROOT.path).lifecycleKey).toBe("p:daemon:pro-ferryx/Users/pro/ferryx");
    expect(nodeAt(model, AIR_LANE.path).lifecycleKey).toBe("w:ferryx/air-lane");
    expect(laneOrderScope(groupProjects(air.projects)[0]!)).toEqual({ section: "ferryx", fallbackSections: [] });
  });

  it("keeps the legacy key for a row whose machine id is unknown", () => {
    const air = airViewer({ pairedMachine: undefined });
    const owners = laneOwnersOf(air.projects, null, air.remoteState);
    expect(owners).toEqual({});
    const model = buildSidebarModel({ ...modelInput(air, {}, false), laneOwners: owners });
    expect(nodeAt(model, PRO_ROOT.path).lifecycleKey).toBe("p:daemon:pro-ferryx/Users/pro/ferryx");
    expect(nodeAt(model, AIR_ROOT.path).lifecycleKey).toBe("p:ferryx/Users/air/ferryx");
    expect(groupSectionId(groupProjects(air.projects)[0]!, laneOwnerLookup(owners))).toBe("ferryx");
  });
});
