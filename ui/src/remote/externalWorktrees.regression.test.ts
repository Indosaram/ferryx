import { describe, expect, it, vi } from "vitest";
import { bindStructuredChatRemote, remoteStructuredChat, remoteStructuredChatTransport } from "../lib/structuredChatRemote";
import type { SidebarModel, SidebarProjectNode } from "../components/sidebar/sidebarModel";
import { sidebarRowOption, type RemoteWorkspaceModel } from "./RemoteSessionList";
import { loadRemoteSidebar } from "./remoteSidebarSource";
import { entryMatchesWorktreeScope, parseSessionsPayload, preferredSessionForWorktree } from "./remoteSessionInventory";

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

  it("loadRemoteSidebar additively enriches stale published desktop sidebar models with live external git worktrees", async () => {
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

    const fetchLike = vi.fn(async (path: string) => {
      if (path === "/api/v1/workspace/sidebar") {
        return { status: 200, body: JSON.stringify({ model: published }) };
      }
      if (path === "/api/v1/workspace/worktrees?workspaceId=ws-1") {
        return {
          status: 200,
          body: JSON.stringify({
            worktrees: [
              { path: "/repo/ferryx", head: "1111111", branch: "refs/heads/main", bare: false, detached: false, identity: null },
              { path: "/repo/ferryx-wt/lane-1", head: "2222222", branch: "refs/heads/lane-1", bare: false, detached: false, identity: null },
              { path: "/repo/ferryx-wt/lane-2", head: "3333333", branch: null, bare: false, detached: true, identity: null },
            ],
          }),
        };
      }
      return { status: 200, body: "{}" };
    });

    const res = await loadRemoteSidebar(fetchLike);
    expect(res.kind).toBe("ok");
    if (res.kind === "ok") {
      expect(res.model.projects[0].worktrees.map((w) => w.path)).toEqual([
        "/repo/ferryx",
        "/repo/ferryx-wt/lane-1",
        "/repo/ferryx-wt/lane-2",
      ]);
    }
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

  it("remoteStructuredChat reads rebound credentials and custom tunnel fetchImpl dynamically after mount", async () => {
    bindStructuredChatRemote(null);
    const dynamicTransport = (req: Parameters<typeof remoteStructuredChat>[0], sig: AbortSignal) =>
      remoteStructuredChatTransport()(req, sig);

    const beforeBind = await dynamicTransport({ op: "listSessions", body: {} }, new AbortController().signal);
    expect(beforeBind.ok).toBe(false);

    const fetchImpl = vi.fn(async () => new Response(JSON.stringify({ sessions: [] }), { status: 200 }));
    bindStructuredChatRemote({ baseUrl: "https://relay.ferryx.dev/host/m1", token: "tok-123", fetchImpl });

    const afterBind = await dynamicTransport({ op: "listSessions", body: {} }, new AbortController().signal);
    expect(afterBind.ok).toBe(true);
    expect(fetchImpl).toHaveBeenCalledTimes(1);
    bindStructuredChatRemote(null);
  });
});
