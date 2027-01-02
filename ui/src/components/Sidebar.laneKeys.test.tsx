import { useSyncExternalStore, type ReactNode } from "react";
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { laneOwnersOf } from "../lib/accountProjectIdentity";
import { ACCOUNT_SIDEBAR_SIGNED_OUT, applySidebarIntent, emptyAccountSidebarDocument, type AccountSidebarIntent, type AccountSidebarSnapshot } from "../lib/accountSidebarSync";
import { setAccountSidebarView } from "../lib/accountSidebarView";
import type { PairedHostReachabilityView } from "../lib/pairedHostReachability";
import { LANE_LIFECYCLE_IMPORT_STORAGE_KEY, setLaneLifecycleTransport } from "../lib/sidebarPersistence";
import type { RegisteredProject, Worktree } from "../lib/types";
import { remoteHostStore } from "../state/remoteHostStore";
import { listShortcutWorktrees } from "../state/shortcutLadder";
import { workspaceViewStore } from "../state/workspaceViewSync";
import { createFakeLaneHub, sidebarLaneState } from "../test/fakeLaneHub";
import { createFakeViewOwner, whenViews } from "../test/fakeViewOwner";
import {
  AIR_LANE, AIR_MACHINE, AIR_ROOT, airViewer, GROUP_SECTION, PRO_LANE, PRO_MACHINE, PRO_ROOT, proViewer, QUALIFIED_KEYS, type MachineViewer,
} from "../test/twoMachineSidebar";
import { buildSidebarModel, listVisibleSidebarNodes } from "./sidebar/sidebarModel";
import type { AccountKeyOf } from "./sidebar/ownerOrder";
import { SIDEBAR_COLLAPSED_PROJECTS_STORAGE_KEY, type SidebarShortcutViewState } from "./Sidebar";

type DragData = { type: "sidebar-worktree"; workspaceId: string; worktreePath: string; rowWorkspaceId?: string };
type DragEvent = { active: { data: { current: DragData } }; over: { data: { current: DragData } } | null };

const dndHarness = vi.hoisted(() => ({
  props: null as null | { onDragStart?: (event: Omit<DragEvent, "over">) => void; onDragEnd?: (event: DragEvent) => void },
}));

vi.mock("@dnd-kit/core", async (importOriginal) => {
  const original = await importOriginal<typeof import("@dnd-kit/core")>();
  return {
    ...original,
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
  };
});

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

