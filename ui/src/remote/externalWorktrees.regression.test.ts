import { describe, expect, it, vi } from "vitest";
import { buildSessionAgentLaunchStartup } from "../lib/chatLaunchTypes";
import { buildRemoteSessionCreateRequest } from "./remoteClient";
import type { SidebarModel, SidebarProjectNode } from "../components/sidebar/sidebarModel";
import type { AccountMachineView } from "./accountSession";
import { resolveAccountContinuity } from "./accountContinuityRestore";
import { discoverySidebarModel } from "./accountSidebarFallback";
import { sidebarRowOption, type RemoteWorkspaceModel } from "./RemoteSessionList";
import { loadRemoteSidebar } from "./remoteSidebarSource";
import { mergeDiscoveredSidebarModel } from "./useRemoteSidebarModel";
import {
  entryMatchesWorktreeScope,
  isAbsoluteRemotePath,
  isPathWithinWorktree,
  normalizeRemotePath,
  parseSessionsPayload,
  preferredSessionForWorktree,
  selectInventorySession,
} from "./remoteSessionInventory";

/** An online account machine; only the identity fields matter to these contracts. */
function machineView(machineId: string, displayName: string, platform: string): AccountMachineView {
  return {
    machineRecordId: `rec-${machineId}`,
    machineId,
    displayName,
    publicKey: "pub",
    attachPublicKey: "attach",
    relayOrigin: "https://relay.example.com",
    platform,
    online: true,
    enrollmentEpoch: "1",
    lastSeenAt: 1,
  };
}

