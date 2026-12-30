import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import {
  MAX_AUTO_RESUME_CANDIDATES,
  clearPendingAutoResumes,
  collectAutoResumeCandidates,
  resetAgentAutoResumeGuard,
  scheduleAgentAutoResume,
  startAgentAutoResumeWatcher,
} from "./agentAutoResume";
import { REMOTE_SESSION_GONE_REASON } from "./sessionLifecycle";
import { resetGeneralSettings, saveGeneralSettings } from "./generalSettings";
import type { WorkspaceState } from "../state/workspaceStore";
import type { TerminalSession } from "./types";

function agentSession(id: string): TerminalSession {
  return {
    id,
    backendSessionId: null,
    lifecycle: "exited",
    agentType: "claude",
    providerSession: { key: "session_id", id: `provider-${id}` },
    cwd: "/repo/main",
  } as TerminalSession;
}

function createMockState(overrides: Partial<WorkspaceState> = {}): WorkspaceState {
  return {
    workspaceId: "test-workspace",
    worktrees: [{ path: "/repo/main", branch: "main", head: "123", bare: false, detached: false, locked: null, prunable: null }],
    activeWorktreePath: "/repo/main",
    layout: {
      activeTabId: "tab-1",
      tabs: [
        { id: "tab-1", label: "Agent 1", sessionId: "sess-1" },
        { id: "tab-2", label: "Agent 2", sessionId: "sess-2" },
      ],
      layoutsByTabId: {
        "tab-1": {
          root: { type: "leaf", leafId: "leaf-1" },
          activeLeafId: "leaf-1",
          expandedLeafId: null,
          sessionIdsByLeafId: { "leaf-1": "sess-1" },
        },
        "tab-2": {
          root: { type: "leaf", leafId: "leaf-2" },
          activeLeafId: "leaf-2",
          expandedLeafId: null,
          sessionIdsByLeafId: { "leaf-2": "sess-2" },
        },
      },
    },
    sessions: {},
    ...overrides,
  };
}

