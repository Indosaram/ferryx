import "@testing-library/jest-dom/vitest";
import { useState, type ReactNode } from "react";
import { act, cleanup, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { LANE_LIFECYCLE_IMPORT_STORAGE_KEY, setLaneLifecycleTransport } from "../lib/sidebarPersistence";
import { SIDEBAR_COLLAPSED_PROJECTS_STORAGE_KEY } from "../lib/storageKeys";
import type { RegisteredProject, Worktree } from "../lib/types";
import { remoteHostStore } from "../state/remoteHostStore";
import { createWorkspaceViewStore, workspaceViewStore } from "../state/workspaceViewSync";
import { createFakeLaneHub, sidebarLaneState } from "../test/fakeLaneHub";
import { createFakeViewOwner, whenViews } from "../test/fakeViewOwner";
import { ownerRowKey } from "./sidebar/ownerOrder";
import { hubOrdersByOwner, orderRowsByHolder, worktreeLifecycleKey } from "./sidebar/sidebarModel";

type DragData = { type: "sidebar-worktree"; workspaceId: string; worktreePath: string; rowWorkspaceId?: string };
type DragEvent = { active: { data: { current: DragData } }; over: { data: { current: DragData } } | null };

const dndHarness = vi.hoisted(() => ({
  props: null as null | { onDragStart?: (event: Omit<DragEvent, "over">) => void; onDragEnd?: (event: DragEvent) => void },
  /** What each rendered row hands to a drag, by path. */
  rows: new Map<string, DragData>(),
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
    useSortable: (args: { id: string; data?: DragData }) => {
      if (args.data?.type === "sidebar-worktree") dndHarness.rows.set(args.data.worktreePath, args.data);
      return {
        setNodeRef: vi.fn(), setActivatorNodeRef: vi.fn(), attributes: { "data-sortable-id": args.id },
        listeners: {}, transform: null, transition: undefined, isDragging: false,
      };
    },
  };
});

import { Sidebar } from "./Sidebar";

const row = (path: string, branch: string): Worktree => ({
  path, head: branch, branch, bare: false, detached: false, locked: null, prunable: null,
});
// A machine lists its own checkout too; the sidebar adds the row when a listing lacks it.
const main = row("/srv/repo", "main");
const one = row("/srv/repo-one", "one");
const two = row("/srv/repo-two", "two");
const keyOf = (worktree: Worktree) => ownerRowKey(worktree, { workspaceId: "repo", repoRoot: "/srv/repo" });
const ONE_TWO = [keyOf(main), keyOf(one), keyOf(two)];
const TWO_ONE = [keyOf(main), keyOf(two), keyOf(one)];

const remote = { repoRoot: "/srv/repo", gitRoot: "/srv/repo", gitRemote: "git@example.com:me/repo.git" };
const local: RegisteredProject = { workspaceId: "repo", repoRoot: "/home/me/repo", gitRoot: "/home/me/repo", gitRemote: remote.gitRemote };
const ssh: RegisteredProject = { ...remote, workspaceId: "ssh:repo", target: { kind: "ssh", hostId: "build" } };
const paired: RegisteredProject = {
  ...remote, workspaceId: `daemon:${"a".repeat(64)}`, remoteWorkspaceId: "repo", target: { kind: "pairedDaemon", hostId: "a" },
};

// A lone SSH project lists only its root, so its worktrees are reordered beside a local checkout.
const setups = [
  { name: "a local project", member: { ...local, repoRoot: "/srv/repo", gitRoot: "/srv/repo" }, projects: [{ ...local, repoRoot: "/srv/repo", gitRoot: "/srv/repo" }] },
  { name: "a paired project", member: paired, projects: [paired] },
  { name: "an SSH project beside a local checkout", member: ssh, projects: [local, ssh] },
];
type Setup = (typeof setups)[number];

type Lane = ReturnType<typeof sidebarLaneState>;
const NO_LANES: Lane = { laneOrder: {}, laneLifecycles: {} };

function Desktop({ setup, hub, initial }: { setup: Setup; hub: ReturnType<typeof createFakeLaneHub>; initial: Lane }) {
  const [lane, setLane] = useState(initial);
  const primary = setup.projects[0];
  const alone = primary.workspaceId === setup.member.workspaceId;
  return (
    <Sidebar
      projects={setup.projects} activeProjectId={primary.workspaceId}
      worktrees={alone ? [main, one, two] : [row(primary.repoRoot, "main")]}
      inactiveProjectWorktrees={alone ? {} : { [setup.member.workspaceId]: [main, one, two] }}
      agents={[]} activePath="" onSelectWorktree={vi.fn()} onCreateWorktree={vi.fn()}
      laneOrder={lane.laneOrder} laneLifecycles={lane.laneLifecycles}
      onRefreshLaneOrder={async () => setLane(sidebarLaneState(await hub.transport.read()))}
    />
  );
}

/** The order the first desktop shows. */
function shown(): string[] {
  return [...document.querySelectorAll("[data-shortcut-worktree-path]")]
    .map((element) => element.getAttribute("data-shortcut-worktree-path"))
    .flatMap((path) => [main, one, two].filter((worktree) => worktree.path === path).map(keyOf));
}

/** Drops the upper of the first desktop's rows "one" and "two" onto the lower one. */
async function dragUpperDown() {
  const upperIsOne = shown().indexOf(keyOf(one)) < shown().indexOf(keyOf(two));
  const active = { data: { current: dndHarness.rows.get((upperIsOne ? one : two).path)! } };
  const over = { data: { current: dndHarness.rows.get((upperIsOne ? two : one).path)! } };
  await act(async () => {
    dndHarness.props!.onDragStart!({ active });
    dndHarness.props!.onDragEnd!({ active, over });
  });
}

const sameOrder = (order: readonly string[] | undefined, expected: readonly string[]) =>
  JSON.stringify(order) === JSON.stringify(expected);

const second = createWorkspaceViewStore();

/** Two desktops of one owner. `gate.fail` makes the first desktop's writes fail with it. */
async function open(setup: Setup, lanes: Lane = NO_LANES, stored = ONE_TWO, expected = ONE_TWO) {
  const id = setup.member.workspaceId;
  const owner = createFakeViewOwner(id, { worktreeOrder: stored });
  const gate: { fail: unknown } = { fail: null };
  const transport = owner.owner.connect();
  const hub = createFakeLaneHub();
  setLaneLifecycleTransport(hub.transport);
  render(<Desktop setup={setup} hub={hub} initial={lanes} />);
  await act(async () => {
    workspaceViewStore.follow([{ ...owner.owner, connect: () => ({
      read: transport.read,
      write: async (base, change) => {
        if (gate.fail) throw gate.fail;
        return transport.write(base, change);
      },
    }) }]);
    second.follow([owner.owner]);
    await Promise.all([workspaceViewStore, second].map((store) =>
      whenViews(store, () => store.getSnapshot().views[id] !== undefined)));
  });
  expect(shown()).toEqual(expected);
  return { id, owner, gate, hub };
}

beforeEach(() => {
  localStorage.clear();
  localStorage.setItem("ferryx.sidebar.showWorktrees", "true");
  localStorage.setItem(SIDEBAR_COLLAPSED_PROJECTS_STORAGE_KEY, "[]");
  localStorage.setItem(LANE_LIFECYCLE_IMPORT_STORAGE_KEY, "imported");
  remoteHostStore.setHosts([{
    hostId: "a", name: "Alpha", address: "", transport: "relay", online: true, authStatus: "paired", grantScope: "machine",
  }]);
});

afterEach(() => {
  cleanup();
  workspaceViewStore.follow([]);
  second.follow([]);
  setLaneLifecycleTransport(null);
  remoteHostStore.reset();
  dndHarness.props = null;
  dndHarness.rows.clear();
});

describe.each(setups)("worktree order of $name on two desktops", (setup) => {
  it("follows each desktop's drag in turn", async () => {
    const { id, owner } = await open(setup);
    for (let turn = 0; turn < 2; turn += 1) {
      await dragUpperDown();
      await act(() => whenViews(second, () => sameOrder(second.getSnapshot().orders[id], TWO_ONE)));
      expect(owner.view.worktreeOrder).toEqual(TWO_ONE);
      expect(shown()).toEqual(TWO_ONE);

      await act(async () => {
        await second.reorder(id, ONE_TWO, TWO_ONE);
        await whenViews(workspaceViewStore, () => sameOrder(workspaceViewStore.getSnapshot().orders[id], ONE_TWO));
      });
      expect(shown()).toEqual(ONE_TWO);
    }
    expect(screen.queryByRole("alert")).toBeNull();
  });

  it("keeps an order the owner could not be reached for, and sends it with the owner's next answer", async () => {
    const { owner, gate } = await open(setup);
    gate.fail = { code: "MACHINE_SERVICE_UNAVAILABLE", message: "offline", details: {} };
    await dragUpperDown();
    expect(shown()).toEqual(TWO_ONE);
    expect(screen.getByRole("alert")).toHaveTextContent("The displayed order is temporary.");
    expect(owner.view.worktreeOrder).toEqual(ONE_TWO);

    gate.fail = null;
    await act(async () => {
      owner.change({ marks: [] });
      await whenViews(workspaceViewStore, () => !workspaceViewStore.getSnapshot().unsentOrder && owner.writes.length === 1);
    });
    expect(owner.view.worktreeOrder).toEqual(TWO_ONE);
    expect(shown()).toEqual(TWO_ONE);
    expect(screen.queryByRole("alert")).toBeNull();
  });

  it("says so when the owner refuses an order that was sent late", async () => {
    const { owner, gate } = await open(setup);
    gate.fail = { code: "MACHINE_SERVICE_UNAVAILABLE", message: "offline", details: {} };
    await dragUpperDown();

    gate.fail = { code: "INVALID_REQUEST", message: "refused", details: {} };
    await act(async () => {
      owner.change({ marks: [] });
      await whenViews(workspaceViewStore, () => workspaceViewStore.getSnapshot().refusedOrder);
    });
    expect(screen.getByRole("alert").textContent).toBe("Could not save worktree order.");
    expect(shown()).toEqual(ONE_TWO);

    gate.fail = null;
    await dragUpperDown();
    expect(owner.view.worktreeOrder).toEqual(TWO_ONE);
    expect(screen.queryByRole("alert")).toBeNull();
  });

  it("goes back to the owner's order when the owner refuses the drag", async () => {
    const { owner, gate } = await open(setup);
    gate.fail = { code: "INVALID_REQUEST", message: "refused", details: {} };
    await dragUpperDown();

    expect(screen.getByRole("alert")).toHaveTextContent("Could not save worktree order.");
    expect(shown()).toEqual(ONE_TWO);
    expect(owner.view.worktreeOrder).toEqual(ONE_TWO);
  });
});

it("gives a lone project's order to its owner only", async () => {
  const { owner, hub } = await open(setups[1]);
  await dragUpperDown();
  expect(owner.writes).toHaveLength(1);
  expect(hub.reorderCalls).toEqual([]);
});

const laneKey = (setup: Setup, worktree: Worktree) => worktreeLifecycleKey(worktree, setup.member.workspaceId);

it.each([setups[0], setups[1]])("keeps two desktops of $name together after one pin", async (setup) => {
  const pinned = laneKey(setup, one);
  const { id, owner } = await open(setup, {
    laneOrder: { [setup.member.workspaceId]: [pinned] }, laneLifecycles: { [pinned]: { state: "active", pullRequest: null } },
  });
  await dragUpperDown();
  await act(() => whenViews(second, () => sameOrder(second.getSnapshot().orders[id], TWO_ONE)));
  expect(owner.view.worktreeOrder).toEqual(TWO_ONE);
  expect(shown()).toEqual(TWO_ONE);
});

it.each([setups[0], setups[1]])("keeps a drag between two pinned rows of $name", async (setup) => {
  const keys = [main, one, two].map((worktree) => laneKey(setup, worktree));
  const { owner } = await open(setup, {
    laneOrder: { [setup.member.workspaceId]: keys },
    laneLifecycles: Object.fromEntries(keys.map((key) => [key, { state: "pinned" as const, pullRequest: null }])),
  });
  await dragUpperDown();
  expect(owner.view.worktreeOrder).toEqual(TWO_ONE);
  expect(shown()).toEqual(TWO_ONE);
});

it("copies a hub's order into an empty owner document once", async () => {
  const setup = setups[0];
  const id = setup.member.workspaceId;
  const lanes = { laneOrder: { [id]: [main, two, one].map((worktree) => laneKey(setup, worktree)) }, laneLifecycles: {} };
  const { owner } = await open(setup, lanes, [], TWO_ONE);
  await act(() => whenViews(second, () => sameOrder(second.getSnapshot().orders[id], TWO_ONE)));
  expect(owner.writes).toHaveLength(1);

  await act(async () => {
    await second.reorder(id, ONE_TWO, TWO_ONE);
    await whenViews(workspaceViewStore, () => sameOrder(workspaceViewStore.getSnapshot().orders[id], ONE_TWO));
  });
  expect(shown()).toEqual(ONE_TWO);
  expect(owner.writes).toHaveLength(2);
});

it("sends a drag beside a pinned row made before the owner's first answer", async () => {
  const setup = setups[1];
  const id = setup.member.workspaceId;
  const three = row("/srv/repo-three", "three");
  const owner = createFakeViewOwner(id, { worktreeOrder: [...ONE_TWO, keyOf(three)] });
  const transport = owner.owner.connect();
  let answer!: () => void;
  const reachable = new Promise<void>((resolve) => { answer = resolve; });
  workspaceViewStore.follow([{ ...owner.owner, connect: () => ({
    read: async (after) => { await reachable; return transport.read(after); },
    write: transport.write,
  }) }]);
  render(<Sidebar projects={setup.projects} activeProjectId={id} worktrees={[main, one, two, three]}
    agents={[]} activePath="" onSelectWorktree={vi.fn()} onCreateWorktree={vi.fn()}
    laneOrder={{ [id]: [laneKey(setup, three)] }}
    laneLifecycles={{ [laneKey(setup, three)]: { state: "pinned", pullRequest: null } }} />);
  await dragUpperDown();
  expect(owner.writes).toEqual([]);

  await act(async () => {
    answer();
    await whenViews(workspaceViewStore, () => owner.writes.length === 1
      && sameOrder(workspaceViewStore.getSnapshot().orders[id], owner.view.worktreeOrder));
  });
  expect(owner.view.worktreeOrder).toEqual([keyOf(three), ...TWO_ONE]);
});

it("takes no order from a hub that only holds pins and settled rows", () => {
  const id = paired.workspaceId;
  const keys = [main, two, one].map((worktree) => laneKey(setups[1], worktree));
  const copied = (state: "pinned" | "settled" | "active") => hubOrdersByOwner(new Map([[id, [main, one, two]]]), [paired],
    { [id]: keys }, new Map(), Object.fromEntries(keys.map((key) => [key, { state, pullRequest: null }])));
  expect(copied("pinned")).toEqual({});
  expect(copied("settled")).toEqual({});
  expect(copied("active")).toEqual({ [id]: TWO_ONE });
});

it("keeps a pinned row first over the owner's order", () => {
  const key = (worktree: Worktree) => worktreeLifecycleKey(worktree, paired.workspaceId);
  expect(orderRowsByHolder([one, two], paired.workspaceId, [paired], { [paired.workspaceId]: ONE_TWO },
    { [paired.workspaceId]: [key(two), key(one)] }, undefined, { [key(two)]: { state: "pinned" } })).toEqual([two, one]);
});
