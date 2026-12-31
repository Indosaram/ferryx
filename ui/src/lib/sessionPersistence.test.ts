import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { localSplitIntent, type LocalSplitSession } from "./localSplitLifecycle";
import { getGroupForTab, layoutReducer, normalizeLayout } from "../state/layout";
import { findLeaf } from "../state/paneTree";
import { workspaceReducer, type WorkspaceState } from "../state/workspaceStore";
import { saveBrowserSettings } from "./browserSettings";
import { resetSessionLifecycleForTests, restoreSessionRecentScrollback } from "./sessionLifecycle";
import { buildResumeArgv } from "./agentResume";
import { LAST_SESSION_ASKED, TERMINAL_UNCONFIRMED } from "./recoveryReasonCopy";
import { REPLACEMENT_LOOKUP_DEADLINE_MS, resolveReplacedSessions } from "./localPaneRebind";
import {
  deserializeWorkspaceState,
  migrateLegacyAgentType,
  persistedSessionFingerprint,
  serializeWorkspaceState,
  sessionPersistenceKey,
  WORKSPACE_SESSION_VERSION,
} from "./sessionPersistence";

// Use a browser storage fixture rather than the execution host's storage implementation.
beforeEach(() => {
  const values = new Map<string, string>();
  const storage: Storage = {
    get length() { return values.size; },
    clear: () => values.clear(),
    getItem: (key) => values.get(key) ?? null,
    key: (index) => [...values.keys()][index] ?? null,
    removeItem: (key) => { values.delete(key); },
    setItem: (key, value) => { values.set(key, String(value)); },
  };
  vi.spyOn(window, "localStorage", "get").mockReturnValue(storage);
  saveBrowserSettings({ restoreTabsOnLaunch: true });
});
afterEach(() => { vi.restoreAllMocks(); });

function workspaceState(): WorkspaceState {
  return {
    worktrees: [
      {
        path: "/workspace/main",
        head: "123456",
        branch: "main",
        bare: false,
        detached: false,
        locked: null,
        prunable: null,
      },
    ],
    activeWorktreePath: "/workspace/main",
    sessions: {
      "sess-1": {
        id: "sess-1",
        cwd: "/workspace/main/packages/api",
        worktreePath: "/workspace/main",
        workspaceId: "default",
        worktree: null,
        backendSessionId: "backend-1",
        lifecycle: "working",
      },
      "sess-2": {
        id: "sess-2",
        cwd: "/workspace/main",
        worktreePath: "/workspace/main",
        workspaceId: "default",
        worktree: null,
        backendSessionId: "backend-2",
        lifecycle: "working",
      },
      "sess-3": {
        id: "sess-3",
        cwd: "/workspace/main/packages/web",
        worktreePath: "/workspace/main",
        workspaceId: "default",
        worktree: null,
        backendSessionId: "backend-3",
        lifecycle: "working",
      },
    },
    activityBySessionId: {},
    layout: {
      tabs: [
        { id: "tab-1", label: "main", sessionId: "sess-1", pinned: true },
        { id: "tab-2", label: "feature", sessionId: "sess-2" },
      ],
      primaryTabId: "tab-1",
      secondaryTabId: null,
      split: "horizontal",
      nestedSplit: null,
      activeTabId: "tab-1",
      layoutsByTabId: {
        "tab-1": {
          root: {
            type: "split",
            direction: "horizontal",
            first: { type: "leaf", leafId: "leaf-1" },
            second: { type: "leaf", leafId: "leaf-2" },
            ratio: 0.5,
          },
          activeLeafId: "leaf-2",
          expandedLeafId: "leaf-2",
          sessionIdsByLeafId: {
            "leaf-1": "sess-1",
            "leaf-2": "sess-3",
          },
        },
        "tab-2": {
          root: { type: "leaf", leafId: "leaf-feature" },
          activeLeafId: "leaf-feature",
          expandedLeafId: null,
          sessionIdsByLeafId: { "leaf-feature": "sess-2" },
        },
      },
    },
  };
}