describe("agentAutoResume", () => {
  beforeEach(() => {
    vi.useFakeTimers();
    localStorage.clear();
    resetAgentAutoResumeGuard();
    clearPendingAutoResumes();
    saveGeneralSettings({ sessionRestorePolicy: "eager" });
  });

  afterEach(() => {
    clearPendingAutoResumes();
    resetAgentAutoResumeGuard();
    resetGeneralSettings();
    localStorage.clear();
    vi.useRealTimers();
  });

  describe("collectAutoResumeCandidates", () => {
    it("collects exited agent sessions and ignores live and plain-shell sessions", () => {
      const state = createMockState({
        sessions: {
          "sess-exited": agentSession("sess-exited"),
          "sess-live": {
            ...agentSession("sess-live"),
            backendSessionId: "live-backend-id",
            lifecycle: "working",
          } as TerminalSession,
          "sess-shell": {
            id: "sess-shell",
            backendSessionId: null,
            lifecycle: "exited",
            cwd: "/repo/main",
          } as TerminalSession,
        },
      });
      expect(collectAutoResumeCandidates(state)).toEqual(["sess-exited"]);
    });

    it("leaves a pane its owner restores to the owner, and resumes the rest as before", () => {
      const state = createMockState({
        sessions: {
          owned: { ...agentSession("owned"), continuity: { state: "failed", owned: true } },
          unowned: { ...agentSession("unowned"), continuity: { state: "interrupted", owned: false } },
          olderHost: agentSession("olderHost"),
        },
      });
      expect([...collectAutoResumeCandidates(state)].sort()).toEqual(["olderHost", "unowned"]);
    });

    it("skips unsupported agents and missing resume references", () => {
      const state = createMockState({
        sessions: {
          unsupported: {
            ...agentSession("unsupported"),
            agentType: "unsupported_nonexistent_agent",
          } as TerminalSession,
          missing: {
            id: "missing",
            backendSessionId: null,
            lifecycle: "exited",
            agentType: "claude",
            cwd: "/repo/main",
          } as TerminalSession,
        },
      });
      expect(collectAutoResumeCandidates(state)).toEqual([]);
    });

    it("auto-resumes omp, grok, droid, cline and crush", () => {
      const session = (id: string, agentType: string): TerminalSession =>
        ({ ...agentSession(id), agentType } as TerminalSession);
      const state = createMockState({
        sessions: {
          omp: session("omp", "omp"),
          grok: session("grok", "grok"),
          droid: session("droid", "droid"),
          cline: session("cline", "cline"),
          crush: session("crush", "crush"),
        },
      });
      expect([...collectAutoResumeCandidates(state)].sort()).toEqual(["cline", "crush", "droid", "grok", "omp"]);
    });

    it("prioritizes the active tab, then open tabs, then remaining sessions", () => {
      const state = createMockState({
        layout: {
          activeTabId: "tab-2",
          tabs: [
            { id: "tab-1", label: "Tab 1", sessionId: "sess-1" },
            { id: "tab-2", label: "Tab 2", sessionId: "sess-2" },
            { id: "tab-3", label: "Tab 3", sessionId: "sess-3" },
          ],
          layoutsByTabId: {
            "tab-1": { root: { type: "leaf", leafId: "leaf-1" }, activeLeafId: "leaf-1", expandedLeafId: null, sessionIdsByLeafId: { "leaf-1": "sess-1" } },
            "tab-2": { root: { type: "leaf", leafId: "leaf-2" }, activeLeafId: "leaf-2", expandedLeafId: null, sessionIdsByLeafId: { "leaf-2": "sess-2" } },
            "tab-3": { root: { type: "leaf", leafId: "leaf-3" }, activeLeafId: "leaf-3", expandedLeafId: null, sessionIdsByLeafId: { "leaf-3": "sess-3" } },
          },
        },
        sessions: {
          "sess-1": agentSession("sess-1"),
          "sess-2": agentSession("sess-2"),
          "sess-3": agentSession("sess-3"),
          orphan: agentSession("orphan"),
        },
      });
      expect(collectAutoResumeCandidates(state)).toEqual(["sess-2", "sess-1", "sess-3", "orphan"]);
    });

    it("caps candidates when limit is provided, but returns all when limit is omitted", () => {
      const sessions: Record<string, TerminalSession> = {};
      for (let i = 1; i <= 12; i += 1) sessions[`sess-${i}`] = agentSession(`sess-${i}`);
      const state = createMockState({
        layout: {
          activeTabId: "tab-sess-1",
          tabs: Object.keys(sessions).map((id) => ({ id: `tab-${id}`, label: id, sessionId: id })),
          layoutsByTabId: {},
        },
        sessions,
      });
      expect(collectAutoResumeCandidates(state, undefined, MAX_AUTO_RESUME_CANDIDATES)).toHaveLength(MAX_AUTO_RESUME_CANDIDATES);
      expect(collectAutoResumeCandidates(state)).toHaveLength(12);
    });
  });

  describe("scheduleAgentAutoResume restore policies", () => {
    it("does not eagerly resume any agent under the default Lazy policy", async () => {
      saveGeneralSettings({ sessionRestorePolicy: "lazy" });
      resetAgentAutoResumeGuard();
      const state = createMockState({ sessions: { "sess-1": agentSession("sess-1"), "sess-2": agentSession("sess-2") } });
      const reconnect = vi.fn().mockResolvedValue(undefined);

      scheduleAgentAutoResume({ workspaceId: "test-workspace", state, recoveredFromHmr: false, reconnect });
      await vi.advanceTimersByTimeAsync(1_000);
      expect(reconnect).not.toHaveBeenCalled();
    });

    it("resumes only the previously active tab under Active Only", async () => {
      saveGeneralSettings({ sessionRestorePolicy: "activeOnly" });
      resetAgentAutoResumeGuard();
      const state = createMockState({ sessions: { "sess-1": agentSession("sess-1"), "sess-2": agentSession("sess-2") } });
      const reconnect = vi.fn().mockResolvedValue(undefined);

      scheduleAgentAutoResume({ workspaceId: "test-workspace", state, recoveredFromHmr: false, reconnect });
      await vi.advanceTimersByTimeAsync(1_000);
      expect(reconnect).toHaveBeenCalledTimes(1);
      expect(reconnect).toHaveBeenCalledWith("sess-1");
    });

    it("Active Only resumes only the focused group's active tab", async () => {
      saveGeneralSettings({ sessionRestorePolicy: "activeOnly" });
      resetAgentAutoResumeGuard();
      const state = createMockState({
        layout: {
          activeTabId: "tab-1",
          focusedGroupId: "group-b",
          tabs: [
            { id: "tab-1", label: "one", sessionId: "sess-1" },
            { id: "tab-2", label: "two", sessionId: "sess-2" },
          ],
          tabGroups: {
            "group-a": { id: "group-a", tabIds: ["tab-1"], activeTabId: "tab-1" },
            "group-b": { id: "group-b", tabIds: ["tab-2"], activeTabId: "tab-2" },
          },
          tabGroupLayout: {
            type: "split",
            direction: "horizontal",
            ratio: 0.5,
            first: { type: "group", groupId: "group-a" },
            second: { type: "group", groupId: "group-b" },
          },
          layoutsByTabId: {
            "tab-1": { root: { type: "leaf", leafId: "leaf-1" }, activeLeafId: "leaf-1", expandedLeafId: null, sessionIdsByLeafId: { "leaf-1": "sess-1" } },
            "tab-2": { root: { type: "leaf", leafId: "leaf-2" }, activeLeafId: "leaf-2", expandedLeafId: null, sessionIdsByLeafId: { "leaf-2": "sess-2" } },
          },
        },
        sessions: { "sess-1": agentSession("sess-1"), "sess-2": agentSession("sess-2") },
      });
      const reconnect = vi.fn().mockResolvedValue(undefined);

      scheduleAgentAutoResume({ workspaceId: "test-workspace", state, recoveredFromHmr: false, reconnect });
      await vi.advanceTimersByTimeAsync(1_000);
      expect(reconnect).toHaveBeenCalledTimes(1);
      expect(reconnect).toHaveBeenCalledWith("sess-2");
    });

    it("keeps legacy Eager behavior and staggers multiple resumes", async () => {
      const state = createMockState({ sessions: { "sess-1": agentSession("sess-1"), "sess-2": agentSession("sess-2") } });
      const reconnect = vi.fn().mockResolvedValue(undefined);

      scheduleAgentAutoResume({ workspaceId: "test-workspace", state, recoveredFromHmr: false, reconnect });
      await vi.advanceTimersByTimeAsync(0);
      expect(reconnect).toHaveBeenCalledTimes(1);
      expect(reconnect).toHaveBeenCalledWith("sess-1");
      await vi.advanceTimersByTimeAsync(399);
      expect(reconnect).toHaveBeenCalledTimes(1);
      await vi.advanceTimersByTimeAsync(1);
      expect(reconnect).toHaveBeenCalledTimes(2);
      expect(reconnect).toHaveBeenLastCalledWith("sess-2");
    });

    it("fires only once for the same restore token", async () => {
      const state = createMockState({ sessions: { "sess-1": agentSession("sess-1") } });
      const reconnect = vi.fn().mockResolvedValue(undefined);
      scheduleAgentAutoResume({ workspaceId: "test-workspace", state, recoveredFromHmr: false, reconnect });
      scheduleAgentAutoResume({ workspaceId: "test-workspace", state, recoveredFromHmr: false, reconnect });
      await vi.advanceTimersByTimeAsync(1_000);
      expect(reconnect).toHaveBeenCalledTimes(1);
    });

    it("never auto-resumes HMR-restored sessions", async () => {
      const state = createMockState({ sessions: { "sess-1": agentSession("sess-1") } });
      const reconnect = vi.fn().mockResolvedValue(undefined);
      scheduleAgentAutoResume({ workspaceId: "test-workspace", state, recoveredFromHmr: true, reconnect });
      await vi.advanceTimersByTimeAsync(1_000);
      expect(reconnect).not.toHaveBeenCalled();
    });

    it("continues the batch when one reconnect fails", async () => {
      const state = createMockState({ sessions: { "sess-1": agentSession("sess-1"), "sess-2": agentSession("sess-2") } });
      const reconnect = vi.fn().mockImplementation((sessionId: string) =>
        sessionId === "sess-1" ? Promise.reject(new Error("spawn failed")) : Promise.resolve(undefined),
      );
      scheduleAgentAutoResume({ workspaceId: "test-workspace", state, recoveredFromHmr: false, reconnect });
      await vi.advanceTimersByTimeAsync(400);
      expect(reconnect).toHaveBeenCalledTimes(2);
    });

    it("cleanup cancels pending timers", async () => {
      const state = createMockState({ sessions: { "sess-1": agentSession("sess-1"), "sess-2": agentSession("sess-2") } });
      const reconnect = vi.fn().mockResolvedValue(undefined);
      const cancel = scheduleAgentAutoResume({ workspaceId: "test-workspace", state, recoveredFromHmr: false, reconnect });
      cancel();
      await vi.advanceTimersByTimeAsync(1_000);
      expect(reconnect).not.toHaveBeenCalled();
    });

    it("schedules auto-resume when ignorePolicy is true even under Lazy policy", async () => {
      saveGeneralSettings({ sessionRestorePolicy: "lazy" });
      resetAgentAutoResumeGuard();
      const state = createMockState({ sessions: { "sess-1": agentSession("sess-1"), "sess-2": agentSession("sess-2") } });
      const reconnect = vi.fn().mockResolvedValue(undefined);

      scheduleAgentAutoResume({ workspaceId: "test-workspace", state, recoveredFromHmr: false, reconnect, ignorePolicy: true });
      await vi.advanceTimersByTimeAsync(1_000);
      expect(reconnect).toHaveBeenCalledTimes(2);
    });
  });

  describe("startAgentAutoResumeWatcher", () => {
    function harness(entries: Record<string, WorkspaceState>, mounted = "mounted") {
      const listeners = new Set<() => void>();
      const reconnect = vi.fn().mockResolvedValue(undefined);
      const stop = startAgentAutoResumeWatcher({
        listWorkspaceIds: () => Object.keys(entries),
        getState: (workspaceId) => entries[workspaceId] ?? null,
        mountedWorkspaceId: () => mounted,
        subscribe: (listener) => { listeners.add(listener); return () => listeners.delete(listener); },
        reconnect,
      });
      const update = (workspaceId: string, state: WorkspaceState) => {
        entries[workspaceId] = state;
        for (const listener of listeners) listener();
      };
      return { reconnect, stop, update };
    }

    it("resumes every unmounted project's agents at startup on one stagger timeline, even under Lazy", async () => {
      saveGeneralSettings({ sessionRestorePolicy: "lazy" });
      const { reconnect } = harness({
        mounted: createMockState({ workspaceId: "mounted", sessions: { "sess-1": agentSession("sess-1") } }),
        "ssh:host": createMockState({ workspaceId: "ssh:host", sessions: { "sess-2": agentSession("sess-2") } }),
      });
      await vi.advanceTimersByTimeAsync(0);
      expect(reconnect).toHaveBeenCalledTimes(1);
      expect(reconnect).toHaveBeenCalledWith("ssh:host", "sess-2");
      await vi.advanceTimersByTimeAsync(1_000);
      expect(reconnect).toHaveBeenCalledTimes(1);
    });

    it("resumes a remote agent the host later reports gone, but never a locally quit agent", async () => {
      const remote = createMockState({ workspaceId: "ssh:host", sessions: {} });
      const { reconnect, update } = harness({ "ssh:host": remote });
      await vi.advanceTimersByTimeAsync(0);
      expect(reconnect).not.toHaveBeenCalled();

      update("ssh:host", { ...remote, sessions: { "sess-1": agentSession("sess-1") } });
      await vi.advanceTimersByTimeAsync(1_000);
      expect(reconnect).not.toHaveBeenCalled();

      const gone = { ...agentSession("sess-2"), backendUnavailableReason: REMOTE_SESSION_GONE_REASON } as TerminalSession;
      update("ssh:host", { ...remote, sessions: { "sess-2": gone } });
      update("ssh:host", { ...remote, sessions: { "sess-2": gone } });
      await vi.advanceTimersByTimeAsync(1_000);
      expect(reconnect).toHaveBeenCalledTimes(1);
      expect(reconnect).toHaveBeenCalledWith("ssh:host", "sess-2");
    });

    it("stop cancels queued resumes and ignores later updates", async () => {
      const entries = {
        a: createMockState({ workspaceId: "a", sessions: { "sess-1": agentSession("sess-1") } }),
        b: createMockState({ workspaceId: "b", sessions: { "sess-2": agentSession("sess-2") } }),
      };
      const { reconnect, stop } = harness(entries);
      await vi.advanceTimersByTimeAsync(0);
      expect(reconnect).toHaveBeenCalledTimes(1);
      stop();
      await vi.advanceTimersByTimeAsync(1_000);
      expect(reconnect).toHaveBeenCalledTimes(1);
    });

    it("retries transient reconnect failures with backoff and wakes immediately when host comes online", async () => {
      const listeners = new Set<() => void>();
      const onlineListeners = new Set<() => void>();
      const remote = createMockState({ workspaceId: "daemon:host-a", sessions: {} });
      const entries: Record<string, WorkspaceState> = { "daemon:host-a": remote };
      let attempts = 0;
      const reconnect = vi.fn().mockImplementation(async () => {
        attempts += 1;
        if (attempts < 3) {
          throw { code: "HOST_UNAVAILABLE", message: "Remote host is still rebooting" };
        }
      });
      const stop = startAgentAutoResumeWatcher({
        listWorkspaceIds: () => Object.keys(entries),
        getState: (workspaceId) => entries[workspaceId] ?? null,
        mountedWorkspaceId: () => "local",
        subscribe: (listener) => { listeners.add(listener); return () => listeners.delete(listener); },
        subscribeHostOnline: (listener) => { onlineListeners.add(listener); return () => onlineListeners.delete(listener); },
        reconnect,
        transientRetryDelaysMs: [2_000, 10_000],
      });

      const gone = { ...agentSession("sess-reboot"), backendUnavailableReason: REMOTE_SESSION_GONE_REASON } as TerminalSession;
      entries["daemon:host-a"] = { ...remote, sessions: { "sess-reboot": gone } };
      for (const listener of listeners) listener();

      // Attempt 1 fails with HOST_UNAVAILABLE -> schedules 2s backoff retry.
      await vi.advanceTimersByTimeAsync(0);
      expect(reconnect).toHaveBeenCalledTimes(1);

      // Attempt 2 runs at 2s and fails -> schedules 10s backoff retry.
      await vi.advanceTimersByTimeAsync(2_000);
      expect(reconnect).toHaveBeenCalledTimes(2);

      // Host comes online at +500ms (well before 10s backoff) -> wakes and succeeds immediately.
      await vi.advanceTimersByTimeAsync(500);
      for (const listener of onlineListeners) listener();
      await vi.advanceTimersByTimeAsync(0);
      expect(reconnect).toHaveBeenCalledTimes(3);

      // Once succeeded, no further retries run.
      await vi.advanceTimersByTimeAsync(30_000);
      expect(reconnect).toHaveBeenCalledTimes(3);
      stop();
    });

    it("does not retry permanent non-transient reconnect errors", async () => {
      const listeners = new Set<() => void>();
      const remote = createMockState({ workspaceId: "daemon:host-a", sessions: {} });
      const entries: Record<string, WorkspaceState> = { "daemon:host-a": remote };
      const reconnect = vi.fn().mockRejectedValue({ code: "AGENT_RESUME_INVALID", message: "Invalid ref" });
      const stop = startAgentAutoResumeWatcher({
        listWorkspaceIds: () => Object.keys(entries),
        getState: (workspaceId) => entries[workspaceId] ?? null,
        mountedWorkspaceId: () => "local",
        subscribe: (listener) => { listeners.add(listener); return () => listeners.delete(listener); },
        reconnect,
        transientRetryDelaysMs: [1_000],
      });

      const gone = { ...agentSession("sess-bad"), backendUnavailableReason: REMOTE_SESSION_GONE_REASON } as TerminalSession;
      entries["daemon:host-a"] = { ...remote, sessions: { "sess-bad": gone } };
      for (const listener of listeners) listener();

      await vi.advanceTimersByTimeAsync(0);
      expect(reconnect).toHaveBeenCalledTimes(1);
      await vi.advanceTimersByTimeAsync(10_000);
      expect(reconnect).toHaveBeenCalledTimes(1);
      stop();
    });

    it("skips a queued stagger attempt if the session was already resumed elsewhere and takes over mounted remote workspaces when switched away", async () => {
      const remoteWs = `daemon:${"b".repeat(64)}`;
      const listeners = new Set<() => void>();
      let mounted = remoteWs;
      let state = createMockState({
        workspaceId: remoteWs,
        sessions: {
          "sess-1": {
            ...agentSession("sess-1"),
            workspaceId: remoteWs,
            backendSessionId: "standby:sess-1",
          },
        },
      });
      const reconnect = vi.fn().mockResolvedValue(undefined);
      const stop = startAgentAutoResumeWatcher({
        listWorkspaceIds: () => [remoteWs],
        getState: () => state,
        mountedWorkspaceId: () => mounted,
        subscribe: (listener) => { listeners.add(listener); return () => listeners.delete(listener); },
        reconnect,
        staggerIntervalMs: 500,
      });

      // Mounted at boot: skipped on firstScan without marking `attempted`.
      await vi.advanceTimersByTimeAsync(1000);
      expect(reconnect).not.toHaveBeenCalled();

      // User switches away before boot resume finishes: watcher takes over the startup candidate.
      mounted = "local";
      for (const listener of listeners) listener();
      // Before the stagger timer fires, suppose another layer already rebound the session live.
      state = createMockState({
        workspaceId: remoteWs,
        sessions: {
          "sess-1": {
            ...agentSession("sess-1"),
            workspaceId: remoteWs,
            backendSessionId: "daemon-session:live-1",
            lifecycle: "running",
          },
        },
      });
      await vi.advanceTimersByTimeAsync(1000);
      expect(reconnect).not.toHaveBeenCalled();
      stop();
    });
  });
});