function visibleRenderedKeys(viewer: MachineViewer, lane: ReturnType<typeof sidebarLaneState>, accountKeyOf?: AccountKeyOf): string[] {
  const model = buildSidebarModel({
    source: "desktop", generatedAt: "", projects: viewer.projects, activeProjectId: viewer.activeProjectId,
    worktrees: viewer.worktrees, inactiveProjectWorktrees: viewer.inactiveProjectWorktrees, hosts: [],
    remoteState: viewer.remoteState, reachability: () => unsupported, worktreeOrder: {}, collapsedGroupIds: new Set(),
    advancedFeatures: true, showWorktrees: true, listingFailures: {}, ...lane,
    ...(accountKeyOf ? { accountKeyOf } : {}),
    laneOwners: laneOwnersOf(viewer.projects, viewer.self, viewer.remoteState),
  });
  return listVisibleSidebarNodes(model).map((node) => node.lifecycleKey);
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
  setAccountSidebarView(null);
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
    const groupKeys = (viewer: MachineViewer, currentLane: ReturnType<typeof sidebarLaneState>) =>
      buildSidebarModel({
        source: "desktop", generatedAt: "", projects: viewer.projects, activeProjectId: viewer.activeProjectId,
        worktrees: viewer.worktrees, inactiveProjectWorktrees: viewer.inactiveProjectWorktrees, hosts: [],
        remoteState: viewer.remoteState, reachability: () => unsupported, worktreeOrder: {}, collapsedGroupIds: new Set(),
        advancedFeatures: true, listingFailures: {}, ...currentLane,
        laneOwners: laneOwnersOf(viewer.projects, viewer.self, viewer.remoteState),
      }).projects[0]!.worktrees.map((node) => node.lifecycleKey);
    const before = groupKeys(air, lane);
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
    expect(groupKeys(proViewer(), after)).toEqual(moved);
    expect(groupKeys(air, after)).toEqual(moved);
  });

  it("numbers Cmd+1..9 in the rendered order of a mixed-machine group", async () => {
    const hub = createFakeLaneHub();
    hub.seed({ worktreeKey: QUALIFIED_KEYS.proLane, workspaceId: GROUP_SECTION, worktreePath: PRO_LANE.path, position: 0 });
    hub.seed({ worktreeKey: QUALIFIED_KEYS.airRoot, workspaceId: GROUP_SECTION, worktreePath: AIR_ROOT.path, position: 1 });
    hub.seed({ worktreeKey: QUALIFIED_KEYS.proRoot, workspaceId: GROUP_SECTION, worktreePath: PRO_ROOT.path, position: 2 });
    hub.seed({ worktreeKey: QUALIFIED_KEYS.airLane, workspaceId: GROUP_SECTION, worktreePath: AIR_LANE.path, position: 3 });
    const lane = sidebarLaneState(await hub.transport.read());
    // When showWorktrees is on, a mixed-machine project preserves its flat interleaved cross-machine
    // order (no forced re-clustering by machine), so both rendered rows and Cmd+1..9 match it 1:1.
    for (const viewer of [airViewer(), proViewer()]) {
      const ladder = listShortcutWorktrees({
        projects: viewer.projects, activeProjectId: viewer.activeProjectId, activeWorktrees: viewer.worktrees,
        inactiveProjectWorktrees: viewer.inactiveProjectWorktrees, worktreeOrder: {}, laneOrder: lane.laneOrder,
        laneOwners: laneOwnersOf(viewer.projects, viewer.self, viewer.remoteState),
        showWorktrees: true,
      });
      expect(ladder.map((row) => row.path)).toEqual([PRO_LANE.path, AIR_ROOT.path, PRO_ROOT.path, AIR_LANE.path]);
      expect(visibleRenderedKeys(viewer, lane)).toEqual([
        QUALIFIED_KEYS.proLane,
        QUALIFIED_KEYS.airRoot,
        QUALIFIED_KEYS.proRoot,
        QUALIFIED_KEYS.airLane,
      ]);
    }
  });

  it("keeps Cmd+1..9 1:1 with rendered DOM rows across local folders, collapsed groups, machine toggles, and search", () => {
    localStorage.setItem("ferryx.sidebar.showWorktrees", "false");
    localStorage.setItem(SIDEBAR_COLLAPSED_PROJECTS_STORAGE_KEY, JSON.stringify(["daemon:piratetalk"]));

    const projects: RegisteredProject[] = [
      {
        workspaceId: "daemon:ferryx-pro",
        repoRoot: "/Users/pro/ferryx",
        gitRoot: "/Users/pro/ferryx",
        gitRemote: null,
        gitBranch: null,
        gitHead: null,
        target: { kind: "pairedDaemon", hostId: "host-pro" },
        remoteWorkspaceId: "remote-ferryx",
      },
      {
        workspaceId: "indo",
        repoRoot: "/Users/indo",
        gitRoot: null,
        gitRemote: null,
        gitBranch: null,
        gitHead: null,
      },
      {
        workspaceId: "daemon:piratetalk",
        repoRoot: "/home/indo/piratetalk",
        gitRoot: "/home/indo/piratetalk",
        gitRemote: null,
        gitBranch: null,
        gitHead: null,
        target: { kind: "pairedDaemon", hostId: "host-omarchy" },
        remoteWorkspaceId: "remote-piratetalk",
      },
      ...Array.from({ length: 9 }, (_, index): RegisteredProject => ({
        workspaceId: `daemon:remote-${index + 1}`,
        repoRoot: `/srv/remote-${index + 1}`,
        gitRoot: `/srv/remote-${index + 1}`,
        gitRemote: null,
        gitBranch: null,
        gitHead: null,
        target: { kind: "pairedDaemon", hostId: "host-omarchy" },
        remoteWorkspaceId: `remote-${index + 1}`,
      })),
    ];

    const mkWorktree = (path: string, workspaceId?: string): Worktree => ({
      workspaceId,
      path,
      head: "abc",
      branch: "main",
      bare: false,
      detached: false,
      locked: null,
      prunable: null,
    });
    const activeWorktrees = [
      mkWorktree("/Users/pro/ferryx", "daemon:ferryx-pro"),
      mkWorktree("/Users/pro/ferryx-wt/one", "daemon:ferryx-pro"),
      mkWorktree("/Users/pro/ferryx-wt/two", "daemon:ferryx-pro"),
    ];
    const inactiveProjectWorktrees = {
      "daemon:piratetalk": [mkWorktree("/home/indo/piratetalk", "daemon:piratetalk")],
    };

    let shortcutView: SidebarShortcutViewState | null = null;
    const { container } = render(
      <Sidebar
        projects={projects}
        activeProjectId="daemon:ferryx-pro"
        worktrees={activeWorktrees}
        inactiveProjectWorktrees={inactiveProjectWorktrees}
        agents={[]}
        activePath="/Users/pro/ferryx"
        onSelectWorktree={vi.fn()}
        onCreateWorktree={vi.fn()}
        onShortcutViewChange={(view) => {
          shortcutView = view;
        }}
      />,
    );

    const domRows = () =>
      Array.from(container.querySelectorAll<HTMLElement>("[data-shortcut-worktree-path]"))
        .slice(0, 9)
        .map((el) => `${el.dataset.shortcutWorkspaceId ?? ""}|${el.dataset.shortcutWorktreePath ?? ""}`);

    const ladderRows = () => {
      expect(shortcutView).not.toBeNull();
      return listShortcutWorktrees({
        projects,
        activeProjectId: "daemon:ferryx-pro",
        activeWorktrees,
        activeWorktreePath: "/Users/pro/ferryx",
        inactiveProjectWorktrees,
        worktreeOrder: shortcutView!.worktreeOrder,
        collapsedGroupIds: shortcutView!.collapsedGroupIds,
        showWorktrees: shortcutView!.showWorktrees,
        openMachines: shortcutView!.openMachines,
        filterQuery: shortcutView!.filterQuery,
        ...(shortcutView!.laneOrder ? { laneOrder: shortcutView!.laneOrder } : {}),
      }).map((row) => `${row.workspaceId ?? ""}|${row.path}`);
    };

    // Initial render: ferryx's 2 child worktrees are hidden behind `> 2 worktrees`, local `indo`
    // is Cmd+2, collapsed `piratetalk` is excluded, and subsequent remote rows fill Cmd+3..9.
    expect(ladderRows()).toEqual(domRows());
    expect(ladderRows().slice(0, 4)).toEqual([
      "daemon:ferryx-pro|/Users/pro/ferryx",
      "|/Users/indo",
      "daemon:remote-1|/srv/remote-1",
      "daemon:remote-2|/srv/remote-2",
    ]);

    // Clicking `> 2 worktrees` reveals ferryx's child rows on screen and inserts them at Cmd+2..3.
    fireEvent.click(screen.getByRole("button", { name: "2 worktrees" }));
    expect(ladderRows()).toEqual(domRows());
    expect(ladderRows().slice(0, 4)).toEqual([
      "daemon:ferryx-pro|/Users/pro/ferryx",
      "daemon:ferryx-pro|/Users/pro/ferryx-wt/one",
      "daemon:ferryx-pro|/Users/pro/ferryx-wt/two",
      "|/Users/indo",
    ]);

    // Filtering force-expands the collapsed `piratetalk` project and makes its row Cmd+1.
    fireEvent.click(screen.getByRole("button", { name: "Filter worktrees" }));
    fireEvent.change(screen.getByPlaceholderText("Filter worktrees"), { target: { value: "piratetalk" } });
    expect(ladderRows()).toEqual(domRows());
    expect(ladderRows()).toEqual(["daemon:piratetalk|/home/indo/piratetalk"]);
  });

  it("moves whole machine blocks cleanly when showWorktrees is false and sends SSH managed worktrees with ssh: scoped keys", async () => {
    localStorage.setItem("ferryx.sidebar.showWorktrees", "false");
    const reorder = vi.fn(async () => undefined);
    setLaneLifecycleTransport({
      read: vi.fn(async () => ({ sections: [], revision: 1 })),
      reorder,
      importOrder: vi.fn(async () => false),
      write: vi.fn(async () => { throw new Error("Unexpected lifecycle write"); }),
      writePinTabs: vi.fn(async () => { throw new Error("Unexpected pin write"); }),
    });

    const remote = "git@github.com:acme/ferryx.git";
    const sshProjects: RegisteredProject[] = [
      { workspaceId: "ferryx", repoRoot: "/local/ferryx", gitRoot: "/local/ferryx", gitRemote: remote },
      {
        workspaceId: "ssh:box:ferryx",
        repoRoot: "/remote/ferryx",
        gitRoot: "/remote/ferryx",
        gitRemote: remote,
        target: { kind: "ssh", hostId: "box" },
      },
    ];
    const localRoot: Worktree = {
      path: "/local/ferryx", head: "a", branch: "main", bare: false, detached: false, locked: null, prunable: null,
    };
    const localManaged: Worktree = {
      path: "/local/ferryx/.ferryx-worktrees/ferryx/feat", head: "b", branch: "ferryx/ferryx/feat",
      bare: false, detached: false, locked: null, prunable: null,
    };
    const sshRoot: Worktree = {
      workspaceId: "ssh:box:ferryx", path: "/remote/ferryx", head: "c", branch: "main",
      bare: false, detached: false, locked: null, prunable: null,
    };
    const sshManaged: Worktree = {
      workspaceId: "ssh:box:ferryx", path: "/remote/ferryx/.ferryx-worktrees/ferryx/feat",
      head: "d", branch: "ferryx/ferryx/feat", bare: false, detached: false, locked: null, prunable: null,
    };

    const initialKeys = [
      "p:ferryx/local/ferryx",
      "w:ferryx/feat",
      "p:ssh:box:ferryx/remote/ferryx",
      "w:ssh:box:ferryx/feat",
    ];
    render(
      <Sidebar
        projects={sshProjects}
        activeProjectId="ferryx"
        worktrees={[localRoot, localManaged]}
        inactiveProjectWorktrees={{ "ssh:box:ferryx": [sshRoot, sshManaged] }}
        agents={[]}
        activePath=""
        laneOrder={{ ferryx: initialKeys }}
        onSelectWorktree={vi.fn()}
        onCreateWorktree={vi.fn()}
      />,
    );

    // Drag SSH block root onto Local block root while showWorktrees=false:
    // Both SSH rows move as one block before both Local rows, and SSH's managed worktree keeps
    // its distinct `w:ssh:box:ferryx/feat` key rather than colliding with `w:ferryx/feat`.
    const active: DragData = { type: "sidebar-worktree", workspaceId: "ferryx", worktreePath: sshRoot.path, rowWorkspaceId: "ssh:box:ferryx" };
    const over: DragData = { type: "sidebar-worktree", workspaceId: "ferryx", worktreePath: localRoot.path };
    await act(async () => {
      dndHarness.props!.onDragStart!({ active: { data: { current: active } } });
      dndHarness.props!.onDragEnd!({ active: { data: { current: active } }, over: { data: { current: over } } });
    });

    expect(reorder).toHaveBeenCalledExactlyOnceWith("ferryx", [
      "p:ssh:box:ferryx/remote/ferryx",
      "w:ssh:box:ferryx/feat",
      "p:ferryx/local/ferryx",
      "w:ferryx/feat",
    ]);
  });
});

