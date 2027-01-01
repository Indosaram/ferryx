import { JSDOM } from "jsdom";
import { toast } from "../components/ui/sonner";

if (typeof window === "undefined") {
  const dom = new JSDOM("<!DOCTYPE html><html><body></body></html>", { url: "http://localhost:3000" });
  globalThis.window = dom.window as unknown as Window & typeof globalThis;
  globalThis.document = dom.window.document;
  globalThis.navigator = dom.window.navigator;
  globalThis.localStorage = dom.window.localStorage;
  globalThis.sessionStorage = dom.window.sessionStorage;
  globalThis.HTMLElement = dom.window.HTMLElement;
}

import { StrictMode } from "react";
import { act, renderHook, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import type { BrowserTab, LayoutState, TerminalSession, TerminalTab, Worktree } from "../lib/types";
import * as browserTauri from "../lib/browserTauri";
import { setLocalSplitPersistence } from "../lib/localSplitLifecycle";
import { emitNativeTerminalPresentation, getDurableNativeBinding, resetNativeTerminalLifecycleForTest } from "../lib/nativeTerminalLifecycle";
import { createLayoutState } from "./layout";
import { clearHmrWorkspaceState } from "./hmrWorkspaceState";
import { clearWorkspaceSnapshot, getWorkspaceSnapshot, setWorkspaceSnapshot } from "./workspaceSnapshotCache";
const { canonicalWorktreeKey, useWorkspaceStore, workspaceReducer, hasNavigableSession, PROVIDER_SESSION_PROBE_AGENTS } = await import("./workspaceStore");
type WorkspaceServices = import("./workspaceStore").WorkspaceServices;
type WorkspaceState = import("./workspaceStore").WorkspaceState;

const durableSessions = new Map<string, TerminalSession>();
beforeEach(() => {
  durableSessions.clear();
  resetNativeTerminalLifecycleForTest();
  setLocalSplitPersistence(async (session) => {
    await Promise.resolve();
    durableSessions.set(session.id, structuredClone(session));
  });
});
afterEach(() => { setLocalSplitPersistence(undefined); });

const worktree: Worktree = {
  path: "/repo/main",
  head: "abc123",
  branch: "refs/heads/orca/ws-main/main",
  bare: false,
  detached: false,
  locked: null,
  prunable: null,
};

const featureWorktree: Worktree = {
  ...worktree,
  path: "/repo/feature",
  branch: "refs/heads/orca/ws-main/feature",
};

const docsWorktree: Worktree = {
  ...worktree,
  path: "/repo/docs",
  branch: "refs/heads/orca/ws-main/docs",
};

type ExitDeferred = {
  promise: Promise<void>;
  resolve: () => void;
};

function createServices({ autoConfirmExit = true }: { autoConfirmExit?: boolean } = {}) {
  let sessionNumber = 0;
  const activeByWorktree = new Map<string, string>();
  const worktreeBySession = new Map<string, string>();
  const exits = new Map<string, ExitDeferred>();
  const cancelled = new Set<string>();
  const created = new Map<string, string>();

  const getExit = (sessionId: string) => {
    const existing = exits.get(sessionId);
    if (existing) return existing;
    let resolve!: () => void;
    const promise = new Promise<void>((done) => {
      resolve = done;
    });
    const deferred = { promise, resolve };
    exits.set(sessionId, deferred);
    return deferred;
  };

  const confirmExit = (sessionId: string) => {
    const key = worktreeBySession.get(sessionId);
    if (key && activeByWorktree.get(key) === sessionId) activeByWorktree.delete(key);
    worktreeBySession.delete(sessionId);
    const deferred = getExit(sessionId);
    exits.delete(sessionId);
    deferred.resolve();
  };

  const services: WorkspaceServices = {
    ensureTerminalEvents: vi.fn(async () => undefined),
    spawnTerminal: vi.fn(async (request) => {
      const key = `${request.workspaceId}:${request.worktree?.wsId ?? "root"}:${request.worktree?.slug ?? "root"}`;
      const sessionId = `backend-${++sessionNumber}`;
      activeByWorktree.set(key, sessionId);
      worktreeBySession.set(sessionId, key);
      return sessionId;
    }),
    getTerminalCwd: vi.fn(async () => "/repo/main/packages/api"),
    // No orphan sessions by default: a click spawns as before unless a test seeds a live one.
    listTerminalSessions: vi.fn(async () => []),
    closeTerminal: vi.fn(async (sessionId) => {
      const deferred = getExit(sessionId);
      if (autoConfirmExit) queueMicrotask(() => confirmExit(sessionId));
      await deferred.promise;
    }),
    waitForTerminalExit: vi.fn(async (sessionId) => {
      await getExit(sessionId).promise;
    }),
    splitOperation: vi.fn(async (request) => {
      await Promise.resolve();
      if (request.action === "prepare") {
        // The backend refuses a startup on the split path (ipc/terminal.rs, prepare stage).
        if (request.request.startup) {
          throw { code: "INVALID_ARGUMENT", message: "Prepare requires a local shell workspace and request identity" };
        }
        return { action: "prepare", prepared: {
          identity: { requestId: request.requestId, originEpoch: "7", expiresAtUnixMs: Date.now() + 600_000 },
          workspaceId: request.request.workspaceId, worktree: request.request.worktree,
          cwd: await services.getTerminalCwd(request.request.inheritFromSessionId ?? "") ?? worktree.path,
          shell: request.request.shell ?? null, cols: 80, rows: 24,
        } };
      }
      if (request.action === "cancel") {
        cancelled.add(request.identity.requestId);
        const backend = created.get(request.identity.requestId);
        if (backend) await services.closeTerminal(backend);
        return { action: request.action, operation: { state: "cancelled" } };
      }
      const backend = created.get(request.identity.requestId);
      return { action: request.action, operation: cancelled.has(request.identity.requestId)
        ? { state: "cancelled" } : backend ? {
          state: "created", sessionId: backend, daemonEpoch: "7", ownership: "created",
          session: { sessionId: backend, cwd: await services.getTerminalCwd(backend),
            cols: 80, rows: 24, running: true, incarnation: `life:${backend}` },
        } : { state: "absent", canCreate: true } };
    }) as never,
    splitCreate: vi.fn(async (request) => {
      const sessionId = await services.spawnTerminal(request);
      created.set(request.clientRequestId!, sessionId);
      if (cancelled.has(request.clientRequestId!)) await services.closeTerminal(sessionId);
      return { sessionId, daemonEpoch: "7", session: {
        sessionId, cwd: await services.getTerminalCwd(sessionId), cols: 80, rows: 24,
        running: !cancelled.has(request.clientRequestId!), incarnation: `life:${sessionId}`,
      } };
    }),
    splitAttach: vi.fn(async (request) => {
      const sessionId = typeof request === "string" ? request : request.sessionId;
      const attachTuple = getDurableNativeBinding(sessionId)!;
      expect(durableSessions.get(attachTuple.frontendSessionId)?.spawnIntent?.attachTuple).toEqual(attachTuple);
      emitNativeTerminalPresentation(attachTuple);
      return { sessionId, daemonEpoch: "7", historyStartSequence: null,
        historyEndSequence: null, history: "", gap: null, attachTuple };
    }),
  };

  return { services, confirmExit };
}

function restoredSession(id: string, backendSessionId: string, cwd = worktree.path): TerminalSession {
  return {
    id,
    cwd,
    workspaceId: "ws-main",
    worktree: cwd === worktree.path ? { wsId: "ws-main", slug: "main" } : { wsId: "ws-main", slug: "feature" },
    backendSessionId,
    lifecycle: "working",
  };
}

function restoredSplitState(): WorkspaceState {
  const primary: TerminalTab = { id: "tab-primary", label: "primary", sessionId: "session-1" };
  return {
    worktrees: [worktree, featureWorktree],
    activeWorktreePath: worktree.path,
    sessions: {
      "session-1": restoredSession("session-1", "restored-backend-1"),
      "session-2": restoredSession("session-2", "restored-backend-2"),
    },
    layout: {
      tabs: [primary],
      activeTabId: primary.id,
      layoutsByTabId: {
        [primary.id]: {
          root: {
            type: "split",
            direction: "horizontal",
            first: { type: "leaf", leafId: "leaf-1" },
            second: { type: "leaf", leafId: "leaf-2" },
            ratio: 0.5,
          },
          activeLeafId: "leaf-2",
          expandedLeafId: null,
          sessionIdsByLeafId: { "leaf-1": "session-1", "leaf-2": "session-2" },
        },
      },
    },
    activityBySessionId: {},
  };
}

function restoredTwoTabState(activeTabId = "tab-primary"): WorkspaceState {
  const primary: TerminalTab = { id: "tab-primary", label: "primary", sessionId: "session-1" };
  const secondary: TerminalTab = { id: "tab-secondary", label: "secondary", sessionId: "session-2" };
  return {
    worktrees: [worktree],
    activeWorktreePath: worktree.path,
    sessions: {
      "session-1": restoredSession("session-1", "restored-backend-1"),
      "session-2": restoredSession("session-2", "restored-backend-2"),
    },
    layout: {
      tabs: [primary, secondary],
      activeTabId,
      tabGroups: {
        "group-default": {
          id: "group-default",
          tabIds: [primary.id, secondary.id],
          activeTabId,
        },
      },
      tabGroupLayout: { type: "group", groupId: "group-default" },
      focusedGroupId: "group-default",
      layoutsByTabId: {
        [primary.id]: {
          root: { type: "leaf", leafId: "leaf-primary" },
          activeLeafId: "leaf-primary",
          expandedLeafId: null,
          sessionIdsByLeafId: { "leaf-primary": "session-1" },
        },
        [secondary.id]: {
          root: { type: "leaf", leafId: "leaf-secondary" },
          activeLeafId: "leaf-secondary",
          expandedLeafId: null,
          sessionIdsByLeafId: { "leaf-secondary": "session-2" },
        },
      },
    },
    activityBySessionId: {},
  };
}

function groupForTab(state: WorkspaceState, tabId: string) {
  return Object.values(state.layout.tabGroups ?? {}).find((group) => group.tabIds.includes(tabId));
}

function openedTab(tabId: string | null): string {
  if (tabId === null) throw new Error("expected openTab to return a tab id");
  return tabId;
}

afterEach(() => {
  clearHmrWorkspaceState();
  clearWorkspaceSnapshot();
});

describe("useWorkspaceStore terminal ownership", () => {
  it.each(
    [false, true].flatMap((tagged) =>
      [false, true].flatMap((pinned) =>
        ["1", "2"].map((closing) => ({ tagged, pinned, closing })),
      ),
    ),
  )("preserves the sibling backend while closing $closing (tagged=$tagged pinned=$pinned)", async ({ tagged, pinned, closing }) => {
    const { services } = createServices();
    let releaseClose!: () => void;
    let reportRequest!: (sessionId: string) => void;
    const released = new Promise<void>((resolve) => { releaseClose = resolve; });
    const requested = new Promise<string>((resolve) => { reportRequest = resolve; });
    const closeTerminal = vi.fn(async (sessionId: string) => {
      reportRequest(sessionId);
      await released;
    });
    services.closeTerminal = closeTerminal;
    services.waitForTerminalExit = vi.fn(async () => { await released; });
    const { result, unmount } = renderHook(() =>
      useWorkspaceStore({ workspaceId: "ws-main", initialWorktrees: [worktree], services }),
    );
    const state = restoredSplitState();
    const tab = state.layout.tabs[0];
    if (tab.kind === "browser" || tab.kind === "file") throw new Error("Expected terminal fixture");
    if (tagged) tab.kind = "terminal";
    tab.pinned = pinned;
    const sibling = closing === "1" ? "2" : "1";
    let completed = false;
    let operation: Promise<void> | undefined;
    try {
      act(() => result.current.restoreWorkspace(state));
      const survivor = result.current.state.sessions[`session-${sibling}`];
      await act(async () => {
        operation = result.current.closePane("tab-primary", `leaf-${closing}`).then(() => { completed = true; });
      });
      // A wrong whole-tab path fails synchronously here, including pinned tabs
      // that issue no request. Awaiting a missing request cannot hide the failure.
      expect(closeTerminal.mock.calls).toEqual([[`restored-backend-${closing}`, { removePanes: true }]]);
      expect(await requested).toBe(`restored-backend-${closing}`);
      expect(completed).toBe(false);
      expect(result.current.state.sessions[`session-${closing}`]).toBeDefined();
      await act(async () => {
        releaseClose();
        await operation;
      });
      expect(completed).toBe(true);
      expect(result.current.state.sessions[`session-${closing}`]).toBeUndefined();
      expect(result.current.state.sessions[`session-${sibling}`]).toBe(survivor);
      expect(result.current.state.layout.layoutsByTabId["tab-primary"].root).toEqual({
        type: "leaf", leafId: `leaf-${sibling}`,
      });
      expect(result.current.state.layout.layoutsByTabId["tab-primary"].sessionIdsByLeafId).toEqual({
        [`leaf-${sibling}`]: `session-${sibling}`,
      });
      expect(services.spawnTerminal).not.toHaveBeenCalled();
      expect(closeTerminal.mock.calls).toEqual([[`restored-backend-${closing}`, { removePanes: true }]]);
      expect(result.current.state.sessions[`session-${sibling}`]).toBe(survivor);
      expect(survivor.backendSessionId).toBe(`restored-backend-${sibling}`);
      expect(result.current.state.layout.tabs).toHaveLength(1);
      expect(result.current.state.layout.tabs[0].pinned).toBe(pinned);
      expect(services.spawnTerminal).not.toHaveBeenCalled();
    } finally {
      await act(async () => {
        releaseClose();
        await operation;
      });
      unmount();
    }
  });

  it("keeps a pre-spawned backend's daemon epoch and incarnation on the opened tab's session", async () => {
    const { services } = createServices();
    const { result } = renderHook(() =>
      useWorkspaceStore({ workspaceId: "ws-main", initialWorktrees: [worktree], services }),
    );
    await act(async () => {
      await result.current.openTab(worktree, "Claude", {
        sessionId: "agent-backend",
        agentType: "claude",
        daemonEpoch: "epoch-9",
        incarnation: "life:agent-backend",
      });
    });

    const session = Object.values(result.current.state.sessions).find(
      (candidate) => candidate.backendSessionId === "agent-backend",
    );
    expect(session).toMatchObject({ agentType: "claude", daemonEpoch: "epoch-9", incarnation: "life:agent-backend" });
    expect(services.spawnTerminal).not.toHaveBeenCalled();
  });

  it("opens a chat tab in the rendered store without replacing its backend on view changes", async () => {
    const { services } = createServices();
    const { result, unmount } = renderHook(() =>
      useWorkspaceStore({ workspaceId: "ws-main", initialWorktrees: [worktree], services }),
    );
    let tabId = "";
    await act(async () => {
      tabId = openedTab(await result.current.openTab(worktree, "Chat", {
        sessionId: "chat-backend", agentType: "claude", daemonEpoch: "epoch-chat", incarnation: "life:chat",
      }, undefined, "chat"));
    });
    const pane = result.current.state.layout.layoutsByTabId[tabId];
    expect(pane.root).toMatchObject({ type: "leaf", view: "chat" });
    const leafId = pane.activeLeafId;
    if (!leafId) throw new Error("expected active chat leaf");
    const sessionId = pane.sessionIdsByLeafId[leafId];
    const session = result.current.state.sessions[sessionId];
    for (const view of ["terminal", "chat"] as const) {
      act(() => result.current.setPaneView(tabId, leafId, view));
      expect(result.current.state.layout.layoutsByTabId[tabId].root).toMatchObject({ view });
      expect(result.current.state.sessions[sessionId]).toBe(session);
      expect(session.backendSessionId).toBe("chat-backend");
    }
    expect(services.spawnTerminal).not.toHaveBeenCalled();
    expect(services.closeTerminal).not.toHaveBeenCalled();
    unmount();
  });

  it("opens a tab in the source session's live directory, keeping its worktree and carried-over name", async () => {
    const { services } = createServices();
    services.spawnTerminalDetailed = vi.fn(async () => ({
      sessionId: "backend-here", session: { cwd: "/repo/main/packages/api" },
    }));
    const { result } = renderHook(() =>
      useWorkspaceStore({ workspaceId: "ws-main", initialWorktrees: [worktree], services }),
    );
    let tabId = "";
    await act(async () => {
      tabId = openedTab(await result.current.openTab(worktree, undefined, undefined, undefined, undefined, {
        cwd: worktree.path, inheritFromSessionId: "source-backend", customLabel: "api",
      }));
    });

    expect(services.spawnTerminalDetailed).toHaveBeenCalledExactlyOnceWith(
      expect.objectContaining({ cwd: null, inheritFromSessionId: "source-backend" }),
    );
    const tab = result.current.state.layout.tabs.find((candidate) => candidate.id === tabId) as TerminalTab;
    expect(tab.customLabel).toBe("api");
    expect(result.current.state.sessions[tab.sessionId]).toMatchObject({
      backendSessionId: "backend-here", cwd: "/repo/main/packages/api", worktreePath: worktree.path,
    });
  });

  it("opens the tab at the worktree root when the source session's directory is outside it", async () => {
    const { services } = createServices();
    const spawn = vi.fn<NonNullable<WorkspaceServices["spawnTerminalDetailed"]>>()
      .mockRejectedValueOnce({ code: "PATH_OUTSIDE_WORKSPACE", message: "outside", details: {} })
      .mockResolvedValueOnce({ sessionId: "backend-root", session: { cwd: worktree.path } });
    services.spawnTerminalDetailed = spawn;
    const { result } = renderHook(() =>
      useWorkspaceStore({ workspaceId: "ws-main", initialWorktrees: [worktree], services }),
    );
    await act(async () => {
      openedTab(await result.current.openTab(worktree, undefined, undefined, undefined, undefined, {
        cwd: "/tmp", inheritFromSessionId: "source-backend",
      }));
    });

    expect(spawn).toHaveBeenCalledTimes(2);
    expect(spawn.mock.calls[1][0]).toMatchObject({ cwd: worktree.path, inheritFromSessionId: null });
    expect(Object.values(result.current.state.sessions)).toEqual([
      expect.objectContaining({ backendSessionId: "backend-root", cwd: worktree.path }),
    ]);
  });

  it("forwards a per-tab shell override to the backend spawn", async () => {
    const { services } = createServices();
    const { result } = renderHook(() =>
      useWorkspaceStore({ workspaceId: "ws-main", initialWorktrees: [worktree], services }),
    );
    await act(async () => {
      await result.current.openTab(worktree, undefined, undefined, "wsl");
    });

    expect(services.spawnTerminal).toHaveBeenCalledWith(
      expect.objectContaining({ shell: "wsl" }),
    );
  });

  it("updates worktree activity when a rebound session changes its worktree path", async () => {
    const { services } = createServices();
    const { result } = renderHook(() => useWorkspaceStore({ initialWorktrees: [worktree, featureWorktree], services }));
    act(() => result.current.restoreWorkspace({
      ...restoredSplitState(),
      activityBySessionId: { "session-1": { state: "working", title: "Claude", isAgent: true, agentType: "claude" } },
    }));
    expect(result.current.worktreeActivity[worktree.path].workingCount).toBe(1);
    expect(result.current.worktreeActivity[featureWorktree.path].workingCount).toBe(0);
    act(() => result.current.dispatchWorkspaceAction({
      type: "REBIND_SESSION_BACKEND",
      sessionId: "session-1",
      backendSessionId: "rebound",
      cwd: featureWorktree.path,
    }));
    expect(result.current.state.sessions["session-1"].cwd).toBe(featureWorktree.path);
    expect(result.current.worktreeActivity[worktree.path].workingCount).toBe(0);
    expect(result.current.worktreeActivity[featureWorktree.path].workingCount).toBe(1);
  });

  it("preserves unseen activities on RESTORE_WORKSPACE during project switch", async () => {
    const { services } = createServices();
    const { result } = renderHook(() => useWorkspaceStore({ initialWorktrees: [worktree], services }));
    act(() =>
      result.current.restoreWorkspace({
        ...restoredSplitState(),
        activityBySessionId: {
          "session-1": { state: "done", title: "Task 1", isAgent: true, seen: false },
          "session-2": { state: "waiting", title: "Task 2", isAgent: true, seen: false },
        },
      }),
    );
    expect(result.current.state.activityBySessionId?.["session-1"]?.seen).toBe(false);
    expect(result.current.state.activityBySessionId?.["session-2"]?.seen).toBe(false);
  });

  it("splits a pane by creating an independent backend PTY and local session", async () => {
    const { services } = createServices();
    const { result } = renderHook(() => useWorkspaceStore({ initialWorktrees: [worktree], services }));

    await act(async () => {
      await result.current.openTab(worktree);
    });
    (services.spawnTerminal as any).mockClear();

    const tabId = result.current.state.layout.activeTabId!;
    const tabLayout = result.current.state.layout.layoutsByTabId[tabId];
    const leafId = tabLayout.activeLeafId!;

    await act(async () => {
      await result.current.splitPane(tabId, leafId, "horizontal");
    });

    expect(result.current.state.layout.tabs).toHaveLength(1);
    const updatedLayout = result.current.state.layout.layoutsByTabId[tabId];
    expect(updatedLayout.root.type).toBe("split");
    expect(services.spawnTerminal).toHaveBeenCalledTimes(1);
    const sessionIds = Object.values(updatedLayout.sessionIdsByLeafId);
    expect(new Set(sessionIds).size).toBe(2);
    const newSession = result.current.state.sessions[updatedLayout.sessionIdsByLeafId[updatedLayout.activeLeafId!]];
    expect(newSession.backendSessionId).toBe("backend-2");
    expect(newSession.cwd).toBe("/repo/main/packages/api");
  });

  it("forwards continuation startup into a new selected pane and leaves the source unchanged", async () => {
    const { services } = createServices();
    const { result } = renderHook(() => useWorkspaceStore({ initialWorktrees: [worktree], services }));
    await act(async () => {
      await result.current.openTab(worktree);
    });
    (services.splitCreate as ReturnType<typeof vi.fn>).mockClear();
    (services.closeTerminal as ReturnType<typeof vi.fn>).mockClear();

    const tabId = result.current.state.layout.activeTabId!;
    const tabLayout = result.current.state.layout.layoutsByTabId[tabId];
    const sourceLeaf = tabLayout.activeLeafId!;
    const sourceId = tabLayout.sessionIdsByLeafId[sourceLeaf];
    const sourceBefore = { ...result.current.state.sessions[sourceId] };
    const startup = {
      kind: "agentContinue" as const,
      agentType: "claude",
      mode: "fork" as const,
      providerSession: { key: "session_id" as const, id: "continue-ok-1" },
    };

    await act(async () => {
      await result.current.splitPane(tabId, sourceLeaf, "horizontal", { startup });
    });

    expect(services.splitCreate).not.toHaveBeenCalled();
    expect(services.spawnTerminal).toHaveBeenCalledWith(expect.objectContaining({ startup }));
    expect(services.closeTerminal).not.toHaveBeenCalledWith(sourceBefore.backendSessionId);
    expect(result.current.state.sessions[sourceId]).toEqual(sourceBefore);
    const updated = result.current.state.layout.layoutsByTabId[tabId];
    expect(updated.sessionIdsByLeafId[sourceLeaf]).toBe(sourceId);
    expect(updated.activeLeafId).not.toBe(sourceLeaf);
    const selectedId = updated.sessionIdsByLeafId[updated.activeLeafId!];
    expect(selectedId).not.toBe(sourceId);
    expect(result.current.state.sessions[selectedId].workspaceId).toBe(sourceBefore.workspaceId);
    expect(result.current.state.sessions[selectedId].worktree).toEqual(sourceBefore.worktree);
    expect(result.current.state.sessions[selectedId].providerSession).toBeUndefined();
  });

  it("does not retry an unknown continuation create", async () => {
    const { services } = createServices();
    const { result } = renderHook(() => useWorkspaceStore({ initialWorktrees: [worktree], services }));
    await act(async () => {
      await result.current.openTab(worktree);
    });
    let creates = 0;
    (services.spawnTerminal as ReturnType<typeof vi.fn>).mockImplementation(async () => {
      creates += 1;
      throw { code: "OPERATION_OUTCOME_UNKNOWN", message: "outcome unknown" };
    });
    const tabId = result.current.state.layout.activeTabId!;
    const sourceLeaf = result.current.state.layout.layoutsByTabId[tabId].activeLeafId!;
    const startup = {
      kind: "agentContinue" as const,
      agentType: "claude",
      mode: "resume" as const,
      providerSession: { key: "session_id" as const, id: "continue-unknown-local-1" },
    };

    let thrown: unknown;
    await act(async () => {
      try {
        await result.current.splitPane(tabId, sourceLeaf, "horizontal", { startup });
      } catch (error) {
        thrown = error;
      }
      await result.current.splitPane(tabId, sourceLeaf, "horizontal", { startup });
    });

    expect(thrown).toMatchObject({ code: "OPERATION_OUTCOME_UNKNOWN" });
    expect(creates).toBe(1);
  });

  it("does not replay an unknown remote continuation spawn", async () => {
    const { services } = createServices();
    const { result } = renderHook(() => useWorkspaceStore({ initialWorktrees: [worktree], services }));
    const restored = restoredSplitState();
    restored.sessions["session-1"] = { ...restored.sessions["session-1"], workspaceId: "ssh:host-1" };
    act(() => result.current.restoreWorkspace(restored));
    let spawns = 0;
    (services.spawnTerminal as ReturnType<typeof vi.fn>).mockImplementation(async () => {
      spawns += 1;
      throw { code: "OPERATION_OUTCOME_UNKNOWN", message: "outcome unknown" };
    });
    const startup = {
      kind: "agentContinue" as const,
      agentType: "codex",
      mode: "resume" as const,
      providerSession: { key: "session_id" as const, id: "continue-unknown-remote-1" },
    };
    let thrown: unknown;
    await act(async () => {
      try {
        await result.current.splitPane("tab-primary", "leaf-1", "horizontal", { startup });
      } catch (error) {
        thrown = error;
      }
      await result.current.splitPane("tab-primary", "leaf-1", "horizontal", { startup });
    });
    expect(thrown).toMatchObject({ code: "OPERATION_OUTCOME_UNKNOWN" });
    expect(spawns).toBe(1);
    expect(services.spawnTerminal).toHaveBeenCalledWith(expect.objectContaining({ startup }));
  });

  it("dispatches split layout immediately while deferred spawn is unresolved, then rebinds when spawn resolves", async () => {
    let resolveDeferredSpawn!: (backendId: string) => void;
    const deferredSpawnPromise = new Promise<string>((resolve) => {
      resolveDeferredSpawn = resolve;
    });

    const { services } = createServices();
    (services.spawnTerminal as any).mockImplementation(async () => deferredSpawnPromise);
    (services.getTerminalCwd as any).mockImplementation(async () => "/repo/main/resolved-cwd");
    const { result } = renderHook(() => useWorkspaceStore({ initialWorktrees: [worktree], services }));

    act(() => result.current.restoreWorkspace(restoredSplitState()));

    const initialLayout = result.current.state.layout.layoutsByTabId["tab-primary"];
    expect(initialLayout.root.type).toBe("split");

    let splitPromise!: Promise<string | null>;
    act(() => {
      splitPromise = result.current.splitPane("tab-primary", "leaf-2", "vertical");
    });

    const inFlightLayout = result.current.state.layout.layoutsByTabId["tab-primary"];
    const inFlightLeafId = inFlightLayout.activeLeafId!;
    expect(inFlightLeafId).not.toBe("leaf-2");
    const inFlightSessionId = inFlightLayout.sessionIdsByLeafId[inFlightLeafId];
    expect(inFlightSessionId).toBeDefined();

    const inFlightSession = result.current.state.sessions[inFlightSessionId];
    expect(inFlightSession).toBeDefined();
    expect(inFlightSession.backendSessionId).toBeNull();
    expect(inFlightSession.cwd).toBe(worktree.path);

    await act(async () => {
      resolveDeferredSpawn("backend-deferred-split");
      await splitPromise;
    });

    const reboundSession = result.current.state.sessions[inFlightSessionId];
    expect(reboundSession).toBeDefined();
    expect(reboundSession.backendSessionId).toBe("backend-deferred-split");
    expect(reboundSession.cwd).toBe("/repo/main/resolved-cwd");
    expect(reboundSession.lifecycle).toBe("running");
  });

  it("cancels the owned deferred creation after the pane is closed", async () => {
    let resolveDeferredSpawn!: (backendId: string) => void;
    const deferredSpawnPromise = new Promise<string>((resolve) => {
      resolveDeferredSpawn = resolve;
    });

    let notifyCreate!: () => void;
    const createStarted = new Promise<void>((resolve) => { notifyCreate = resolve; });
    const { services } = createServices();
    (services.spawnTerminal as any).mockImplementation(async () => {
      notifyCreate();
      return deferredSpawnPromise;
    });

    const { result } = renderHook(() => useWorkspaceStore({ initialWorktrees: [worktree], services }));
    act(() => result.current.restoreWorkspace(restoredSplitState()));

    let splitPromise!: Promise<string | null>;
    act(() => {
      splitPromise = result.current.splitPane("tab-primary", "leaf-2", "vertical");
    });

    const layout = result.current.state.layout.layoutsByTabId["tab-primary"];
    const inFlightLeafId = layout.activeLeafId!;
    expect(inFlightLeafId).not.toBe("leaf-2");

    await act(async () => {
      await createStarted;
      await result.current.closePane("tab-primary", inFlightLeafId);
    });

    await act(async () => {
      resolveDeferredSpawn("backend-orphaned");
      await splitPromise;
    });

    expect(services.closeTerminal).toHaveBeenCalledWith("backend-orphaned");
  });

  it("keeps a session another tab adopted before the closed tab's spawn answered", async () => {
    let answerSpawn!: (backendId: string) => void;
    const spawned = new Promise<string>((resolve) => { answerSpawn = resolve; });
    let notifySpawn!: () => void;
    const spawnStarted = new Promise<void>((resolve) => { notifySpawn = resolve; });
    const { services } = createServices();
    vi.mocked(services.spawnTerminal).mockImplementation(async () => {
      notifySpawn();
      return spawned;
    });
    const { result } = renderHook(() => useWorkspaceStore({ initialWorktrees: [worktree], services }));

    let opening!: ReturnType<typeof result.current.openTab>;
    await act(async () => {
      opening = result.current.openTab(worktree);
      await spawnStarted;
    });
    const pendingTabId = result.current.state.layout.activeTabId!;
    await act(async () => {
      await result.current.openTab(worktree, undefined, { sessionId: "backend-late", daemonEpoch: null, incarnation: null });
      await result.current.closeTab(pendingTabId);
    });
    await act(async () => {
      answerSpawn("backend-late");
      await opening;
    });

    expect(services.closeTerminal).not.toHaveBeenCalled();
    expect(Object.values(result.current.state.sessions).map((session) => session.backendSessionId)).toContain("backend-late");
  });

  it("uses the target leaf session when splitting restored independent panes", async () => {
    const { services } = createServices();
    const { result } = renderHook(() => useWorkspaceStore({ initialWorktrees: [worktree], services }));

    act(() => result.current.restoreWorkspace(restoredSplitState()));
    await act(async () => {
      await result.current.splitPane("tab-primary", "leaf-2", "vertical");
    });

    const layout = result.current.state.layout.layoutsByTabId["tab-primary"];
    const newLeafId = layout.activeLeafId!;
    expect(newLeafId).not.toBe("leaf-2");
    expect(layout.sessionIdsByLeafId[newLeafId]).not.toBe("session-2");
    const splitSession = result.current.state.sessions[layout.sessionIdsByLeafId[newLeafId]];
    expect(splitSession.backendSessionId).toBe("backend-1");
    expect(splitSession.cwd).toBe("/repo/main/packages/api");
  });

  it("moves a dragged tab into a new split group without closing its PTY, matching Orca dropUnifiedTab", async () => {
    const { services } = createServices();
    const { result } = renderHook(() => useWorkspaceStore({ initialWorktrees: [worktree], services }));
    act(() => result.current.restoreWorkspace(restoredTwoTabState()));

    await act(async () => {
      const targetGroupId = groupForTab(result.current.state, "tab-primary")!.id;
      result.current.moveTabToSplit("tab-secondary", targetGroupId, "horizontal", "second");
    });

    expect(new Set(result.current.state.layout.tabs.map((tab) => tab.id))).toEqual(
      new Set(["tab-primary", "tab-secondary"]),
    );
    expect(result.current.state.layout.activeTabId).toBe("tab-secondary");
    expect(result.current.state.layout.layoutsByTabId["tab-primary"].root).toEqual({ type: "leaf", leafId: "leaf-primary" });
    expect(result.current.state.layout.layoutsByTabId["tab-secondary"].root).toEqual({ type: "leaf", leafId: "leaf-secondary" });

    const primaryGroup = groupForTab(result.current.state, "tab-primary");
    const secondaryGroup = groupForTab(result.current.state, "tab-secondary");
    expect(primaryGroup?.id).not.toBe(secondaryGroup?.id);
    expect(result.current.state.layout.tabGroupLayout).toMatchObject({
      type: "split",
      direction: "horizontal",
      first: { type: "group", groupId: primaryGroup?.id },
      second: { type: "group", groupId: secondaryGroup?.id },
    });
    expect(result.current.state.sessions["session-1"]).toBeDefined();
    expect(result.current.state.sessions["session-2"]).toBeDefined();
    expect(services.closeTerminal).not.toHaveBeenCalled();
  });

  it("moves the active tab into its own split group when another terminal tab exists, matching Orca same-group behavior", async () => {
    const { services } = createServices();
    const { result } = renderHook(() => useWorkspaceStore({ initialWorktrees: [worktree], services }));
    act(() => result.current.restoreWorkspace(restoredTwoTabState("tab-primary")));

    await act(async () => {
      const targetGroupId = groupForTab(result.current.state, "tab-primary")!.id;
      result.current.moveTabToSplit("tab-primary", targetGroupId, "vertical", "first");
    });

    expect(new Set(result.current.state.layout.tabs.map((tab) => tab.id))).toEqual(
      new Set(["tab-primary", "tab-secondary"]),
    );
    expect(result.current.state.layout.activeTabId).toBe("tab-primary");
    expect(result.current.state.layout.layoutsByTabId["tab-primary"].root).toEqual({ type: "leaf", leafId: "leaf-primary" });
    expect(result.current.state.layout.layoutsByTabId["tab-secondary"].root).toEqual({ type: "leaf", leafId: "leaf-secondary" });

    const primaryGroup = groupForTab(result.current.state, "tab-primary");
    const secondaryGroup = groupForTab(result.current.state, "tab-secondary");
    expect(primaryGroup?.id).not.toBe(secondaryGroup?.id);
    expect(result.current.state.layout.tabGroupLayout).toMatchObject({
      type: "split",
      direction: "vertical",
      first: { type: "group", groupId: primaryGroup?.id },
      second: { type: "group", groupId: secondaryGroup?.id },
    });
    expect(result.current.state.sessions["session-1"]).toBeDefined();
    expect(result.current.state.sessions["session-2"]).toBeDefined();
    expect(services.closeTerminal).not.toHaveBeenCalled();
  });

  it("keeps a sole active terminal tab unsplit when it is dragged onto itself, matching Orca's no-op guard", async () => {
    const { services } = createServices();
    const { result } = renderHook(() => useWorkspaceStore({ initialWorktrees: [worktree], services }));

    await act(async () => {
      await result.current.openTab(worktree);
    });
    const tabId = result.current.state.layout.activeTabId!;

    await act(async () => {
      const targetGroupId = groupForTab(result.current.state, tabId)!.id;
      result.current.moveTabToSplit(tabId, targetGroupId, "horizontal", "first");
    });

    expect(result.current.state.layout.tabs.map((tab) => tab.id)).toEqual([tabId]);
    expect(result.current.state.layout.layoutsByTabId[tabId].root.type).toBe("leaf");
    expect(services.closeTerminal).not.toHaveBeenCalled();
  });

  it("closing one pane of a shared session closes the session and every pane showing it", async () => {
    const { services } = createServices();
    const { result } = renderHook(() => useWorkspaceStore({ initialWorktrees: [worktree], services }));
    // A split starts its own session, so two panes on one session come from the layout itself.
    const shared = restoredSplitState();
    shared.layout.layoutsByTabId["tab-primary"] = {
      ...shared.layout.layoutsByTabId["tab-primary"],
      root: {
        type: "split",
        direction: "horizontal",
        first: { type: "leaf", leafId: "leaf-1" },
        second: {
          type: "split",
          direction: "vertical",
          first: { type: "leaf", leafId: "leaf-2" },
          second: { type: "leaf", leafId: "leaf-3" },
          ratio: 0.5,
        },
        ratio: 0.5,
      },
      sessionIdsByLeafId: { "leaf-1": "session-1", "leaf-2": "session-2", "leaf-3": "session-2" },
    };

    act(() => result.current.restoreWorkspace(shared));
    expect(result.current.state.layout.layoutsByTabId["tab-primary"].sessionIdsByLeafId["leaf-3"]).toBe("session-2");

    await act(async () => {
      await result.current.closePane("tab-primary", "leaf-3");
    });
    expect(vi.mocked(services.closeTerminal).mock.calls).toEqual([["restored-backend-2", { removePanes: true }]]);
    expect(result.current.state.sessions["session-2"]).toBeUndefined();
    expect(result.current.state.layout.layoutsByTabId["tab-primary"].root).toEqual({ type: "leaf", leafId: "leaf-1" });
  });

  it("promotes a surviving pane session when the tab's primary leaf is closed", async () => {
    const { services } = createServices();
    const { result } = renderHook(() => useWorkspaceStore({ initialWorktrees: [worktree], services }));

    act(() => result.current.restoreWorkspace(restoredSplitState()));
    await act(async () => {
      await result.current.closePane("tab-primary", "leaf-1");
    });

    const tab = result.current.state.layout.tabs[0];
    expect(tab.kind).not.toBe("browser");
    if (tab.kind !== "browser" && tab.kind !== "file") expect(tab.sessionId).toBe("session-2");
    expect(result.current.state.sessions["session-1"]).toBeUndefined();
    expect(services.closeTerminal).toHaveBeenCalledWith("restored-backend-1", { removePanes: true });
  });

  it("closes individual panes in a tab layout", async () => {
    const { services } = createServices();
    const { result } = renderHook(() => useWorkspaceStore({ initialWorktrees: [worktree], services }));

    await act(async () => {
      await result.current.openTab(worktree);
    });

    const tabId = result.current.state.layout.activeTabId!;
    const leafId = result.current.state.layout.layoutsByTabId[tabId].activeLeafId!;

    await act(async () => {
      await result.current.splitPane(tabId, leafId, "horizontal");
    });

    const splitLayout = result.current.state.layout.layoutsByTabId[tabId];
    const newLeafId = splitLayout.activeLeafId!;

    await act(async () => {
      await result.current.closePane(tabId, newLeafId);
    });

    const finalLayout = result.current.state.layout.layoutsByTabId[tabId];
    expect(finalLayout.root.type).toBe("leaf");
  });

  it("reorders, renames, pins, and bulk-closes tabs without closing pinned tabs", async () => {
    const { services } = createServices();
    const { result } = renderHook(() =>
      useWorkspaceStore({ initialWorktrees: [worktree, featureWorktree, docsWorktree], services }),
    );

    let mainTabId = "";
    let featureTabId = "";
    let docsTabId = "";
    await act(async () => {
      mainTabId = openedTab(await result.current.openTab(worktree, "main"));
      featureTabId = openedTab(await result.current.openTab(worktree, "feature"));
      docsTabId = openedTab(await result.current.openTab(worktree, "docs"));
    });

    act(() => {
      result.current.renameTab(mainTabId, "  renamed main  ");
      result.current.setTabPinned(featureTabId, true);
      result.current.reorderTab(docsTabId, 0);
    });

    expect(result.current.state.layout.tabs.map((tab) => tab.id)).toEqual([docsTabId, mainTabId, featureTabId]);
    // A terminal rename is kept beside the automatic label so live titles never overwrite it.
    expect(result.current.state.layout.tabs.find((tab) => tab.id === mainTabId)).toMatchObject({ label: "main", customLabel: "renamed main" });
    expect(result.current.state.layout.tabs.find((tab) => tab.id === featureTabId)?.pinned).toBe(true);

    await act(async () => {
      await result.current.closeTabsToRight(docsTabId);
    });
    expect(result.current.state.layout.tabs.map((tab) => tab.id)).toEqual([docsTabId, featureTabId]);
    expect(services.closeTerminal).toHaveBeenCalledWith("backend-1", { removePanes: true });

    (services.closeTerminal as any).mockClear();
    await act(async () => {
      await result.current.closeTab(featureTabId);
    });
    expect(result.current.state.layout.tabs.some((tab) => tab.id === featureTabId)).toBe(true);
    expect(services.closeTerminal).not.toHaveBeenCalled();
  });

  it("closes every backend session shown by a tab", async () => {
    const { services } = createServices();
    const { result } = renderHook(() => useWorkspaceStore({ initialWorktrees: [worktree, featureWorktree], services }));
    const state = restoredSplitState();
    const secondary: TerminalTab = { id: "tab-secondary", label: "secondary", sessionId: "session-3" };
    state.sessions["session-3"] = restoredSession("session-3", "restored-backend-3", featureWorktree.path);
    state.layout.tabs.push(secondary);
    state.layout.layoutsByTabId[secondary.id] = {
      root: { type: "leaf", leafId: "leaf-3" },
      activeLeafId: "leaf-3",
      expandedLeafId: null,
      sessionIdsByLeafId: { "leaf-3": "session-3" },
    };

    act(() => result.current.restoreWorkspace(state));
    await act(async () => {
      await result.current.closeTab("tab-primary");
    });

    expect(result.current.state.layout.tabs.map((tab) => tab.id)).toEqual(["tab-secondary"]);
    expect(result.current.state.sessions["session-1"]).toBeUndefined();
    expect(result.current.state.sessions["session-2"]).toBeUndefined();
    expect(services.closeTerminal).toHaveBeenCalledWith("restored-backend-1", { removePanes: true });
    expect(services.closeTerminal).toHaveBeenCalledWith("restored-backend-2", { removePanes: true });
  });

  it("closes the last tab only after lifecycle-confirmed writer release", async () => {
    const { services, confirmExit } = createServices({ autoConfirmExit: false });
    const { result } = renderHook(() => useWorkspaceStore({ initialWorktrees: [worktree], services }));

    await act(async () => {
      await result.current.openTab(worktree);
    });
    const closingTabId = result.current.state.layout.activeTabId!;
    const closingTab = result.current.state.layout.tabs[0];
    const closingSessionId = closingTab.kind === "browser" || closingTab.kind === "file" ? "" : closingTab.sessionId;
    const closingBackendId = result.current.state.sessions[closingSessionId].backendSessionId!;

    const closePromise = result.current.closeTab(closingTabId);
    await waitFor(() => expect(services.closeTerminal).toHaveBeenCalledWith(closingBackendId, { removePanes: true }));

    expect(services.waitForTerminalExit).toHaveBeenCalledWith(closingBackendId, 5_000);
    expect(services.spawnTerminal).toHaveBeenCalledTimes(1);
    expect((services.waitForTerminalExit as any).mock.invocationCallOrder[0]).toBeLessThan(
      (services.closeTerminal as any).mock.invocationCallOrder[0],
    );

    confirmExit(closingBackendId);
    await act(async () => {
      await closePromise;
    });

    expect(result.current.state.layout.tabs).toHaveLength(0);
    expect(result.current.state.layout.activeTabId).toBeNull();
    expect(services.spawnTerminal).toHaveBeenCalledTimes(1);
  });

  it("derives visible agents only from live terminal session metadata", async () => {
    const { services } = createServices();
    const { result } = renderHook(() => useWorkspaceStore({ initialWorktrees: [worktree], services }));

    expect(result.current.agents).toEqual([]);
    await act(async () => {
      await result.current.openTab(worktree);
    });

    expect(result.current.agents).toEqual([
      expect.objectContaining({
        id: "backend-1",
        sessionId: "backend-1",
        // A freshly spawned PTY is alive, not an agent doing work: nothing has observed any
        // agent activity in it yet, so it must not claim "working".
        state: "starting",
        worktree: { wsId: "ws-main", slug: "main" },
        worktreePath: worktree.path,
        task: "orca/ws-main/main",
      }),
    ]);

    const [tab] = result.current.state.layout.tabs;
    if (tab.kind === "browser" || tab.kind === "file") throw new Error("expected a terminal tab");
    act(() => result.current.dispatchWorkspaceAction({
      type: "SESSION_SCREEN_ACTIVITY",
      tabId: tab.id,
      sessionId: tab.sessionId,
      state: "working",
      ruleId: "extension",
      manifestId: "omo",
    }));

    expect(result.current.agents[0]?.state).toBe("working");
  });

  it("removes deleted-worktree tabs, sessions, and agents during synchronization", async () => {
    const { services } = createServices();
    const { result } = renderHook(() =>
      useWorkspaceStore({ initialWorktrees: [worktree, featureWorktree], services }),
    );

    await act(async () => {
      await result.current.openTab(worktree);
      await result.current.openTab(featureWorktree);
    });
    expect(result.current.agents).toHaveLength(2);

    await act(async () => {
      await result.current.syncWorktrees([worktree]);
    });

    expect(result.current.state.worktrees).toEqual([worktree]);
    expect(Object.values(result.current.state.sessions).every((session) => session.cwd === worktree.path)).toBe(true);
    expect(result.current.state.layout.tabs).toHaveLength(1);
    expect(result.current.agents).toHaveLength(1);
    expect(services.closeTerminal).toHaveBeenCalledWith("backend-2");
  });

  it("refuses an unconfirmed empty worktree listing instead of closing every live PTY", async () => {
    const { services } = createServices();
    const { result } = renderHook(() => useWorkspaceStore({ initialWorktrees: [worktree], services }));
    await act(async () => {
      await result.current.openTab(worktree);
    });

    await act(async () => {
      await result.current.syncWorktrees([]);
    });
    expect(result.current.state.worktrees).toEqual([worktree]);
    expect(Object.keys(result.current.state.sessions)).toHaveLength(1);
    expect(services.closeTerminal).not.toHaveBeenCalled();

    await act(async () => {
      await result.current.syncWorktrees([], { confirmedRemoval: true });
    });
    expect(Object.keys(result.current.state.sessions)).toHaveLength(0);
    expect(services.closeTerminal).toHaveBeenCalledWith("backend-1");
  });
});

describe("session screen activity", () => {
  it("pins activity identity to the session's authoritative agent type", () => {
    const initialState = restoredTwoTabState();
    initialState.sessions["session-1"] = {
      ...initialState.sessions["session-1"],
      agentType: "omo",
    };

    const updatedState = workspaceReducer(initialState, {
      type: "SESSION_SCREEN_ACTIVITY",
      tabId: "tab-primary",
      sessionId: "session-1",
      state: "working",
      ruleId: "shared-spinner",
      manifestId: "antigravity",
    });

    expect(updatedState.activityBySessionId?.["session-1"]).toMatchObject({
      state: "working",
      agentType: "omo",
      isAgent: true,
    });
  });

  it("adopts a supported screen manifest when the session has no agent type", () => {
    const initialState = restoredTwoTabState();

    const updatedState = workspaceReducer(initialState, {
      type: "SESSION_SCREEN_ACTIVITY",
      tabId: "tab-primary",
      sessionId: "session-1",
      state: "working",
      ruleId: "shared-spinner",
      manifestId: "antigravity",
    });

    expect(updatedState.activityBySessionId?.["session-1"]).toMatchObject({
      state: "working",
      agentType: "antigravity",
      isAgent: true,
    });
  });
});

describe("session activity attention transitions and seen carry-over", () => {
  it("does not carry over seen status when transitioning from restored done to waiting via screen activity", () => {
    const state = restoredTwoTabState("tab-primary");
    state.activityBySessionId = {
      "session-2": {
        state: "done",
        title: "Agent finished",
        isAgent: true,
        seen: true,
        source: "screen",
      },
    };

    const nextState = workspaceReducer(state, {
      type: "SESSION_SCREEN_ACTIVITY",
      tabId: "tab-secondary",
      sessionId: "session-2",
      state: "blocked",
      ruleId: "claude_permission",
      manifestId: "claude",
    });

    const activity = nextState.activityBySessionId?.["session-2"];
    expect(activity?.state).toBe("waiting");
    expect(activity?.seen).toBe(false);
  });

  it("does not carry over seen status when transitioning from restored done to waiting via title activity", () => {
    const state = restoredTwoTabState("tab-primary");
    state.activityBySessionId = {
      "session-2": {
        state: "done",
        title: "Agent",
        isAgent: true,
        seen: true,
        source: "title",
      },
    };

    const nextState = workspaceReducer(state, {
      type: "SESSION_TITLE_ACTIVITY",
      tabId: "tab-secondary",
      sessionId: "session-2",
      title: "✳ Claude needs your permission",
      observed: false,
    });

    const activity = nextState.activityBySessionId?.["session-2"];
    expect(activity?.state).toBe("waiting");
    expect(activity?.seen).toBe(false);
  });

  it("preserves seen status when updating title within the same attention state", () => {
    const state = restoredTwoTabState("tab-primary");
    state.activityBySessionId = {
      "session-2": {
        state: "waiting",
        title: "Waiting 1",
        isAgent: true,
        seen: true,
        source: "screen",
        agentSource: "screen",
      },
    };

    const nextState = workspaceReducer(state, {
      type: "SESSION_TITLE_ACTIVITY",
      tabId: "tab-secondary",
      sessionId: "session-2",
      title: "Waiting 2",
      observed: false,
    });

    const activity = nextState.activityBySessionId?.["session-2"];
    expect(activity?.state).toBe("waiting");
    expect(activity?.seen).toBe(true);
  });
});

describe("session title activity", () => {
  it("clears the working indicator when the title carries no activity signal", async () => {
    const { services } = createServices();
    const { result } = renderHook(() => useWorkspaceStore({ initialWorktrees: [worktree], services }));

    let tabId!: string;
    await act(async () => {
      tabId = openedTab(await result.current.openTab(worktree));
    });
    const workingTab = result.current.state.layout.tabs.find((tab) => tab.id === tabId);
    if (!workingTab || workingTab.kind === "browser" || workingTab.kind === "file") throw new Error("terminal tab expected");
    const sessionId = workingTab.sessionId;

    act(() => {
      result.current.updateSessionTitleActivity(tabId, "⠹ agy: running task");
    });
    expect(result.current.state.activityBySessionId?.[sessionId]?.state).toBe("working");

    act(() => {
      result.current.updateSessionTitleActivity(tabId, "agy");
    });
    expect(result.current.state.activityBySessionId?.[sessionId]).toBeUndefined();
  });

  it("does not create an indicator for a bare agent-name title", async () => {
    const { services } = createServices();
    const { result } = renderHook(() => useWorkspaceStore({ initialWorktrees: [worktree], services }));

    let tabId!: string;
    await act(async () => {
      tabId = openedTab(await result.current.openTab(worktree));
    });
    const idleTab = result.current.state.layout.tabs.find((tab) => tab.id === tabId);
    if (!idleTab || idleTab.kind === "browser" || idleTab.kind === "file") throw new Error("terminal tab expected");
    const sessionId = idleTab.sessionId;

    act(() => {
      result.current.updateSessionTitleActivity(tabId, "agy");
    });
    expect(result.current.state.activityBySessionId?.[sessionId]).toBeUndefined();
  });

  it("closes the backend session when closing a tab", async () => {
    const { services } = createServices();
    const { result } = renderHook(() =>
      useWorkspaceStore({ initialWorktrees: [worktree, featureWorktree], services }),
    );

    let tab1Id!: string;
    await act(async () => {
      tab1Id = openedTab(await result.current.openTab(worktree, "tab-1"));
      await result.current.openTab(worktree, "tab-2");
    });

    const tab1 = result.current.state.layout.tabs.find((t) => t.id === tab1Id);
    if (!tab1 || tab1.kind === "browser" || tab1.kind === "file") throw new Error("terminal tab expected");
    const backendId = result.current.state.sessions[tab1.sessionId]?.backendSessionId;

    await act(async () => {
      await result.current.closeTab(tab1Id);
    });

    expect(services.closeTerminal).toHaveBeenCalledWith(backendId, { removePanes: true });
  });

  it("closes the backend session when closing a pane", async () => {
    const { services } = createServices();
    const { result } = renderHook(() => useWorkspaceStore({ initialWorktrees: [worktree], services }));

    act(() => result.current.restoreWorkspace(restoredSplitState()));

    await act(async () => {
      await result.current.closePane("tab-primary", "leaf-2");
    });

    expect(services.closeTerminal).toHaveBeenCalledWith("restored-backend-2", { removePanes: true });
  });

  it("closes the backend session when closing a sole tab", async () => {
    const { services } = createServices();
    const { result } = renderHook(() =>
      useWorkspaceStore({ initialWorktrees: [worktree], services }),
    );

    let tabId!: string;
    await act(async () => {
      tabId = openedTab(await result.current.openTab(worktree));
    });

    const tab = result.current.state.layout.tabs.find((t) => t.id === tabId);
    if (!tab || tab.kind === "browser" || tab.kind === "file") throw new Error("terminal tab expected");
    const backendId = result.current.state.sessions[tab.sessionId]?.backendSessionId;

    await act(async () => {
      await result.current.closeTab(tabId);
    });

    expect(services.closeTerminal).toHaveBeenCalledWith(backendId, { removePanes: true });
  });

  function soleTabState(session: TerminalSession): WorkspaceState {
    const tab: TerminalTab = { id: "tab-sole", label: "sole", sessionId: session.id };
    return {
      worktrees: [worktree],
      activeWorktreePath: worktree.path,
      sessions: { [session.id]: session },
      layout: {
        tabs: [tab],
        activeTabId: tab.id,
        layoutsByTabId: {
          [tab.id]: {
            root: { type: "leaf", leafId: "leaf-sole" },
            activeLeafId: "leaf-sole",
            expandedLeafId: null,
            sessionIdsByLeafId: { "leaf-sole": session.id },
          },
        },
      },
      activityBySessionId: {},
    };
  }

  it("removes the sole tab of a lost session even when its backend close never settles", async () => {
    const { services } = createServices();
    services.closeTerminal = vi.fn(() => new Promise<void>(() => {}));
    const { result } = renderHook(() => useWorkspaceStore({ initialWorktrees: [worktree], services }));
    const lost: TerminalSession = {
      ...restoredSession("session-lost", "backend-lost"),
      lifecycle: "exited",
      remoteConnectionState: "reconnecting",
    };
    act(() => result.current.restoreWorkspace(soleTabState(lost)));

    await act(async () => {
      void result.current.closeTab("tab-sole");
    });

    await waitFor(() => expect(result.current.state.layout.tabs).toHaveLength(0));
    expect(services.closeTerminal).toHaveBeenCalledWith("backend-lost", { removePanes: true });
    expect(services.waitForTerminalExit).not.toHaveBeenCalled();
  });

  it("closes a session shown in a parked worktree layout from the active one", async () => {
    const { services } = createServices();
    const { result } = renderHook(() => useWorkspaceStore({ initialWorktrees: [worktree, featureWorktree], services }));
    const state = restoredSplitState();
    const parkedTab: TerminalTab = { id: "tab-parked", label: "parked", sessionId: "session-1" };
    state.worktreeLayouts = {
      [featureWorktree.path]: {
        tabs: [parkedTab],
        activeTabId: parkedTab.id,
        layoutsByTabId: {
          [parkedTab.id]: {
            root: { type: "leaf", leafId: "leaf-parked" },
            activeLeafId: "leaf-parked",
            expandedLeafId: null,
            sessionIdsByLeafId: { "leaf-parked": "session-1" },
          },
        },
      },
    };
    act(() => result.current.restoreWorkspace(state));

    await act(async () => {
      await result.current.closePane("tab-primary", "leaf-1");
    });

    expect(vi.mocked(services.closeTerminal).mock.calls).toEqual([["restored-backend-1", { removePanes: true }]]);
    expect(result.current.state.worktreeLayouts?.[featureWorktree.path]?.tabs ?? []).toEqual([]);
    expect(result.current.state.sessions["session-1"]).toBeUndefined();
  });

  it("keeps the other pane of a split when the active worktree still has an older parked copy", async () => {
    const { services } = createServices();
    const { result } = renderHook(() => useWorkspaceStore({ initialWorktrees: [worktree, featureWorktree], services }));
    const state = restoredSplitState();
    state.worktreeLayouts = {
      [worktree.path]: {
        tabs: state.layout.tabs,
        activeTabId: "tab-primary",
        layoutsByTabId: {
          "tab-primary": {
            root: { type: "leaf", leafId: "leaf-1" },
            activeLeafId: "leaf-1",
            expandedLeafId: null,
            sessionIdsByLeafId: { "leaf-1": "session-1" },
          },
        },
      },
    };
    act(() => result.current.restoreWorkspace(state));

    await act(async () => {
      await result.current.closePane("tab-primary", "leaf-1");
    });

    expect(result.current.state.layout.tabs.map((tab) => tab.id)).toEqual(["tab-primary"]);
    expect(result.current.state.layout.layoutsByTabId["tab-primary"]?.sessionIdsByLeafId).toEqual({ "leaf-2": "session-2" });
    expect(result.current.state.sessions["session-2"]).toBeDefined();
    expect(result.current.state.worktreeLayouts?.[worktree.path]).toBeUndefined();
  });

  function twoViewState(second: { pinned?: boolean } = {}): WorkspaceState {
    const first: TerminalTab = { id: "tab-first", label: "first", sessionId: "session-1" };
    const view: TerminalTab = { id: "tab-view", label: "view", sessionId: "session-1", ...second };
    const leaf = (leafId: string) => ({
      root: { type: "leaf" as const, leafId }, activeLeafId: leafId, expandedLeafId: null,
      sessionIdsByLeafId: { [leafId]: "session-1" },
    });
    return {
      worktrees: [worktree],
      activeWorktreePath: worktree.path,
      sessions: { "session-1": restoredSession("session-1", "restored-backend-1") },
      layout: {
        tabs: [first, view], activeTabId: first.id,
        layoutsByTabId: { [first.id]: leaf("leaf-first"), [view.id]: leaf("leaf-view") },
      },
    };
  }

  it.each([["another tab", false], ["a pinned tab", true]])(
    "closing a session removes its view in %s", async (_name, pinned) => {
      const { services } = createServices();
      const { result } = renderHook(() => useWorkspaceStore({ initialWorktrees: [worktree], services }));
      act(() => result.current.restoreWorkspace(twoViewState({ pinned })));
      expect(result.current.state.layout.tabs).toHaveLength(2);

      await act(async () => {
        await result.current.closeTab("tab-first");
      });

      expect(vi.mocked(services.closeTerminal).mock.calls).toEqual([["restored-backend-1", { removePanes: true }]]);
      expect(result.current.state.layout.tabs).toEqual([]);
      expect(result.current.state.sessions["session-1"]).toBeUndefined();
    });

  it("closes a session shown in a parked workspace", async () => {
    const { services } = createServices();
    const parked: WorkspaceState = { ...twoViewState(), workspaceId: "beta" };
    setWorkspaceSnapshot("beta", parked);
    const { result } = renderHook(() => useWorkspaceStore({ workspaceId: "alpha", initialWorktrees: [worktree], services }));
    act(() => result.current.restoreWorkspace({ ...twoViewState(), workspaceId: "alpha" }));

    await act(async () => {
      await result.current.closeTab("tab-first");
    });

    expect(getWorkspaceSnapshot("beta")?.layout.tabs).toEqual([]);
    expect(getWorkspaceSnapshot("beta")?.sessions["session-1"]).toBeUndefined();
  });

  it("killing a session by its backend id removes every pane showing it", async () => {
    const { services } = createServices();
    const { result } = renderHook(() => useWorkspaceStore({ initialWorktrees: [worktree], services }));
    act(() => result.current.restoreWorkspace(twoViewState()));

    await act(async () => {
      await result.current.killSession("restored-backend-1");
    });

    expect(vi.mocked(services.closeTerminal).mock.calls).toEqual([["restored-backend-1", { removePanes: true }]]);
    expect(result.current.state.layout.tabs).toEqual([]);
    expect(result.current.state.sessions["session-1"]).toBeUndefined();
  });

  it("killing a session that is already gone still removes its panes", async () => {
    const { services } = createServices();
    vi.mocked(services.closeTerminal).mockRejectedValueOnce({ code: "SESSION_NOT_FOUND", message: "gone", details: {} });
    const { result } = renderHook(() => useWorkspaceStore({ initialWorktrees: [worktree], services }));
    act(() => result.current.restoreWorkspace(twoViewState()));

    await act(async () => {
      await result.current.killSession("restored-backend-1");
    });

    expect(result.current.state.layout.tabs).toEqual([]);
  });

  it("closing the window sends no close", async () => {
    const { services } = createServices();
    const { result, unmount } = renderHook(() => useWorkspaceStore({ initialWorktrees: [worktree], services }));
    act(() => result.current.restoreWorkspace(twoViewState()));

    await act(async () => {
      window.dispatchEvent(new window.Event("beforeunload"));
      window.dispatchEvent(new window.Event("pagehide"));
      unmount();
    });

    expect(services.closeTerminal).not.toHaveBeenCalled();
  });

  it("reports a refusal that arrives after the panes are gone", async () => {
    const { services } = createServices();
    let refuse!: (error: unknown) => void;
    services.closeTerminal = vi.fn(() => new Promise<void>((_, reject) => { refuse = reject; }));
    const shown = vi.spyOn(toast, "error");
    const { result } = renderHook(() => useWorkspaceStore({ initialWorktrees: [worktree], services }));
    act(() => result.current.restoreWorkspace(restoredSplitState()));

    vi.useFakeTimers();
    try {
      const closing = result.current.closePane("tab-primary", "leaf-2");
      await act(async () => {
        await vi.advanceTimersByTimeAsync(5_000);
        await closing;
      });
      expect(shown).not.toHaveBeenCalled();
      await act(async () => {
        refuse({ code: "REMOTE_CLOSE_FAILED", message: "transport down", details: {} });
      });
      expect(shown).toHaveBeenCalledTimes(1);
    } finally {
      vi.useRealTimers();
      shown.mockRestore();
    }
  });

  it("keeps every pane when the backend refuses the close", async () => {
    const { services } = createServices();
    const failure = { code: "REMOTE_CLOSE_FAILED", message: "transport down", details: {} };
    services.closeTerminal = vi.fn(async () => { throw failure; });
    const { result } = renderHook(() => useWorkspaceStore({ initialWorktrees: [worktree], services }));
    act(() => result.current.restoreWorkspace(soleTabState(restoredSession("session-sole", "backend-sole"))));

    await act(async () => {
      await result.current.closeTab("tab-sole");
    });

    expect(result.current.state.layout.tabs).toHaveLength(1);
    expect(result.current.state.sessions["session-sole"]).toBeDefined();
  });

  it("bounds the healthy sole-tab exit wait when the backend close never settles", async () => {
    const { services } = createServices();
    services.closeTerminal = vi.fn(() => new Promise<void>(() => {}));
    vi.spyOn(console, "warn").mockImplementation(() => undefined);
    const { result } = renderHook(() => useWorkspaceStore({ initialWorktrees: [worktree], services }));
    act(() => result.current.restoreWorkspace(soleTabState(restoredSession("session-sole", "backend-sole"))));

    vi.useFakeTimers();
    try {
      const closing = result.current.closeTab("tab-sole");
      expect(services.waitForTerminalExit).toHaveBeenCalledWith("backend-sole", 5_000);
      expect(result.current.state.layout.tabs).toHaveLength(1);
      await act(async () => {
        await vi.advanceTimersByTimeAsync(5_000);
      });
      expect(result.current.state.layout.tabs).toHaveLength(0);
      await act(async () => {
        await closing;
      });
    } finally {
      vi.useRealTimers();
    }
  });

  it("removes a connected SSH sole tab once its close is accepted, without awaiting a PTY exit", async () => {
    const { services } = createServices();
    let resolveClose!: () => void;
    services.closeTerminal = vi.fn(() => new Promise<void>((resolve) => { resolveClose = resolve; }));
    const { result } = renderHook(() => useWorkspaceStore({
      workspaceId: "ssh:build",
      initialWorktrees: [worktree],
      services,
    }));
    act(() => result.current.restoreWorkspace({
      ...soleTabState({
        ...restoredSession("session-ssh-sole", "backend-ssh-sole"),
        workspaceId: "ssh:build",
        remoteConnectionState: "connected",
        reconnectLifecycle: "idle",
      }),
      workspaceId: "ssh:build",
    }));

    let closing!: Promise<void>;
    act(() => {
      closing = result.current.closeTab("tab-sole");
    });

    // The pane stays until the close is accepted, and SSH sessions never wait for a PTY exit.
    expect(result.current.state.layout.tabs).toHaveLength(1);
    expect(services.waitForTerminalExit).not.toHaveBeenCalled();
    expect(services.closeTerminal).toHaveBeenCalledWith("backend-ssh-sole", { removePanes: true });

    await act(async () => {
      resolveClose();
      await closing;
    });
    expect(result.current.state.layout.tabs).toHaveLength(0);
  });
});

describe("worktree tab and session isolation", () => {
  it("never exposes the outgoing workspace state under the incoming workspace id", () => {
    const { services } = createServices();
    const alphaState: WorkspaceState = {
      ...restoredTwoTabState(),
      workspaceId: "alpha",
    };
    const betaState: WorkspaceState = {
      ...restoredTwoTabState(),
      workspaceId: "beta",
      worktrees: [featureWorktree],
      activeWorktreePath: featureWorktree.path,
      sessions: Object.fromEntries(
        Object.entries(restoredTwoTabState().sessions).map(([id, session]) => [
          id,
          {
            ...session,
            cwd: featureWorktree.path,
            worktreePath: featureWorktree.path,
            workspaceId: "beta",
            worktree: { wsId: "ws-main", slug: "feature" },
          },
        ]),
      ),
    };
    setWorkspaceSnapshot("alpha", alphaState);
    setWorkspaceSnapshot("beta", betaState);

    const observed: Array<{
      requestedWorkspaceId: string;
      stateWorkspaceId: string | undefined;
      activeWorktreePath: string | null;
    }> = [];
    const { rerender } = renderHook(
      ({ workspaceId }: { workspaceId: string }) => {
        const store = useWorkspaceStore({ workspaceId, services });
        observed.push({
          requestedWorkspaceId: workspaceId,
          stateWorkspaceId: store.state.workspaceId,
          activeWorktreePath: store.state.activeWorktreePath,
        });
        return store;
      },
      { initialProps: { workspaceId: "alpha" } },
    );

    observed.length = 0;
    rerender({ workspaceId: "beta" });

    expect(observed).not.toHaveLength(0);
    expect(observed).toEqual(
      observed.map(() => ({
        requestedWorkspaceId: "beta",
        stateWorkspaceId: "beta",
        activeWorktreePath: featureWorktree.path,
      })),
    );
  });

  it("retains target workspace tabs and avoids spawning terminals across alpha -> beta -> alpha switch under render retries", async () => {
    const { services } = createServices();
    const alphaTab: TerminalTab = { id: "tab-alpha", label: "alpha", sessionId: "session-alpha" };
    const betaTab: TerminalTab = { id: "tab-beta", label: "beta", sessionId: "session-beta" };

    const alphaState: WorkspaceState = {
      workspaceId: "alpha",
      worktrees: [worktree],
      activeWorktreePath: worktree.path,
      sessions: {
        "session-alpha": restoredSession("session-alpha", "restored-backend-alpha", worktree.path),
      },
      layout: createLayoutState([alphaTab], alphaTab.id),
      worktreeLayouts: {},
      activityBySessionId: {},
    };

    const betaState: WorkspaceState = {
      workspaceId: "beta",
      worktrees: [featureWorktree],
      activeWorktreePath: featureWorktree.path,
      sessions: {
        "session-beta": restoredSession("session-beta", "restored-backend-beta", featureWorktree.path),
      },
      layout: createLayoutState([betaTab], betaTab.id),
      worktreeLayouts: {},
      activityBySessionId: {},
    };

    setWorkspaceSnapshot("alpha", alphaState);
    setWorkspaceSnapshot("beta", betaState);

    (services.spawnTerminal as any).mockClear();

    const { result, rerender } = renderHook(
      ({ workspaceId }: { workspaceId: string }) =>
        useWorkspaceStore({ workspaceId, services }),
      {
        initialProps: { workspaceId: "alpha" },
        wrapper: StrictMode,
      },
    );

    expect(result.current.state.workspaceId).toBe("alpha");
    expect(result.current.state.layout.tabs.map((t) => t.id)).toEqual(["tab-alpha"]);

    rerender({ workspaceId: "beta" });
    expect(result.current.state.workspaceId).toBe("beta");
    expect(result.current.state.layout.tabs.map((t) => t.id)).toEqual(["tab-beta"]);

    rerender({ workspaceId: "alpha" });
    expect(result.current.state.workspaceId).toBe("alpha");
    expect(result.current.state.layout.tabs.map((t) => t.id)).toEqual(["tab-alpha"]);

    await act(async () => {
      await result.current.ensureTabForWorktree(worktree);
    });

    expect(result.current.state.layout.tabs.map((t) => t.id)).toEqual(["tab-alpha"]);
    expect(services.spawnTerminal).not.toHaveBeenCalled();
  });

  it("immediately updates activeWorktreePath when ensureTabForWorktree switches to an unpopulated worktree while spawn is pending", async () => {
    let resolveDeferredSpawnB: (backendId: string) => void = () => {
      throw new Error("resolveDeferredSpawnB not initialized");
    };
    const deferredSpawnBPromise = new Promise<string>((resolve) => {
      resolveDeferredSpawnB = resolve;
    });

    const { services } = createServices();
    let sessionNumber = 0;
    vi.mocked(services.spawnTerminal).mockImplementation(async (request) => {
      if (request.worktree?.slug === "feature" || request.cwd === featureWorktree.path) {
        return deferredSpawnBPromise;
      }
      return `backend-${++sessionNumber}`;
    });

    const { result } = renderHook(() =>
      useWorkspaceStore({ initialWorktrees: [worktree, featureWorktree], services }),
    );

    let tabA: string | null = null;
    await act(async () => {
      tabA = openedTab(await result.current.openTab(worktree, "worktree-A-tab"));
    });
    if (!tabA) throw new Error("tabA was not created");

    expect(result.current.state.activeWorktreePath).toBe(worktree.path);
    expect(result.current.state.layout.tabs.map((t) => t.id)).toEqual([tabA]);
    expect(result.current.state.layout.tabs).toHaveLength(1);
    expect(services.spawnTerminal).toHaveBeenCalledTimes(1);

    // Trigger switch to unpopulated worktree B while spawn is held unresolved
    let switchPromise: Promise<string | null> | null = null;
    act(() => {
      switchPromise = result.current.ensureTabForWorktree(featureWorktree);
    });
    if (!switchPromise) throw new Error("switchPromise was not created");

    // While spawn is in-flight, activeWorktreePath is immediately updated to featureWorktree
    // and outgoing worktree A's tabs are parked
    expect(result.current.state.activeWorktreePath).toBe(featureWorktree.path);
    expect(result.current.state.worktreeLayouts?.[worktree.path]?.tabs.map((t) => t.id)).toEqual([tabA]);

    // Resolve B's spawn
    let tabBId: string | null = null;
    await act(async () => {
      resolveDeferredSpawnB("backend-feature-1");
      tabBId = await switchPromise;
    });

    // Final state assertions: active worktree is B, layout contains B's tab, exactly 1 terminal spawned for B (2 total)
    expect(result.current.state.activeWorktreePath).toBe(featureWorktree.path);
    expect(tabBId).toBeTruthy();
    expect(result.current.state.layout.tabs.map((t) => t.id)).toEqual([tabBId]);
    expect(result.current.state.layout.activeTabId).toBe(tabBId);
    expect(services.spawnTerminal).toHaveBeenCalledTimes(2);
  });

  it("dispatches SELECT_WORKTREE and adds worktree to worktrees list immediately when ensureTabForWorktree called for new worktree", async () => {
    let resolveDeferredSpawn: (backendId: string) => void = () => {
      throw new Error("resolveDeferredSpawn not initialized");
    };
    const deferredSpawnPromise = new Promise<string>((resolve) => {
      resolveDeferredSpawn = resolve;
    });

    const newWorktree: Worktree = {
      ...worktree,
      path: "/repo/extra",
      branch: "refs/heads/orca/ws-main/extra",
    };

    const { services } = createServices();
    vi.mocked(services.spawnTerminal).mockImplementation(async (request) => {
      if (request.cwd === newWorktree.path) {
        return deferredSpawnPromise;
      }
      return "backend-1";
    });

    const { result } = renderHook(() =>
      useWorkspaceStore({ initialWorktrees: [worktree], services }),
    );

    expect(result.current.state.activeWorktreePath).toBe(worktree.path);
    expect(result.current.state.worktrees.map((w) => w.path)).toEqual([worktree.path]);

    let switchPromise: Promise<string | null> | null = null;
    act(() => {
      switchPromise = result.current.ensureTabForWorktree(newWorktree);
    });
    if (!switchPromise) throw new Error("switchPromise was not created");

    // Immediately updates activeWorktreePath and ensures newWorktree in worktrees list before terminal spawn finishes
    expect(result.current.state.activeWorktreePath).toBe(newWorktree.path);
    expect(result.current.state.worktrees.map((w) => w.path)).toContain(newWorktree.path);

    // Resolve spawn
    let newTabId: string | null = null;
    await act(async () => {
      resolveDeferredSpawn("backend-extra-1");
      newTabId = await switchPromise;
    });

    expect(result.current.state.activeWorktreePath).toBe(newWorktree.path);
    expect(result.current.state.layout.tabs.map((t) => t.id)).toEqual([newTabId]);
  });

  it("re-attaches a session the daemon still runs in the clicked worktree instead of spawning a second shell", async () => {
    const { services } = createServices();
    vi.mocked(services.listTerminalSessions!).mockResolvedValue([
      { sessionId: "backend-orphan", worktreePath: featureWorktree.path, daemonEpoch: "9", incarnation: "life-9", running: true },
    ]);
    const { result } = renderHook(() =>
      useWorkspaceStore({ initialWorktrees: [worktree, featureWorktree], services }),
    );

    let tabId: string | null = null;
    await act(async () => {
      tabId = await result.current.ensureTabForWorktree(featureWorktree);
    });

    expect(tabId).toBeTruthy();
    expect(services.spawnTerminal).not.toHaveBeenCalled();
    expect(services.splitCreate).not.toHaveBeenCalled();
    expect(result.current.state.activeWorktreePath).toBe(featureWorktree.path);
    const adopted = Object.values(result.current.state.sessions).find(
      (session) => session.backendSessionId === "backend-orphan",
    );
    expect(adopted).toBeDefined();
    expect(adopted?.incarnation).toBe("life-9");
    expect(adopted?.daemonEpoch).toBe("9");
    expect(result.current.state.layout.tabs.map((tab) => tab.id)).toEqual([tabId]);
  });

  it("spawns as before when no live session of the clicked worktree exists", async () => {
    const { services } = createServices();
    vi.mocked(services.listTerminalSessions!).mockResolvedValue([
      { sessionId: "backend-other", worktreePath: worktree.path, running: true },
    ]);
    const { result } = renderHook(() =>
      useWorkspaceStore({ initialWorktrees: [worktree, featureWorktree], services }),
    );

    await act(async () => {
      await result.current.ensureTabForWorktree(featureWorktree);
    });

    expect(services.spawnTerminal).toHaveBeenCalledTimes(1);
    expect(Object.values(result.current.state.sessions).map((session) => session.backendSessionId)).toEqual([
      "backend-1",
    ]);
  });

  it("keeps a running session's tab when its worktree disappears from the listing", async () => {
    const { services } = createServices();
    const { result } = renderHook(() =>
      useWorkspaceStore({ initialWorktrees: [worktree, featureWorktree], services }),
    );
    await act(async () => {
      await result.current.openTab(worktree);
      await result.current.openTab(featureWorktree);
    });
    const featureBackend = Object.values(result.current.state.sessions).find(
      (session) => session.cwd === featureWorktree.path,
    )?.backendSessionId;
    expect(featureBackend).toBeTruthy();

    // The daemon still runs the feature shell even though the listing no longer names it.
    vi.mocked(services.listTerminalSessions!).mockResolvedValue([
      { sessionId: featureBackend!, worktreePath: featureWorktree.path, running: true },
    ]);
    await act(async () => {
      await result.current.syncWorktrees([worktree]);
    });

    // The row stays with the pane, so that it can still be chosen and is saved.
    expect(result.current.state.worktrees).toEqual([worktree, featureWorktree]);
    expect(
      Object.values(result.current.state.sessions).some((session) => session.backendSessionId === featureBackend),
    ).toBe(true);
    expect(services.closeTerminal).not.toHaveBeenCalledWith(featureBackend);
    expect(services.closeTerminal).not.toHaveBeenCalled();
  });

  it("still prunes a session the daemon no longer runs when its worktree disappears", async () => {
    const { services } = createServices();
    const { result } = renderHook(() =>
      useWorkspaceStore({ initialWorktrees: [worktree, featureWorktree], services }),
    );
    await act(async () => {
      await result.current.openTab(worktree);
      await result.current.openTab(featureWorktree);
    });
    const featureBackend = Object.values(result.current.state.sessions).find(
      (session) => session.cwd === featureWorktree.path,
    )?.backendSessionId;

    vi.mocked(services.listTerminalSessions!).mockResolvedValue([]);
    await act(async () => {
      await result.current.syncWorktrees([worktree]);
    });

    expect(
      Object.values(result.current.state.sessions).some((session) => session.backendSessionId === featureBackend),
    ).toBe(false);
    expect(services.closeTerminal).toHaveBeenCalledWith(featureBackend);
  });

  it("maintains independent tabs and sessions per worktree when switching between worktrees", async () => {
    const { services } = createServices();
    const { result } = renderHook(() =>
      useWorkspaceStore({ initialWorktrees: [worktree, featureWorktree], services }),
    );

    let tabA1!: string;
    let tabA2!: string;
    let tabB1!: string;

    await act(async () => {
      tabA1 = openedTab(await result.current.openTab(worktree, "main-1"));
      tabA2 = openedTab(await result.current.openTab(worktree, "main-2"));
    });

    expect(result.current.state.activeWorktreePath).toBe(worktree.path);
    expect(result.current.state.layout.tabs.map((t) => t.id)).toEqual([tabA1, tabA2]);

    await act(async () => {
      tabB1 = openedTab(await result.current.openTab(featureWorktree, "feature-1"));
    });

    // Selecting worktree B must display only worktree B's tabs, without worktree A's tabs
    expect(result.current.state.activeWorktreePath).toBe(featureWorktree.path);
    expect(result.current.state.layout.tabs.map((t) => t.id)).toEqual([tabB1]);

    // Switching back to worktree A must restore worktree A's tabs without worktree B's tabs
    await act(async () => {
      await result.current.ensureTabForWorktree(worktree);
    });

    expect(result.current.state.activeWorktreePath).toBe(worktree.path);
    expect(result.current.state.layout.tabs.map((t) => t.id)).toEqual([tabA1, tabA2]);
  });

  it("isolates browser tabs to the worktree in which they were created", async () => {
    (window as any).__TAURI_INTERNALS__ = {
      invoke: vi.fn(async (cmd: string) => {
        if (cmd === "cmd_browser_create") {
          return {
            browserId: "browser-mock-1",
            webviewLabel: "browser-webview-1",
            workspaceId: "ws-main",
            worktreePath: worktree.path,
            profileId: "default",
            generation: 1,
            url: "http://localhost:3000/docs",
            title: "Docs",
            loading: false,
            canGoBack: false,
            canGoForward: false,
            zoomFactor: 1,
            loadError: null,
            visible: true,
          };
        }
        return undefined;
      }),
    };

    const { services } = createServices();
    const { result } = renderHook(() =>
      useWorkspaceStore({ initialWorktrees: [worktree, featureWorktree], services }),
    );

    let terminalTabA!: string;
    let browserTabA!: string;
    let terminalTabB!: string;

    await act(async () => {
      terminalTabA = openedTab(await result.current.openTab(worktree, "terminal-A"));
      browserTabA = openedTab(await result.current.createBrowserTab("http://localhost:3000/docs", "Docs"));
    });

    expect(result.current.state.activeWorktreePath).toBe(worktree.path);
    expect(result.current.state.layout.tabs.map((t) => t.id)).toEqual([terminalTabA, browserTabA]);

    await act(async () => {
      terminalTabB = openedTab(await result.current.openTab(featureWorktree, "terminal-B"));
    });

    // Worktree B should have its own tab set and not show Worktree A's browser tab
    expect(result.current.state.activeWorktreePath).toBe(featureWorktree.path);
    expect(result.current.state.layout.tabs.map((t) => t.id)).toEqual([terminalTabB]);
  });

  it("navigates across five parked workspaces with 20 live terminal tabs each as a state-only operation", async () => {
    const { services } = createServices();
    const parkedWorktrees: Worktree[] = Array.from({ length: 5 }, (_, i) => ({
      path: `/repo/parked-${i}`,
      head: `commit-${i}`,
      branch: `refs/heads/orca/ws-${i}/feature-${i}`,
      bare: false,
      detached: false,
      locked: null,
      prunable: null,
    }));

    const allWorktrees = [worktree, ...parkedWorktrees];
    const sessions: Record<string, TerminalSession> = {};
    const worktreeLayouts: Record<string, LayoutState> = {};

    for (let w = 0; w < 5; w++) {
      const wt = parkedWorktrees[w];
      const tabs: TerminalTab[] = [];
      for (let t = 0; t < 20; t++) {
        const sessionId = `session-parked-${w}-${t}`;
        const backendSessionId = `backend-parked-${w}-${t}`;
        const tabId = `tab-parked-${w}-${t}`;
        sessions[sessionId] = {
          id: sessionId,
          cwd: wt.path,
          workspaceId: "ws-main",
          worktree: { wsId: `ws-${w}`, slug: `feature-${w}` },
          backendSessionId,
          lifecycle: "working",
        };
        tabs.push({
          id: tabId,
          label: `tab-${w}-${t}`,
          sessionId,
        });
      }
      worktreeLayouts[wt.path] = createLayoutState(tabs, tabs[0].id);
    }

    const primaryTab: TerminalTab = { id: "tab-main", label: "main", sessionId: "session-main" };
    sessions["session-main"] = restoredSession("session-main", "restored-main-backend", worktree.path);

    const initialState: WorkspaceState = {
      worktrees: allWorktrees,
      activeWorktreePath: worktree.path,
      sessions,
      layout: createLayoutState([primaryTab], primaryTab.id),
      worktreeLayouts,
      activityBySessionId: {},
    };

    const { result } = renderHook(() =>
      useWorkspaceStore({ initialWorktrees: allWorktrees, services }),
    );

    act(() => {
      result.current.restoreWorkspace(initialState);
    });

    expect(Object.keys(result.current.state.worktreeLayouts ?? {})).toHaveLength(5);
    for (let w = 0; w < 5; w++) {
      expect(result.current.state.worktreeLayouts![parkedWorktrees[w].path].tabs).toHaveLength(20);
    }
    expect(Object.keys(result.current.state.sessions)).toHaveLength(101);

    (services.spawnTerminal as any).mockClear();
    (services.closeTerminal as any).mockClear();
    (services.waitForTerminalExit as any).mockClear();
    (services.getTerminalCwd as any).mockClear();
    (services.ensureTerminalEvents as any).mockClear();

    // 1. Activate parked workspace 0 via ensureTabForWorktree
    let activeTabId!: string | null;
    await act(async () => {
      activeTabId = await result.current.ensureTabForWorktree(parkedWorktrees[0]);
    });
    expect(activeTabId).toBe("tab-parked-0-0");
    expect(result.current.state.activeWorktreePath).toBe(parkedWorktrees[0].path);
    expect(result.current.state.layout.tabs).toHaveLength(20);
    expect(result.current.state.layout.activeTabId).toBe("tab-parked-0-0");

    // Switch tabs within active workspace 0
    act(() => {
      result.current.activateTab("tab-parked-0-5");
    });
    expect(result.current.state.layout.activeTabId).toBe("tab-parked-0-5");
    act(() => {
      result.current.activateTab("tab-parked-0-19");
    });
    expect(result.current.state.layout.activeTabId).toBe("tab-parked-0-19");

    // 2. Navigate through all remaining parked workspaces (1 through 4)
    for (let w = 1; w < 5; w++) {
      const wt = parkedWorktrees[w];
      await act(async () => {
        activeTabId = await result.current.ensureTabForWorktree(wt);
      });
      expect(activeTabId).toBe(`tab-parked-${w}-0`);
      expect(result.current.state.activeWorktreePath).toBe(wt.path);
      expect(result.current.state.layout.tabs).toHaveLength(20);
      expect(result.current.state.layout.activeTabId).toBe(`tab-parked-${w}-0`);

      // Activate an internal tab in each workspace
      const targetTabId = `tab-parked-${w}-${(w * 3) % 20}`;
      act(() => {
        result.current.activateTab(targetTabId);
      });
      expect(result.current.state.layout.activeTabId).toBe(targetTabId);
    }

    // 3. Jump directly to a tab in parked workspace 2 via activateTab cross-workspace activation
    act(() => {
      result.current.activateTab("tab-parked-2-14");
    });
    expect(result.current.state.activeWorktreePath).toBe(parkedWorktrees[2].path);
    expect(result.current.state.layout.activeTabId).toBe("tab-parked-2-14");
    expect(result.current.state.layout.tabs).toHaveLength(20);

    // 4. Return to parked workspace 0 via ensureTabForWorktree and verify remembered active tab
    await act(async () => {
      activeTabId = await result.current.ensureTabForWorktree(parkedWorktrees[0]);
    });
    expect(activeTabId).toBe("tab-parked-0-19");
    expect(result.current.state.activeWorktreePath).toBe(parkedWorktrees[0].path);
    expect(result.current.state.layout.activeTabId).toBe("tab-parked-0-19");
    expect(result.current.state.layout.tabs).toHaveLength(20);

    // Explicit assertions verifying zero side-effects and pure state transitions
    expect(services.spawnTerminal).not.toHaveBeenCalled();
    expect(services.closeTerminal).not.toHaveBeenCalled();
    expect(services.waitForTerminalExit).not.toHaveBeenCalled();
    expect(services.ensureTerminalEvents).not.toHaveBeenCalled();
    expect(services.getTerminalCwd).not.toHaveBeenCalled();

    // Verify all 101 live sessions remain intact with valid backend metadata
    expect(Object.keys(result.current.state.sessions)).toHaveLength(101);
    for (let w = 0; w < 5; w++) {
      for (let t = 0; t < 20; t++) {
        const session = result.current.state.sessions[`session-parked-${w}-${t}`];
        expect(session).toBeDefined();
        expect(session.backendSessionId).toBe(`backend-parked-${w}-${t}`);
        expect(session.cwd).toBe(parkedWorktrees[w].path);
      }
    }
  });

  it("closes browser when closing the sole browser tab", async () => {
    const closeBrowserSpy = vi.spyOn(browserTauri, "closeBrowser").mockResolvedValue(undefined);
    const { services } = createServices();
    const { result } = renderHook(() =>
      useWorkspaceStore({ initialWorktrees: [worktree], services }),
    );

    const singleBrowserTab: BrowserTab = {
      kind: "browser",
      id: "tab-browser-1",
      label: "Docs",
      browserId: "browser-123",
      url: "http://localhost:3000/docs",
      worktreePath: worktree.path,
    };

    const singleBrowserState: WorkspaceState = {
      worktrees: [worktree],
      activeWorktreePath: worktree.path,
      sessions: {},
      layout: {
        tabs: [singleBrowserTab],
        activeTabId: singleBrowserTab.id,
        layoutsByTabId: {
          [singleBrowserTab.id]: {
            root: { type: "leaf", leafId: "leaf-browser" },
            activeLeafId: "leaf-browser",
            expandedLeafId: null,
            sessionIdsByLeafId: {},
          },
        },
      },
      activityBySessionId: {},
    };

    act(() => {
      result.current.restoreWorkspace(singleBrowserState);
    });

    expect(result.current.state.layout.tabs).toHaveLength(1);
    expect(result.current.state.layout.tabs[0].kind).toBe("browser");

    await act(async () => {
      await result.current.closeTab("tab-browser-1");
    });

    expect(closeBrowserSpy).toHaveBeenCalledWith("browser-123");
    expect(services.spawnTerminal).not.toHaveBeenCalled();
    expect(result.current.state.layout.tabs).toHaveLength(0);
    expect(result.current.state.layout.activeTabId).toBeNull();
    expect(Object.keys(result.current.state.sessions)).toHaveLength(0);
    closeBrowserSpy.mockRestore();
  });

  describe("REBIND_SESSION_BACKEND reducer and ensureSessionBackends", () => {
    it("updates only the target session with backendSessionId and running lifecycle, missing sessionId is a no-op", () => {
      const initialTerminalState: WorkspaceState = {
        worktrees: [worktree],
        activeWorktreePath: worktree.path,
        sessions: {
          "session-target": {
            id: "session-target",
            cwd: "/repo/main/sub",
            worktreePath: worktree.path,
            workspaceId: "ws-main",
            worktree: { wsId: "ws-main", slug: "main" },
            backendSessionId: null,
            lifecycle: "exited",
          },
          "session-other": {
            id: "session-other",
            cwd: worktree.path,
            worktreePath: worktree.path,
            workspaceId: "ws-main",
            worktree: { wsId: "ws-main", slug: "main" },
            backendSessionId: "backend-existing",
            lifecycle: "working",
          },
        },
        layout: createLayoutState([
          { kind: "terminal", id: "tab-1", label: "Tab 1", sessionId: "session-target" },
          { kind: "terminal", id: "tab-2", label: "Tab 2", sessionId: "session-other" },
        ]),
      };

      const updatedState = workspaceReducer(initialTerminalState, {
        type: "REBIND_SESSION_BACKEND",
        sessionId: "session-target",
        backendSessionId: "backend-new-123",
      } as any);

      expect(updatedState.sessions["session-target"]).toEqual({
        ...initialTerminalState.sessions["session-target"],
        backendSessionId: "backend-new-123",
        lifecycle: "running",
        processState: "running",
        exitCode: null,
        exitReason: null,
        reconnectLifecycle: "idle",
        reconnectError: null,
        backendUnavailableReason: null,
        reconnectRequestId: null,
        daemonEpoch: null,
        lastOutputSequence: null,
        recoveryKey: JSON.stringify(["local", "session-target", "backend-new-123", null]),
        recoveryState: null,
      });
      expect(updatedState.sessions["session-other"]).toBe(initialTerminalState.sessions["session-other"]);

      const noOpState = workspaceReducer(initialTerminalState, {
        type: "REBIND_SESSION_BACKEND",
        sessionId: "non-existent-session",
        backendSessionId: "backend-new-456",
      } as any);
      expect(noOpState).toBe(initialTerminalState);
    });

    it("REBIND_SESSION_BACKEND on paired workspace updates remoteConnectionState to connected", () => {
      const pairedWs = "daemon:111122223333444455556666777788889999aaaabbbbccccddddeeeeffff0000";
      const initialState: WorkspaceState = {
        worktrees: [worktree],
        activeWorktreePath: worktree.path,
        sessions: {
          "paired-pane": {
            id: "paired-pane",
            cwd: "/remote/path",
            worktreePath: "/remote/path",
            workspaceId: pairedWs,
            worktree: null,
            backendSessionId: null,
            lifecycle: "exited",
            remoteConnectionState: "expired",
            remoteFailure: null,
          },
        },
        layout: createLayoutState([
          { kind: "terminal", id: "tab-1", label: "Tab 1", sessionId: "paired-pane" },
        ]),
      };

      const nextState = workspaceReducer(initialState, {
        type: "REBIND_SESSION_BACKEND",
        sessionId: "paired-pane",
        backendSessionId: "daemon-session:new-proxy",
      });

      expect(nextState.sessions["paired-pane"]).toMatchObject({
        backendSessionId: "daemon-session:new-proxy",
        remoteConnectionState: "connected",
        remoteGeneration: 1,
        remoteFailure: null,
        remoteReplayGap: null,
        lifecycle: "running",
        processState: "running",
      });
    });

    it("SESSION_REMOTE_STATUS missing records the transport state without ending the session", () => {
      // A daemon that does not know the session says nothing about the remote process: a draining
      // predecessor may still own it. Only `expired` is a daemon-confirmed process exit.
      const initialState: WorkspaceState = {
        worktrees: [worktree],
        activeWorktreePath: worktree.path,
        sessions: {
          "remote-pane": {
            id: "remote-pane",
            cwd: "/srv/project",
            worktreePath: worktree.path,
            workspaceId: "ssh:host-one:project",
            worktree: null,
            backendSessionId: "remote-backend",
            lifecycle: "working",
            remoteConnectionState: "connected",
            remoteGeneration: 3,
          },
        },
        layout: createLayoutState([
          { kind: "terminal", id: "tab-remote", label: "SSH", sessionId: "remote-pane" },
        ]),
        activityBySessionId: {
          "remote-pane": { state: "working", title: "Claude", isAgent: true, agentType: "claude" },
        },
      };

      const nextState = workspaceReducer(initialState, {
        type: "SESSION_REMOTE_STATUS",
        status: { sessionId: "remote-backend", state: "missing", generation: 4, failure: null, replayGap: null },
      });

      expect(nextState.sessions["remote-pane"]).toMatchObject({
        backendSessionId: "remote-backend",
        remoteConnectionState: "missing",
        remoteGeneration: 4,
        lifecycle: "working",
      });
      expect(nextState.activityBySessionId?.["remote-pane"]?.state).toBe("working");
    });

    it("ensureSessionBackends calls spawnTerminal exactly once for sessions with null backendSessionId and rebinds them", async () => {
      const { services } = createServices();
      const { result } = renderHook(() =>
        useWorkspaceStore({ initialWorktrees: [worktree], services }),
      );

      const stateWithDeadSessions: WorkspaceState = {
        worktrees: [worktree],
        activeWorktreePath: worktree.path,
        sessions: {
          "session-1": {
            id: "session-1",
            cwd: "/repo/main/nested",
            worktreePath: worktree.path,
            workspaceId: "ws-main",
            worktree: { wsId: "ws-main", slug: "main" },
            backendSessionId: null,
            lifecycle: "exited",
          },
          "session-2": {
            id: "session-2",
            cwd: "/repo/main",
            worktreePath: worktree.path,
            workspaceId: "ws-main",
            worktree: null,
            backendSessionId: null,
            lifecycle: "exited",
          },
          "session-live": {
            id: "session-live",
            cwd: worktree.path,
            worktreePath: worktree.path,
            workspaceId: "ws-main",
            worktree: { wsId: "ws-main", slug: "main" },
            backendSessionId: "backend-already-live",
            lifecycle: "working",
          },
        },
        layout: createLayoutState([
          { kind: "terminal", id: "tab-1", label: "Tab 1", sessionId: "session-1" },
          { kind: "terminal", id: "tab-2", label: "Tab 2", sessionId: "session-2" },
          { kind: "terminal", id: "tab-3", label: "Tab 3", sessionId: "session-live" },
        ]),
      };

      act(() => {
        result.current.restoreWorkspace(stateWithDeadSessions);
      });

      await act(async () => {
        await (result.current as any).ensureSessionBackends(["session-1", "session-2", "session-live"]);
      });

      expect(services.spawnTerminal).toHaveBeenCalledTimes(2);
      expect(services.spawnTerminal).toHaveBeenCalledWith({
        workspaceId: expect.any(String),
        worktree: { wsId: "ws-main", slug: "main" },
        cwd: "/repo/main/nested",
      });
      expect(services.spawnTerminal).toHaveBeenCalledWith({
        workspaceId: expect.any(String),
        worktree: null,
        cwd: "/repo/main",
      });

      expect(result.current.state.sessions["session-1"].backendSessionId).toBe("backend-1");
      expect(result.current.state.sessions["session-1"].lifecycle).toBe("running");
      expect(result.current.state.sessions["session-2"].backendSessionId).toBe("backend-2");
      expect(result.current.state.sessions["session-2"].lifecycle).toBe("running");
      expect(result.current.state.sessions["session-live"].backendSessionId).toBe("backend-already-live");
      expect(result.current.state.sessions["session-live"].lifecycle).toBe("working");

      // Does not spawn again for already bound sessions
      (services.spawnTerminal as any).mockClear();
      await act(async () => {
        await (result.current as any).ensureSessionBackends(["session-1", "session-2", "session-live"]);
      });
      expect(services.spawnTerminal).not.toHaveBeenCalled();
    });

    it("guards against concurrent double-spawns and retries on spawn failure after clearing in-flight guard", async () => {
      let deferredSpawn!: { resolve: (id: string) => void; reject: (err: Error) => void; promise: Promise<string>; started: Promise<void>; start: () => void };
      const resetDeferred = () => {
        let resolve!: (id: string) => void;
        let reject!: (err: Error) => void;
        const promise = new Promise<string>((res, rej) => {
          resolve = res;
          reject = rej;
        });
        let start!: () => void;
        const started = new Promise<void>((resolveStarted) => { start = resolveStarted; });
        deferredSpawn = { resolve, reject, promise, started, start };
      };
      resetDeferred();

      const { services } = createServices();
      services.spawnTerminal = vi.fn(() => { deferredSpawn.start(); return deferredSpawn.promise; });

      const { result } = renderHook(() =>
        useWorkspaceStore({ initialWorktrees: [worktree], services }),
      );

      const state: WorkspaceState = {
        worktrees: [worktree],
        activeWorktreePath: worktree.path,
        sessions: {
          "session-inflight": {
            id: "session-inflight",
            cwd: worktree.path,
            worktreePath: worktree.path,
            workspaceId: "ws-main",
            worktree: null,
            backendSessionId: null,
            lifecycle: "exited",
          },
        },
        layout: createLayoutState([{ kind: "terminal", id: "tab-1", label: "Tab 1", sessionId: "session-inflight" }]),
      };

      act(() => {
        result.current.restoreWorkspace(state);
      });

      // 1. Concurrent calls while spawn is in flight
      let call1!: Promise<void>;
      let call2!: Promise<void>;
      act(() => {
        call1 = (result.current as any).ensureSessionBackends(["session-inflight"]);
        call2 = (result.current as any).ensureSessionBackends(["session-inflight"]);
      });
      await act(async () => {
        await deferredSpawn.started;
      });

      expect(services.spawnTerminal).toHaveBeenCalledTimes(1);

      // 2. Surface the spawn error and still clear the in-flight entry for retry.
      await act(async () => {
        const error = new Error("PTY spawn failed");
        const rejected = expect(Promise.all([call1, call2])).rejects.toBe(error);
        deferredSpawn.reject(error);
        await rejected;
      });

      expect(result.current.state.sessions["session-inflight"].backendSessionId).toBeNull();

      // 3. Retry after failure - should attempt spawn again
      resetDeferred();
      let retryCall!: Promise<void>;
      act(() => {
        retryCall = (result.current as any).ensureSessionBackends(["session-inflight"]);
      });
      await act(async () => {
        await deferredSpawn.started;
      });
      expect(services.spawnTerminal).toHaveBeenCalledTimes(2);

      await act(async () => {
        deferredSpawn.resolve("backend-success-after-retry");
        await retryCall;
      });

      expect(result.current.state.sessions["session-inflight"].backendSessionId).toBe("backend-success-after-retry");
      expect(result.current.state.sessions["session-inflight"].lifecycle).toBe("running");
    });

    it("SESSION_SCREEN_ACTIVITY sets session.agentType when agentType is inferred from manifestId and session.agentType was unset", () => {
      const baseState = restoredSplitState();
      expect(baseState.sessions["session-1"].agentType).toBeUndefined();

      const nextState = workspaceReducer(baseState, {
        type: "SESSION_SCREEN_ACTIVITY",
        tabId: "tab-primary",
        sessionId: "session-1",
        state: "working",
        ruleId: "omo_screen",
        manifestId: "omo",
        providerSession: { key: "session_id", id: "omo-sess-456" },
      });

      expect(nextState.sessions["session-1"].agentType).toBe("omo");
      expect(nextState.sessions["session-1"].providerSession).toEqual({ key: "session_id", id: "omo-sess-456" });
    });

    it("SESSION_SCREEN_ACTIVITY does not latch session.agentType without providerSession for authoritative agents", () => {
      const baseState = restoredSplitState();
      expect(baseState.sessions["session-1"].agentType).toBeUndefined();

      const nextState = workspaceReducer(baseState, {
        type: "SESSION_SCREEN_ACTIVITY",
        tabId: "tab-primary",
        sessionId: "session-1",
        state: "working",
        ruleId: "copilot_screen",
        manifestId: "copilot",
      });

      // session.agentType must NOT be latched without verified providerSession
      expect(nextState.sessions["session-1"].agentType).toBeUndefined();
      expect(nextState.sessions["session-1"].providerSession).toBeUndefined();
      // activityBySessionId still reflects active agent for visual feedback
      expect(nextState.activityBySessionId?.["session-1"]?.isAgent).toBe(true);
      expect(nextState.activityBySessionId?.["session-1"]?.agentType).toBe("copilot");
    });

    it("APPLY_PROVIDER_SESSION sets providerSession and agentType when session.agentType is unset", () => {
      const baseState = restoredSplitState();
      expect(baseState.sessions["session-1"].agentType).toBeUndefined();
      expect(baseState.sessions["session-1"].providerSession).toBeUndefined();

      const nextState = workspaceReducer(baseState, {
        type: "APPLY_PROVIDER_SESSION",
        sessionId: "session-1",
        providerSession: { key: "session_id", id: "claude-sess-789" },
        agentType: "claude",
      });

      expect(nextState.sessions["session-1"].agentType).toBe("claude");
      expect(nextState.sessions["session-1"].providerSession).toEqual({ key: "session_id", id: "claude-sess-789" });
    });

    it("APPLY_PROVIDER_SESSION adopts the id of a conversation the agent opened later", () => {
      // `/new` gives the same pane a new conversation. Keeping the first id here is what made a
      // restart resume the conversation the user had already left.
      const withFirstConversation = workspaceReducer(restoredSplitState(), {
        type: "APPLY_PROVIDER_SESSION",
        sessionId: "session-1",
        providerSession: { key: "session_id", id: "claude-first" },
        agentType: "claude",
      });

      const afterNew = workspaceReducer(withFirstConversation, {
        type: "APPLY_PROVIDER_SESSION",
        sessionId: "session-1",
        providerSession: { key: "session_id", id: "claude-after-new" },
        agentType: "claude",
      });

      expect(afterNew.sessions["session-1"].providerSession).toEqual({ key: "session_id", id: "claude-after-new" });
      expect(afterNew.sessions["session-1"].agentType).toBe("claude");
    });

    it("APPLY_PROVIDER_SESSION keeps state identity when a repeated probe reports the same id", () => {
      const baseState = workspaceReducer(restoredSplitState(), {
        type: "APPLY_PROVIDER_SESSION",
        sessionId: "session-1",
        providerSession: { key: "session_id", id: "claude-first" },
        agentType: "claude",
      });

      const repeated = workspaceReducer(baseState, {
        type: "APPLY_PROVIDER_SESSION",
        sessionId: "session-1",
        providerSession: { key: "session_id", id: "claude-first" },
        agentType: "claude",
      });

      expect(repeated).toBe(baseState);
    });

    it("SESSION_SCREEN_ACTIVITY adopts a rotated provider session from a self-reporting agent", () => {
      const baseState = workspaceReducer(restoredSplitState(), {
        type: "SESSION_SCREEN_ACTIVITY",
        tabId: "tab-primary",
        sessionId: "session-1",
        state: "working",
        ruleId: "omo_screen",
        manifestId: "omo",
        providerSession: { key: "session_id", id: "omo-first" },
      });

      const afterNew = workspaceReducer(baseState, {
        type: "SESSION_SCREEN_ACTIVITY",
        tabId: "tab-primary",
        sessionId: "session-1",
        state: "working",
        ruleId: "omo_screen",
        manifestId: "omo",
        providerSession: { key: "session_id", id: "omo-after-new" },
      });

      expect(afterNew.sessions["session-1"].providerSession).toEqual({ key: "session_id", id: "omo-after-new" });
    });
  });
});

describe("FOCUS_EXISTING_SESSION navigation", () => {
  function doneActivity(title = "codex done") {
    return { state: "done" as const, seen: false, title, isAgent: true, agentType: "codex" };
  }

  it("activates a background tab and focuses its leaf for the target session", () => {
    const base = restoredTwoTabState("tab-primary");
    const next = workspaceReducer(base, { type: "FOCUS_EXISTING_SESSION", sessionId: "session-2" });

    expect(next.layout.activeTabId).toBe("tab-secondary");
    expect(next.layout.layoutsByTabId["tab-secondary"].activeLeafId).toBe("leaf-secondary");
  });

  it("focuses a sibling split pane and acknowledges only the intended session", () => {
    const base: WorkspaceState = {
      ...restoredSplitState(),
      activityBySessionId: {
        "session-1": doneActivity("left done"),
        "session-2": doneActivity("right done"),
      },
    };
    // active leaf starts on leaf-2/session-2; navigate to the sibling session-1.
    const next = workspaceReducer(base, { type: "FOCUS_EXISTING_SESSION", sessionId: "session-1" });

    expect(next.layout.layoutsByTabId["tab-primary"].activeLeafId).toBe("leaf-1");
    // Only the focused pane's session is acknowledged; the sibling keeps its unseen attention.
    expect(next.activityBySessionId?.["session-1"]?.seen).toBe(true);
    expect(next.activityBySessionId?.["session-2"]?.seen).toBe(false);
  });

  it("keeps every other pane's attention in the same worktree, across split siblings and other tabs", () => {
    const split = restoredSplitState();
    const other: TerminalTab = { id: "tab-other", label: "other", sessionId: "session-3" };
    const base: WorkspaceState = {
      ...split,
      sessions: { ...split.sessions, "session-3": restoredSession("session-3", "restored-backend-3") },
      layout: {
        ...split.layout,
        tabs: [...split.layout.tabs, other],
        layoutsByTabId: {
          ...split.layout.layoutsByTabId,
          [other.id]: {
            root: { type: "leaf", leafId: "leaf-3" },
            activeLeafId: "leaf-3",
            expandedLeafId: null,
            sessionIdsByLeafId: { "leaf-3": "session-3" },
          },
        },
      },
      activityBySessionId: {
        "session-1": doneActivity("left done"),
        "session-2": doneActivity("right done"),
        "session-3": { ...doneActivity("other tab waiting"), state: "waiting" as const },
      },
    };

    const next = workspaceReducer(base, { type: "FOCUS_EXISTING_SESSION", sessionId: "session-1" });

    expect(next.activityBySessionId?.["session-1"]?.seen).toBe(true);
    expect(next.activityBySessionId?.["session-2"]?.seen).toBe(false);
    expect(next.activityBySessionId?.["session-3"]?.seen).toBe(false);
  });

  it("selects the parked owning worktree, then its tab and leaf", () => {
    const parkedTab: TerminalTab = { id: "tab-feature", label: "feature", sessionId: "session-2" };
    const base: WorkspaceState = {
      worktrees: [worktree, featureWorktree],
      activeWorktreePath: worktree.path,
      sessions: {
        "session-1": restoredSession("session-1", "backend-1", worktree.path),
        "session-2": restoredSession("session-2", "backend-2", featureWorktree.path),
      },
      layout: createLayoutState(
        [{ id: "tab-main", label: "main", sessionId: "session-1" }],
        "tab-main",
      ),
      worktreeLayouts: {
        [featureWorktree.path]: createLayoutState([parkedTab], parkedTab.id),
      },
      activityBySessionId: {},
    };

    const next = workspaceReducer(base, { type: "FOCUS_EXISTING_SESSION", sessionId: "session-2" });

    expect(next.activeWorktreePath).toBe(featureWorktree.path);
    expect(next.layout.tabs.map((tab) => tab.id)).toContain("tab-feature");
    expect(next.layout.activeTabId).toBe("tab-feature");
    // The previously active worktree is parked, not destroyed.
    expect(next.worktreeLayouts?.[worktree.path]?.tabs.map((tab) => tab.id)).toEqual(["tab-main"]);
  });

  it("rejects a stale/closed session without navigating or spawning", () => {
    const base = restoredTwoTabState("tab-primary");
    const next = workspaceReducer(base, { type: "FOCUS_EXISTING_SESSION", sessionId: "ghost-session" });

    expect(next).toBe(base);
  });

  it("reveals the target when a sibling split pane is zoomed to fill the tab", () => {
    const base: WorkspaceState = {
      ...restoredSplitState(),
      layout: {
        ...restoredSplitState().layout,
        layoutsByTabId: {
          "tab-primary": {
            ...restoredSplitState().layout.layoutsByTabId["tab-primary"],
            // The sibling (session-2) is expanded, hiding the target (session-1).
            expandedLeafId: "leaf-2",
          },
        },
      },
    };

    const next = workspaceReducer(base, { type: "FOCUS_EXISTING_SESSION", sessionId: "session-1" });

    const tabLayout = next.layout.layoutsByTabId["tab-primary"];
    expect(tabLayout.activeLeafId).toBe("leaf-1");
    // Expansion moved onto the target so it is visible, not left on the sibling.
    expect(tabLayout.expandedLeafId).toBe("leaf-1");
  });

  it("treats a stale primary sessionId with no live root leaf as not navigable", () => {
    const base: WorkspaceState = {
      ...restoredTwoTabState("tab-primary"),
      // The tab's primary sessionId still points at session-2, but its pane layout root only
      // renders session-1 (session-2's leaf was removed).
    };
    base.layout.layoutsByTabId["tab-secondary"] = {
      root: { type: "leaf", leafId: "leaf-secondary" },
      activeLeafId: "leaf-secondary",
      expandedLeafId: null,
      sessionIdsByLeafId: { "leaf-secondary": "session-1" },
    };

    expect(hasNavigableSession(base, "session-2")).toBe(false);
    expect(workspaceReducer(base, { type: "FOCUS_EXISTING_SESSION", sessionId: "session-2" })).toBe(base);
  });

  it("focusing the exact target acknowledges only that pane while an unseen sibling remains unseen", () => {
    const base: WorkspaceState = {
      ...restoredSplitState(),
      workspaceId: "ws-main",
      activityBySessionId: {
        "session-1": doneActivity("left done"),
        "session-2": doneActivity("right done"),
      },
    };

    const focused = workspaceReducer(base, { type: "FOCUS_EXISTING_SESSION", sessionId: "session-1" });

    expect(focused.activityBySessionId?.["session-1"]?.seen).toBe(true);
    expect(focused.activityBySessionId?.["session-2"]?.seen).toBe(false);
  });
});

describe("provider session probe allowlist", () => {
  it("probes every agent the daemon can discover from the pane's process tree", () => {
    for (const agent of ["opencode", "omp", "grok", "droid", "cline", "crush"]) {
      expect(PROVIDER_SESSION_PROBE_AGENTS).toContain(agent);
    }
    // aider has no daemon discovery adapter.
    expect(PROVIDER_SESSION_PROBE_AGENTS).not.toContain("aider");
  });

  it("does not probe pi, whose daemon discovery is only a newest-transcript-in-cwd guess", () => {
    // senpi keeps no transcript open and its PI_SESSION_FILE is empty in a clean pane
    // (.omo-parity/facts/local-1.md:344), so `pi_session_id` (src-tauri/src/ipc/agents.rs) ends in
    // the cwd fallback. A guess there would bind another conversation in the same directory; pi's
    // capture comes from its extension report (ctx.sessionManager) instead.
    expect(PROVIDER_SESSION_PROBE_AGENTS).not.toContain("pi");
  });

  it("allows authoritative APPLY_PROVIDER_SESSION to replace agent family or clear on release without cross-contaminating", () => {
    const claudeProvider = { key: "session_id" as const, id: "d49fdc31-682a-40b4-811a-eea8a17f6cf9" };
    const agyProvider = { key: "session_id" as const, id: "1908f6de-ef1d-424b-8f89-d66be0db44b5" };
    const base: WorkspaceState = {
      ...restoredSplitState(),
      sessions: {
        ...restoredSplitState().sessions,
        "session-1": {
          ...restoredSplitState().sessions["session-1"],
          agentType: "claude",
          agentSessionId: claudeProvider.id,
          providerSession: claudeProvider,
        },
      },
    };
    // Non-authoritative probe still refuses cross-agent overwrite.
    const ignored = workspaceReducer(base, {
      type: "APPLY_PROVIDER_SESSION",
      sessionId: "session-1",
      agentType: "antigravity",
      providerSession: agyProvider,
    });
    expect(ignored.sessions["session-1"].agentType).toBe("claude");
    expect(ignored.sessions["session-1"].providerSession).toEqual(claudeProvider);

    // Authoritative daemon describe replacing claude -> antigravity without a session yet drops claude's id.
    const replacedWithoutId = workspaceReducer(base, {
      type: "APPLY_PROVIDER_SESSION",
      sessionId: "session-1",
      agentType: "antigravity",
      providerSession: null,
      authoritative: true,
    });
    expect(replacedWithoutId.sessions["session-1"].agentType).toBe("antigravity");
    expect(replacedWithoutId.sessions["session-1"].providerSession).toBeNull();
    expect(replacedWithoutId.sessions["session-1"].agentSessionId).toBeNull();

    // Authoritative daemon describe with agentReleased clears agent identity completely.
    const released = workspaceReducer(base, {
      type: "APPLY_PROVIDER_SESSION",
      sessionId: "session-1",
      agentType: null,
      providerSession: null,
      authoritative: true,
    });
    expect(released.sessions["session-1"].agentType).toBeNull();
    expect(released.sessions["session-1"].providerSession).toBeNull();
    expect(released.sessions["session-1"].agentSessionId).toBeNull();
  });
});

describe("canonicalWorktreeKey and SET_WORKTREES verbatim prefix tolerance", () => {
  it("keeps sessions whose worktreePath omits the Windows verbatim prefix when worktrees include \\\\?\\", () => {
    const winPlain = "C:\\Users\\sook\\ferryx-wt\\qaruns\\repo";
    const winVerbatim = "\\\\?\\" + winPlain;
    expect(canonicalWorktreeKey(winPlain)).toBe(canonicalWorktreeKey(winVerbatim));
    const base = {
      ...restoredSplitState(),
      workspaceId: "ws-win",
      repoRoot: winPlain,
      activeWorktreePath: winPlain,
      worktrees: [{ ...worktree, path: winPlain, branch: "main", head: "abc" }],
      sessions: {
        "session-1": {
          ...restoredSplitState().sessions["session-1"],
          worktreePath: winPlain,
          cwd: winPlain,
          backendSessionId: "backend-1",
        },
      },
    };
    const next = workspaceReducer(base, {
      type: "SET_WORKTREES",
      worktrees: [{ ...worktree, path: winVerbatim, branch: "main", head: "abc" }],
    });
    expect(next.sessions["session-1"]?.backendSessionId).toBe("backend-1");
    expect(next.layout.tabs).toHaveLength(1);
  });
});

describe("ensureTabForNewWorktree", () => {
  const setup = { command: "bun install", startup: { kind: "agentLaunch" as const, command: "/bin/sh", args: ["-c", "bun install"] } };

  it("spawns the new tab with the setup startup and returns its backend session id through the real store", async () => {
    const { services } = createServices();
    const { result } = renderHook(() => useWorkspaceStore({ initialWorktrees: [worktree, featureWorktree], services }));

    let opened: Awaited<ReturnType<typeof result.current.ensureTabForNewWorktree>> | null = null;
    await act(async () => {
      opened = await result.current.ensureTabForNewWorktree(featureWorktree, setup);
    });

    expect(services.spawnTerminal).toHaveBeenCalledOnce();
    expect(vi.mocked(services.spawnTerminal).mock.calls[0][0].startup).toEqual(setup.startup);
    const created = Object.values(result.current.state.sessions).find((session) => session.cwd === featureWorktree.path);
    expect(opened).toEqual({ tabId: expect.any(String), createdBackendSessionId: created?.backendSessionId, typeSetupCommand: false });
    expect(created?.backendSessionId).toMatch(/^backend-/);
    expect(created?.setupCommand).toBe("bun install");
    expect(result.current.state.layout.tabs.map((tab) => tab.id)).toEqual([opened!.tabId]);
  });

  it("falls back to a plain shell the caller types into when the daemon refuses the startup", async () => {
    const { services } = createServices();
    const spawn = vi.mocked(services.spawnTerminal);
    const plain = spawn.getMockImplementation()!;
    spawn.mockImplementation(async (request) => {
      if (request.startup) throw { code: "UNSUPPORTED", message: "older daemon" };
      return plain(request);
    });
    const { result } = renderHook(() => useWorkspaceStore({ initialWorktrees: [worktree, featureWorktree], services }));

    let opened: Awaited<ReturnType<typeof result.current.ensureTabForNewWorktree>> | null = null;
    await act(async () => {
      opened = await result.current.ensureTabForNewWorktree(featureWorktree, setup);
    });

    expect(spawn.mock.calls.map(([request]) => request.startup ?? null)).toEqual([setup.startup, null]);
    expect(opened).toMatchObject({ typeSetupCommand: true, createdBackendSessionId: expect.stringMatching(/^backend-/) });
  });

  it("runs no setup on a tab that already exists or an adopted session", async () => {
    const { services } = createServices();
    const { result } = renderHook(() => useWorkspaceStore({ initialWorktrees: [worktree, featureWorktree], services }));
    await act(async () => {
      await result.current.ensureTabForWorktree(featureWorktree);
    });
    vi.mocked(services.spawnTerminal).mockClear();

    let reused: Awaited<ReturnType<typeof result.current.ensureTabForNewWorktree>> | null = null;
    await act(async () => {
      reused = await result.current.ensureTabForNewWorktree(featureWorktree, setup);
    });
    expect(reused).toMatchObject({ tabId: expect.any(String), createdBackendSessionId: null });
    expect(services.spawnTerminal).not.toHaveBeenCalled();

    vi.mocked(services.listTerminalSessions!).mockResolvedValue([
      { sessionId: "backend-orphan", worktreePath: docsWorktree.path, daemonEpoch: "9", incarnation: "life-9", running: true },
    ]);
    let adopted: Awaited<ReturnType<typeof result.current.ensureTabForNewWorktree>> | null = null;
    await act(async () => {
      adopted = await result.current.ensureTabForNewWorktree(docsWorktree, setup);
    });
    expect(adopted).toMatchObject({ tabId: expect.any(String), createdBackendSessionId: null });
    expect(services.spawnTerminal).not.toHaveBeenCalled();
    expect(Object.values(result.current.state.sessions).some((session) => session.setupCommand)).toBe(false);
  });
});

describe("optimistic openTab connecting lifecycle", () => {
  it("opens the tab in spawning state before spawn resolves and rebinds in place", async () => {
    let resolveSpawn!: (value: { sessionId: string; daemonEpoch: string; session: { cwd: string; incarnation: string } }) => void;
    let notifySpawnStarted!: () => void;
    const spawnStarted = new Promise<void>((resolve) => { notifySpawnStarted = resolve; });
    const { services } = createServices();
    services.spawnTerminalDetailed = vi.fn(() => {
      notifySpawnStarted();
      return new Promise<{ sessionId: string; daemonEpoch: string; session: { cwd: string; incarnation: string } }>((resolve) => {
        resolveSpawn = resolve;
      });
    });
    const pairedWorkspaceId = `daemon:${"b".repeat(64)}`;
    const { result } = renderHook(() =>
      useWorkspaceStore({ workspaceId: pairedWorkspaceId, initialWorktrees: [worktree], services }),
    );

    let openedPromise!: Promise<string | null>;
    act(() => {
      openedPromise = result.current.openTab(worktree);
    });

    // Tab and session exist immediately before the backend answers.
    expect(result.current.state.layout.tabs).toHaveLength(1);
    const pendingTab = result.current.state.layout.tabs[0];
    expect(pendingTab.kind).not.toBe("browser");
    const sessionId = "sessionId" in pendingTab ? pendingTab.sessionId : "";
    expect(result.current.state.sessions[sessionId]).toMatchObject({
      backendSessionId: null,
      lifecycle: "working",
      reconnectLifecycle: "spawning",
    });

    await act(async () => {
      await spawnStarted;
    });

    let tabId: string | null = null;
    await act(async () => {
      resolveSpawn({
        sessionId: "daemon-session:paired-1",
        daemonEpoch: "epoch-42",
        session: { cwd: worktree.path, incarnation: "inc-42" },
      });
      tabId = await openedPromise;
    });

    expect(tabId).toBe(pendingTab.id);
    expect(result.current.state.layout.tabs).toHaveLength(1);
    expect(result.current.state.sessions[sessionId]).toMatchObject({
      backendSessionId: "daemon-session:paired-1",
      daemonEpoch: "epoch-42",
      incarnation: "inc-42",
      lifecycle: "running",
      reconnectLifecycle: "idle",
      remoteConnectionState: "connected",
    });
  });

  it("marks the opened tab as startFailed when spawn rejects", async () => {
    const { services } = createServices();
    services.spawnTerminalDetailed = vi.fn().mockRejectedValue({ code: "TIMEOUT", message: "Relay timed out" });
    const pairedWorkspaceId = `daemon:${"c".repeat(64)}`;
    const { result } = renderHook(() =>
      useWorkspaceStore({ workspaceId: pairedWorkspaceId, initialWorktrees: [worktree], services }),
    );

    await act(async () => {
      await expect(result.current.openTab(worktree)).rejects.toMatchObject({ code: "TIMEOUT" });
    });

    expect(result.current.state.layout.tabs).toHaveLength(1);
    const session = Object.values(result.current.state.sessions)[0];
    expect(session).toMatchObject({
      backendSessionId: null,
      lifecycle: "exited",
      reconnectLifecycle: "idle",
      recoveryState: { phase: "startFailed", reason: "That computer took too long to answer. Retry to reconnect." },
    });
  });

  it("falls back to typing fallbackCommand only on UNSUPPORTED and never on other startup errors", async () => {
    const { services } = createServices();
    const writeTerminal = vi.fn(async () => undefined);
    services.writeTerminal = writeTerminal;
    services.spawnTerminalDetailed = vi.fn(async (req) => {
      if (req.startup) throw { code: "UNSUPPORTED", message: "older daemon" };
      return { sessionId: "spawn-fallback", daemonEpoch: "ep-1", session: { cwd: req.cwd ?? worktree.path, incarnation: "inc-1" } };
    });
    const { result } = renderHook(() => useWorkspaceStore({ initialWorktrees: [worktree], services }));

    await act(async () => {
      await result.current.openTab(worktree, "Claude", undefined, undefined, undefined, {
        startup: { kind: "agentLaunch", command: "claude", args: [] },
        fallbackCommand: "claude",
      });
    });

    expect(services.spawnTerminalDetailed).toHaveBeenCalledTimes(2);
    expect(vi.mocked(services.spawnTerminalDetailed).mock.calls[1][0]).not.toHaveProperty("startup");
    expect(writeTerminal).toHaveBeenCalledWith({ sessionId: "spawn-fallback", data: "claude\r" });

    writeTerminal.mockClear();
    vi.mocked(services.spawnTerminalDetailed).mockReset();
    vi.mocked(services.spawnTerminalDetailed).mockRejectedValueOnce({
      code: "AGENT_RESUME_INVALID",
      message: "Malformed request: unknown variant `agentLaunch`",
    });

    await act(async () => {
      await expect(
        result.current.openTab(worktree, "Claude", undefined, undefined, undefined, {
          startup: { kind: "agentLaunch", command: "claude", args: [] },
          fallbackCommand: "claude",
        }),
      ).rejects.toMatchObject({ code: "AGENT_RESUME_INVALID" });
    });

    expect(services.spawnTerminalDetailed).toHaveBeenCalledTimes(1);
    expect(writeTerminal).not.toHaveBeenCalled();
  });

  it("allows markBackendSessionUnavailable after optimistic openTab on local, SSH, and paired workspaces", async () => {
    for (const [workspaceId, backendSessionId] of [
      ["ws-local-open", "backend-local-1"],
      ["ssh:host-1:proj-1", "ssh-session:1"],
      [`daemon:${"d".repeat(64)}`, "daemon-session:1"],
    ] as const) {
      const { services } = createServices();
      services.spawnTerminalDetailed = vi.fn().mockResolvedValue({
        sessionId: backendSessionId,
        daemonEpoch: "epoch-1",
        session: { cwd: worktree.path, incarnation: "inc-1" },
      });
      const { result } = renderHook(() =>
        useWorkspaceStore({ workspaceId, initialWorktrees: [worktree], services }),
      );

      await act(async () => {
        await result.current.openTab(worktree);
      });

      const session = Object.values(result.current.state.sessions)[0];
      expect(session.backendSessionId).toBe(backendSessionId);
      expect(session.recoveryKey).toBeUndefined();
      expect(session.recoveryToken).toBeUndefined();

      act(() => {
        result.current.markBackendSessionUnavailable(session.id, backendSessionId, "daemon_disconnected");
      });

      const updated = result.current.state.sessions[session.id];
      expect(updated.backendUnavailableReason).toBe("daemon_disconnected");
      expect(updated.recoveryState).toMatchObject({ phase: "recovering", reason: "daemon_disconnected" });
    }
  });

  it("does not silently respawn startFailed paired sessions in ensureSessionBackends", async () => {
    const { services } = createServices();
    services.spawnTerminalDetailed = vi.fn().mockRejectedValue({ code: "TIMEOUT", message: "Relay timed out" });
    const pairedWorkspaceId = `daemon:${"e".repeat(64)}`;
    const { result } = renderHook(() =>
      useWorkspaceStore({ workspaceId: pairedWorkspaceId, initialWorktrees: [worktree], services }),
    );

    await act(async () => {
      await expect(result.current.openTab(worktree)).rejects.toMatchObject({ code: "TIMEOUT" });
    });

    const session = Object.values(result.current.state.sessions)[0];
    expect(session.recoveryState).toMatchObject({ phase: "startFailed" });

    await act(async () => {
      await result.current.ensureSessionBackends([session.id], { fallbackToShell: true });
    });

    expect(services.spawnTerminal).not.toHaveBeenCalled();
    expect(result.current.state.sessions[session.id].recoveryState).toMatchObject({
      phase: "startFailed",
      reason: "That computer took too long to answer. Retry to reconnect.",
    });
  });
});