describe("sessionPersistence v3 serialization and migration", () => {
  it("drops a saved pane of the supervisor's hub, and only its tab, without closing anything", () => {
    const saved = serializeWorkspaceState("default", "/workspace/main", workspaceState());
    // Builds that adopted the hub's panes saved their role; a role this build does not know counts too.
    Object.assign(saved.workspaces.default.terminalSessions["sess-2"], { rolePane: { role: "webhook", name: "deploy" } });
    Object.assign(saved.workspaces.default.terminalSessions["sess-3"], { rolePane: { role: "worker" } });
    const restored = deserializeWorkspaceState("default", saved, ["backend-1", "backend-2", "backend-3"]);
    expect(Object.keys(restored?.sessions ?? {})).toEqual(["sess-1"]);
    expect(restored?.layout.tabs.map((tab) => tab.id)).toEqual(["tab-1"]);
    expect(Object.values(restored?.layout.layoutsByTabId["tab-1"]?.sessionIdsByLeafId ?? {})).toEqual(["sess-1"]);
  });

  it("round trips a remote desktop tab without inventing a terminal session", () => {
    const state = workspaceState();
    state.layout = layoutReducer(state.layout, {
      type: "ADD_TAB",
      tab: { kind: "remoteDesktop", id: "tab-rd", label: "Studio Mac", hostId: "host-1", sessionId: "" },
    });
    const saved = serializeWorkspaceState("default", "/workspace/main", state);
    const restored = deserializeWorkspaceState("default", saved, ["backend-1", "backend-2", "backend-3"]);
    expect(restored?.layout.tabs.find((tab) => tab.id === "tab-rd")).toEqual({
      kind: "remoteDesktop", id: "tab-rd", label: "Studio Mac", hostId: "host-1", sessionId: "", pinned: false,
    });
    const paneLayout = restored?.layout.layoutsByTabId["tab-rd"];
    const leafId = paneLayout?.activeLeafId ?? "";
    expect(paneLayout?.contentsByLeafId?.[leafId]).toEqual({ kind: "remoteDesktop", hostId: "host-1" });
    expect(paneLayout?.sessionIdsByLeafId[leafId]).toBe("");
  });

  it("round trips a remote browser tab by its host and tab, without a terminal session", () => {
    const state = workspaceState();
    state.layout = layoutReducer(state.layout, {
      type: "ADD_TAB",
      tab: { kind: "remoteBrowser", id: "tab-rb", label: "Docs", hostId: "host-1", browserId: "browser-1", title: "Docs", sessionId: "" },
    });
    const saved = serializeWorkspaceState("default", "/workspace/main", state);
    const restored = deserializeWorkspaceState("default", saved, ["backend-1", "backend-2", "backend-3"]);
    expect(restored?.layout.tabs.find((tab) => tab.id === "tab-rb")).toMatchObject({
      kind: "remoteBrowser", label: "Docs", hostId: "host-1", browserId: "browser-1", title: "Docs", sessionId: "",
    });
    const paneLayout = restored?.layout.layoutsByTabId["tab-rb"];
    const leafId = paneLayout?.activeLeafId ?? "";
    expect(paneLayout?.contentsByLeafId?.[leafId]).toEqual({ kind: "remoteBrowser", hostId: "host-1", browserId: "browser-1", title: "Docs" });
    expect(paneLayout?.sessionIdsByLeafId[leafId]).toBe("");
  });

  it("round trips the mail tab without inventing a terminal session", () => {
    const state = workspaceState();
    state.layout = layoutReducer(state.layout, {
      type: "ADD_TAB",
      tab: { kind: "mail", id: "tab-mail", label: "Mail", sessionId: "" },
    });
    const saved = serializeWorkspaceState("default", "/workspace/main", state);
    const restored = deserializeWorkspaceState("default", saved, ["backend-1", "backend-2", "backend-3"]);
    expect(restored?.layout.tabs.find((tab) => tab.id === "tab-mail")).toEqual({
      kind: "mail", id: "tab-mail", label: "Mail", sessionId: "", pinned: false,
    });
    const paneLayout = restored?.layout.layoutsByTabId["tab-mail"];
    const leafId = paneLayout?.activeLeafId ?? "";
    expect(paneLayout?.contentsByLeafId?.[leafId]).toEqual({ kind: "mail" });
    expect(paneLayout?.sessionIdsByLeafId[leafId]).toBe("");
  });

  it.each(["ssh:host:project", `daemon:${"a".repeat(64)}`])("restores confirmed-gone %s panes with their conversation ready to resume", (workspaceId) => {
    const state = workspaceState();
    const providerSession = { key: "session_id" as const, id: "saved-conversation", launcher: "mhc" as const };
    state.sessions["sess-1"] = { ...state.sessions["sess-1"], workspaceId,
      backendSessionId: "standby:sess-1", lifecycle: "exited", processState: "standby",
      agentType: "omo", providerSession, backendUnavailableReason: "remote_session_gone" };
    const project = workspaceId.startsWith("daemon:")
      ? { target: { kind: "pairedDaemon" as const, hostId: "host" }, remoteWorkspaceId: "project" }
      : undefined;
    const saved = serializeWorkspaceState(workspaceId, "/workspace/main", state, null, project);
    const restored = deserializeWorkspaceState(workspaceId, saved, []);
    expect(restored?.sessions["sess-1"]).toMatchObject({
      id: "sess-1", workspaceId, backendSessionId: "standby:sess-1",
      lifecycle: "exited", processState: "standby", providerSession,
      cwd: "/workspace/main/packages/api", backendUnavailableReason: "remote_session_gone",
    });
    expect(restored?.sessions["sess-1"].remoteConnectionState).toBeUndefined();
    expect(restored?.layout.layoutsByTabId["tab-1"].sessionIdsByLeafId).toEqual(state.layout.layoutsByTabId["tab-1"].sessionIdsByLeafId);
  });

  it.each([
    ["a paired proxy with its machine's epoch", "daemon-session:proxy", "target"],
    ["an SSH session with the serving daemon's epoch", "ssh-backend", "serving"],
  ])("restores %s", (_label, backendSessionId, daemonEpoch) => {
    const workspaceId = "ssh:host:project";
    const state = workspaceState();
    state.sessions["sess-1"] = { ...state.sessions["sess-1"], workspaceId, backendSessionId,
      daemonEpoch: "target", lastOutputSequence: "12" };
    const saved = serializeWorkspaceState(workspaceId, "/workspace/main", state);
    const restored = deserializeWorkspaceState(workspaceId, saved, [
      { sessionId: backendSessionId, worktreePath: "/workspace/main", daemonEpoch: "serving", running: true },
    ]);
    expect(restored?.sessions["sess-1"]).toMatchObject({ backendSessionId, daemonEpoch, lastOutputSequence: null });
  });

  it("restores a local pane saved asleep as process-absent, not as a reconnecting session", () => {
    // The standby id is frontend-only: read back as a real id, recovery confirmed it absent and
    // the shell pane stayed exited for good on the restore after a crash.
    const state = workspaceState();
    state.sessions["sess-1"] = { ...state.sessions["sess-1"],
      backendSessionId: "standby:sess-1", lifecycle: "exited", processState: "standby", daemonEpoch: null };
    const saved = serializeWorkspaceState("default", "/workspace/main", state);
    const restored = deserializeWorkspaceState("default", saved, []);
    expect(saved.workspaces.default.terminalSessions["sess-1"].backendSessionId).toBeNull();
    expect(restored?.sessions["sess-1"]).toMatchObject({ backendSessionId: null, lifecycle: "exited" });
    expect(restored?.sessions["sess-1"].remoteConnectionState).toBeUndefined();
    // A file an older build already wrote with the placeholder restores the same way.
    const legacy = structuredClone(saved);
    legacy.workspaces.default.terminalSessions["sess-1"].backendSessionId = "standby:sess-1";
    const fromLegacy = deserializeWorkspaceState("default", legacy, []);
    expect(fromLegacy?.sessions["sess-1"]).toMatchObject({ backendSessionId: null, lifecycle: "exited" });
    expect(fromLegacy?.sessions["sess-1"].remoteConnectionState).toBeUndefined();
  });

  it("restores an SSH pane whose terminal never started with its reason and Retry", () => {
    const state = workspaceState();
    state.sessions["sess-1"] = { ...state.sessions["sess-1"],
      backendSessionId: null, lifecycle: "exited", recoveryState: { phase: "startFailed", reason: "The server refused the install." } };
    const saved = serializeWorkspaceState("ssh:plain", "/workspace/main", state);
    expect(deserializeWorkspaceState("ssh:plain", saved, [])?.sessions["sess-1"]).toMatchObject({
      remoteConnectionState: "disconnected",
      recoveryState: { phase: "startFailed", reason: "The server refused the install." },
    });
    delete saved.workspaces["ssh:plain"].terminalSessions["sess-1"].startFailure;
    expect(deserializeWorkspaceState("ssh:plain", saved, [])?.sessions["sess-1"].recoveryState)
      .toEqual({ phase: "startFailed", reason: TERMINAL_UNCONFIRMED });
  });

  it("asks what became of the last terminal of an SSH pane before it says anything about it", () => {
    const state = workspaceState();
    state.sessions["sess-1"] = { ...state.sessions["sess-1"],
      backendSessionId: null, lastBackendSessionId: "daemon-session:last", lifecycle: "exited" };
    const saved = serializeWorkspaceState("ssh:plain", "/workspace/main", state);
    const restored = deserializeWorkspaceState("ssh:plain", saved, [])!;
    expect(restored.sessions["sess-1"]).toMatchObject({
      lastBackendSessionId: "daemon-session:last", recoveryState: { phase: "recovering", reason: LAST_SESSION_ASKED },
    });
    const answered = (answer: "ended" | "expired" | "unknown", lastBackendSessionId = "daemon-session:last") => workspaceReducer(
      { ...workspaceState(), sessions: restored.sessions },
      { type: "LAST_SESSION_ANSWERED", sessionId: "sess-1", lastBackendSessionId, answer },
    ).sessions["sess-1"];
    expect(answered("ended").recoveryState).toEqual({ phase: "exited", reason: "remote_session_gone" });
    expect(answered("expired").remoteConnectionState).toBe("expired");
    expect(answered("unknown").recoveryState).toEqual({ phase: "startFailed", reason: TERMINAL_UNCONFIRMED });
    expect(answered("ended", "daemon-session:other")).toBe(restored.sessions["sess-1"]);
  });

  it("round trips all seven durable native binding fields", () => {
    const state = workspaceState();
    const attachTuple = {
      backendSessionId: "backend-1", incarnation: "life", daemonEpoch: "7",
      frontendSessionId: "sess-1", paneIdentity: "sess-1", bindingKey: "backend-1:7:0:", attemptGeneration: 2,
    };
    state.sessions["sess-1"] = { ...state.sessions["sess-1"], daemonEpoch: "7", incarnation: "life", attachTuple };
    const saved = serializeWorkspaceState("default", "/workspace/main", state);
    const restored = deserializeWorkspaceState("default", saved, ["backend-1"]);
    expect(restored?.sessions["sess-1"].attachTuple).toEqual(attachTuple);
  });
  it("accepts a handover epoch only with the same authoritative incarnation", () => {
    const state = workspaceState();
    state.sessions["sess-1"] = { ...state.sessions["sess-1"], daemonEpoch: "7", incarnation: "life", lastOutputSequence: "45" };
    const saved = serializeWorkspaceState("default", "/workspace/main", state);
    const restored = deserializeWorkspaceState("default", saved, {
      authoritative: true, daemonEpoch: "8",
      sessions: [{ sessionId: "backend-1", daemonEpoch: "8", incarnation: "life", running: true }],
    });
    expect(restored?.sessions["sess-1"]).toMatchObject({ backendSessionId: "backend-1", daemonEpoch: "8", lastOutputSequence: null });
  });

  it("keeps unknown predecessor identity recoverable rather than dead", () => {
    const state = workspaceState();
    state.sessions["sess-1"].daemonEpoch = "7";
    const saved = serializeWorkspaceState("default", "/workspace/main", state);
    const restored = deserializeWorkspaceState("default", saved, { authoritative: true, daemonEpoch: "8", sessions: [] });
    expect(restored?.sessions["sess-1"]).toMatchObject({ backendSessionId: "backend-1", daemonEpoch: "7", lifecycle: "working", remoteConnectionState: "reconnecting" });
  });

  it("stale restoration cannot overwrite the current backend binding", () => {
    const state = workspaceState();
    const stale = workspaceState();
    state.sessions["sess-1"] = { ...state.sessions["sess-1"], backendSessionId: "new", incarnation: "new-life" };
    const restored = workspaceReducer(state, { type: "RESTORE_WORKSPACE", state: stale });
    expect(restored.sessions["sess-1"].backendSessionId).toBe("new");
    expect(restored.sessions["sess-1"].incarnation).toBe("new-life");
  });
  it("restores a successfully presented split through normal live-session restoration", () => {
    const state = workspaceState();
    const ready: LocalSplitSession = {
      ...state.sessions["sess-1"],
      spawnIntent: {
        requestId: "ready",
        prepared: null,
        generation: 1,
        createSent: true,
        cancelRequested: false,
        ready: true,
      },
    };
    state.sessions[ready.id] = ready;
    const saved = serializeWorkspaceState("default", "/workspace/main", state);
    const restored = deserializeWorkspaceState("default", saved, ["backend-1", "backend-2", "backend-3"]);
    expect(restored?.sessions[ready.id].backendSessionId).toBe("backend-1");
    expect(restored?.sessions[ready.id].reconnectLifecycle).toBe("idle");
    expect(restored && localSplitIntent(restored.sessions[ready.id])).toBeUndefined();
  });

  it.each([false, true])("round trips hidden prepared intent with cancellation %s and save key", (cancelRequested) => {
    const state = workspaceState();
    const before = sessionPersistenceKey(state.sessions);
    const hidden: LocalSplitSession = {
      ...state.sessions["sess-1"],
      id: "hidden",
      backendSessionId: null,
      spawnIntent: {
        requestId: "request",
        prepared: {
          identity: { requestId: "request", originEpoch: "7", expiresAtUnixMs: 600_000 },
          workspaceId: "default",
          worktree: null,
          cwd: "/workspace/main",
          shell: "/bin/sh",
          cols: 80,
          rows: 24,
        },
        generation: 3,
        createSent: true,
        cancelRequested,
      },
    };
    state.sessions.hidden = hidden;
    const saved = serializeWorkspaceState("default", "/workspace/main", state);
    const restored = deserializeWorkspaceState("default", saved, []);
    expect(restored).not.toBeNull();
    expect(restored && localSplitIntent(restored.sessions.hidden)).toEqual(hidden.spawnIntent);
    expect(JSON.stringify(restored?.layout)).not.toContain("hidden");
    expect(sessionPersistenceKey(state.sessions)).not.toBe(before);
  });

  it("persists and restores incarnation across save and deserialize", () => {
    const state = workspaceState();
    (state.sessions["sess-1"] as any).incarnation = "incarnation-uuid-1234";
    const saved = serializeWorkspaceState("default", "/workspace/main", state);
    expect(saved.workspaces.default.terminalSessions["sess-1"].incarnation).toBe("incarnation-uuid-1234");
    const restored = deserializeWorkspaceState("default", saved, ["backend-1"]);
    expect((restored?.sessions["sess-1"] as any).incarnation).toBe("incarnation-uuid-1234");
  });
  it("persists recent scrollback captured for hibernated sessions across restore/resave", () => {
    restoreSessionRecentScrollback("sess-1", "recent terminal history");
    const saved = serializeWorkspaceState("default", "/workspace/main", workspaceState());
    expect(saved.workspaces.default.terminalSessions["sess-1"].recentScrollback).toBe("recent terminal history");

    resetSessionLifecycleForTests();
    const restored = deserializeWorkspaceState("default", saved, ["backend-1", "backend-2", "backend-3"])!;
    const resaved = serializeWorkspaceState("default", "/workspace/main", restored);
    expect(resaved.workspaces.default.terminalSessions["sess-1"].recentScrollback).toBe("recent terminal history");
    resetSessionLifecycleForTests();
  });
  it("preserves paired ownership and proxy identity despite local inventory absence", () => {
    const workspaceId = `daemon:${"a".repeat(64)}`;
    const project = { target: { kind: "pairedDaemon" as const, hostId: "host-a" }, remoteWorkspaceId: "remote-root" };
    const saved = serializeWorkspaceState(workspaceId, "/workspace/main", workspaceState(), null, project);
    expect(saved.workspaces[workspaceId]).toMatchObject(project);
    const next = serializeWorkspaceState(workspaceId, "/workspace/main", workspaceState(), saved);
    expect(next.workspaces[workspaceId]).toMatchObject(project);
    const restored = deserializeWorkspaceState(workspaceId, saved, [])!;
    expect(restored.sessions["sess-1"]).toMatchObject({ backendSessionId: "backend-1", remoteConnectionState: "reconnecting" });
    expect(restored.worktrees[0].workspaceId).toBe(workspaceId);
    expect(restored.layout.layoutsByTabId["tab-1"].root).toEqual(workspaceState().layout.layoutsByTabId["tab-1"].root);
  });

  it("projects paired targets without embedding credential fields", () => {
    const workspaceId = `daemon:${"a".repeat(64)}`;
    const project = { target: { kind: "pairedDaemon" as const, hostId: "host-a", deviceToken: "secret-sentinel" }, remoteWorkspaceId: "remote-root" };
    const saved = serializeWorkspaceState(workspaceId, "/workspace/main", workspaceState(), null, project);
    expect(JSON.stringify(saved)).not.toContain("secret-sentinel");
  });

  it("does not trust incomplete inventory as proof of local process death", () => {
    const saved = serializeWorkspaceState("default", "/workspace/main", workspaceState());
    const restored = deserializeWorkspaceState("default", saved, { complete: false, sessions: [] })!;
    expect(restored.sessions["sess-1"].backendSessionId).toBe("backend-1");
  });

  it("a persisted session missing from a non-authoritative live map keeps its backendSessionId and does NOT become 'exited'", () => {
    const saved = serializeWorkspaceState("default", "/workspace/main", workspaceState());

    // Non-authoritative container query
    const nonAuthContainer = { authoritative: false, sessions: [] };
    const restoredFromContainer = deserializeWorkspaceState("default", saved, nonAuthContainer)!;
    expect(restoredFromContainer.sessions["sess-1"].backendSessionId).toBe("backend-1");
    expect(restoredFromContainer.sessions["sess-1"].lifecycle).not.toBe("exited");
    expect(restoredFromContainer.sessions["sess-1"].remoteConnectionState).toBe("reconnecting");

    // Non-authoritative Map instance
    const liveMap = new Map<string, { daemonEpoch: string | null; running: boolean }>();
    (liveMap as any).authoritative = false;
    const restoredFromMap = deserializeWorkspaceState("default", saved, liveMap)!;
    expect(restoredFromMap.sessions["sess-1"].backendSessionId).toBe("backend-1");
    expect(restoredFromMap.sessions["sess-1"].lifecycle).not.toBe("exited");
    expect(restoredFromMap.sessions["sess-1"].remoteConnectionState).toBe("reconnecting");
  });

  it("quarantines an invalid paired workspace without affecting another row", () => {
    const saved = serializeWorkspaceState("default", "/workspace/main", workspaceState());
    const badId = `daemon:${"b".repeat(64)}`;
    saved.workspaces[badId] = { ...saved.workspaces.default, workspaceId: badId };
    expect(deserializeWorkspaceState(badId, saved)).toBeNull();
    expect(deserializeWorkspaceState("default", saved)).not.toBeNull();
  });

  it("retains Git grouping metadata in session snapshots and subsequent saves", () => {
    const project = {
      gitRoot: "/workspace/main",
      gitRemote: "https://github.com/team/app.git",
      gitCommonDir: "/workspace/main/.git",
    };
    const saved = serializeWorkspaceState("default", "/workspace/main", workspaceState(), null, project);
    const next = serializeWorkspaceState("default", "/workspace/main", workspaceState(), saved);
    expect(next.workspaces.default).toMatchObject(project);
  });

  it("serializes typed terminal tabs, pane ownership, pinned/expanded state, and separate local/backend identities", () => {
    const serialized = serializeWorkspaceState("default", "/workspace/main", workspaceState());

    expect(serialized.version).toBe(WORKSPACE_SESSION_VERSION);
    expect(serialized.version).toBe(3);
    const workspace = serialized.workspaces.default;
    expect(workspace.repoRoot).toBe("/workspace/main");
    expect(workspace.layout.activeTabId).toBe("tab-1");

    const savedTab = workspace.layout.tabs[0];
    expect(savedTab.kind).toBe("terminal");
    expect(savedTab.pinned).toBe(true);
    expect(savedTab.terminal?.paneTree.type).toBe("split");
    expect(savedTab.terminal?.activeLeafId).toBe("leaf-2");
    expect(savedTab.terminal?.expandedLeafId).toBe("leaf-2");
    expect(savedTab.terminal?.sessionIdsByLeafId).toEqual({ "leaf-1": "sess-1", "leaf-2": "sess-3" });

    expect(workspace.terminalSessions["sess-1"]).toMatchObject({
      localSessionId: "sess-1",
      backendSessionId: "backend-1",
      worktreePath: "/workspace/main",
      cwd: "/workspace/main/packages/api",
    });
  });

  it("restores a chat pane view without changing its backend session", () => {
    const state = workspaceState();
    state.layout = layoutReducer(state.layout, {
      type: "SET_PANE_VIEW", tabId: "tab-1", leafId: "leaf-1", view: "chat",
    });
    const saved = serializeWorkspaceState("default", "/workspace/main", state);
    const restored = deserializeWorkspaceState("default", saved, { complete: false, sessions: [] });
    expect(restored).not.toBeNull();
    if (!restored) throw new Error("expected restored workspace");
    expect(findLeaf(restored.layout.layoutsByTabId["tab-1"].root, "leaf-1")?.view).toBe("chat");
    expect(restored.sessions["sess-1"].backendSessionId).toBe("backend-1");
  });

  it("does not serialize terminal sessions that no tab or pane references", () => {
    const state = workspaceState();
    state.sessions["sess-orphan"] = {
      id: "sess-orphan",
      cwd: "/workspace/main",
      worktreePath: "/workspace/main",
      workspaceId: "default",
      worktree: null,
      backendSessionId: "backend-orphan",
      lifecycle: "working",
    };

    const serialized = serializeWorkspaceState("default", "/workspace/main", state);

    expect(serialized.workspaces.default.terminalSessions).not.toHaveProperty("sess-orphan");
  });

  it("round-trips Orca-style split tab groups without changing either tab's pane ownership", () => {
    const state = workspaceState();
    state.layout = normalizeLayout(state.layout);
    const targetGroupId = getGroupForTab(state.layout, "tab-1")!.id;
    state.layout = layoutReducer(state.layout, {
      type: "MOVE_TAB_TO_SPLIT",
      sourceTabId: "tab-2",
      targetGroupId,
      direction: "horizontal",
      position: "second",
    });

    const beforeTab1Group = getGroupForTab(state.layout, "tab-1");
    const beforeTab2Group = getGroupForTab(state.layout, "tab-2");
    expect(beforeTab1Group?.id).not.toBe(beforeTab2Group?.id);

    const serialized = serializeWorkspaceState("default", "/workspace/main", state);
    expect(serialized.workspaces.default.layout.tabGroups).toHaveLength(2);
    expect(serialized.workspaces.default.layout.tabGroupLayout).toMatchObject({ type: "split", direction: "horizontal" });

    const restored = deserializeWorkspaceState("default", serialized);
    expect(restored).not.toBeNull();
    expect(getGroupForTab(restored!.layout, "tab-1")?.id).not.toBe(getGroupForTab(restored!.layout, "tab-2")?.id);
    expect(restored!.layout.tabGroupLayout).toEqual(state.layout.tabGroupLayout);
    expect(restored!.layout.focusedGroupId).toBe(state.layout.focusedGroupId);
    expect(restored!.layout.layoutsByTabId["tab-1"]).toEqual(state.layout.layoutsByTabId["tab-1"]);
    expect(restored!.layout.layoutsByTabId["tab-2"]).toEqual(state.layout.layoutsByTabId["tab-2"]);
  });

  it("matches live native PTYs by backendSessionId instead of the frontend-local session id", () => {
    const serialized = serializeWorkspaceState("default", "/workspace/main", workspaceState());
    const restored = deserializeWorkspaceState("default", serialized, new Set(["backend-1", "backend-3"]));

    expect(restored).not.toBeNull();
    expect(restored!.sessions["sess-1"].backendSessionId).toBe("backend-1");
    // Under INV-1, absent from live query retains identity as unconfirmed retryable
    expect(restored!.sessions["sess-2"].backendSessionId).toBe("backend-2");
    expect(restored!.sessions["sess-3"].backendSessionId).toBe("backend-3");
    expect(restored!.sessions["sess-1"].cwd).toBe("/workspace/main/packages/api");
    expect(restored!.sessions["sess-1"].worktreePath).toBe("/workspace/main");
  });

  it("drops persisted terminal sessions that no restored tab or pane references", () => {
    const serialized = serializeWorkspaceState("default", "/workspace/main", workspaceState());
    serialized.workspaces.default.terminalSessions["sess-orphan"] = {
      localSessionId: "sess-orphan",
      backendSessionId: null,
      worktreePath: "/workspace/main",
      cwd: "/workspace/main",
      createdAt: Date.now(),
    };

    const restored = deserializeWorkspaceState("default", serialized, new Set());

    expect(restored).not.toBeNull();
    expect(restored!.sessions).not.toHaveProperty("sess-orphan");
  });

  it("round-trips explicit browser metadata rather than guessing browser kind from a pane tree", () => {
    saveBrowserSettings({ restoreTabsOnLaunch: true });
    const state = workspaceState();
    state.layout.tabs.push({
      kind: "browser",
      id: "tab-browser",
      label: "Docs",
      browserId: "browser-42",
      url: "https://example.com/docs",
      title: "Example Docs",
      loading: false,
      canGoBack: true,
      canGoForward: false,
      pinned: true,
    });
    state.layout.layoutsByTabId["tab-browser"] = {
      root: { type: "leaf", leafId: "leaf-browser" },
      activeLeafId: "leaf-browser",
      expandedLeafId: null,
      sessionIdsByLeafId: { "leaf-browser": "" },
    };

    const serialized = serializeWorkspaceState("default", "/workspace/main", state);
    const savedBrowser = serialized.workspaces.default.layout.tabs.find((tab) => tab.id === "tab-browser");
    expect(savedBrowser).toMatchObject({
      kind: "browser",
      pinned: true,
      browser: {
        browserId: "browser-42",
        url: "https://example.com/docs",
        title: "Example Docs",
        canGoBack: true,
        canGoForward: false,
      },
    });

    const restored = deserializeWorkspaceState("default", serialized)!;
    expect(restored.layout.tabs.find((tab) => tab.id === "tab-browser")).toMatchObject({
      kind: "browser",
      browserId: "browser-42",
      url: "https://example.com/docs",
      pinned: true,
    });
  });

  it("migrates v1 worktree identity and legacy session identifiers", () => {
    const serialized = {
      version: 1,
      timestamp: Date.now(),
      activeWorkspaceId: "default",
      workspaces: {
        default: {
          workspaceId: "default",
          repoRoot: "/workspace/main",
          worktrees: [
            { path: "/workspace/main", branch: "refs/heads/main", head: "111", isMain: true, isLocked: false },
            { path: "/workspace/feature", branch: "refs/heads/orca/default/feature-branch", head: "222", isMain: false, isLocked: false },
          ],
          activeWorktreePath: "/workspace/feature",
          layout: {
            splitMode: "none" as const,
            primaryTabId: "tab-feature",
            secondaryTabId: null,
            activeTabId: "tab-feature",
            tabs: [
              { id: "tab-feature", sessionId: "sess-feature", label: "feature-branch", worktreePath: "/workspace/feature" },
              { id: "tab-main", sessionId: "sess-main", label: "main", worktreePath: "/workspace/main" },
            ],
          },
          terminalSessions: {
            "sess-feature": { sessionId: "sess-feature", cwd: "/workspace/feature", worktreePath: "/workspace/feature", createdAt: Date.now() },
            "sess-main": { sessionId: "sess-main", cwd: "/workspace/main", worktreePath: "/workspace/main", createdAt: Date.now() },
          },
        },
      },
    };

    const restored = deserializeWorkspaceState("default", serialized as any);
    expect(restored).not.toBeNull();
    expect(restored!.sessions["sess-feature"].worktree).toEqual({ wsId: "default", slug: "feature-branch" });
    expect(restored!.sessions["sess-main"].worktree).toBeNull();
    expect(restored!.sessions["sess-feature"].backendSessionId).toBe("sess-feature");
  });

  it("maps a v1 pane tree with no per-leaf mapping by leafId rather than tab id", () => {
    const serialized = {
      version: 1,
      timestamp: Date.now(),
      activeWorkspaceId: "default",
      workspaces: {
        default: {
          workspaceId: "default",
          repoRoot: "/workspace/main",
          worktrees: [{ path: "/workspace/main", branch: "refs/heads/main", head: "111", isMain: true, isLocked: false }],
          activeWorktreePath: "/workspace/main",
          layout: {
            splitMode: "none" as const,
            primaryTabId: "tab-1",
            secondaryTabId: null,
            activeTabId: "tab-1",
            tabs: [
              {
                id: "tab-1",
                sessionId: "sess-1",
                label: "terminal",
                worktreePath: "/workspace/main",
                paneTree: {
                  type: "split" as const,
                  direction: "horizontal" as const,
                  first: { type: "leaf" as const, leafId: "leaf-alpha" },
                  second: { type: "leaf" as const, leafId: "leaf-beta" },
                  ratio: 0.5,
                },
              },
            ],
          },
          terminalSessions: {
            "sess-1": { sessionId: "sess-1", cwd: "/workspace/main", worktreePath: "/workspace/main", createdAt: Date.now() },
          },
        },
      },
    };

    const restored = deserializeWorkspaceState("default", serialized as any)!;
    expect(restored.layout.layoutsByTabId["tab-1"].sessionIdsByLeafId).toEqual({
      "leaf-alpha": "sess-1",
      "leaf-beta": "sess-1",
    });
    expect(restored.layout.layoutsByTabId["tab-1"].sessionIdsByLeafId["tab-1"]).toBeUndefined();
  });

  const stateWithParkedWorktree = (): WorkspaceState => {
    return {
      worktrees: [
        {
          path: "/workspace/main",
          head: "111111",
          branch: "main",
          bare: false,
          detached: false,
          locked: null,
          prunable: null,
        },
        {
          path: "/workspace/feature",
          head: "222222",
          branch: "refs/heads/orca/default/feature-x",
          bare: false,
          detached: false,
          locked: null,
          prunable: null,
        },
      ],
      activeWorktreePath: "/workspace/main",
      sessions: {
        "sess-main": {
          id: "sess-main",
          cwd: "/workspace/main/services/api",
          worktreePath: "/workspace/main",
          workspaceId: "default",
          worktree: null,
          backendSessionId: "backend-main",
          lifecycle: "working",
        },
        "sess-feature": {
          id: "sess-feature",
          cwd: "/workspace/feature/frontend",
          worktreePath: "/workspace/feature",
          workspaceId: "default",
          worktree: { wsId: "default", slug: "feature-x" },
          backendSessionId: "backend-feature",
          lifecycle: "working",
        },
        "sess-orphan": {
          id: "sess-orphan",
          cwd: "/workspace/main",
          worktreePath: "/workspace/main",
          workspaceId: "default",
          worktree: null,
          backendSessionId: "backend-orphan",
          lifecycle: "working",
        },
      },
      activityBySessionId: {},
      layout: {
        tabs: [
          { id: "tab-main-1", label: "main terminal", sessionId: "sess-main", pinned: true },
        ],
        primaryTabId: "tab-main-1",
        secondaryTabId: null,
        split: "none",
        nestedSplit: null,
        activeTabId: "tab-main-1",
        layoutsByTabId: {
          "tab-main-1": {
            root: { type: "leaf", leafId: "leaf-main-1" },
            activeLeafId: "leaf-main-1",
            expandedLeafId: null,
            sessionIdsByLeafId: { "leaf-main-1": "sess-main" },
          },
        },
      },
      worktreeLayouts: {
        "/workspace/feature": {
          tabs: [
            { id: "tab-feat-term", label: "feature terminal", sessionId: "sess-feature" },
            {
              kind: "browser",
              id: "tab-feat-browser",
              label: "Feature Preview",
              browserId: "browser-feat-1",
              url: "http://localhost:5173",
              title: "Feature App",
              loading: false,
              canGoBack: true,
              canGoForward: false,
              pinned: false,
            },
          ],
          primaryTabId: "tab-feat-term",
          secondaryTabId: null,
          split: "none",
          nestedSplit: null,
          activeTabId: "tab-feat-term",
          layoutsByTabId: {
            "tab-feat-term": {
              root: { type: "leaf", leafId: "leaf-feat-1" },
              activeLeafId: "leaf-feat-1",
              expandedLeafId: null,
              sessionIdsByLeafId: { "leaf-feat-1": "sess-feature" },
            },
            "tab-feat-browser": {
              root: { type: "leaf", leafId: "leaf-browser-feat" },
              activeLeafId: "leaf-browser-feat",
              expandedLeafId: null,
              sessionIdsByLeafId: { "leaf-browser-feat": "" },
            },
          },
        },
      },
    };
  };

  it("round-trips multi-worktree workspace state with active and parked worktree layouts without session leakage", () => {
    saveBrowserSettings({ restoreTabsOnLaunch: true });

    const serialized = serializeWorkspaceState("default", "/workspace/main", stateWithParkedWorktree());

    expect(serialized.workspaces.default.worktreeLayouts).toBeDefined();
    expect(serialized.workspaces.default.worktreeLayouts?.["/workspace/feature"]).toBeDefined();
    const parkedSerialized = serialized.workspaces.default.worktreeLayouts!["/workspace/feature"];
    expect(parkedSerialized.tabs).toHaveLength(2);
    expect(parkedSerialized.tabs[0]).toMatchObject({
      id: "tab-feat-term",
      kind: "terminal",
      terminal: {
        primarySessionId: "sess-feature",
        sessionIdsByLeafId: { "leaf-feat-1": "sess-feature" },
      },
    });
    expect(parkedSerialized.tabs[1]).toMatchObject({
      id: "tab-feat-browser",
      kind: "browser",
      browser: {
        browserId: "browser-feat-1",
        url: "http://localhost:5173",
      },
    });

    // Both referenced sessions must be persisted; orphan session must be dropped (no leakage)
    expect(serialized.workspaces.default.terminalSessions["sess-main"]).toBeDefined();
    expect(serialized.workspaces.default.terminalSessions["sess-feature"]).toBeDefined();
    expect(serialized.workspaces.default.terminalSessions).not.toHaveProperty("sess-orphan");

    const restored = deserializeWorkspaceState(
      "default",
      serialized,
      new Set(["backend-main", "backend-feature"]),
    );
    expect(restored).not.toBeNull();
    if (!restored) return;

    expect(restored.activeWorktreePath).toBe("/workspace/main");
    expect(restored.layout.tabs).toHaveLength(1);
    expect(restored.layout.tabs[0].id).toBe("tab-main-1");
    expect(restored.layout.layoutsByTabId["tab-main-1"].sessionIdsByLeafId).toEqual({
      "leaf-main-1": "sess-main",
    });

    expect(restored.worktreeLayouts).toBeDefined();
    expect(restored.worktreeLayouts?.["/workspace/feature"]).toBeDefined();
    const parkedRestored = restored.worktreeLayouts!["/workspace/feature"];
    expect(parkedRestored.tabs).toHaveLength(2);
    expect(parkedRestored.tabs[0]).toMatchObject({
      id: "tab-feat-term",
      kind: "terminal",
      sessionId: "sess-feature",
    });
    expect(parkedRestored.tabs[1]).toMatchObject({
      id: "tab-feat-browser",
      kind: "browser",
      browserId: "browser-feat-1",
      url: "http://localhost:5173",
    });
    expect(parkedRestored.layoutsByTabId["tab-feat-term"].sessionIdsByLeafId).toEqual({
      "leaf-feat-1": "sess-feature",
    });

    // Verify session integrity and no orphan session leakage
    expect(Object.keys(restored.sessions).sort()).toEqual(["sess-feature", "sess-main"]);
    expect(restored.sessions["sess-main"]).toMatchObject({
      id: "sess-main",
      cwd: "/workspace/main/services/api",
      worktreePath: "/workspace/main",
      backendSessionId: "backend-main",
      lifecycle: "working",
      worktree: null,
    });
    expect(restored.sessions["sess-feature"]).toMatchObject({
      id: "sess-feature",
      cwd: "/workspace/feature/frontend",
      worktreePath: "/workspace/feature",
      backendSessionId: "backend-feature",
      lifecycle: "working",
      worktree: { wsId: "default", slug: "feature-x" },
    });
  });

  it("brings back a parked pane together with its worktree when the worktree list lacks it, but no worktree without a pane", () => {
    saveBrowserSettings({ restoreTabsOnLaunch: true });

    const serialized = serializeWorkspaceState("default", "/workspace/main", stateWithParkedWorktree());
    const saved = serialized.workspaces.default;
    const unlisted = { ...saved, worktrees: saved.worktrees.filter((row) => row.path !== "/workspace/feature"),
      worktreeLayouts: { ...saved.worktreeLayouts, "/workspace/empty": saved.layout } };
    const reopened = deserializeWorkspaceState("default", { ...serialized, workspaces: { default: unlisted } },
      new Set(["backend-main", "backend-feature"]));
    expect(unlisted.worktrees.length).toBeLessThan(saved.worktrees.length);
    expect(reopened?.worktrees.map((row) => row.path)).toEqual([...unlisted.worktrees.map((row) => row.path), "/workspace/feature"]);
    expect(reopened?.worktreeLayouts?.["/workspace/feature"].tabs.map((tab) => tab.id)).toEqual(["tab-feat-term", "tab-feat-browser"]);
    expect(reopened?.worktreeLayouts?.["/workspace/empty"]).toBeUndefined();
    expect(reopened?.sessions["sess-feature"]?.backendSessionId).toBe("backend-feature");
  });

  it("deserializes existing v2 terminal sessionIdsByLeafId into terminal PaneContent for every leaf", () => {
    const v2Serialized = {
      version: 2,
      timestamp: Date.now(),
      activeWorkspaceId: "default",
      workspaces: {
        default: {
          workspaceId: "default",
          repoRoot: "/workspace/main",
          worktrees: [
            { path: "/workspace/main", branch: "main", head: "111", isMain: true, isLocked: false },
          ],
          activeWorktreePath: "/workspace/main",
          layout: {
            splitMode: "none" as const,
            primaryTabId: "tab-1",
            secondaryTabId: null,
            activeTabId: "tab-1",
            tabs: [
              {
                id: "tab-1",
                kind: "terminal" as const,
                label: "terminal",
                terminal: {
                  primarySessionId: "sess-1",
                  paneTree: {
                    type: "split" as const,
                    direction: "horizontal" as const,
                    first: { type: "leaf" as const, leafId: "leaf-1" },
                    second: { type: "leaf" as const, leafId: "leaf-2" },
                    ratio: 0.5,
                  },
                  sessionIdsByLeafId: {
                    "leaf-1": "sess-1",
                    "leaf-2": "sess-2",
                  },
                  activeLeafId: "leaf-2",
                  expandedLeafId: null,
                },
              },
            ],
          },
          terminalSessions: {
            "sess-1": {
              localSessionId: "sess-1",
              backendSessionId: "backend-1",
              cwd: "/workspace/main/pkg-a",
              worktreePath: "/workspace/main",
              createdAt: Date.now(),
            },
            "sess-2": {
              localSessionId: "sess-2",
              backendSessionId: "backend-2",
              cwd: "/workspace/main/pkg-b",
              worktreePath: "/workspace/main",
              createdAt: Date.now(),
            },
          },
        },
      },
    };

    const restored = deserializeWorkspaceState("default", v2Serialized as any, ["backend-1", "backend-2"]);
    expect(restored).not.toBeNull();
    if (!restored) return;

    const tabLayout = restored.layout.layoutsByTabId["tab-1"] as any;
    expect(tabLayout).toBeDefined();
    expect(tabLayout.contentsByLeafId).toBeDefined();
    expect(tabLayout.contentsByLeafId["leaf-1"]).toEqual({
      kind: "terminal",
      sessionId: "sess-1",
    });
    expect(tabLayout.contentsByLeafId["leaf-2"]).toEqual({
      kind: "terminal",
      sessionId: "sess-2",
    });
    expect(Object.keys(tabLayout.contentsByLeafId).sort()).toEqual(["leaf-1", "leaf-2"]);
  });

  it("round-trips mixed terminal/browser content preserving tree, browser metadata, and terminal session ownership with runtime browserId policy", () => {
    saveBrowserSettings({ restoreTabsOnLaunch: true });

    const state: any = {
      worktrees: [
        {
          path: "/workspace/main",
          head: "123456",
          branch: "main",
          bare: false,
          detached: false,
          locked: null,
          prunable: null,
        },
      ],
      activeWorktreePath: "/workspace/main",
      sessions: {
        "sess-term": {
          id: "sess-term",
          cwd: "/workspace/main/services/api",
          worktreePath: "/workspace/main",
          workspaceId: "default",
          worktree: null,
          backendSessionId: "backend-term",
          lifecycle: "working",
        },
        "sess-orphan": {
          id: "sess-orphan",
          cwd: "/workspace/main",
          worktreePath: "/workspace/main",
          workspaceId: "default",
          worktree: null,
          backendSessionId: "backend-orphan",
          lifecycle: "working",
        },
      },
      activityBySessionId: {},
      layout: {
        tabs: [
          {
            id: "tab-mixed",
            label: "Dev & Preview",
            sessionId: "sess-term",
            pinned: false,
          },
        ],
        primaryTabId: "tab-mixed",
        secondaryTabId: null,
        split: "none",
        nestedSplit: null,
        activeTabId: "tab-mixed",
        layoutsByTabId: {
          "tab-mixed": {
            root: {
              type: "split",
              direction: "horizontal",
              first: { type: "leaf", leafId: "leaf-term" },
              second: { type: "leaf", leafId: "leaf-browser" },
              ratio: 0.6,
            },
            activeLeafId: "leaf-browser",
            expandedLeafId: null,
            sessionIdsByLeafId: {
              "leaf-term": "sess-term",
              "leaf-browser": "",
            },
            contentsByLeafId: {
              "leaf-term": {
                kind: "terminal",
                sessionId: "sess-term",
              },
              "leaf-browser": {
                kind: "browser",
                browserId: "browser-preview-1",
                url: "http://localhost:5173/preview",
                title: "Vite App Preview",
                loading: false,
                canGoBack: true,
                canGoForward: false,
                profileId: "default",
                worktreePath: "/workspace/main",
                worktreeLabel: "main",
              },
            },
          },
        },
      },
    };

    const serialized = serializeWorkspaceState("default", "/workspace/main", state);
    expect(serialized.workspaces.default.layout.tabs).toHaveLength(1);
    expect(serialized.workspaces.default.terminalSessions["sess-term"]).toBeDefined();
    expect(serialized.workspaces.default.terminalSessions).not.toHaveProperty("sess-orphan");

    const restored = deserializeWorkspaceState(
      "default",
      serialized,
      new Set(["backend-term"]),
    );
    expect(restored).not.toBeNull();
    if (!restored) return;

    const restoredLayout = restored.layout.layoutsByTabId["tab-mixed"] as any;
    expect(restoredLayout).toBeDefined();
    expect(restoredLayout.root).toMatchObject({
      type: "split",
      direction: "horizontal",
      first: { type: "leaf", leafId: "leaf-term" },
      second: { type: "leaf", leafId: "leaf-browser" },
      ratio: 0.6,
    });
    expect(restoredLayout.contentsByLeafId).toBeDefined();
    expect(restoredLayout.contentsByLeafId["leaf-term"]).toEqual({
      kind: "terminal",
      sessionId: "sess-term",
    });
    expect(restoredLayout.contentsByLeafId["leaf-browser"]).toMatchObject({
      kind: "browser",
      url: "http://localhost:5173/preview",
      title: "Vite App Preview",
      canGoBack: true,
      canGoForward: false,
    });
    expect(restoredLayout.contentsByLeafId["leaf-browser"].browserId).toMatch(/^(browser-preview-1|restored-browser:.*)$/);

    // Verify terminal session ownership and orphan session cleanup
    expect(restored.sessions["sess-term"]).toMatchObject({
      id: "sess-term",
      cwd: "/workspace/main/services/api",
      worktreePath: "/workspace/main",
      backendSessionId: "backend-term",
      lifecycle: "working",
    });
    expect(restored.sessions).not.toHaveProperty("sess-orphan");
  });

  it("persists decimal-string daemonEpoch and lastOutputSequence separately from local/backend IDs", () => {
    const state = workspaceState();
    state.sessions["sess-1"] = {
      ...state.sessions["sess-1"],
      daemonEpoch: "1710000000000",
      lastOutputSequence: "9007199254740997",
    };
    state.sessions["sess-2"] = {
      ...state.sessions["sess-2"],
      daemonEpoch: "1710000000000",
      lastOutputSequence: "0",
    };

    const serialized = serializeWorkspaceState("default", "/workspace/main", state);
    const sess1 = serialized.workspaces.default.terminalSessions["sess-1"];
    const sess2 = serialized.workspaces.default.terminalSessions["sess-2"];

    expect(sess1.daemonEpoch).toBe("1710000000000");
    expect(sess1.lastOutputSequence).toBe("9007199254740997");
    expect(sess1.localSessionId).toBe("sess-1");
    expect(sess1.backendSessionId).toBe("backend-1");

    expect(sess2.daemonEpoch).toBe("1710000000000");
    expect(sess2.lastOutputSequence).toBe("0");
  });

  it("reconciles only when both daemon epoch and backendSessionId match current daemon ListSessions result", () => {
    const state = workspaceState();
    state.sessions["sess-1"] = {
      ...state.sessions["sess-1"],
      daemonEpoch: "epoch-100",
      lastOutputSequence: "1050",
    };
    state.sessions["sess-2"] = {
      ...state.sessions["sess-2"],
      daemonEpoch: "epoch-100",
      lastOutputSequence: "200",
    };
    state.sessions["sess-3"] = {
      ...state.sessions["sess-3"],
      daemonEpoch: "epoch-100",
      lastOutputSequence: "300",
    };

    const serialized = serializeWorkspaceState("default", "/workspace/main", state);

    // Live daemon has epoch-100 and live sessions backend-1, backend-2 (backend-3 is missing from live)
    const liveSessions = [
      { sessionId: "backend-1", daemonEpoch: "epoch-100" },
      { sessionId: "backend-2", daemonEpoch: "epoch-100" },
    ];

    const restored = deserializeWorkspaceState("default", serialized, liveSessions);
    expect(restored).not.toBeNull();
    if (!restored) return;

    // sess-1: matching epoch + live backend ID -> preserved
    expect(restored.sessions["sess-1"]).toMatchObject({
      id: "sess-1",
      backendSessionId: "backend-1",
      lifecycle: "working",
      daemonEpoch: "epoch-100",
      lastOutputSequence: "1050",
    });

    // sess-2: matching epoch + live backend ID -> preserved
    expect(restored.sessions["sess-2"]).toMatchObject({
      id: "sess-2",
      backendSessionId: "backend-2",
      lifecycle: "working",
      daemonEpoch: "epoch-100",
      lastOutputSequence: "200",
    });

    // sess-3: missing backend ID in live list -> marked exited/lost without respawn
    expect(restored.sessions["sess-3"]).toMatchObject({
      id: "sess-3",
      backendSessionId: "backend-3",
      lifecycle: "working",
      daemonEpoch: "epoch-100",
      lastOutputSequence: "300",
    });
    // Pane tree structure & mappings for sess-3 still preserved in layout
    expect(restored.layout.layoutsByTabId["tab-1"].sessionIdsByLeafId["leaf-2"]).toBe("sess-3");
  });

  it("marks sessions exited/lost on daemon epoch change without auto-respawn", () => {
    const state = workspaceState();
    state.sessions["sess-1"] = {
      ...state.sessions["sess-1"],
      daemonEpoch: "epoch-OLD",
      lastOutputSequence: "500",
      incarnation: "old-pty",
    };

    const serialized = serializeWorkspaceState("default", "/workspace/main", state);

    // Live daemon restarted with epoch-NEW, even though backend-1 ID appears in live list
    const liveSessions = [
      {
        sessionId: "backend-1",
        daemonEpoch: "epoch-OLD",
        incarnation: "old-pty",
        running: false,
        affirmativeExit: true,
        recoveryAuthority: {
          status: "affirmative_exit",
          incarnation: "old-pty",
          daemonEpoch: "epoch-OLD",
        },
      },
    ];

    const restored = deserializeWorkspaceState("default", serialized, liveSessions);
    expect(restored).not.toBeNull();
    if (!restored) return;

    // On epoch mismatch, session must be marked exited/lost without auto-respawn
    expect(restored.sessions["sess-1"]).toMatchObject({
      id: "sess-1",
      backendSessionId: null,
      lifecycle: "exited",
      daemonEpoch: null,
      lastOutputSequence: null,
    });
    expect(restored.layout.layoutsByTabId["tab-1"].sessionIdsByLeafId["leaf-1"]).toBe("sess-1");
  });

  it("persists and restores activityBySessionId for active referenced tabs and drops orphan session activity", () => {
    const state = workspaceState();
    state.activityBySessionId = {
      "sess-1": {
        state: "working",
        title: "omo: refactoring session persistence",
        isAgent: true,
        agentType: "omo",
        source: "title",
      },
      "sess-2": {
        state: "done",
        title: "claude: done testing",
        isAgent: true,
        agentType: "claude",
        source: "screen",
      },
      "sess-orphan": {
        state: "waiting",
        title: "orphan: waiting",
        isAgent: true,
        agentType: "codex",
      },
    };

    const serialized = serializeWorkspaceState("default", "/workspace/main", state);
    const workspace = serialized.workspaces["default"];

    // 1. Serialization includes referenced sessions and excludes orphan
    expect(workspace.activityBySessionId).toBeDefined();
    expect(workspace.activityBySessionId?.["sess-1"]).toEqual({
      state: "working",
      title: "omo: refactoring session persistence",
      isAgent: true,
      agentType: "omo",
      source: "title",
    });
    expect(workspace.activityBySessionId?.["sess-2"]).toEqual({
      state: "done",
      title: "claude: done testing",
      isAgent: true,
      agentType: "claude",
      source: "screen",
    });
    expect(workspace.activityBySessionId?.["sess-orphan"]).toBeUndefined();

    // 2. Deserialization restores activityBySessionId cleanly
    const restored = deserializeWorkspaceState("default", serialized, [
      { sessionId: "backend-1" },
      { sessionId: "backend-2" },
    ]);
    expect(restored).not.toBeNull();
    if (!restored) return;

    expect(restored.activityBySessionId).toEqual({
      "sess-1": {
        // `sess-1` is live and running in the daemon, so working activity is preserved.
        state: "working",
        title: "omo: refactoring session persistence",
        isAgent: true,
        agentType: "omo",
        source: "title",
        seen: true,
      },
      "sess-2": {
        state: "done",
        title: "claude: done testing",
        isAgent: true,
        agentType: "claude",
        source: "screen",
        seen: true,
      },
    });

    // 3. Backward compatibility: older session without activityBySessionId deserializes with empty object
    const legacySerialized = {
      ...serialized,
      workspaces: {
        default: {
          ...workspace,
          activityBySessionId: undefined,
        },
      },
    };
    const legacyRestored = deserializeWorkspaceState("default", legacySerialized as any);
    expect(legacyRestored?.activityBySessionId).toEqual({});
  });

  it("preserves live working and waiting claims for surviving daemon sessions, but drops working claim for dead sessions", () => {
    const state = workspaceState();
    state.sessions["sess-3"] = { ...state.sessions["sess-3"], incarnation: "sess-3-pty", daemonEpoch: "epoch-3" };
    state.activityBySessionId = {
      "sess-1": {
        state: "working",
        title: "OmO - orca-lite",
        isAgent: true,
        agentType: "omo",
        source: "screen",
      },
      "sess-2": {
        state: "waiting",
        title: "codex: needs input",
        isAgent: true,
        agentType: "codex",
        source: "screen",
      },
      "sess-3": {
        state: "working",
        title: "dead agent",
        isAgent: true,
        agentType: "claude",
        source: "screen",
      },
    };

    const serialized = serializeWorkspaceState("default", "/workspace/main", state);
    // backend-1 (sess-1) and backend-2 (sess-2) are live, while backend-3 (sess-3) has an affirmative exit
    const liveSessions = [
      { sessionId: "backend-1", running: true },
      { sessionId: "backend-2", running: true },
      {
        sessionId: "backend-3",
        daemonEpoch: "epoch-3",
        running: false,
        incarnation: "sess-3-pty",
        affirmativeExit: true,
        recoveryAuthority: { status: "affirmative_exit", incarnation: "sess-3-pty", daemonEpoch: "epoch-3" },
      },
    ];
    const restored = deserializeWorkspaceState("default", serialized, liveSessions as any);
    expect(restored).not.toBeNull();
    if (!restored) return;

    // The daemon keeps PTY sessions alive across a GUI restart, so an agent that was working
    // or waiting still is.
    expect(restored.activityBySessionId?.["sess-1"]?.state).toBe("working");
    expect(restored.activityBySessionId?.["sess-2"]?.state).toBe("waiting");
    // sess-3 affirmatively exited in the daemon, so its in-flight working claim settles to done.
    expect(restored.activityBySessionId?.["sess-3"]?.state).toBe("done");

    expect(restored.sessions["sess-1"].lifecycle).toBe("working");
    expect(restored.sessions["sess-3"].lifecycle).toBe("exited");
    expect(restored.activityBySessionId?.["sess-1"]?.agentType).toBe("omo");
    expect(restored.activityBySessionId?.["sess-1"]?.isAgent).toBe(true);
    expect(restored.activityBySessionId?.["sess-1"]?.seen).toBe(true);
    expect(restored.activityBySessionId?.["sess-2"]?.seen).toBe(true);
    expect(restored.activityBySessionId?.["sess-3"]?.seen).toBe(true);
  });

  it("marks session exited and settles working activity to done when daemon reports running: false", () => {
    const state = workspaceState();
    state.sessions["sess-1"] = { ...state.sessions["sess-1"], incarnation: "inc-1", daemonEpoch: "epoch-1" };
    state.activityBySessionId = {
      "sess-1": {
        state: "working",
        title: "exited process agent",
        isAgent: true,
        agentType: "omo",
        source: "screen",
      },
    };

    const serialized = serializeWorkspaceState("default", "/workspace/main", state);
    // backend-1 is in the daemon table, but its PTY process exited while GUI was closed
    const liveSessions = [
      {
        sessionId: "backend-1",
        daemonEpoch: "epoch-1",
        running: false,
        incarnation: "inc-1",
        affirmativeExit: true,
        recoveryAuthority: { status: "affirmative_exit", incarnation: "inc-1", daemonEpoch: "epoch-1" },
      },
    ];
    const restored = deserializeWorkspaceState("default", serialized, liveSessions as any);
    expect(restored).not.toBeNull();
    if (!restored) return;

    expect(restored.sessions["sess-1"].lifecycle).toBe("exited");
    expect(restored.sessions["sess-1"].backendSessionId).toBeNull();
    expect(restored.activityBySessionId?.["sess-1"]?.state).toBe("done");
  });

  it("preserves backend identity and working activity when session is missing from partial inventory under INV-1", () => {
    const state = workspaceState();
    state.activityBySessionId = {
      "sess-1": {
        state: "working",
        title: "surviving session",
        isAgent: true,
        agentType: "omo",
        source: "screen",
      },
      "sess-3": {
        state: "working",
        title: "unconfirmed missing session",
        isAgent: true,
        agentType: "claude",
        source: "screen",
      },
    };

    const serialized = serializeWorkspaceState("default", "/workspace/main", state);
    // backend-3 is absent from partial inventory query (INV-1)
    const restored = deserializeWorkspaceState("default", serialized, [
      { sessionId: "backend-1", running: true },
    ]);
    expect(restored).not.toBeNull();
    if (!restored) return;

    // Under INV-1, unconfirmed absence retains backendSessionId and activity
    expect(restored.sessions["sess-3"].backendSessionId).toBe("backend-3");
    expect(restored.sessions["sess-3"].lifecycle).toBe("working");
    expect(restored.activityBySessionId?.["sess-3"]?.state).toBe("working");
  });

  it("does not adopt or kill conflicting incarnation and retains identity for recovery under INV-3", () => {
    const state = workspaceState();
    state.sessions["sess-1"].incarnation = "incarnation-alpha";

    const serialized = serializeWorkspaceState("default", "/workspace/main", state);
    // Live session in daemon has different incarnation "incarnation-beta"
    const restored = deserializeWorkspaceState("default", serialized, [
      { sessionId: "backend-1", running: true, incarnation: "incarnation-beta" },
    ]);
    expect(restored).not.toBeNull();
    if (!restored) return;

    // Conflicting incarnation must not be adopted or killed; retains persisted identity for recovery
    expect(restored.sessions["sess-1"].backendSessionId).toBe("backend-1");
    expect(restored.sessions["sess-1"].lifecycle).toBe("working");
  });

  it("preserves paired proxy identity and activity regardless of local inventory under INV-4", () => {
    const base = workspaceState();
    const state: WorkspaceState = {
      ...base,
      workspaceId: "paired-host-ws",
      worktrees: [],
      layout: {
        ...base.layout,
        layoutsByTabId: {
          "tab-1": {
            activeLeafId: "leaf-1",
            expandedLeafId: null,
            root: { type: "leaf", leafId: "leaf-1" },
            sessionIdsByLeafId: { "leaf-1": "paired-pane" },
          },
        },
      },
      sessions: {
        "paired-pane": {
          id: "paired-pane",
          cwd: "/remote",
          workspaceId: "paired-host-ws",
          worktree: null,
          backendSessionId: "proxy-actor-1",
          lifecycle: "working",
        },
      },
      activityBySessionId: {
        "paired-pane": {
          state: "working",
          title: "remote paired agent",
          isAgent: true,
        },
      },
    };

    const serialized = serializeWorkspaceState("paired-host-ws", "/remote", state);
    const restored = deserializeWorkspaceState("paired-host-ws", serialized, []);
    expect(restored).not.toBeNull();
    if (!restored) return;

    expect(restored.sessions["paired-pane"].backendSessionId).toBe("proxy-actor-1");
    expect(restored.sessions["paired-pane"].lifecycle).toBe("working");
  });

  it("restores activities with seen: true so startup does not trigger attention frames on any pane", () => {
    const state = workspaceState();
    state.activityBySessionId = {
      "sess-1": {
        state: "working",
        title: "in-flight agent",
        isAgent: true,
        agentType: "omo",
        seen: false,
      },
      "sess-2": {
        state: "waiting",
        title: "waiting agent",
        isAgent: true,
        agentType: "claude",
        seen: false,
      },
    };

    const serialized = serializeWorkspaceState("default", "/workspace/main", state);
    const restored = deserializeWorkspaceState("default", serialized, [
      { sessionId: "backend-1" },
      { sessionId: "backend-2" },
    ]);

    expect(restored).not.toBeNull();
    for (const activity of Object.values(restored?.activityBySessionId ?? {})) {
      expect(activity.seen).toBe(true);
    }
  });

  it("persists and restores agentType and agentSessionId across serialization and deserialization", () => {
    const state = workspaceState();
    state.sessions["sess-1"] = {
      ...state.sessions["sess-1"],
      agentType: "omo",
      agentSessionId: "omo-sess-agent-generated-1234",
    };
    state.sessions["sess-2"] = {
      ...state.sessions["sess-2"],
      agentType: "claude",
      agentSessionId: "c18f-uuid-agent-generated-5678",
    };

    const serialized = serializeWorkspaceState("default", "/workspace/main", state);
    const sess1 = serialized.workspaces.default.terminalSessions["sess-1"];
    const sess2 = serialized.workspaces.default.terminalSessions["sess-2"];

    expect(sess1.agentType).toBe("omo");
    expect(sess1.agentSessionId).toBe("omo-sess-agent-generated-1234");
    expect(sess2.agentType).toBe("claude");
    expect(sess2.agentSessionId).toBe("c18f-uuid-agent-generated-5678");

    const restored = deserializeWorkspaceState("default", serialized, [
      { sessionId: "backend-1" },
      { sessionId: "backend-2" },
    ]);
    expect(restored).not.toBeNull();
    if (!restored) return;

    expect(restored.sessions["sess-1"].agentType).toBe("omo");
    expect(restored.sessions["sess-1"].agentSessionId).toBe("omo-sess-agent-generated-1234");
    expect(restored.sessions["sess-2"].agentType).toBe("claude");
    expect(restored.sessions["sess-2"].agentSessionId).toBe("c18f-uuid-agent-generated-5678");
  });

  it("preserves agentType and agentSessionId when daemon epoch mismatch marks session exited and nulls backendSessionId", () => {
    const state = workspaceState();
    state.sessions["sess-1"] = {
      ...state.sessions["sess-1"],
      daemonEpoch: "epoch-OLD",
      lastOutputSequence: "500",
      incarnation: "old-agent-pty",
      agentType: "claude",
      agentSessionId: "claude-session-uuid-9999",
    };

    const serialized = serializeWorkspaceState("default", "/workspace/main", state);

    // Live daemon has a new epoch, causing an epoch mismatch for backend-1
    const liveSessions = [
      {
        sessionId: "backend-1",
        daemonEpoch: "epoch-OLD",
        incarnation: "old-agent-pty",
        running: false,
        affirmativeExit: true,
        recoveryAuthority: {
          status: "affirmative_exit",
          incarnation: "old-agent-pty",
          daemonEpoch: "epoch-OLD",
        },
      },
    ];

    const restored = deserializeWorkspaceState("default", serialized, liveSessions);
    expect(restored).not.toBeNull();
    if (!restored) return;

    // Backend session is nulled and lifecycle is exited because PTY is dead
    expect(restored.sessions["sess-1"].backendSessionId).toBeNull();
    expect(restored.sessions["sess-1"].lifecycle).toBe("exited");
    expect(restored.sessions["sess-1"].daemonEpoch).toBeNull();

    // But agentType and agentSessionId MUST survive so the agent conversation can be resumed
    expect(restored.sessions["sess-1"].agentType).toBe("claude");
    expect(restored.sessions["sess-1"].agentSessionId).toBe("claude-session-uuid-9999");
    expect(restored.sessions["sess-1"].providerSession).toEqual({
      key: "session_id",
      id: "claude-session-uuid-9999",
    });
  });

  it("loads legacy save files without agent fields without throwing and sets agentType/agentSessionId to null", () => {
    const legacySerialized = {
      version: 2,
      timestamp: Date.now(),
      activeWorkspaceId: "default",
      workspaces: {
        default: {
          workspaceId: "default",
          repoRoot: "/workspace/main",
          worktrees: [
            { path: "/workspace/main", branch: "main", head: "111", isMain: true, isLocked: false },
          ],
          activeWorktreePath: "/workspace/main",
          layout: {
            splitMode: "none" as const,
            primaryTabId: "tab-1",
            secondaryTabId: null,
            activeTabId: "tab-1",
            tabs: [
              {
                id: "tab-1",
                kind: "terminal" as const,
                label: "terminal",
                terminal: {
                  primarySessionId: "sess-1",
                  paneTree: { type: "leaf" as const, leafId: "leaf-1" },
                  sessionIdsByLeafId: { "leaf-1": "sess-1" },
                  activeLeafId: "leaf-1",
                  expandedLeafId: null,
                },
              },
            ],
          },
          terminalSessions: {
            "sess-1": {
              localSessionId: "sess-1",
              backendSessionId: "backend-1",
              cwd: "/workspace/main",
              worktreePath: "/workspace/main",
              createdAt: Date.now(),
              // Note: no agentType or agentSessionId present
            },
          },
        },
      },
    };

    const restored = deserializeWorkspaceState("default", legacySerialized as any, ["backend-1"]);
    expect(restored).not.toBeNull();
    if (!restored) return;

    expect(restored.sessions["sess-1"]).toBeDefined();
    expect(restored.sessions["sess-1"].agentType).toBeNull();
    expect(restored.sessions["sess-1"].agentSessionId).toBeNull();
  });

  it("keeps live backend identity, pane leaf ownership, agent metadata, CWD, and output sequence across warm disk restore", () => {
    // Given: a persisted workspace state containing live daemon PTYs with backendSessionId, daemonEpoch,
    // lastOutputSequence, CWD, agent metadata, and tab/leaf ownership in layoutsByTabId.
    const state = workspaceState();
    state.sessions["sess-1"] = {
      ...state.sessions["sess-1"],
      daemonEpoch: "1700000000",
      lastOutputSequence: "450",
      agentType: "claude",
      agentSessionId: "claude-session-uuid-1234",
    };
    state.sessions["sess-3"] = {
      ...state.sessions["sess-3"],
      daemonEpoch: "1700000000",
      lastOutputSequence: "820",
      agentType: "omo",
      agentSessionId: "omo-session-uuid-5678",
    };

    const serialized = serializeWorkspaceState("default", "/workspace/main", state);
    const liveSessions = [
      { sessionId: "backend-1", daemonEpoch: "1700000000" },
      { sessionId: "backend-3", daemonEpoch: "1700000000" },
    ];

    // When: deserializing with live backend sessions matching the current daemon epoch
    const restored = deserializeWorkspaceState("default", serialized, liveSessions);

    // Then: live backend identity, local session id, CWD, leaf ownership, agent metadata, and sequence are preserved
    expect(restored).not.toBeNull();
    if (!restored) return;

    expect(restored.sessions["sess-1"]).toMatchObject({
      id: "sess-1",
      backendSessionId: "backend-1",
      lifecycle: "working",
      cwd: "/workspace/main/packages/api",
      worktreePath: "/workspace/main",
      daemonEpoch: "1700000000",
      lastOutputSequence: "450",
      agentType: "claude",
      agentSessionId: "claude-session-uuid-1234",
    });

    expect(restored.sessions["sess-3"]).toMatchObject({
      id: "sess-3",
      backendSessionId: "backend-3",
      lifecycle: "working",
      cwd: "/workspace/main/packages/web",
      worktreePath: "/workspace/main",
      daemonEpoch: "1700000000",
      lastOutputSequence: "820",
      agentType: "omo",
      agentSessionId: "omo-session-uuid-5678",
    });

    // Under INV-1, sess-2 was not in liveSessions, so its backendSessionId and lifecycle are retained as unconfirmed
    expect(restored.sessions["sess-2"].backendSessionId).toBe("backend-2");
    expect(restored.sessions["sess-2"].lifecycle).toBe("working");

    // Layout tab and leaf ownership are preserved
    const tab1Layout = restored.layout.layoutsByTabId["tab-1"];
    expect(tab1Layout).toBeDefined();
    expect(tab1Layout.sessionIdsByLeafId).toEqual({
      "leaf-1": "sess-1",
      "leaf-2": "sess-3",
    });
    expect(tab1Layout.activeLeafId).toBe("leaf-2");
    expect(tab1Layout.expandedLeafId).toBe("leaf-2");
  });

  it("persists providerSession and never serializes transient reconnect locks or in-flight state", () => {
    const state = workspaceState();
    state.sessions["sess-1"] = {
      ...state.sessions["sess-1"],
      agentType: "claude",
      agentSessionId: "c18f-uuid-456",
      providerSession: { key: "session_id", id: "c18f-uuid-456" },
      reconnectLifecycle: "spawning",
      reconnectError: { code: "SOME_ERROR", message: "temporary error" },
      reconnectRequestId: "transient-request-id",
    };

    const serialized = serializeWorkspaceState("default", "/workspace/main", state);
    const persistedSession = serialized.workspaces["default"]?.terminalSessions["sess-1"];
    expect(persistedSession).toBeDefined();
    expect(persistedSession?.providerSession).toEqual({ key: "session_id", id: "c18f-uuid-456" });
    expect(persistedSession?.agentType).toBe("claude");
    expect(persistedSession?.agentSessionId).toBe("c18f-uuid-456");

    // Serialization must NOT contain transient reconnect locks, request IDs, or errors
    const rawJson = JSON.stringify(serialized);
    expect(rawJson).not.toContain("reconnectLifecycle");
    expect(rawJson).not.toContain("reconnectError");
    expect(rawJson).not.toContain("spawning");
    expect(rawJson).not.toContain("clientRequestId");
    expect(rawJson).not.toContain("reconnectRequestId");

    // Deserialization on cold loss initializes transient reconnect state to idle and null error
    const restored = deserializeWorkspaceState("default", serialized, []);
    expect(restored).not.toBeNull();
    const restoredSession = restored?.sessions["sess-1"];
    expect(restoredSession?.providerSession).toEqual({ key: "session_id", id: "c18f-uuid-456" });
    expect(restoredSession?.reconnectLifecycle).toBe("idle");
    expect(restoredSession?.reconnectError).toBeNull();
    expect(restoredSession?.reconnectRequestId).toBeNull();
    expect(restoredSession?.lifecycle).toBe("working");
    expect(restoredSession?.backendSessionId).toBe("backend-1");
  });

  it("retains identity and lifecycle when descriptor is nonrunning standby with same incarnation but lacking affirmative authority", () => {
    const state = workspaceState();
    state.sessions["sess-1"] = {
      ...state.sessions["sess-1"],
      incarnation: "inc-standby-1",
      daemonEpoch: "1700000000",
      lifecycle: "working",
    };
    const serialized = serializeWorkspaceState("default", "/workspace/main", state);
    // sess-1 is reported running=false with same incarnation, but without affirmative_exit authority
    const liveSessions = [
      {
        sessionId: "backend-1",
        daemonEpoch: "1700000000",
        incarnation: "inc-standby-1",
        running: false,
        recoveryAuthority: {
          status: "unconfirmed",
          incarnation: "inc-standby-1",
          daemonEpoch: "1700000000",
        },
      },
    ];
    const restored = deserializeWorkspaceState("default", serialized, liveSessions);
    expect(restored).not.toBeNull();
    // Under INV-1 and normative recovery contract, nonrunning standby must NOT be marked exited
    expect(restored!.sessions["sess-1"].lifecycle).toBe("working");
    expect(restored!.sessions["sess-1"].backendSessionId).toBe("backend-1");
  });

  it("falls back to activityBySessionId agentType during serialization and deserialization when session.agentType is unset", () => {
    const state = workspaceState();
    // sess-1 has no agentType on session, but has agent activity in activityBySessionId
    state.sessions["sess-1"] = {
      ...state.sessions["sess-1"],
      agentType: undefined,
      agentSessionId: null,
      providerSession: { key: "session_id", id: "omo-sess-123" },
    };
    state.activityBySessionId = {
      "sess-1": {
        state: "working",
        title: "OmO working",
        isAgent: true,
        agentType: "omo",
        source: "screen",
      },
    };

    const serialized = serializeWorkspaceState("default", "/workspace/main", state);
    const persistedSession = serialized.workspaces["default"]?.terminalSessions["sess-1"];
    expect(persistedSession?.agentType).toBe("omo");

    // Clear sess.agentType in serialized JSON to simulate older/missing session agentType with activity fallback
    if (persistedSession) {
      persistedSession.agentType = null;
    }

    const restored = deserializeWorkspaceState("default", serialized, []);
    expect(restored).not.toBeNull();
    expect(restored?.sessions["sess-1"]?.agentType).toBe("omo");
  });

  describe("migrateLegacyAgentType", () => {
    it("migrates legacy gemini agent type to antigravity and preserves other inputs", () => {
      expect(migrateLegacyAgentType("gemini")).toBe("antigravity");
      expect(migrateLegacyAgentType(" Gemini ")).toBe("antigravity");
      expect(migrateLegacyAgentType("claude")).toBe("claude");
      expect(migrateLegacyAgentType(null)).toBeNull();
      expect(migrateLegacyAgentType(undefined)).toBeUndefined();
    });
  });

  it("migrates legacy gemini agentType to antigravity and generates providerSession during restore", () => {
    const legacySerialized = {
      version: 2,
      timestamp: Date.now(),
      activeWorkspaceId: "default",
      workspaces: {
        default: {
          workspaceId: "default",
          repoRoot: "/workspace/main",
          worktrees: [
            { path: "/workspace/main", branch: "main", head: "111", isMain: true, isLocked: false },
          ],
          activeWorktreePath: "/workspace/main",
          layout: {
            splitMode: "none" as const,
            primaryTabId: "tab-1",
            secondaryTabId: null,
            activeTabId: "tab-1",
            tabs: [
              {
                id: "tab-1",
                kind: "terminal" as const,
                label: "terminal",
                terminal: {
                  primarySessionId: "sess-1",
                  paneTree: { type: "leaf" as const, leafId: "leaf-1" },
                  sessionIdsByLeafId: { "leaf-1": "sess-1" },
                  activeLeafId: "leaf-1",
                  expandedLeafId: null,
                },
              },
            ],
          },
          terminalSessions: {
            "sess-1": {
              localSessionId: "sess-1",
              backendSessionId: "backend-1",
              cwd: "/workspace/main",
              worktreePath: "/workspace/main",
              createdAt: Date.now(),
              agentType: "gemini",
              agentSessionId: "c562c206-80a7-4235-9ecf-8d13984183cd",
              // No providerSession
            },
          },
        },
      },
    };

    const restored = deserializeWorkspaceState("default", legacySerialized as any, []);
    expect(restored).not.toBeNull();
    if (!restored) return;

    expect(restored.sessions["sess-1"]).toBeDefined();
    expect(restored.sessions["sess-1"].agentType).toBe("antigravity");
    expect(restored.sessions["sess-1"].agentSessionId).toBe("c562c206-80a7-4235-9ecf-8d13984183cd");
    expect(restored.sessions["sess-1"].providerSession).toEqual({
      key: "session_id",
      id: "c562c206-80a7-4235-9ecf-8d13984183cd",
    });
  });

  it("migrates restored activityBySessionId agentType from gemini to antigravity while leaving non-legacy untouched", () => {
    const legacySerialized = {
      version: 2,
      timestamp: Date.now(),
      activeWorkspaceId: "default",
      workspaces: {
        default: {
          workspaceId: "default",
          repoRoot: "/workspace/main",
          worktrees: [
            { path: "/workspace/main", branch: "main", head: "111", isMain: true, isLocked: false },
          ],
          activeWorktreePath: "/workspace/main",
          layout: {
            splitMode: "none" as const,
            primaryTabId: "tab-1",
            secondaryTabId: null,
            activeTabId: "tab-1",
            tabs: [
              {
                id: "tab-1",
                kind: "terminal" as const,
                label: "terminal",
                terminal: {
                  primarySessionId: "sess-1",
                  paneTree: {
                    type: "split" as const,
                    direction: "horizontal" as const,
                    first: { type: "leaf" as const, leafId: "leaf-1" },
                    second: { type: "leaf" as const, leafId: "leaf-2" },
                    ratio: 0.5,
                  },
                  sessionIdsByLeafId: { "leaf-1": "sess-1", "leaf-2": "sess-2" },
                  activeLeafId: "leaf-1",
                  expandedLeafId: null,
                },
              },
            ],
          },
          terminalSessions: {
            "sess-1": {
              localSessionId: "sess-1",
              backendSessionId: "backend-1",
              cwd: "/workspace/main",
              worktreePath: "/workspace/main",
              createdAt: Date.now(),
              agentType: "gemini",
              agentSessionId: "gemini-sess-1",
            },
            "sess-2": {
              localSessionId: "sess-2",
              backendSessionId: "backend-2",
              cwd: "/workspace/main",
              worktreePath: "/workspace/main",
              createdAt: Date.now(),
              agentType: "claude",
              agentSessionId: "claude-sess-2",
            },
          },
          activityBySessionId: {
            "sess-1": {
              state: "done" as const,
              title: "Gemini finished",
              isAgent: true,
              agentType: "gemini",
            },
            "sess-2": {
              state: "done" as const,
              title: "Claude finished",
              isAgent: true,
              agentType: "claude",
            },
          },
        },
      },
    };

    const restored = deserializeWorkspaceState("default", legacySerialized as any, []);
    expect(restored).not.toBeNull();
    if (!restored) return;

    expect(restored.activityBySessionId?.["sess-1"]).toEqual({
      state: "done",
      title: "Gemini finished",
      isAgent: true,
      agentType: "antigravity",
      seen: true,
    });
    expect(restored.activityBySessionId?.["sess-2"]).toEqual({
      state: "done",
      title: "Claude finished",
      isAgent: true,
      agentType: "claude",
      seen: true,
    });
  });
});