const AIR_KEY = `${AIR_MACHINE}/ferryx`;
const PRO_KEY = `${PRO_MACHINE}/ferryx-pro`;
const OTHER_KEY = `${AIR_MACHINE}/other`;
const ACCOUNT_KEYS: Record<string, string> = {
  ferryx: AIR_KEY, "daemon:air-ferryx": AIR_KEY, "ferryx-pro": PRO_KEY, "daemon:pro-ferryx": PRO_KEY,
};
const accountKeyOf: AccountKeyOf = (project) => ACCOUNT_KEYS[project.workspaceId] ?? null;

/** The one document both desktops follow; another project sits between the group's two machines. */
function createAccount() {
  const listeners = new Set<() => void>();
  let snapshot: AccountSidebarSnapshot = {
    ...ACCOUNT_SIDEBAR_SIGNED_OUT, received: true, status: "synced",
    document: {
      ...emptyAccountSidebarDocument(),
      projects: [AIR_KEY, OTHER_KEY, PRO_KEY].map((key) => {
        const [machineId, workspaceId] = key.split("/");
        return { key, machineId, workspaceId, label: workspaceId };
      }),
    },
  };
  const sync = {
    getSnapshot: () => snapshot,
    subscribe: (listener: () => void) => {
      listeners.add(listener);
      return () => { listeners.delete(listener); };
    },
  };
  const keys = () => snapshot.document!.projects.map((project) => project.key);
  return {
    keys,
    /** `viewer` with its projects as a signed-in desktop lists them, in document order. */
    signedIn: (viewer: MachineViewer): MachineViewer => ({
      ...viewer,
      projects: [...viewer.projects].sort((a, b) => keys().indexOf(accountKeyOf(a)!) - keys().indexOf(accountKeyOf(b)!)),
    }),
    view: {
      accountId: "acct", sync, keyOf: accountKeyOf,
      apply: (intent: AccountSidebarIntent) => {
        snapshot = { ...snapshot, document: applySidebarIntent(snapshot.document!, intent, AIR_MACHINE) };
        for (const listener of [...listeners]) listener();
        return true;
      },
    },
  };
}

