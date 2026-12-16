import type { ReactNode } from "react";
import { act, cleanup, render } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { laneOwnersOf } from "../lib/accountProjectIdentity";
import type { PairedHostReachabilityView } from "../lib/pairedHostReachability";
import { LANE_LIFECYCLE_IMPORT_STORAGE_KEY, setLaneLifecycleTransport } from "../lib/sidebarPersistence";
import type { Worktree } from "../lib/types";
import { remoteHostStore } from "../state/remoteHostStore";
import { listShortcutWorktrees } from "../state/shortcutLadder";
import { createFakeLaneHub, sidebarLaneState } from "../test/fakeLaneHub";
import {
  AIR_LANE, AIR_ROOT, airViewer, GROUP_SECTION, PRO_LANE, PRO_ROOT, proViewer, QUALIFIED_KEYS, type MachineViewer,
} from "../test/twoMachineSidebar";
import { buildSidebarModel } from "./sidebar/sidebarModel";
import { SIDEBAR_COLLAPSED_PROJECTS_STORAGE_KEY } from "./Sidebar";

type DragData = { type: "sidebar-worktree"; workspaceId: string; worktreePath: string; rowWorkspaceId?: string };
type DragEvent = { active: { data: { current: DragData } }; over: { data: { current: DragData } } | null };

const dndHarness = vi.hoisted(() => ({
  props: null as null | { onDragStart?: (event: Omit<DragEvent, "over">) => void; onDragEnd?: (event: DragEvent) => void },
}));

vi.mock("@dnd-kit/core", () => ({
  DndContext: (props: { children: ReactNode; onDragStart?: (event: Omit<DragEvent, "over">) => void; onDragEnd?: (event: DragEvent) => void }) => {
    dndHarness.props = props;
    return props.children;
  },
  DragOverlay: ({ children }: { children: ReactNode }) => children,
  useDndMonitor: () => undefined,
  KeyboardSensor: function KeyboardSensor() {},
  PointerSensor: function PointerSensor() {},
  useSensor: (sensor: unknown, options?: unknown) => ({ sensor, options }),
  useSensors: (...sensors: unknown[]) => sensors,
}));

vi.mock("@dnd-kit/sortable", async (importOriginal) => {
  const original = await importOriginal<typeof import("@dnd-kit/sortable")>();
  return {
    ...original,
    SortableContext: ({ children }: { children: ReactNode }) => children,
    sortableKeyboardCoordinates: vi.fn(),
    useSortable: (args: { id: string }) => ({
      setNodeRef: vi.fn(), setActivatorNodeRef: vi.fn(), attributes: { "data-sortable-id": args.id },
      listeners: {}, transform: null, transition: undefined, isDragging: false,
    }),
  };
});

import { Sidebar } from "./Sidebar";

const unsupported: PairedHostReachabilityView = { supported: false, entry: null };

function renderedKeys(viewer: MachineViewer, lane: ReturnType<typeof sidebarLaneState>): string[] {
  return buildSidebarModel({
    source: "desktop", generatedAt: "", projects: viewer.projects, activeProjectId: viewer.activeProjectId,
    worktrees: viewer.worktrees, inactiveProjectWorktrees: viewer.inactiveProjectWorktrees, hosts: [],
    remoteState: viewer.remoteState, reachability: () => unsupported, worktreeOrder: {}, collapsedGroupIds: new Set(),
    advancedFeatures: true, listingFailures: {}, ...lane, laneOwners: laneOwnersOf(viewer.projects, viewer.self, viewer.remoteState),
  }).projects[0]!.worktrees.map((node) => node.lifecycleKey);
}

/** The drag payload a row carries: the viewer's group id, plus the row's own workspace id when it has one. */
function dragOf(viewer: MachineViewer, row: Worktree, paired: boolean): DragData {
  return { type: "sidebar-worktree", workspaceId: viewer.activeProjectId, worktreePath: row.path, ...(paired ? { rowWorkspaceId: viewer.pairedWorkspaceId } : {}) };
}

beforeEach(() => {
  localStorage.clear();
  localStorage.setItem("ferryx.sidebar.showWorktrees", "true");
  localStorage.setItem(SIDEBAR_COLLAPSED_PROJECTS_STORAGE_KEY, JSON.stringify([]));
  localStorage.setItem(LANE_LIFECYCLE_IMPORT_STORAGE_KEY, "imported");
});

afterEach(() => {
  cleanup();
  setLaneLifecycleTransport(null);
  remoteHostStore.reset();
  dndHarness.props = null;
});