describe("future session versions", () => {
  it("treats a session version newer than this build as unreadable and refuses to overwrite it", () => {
    const future = {
      ...serializeWorkspaceState("default", "/workspace/main", workspaceState()),
      version: WORKSPACE_SESSION_VERSION + 1,
    };
    const before = JSON.stringify(future);

    expect(deserializeWorkspaceState("default", future)).toBeNull();
    expect(() => serializeWorkspaceState("default", "/workspace/main", workspaceState(), future)).toThrow(
      /Refusing to overwrite/,
    );
    expect(JSON.stringify(future)).toBe(before);
  });
});

describe("persistedSessionFingerprint", () => {
  it("ignores the save-time stamps and changes with any persisted field", () => {
    const first = serializeWorkspaceState("default", "/workspace/main", workspaceState());
    const restamped = {
      ...first,
      timestamp: first.timestamp + 1_000,
      workspaces: {
        default: {
          ...first.workspaces.default,
          terminalSessions: Object.fromEntries(
            Object.entries(first.workspaces.default.terminalSessions).map(([id, session]) => [
              id,
              { ...session, createdAt: session.createdAt + 1_000 },
            ]),
          ),
        },
      },
    };
    expect(persistedSessionFingerprint(restamped)).toBe(persistedSessionFingerprint(first));

    const state = workspaceState();
    state.layout.tabs[1] = { ...state.layout.tabs[1], label: "renamed" };
    const relabelled = serializeWorkspaceState("default", "/workspace/main", state);
    expect(persistedSessionFingerprint(relabelled)).not.toBe(persistedSessionFingerprint(first));
  });

  it("stays stable across shallow withLayoutRecords wrappers and detects sharedContent or top-level changes", () => {
    const first = serializeWorkspaceState("default", "/workspace/main", workspaceState());
    const wrappedOnce = {
      ...first,
      timestamp: first.timestamp + 5_000,
      workspaces: {
        default: {
          ...first.workspaces.default,
          sharedContent: { ".": { revision: 2, ids: ["pane-1"] } },
        },
      },
    };
    const wrappedTwice = {
      ...wrappedOnce,
      timestamp: wrappedOnce.timestamp + 5_000,
      workspaces: {
        default: {
          ...first.workspaces.default,
          sharedContent: { ".": { revision: 2, ids: ["pane-1"] } },
        },
      },
    };
    expect(persistedSessionFingerprint(wrappedTwice)).toBe(persistedSessionFingerprint(wrappedOnce));

    const revisedShared = {
      ...wrappedOnce,
      workspaces: {
        default: {
          ...first.workspaces.default,
          sharedContent: { ".": { revision: 3, ids: ["pane-1"] } },
        },
      },
    };
    expect(persistedSessionFingerprint(revisedShared)).not.toBe(persistedSessionFingerprint(wrappedOnce));

    const changedActive = { ...wrappedOnce, activeWorkspaceId: "other" };
    expect(persistedSessionFingerprint(changedActive)).not.toBe(persistedSessionFingerprint(wrappedOnce));
  });
});