describe("machines of one group in a signed-in account", () => {
  const AIR_FIRST = [QUALIFIED_KEYS.airRoot, QUALIFIED_KEYS.airLane, QUALIFIED_KEYS.proRoot, QUALIFIED_KEYS.proLane];
  const PRO_FIRST = [QUALIFIED_KEYS.proRoot, QUALIFIED_KEYS.proLane, QUALIFIED_KEYS.airRoot, QUALIFIED_KEYS.airLane];
  // Each desktop has its own hub, and the two disagree.
  const airLane = { laneOrder: { [GROUP_SECTION]: [QUALIFIED_KEYS.airRoot, QUALIFIED_KEYS.proRoot, QUALIFIED_KEYS.airLane, QUALIFIED_KEYS.proLane] }, laneLifecycles: {} };
  const proLane = { laneOrder: { [GROUP_SECTION]: [QUALIFIED_KEYS.proRoot, QUALIFIED_KEYS.airRoot, QUALIFIED_KEYS.airLane, QUALIFIED_KEYS.proLane] }, laneLifecycles: {} };

  function Desktop({ account, viewer, lane }: { account: ReturnType<typeof createAccount>; viewer: MachineViewer; lane: ReturnType<typeof sidebarLaneState> }) {
    useSyncExternalStore(account.view.sync.subscribe, account.view.sync.getSnapshot);
    const signedIn = account.signedIn(viewer);
    return (
      <Sidebar
        projects={signedIn.projects} activeProjectId={viewer.activeProjectId} worktrees={viewer.worktrees}
        inactiveProjectWorktrees={viewer.inactiveProjectWorktrees} agents={[]} activePath=""
        laneOrder={lane.laneOrder} laneLifecycles={lane.laneLifecycles}
        laneOwners={laneOwnersOf(viewer.projects, viewer.self, viewer.remoteState)}
        onSelectWorktree={vi.fn()} onCreateWorktree={vi.fn()}
      />
    );
  }

  const PATHS: Record<string, string> = {
    [QUALIFIED_KEYS.airRoot]: AIR_ROOT.path, [QUALIFIED_KEYS.airLane]: AIR_LANE.path,
    [QUALIFIED_KEYS.proRoot]: PRO_ROOT.path, [QUALIFIED_KEYS.proLane]: PRO_LANE.path,
  };
  const rendered = () => [...document.querySelectorAll("[data-shortcut-worktree-path]")]
    .map((element) => element.getAttribute("data-shortcut-worktree-path"));

  it("takes back the notice of a refused order once a machine was moved", async () => {
    const refused = createFakeViewOwner("other");
    workspaceViewStore.follow([{ ...refused.owner, connect: () => ({
      ...refused.owner.connect(),
      write: async () => { throw { code: "INVALID_REQUEST", message: "refused", details: {} }; },
    }) }]);
    try {
      await whenViews(workspaceViewStore, () => workspaceViewStore.getSnapshot().views.other !== undefined);
      await expect(workspaceViewStore.reorder("other", ["b", "a"], ["a", "b"])).rejects.toMatchObject({ code: "INVALID_REQUEST" });

      const account = createAccount();
      const viewer = airViewer();
      remoteHostStore.setHosts(viewer.hosts);
      setAccountSidebarView(account.view);
      render(<Desktop account={account} viewer={viewer} lane={airLane} />);
      expect(screen.getByRole("alert").textContent).toBe("Could not save worktree order.");

      const from = dragOf(viewer, PRO_ROOT, true);
      await act(async () => {
        dndHarness.props!.onDragStart!({ active: { data: { current: from } } });
        dndHarness.props!.onDragEnd!({ active: { data: { current: from } }, over: { data: { current: dragOf(viewer, AIR_ROOT, false) } } });
      });
      expect(account.keys()).toEqual([PRO_KEY, OTHER_KEY, AIR_KEY]);
      expect(screen.queryByRole("alert")).toBeNull();
    } finally {
      workspaceViewStore.follow([]);
    }
  });

  it("follows a drag past the other machine on both desktops, each with its own hub", async () => {
    const hub = createFakeLaneHub();
    setLaneLifecycleTransport(hub.transport);
    const account = createAccount();
    const both = () => [visibleRenderedKeys(account.signedIn(airViewer()), airLane, accountKeyOf),
      visibleRenderedKeys(account.signedIn(proViewer()), proLane, accountKeyOf)];
    expect(both()).toEqual([AIR_FIRST, AIR_FIRST]);

    const drag = async (viewer: MachineViewer, lane: typeof airLane, from: DragData, to: DragData, expected: readonly string[]) => {
      remoteHostStore.setHosts(viewer.hosts);
      setAccountSidebarView(account.view);
      const desktop = render(<Desktop account={account} viewer={viewer} lane={lane} />);
      await act(async () => {
        dndHarness.props!.onDragStart!({ active: { data: { current: from } } });
        dndHarness.props!.onDragEnd!({ active: { data: { current: from } }, over: { data: { current: to } } });
      });
      expect(rendered()).toEqual(expected.map((key) => PATHS[key]));
      expect(screen.queryByRole("alert")).toBeNull();
      desktop.unmount();
    };

    const air = airViewer();
    await drag(air, airLane, dragOf(air, PRO_ROOT, true), dragOf(air, AIR_ROOT, false), PRO_FIRST);
    expect(account.keys()).toEqual([PRO_KEY, OTHER_KEY, AIR_KEY]);
    expect(both()).toEqual([PRO_FIRST, PRO_FIRST]);

    const pro = proViewer();
    await drag(pro, proLane, dragOf(pro, PRO_LANE, false), dragOf(pro, AIR_LANE, true), AIR_FIRST);
    expect(account.keys()).toEqual([AIR_KEY, OTHER_KEY, PRO_KEY]);
    expect(both()).toEqual([AIR_FIRST, AIR_FIRST]);
    expect(hub.reorderCalls).toEqual([]);
  });

  it("numbers Cmd+1..9 by the account's machine order", () => {
    const account = createAccount();
    setAccountSidebarView(account.view);
    const viewer = account.signedIn(proViewer());
    const ladder = listShortcutWorktrees({
      projects: viewer.projects, activeProjectId: viewer.activeProjectId, activeWorktrees: viewer.worktrees,
      inactiveProjectWorktrees: viewer.inactiveProjectWorktrees, laneOrder: proLane.laneOrder, remoteState: viewer.remoteState,
      laneOwners: laneOwnersOf(viewer.projects, viewer.self, viewer.remoteState),
    });
    expect(ladder.map((row) => row.path)).toEqual(AIR_FIRST.map((key) => PATHS[key]));
  });
});
