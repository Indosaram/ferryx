import { afterEach, beforeEach, describe, expect, it } from "vitest";

import {
  applySessionStatusEvent,
  configureSessionStatusStoreSourceForTests,
  resetSessionStatusStoreForTests,
  startSessionStatusStore,
} from "../lib/sessionStatusStore";
import { resolveActivityIndicator } from "../lib/activity";
import { resetAttentionStoreForTests, setAttentionSnapshotForTests } from "../lib/attentionStore";
import { EMPTY_ATTENTION_SNAPSHOT, type AttentionItem } from "../lib/attentionTypes";
import { emptyPanelSnapshot } from "../lib/supervisorPanel/emptySnapshot";
import type { Attention, FleetSession } from "../lib/supervisorPanel/contract";
import type { RegisteredProject } from "../lib/tauri";
import type { Worktree } from "../lib/types";
import { buildSidebarModel, sidebarLiveState } from "../components/sidebar/sidebarModel";
import type { SidebarSlotState } from "../components/sidebar/SidebarStateSlot";
import type { RemoteHostState } from "./remoteHostStore";
import { createWorkspaceActivitySource, type WorkspaceState } from "./workspaceStore";
import { createWorkspaceStateStore } from "./workspaceStateStore";
import { clearWorkspaceSnapshot, setWorkspaceSnapshot } from "./workspaceSnapshotCache";

// A paired project's workspace id carries a digest, while the sessions name the host by its
// hostId; only the project's target joins the two.
const H = "host-air";
const PAIRED_ID = "daemon:3f9a0c1d2e4b";
const BACKEND = "backend-agent";
const feature: Worktree = {
  path: "/work/site/.ferryx-worktrees/ws/feature", head: "abc", branch: "refs/heads/ferryx/ws/feature",
  bare: false, detached: false, locked: null, prunable: null,
};
const pairedProject: RegisteredProject = {
  workspaceId: PAIRED_ID, remoteWorkspaceId: "site", repoRoot: "/work/site", gitRoot: "/work/site",
  target: { kind: "pairedDaemon", hostId: H },
};
const remoteState: RemoteHostState = {
  hosts: { [H]: { hostId: H, name: "Air", address: "", transport: "relay", online: true, authStatus: "paired", grantScope: "machine", machineId: "m-air" } },
  activeHostId: null, discovering: false, nativeStatus: "ready", machineFeaturesEnabled: true,
};

function workspace(workspaceId: string, withTab: boolean): WorkspaceState {
  return {
    workspaceId,
    worktrees: withTab ? [feature] : [],
    activeWorktreePath: withTab ? feature.path : null,
    sessions: withTab ? {
      "pane-session": {
        id: "pane-session", cwd: feature.path, worktreePath: feature.path, workspaceId,
        worktree: { wsId: "ws", slug: "feature" }, backendSessionId: BACKEND, lifecycle: "running",
      },
    } : {},
    layout: withTab ? {
      tabs: [{ id: "tab-feature", label: "feature", sessionId: "pane-session" }],
      activeTabId: "tab-feature",
      layoutsByTabId: {
        "tab-feature": {
          root: { type: "leaf", leafId: "leaf-feature" }, activeLeafId: "leaf-feature", expandedLeafId: null,
          sessionIdsByLeafId: { "leaf-feature": "pane-session" },
        },
      },
    } : { tabs: [], activeTabId: null, layoutsByTabId: {} },
    worktreeLayouts: {},
    unreadTabIds: {},
    unreadWorktreePaths: {},
    activityBySessionId: {},
  } as unknown as WorkspaceState;
}

type Placement = "mounted" | "parked" | "unbound";