describe("sessionPersistenceKey", () => {
  function agentSessions(providerSessionId: string): WorkspaceState["sessions"] {
    const sessions = workspaceState().sessions;
    return {
      ...sessions,
      "sess-1": {
        ...sessions["sess-1"],
        agentType: "claude",
        providerSession: { key: "session_id", id: providerSessionId },
      },
    };
  }

  it("changes when an agent rotates its conversation id inside the same pane", () => {
    // `/new` keeps the pane, the backend session and the lifecycle; only the resume identity
    // moves. If that does not change the key, no save is scheduled and the restart resumes the
    // conversation the pane started with.
    expect(sessionPersistenceKey(agentSessions("claude-after-new"))).not.toBe(
      sessionPersistenceKey(agentSessions("claude-first")),
    );
  });

  it("is stable while nothing persistable changed", () => {
    expect(sessionPersistenceKey(agentSessions("claude-first"))).toBe(
      sessionPersistenceKey(agentSessions("claude-first")),
    );
  });

  it("still changes on backend rebinding and lifecycle transitions", () => {
    const base = agentSessions("claude-first");
    const rebound = { ...base, "sess-1": { ...base["sess-1"], backendSessionId: "backend-rebound" } };
    const exited = { ...base, "sess-1": { ...base["sess-1"], lifecycle: "exited" as const } };

    expect(sessionPersistenceKey(rebound)).not.toBe(sessionPersistenceKey(base));
    expect(sessionPersistenceKey(exited)).not.toBe(sessionPersistenceKey(base));
  });

  it("changes when providerSession launcher or transcriptPath changes on the same conversation", () => {
    const base = workspaceState().sessions;
    const withoutLauncher: WorkspaceState["sessions"] = {
      ...base,
      "sess-1": {
        ...base["sess-1"],
        agentType: "maho",
        providerSession: {
          key: "session_id",
          id: "01a29b8a-167e-7b31-9eb3-1950adfab473",
          transcriptPath: "/Users/indo/.omo/agent/sessions/--Users-indo--/2026-12-22T02-17-27-934Z_01a29b8a-167e-7b31-9eb3-1950adfab473.jsonl",
        },
      },
    };
    const withLauncher: WorkspaceState["sessions"] = {
      ...withoutLauncher,
      "sess-1": {
        ...withoutLauncher["sess-1"],
        providerSession: {
          ...withoutLauncher["sess-1"].providerSession!,
          launcher: "mhc",
        },
      },
    };
    const differentPath: WorkspaceState["sessions"] = {
      ...withLauncher,
      "sess-1": {
        ...withLauncher["sess-1"],
        providerSession: {
          ...withLauncher["sess-1"].providerSession!,
          transcriptPath: "/Users/indo/.omo/agent/sessions/--Users-indo--/other.jsonl",
        },
      },
    };

    expect(sessionPersistenceKey(withLauncher)).not.toBe(sessionPersistenceKey(withoutLauncher));
    expect(sessionPersistenceKey(differentPath)).not.toBe(sessionPersistenceKey(withLauncher));
  });
});

