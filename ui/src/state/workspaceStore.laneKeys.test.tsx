import { act, renderHook, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import { laneOwnerLookup } from "../lib/accountProjectIdentity";
import type { PairedHostReachabilityView } from "../lib/pairedHostReachability";
import { setLaneLifecycleTransport, worktreeLifecycleIdentity } from "../lib/sidebarPersistence";
import type { RegisteredProject } from "../lib/tauri";
import type { Worktree } from "../lib/types";
import { buildSidebarModel } from "../components/sidebar/sidebarModel";
import { createFakeLaneHub, sidebarLaneState } from "../test/fakeLaneHub";
import { createLayoutState } from "./layout";
import { remoteHostStore } from "./remoteHostStore";
import { laneHolderTooOld, renderedLaneOwners, useWorkspaceStore, workspaceReducer, type WorkspaceServices, type WorkspaceState } from "./workspaceStore";

const worktree = (path: string, branch: string): Worktree => ({
  path, head: "abc", branch, bare: false, detached: false, locked: null, prunable: null,
});
const ferryx: RegisteredProject = { workspaceId: "ferryx", repoRoot: "/code/ferryx", gitRoot: "/code/ferryx" };
const site: RegisteredProject = { workspaceId: "site", repoRoot: "/code/site", gitRoot: "/code/site" };
const paired: RegisteredProject = {
  workspaceId: "daemon:pro-x", repoRoot: "/srv/x", gitRoot: "/srv/x",
  target: { kind: "pairedDaemon", hostId: "host-pro" }, remoteWorkspaceId: "x",
};
const root = worktree("/code/ferryx", "main");
const siteRoot = worktree("/code/site", "main");
const siteOld = worktree("/code/site/.ferryx-worktrees/site/old", "ferryx/site/old");
const unsupported: PairedHostReachabilityView = { supported: false, entry: null };

function services(self: string | null): WorkspaceServices {
  return {
    ensureTerminalEvents: vi.fn(async () => undefined), spawnTerminal: vi.fn(async () => "unused"),
    getTerminalCwd: vi.fn(async () => null), closeTerminal: vi.fn(async () => undefined),
    waitForTerminalExit: vi.fn(async () => undefined),
    selfMachineId: async () => self,
  };
}

function renderStore(options: {
  self: string | null;
  projects: readonly RegisteredProject[];
  inactive?: Readonly<Record<string, readonly Worktree[]>>;
}) {
  const storeServices = services(options.self);
  const inactive = options.inactive ?? {};
  return renderHook(() => useWorkspaceStore({
    workspaceId: "ferryx", initialWorktrees: [root], services: storeServices,
    registeredProjects: options.projects, inactiveProjectWorktrees: inactive,
  }));
}

/** The sidebar row a store state renders for `row`, the way App feeds the sidebar. */
function renderedRow(state: WorkspaceState, projects: RegisteredProject[], inactive: Record<string, Worktree[]>, row: Worktree) {
  const lifecycles = Object.fromEntries(Object.entries(state.laneLifecycle ?? {}).map(([key, value]) => [key, { state: value }]));
  const model = buildSidebarModel({
    source: "desktop", generatedAt: "", projects, activeProjectId: "ferryx", worktrees: state.worktrees,
    inactiveProjectWorktrees: inactive, hosts: [], remoteState: remoteHostStore.getState(), reachability: () => unsupported,
    worktreeOrder: {}, collapsedGroupIds: new Set(), advancedFeatures: true, listingFailures: {},
    ...(state.laneOrder ? { laneOrder: state.laneOrder } : {}), laneLifecycles: lifecycles,
    ...(renderedLaneOwners(state) ? { laneOwners: renderedLaneOwners(state) } : {}),
  });
  return model.projects.flatMap((project) => project.worktrees).find((node) => node.path === row.path)!;
}

afterEach(() => {
  setLaneLifecycleTransport(null);
  remoteHostStore.reset();
  vi.restoreAllMocks();
});

describe("machine-qualified lane identities", () => {
  it("lists every rendered row - active, inactive and paired - with its canonical and legacy identity", async () => {
    remoteHostStore.setHosts([{ hostId: "host-pro", name: "Pro", address: "", transport: "relay", online: true, authStatus: "paired", machineId: "mach-pro" }]);
    const hub = createFakeLaneHub();
    setLaneLifecycleTransport(hub.transport);
    const { result, unmount } = renderStore({ self: "mach-me", projects: [ferryx, site, paired], inactive: { site: [siteRoot, siteOld] } });
    await act(async () => { await result.current.refreshLaneLifecycles(); });
    expect(hub.identityCalls.at(-1)).toEqual([
      { worktreeKey: "p:mach-me~ferryx/code/ferryx", workspaceId: "mach-me~ferryx", path: root.path, legacyKey: "p:ferryx/code/ferryx", legacyWorkspaceId: "ferryx" },
      { worktreeKey: "p:mach-me~site/code/site", workspaceId: "mach-me~site", path: siteRoot.path, legacyKey: "p:site/code/site", legacyWorkspaceId: "site" },
      { worktreeKey: "w:mach-me~site/old", workspaceId: "mach-me~site", path: siteOld.path, legacyKey: "w:site/old", legacyWorkspaceId: "site" },
      { worktreeKey: "p:mach-pro~x/srv/x", workspaceId: "mach-pro~x", path: "/srv/x", legacyKey: "p:daemon:pro-x/srv/x", legacyWorkspaceId: "daemon:pro-x" },
    ]);
    unmount();
  });

  it("sends the legacy identity alone and renders legacy keys when the machine id is unknown", async () => {
    const hub = createFakeLaneHub();
    setLaneLifecycleTransport(hub.transport);
    const { result, unmount } = renderStore({ self: null, projects: [ferryx] });
    await act(async () => { await result.current.refreshLaneLifecycles(); });
    expect(hub.identityCalls.at(-1)).toEqual([{ worktreeKey: "p:ferryx/code/ferryx", workspaceId: "ferryx", path: root.path }]);
    expect(result.current.state.laneKeyFormat).toBe(2);
    expect(renderedLaneOwners(result.current.state)).toBeUndefined();
    unmount();
  });

  it("keeps legacy keys for an older holder, switches once an answer carries keyFormat 2, and never switches back", async () => {
    const hub = createFakeLaneHub({ keyFormat: null });
    setLaneLifecycleTransport(hub.transport);
    const { result, unmount } = renderStore({ self: "mach-me", projects: [ferryx] });
    await act(async () => { await result.current.refreshLaneLifecycles(); });
    // The listing already carries both forms; the older holder ignores the extra fields.
    expect(hub.identityCalls.at(-1)?.[0]).toMatchObject({ worktreeKey: "p:mach-me~ferryx/code/ferryx", legacyKey: "p:ferryx/code/ferryx" });
    expect(result.current.state.laneKeyFormat).toBeUndefined();
    // The listing carried this machine's owners and the answer had no key format: an older holder.
    expect(laneHolderTooOld(result.current.state)).toBe(true);
    await act(async () => { result.current.restoreWorkspace({
      workspaceId: "ferryx", worktrees: [root], activeWorktreePath: root.path, sessions: {},
      layout: createLayoutState([{ id: "tab", kind: "browser", label: "Browser", browserId: "browser", url: "about:blank", worktreePath: root.path }]),
      unreadTabIds: {}, unreadWorktreePaths: {},
    }); });
    const writePinTabs = vi.spyOn(hub.transport, "writePinTabs");
    await act(async () => { result.current.setTabPinned("tab", true); });
    expect(writePinTabs).toHaveBeenLastCalledWith(expect.objectContaining({ worktreeKey: "p:ferryx/code/ferryx", workspaceId: "ferryx" }));

    hub.setKeyFormat(2);
    await act(async () => { await result.current.refreshLaneLifecycles(); });
    expect(result.current.state.laneKeyFormat).toBe(2);
    expect(laneHolderTooOld(result.current.state)).toBe(false);
    await act(async () => { result.current.setTabPinned("tab", false); });
    expect(writePinTabs).toHaveBeenLastCalledWith(expect.objectContaining({ worktreeKey: "p:mach-me~ferryx/code/ferryx", workspaceId: "mach-me~ferryx" }));

    hub.setKeyFormat(null);
    await act(async () => { await result.current.refreshLaneLifecycles(); });
    expect(result.current.state.laneKeyFormat).toBe(2);
    expect(laneHolderTooOld(result.current.state)).toBe(false);
    unmount();
  });

  it("does not call a holder too old before a listing with this machine's owners was answered", async () => {
    const hub = createFakeLaneHub({ keyFormat: null });
    setLaneLifecycleTransport(hub.transport);
    const { result, unmount } = renderStore({ self: null, projects: [ferryx] });
    await act(async () => { await result.current.refreshLaneLifecycles(); });
    // No machine id, so the listing named no owners and rows stay legacy by design.
    expect(result.current.state.laneOwners).toBeUndefined();
    expect(laneHolderTooOld(result.current.state)).toBe(false);
    unmount();
  });

  it("does not switch back when a later frame has no keyFormat", () => {
    const initial: WorkspaceState = { worktrees: [], activeWorktreePath: null, sessions: {}, layout: createLayoutState([]), unreadTabIds: {}, unreadWorktreePaths: {} };
    const frame = { type: "SET_LANE_LIFECYCLE_MODEL" as const, rows: {}, pinnedTabs: {}, order: {} };
    expect(workspaceReducer(initial, frame).laneKeyFormat).toBeUndefined();
    const qualified = workspaceReducer(initial, { ...frame, keyFormat: 2 });
    expect(qualified.laneKeyFormat).toBe(2);
    expect(workspaceReducer(qualified, frame).laneKeyFormat).toBe(2);
  });

  it("renders a legacy-pinned row pinned when the first identities answer carries keyFormat 2, with no listing change", async () => {
    const hub = createFakeLaneHub();
    hub.seed({ worktreeKey: "p:ferryx/code/ferryx", workspaceId: "ferryx", worktreePath: root.path, state: "pinned" });
    setLaneLifecycleTransport(hub.transport);
    const { result, unmount } = renderStore({ self: "mach-me", projects: [ferryx] });
    await waitFor(() => expect(result.current.state.laneLifecycle?.["p:mach-me~ferryx/code/ferryx"]).toBe("pinned"));
    expect(result.current.state.laneKeyFormat).toBe(2);
    expect(result.current.state.worktrees).toEqual([root]);
    const node = renderedRow(result.current.state, [ferryx], {}, root);
    expect(node).toMatchObject({ lifecycleKey: "p:mach-me~ferryx/code/ferryx", lifecycle: "pinned" });
    // The legacy row an older desktop reads is left as it was.
    expect(hub.row("p:ferryx/code/ferryx")?.state).toBe("pinned");
    unmount();
  });

  for (const signedIn of [true, false]) {
    it(`keeps a pinned and an archived row of an inactive project after the upgrade (${signedIn ? "signed in" : "signed out"})`, async () => {
      const hub = createFakeLaneHub();
      hub.seed({ worktreeKey: "p:site/code/site", workspaceId: "site", worktreePath: siteRoot.path, state: "pinned" });
      hub.seed({ worktreeKey: "w:site/old", workspaceId: "site", worktreePath: siteOld.path, state: "archived" });
      setLaneLifecycleTransport(hub.transport);
      const inactive = { site: [siteRoot, siteOld] };
      const { result, unmount } = renderStore({ self: signedIn ? "mach-me" : null, projects: [ferryx, site], inactive });
      await act(async () => { await result.current.refreshLaneLifecycles(); });
      const state = result.current.state;
      const ownerOf = laneOwnerLookup(renderedLaneOwners(state));
      const pinnedKey = worktreeLifecycleIdentity(siteRoot, "site", ownerOf).worktreeKey;
      const archivedKey = worktreeLifecycleIdentity(siteOld, "site", ownerOf).worktreeKey;
      expect(pinnedKey).toBe(signedIn ? "p:mach-me~site/code/site" : "p:site/code/site");
      expect(hub.row(pinnedKey)?.state).toBe("pinned");
      expect(hub.row(archivedKey)?.state).toBe("archived");
      expect(renderedRow(state, [ferryx, site], inactive, siteRoot).lifecycle).toBe("pinned");
      // Archived rows stay out of the live read, so the row renders as it did before the upgrade.
      expect(renderedRow(state, [ferryx, site], inactive, siteOld)).toMatchObject({ lifecycleKey: archivedKey, lifecycle: null });
      expect(sidebarLaneState(await hub.transport.read()).laneLifecycles[archivedKey]).toBeUndefined();
      unmount();
    });
  }
});
