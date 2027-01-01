import { act, cleanup, render, renderHook, screen, waitFor, type RenderHookResult } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import { sidebarLiveState, type SidebarModel, type SidebarProjectNode } from "../components/sidebar/sidebarModel";
import { SidebarView } from "../components/sidebar/SidebarView";
import { laneLifecycleKey } from "../lib/sidebarPersistence";
import type { SupervisorHttpResponse } from "./remoteSupervisor";
import type { RemoteSessionInventory } from "./remoteSessionInventory";
import { dropMembersShownElsewhere } from "./sectionMembers";
import { useRemoteSidebarModel, type RemoteSidebarMachine } from "./useRemoteSidebarModel";
import { loadRemoteSidebar } from "./remoteSidebarSource";
import { useRemoteSidebarMachines } from "./useRemoteSidebarMachines";
import { createSupervisorFrameBus } from "./home/machineSupervisorSources";

/** The real builder, with a switch that makes its next call throw like a builder bug would. */
const builder = vi.hoisted(() => ({ throwNext: false }));
vi.mock("../components/sidebar/sidebarModel", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../components/sidebar/sidebarModel")>();
  return {
    ...actual,
    buildSidebarModel: (input: Parameters<typeof actual.buildSidebarModel>[0]) => {
      if (builder.throwNext) {
        builder.throwNext = false;
        throw new TypeError("builder bug");
      }
      return actual.buildSidebarModel(input);
    },
  };
});

const json = (status: number, body: unknown): SupervisorHttpResponse => ({ status, body: new TextEncoder().encode(JSON.stringify(body)) });

const published = (revision: number, label: string): SidebarModel => ({
  schemaVersion: 1, revision, generatedAt: "2026-10-24T00:00:00.000Z", source: "desktop",
  projects: [{
    groupId: "ferryx", label, hostLabel: null, members: [{ workspaceId: "ferryx", kind: "local", machineId: null }],
    primaryWorkspaceId: "ferryx", status: null, filterLabels: ["ferryx"], worktreesEmptyHint: null,
    worktrees: [{ key: "sidebar-worktree:ferryx:/code/ferryx", workspaceId: "ferryx", path: "/code/ferryx", worktreeSlug: null,
      lifecycleKey: laneLifecycleKey({ workspaceId: "ferryx", path: "/code/ferryx", worktreeSlug: null }), lifecycle: "active" as const, pinnedTabs: [],
      label: "ferryx", hostLabel: null, hostPlatform: null, hostConnectivity: null, stale: false, listingFailure: null }],
  }],
  collapsedGroupIds: ["ferryx"], advancedFeatures: true, emptyState: null,
});

const REMOTE = "git@github.com:indo/ferryx.git";
/** An older desktop: the sidebar route is missing, the inventory routes answer. */
const inventoryRoutes: Record<string, SupervisorHttpResponse> = {
  "/api/v1/workspace/sidebar": json(404, { code: "NOT_FOUND" }),
  "/api/v1/workspace/projects?scope=auto": json(400, { code: "INVALID_REQUEST" }),
  "/api/v1/workspace/projects": json(200, { projects: [
    { workspaceId: "ferryx", repoRoot: "/code/ferryx", gitRoot: "/code/ferryx", gitRemote: REMOTE, availability: "ready" },
    { workspaceId: "gone", repoRoot: "/code/gone", availability: "missing" },
  ] }),
  "/api/v1/workspace/worktrees?workspaceId=ferryx": json(200, { worktrees: [
    { workspaceId: "ferryx", identity: null, path: "/code/ferryx", head: "a", branch: "refs/heads/main", bare: false, detached: false, locked: null, prunable: null, managed: false },
    { workspaceId: "ferryx", identity: { wsId: "ferryx", slug: "relay" }, path: "/code/ferryx/.orca-worktrees/relay", head: "b",
      branch: "orca/ferryx/relay", bare: false, detached: false, locked: null, prunable: null, managed: true },
  ] }),
  "/api/v1/workspace/state": json(200, { projects: [
    { workspaceId: "ssh:box", hostLabel: "Build box", worktrees: [{ worktreeSlug: null, worktreeLabel: "infra" }] },
  ] }),
};