describe("standby maho sessions", () => {
  const failingTranscript =
    "/Users/indo/.omo/agent/sessions/--Users-indo--/2026-12-22T02-17-27-934Z_01a29b8a-167e-7b31-9eb3-1950adfab473.jsonl";

  it("resumes a persisted maho session that recorded no launcher with mhc", () => {
    const base = workspaceState();
    const state: WorkspaceState = {
      ...base,
      sessions: {
        ...base.sessions,
        "sess-1": {
          ...base.sessions["sess-1"],
          cwd: "/Users/indo",
          backendSessionId: "standby:sess-1",
          lifecycle: "exited",
          processState: "standby",
          agentType: "maho",
          agentSessionId: null,
          providerSession: {
            key: "session_id",
            id: "01a29b8a-167e-7b31-9eb3-1950adfab473",
            transcriptPath: failingTranscript,
          },
        },
      },
    };
    const saved = serializeWorkspaceState("indo", "/Users/indo", state);
    const restored = deserializeWorkspaceState("indo", saved, []);
    const restoredSession = restored?.sessions["sess-1"];
    expect(restoredSession?.agentType).toBe("maho");
    expect(restoredSession?.providerSession).toEqual({
      key: "session_id",
      id: "01a29b8a-167e-7b31-9eb3-1950adfab473",
      transcriptPath: failingTranscript,
    });
    expect(
      buildResumeArgv({
        agentType: restoredSession!.agentType!,
        providerSession: restoredSession!.providerSession!,
      }),
    ).toEqual(["mhc", "--session", "01a29b8a-167e-7b31-9eb3-1950adfab473"]);
  });
});