describe("Sidebar drag in a mixed-machine group", () => {
  it("writes the group section with qualified keys in the rendered order, and the other viewer reads the same order", async () => {
    const hub = createFakeLaneHub();
    hub.seed({ worktreeKey: QUALIFIED_KEYS.airLane, workspaceId: GROUP_SECTION, worktreePath: AIR_LANE.path, position: 0 });
    hub.seed({ worktreeKey: QUALIFIED_KEYS.airRoot, workspaceId: GROUP_SECTION, worktreePath: AIR_ROOT.path, position: 1 });
    hub.seed({ worktreeKey: QUALIFIED_KEYS.proLane, workspaceId: "mach-pro~ferryx-pro", worktreePath: PRO_LANE.path, position: 0 });
    hub.seed({ worktreeKey: QUALIFIED_KEYS.proRoot, workspaceId: "mach-pro~ferryx-pro", worktreePath: PRO_ROOT.path, position: 1 });
    setLaneLifecycleTransport(hub.transport);
    const air = airViewer();
    remoteHostStore.setHosts(air.hosts);
    const lane = sidebarLaneState(await hub.transport.read());
    const before = renderedKeys(air, lane);
    expect(before).toEqual([QUALIFIED_KEYS.airLane, QUALIFIED_KEYS.airRoot, QUALIFIED_KEYS.proLane, QUALIFIED_KEYS.proRoot]);

    render(
      <Sidebar
        projects={air.projects} activeProjectId={air.activeProjectId} worktrees={air.worktrees}
        inactiveProjectWorktrees={air.inactiveProjectWorktrees} agents={[]} activePath=""
        laneOrder={lane.laneOrder} laneLifecycles={lane.laneLifecycles}
        laneOwners={laneOwnersOf(air.projects, air.self, air.remoteState)}
        onSelectWorktree={vi.fn()} onCreateWorktree={vi.fn()}
      />,
    );
    // Pro's root (last rendered) dropped onto Air's lane (first rendered).
    const active = dragOf(air, PRO_ROOT, true);
    const over = dragOf(air, AIR_LANE, false);
    await act(async () => {
      dndHarness.props!.onDragStart!({ active: { data: { current: active } } });
      dndHarness.props!.onDragEnd!({ active: { data: { current: active } }, over: { data: { current: over } } });
    });

    const moved = [QUALIFIED_KEYS.proRoot, QUALIFIED_KEYS.airLane, QUALIFIED_KEYS.airRoot, QUALIFIED_KEYS.proLane];
    expect(hub.reorderCalls).toEqual([{ workspaceId: GROUP_SECTION, identifiers: moved }]);
    const after = sidebarLaneState(await hub.transport.read());
    expect(renderedKeys(proViewer(), after)).toEqual(moved);
    expect(renderedKeys(air, after)).toEqual(moved);
  });

  it("numbers Cmd+1..9 in the rendered order of a mixed-machine group", async () => {
    const hub = createFakeLaneHub();
    hub.seed({ worktreeKey: QUALIFIED_KEYS.proLane, workspaceId: GROUP_SECTION, worktreePath: PRO_LANE.path, position: 0 });
    hub.seed({ worktreeKey: QUALIFIED_KEYS.airRoot, workspaceId: GROUP_SECTION, worktreePath: AIR_ROOT.path, position: 1 });
    hub.seed({ worktreeKey: QUALIFIED_KEYS.proRoot, workspaceId: GROUP_SECTION, worktreePath: PRO_ROOT.path, position: 2 });
    hub.seed({ worktreeKey: QUALIFIED_KEYS.airLane, workspaceId: GROUP_SECTION, worktreePath: AIR_LANE.path, position: 3 });
    const lane = sidebarLaneState(await hub.transport.read());
    for (const viewer of [airViewer(), proViewer()]) {
      const ladder = listShortcutWorktrees({
        projects: viewer.projects, activeProjectId: viewer.activeProjectId, activeWorktrees: viewer.worktrees,
        inactiveProjectWorktrees: viewer.inactiveProjectWorktrees, worktreeOrder: {}, laneOrder: lane.laneOrder,
        laneOwners: laneOwnersOf(viewer.projects, viewer.self, viewer.remoteState),
      });
      expect(ladder.map((row) => row.path)).toEqual([PRO_LANE.path, AIR_ROOT.path, PRO_ROOT.path, AIR_LANE.path]);
      expect(renderedKeys(viewer, lane)).toEqual([QUALIFIED_KEYS.proLane, QUALIFIED_KEYS.airRoot, QUALIFIED_KEYS.proRoot, QUALIFIED_KEYS.airLane]);
    }
  });
});