function fakeMachine(routes: () => Record<string, SupervisorHttpResponse>, over: Partial<RemoteSidebarMachine> = {}) {
  const log: string[] = [];
  const handlers = new Set<(frame: unknown) => void>();
  const fetchLike = vi.fn((path: string) => {
    log.push(`fetch ${path}`);
    return Promise.resolve(routes()[path] ?? json(500, {}));
  });
  const machine: RemoteSidebarMachine = {
    machineId: "m1", platform: "unknown", label: "Studio", fetchLike, inventory: null, selection: null,
    subscribe: (handler) => {
      log.push("subscribe");
      handlers.add(handler);
      return () => handlers.delete(handler);
    },
    ...over,
  };
  const emit = (frame: unknown) => act(() => handlers.forEach((handler) => handler(frame)));
  const sidebarFetches = () => fetchLike.mock.calls.filter(([path]) => path === "/api/v1/workspace/sidebar").length;
  return { machine, fetchLike, log, emit, handlers, sidebarFetches };
}

afterEach(() => {
  cleanup();
  vi.useRealTimers();
  builder.throwNext = false;
});

describe("useRemoteSidebarModel", () => {
  it.each([
    {}, { hostPlatform: null, hostConnectivity: null },
    { hostPlatform: "linux", hostConnectivity: "ssh" },
    { hostPlatform: "macos", hostConnectivity: "online" },
    { hostPlatform: "windows", hostConnectivity: "offline" },
    { hostPlatform: "unknown", hostConnectivity: "checking" },
  ])("accepts old and new published row metadata %j", async (metadata) => {
    const snapshot = published(1, "ferryx");
    const node = snapshot.projects[0].worktrees[0];
    delete node.hostPlatform;
    delete node.hostConnectivity;
    Object.assign(node, metadata);
    const m = fakeMachine(() => ({ "/api/v1/workspace/sidebar": json(200, { model: snapshot }) }));
    expect(await loadRemoteSidebar(m.machine.fetchLike!)).toEqual({ kind: "ok", model: snapshot });
    expect(m.fetchLike).toHaveBeenCalledTimes(1);
  });

  it.each([{ hostPlatform: 123 }, { hostPlatform: "darwin" }, { hostConnectivity: 123 }, { hostConnectivity: "relay" }])(
    "rejects malformed published row metadata %j", async (metadata) => {
      const snapshot = published(1, "ferryx");
      Object.assign(snapshot.projects[0].worktrees[0], metadata);
      const m = fakeMachine(() => ({ ...inventoryRoutes, "/api/v1/workspace/sidebar": json(200, { model: snapshot }) }));
      const result = await loadRemoteSidebar(m.machine.fetchLike!);
      expect(result.kind === "ok" && result.model.source).toBe("inventory");
    },
  );

  it("does not project a macOS gateway's platform onto downstream SSH or paired rows", async () => {
    const snapshot = published(1, "ferryx");
    const project = snapshot.projects[0];
    const local = project.worktrees[0];
    project.members.push({ workspaceId: "ssh:old", kind: "ssh", machineId: null }, { workspaceId: "daemon:new", kind: "paired", machineId: "downstream" });
    project.worktrees.push(
      { ...local, key: "ssh", workspaceId: "ssh:old", hostLabel: "Old SSH", hostPlatform: undefined, hostConnectivity: undefined },
      { ...local, key: "paired", workspaceId: "daemon:new", hostLabel: "Windows", hostPlatform: "windows", hostConnectivity: "offline" },
    );
    const m = fakeMachine(() => ({ "/api/v1/workspace/sidebar": json(200, { model: snapshot }) }), { platform: "macos" });
    let rendered!: RenderHookResult<ReturnType<typeof useRemoteSidebarModel>, unknown>;
    // act drains the exact resolved fetch/update chain; no timer or polling required.
    await act(async () => { rendered = renderHook(() => useRemoteSidebarModel({ machines: [m.machine] })); });
    const section = rendered.result.current[0];
    expect(section.state).toBe("ok");
    expect(section.platform).toBe("macos");
    expect(section.model?.projects[0].worktrees).toEqual([
      expect.objectContaining({ hostLabel: null, hostPlatform: null, hostConnectivity: null }),
      expect.objectContaining({ workspaceId: "ssh:old", hostPlatform: "unknown" }),
      expect.objectContaining({ workspaceId: "daemon:new", hostPlatform: "windows", hostConnectivity: "offline" }),
    ]);
  });

  it("keeps a direct section unknown without authenticated metadata, regardless of the browser platform", async () => {
    const descriptor = Object.getOwnPropertyDescriptor(navigator, "platform");
    Object.defineProperty(navigator, "platform", { configurable: true, value: "MacIntel" });
    try {
      const bus = createSupervisorFrameBus();
      const fetchLike = async () => json(200, { model: published(1, "ferryx") });
      const { result, rerender } = renderHook(({ platform }: { platform?: string }) => {
        const machines = useRemoteSidebarMachines({ kind: "direct", fetchLike, platform, connectionId: "gateway", inventory: null, bus, selection: null });
        return useRemoteSidebarModel({ machines });
      }, { initialProps: {} });
      expect(result.current[0].platform).toBe("unknown");
      await act(async () => { rerender({ platform: "win32" }); });
      expect(result.current[0].platform).toBe("windows");
    } finally {
      if (descriptor) Object.defineProperty(navigator, "platform", descriptor);
      else Reflect.deleteProperty(navigator, "platform");
    }
  });

  it("shows the model the desktop published, subscribing before the first fetch", async () => {
    const m = fakeMachine(() => ({ "/api/v1/workspace/sidebar": json(200, { model: published(3, "ferryx") }) }));
    const { result } = renderHook(() => useRemoteSidebarModel({ machines: [m.machine] }));

    await waitFor(() => expect(result.current[0]?.state).toBe("ok"));

    expect(result.current[0]?.model).toEqual(published(3, "ferryx"));
    expect(m.log.slice(0, 2)).toEqual(["subscribe", "fetch /api/v1/workspace/sidebar"]);
    expect(m.fetchLike).toHaveBeenCalledTimes(1);
  });

  it("builds the model from the inventory when the desktop has published none", async () => {
    const m = fakeMachine(() => ({ ...inventoryRoutes, "/api/v1/workspace/sidebar": json(200, { model: null }) }));
    const { result } = renderHook(() => useRemoteSidebarModel({ machines: [m.machine] }));

    await waitFor(() => expect(result.current[0]?.state).toBe("ok"));

    const model = result.current[0]?.model;
    expect(model?.source).toBe("inventory");
    // No desktop preference to honour: the Supervisor tab is offered (SidebarView reads this).
    expect(model?.advancedFeatures).toBe(true);
    expect(model?.projects.map((p) => [p.groupId, p.label, p.worktrees.map((w) => w.label)])).toEqual([
      ["ferryx", "ferryx", ["main", "relay"]],
      ["gone", "gone", ["gone"]],
      ["ssh:box", "infra (Build box)", ["infra"]],
    ]);
    expect(model?.projects[1]?.status?.kind).toBe("failure");
  });

  it("reads the inventory again when a workspace view changes with no desktop open", async () => {
    const m = fakeMachine(() => ({ ...inventoryRoutes, "/api/v1/workspace/sidebar": json(200, { model: null }) }));
    const { result } = renderHook(() => useRemoteSidebarModel({ machines: [m.machine] }));
    await waitFor(() => expect(result.current[0]?.state).toBe("ok"));
    expect(m.sidebarFetches()).toBe(1);

    m.emit({ type: "inventoryInvalidated", workspaceId: "ferryx" });

    await waitFor(() => expect(m.sidebarFetches()).toBe(2));
  });

  it("reads a saved model again when a view changes with no desktop window", async () => {
    const m = fakeMachine(() => ({
      ...inventoryRoutes,
      "/api/v1/workspace/sidebar": json(200, { model: published(1, "saved"), live: false }),
    }));
    const { result } = renderHook(() => useRemoteSidebarModel({ machines: [m.machine] }));
    await waitFor(() => expect(result.current[0]?.state).toBe("ok"));
    expect(result.current[0]?.model?.live).toBe(false);

    m.emit({ type: "inventoryInvalidated", workspaceId: "ferryx" });

    await waitFor(() => expect(m.sidebarFetches()).toBe(2));
  });

  it("shows the saved rows while the owner is still being read", async () => {
    const m = fakeMachine(() => ({
      ...inventoryRoutes,
      "/api/v1/workspace/sidebar": json(200, { model: published(1, "saved"), live: false }),
    }));
    const answer = m.fetchLike.getMockImplementation()!;
    m.fetchLike.mockImplementation((path: string) =>
      path === "/api/v1/workspace/sidebar" ? answer(path) : new Promise<never>(() => {}));
    const { result } = renderHook(() => useRemoteSidebarModel({ machines: [m.machine] }));

    await waitFor(() => expect(result.current[0]?.state).toBe("ok"));
    expect(result.current[0]?.model?.projects[0]?.label).toBe("saved");
  });

  it("falls back to the inventory when the desktop predates the sidebar route", async () => {
    const m = fakeMachine(() => inventoryRoutes);
    const { result } = renderHook(() => useRemoteSidebarModel({ machines: [m.machine] }));

    await waitFor(() => expect(result.current[0]?.state).toBe("ok"));

    expect(result.current[0]?.model?.source).toBe("inventory");
    expect(result.current[0]?.model?.projects[0]?.worktrees.map((w) => w.worktreeSlug)).toEqual([null, "relay"]);
  });

  it("falls back to the inventory when a published model has malformed nested nodes", async () => {
    const broken = published(5, "ferryx");
    const malformed = { ...broken, projects: [{ ...broken.projects[0], members: [{ workspaceId: 7, kind: "cloud" }],
      worktrees: [{ key: "k", label: null }] }] };
    const m = fakeMachine(() => ({ ...inventoryRoutes, "/api/v1/workspace/sidebar": json(200, { model: malformed }) }));
    const { result } = renderHook(() => useRemoteSidebarModel({ machines: [m.machine] }));

    await waitFor(() => expect(result.current[0]?.state).toBe("ok"));

    expect(result.current[0]?.model?.source).toBe("inventory");
    expect(result.current[0]?.model?.projects[0]?.worktrees.map((w) => w.label)).toEqual(["main", "relay"]);
  });

  it("falls back to the inventory when a published model carries malformed session signals", async () => {
    const malformed = { ...published(6, "ferryx"), signals: { unreadWorktreePaths: { "/code/ferryx": "yes" }, agentStateByPath: {} } };
    const m = fakeMachine(() => ({ ...inventoryRoutes, "/api/v1/workspace/sidebar": json(200, { model: malformed }) }));
    const { result } = renderHook(() => useRemoteSidebarModel({ machines: [m.machine] }));

    await waitFor(() => expect(result.current[0]?.state).toBe("ok"));

    expect(result.current[0]?.model?.source).toBe("inventory");
  });

  it("falls back to the inventory when a published model carries malformed activity", async () => {
    const malformed = { ...published(7, "ferryx"), signals: { unreadWorktreePaths: {}, agentStateByPath: {}, activityByWorktreePath: { "/code/ferryx": { hasWaiting: "yes" } } } };
    const m = fakeMachine(() => ({ ...inventoryRoutes, "/api/v1/workspace/sidebar": json(200, { model: malformed }) }));
    const { result } = renderHook(() => useRemoteSidebarModel({ machines: [m.machine] }));

    await waitFor(() => expect(result.current[0]?.state).toBe("ok"));

    expect(result.current[0]?.model?.source).toBe("inventory");
  });

  it.each([
    ["a malformed inbox row", [{ id: "r", revision: 1, workspaceId: "ferryx", sessionId: "s", state: "maybe", who: "Coder" }]],
    ["more inbox rows than the cap", Array.from({ length: 51 }, (_, i) => ({ id: `r${i}`, revision: 1, workspaceId: "ferryx", sessionId: "s", state: "done", who: "Coder" }))],
    ["inbox rows that are not a list", { r: 1 }],
  ])("falls back to the inventory when a published model carries %s", async (_label, attentionRows) => {
    const malformed = { ...published(8, "ferryx"), signals: { unreadWorktreePaths: {}, agentStateByPath: {}, attentionRows } };
    const m = fakeMachine(() => ({ ...inventoryRoutes, "/api/v1/workspace/sidebar": json(200, { model: malformed }) }));
    const { result } = renderHook(() => useRemoteSidebarModel({ machines: [m.machine] }));

    await waitFor(() => expect(result.current[0]?.state).toBe("ok"));

    expect(result.current[0]?.model?.source).toBe("inventory");
  });

  it("settles as error when the fallback builder throws, and recovers on the next sidebarChanged", async () => {
    builder.throwNext = true;
    const m = fakeMachine(() => inventoryRoutes);
    const { result } = renderHook(() => useRemoteSidebarModel({ machines: [m.machine] }));
    await waitFor(() => expect(result.current[0]?.state).toBe("error"));
    expect(result.current[0]?.error?.code).toBe("LOAD_FAILED");

    m.emit({ type: "sidebarChanged", payload: { revision: 2 } });

    await waitFor(() => expect(result.current[0]?.state).toBe("ok"));
    expect(result.current[0]?.model?.source).toBe("inventory");
    expect(m.sidebarFetches()).toBe(2);
  });

  it("refetches once per sidebarChanged frame", async () => {
    let revision = 1;
    const m = fakeMachine(() => ({ "/api/v1/workspace/sidebar": json(200, { model: published(revision, `rev ${revision}`) }) }));
    const { result } = renderHook(() => useRemoteSidebarModel({ machines: [m.machine] }));
    await waitFor(() => expect(result.current[0]?.model?.revision).toBe(1));
    revision = 2;

    m.emit(JSON.stringify({ type: "sidebarChanged", payload: { revision: 2 } }));

    await waitFor(() => expect(result.current[0]?.model?.projects[0]?.label).toBe("rev 2"));
    expect(m.sidebarFetches()).toBe(2);
  });

  // A daemon restart reopens the events socket with a boundary numbered at the persisted head,
  // which the reader may already have seen. The reason is the only thing that can retire the
  // model read before that restart.
  it("refetches the desktop model on the restart boundary an existing subscription receives", async () => {
    let revision = 1;
    const m = fakeMachine(() => ({ "/api/v1/workspace/sidebar": json(200, { model: published(revision, `rev ${revision}`) }) }));
    const { result } = renderHook(() => useRemoteSidebarModel({ machines: [m.machine] }));
    await waitFor(() => expect(result.current[0]?.model?.revision).toBe(1));
    revision = 9;

    m.emit({ type: "inventoryInvalidated", reason: "restart", sequence: "1", revision: "1", payload: {} });

    await waitFor(() => expect(result.current[0]?.model?.revision).toBe(9));
    expect(m.sidebarFetches()).toBe(2);
  });

  it("does not refetch the desktop model on a change boundary that already carried its change", async () => {
    const m = fakeMachine(() => ({ "/api/v1/workspace/sidebar": json(200, { model: published(1, "rev 1") }) }));
    const { result } = renderHook(() => useRemoteSidebarModel({ machines: [m.machine] }));
    await waitFor(() => expect(result.current[0]?.model?.revision).toBe(1));

    m.emit({ type: "inventoryInvalidated", reason: "filesystem", payload: {} });
    await act(async () => {});

    expect(m.sidebarFetches()).toBe(1);
  });

  it("refetches when the connection is replaced after a reconnect", async () => {
    let revision = 1;
    const m = fakeMachine(() => ({ "/api/v1/workspace/sidebar": json(200, { model: published(revision, `rev ${revision}`) }) }));
    const { result, rerender } = renderHook(
      ({ connectionId }) => useRemoteSidebarModel({ machines: [{ ...m.machine, connectionId }] }),
      { initialProps: { connectionId: "1" } },
    );
    await waitFor(() => expect(result.current[0]?.model?.revision).toBe(1));
    revision = 4;

    rerender({ connectionId: "2" });

    await waitFor(() => expect(result.current[0]?.model?.revision).toBe(4));
    expect(m.sidebarFetches()).toBe(2);
    expect(m.handlers.size).toBe(1);
  });

  it("never polls: a minute without events costs no extra fetch", async () => {
    vi.useFakeTimers();
    const m = fakeMachine(() => ({ "/api/v1/workspace/sidebar": json(200, { model: published(1, "ferryx") }) }));
    const { result } = renderHook(() => useRemoteSidebarModel({ machines: [m.machine] }));
    await act(async () => {
      await vi.advanceTimersByTimeAsync(0);
    });
    expect(result.current[0]?.state).toBe("ok");

    await act(async () => {
      await vi.advanceTimersByTimeAsync(60_000);
    });

    expect(m.fetchLike).toHaveBeenCalledTimes(1);
  });

  it("keeps the last model and reports offline when a refetch cannot reach the machine", async () => {
    let reachable = true;
    const m = fakeMachine(() => ({ "/api/v1/workspace/sidebar": json(200, { model: published(1, "ferryx") }) }));
    m.fetchLike.mockImplementation((path: string) =>
      reachable ? Promise.resolve(json(200, { model: published(1, path) })) : Promise.reject(new Error("tunnel closed")));
    const { result } = renderHook(() => useRemoteSidebarModel({ machines: [m.machine] }));
    await waitFor(() => expect(result.current[0]?.state).toBe("ok"));
    reachable = false;

    m.emit({ type: "sidebarChanged", payload: { revision: 2 } });

    await waitFor(() => expect(result.current[0]?.state).toBe("offline"));
    expect(result.current[0]?.model?.revision).toBe(1);
  });

  it("reports a machine the relay answers 'unknown host' for as offline, keeping no raw text", async () => {
    const m = fakeMachine(() => ({}));
    m.fetchLike.mockImplementation(() => Promise.reject(new Error("HTTP 400: unknown host")));
    const { result } = renderHook(() => useRemoteSidebarModel({ machines: [m.machine] }));

    await waitFor(() => expect(result.current[0]?.state).toBe("offline"));
    expect(result.current[0]?.error?.code).toBe("HOST_UNKNOWN");
    expect(result.current[0]?.error?.message).not.toMatch(/HTTP|unknown host/i);
  });

  it("derives live row state from the machine's session inventory", async () => {
    const inventory: RemoteSessionInventory = {
      machineId: "m1", revision: "1", completeness: "complete", unavailableWorkspaceIds: [], fetchedAt: 0,
      entries: [{ machineId: "m1", workspaceId: "ferryx", worktreeSlug: null, worktreeLabel: null, sessionId: "s1", daemonEpoch: null,
        title: "claude", running: true, agentType: "claude", providerSessionId: null, activityState: "waiting" }],
    };
    const m = fakeMachine(() => ({ "/api/v1/workspace/sidebar": json(200, { model: published(1, "ferryx") }) }),
      { inventory, selection: { workspaceId: "ferryx", worktreeSlug: null } });
    const { result } = renderHook(() => useRemoteSidebarModel({ machines: [m.machine] }));

    await waitFor(() => expect(result.current[0]?.state).toBe("ok"));

    const section = result.current[0];
    const live = section?.model && section.signals ? sidebarLiveState(section.model, section.signals, "") : null;
    expect(live?.rows["sidebar-worktree:ferryx:/code/ferryx"]).toEqual({ active: true, slot: "waiting", supervisorTyping: false });
  });

  it("keeps one section per account machine, labelled with the machine name", async () => {
    const a = fakeMachine(() => ({ "/api/v1/workspace/sidebar": json(200, { model: published(1, "alpha") }) }));
    const b = fakeMachine(() => inventoryRoutes, { machineId: "m2", label: "Laptop" });
    const { result } = renderHook(() => useRemoteSidebarModel({ machines: [a.machine, b.machine] }));

    await waitFor(() => expect(result.current.every((section) => section.state === "ok")).toBe(true));

    expect(result.current.map((s) => [s.machineId, s.label, s.model?.source])).toEqual([
      ["m1", "Studio", "desktop"],
      ["m2", "Laptop", "inventory"],
    ]);
  });

  it("renders a snapshot that carries syncStatus, and one without it as before", async () => {
    const withStatus = { ...published(4, "ferryx"), syncStatus: { reason: "holderUnreachable" as const } };
    const a = fakeMachine(() => ({ "/api/v1/workspace/sidebar": json(200, { model: withStatus }) }));
    const b = fakeMachine(() => ({ "/api/v1/workspace/sidebar": json(200, { model: published(4, "ferryx") }) }), { machineId: "m2", label: "Laptop" });
    const { result } = renderHook(() => useRemoteSidebarModel({ machines: [a.machine, b.machine] }));
    await waitFor(() => expect(result.current.every((section) => section.state === "ok")).toBe(true));

    const [synced, plain] = result.current;
    expect(synced?.model?.source).toBe("desktop");
    expect(synced?.model?.syncStatus).toEqual({ reason: "holderUnreachable" });
    expect(plain?.model).toEqual(published(4, "ferryx"));
    const draw = (model: SidebarModel) => render(
      <SidebarView model={model} live={sidebarLiveState(model, {}, "")} filter={{ query: "", onChange: () => undefined }}
        actions={{ selectWorktree: () => undefined, toggleGroup: () => undefined }} />,
    );
    draw(synced!.model!);
    expect(screen.getByTestId("sidebar-sync-status").textContent).toBe("Reconnecting…");
    cleanup();
    draw(plain!.model!);
    expect(screen.queryByTestId("sidebar-sync-status")).toBeNull();
    expect(document.querySelector('[data-slot="sidebar-footer"]')).toBeNull();
    expect(screen.getAllByText("ferryx").length).toBeGreaterThan(0);
  });

  it("falls back to the inventory when a published syncStatus is malformed", async () => {
    const malformed = { ...published(5, "ferryx"), syncStatus: "holderUnreachable" };
    const m = fakeMachine(() => ({ ...inventoryRoutes, "/api/v1/workspace/sidebar": json(200, { model: malformed }) }));
    const { result } = renderHook(() => useRemoteSidebarModel({ machines: [m.machine] }));
    await waitFor(() => expect(result.current[0]?.state).toBe("ok"));
    expect(result.current[0]?.model?.source).toBe("inventory");
  });

  it("in account mode shows a project once, under the machine that owns it", async () => {
    const row = (workspaceId: string, path: string) => ({
      key: `sidebar-worktree:${workspaceId}:${path}`, workspaceId, path, worktreeSlug: null,
      lifecycleKey: laneLifecycleKey({ workspaceId, path, worktreeSlug: null }), lifecycle: "active" as const, pinnedTabs: [],
      label: path.split("/").pop()!, hostLabel: null, stale: false, listingFailure: null,
    });
    const group = (groupId: string, members: SidebarProjectNode["members"], worktrees: ReturnType<typeof row>[]): SidebarProjectNode => ({
      groupId, label: groupId, hostLabel: null, members, primaryWorkspaceId: members[0]!.workspaceId, status: null,
      filterLabels: [groupId], worktreesEmptyHint: null, worktrees,
    });
    const snapshot = (projects: SidebarProjectNode[]): SidebarModel => ({ ...published(1, "unused"), projects, collapsedGroupIds: [] });
    // Air lists Pro's project `x` (paired), the ferryx group holding Air's and Pro's checkouts, and
    // a paired box with no account section of its own.
    const air = snapshot([
      group("ferryx", [{ workspaceId: "ferryx", kind: "local", machineId: null }, { workspaceId: "daemon:pro-ferryx", kind: "paired", machineId: "m-pro" }],
        [row("ferryx", "/air/ferryx"), row("daemon:pro-ferryx", "/pro/ferryx")]),
      group("daemon:pro-x", [{ workspaceId: "daemon:pro-x", kind: "paired", machineId: "m-pro" }], [row("daemon:pro-x", "/pro/x")]),
      group("daemon:box-y", [{ workspaceId: "daemon:box-y", kind: "paired", machineId: "m-box" }], [row("daemon:box-y", "/box/y")]),
    ]);
    const pro = snapshot([
      group("x", [{ workspaceId: "x", kind: "local", machineId: null }], [row("x", "/pro/x")]),
      group("ferryx", [{ workspaceId: "ferryx", kind: "local", machineId: null }], [row("ferryx", "/pro/ferryx")]),
    ]);
    const airMachine = fakeMachine(() => ({ "/api/v1/workspace/sidebar": json(200, { model: air }) }), { machineId: "m-air", label: "Air" });
    const proMachine = fakeMachine(() => ({ "/api/v1/workspace/sidebar": json(200, { model: pro }) }), { machineId: "m-pro", label: "Pro" });
    const machines = [airMachine.machine, proMachine.machine];
    const sections = (accountMode: boolean) => {
      const { result } = renderHook(() => useRemoteSidebarModel({ machines, accountMode }));
      return result;
    };

    const account = sections(true);
    await waitFor(() => expect(account.current.every((section) => section.state === "ok")).toBe(true));
    const listed = (index: number) => account.current[index]?.model?.projects.map((project) => [project.groupId, project.worktrees.map((node) => node.path)]);
    expect(listed(0)).toEqual([["ferryx", ["/air/ferryx"]], ["daemon:box-y", ["/box/y"]]]);
    expect(listed(1)).toEqual([["x", ["/pro/x"]], ["ferryx", ["/pro/ferryx"]]]);
    expect(account.current[0]?.model?.projects[0]?.members.map((member) => member.workspaceId)).toEqual(["ferryx"]);

    const direct = sections(false);
    await waitFor(() => expect(direct.current.every((section) => section.state === "ok")).toBe(true));
    expect(direct.current[0]?.model?.projects.map((project) => project.groupId)).toEqual(["ferryx", "daemon:pro-x", "daemon:box-y"]);
  });

  it("in account mode the header, host, status, filter labels and running count describe the members left", () => {
    const node = (workspaceId: string, path: string) => ({
      key: `sidebar-worktree:${workspaceId}:${path}`, workspaceId, path, worktreeSlug: null,
      lifecycleKey: laneLifecycleKey({ workspaceId, path, worktreeSlug: null }), lifecycle: "active" as const, pinnedTabs: [],
      label: path.split("/").pop()!, hostLabel: null, stale: false, listingFailure: null,
    });
    // Air's ferryx group is headed by Pro's paired checkout, which runs an agent: Pro's host, Pro's
    // online status and Pro's labels all came from the member Pro's own section now shows.
    const model: SidebarModel = {
      ...published(1, "unused"), collapsedGroupIds: [],
      projects: [{
        groupId: "ferryx", label: "ferryx", hostLabel: "Pro",
        members: [{ workspaceId: "daemon:pro-ferryx", kind: "paired", machineId: "m-pro" }, { workspaceId: "ferryx", kind: "local", machineId: null }],
        primaryWorkspaceId: "daemon:pro-ferryx", status: { kind: "online", label: "Pro" },
        filterLabels: ["ferryx", "Pro", "ferryx"], worktreesEmptyHint: null,
        worktrees: [node("daemon:pro-ferryx", "/pro/ferryx"), node("ferryx", "/air/ferryx")],
      }],
    };
    const working = { workingCount: 1, waitingCount: 0, doneCount: 0, runningCount: 1, hasWorking: true, hasWaiting: false, hasDone: false, hasUnread: false };
    const signals = { activityByWorktreeKey: { "daemon:pro-ferryx\u0000/pro/ferryx": working } };
    expect(sidebarLiveState(model, signals, "").projects.ferryx).toMatchObject({ kind: "working", state: "working" });

    const kept = dropMembersShownElsewhere(model, "m-air", new Set(["m-air", "m-pro"]));
    expect(kept.projects).toHaveLength(1);
    const project = kept.projects[0]!;
    expect(project.members.map((member) => member.workspaceId)).toEqual(["ferryx"]);
    expect(project.primaryWorkspaceId).toBe("ferryx");
    expect(project.label).toBe("ferryx");
    expect(project.hostLabel).toBeNull();
    expect(project.status).toBeNull();
    expect(project.filterLabels).toEqual(["ferryx"]);
    expect(project.worktrees.map((row) => row.path)).toEqual(["/air/ferryx"]);
    const live = sidebarLiveState(kept, signals, "");
    expect(live.projects.ferryx).toEqual({ kind: "none" });
    // The filter no longer finds this project by the dropped member's host.
    expect(sidebarLiveState(kept, signals, "Pro").projects).toEqual({});
  });

  it("does not re-stamp a lane a later panel.lanes frame omitted onto refetches", async () => {
    const row = (state: "pinned" | "archived") => ({
      worktreeKey: "p:ferryx/code/ferryx", workspaceId: "ferryx", worktreePath: "/code/ferryx", state, effectiveState: state,
      pinnedTabs: [], snoozedUntil: null, position: 0, revision: state === "pinned" ? 1 : 2, updatedAt: "2026-11-15T00:00:00Z",
    });
    let sidebar = published(1, "ferryx");
    const m = fakeMachine(() => ({ "/api/v1/workspace/sidebar": json(200, { model: sidebar }) }));
    const { result } = renderHook(() => useRemoteSidebarModel({ machines: [m.machine] }));
    await waitFor(() => expect(result.current[0]?.state).toBe("ok"));

    m.emit({ type: "panel.lanes", model: { revision: 1, sections: [{ workspaceId: "ferryx", rows: [row("pinned")] }] } });
    expect(result.current[0]?.model?.projects[0]?.worktrees[0]?.lifecycle).toBe("pinned");
    // The archived row is omitted from the complete model; the refetch must not bring "pinned" back.
    m.emit({ type: "panel.lanes", model: { revision: 2, sections: [] } });
    const before = m.sidebarFetches();
    sidebar = published(2, "ferryx");
    m.emit({ type: "sidebarChanged" });
    await waitFor(() => expect(m.sidebarFetches()).toBe(before + 1));
    await waitFor(() => expect(result.current[0]?.model?.revision).toBe(2));
    expect(result.current[0]?.model?.projects[0]?.worktrees[0]?.lifecycle).toBe("active");
  });

  it("ignores a panel.lanes frame older than the one already applied", async () => {
    const pinnedRow = {
      worktreeKey: "p:ferryx/code/ferryx", workspaceId: "ferryx", worktreePath: "/code/ferryx", state: "pinned" as const,
      effectiveState: "pinned" as const, pinnedTabs: [], snoozedUntil: null, position: 0, revision: 1, updatedAt: "2026-11-15T00:00:00Z",
    };
    const m = fakeMachine(() => ({ "/api/v1/workspace/sidebar": json(200, { model: published(1, "ferryx") }) }));
    const { result } = renderHook(() => useRemoteSidebarModel({ machines: [m.machine] }));
    await waitFor(() => expect(result.current[0]?.state).toBe("ok"));

    m.emit({ type: "panel.lanes", model: { revision: 2, sections: [] } });
    expect(result.current[0]?.model?.projects[0]?.worktrees[0]?.lifecycle).toBe("active");
    // A late frame carrying revision 1 must not resurrect the pinned row.
    m.emit({ type: "panel.lanes", model: { revision: 1, sections: [{ workspaceId: "ferryx", rows: [pinnedRow] }] } });
    expect(result.current[0]?.model?.projects[0]?.worktrees[0]?.lifecycle).toBe("active");
  });
});