/** The real projection a desktop window runs: session store -> workspace activity views -> sidebar rows. */
function setup(placement: Placement) {
  const mounted = placement === "mounted" ? workspace(PAIRED_ID, true) : workspace("local-project", false);
  if (placement === "parked") setWorkspaceSnapshot(PAIRED_ID, workspace(PAIRED_ID, true));
  const source = createWorkspaceActivitySource(createWorkspaceStateStore(mounted));
  source.setInputs({
    workspaceId: mounted.workspaceId!, registeredProjects: [pairedProject],
    // An unopened paired project's rows come from its listing, never from the mounted store.
    inactiveProjectWorktrees: placement === "mounted" ? {} : { [PAIRED_ID]: [feature] },
  });
  const model = buildSidebarModel({
    source: "desktop", generatedAt: "2026-12-13T00:00:00.000Z", projects: [pairedProject],
    activeProjectId: undefined, worktrees: [], inactiveProjectWorktrees: { [PAIRED_ID]: [feature] },
    hosts: [], remoteState, reachability: () => ({ supported: false, entry: null }), worktreeOrder: {},
    collapsedGroupIds: new Set(), advancedFeatures: true, listingFailures: {},
  });
  const node = model.projects.flatMap((project) => project.worktrees).find((row) => row.path === feature.path);
  if (!node) throw new Error("expected the paired worktree row in the sidebar model");
  expect(node.workspaceId).toBe(PAIRED_ID);
  return (): SidebarSlotState => {
    const live = sidebarLiveState(model, { activityByWorktreeKey: source.getViews().worktreeActivityByKey }, "");
    return live.rows[node.key].slot;
  };
}

const axes = (overrides: Partial<Attention["axes"]>): Attention["axes"] => ({
  demand: "none", activity: "stopped", completion: "none", read: "unread", ownership: "owner", ...overrides,
});

function frame(updatedAtMs: number, phase: "working" | "needsYou" | "done", extra: Partial<FleetSession> = {}): FleetSession {
  const base: FleetSession = {
    sessionRef: H + ":" + BACKEND, hostId: H, hostLabel: "Air", title: "omo", cwd: feature.path, workspaceId: "site",
    agent: "omo", state: "working", stateSource: "daemon", stateSinceMs: updatedAtMs, screenChangedAtMs: updatedAtMs,
    updatedAtMs, stale: false, pendingPrompt: null, lastAssistantLine: null, episodeId: "episode-1",
    completedAtMs: null, lastSeenAtMs: null, leaseExpiresAtMs: null, outcome: null,
    attention: { group: "working", axes: axes({ activity: "working" }) },
  };
  if (phase === "needsYou") {
    Object.assign(base, {
      state: "blocked",
      pendingPrompt: { promptId: "prompt-1", kind: "permission", question: "Run tests?", command: "bun test", options: [], screenRevision: null },
      attention: { group: "needsYou", axes: axes({ demand: "approval" }) },
    });
  }
  if (phase === "done") {
    Object.assign(base, {
      state: "idle", completedAtMs: updatedAtMs, outcome: "done",
      attention: { group: "unread", axes: axes({ completion: "reported" }) },
    });
  }
  return { ...base, ...extra };
}

const send = (session: FleetSession) => applySessionStatusEvent({ type: "panel.session", session });

beforeEach(async () => {
  clearWorkspaceSnapshot();
  configureSessionStatusStoreSourceForTests({
    load: async () => emptyPanelSnapshot(), subscribe: async () => () => {}, subscribeReachability: () => () => {},
  });
  await startSessionStatusStore();
});

afterEach(() => {
  resetAttentionStoreForTests();
  resetSessionStatusStoreForTests();
  clearWorkspaceSnapshot();
});