describe("host boot time as exit evidence for local sessions", () => {
  const BOOT_MS = 1_800_000_000_000;
  const PRE_BOOT = String(BOOT_MS - 60_000);
  const POST_BOOT = String(BOOT_MS + 60_000);

  function omoState(workspaceId: string, daemonEpoch: string | null | undefined): WorkspaceState {
    const state = workspaceState();
    state.sessions["sess-1"] = {
      ...state.sessions["sess-1"],
      workspaceId,
      daemonEpoch: daemonEpoch as string | null | undefined,
      incarnation: "life-1",
      lastOutputSequence: "45",
      agentType: "omo",
      agentSessionId: "omo-sess-123",
      providerSession: { key: "session_id", id: "omo-sess-123" },
    };
    return state;
  }

  function expectProcessAbsent(restored: WorkspaceState | null) {
    const session = restored!.sessions["sess-1"];
    expect(session).toMatchObject({
      backendSessionId: null,
      daemonEpoch: null,
      lastOutputSequence: null,
      lifecycle: "exited",
      processState: "standby",
      incarnation: null,
      agentType: "omo",
      agentSessionId: "omo-sess-123",
      providerSession: { key: "session_id", id: "omo-sess-123" },
    });
    expect(session.remoteConnectionState).toBeUndefined();
  }

  function expectRetained(restored: WorkspaceState | null, epoch: string | null) {
    expect(restored!.sessions["sess-1"]).toMatchObject({
      backendSessionId: "backend-1",
      daemonEpoch: epoch,
      remoteConnectionState: "reconnecting",
    });
  }

  it("treats a local session whose daemon started before boot as process-absent", () => {
    const saved = serializeWorkspaceState("default", "/workspace/main", omoState("default", PRE_BOOT));
    expectProcessAbsent(deserializeWorkspaceState("default", saved, [], { hostBootMs: BOOT_MS }));
    expect(deserializeWorkspaceState("default", saved, [], { hostBootMs: BOOT_MS })?.sessions["sess-1"].lastBackendSessionId).toBe("backend-1");
  });

  it("persists a real last backend id and never a standby id", () => {
    const state = omoState("default", PRE_BOOT);
    state.sessions["sess-1"] = {
      ...state.sessions["sess-1"],
      backendSessionId: null,
      lifecycle: "exited",
      lastBackendSessionId: "pty-real",
    };
    const saved = serializeWorkspaceState("default", "/workspace/main", state);
    expect(saved.workspaces.default.terminalSessions["sess-1"].lastBackendSessionId).toBe("pty-real");
    state.sessions["sess-1"] = { ...state.sessions["sess-1"], lastBackendSessionId: "standby:sess-1" };
    const dropped = serializeWorkspaceState("default", "/workspace/main", state);
    expect(dropped.workspaces.default.terminalSessions["sess-1"].lastBackendSessionId).toBeUndefined();
  });

  it("wins regardless of inventory shape (null and authoritative empty)", () => {
    const saved = serializeWorkspaceState("default", "/workspace/main", omoState("default", PRE_BOOT));
    expectProcessAbsent(deserializeWorkspaceState("default", saved, null, { hostBootMs: BOOT_MS }));
    expectProcessAbsent(deserializeWorkspaceState("default", saved, { complete: false, sessions: [] }, { hostBootMs: BOOT_MS }));
    expectProcessAbsent(deserializeWorkspaceState("default", saved, { authoritative: true, daemonEpoch: POST_BOOT, sessions: [] }, { hostBootMs: BOOT_MS }));
  });

  it("is unchanged when the boot time is unknown", () => {
    const saved = serializeWorkspaceState("default", "/workspace/main", omoState("default", PRE_BOOT));
    const baseline = deserializeWorkspaceState("default", saved, null);
    expectRetained(baseline, PRE_BOOT);
    expect(deserializeWorkspaceState("default", saved, null, { hostBootMs: null })).toEqual(baseline);
    expect(deserializeWorkspaceState("default", saved, null, { hostBootMs: Number.NaN })).toEqual(baseline);
    expect(deserializeWorkspaceState("default", saved, null, {})).toEqual(baseline);
  });

  it("is unchanged when the daemon epoch is at or after boot", () => {
    for (const epoch of [POST_BOOT, String(BOOT_MS)]) {
      const saved = serializeWorkspaceState("default", "/workspace/main", omoState("default", epoch));
      const restored = deserializeWorkspaceState("default", saved, null, { hostBootMs: BOOT_MS });
      expectRetained(restored, epoch);
      expect(restored).toEqual(deserializeWorkspaceState("default", saved, null));
    }
  });

  it("is unchanged when the daemon epoch is missing or non-numeric", () => {
    for (const epoch of [undefined, "not-a-number", "12abc"]) {
      const saved = serializeWorkspaceState("default", "/workspace/main", omoState("default", epoch));
      const restored = deserializeWorkspaceState("default", saved, null, { hostBootMs: BOOT_MS });
      expect(restored!.sessions["sess-1"]).toMatchObject({ backendSessionId: "backend-1", remoteConnectionState: "reconnecting" });
      expect(restored).toEqual(deserializeWorkspaceState("default", saved, null));
    }
  });

  it("does not apply to ssh workspaces", () => {
    const workspaceId = "ssh:host-a:/workspace/main";
    const saved = serializeWorkspaceState(workspaceId, "/workspace/main", omoState(workspaceId, PRE_BOOT));
    const restored = deserializeWorkspaceState(workspaceId, saved, [], { hostBootMs: BOOT_MS });
    expectRetained(restored, PRE_BOOT);
    expect(restored).toEqual(deserializeWorkspaceState(workspaceId, saved, []));
  });

  it("does not apply to paired daemon workspaces", () => {
    const workspaceId = `daemon:${"a".repeat(64)}`;
    const project = { target: { kind: "pairedDaemon" as const, hostId: "host-a" }, remoteWorkspaceId: "remote-root" };
    const saved = serializeWorkspaceState(workspaceId, "/workspace/main", omoState(workspaceId, PRE_BOOT), null, project);
    const restored = deserializeWorkspaceState(workspaceId, saved, [], { hostBootMs: BOOT_MS });
    expectRetained(restored, PRE_BOOT);
    expect(restored).toEqual(deserializeWorkspaceState(workspaceId, saved, []));
  });
});