describe("external worktrees & remote chat regression contracts", () => {
  it("sidebarRowOption distinguishes root main checkout from unmanaged sibling/external worktrees", () => {
    const project: SidebarProjectNode = {
      groupId: "ferryx-ws",
      label: "ferryx",
      hostLabel: null,
      primaryWorkspaceId: "ferryx-ws",
      status: null,
      members: [{ workspaceId: "ferryx-ws", kind: "local", machineId: null }],
      filterLabels: ["ferryx"],
      worktreesEmptyHint: null,
      worktrees: [
        {
          key: "ferryx-ws:/repo/ferryx",
          workspaceId: "ferryx-ws",
          path: "/repo/ferryx",
          worktreeSlug: null,
          lifecycleKey: "p:ferryx-ws:/repo/ferryx",
          lifecycle: null,
          pinnedTabs: [],
          label: "main",
          hostLabel: null,
          stale: false,
          listingFailure: null,
        },
        {
          key: "ferryx-ws:/repo/ferryx-wt/ext-lane-a",
          workspaceId: "ferryx-ws",
          path: "/repo/ferryx-wt/ext-lane-a",
          worktreeSlug: null,
          lifecycleKey: "p:ferryx-ws:/repo/ferryx-wt/ext-lane-a",
          lifecycle: null,
          pinnedTabs: [],
          label: "fix/ext-lane-a",
          hostLabel: null,
          stale: false,
          listingFailure: null,
        },
      ],
    };

    const model: RemoteWorkspaceModel = {
      context: { workspaceId: null, worktreeSlug: null, worktreeLabel: null, activeTerminal: null },
      options: [
        { workspaceId: "ferryx-ws", worktreeSlug: null, worktreeLabel: "main", machineId: "m1" },
        {
          workspaceId: "ferryx-ws",
          worktreeSlug: null,
          worktreeLabel: "fix/ext-lane-a",
          worktreePath: "/repo/ferryx-wt/ext-lane-a",
          machineId: "m1",
        },
      ],
    };

    const rootOpt = sidebarRowOption(model, { machineId: "m1", project, node: project.worktrees[0] });
    const extOpt = sidebarRowOption(model, { machineId: "m1", project, node: project.worktrees[1] });
    expect(rootOpt.worktreePath).toBeUndefined();
    expect(rootOpt.worktreeLabel).toBe("main");
    expect(extOpt.worktreePath).toBe("/repo/ferryx-wt/ext-lane-a");
    expect(extOpt.worktreeLabel).toBe("fix/ext-lane-a");
  });

  it("enriches stale published desktop sidebar models with discovered external & detached git worktrees without extra sidebar fetches", async () => {
    const published: SidebarModel = {
      schemaVersion: 1,
      revision: 3,
      generatedAt: "2026-12-08T00:00:00.000Z",
      source: "desktop",
      collapsedGroupIds: [],
      advancedFeatures: true,
      emptyState: null,
      projects: [
        {
          groupId: "ws-1",
          label: "ferryx",
          hostLabel: null,
          primaryWorkspaceId: "ws-1",
          status: null,
          members: [{ workspaceId: "ws-1", kind: "local", machineId: null }],
          filterLabels: ["ferryx"],
          worktreesEmptyHint: null,
          worktrees: [
            {
              key: "ws-1:/repo/ferryx",
              workspaceId: "ws-1",
              path: "/repo/ferryx",
              worktreeSlug: null,
              lifecycleKey: "p:ws-1:/repo/ferryx",
              lifecycle: null,
              pinnedTabs: [],
              label: "main",
              hostLabel: null,
              stale: false,
              listingFailure: null,
            },
          ],
        },
      ],
    };

    const fetchLike = vi.fn(async () => ({ status: 200, body: JSON.stringify({ model: published }) }));
    const res = await loadRemoteSidebar(fetchLike);
    expect(fetchLike).toHaveBeenCalledTimes(1);
    expect(res.kind).toBe("ok");
    if (res.kind !== "ok") return;

    const discovered = discoverySidebarModel({
      machine: machineView("m1", "Mac", "darwin"),
      status: "ready",
      projectLabels: { "ws-1": "ferryx" },
      projectRepoRoots: { "ws-1": "/repo/ferryx" },
      options: [
        { workspaceId: "ws-1", worktreeSlug: null, worktreeLabel: "main", machineId: "m1", machineDisplayName: "Mac", machinePlatform: "darwin", machineOnline: true },
        { workspaceId: "ws-1", worktreeSlug: null, worktreeLabel: "lane-1", worktreePath: "/repo/ferryx-wt/lane-1", machineId: "m1", machineDisplayName: "Mac", machinePlatform: "darwin", machineOnline: true },
        { workspaceId: "ws-1", worktreeSlug: null, worktreeLabel: "detached@3333333", detached: true, worktreePath: "/repo/ferryx-wt/lane-2", machineId: "m1", machineDisplayName: "Mac", machinePlatform: "darwin", machineOnline: true },
      ],
    });
    const merged = mergeDiscoveredSidebarModel(res.model, discovered);
    expect(merged.projects[0].worktrees.map((w) => [w.path, w.label])).toEqual([
      ["/repo/ferryx", "main"],
      ["/repo/ferryx-wt/lane-1", "lane-1"],
      ["/repo/ferryx-wt/lane-2", "detached HEAD"],
    ]);
  });

  it("preferredSessionForWorktree scopes null-slug sessions by external worktreePath vs repoRoot", () => {
    const parsed = parseSessionsPayload("m1", {
      completeness: "complete",
      sessions: [
        { sessionId: "s-root", workspaceId: "ws-1", worktree: null, cwd: "/repo/ferryx", running: true, agentType: "claude" },
        { sessionId: "s-ext", workspaceId: "ws-1", worktree: null, cwd: "/repo/ferryx-wt/lane-1", running: true, agentType: "codex" },
      ],
    });
    expect(parsed.ok).toBe(true);
    if (!parsed.ok) return;

    const extChosen = preferredSessionForWorktree(parsed.inventory, "ws-1", null, [], {
      worktreePath: "/repo/ferryx-wt/lane-1",
      repoRoot: "/repo/ferryx",
    });
    const rootChosen = preferredSessionForWorktree(parsed.inventory, "ws-1", null, [], {
      repoRoot: "/repo/ferryx",
    });
    expect(extChosen?.sessionId).toBe("s-ext");
    expect(rootChosen?.sessionId).toBe("s-root");
    expect(
      entryMatchesWorktreeScope(parsed.inventory.entries[1], "ws-1", null, { repoRoot: "/repo/ferryx" }),
    ).toBe(false);
  });

  it("buildRemoteSessionCreateRequest encodes agentLaunch startup for root, managed, and external worktrees without client argv", () => {
    const startup = buildSessionAgentLaunchStartup({
      agentType: "claude",
      model: "claude-sonnet-4-6",
      effort: "high",
      permissionMode: "auto-accept-edits",
    });
    expect(startup).not.toBeNull();
    const externalReq = buildRemoteSessionCreateRequest({
      requestId: "req-ext-1",
      workspaceId: "ws-1",
      worktreeSlug: null,
      worktreePath: "/repo/ferryx-wt/lane-1",
      startup: startup!,
    });
    expect(externalReq).toEqual({
      requestId: "req-ext-1",
      workspaceId: "ws-1",
      worktree: null,
      worktreePath: "/repo/ferryx-wt/lane-1",
      cols: 80,
      // An agent's chat gets a tall screen, so its questions are not cut off.
      rows: 60,
      inheritFromSessionId: null,
      cwdRelative: null,
      startup: {
        kind: "agentLaunch",
        agentType: "claude",
        model: "claude-sonnet-4-6",
        effort: "high",
        permissionMode: "auto-accept-edits",
      },
    });
    // Only a host that reads it is told that a phone asks.
    const opener = (capabilities: string[]) => buildRemoteSessionCreateRequest({
      requestId: "req-ext-1", workspaceId: "ws-1", capabilities,
    }).opener;
    expect(opener(["sessionOpenerV1"])).toBe("viewer");
    expect(opener(["sessionAgentLaunchV1"])).toBeUndefined();
    expect("command" in externalReq.startup).toBe(false);
    expect("args" in externalReq.startup).toBe(false);
    expect("argv" in externalReq.startup).toBe(false);
  });

  it("normalizes Windows verbatim (\\\\?\\), UNC, drive root, and directory casing without duplicating sidebar rows", async () => {
    expect(normalizeRemotePath("\\\\?\\C:\\Users\\Sook\\Ferryx\\")).toBe("c:/users/sook/ferryx");
    expect(normalizeRemotePath("C:/users/sook/ferryx")).toBe("c:/users/sook/ferryx");
    expect(normalizeRemotePath("\\\\?\\UNC\\Server\\Share\\Repo\\")).toBe("//server/share/repo");
    expect(normalizeRemotePath("\\\\server\\share\\repo")).toBe("//server/share/repo");
    expect(normalizeRemotePath("C:\\")).toBe("c:/");
    expect(isAbsoluteRemotePath("C:\\")).toBe(true);
    expect(isPathWithinWorktree("\\\\?\\C:\\Users\\Sook\\Ferryx\\src", "C:\\users\\sook\\ferryx")).toBe(true);

    const publishedWin: SidebarModel = {
      schemaVersion: 1,
      revision: 1,
      generatedAt: "2026-12-12T00:00:00.000Z",
      source: "desktop",
      collapsedGroupIds: [],
      advancedFeatures: true,
      emptyState: null,
      projects: [
        {
          groupId: "ws-win",
          label: "ferryx",
          hostLabel: null,
          primaryWorkspaceId: "ws-win",
          status: null,
          members: [{ workspaceId: "ws-win", kind: "local", machineId: null }],
          filterLabels: ["ferryx"],
          worktreesEmptyHint: null,
          worktrees: [
            {
              key: "ws-win:C:/Users/sook/ferryx",
              workspaceId: "ws-win",
              path: "C:\\Users\\sook\\ferryx",
              worktreeSlug: null,
              lifecycleKey: "p:ws-win:C:/Users/sook/ferryx",
              lifecycle: null,
              pinnedTabs: [],
              label: "main",
              hostLabel: null,
              stale: false,
              listingFailure: null,
            },
          ],
        },
      ],
    };

    const fetchLike = vi.fn(async () => ({ status: 200, body: JSON.stringify({ model: publishedWin }) }));
    const res = await loadRemoteSidebar(fetchLike);
    expect(fetchLike).toHaveBeenCalledTimes(1);
    expect(res.kind).toBe("ok");
    if (res.kind === "ok") {
      const discoveredWin = discoverySidebarModel({
        machine: machineView("m-win", "WinBox", "win32"),
        status: "ready",
        projectLabels: { "ws-win": "ferryx" },
        projectRepoRoots: { "ws-win": "\\\\?\\C:\\Users\\Sook\\Ferryx" },
        options: [
          { workspaceId: "ws-win", worktreeSlug: null, worktreeLabel: "main", machineId: "m-win", machineDisplayName: "WinBox", machinePlatform: "win32", machineOnline: true },
          { workspaceId: "ws-win", worktreeSlug: null, worktreeLabel: "ext-win", worktreePath: "\\\\?\\C:\\Users\\Sook\\Ferryx-wt\\ext-win", machineId: "m-win", machineDisplayName: "WinBox", machinePlatform: "win32", machineOnline: true },
        ],
      });
      const mergedWin = mergeDiscoveredSidebarModel(res.model, discoveredWin);
      expect(mergedWin.projects[0].worktrees).toHaveLength(2);
    }
  });

  it("rejects relative repo-root desktop cwd in selectInventorySession for external worktrees and restores external worktree continuity", () => {
    const parsed = parseSessionsPayload("m1", {
      completeness: "complete",
      sessions: [
        { sessionId: "s-gui-root", workspaceId: "ws-1", worktree: null, cwd: ".", running: true },
        { sessionId: "s-ext-live", workspaceId: "ws-1", worktree: null, cwd: "/repo/ferryx-wt/lane-1", running: true },
      ],
    });
    expect(parsed.ok).toBe(true);
    if (!parsed.ok) return;

    expect(
      selectInventorySession(parsed.inventory, {
        workspaceId: "ws-1",
        worktreeSlug: null,
        worktreePath: "/repo/ferryx-wt/lane-1",
        sessionId: "s-gui-root",
      }),
    ).toBeNull();

    const restored = resolveAccountContinuity(
      { machineId: "m1", workspaceId: "ws-1", worktreeSlug: null, sessionId: "s-ext-live", revision: 1, updatedAt: 1 },
      {
        initialized: true,
        loading: false,
        error: null,
        machines: [machineView("m1", "Mac", "darwin")],
        machineStatuses: {
          m1: {
            machine: machineView("m1", "Mac", "darwin"),
            status: "ready",
            options: [],
          },
        },
        accountOptions: [
          { workspaceId: "ws-1", worktreeSlug: null, worktreeLabel: "main", machineId: "m1", machineDisplayName: "Mac", machinePlatform: "darwin", machineOnline: true },
          { workspaceId: "ws-1", worktreeSlug: null, worktreeLabel: "lane-1", worktreePath: "/repo/ferryx-wt/lane-1", machineId: "m1", machineDisplayName: "Mac", machinePlatform: "darwin", machineOnline: true },
        ],
        sessionInventories: { m1: parsed.inventory },
      },
    );
    expect(restored.kind).toBe("session-alive");
    if (restored.kind === "session-alive") {
      expect(restored.option.worktreePath).toBe("/repo/ferryx-wt/lane-1");
      expect(restored.option.worktreeLabel).toBe("lane-1");
    }
  });
});