describe("paired sidebar rows follow panel session events", () => {
  it.each(["mounted", "parked", "unbound"] as const)("lights the %s paired worktree row through a whole episode", (placement) => {
    const slot = setup(placement);
    expect(slot()).toBeNull();

    send(frame(1, "working"));
    expect(slot()).toBe("working");

    // The host watcher lost the machine: the claim stays visible, drawn as stale, not as running.
    send(frame(2, "working", { stale: true }));
    expect(slot()).toBe("stale");

    send(frame(3, "needsYou"));
    expect(slot()).toBe("waiting");

    send(frame(4, "done"));
    expect(slot()).toBe("done");

    applySessionStatusEvent({ type: "panel.sessionRemoved", sessionRef: H + ":" + BACKEND });
    expect(slot()).toBeNull();
  });

  it.each(["mounted", "parked", "unbound"] as const)("lights no %s row for a session from another host", (placement) => {
    const slot = setup(placement);
    // Same backend id, cwd and remote workspace: only the host differs.
    send(frame(1, "working", { hostId: "host-other", sessionRef: "host-other:" + BACKEND }));
    send(frame(2, "needsYou", { hostId: "host-other", sessionRef: "host-other:" + BACKEND }));
    expect(slot()).toBeNull();

    // Control: the owning host's frame for the same backend does light the row.
    send(frame(3, "working"));
    expect(slot()).toBe("working");
  });
});

describe("pane, tab and worktree follow the Inbox for a paired session", () => {
  const paneId = "layout-sync:" + BACKEND;
  const proxyWorkspace = (): WorkspaceState => {
    const base = workspace(PAIRED_ID, true);
    return {
      ...base,
      sessions: { [paneId]: { ...base.sessions["pane-session"], id: paneId, backendSessionId: "daemon-session:proxy" } },
      layout: {
        ...base.layout,
        tabs: [{ id: "tab-feature", label: "feature", sessionId: paneId }],
        layoutsByTabId: {
          "tab-feature": { ...base.layout.layoutsByTabId["tab-feature"], sessionIdsByLeafId: { "leaf-feature": paneId } },
        },
      },
    } as WorkspaceState;
  };
  const inbox = (revision: number, active: boolean) => {
    const item: AttentionItem = {
      key: { type: "session", hostId: H, backendSessionId: BACKEND }, kind: "completed", shelf: "center",
      status: { type: "active" }, title: "omo finished", body: "", createdAtMs: 1, updatedAtMs: revision,
      bannerShown: true, muted: false,
    };
    setAttentionSnapshotForTests({ ...EMPTY_ATTENTION_SNAPSHOT, revision, items: active ? [item] : [], center: active ? [item] : [] });
  };
  const viewsFor = (placement: Placement) => {
    if (placement === "parked") setWorkspaceSnapshot(PAIRED_ID, proxyWorkspace());
    const mounted = placement === "mounted" ? proxyWorkspace() : workspace("local-project", false);
    const source = createWorkspaceActivitySource(createWorkspaceStateStore(mounted));
    source.setInputs({
      workspaceId: mounted.workspaceId!, registeredProjects: [pairedProject],
      inactiveProjectWorktrees: { [PAIRED_ID]: [feature] },
    });
    return () => {
      const views = source.getViews();
      const summary = views.worktreeActivityByKey[PAIRED_ID + "\0" + feature.path];
      return {
        pane: views.paneActivityBySessionId?.[paneId]?.seen === false,
        tab: resolveActivityIndicator(views.tabActivity["tab-feature"]),
        worktree: resolveActivityIndicator(summary),
        done: summary?.doneCount ?? 0,
      };
    };
  };

  it("lights and clears a proxy-bound pane, its tab and its worktree together", () => {
    const marks = viewsFor("mounted");
    send(frame(1, "done"));
    inbox(1, true);
    expect(marks()).toEqual({ pane: true, tab: "done", worktree: "done", done: 1 });

    // Read here while the owner's machine still reports the completion as unread.
    inbox(2, false);
    expect(marks()).toEqual({ pane: false, tab: null, worktree: null, done: 0 });
  });

  it("counts a proxy-bound session once", () => {
    const marks = viewsFor("parked");
    send(frame(1, "done"));
    inbox(1, true);
    expect(marks()).toMatchObject({ worktree: "done", done: 1 });
  });

  it("marks the worktree of a session without a tab only while the Inbox lists it", () => {
    const marks = viewsFor("unbound");
    send(frame(1, "done"));
    inbox(1, true);
    expect(marks().worktree).toBe("done");

    inbox(2, false);
    expect(marks().worktree).toBeNull();

    send(frame(3, "working"));
    expect(marks().worktree).toBe("working");
  });
});