describe("a saved pane the daemon replaced", () => {
  const persisted = {
    version: 2, timestamp: 1, activeWorkspaceId: "ws",
    workspaces: { ws: {
      workspaceId: "ws", repoRoot: "/repo", worktrees: [], activeWorktreePath: "/repo",
      layout: { splitMode: "none", primaryTabId: "tab", secondaryTabId: null, activeTabId: "tab",
        tabs: [{ id: "tab", sessionId: "pane", label: "shell", kind: "terminal" }] },
      terminalSessions: { pane: { localSessionId: "pane", backendSessionId: "old-id", worktreePath: "/repo",
        cwd: "/repo", createdAt: 1, daemonEpoch: "100", incarnation: "inc-old" } },
    } },
  } as unknown as Parameters<typeof deserializeWorkspaceState>[1];

  it("restores a desktop started after the recovery onto the current session, across a reboot", () => {
    const restored = deserializeWorkspaceState("ws", persisted, [{ sessionId: "new-id", daemonEpoch: "900",
      incarnation: "inc-new", running: true, continuity: { state: "interrupted", owned: true, recoveredFrom: "old-id" } }],
    { hostBootMs: 500 });

    expect(restored?.sessions.pane).toMatchObject({ backendSessionId: "new-id", daemonEpoch: "900",
      incarnation: "inc-new", lifecycle: "working", continuity: { owned: true } });
  });

  it("restores without waiting for a daemon that does not answer about a saved id", async () => {
    vi.useFakeTimers();
    try {
      const listed = [{ sessionId: "another-pane", running: true }];
      const resolved = resolveReplacedSessions("ws", persisted, listed, () => new Promise(() => {}));

      await vi.advanceTimersByTimeAsync(REPLACEMENT_LOOKUP_DEADLINE_MS);

      expect(await resolved).toEqual(listed);
    } finally {
      vi.useRealTimers();
    }
  });

  it("asks the daemon once for a replacement that is not listed yet", async () => {
    const describeSaved = vi.fn(async () => {
      throw { code: "SESSION_NOT_FOUND", message: "replaced", details: { replacementSessionId: "planned-id" } };
    });

    const inventory = await resolveReplacedSessions("ws", persisted, [{ sessionId: "another-pane", running: true }], describeSaved);
    const restored = deserializeWorkspaceState("ws", persisted, inventory, { hostBootMs: 500 });

    expect(describeSaved).toHaveBeenCalledOnce();
    expect(restored?.sessions.pane).toMatchObject({ backendSessionId: "planned-id",
      remoteConnectionState: "reconnecting", continuity: { state: "restoring", owned: true } });
  });
});

describe("paired owner session id", () => {
  it("survives persist and restore", () => {
    const workspaceId = `daemon:${"d".repeat(64)}`;
    const base = workspaceState();
    const state: WorkspaceState = { ...base, workspaceId, sessions: { ...base.sessions,
      "sess-1": { ...base.sessions["sess-1"]!, workspaceId, ownerSessionId: "owner-1" } } };

    const saved = serializeWorkspaceState(workspaceId, "/workspace/main", state, null, {
      target: { kind: "pairedDaemon", hostId: "host-a" }, remoteWorkspaceId: "remote-project",
    });
    const restored = deserializeWorkspaceState(workspaceId, saved, []);

    expect(restored?.sessions["sess-1"]?.ownerSessionId).toBe("owner-1");
  });
});
