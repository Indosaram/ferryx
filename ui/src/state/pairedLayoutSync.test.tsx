import { act, cleanup, renderHook } from "@testing-library/react";
import { useState } from "react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";

const native = vi.hoisted(() => ({
  invoke: vi.fn(),
  /** The windows' event handlers by event name. */
  listeners: new Map<string, Set<(event: { payload: unknown }) => void>>(),
}));

// Only the native boundary is replaced: the hooks, the paired adapter and the host store are real.
vi.mock("@tauri-apps/api/core", async (importOriginal) => ({
  ...(await importOriginal<typeof import("@tauri-apps/api/core")>()),
  isTauri: () => true,
  invoke: native.invoke,
}));
vi.mock("@tauri-apps/api/event", async (importOriginal) => ({
  ...(await importOriginal<typeof import("@tauri-apps/api/event")>()),
  listen: async (name: string, handler: (event: { payload: unknown }) => void) => {
    const handlers = native.listeners.get(name) ?? new Set<(event: { payload: unknown }) => void>();
    native.listeners.set(name, handlers.add(handler));
    return () => { handlers.delete(handler); };
  },
}));

import { notePaneContinuitySupport, resetPaneContinuitySupport } from "../lib/paneContinuity";
import type { PairedHostOperationRequest } from "../lib/pairedDaemonProject";
import { settleExitedPairedPane, settleLostPairedPane } from "../lib/pairedPaneRebind";
import { resetPairedSessionOwnersForTest, resolvePairedSessionOwners } from "../lib/pairedSessionOwners";
import type { RegisteredProject, TerminalSession } from "../lib/types";
import { createLayoutState, layoutReducer } from "./layout";
import type { SharedTab } from "./layoutSync";
import { remoteHostKey, remoteHostStore } from "./remoteHostStore";
import { useLayoutSync, usePairedLayoutAdapter } from "./useLayoutSync";
import { clearWorkspaceSnapshot } from "./workspaceSnapshotCache";
import { workspaceReducer, type WorkspaceState } from "./workspaceStore";

const REPO_ROOT = "/home/test/app";
const MACHINE = "machine-a";
const RELAY = "https://relay.example";
const HOST = remoteHostKey(RELAY, MACHINE);
const GENERATION = "3";
const PROXY_PREFIX = "daemon-session:";
/** The id this desktop's daemon gives the owner's session. */
const proxyOf = (sessionId: string) => `${PROXY_PREFIX}${sessionId}`;
const project: RegisteredProject = {
  workspaceId: `daemon:${"b".repeat(64)}`,
  repoRoot: REPO_ROOT,
  target: { kind: "pairedDaemon", hostId: HOST },
  remoteWorkspaceId: "project-a",
};

/** The owner machine behind the desktop's native commands; it refuses the first `refusals` capability requests. */
function ownerMachine({ refusals = 0, restoresPanes = true, running = [] as string[], tabs = [] as SharedTab[] } = {}) {
  let stored = { workspaceId: "project-a", worktreeKey: "main", revision: tabs.length > 0 ? 1 : 0, tabs };
  let refusing = refusals;
  const owner = {
    restoresPanes, running, complete: true, closed: new Set<string>(), exited: new Set<string>(), crashed: new Set<string>(),
    /** Closed by a person, and answered by the exit its journal keeps. */
    closedWithExit: new Set<string>(),
    /** Panes that no document named yet; `unclaimed` are the ones no desktop opened. */
    tabless: new Set<string>(), unclaimed: new Set<string>(),
  };
  const rowOf = (sessionId: string, isRunning: boolean) => ({
    target: { machineId: MACHINE, daemonEpoch: "7", sessionId }, workspaceId: "project-a", worktree: null,
    cwd: REPO_ROOT, cols: 120, rows: 36, running: isRunning, providerSession: null, startSequence: "0", endSequence: "0",
    ...(owner.tabless.has(sessionId) ? { continuity: {
      state: "none", owned: true, awaitsTabIn: "project-a", ...(owner.unclaimed.has(sessionId) ? { unclaimed: true } : {}),
    } } : {}),
  });
  let waiting: { wake: () => void; cut: (error: Error) => void }[] = [];
  const answer = async ({ operation }: PairedHostOperationRequest): Promise<{ kind: string; data: unknown }> => {
    switch (operation.kind) {
      case "capabilities":
        if (refusing > 0) {
          refusing -= 1;
          throw new Error("owner away");
        }
        return { kind: "capabilities", data: {
          apiVersion: 1, machineId: MACHINE, daemonEpoch: "7", platform: "linux", accessScope: "machine", permission: "control",
          capabilities: ["terminalCreateV1", "layoutSyncV1", ...(owner.restoresPanes ? ["paneContinuityV1"] : [])],
          limits: { directoryEntries: 1000, terminalSessions: 64 },
        } };
      case "sessions":
        return { kind: "sessions", data: {
          revision: "1", completeness: owner.complete ? "complete" : "partial", unavailableWorkspaceIds: [],
          sessions: owner.running.map((sessionId) => rowOf(sessionId, true)),
        } };
      case "session":
        if (owner.closed.has(operation.sessionId)) {
          throw { machineError: {
            code: "SESSION_NOT_FOUND", message: "closed", retryable: false,
            requestId: "00000000-0000-4000-8000-000000000001", details: { paneEnded: "closed" },
          } };
        }
        if (owner.closedWithExit.has(operation.sessionId)) {
          return { kind: "session", data: {
            status: "exited",
            session: { ...rowOf(operation.sessionId, false), continuity: { state: "none", owned: true, mayReturn: false } },
            exit: { code: 137, signal: null },
          } };
        }
        if (owner.exited.has(operation.sessionId) || owner.crashed.has(operation.sessionId)) {
          return { kind: "session", data: {
            status: "exited", session: rowOf(operation.sessionId, false),
            exit: { code: owner.crashed.has(operation.sessionId) ? 1 : 0, signal: null },
          } };
        }
        return { kind: "session", data: {
          status: "expired", target: { machineId: MACHINE, daemonEpoch: "7", sessionId: operation.sessionId },
        } };
      case "layoutGet":
        while (operation.afterRevision === stored.revision) {
          await new Promise<void>((wake, cut) => { waiting.push({ wake, cut }); });
        }
        return { kind: "layout", data: stored };
      case "layoutPut": {
        if (operation.baseRevision !== stored.revision) return { kind: "layoutConflict", data: stored };
        stored = { ...stored, revision: stored.revision + 1, tabs: operation.tabs as SharedTab[] };
        for (const id of sessionsIn(stored.tabs)) owner.tabless.delete(id);
        const woken = waiting;
        waiting = [];
        for (const { wake } of woken) wake();
        return { kind: "layout", data: stored };
      }
      default:
        throw new Error(`unexpected operation ${operation.kind}`);
    }
  };
  native.invoke.mockImplementation(async (command: string, args: {
    request: PairedHostOperationRequest; sessionId: string; descriptor: { target: { sessionId: string } };
  }) => {
    if (command === "paired_host_operation") {
      return { hostId: HOST, generation: GENERATION, result: structuredClone(await answer(args.request)) };
    }
    if (command === "cmd_paired_session_owner") return args.sessionId.slice(PROXY_PREFIX.length);
    if (command === "cmd_paired_terminal_reattach") return proxyOf(args.descriptor.target.sessionId);
    throw new Error(`unexpected command ${command}`);
  });
  return Object.assign(owner, {
    stored: () => stored,
    /** The owner's daemon starts again: every open request to it breaks. */
    restart: () => {
      const cut = waiting;
      waiting = [];
      for (const request of cut) request.cut(new Error("connection lost"));
    },
  });
}

const paneOf = (sessionId: string, more: Partial<TerminalSession> = {}): TerminalSession => ({
  id: `local-${sessionId}`, cwd: REPO_ROOT, workspaceId: project.workspaceId, worktree: null,
  backendSessionId: proxyOf(sessionId), lifecycle: "working", ...more,
});

/** A desktop that starts with `saved` terminals: tab id to the owner's session it showed. */
function desktop(saved: Record<string, TerminalSession> = {}) {
  const { result } = renderHook(() => {
    const [state, setState] = useState<WorkspaceState>(() => ({
      worktrees: [], activeWorktreePath: REPO_ROOT,
      sessions: Object.fromEntries(Object.values(saved).map((session) => [session.id, session])),
      layout: createLayoutState(Object.entries(saved).map(([id, session]) => ({ id, label: id, sessionId: session.id }))),
    }));
    useLayoutSync({
      project,
      state,
      enabled: true,
      adapter: usePairedLayoutAdapter(project),
      dispatch: (action) => { if (action.type === "RESTORE_WORKSPACE") setState(action.state); },
    });
    return { state, setState };
  });
  // The app asks for the owner's id of every paired pane it shows.
  act(() => resolvePairedSessionOwners(Object.values(saved).map((session) => session.backendSessionId!)));
  return {
    state: () => result.current.state,
    tabs: () => result.current.state.layout.tabs.map((tab) => tab.id),
    update: (change: (state: WorkspaceState) => WorkspaceState) => act(() => result.current.setState(change)),
    open: (tabId: string, sessionId: string) => act(() => {
      const session = paneOf(sessionId);
      result.current.setState((state) => ({
        ...state,
        sessions: { ...state.sessions, [session.id]: session },
        layout: layoutReducer(state.layout, { type: "ADD_TAB", tab: { id: tabId, label: "Terminal", sessionId: session.id } }),
      }));
      resolvePairedSessionOwners([proxyOf(sessionId)]);
    }),
  };
}

const sharedTab = (id: string, backendSessionId: string): SharedTab => ({
  id, kind: "terminal", label: id, pinned: false, paneTree: { type: "leaf", leafId: "leaf-init", backendSessionId },
});
const sessionsIn = (tabs: SharedTab[]) =>
  [...JSON.stringify(tabs).matchAll(/"backendSessionId":"([^"]*)"/g)].map((match) => match[1]).sort();
const settle = (ms = 10_000) => act(async () => { await vi.advanceTimersByTimeAsync(ms); });

beforeEach(() => {
  vi.useFakeTimers();
  remoteHostStore.setState((state) => ({
    ...state,
    nativeStatus: "ready",
    hosts: { [HOST]: {
      hostId: HOST, name: "Owner", address: RELAY, relayOrigin: RELAY, transport: "relay", machineId: MACHINE,
      authStatus: "paired", grantScope: "machine", generation: GENERATION, online: true,
    } },
  }));
});

afterEach(() => {
  cleanup();
  native.listeners.clear();
  resetPairedSessionOwnersForTest();
  resetPaneContinuitySupport();
  vi.useRealTimers();
});

it.each([0, 3])("shows a terminal opened on one desktop on the other, after %i failed first contacts", async (refusals) => {
  const owner = ownerMachine({ refusals });
  const one = desktop();
  const two = desktop();
  await settle();
  expect(owner.stored().revision).toBe(0);

  owner.running.push("pty-1");
  one.open("opened", "pty-1");
  await settle();

  expect(owner.stored().tabs.map((tab) => tab.id)).toEqual(["opened"]);
  expect(sessionsIn(owner.stored().tabs)).toEqual(["pty-1"]);
  for (const window of [one, two]) expect(window.tabs()).toEqual(["opened"]);
});

it("keeps every tab two desktops saved before the first document, and each terminal once", async () => {
  const owner = ownerMachine({ running: ["pty-1", "pty-2", "pty-3"] });
  const one = desktop({ first: paneOf("pty-1"), second: paneOf("pty-2") });
  const two = desktop({ other: paneOf("pty-1"), third: paneOf("pty-3") });
  await settle(60_000);

  expect(sessionsIn(owner.stored().tabs)).toEqual(["pty-1", "pty-2", "pty-3"]);
  const stored = owner.stored().tabs.map((tab) => tab.id).sort();
  expect(stored).toHaveLength(3);
  for (const window of [one, two]) expect(window.tabs().sort()).toEqual(stored);
});

it("gives a terminal opened on a phone one tab on both desktops, also when they restart before the list is complete", async () => {
  const owner = ownerMachine({ running: ["pty-1"], tabs: [sharedTab("near", "pty-1")] });
  owner.complete = false;
  desktop({ near: paneOf("pty-1") });
  desktop({ near: paneOf("pty-1") });
  owner.running.push("pty-phone");
  owner.tabless.add("pty-phone");
  await settle(60_000);
  expect(sessionsIn(owner.stored().tabs)).toEqual(["pty-1"]);

  cleanup();
  owner.complete = true;
  const windows = [desktop({ near: paneOf("pty-1") }), desktop({ near: paneOf("pty-1") })];
  await settle(60_000);
  expect(owner.stored().tabs.map((tab) => tab.id)).toEqual(["near", "tab:owner-pty-phone"]);
  for (const window of windows) expect(window.tabs()).toEqual(["near", "tab:owner-pty-phone"]);
});

it("gives a phone's terminal its tab without an announcement, also once the owner can say which panes wait", async () => {
  const running = ["pty-1", "pty-phone"];
  const tabs = [sharedTab("near", "pty-1")];
  ownerMachine({ running, tabs }).tabless.add("pty-phone");
  const one = desktop({ near: paneOf("pty-1") });
  await settle(30_000);
  expect(one.tabs()).toEqual(["near", "tab:owner-pty-phone"]);

  cleanup();
  clearWorkspaceSnapshot();
  resetPaneContinuitySupport();
  ownerMachine({ running, tabs, restoresPanes: false }).tabless.add("pty-phone");
  const two = desktop({ near: paneOf("pty-1") });
  await settle(60_000);
  expect(two.tabs()).toEqual(["near"]);
  act(() => notePaneContinuitySupport(HOST, ["paneContinuityV1"]));
  await settle(30_000);
  expect(two.tabs()).toEqual(["near", "tab:owner-pty-phone"]);
});

it("moves a tab on both desktops when one of them reorders it", async () => {
  const shown = { first: paneOf("pty-1"), second: paneOf("pty-2") };
  const owner = ownerMachine({ running: ["pty-1", "pty-2"], tabs: [sharedTab("first", "pty-1"), sharedTab("second", "pty-2")] });
  const one = desktop(shown);
  const two = desktop(shown);
  await settle();

  one.update((state) => ({ ...state, layout: layoutReducer(state.layout, { type: "REORDER_TAB", tabId: "second", targetIndex: 0 }) }));
  await settle();

  expect(owner.stored().tabs.map((tab) => tab.id)).toEqual(["second", "first"]);
  for (const window of [one, two]) expect(window.tabs()).toEqual(["second", "first"]);
});

it("goes on in both directions after the connection was lost and came back", async () => {
  const owner = ownerMachine({ running: ["pty-1"] });
  const one = desktop({ first: paneOf("pty-1") });
  const two = desktop();
  await settle();
  expect(two.tabs()).toEqual(["first"]);

  owner.restart();
  owner.running.push("pty-2");
  two.open("second", "pty-2");
  await settle();
  owner.running.push("pty-3");
  one.open("third", "pty-3");
  await settle();

  expect(sessionsIn(owner.stored().tabs)).toEqual(["pty-1", "pty-2", "pty-3"]);
  for (const window of [one, two]) expect(window.tabs().sort()).toEqual(["first", "second", "third"]);
});

it("writes the first document without an edit once the owner was updated to restore panes", async () => {
  const owner = ownerMachine({ running: ["pty-1"], restoresPanes: false });
  desktop({ first: paneOf("pty-1") });
  await settle();
  expect(owner.stored().revision).toBe(0);

  owner.restoresPanes = true;
  owner.restart();
  await settle();
  expect(owner.stored().tabs.map((tab) => tab.id)).toEqual(["first"]);
});

it.each([
  ["no document", [] as SharedTab[]],
  ["a document without it", [sharedTab("near", "pty-1")]],
])("keeps an agent pane its owner lost with %s until it is resumed, and closes it on a recorded end", async (_, tabs) => {
  const owner = ownerMachine({ running: ["pty-1"], tabs });
  const agent = paneOf("pty-lost", { agentType: "claude", providerSession: { key: "session_id", id: "conversation" } });
  const one = desktop({ agent });
  const two = desktop({ agent });
  await settle(60_000);
  for (const window of [one, two]) expect(window.tabs()).toContain("agent");
  expect(sessionsIn(owner.stored().tabs)).toEqual(["pty-1"]);

  // The loss is settled as the app does it: the pane becomes one that can be resumed.
  await act(async () => {
    const outcome = await settleLostPairedPane({
      getState: () => one.state(),
      dispatch: (_workspaceId, action) => one.update((state) => workspaceReducer(state, action)),
    }, project, { sessionId: agent.id, backendSessionId: proxyOf("pty-lost"), owner: { sessionId: "pty-lost", daemonEpoch: null } });
    expect(outcome).toBe("lost");
  });
  expect(one.state().sessions[agent.id].lifecycle).toBe("exited");
  await settle(60_000);
  expect(one.tabs()).toContain("agent");

  owner.running.push("pty-2");
  one.update((state) => ({ ...state, sessions: { ...state.sessions, [agent.id]: {
    ...state.sessions[agent.id], backendSessionId: proxyOf("pty-2"), ownerSessionId: "pty-2", lifecycle: "working",
  } } }));
  await settle(60_000);
  expect(sessionsIn(owner.stored().tabs)).toEqual(["pty-1", "pty-2"]);
  for (const window of [one, two]) expect(window.tabs().filter((id) => id === "agent")).toHaveLength(1);
});

/** The owner tells every window that its session list changed. */
const announcePanes = () => act(async () => {
  for (const handler of native.listeners.get("paired_host_panes_changed") ?? []) handler({ payload: { hostId: HOST } });
});

it("gives a pane no desktop opened its one tab on both desktops as soon as the owner announces it", async () => {
  const owner = ownerMachine({ running: ["pty-1"], tabs: [sharedTab("near", "pty-1")] });
  const windows = [desktop({ near: paneOf("pty-1") }), desktop({ near: paneOf("pty-1") })];
  await settle(60_000);

  owner.running.push("pty-phone", "pty-hub");
  owner.tabless.add("pty-phone");
  owner.unclaimed.add("pty-phone");
  await announcePanes();
  await announcePanes();
  await settle(2_000);

  // A hub, bot or lane pane is listed without waiting for a tab.
  expect(owner.stored().tabs.map((tab) => tab.id)).toEqual(["near", "tab:owner-pty-phone"]);
  for (const window of windows) expect(window.tabs()).toEqual(["near", "tab:owner-pty-phone"]);
});

it("leaves an announced pane to the desktop that opened it", async () => {
  const owner = ownerMachine({ running: ["pty-1"], tabs: [sharedTab("near", "pty-1")] });
  const windows = [desktop({ near: paneOf("pty-1") }), desktop({ near: paneOf("pty-1") })];
  await settle(60_000);

  owner.running.push("pty-new");
  owner.tabless.add("pty-new");
  await announcePanes();
  await settle(5_000);
  expect(owner.stored().tabs.map((tab) => tab.id)).toEqual(["near"]);

  windows[0].open("opened", "pty-new");
  await settle(60_000);
  expect(owner.stored().tabs.map((tab) => tab.id)).toEqual(["near", "opened"]);
  for (const window of windows) expect(window.tabs()).toEqual(["near", "opened"]);
});

it("takes the tab of a shell that ended normally off both desktops", async () => {
  const owner = ownerMachine({ running: ["pty-1", "pty-2"], tabs: [sharedTab("near", "pty-1"), sharedTab("work", "pty-2")] });
  const windows = [0, 1].map(() => desktop({ near: paneOf("pty-1"), work: paneOf("pty-2") }));
  await settle();
  owner.running.pop();
  owner.exited.add("pty-2");

  // Only the desktop in control hears it; the other one follows the shared document.
  await act(async () => {
    await settleExitedPairedPane({
      getState: () => windows[0].state(),
      dispatch: (_workspaceId, action) => windows[0].update((state) => workspaceReducer(state, action)),
    }, project, { sessionId: "local-pty-2", backendSessionId: proxyOf("pty-2"), owner: { sessionId: "pty-2", daemonEpoch: null } });
  });
  await settle();
  expect(owner.stored().tabs.map((tab) => tab.id)).toEqual(["near"]);
  for (const window of windows) expect(window.tabs()).toEqual(["near"]);
});

it.each(["closed", "closedWithExit", "exited"] as const)("closes a saved pane that was %s on its owner while this desktop was away", async (end) => {
  const owner = ownerMachine({ running: ["pty-1"], tabs: [sharedTab("near", "pty-1")] });
  owner[end].add("pty-ended");
  const one = desktop({ stale: paneOf("pty-ended") });
  await settle(60_000);
  expect(one.tabs()).toEqual(["near"]);
  expect(sessionsIn(owner.stored().tabs)).toEqual(["pty-1"]);
});

/** The app's answer to the report that the pane's process is gone. */
const settleLoss = async (window: ReturnType<typeof desktop>, sessionId: string) => {
  await act(async () => {
    await settleLostPairedPane({
      getState: () => window.state(),
      dispatch: (_workspaceId, action) => window.update((state) => workspaceReducer(state, action)),
    }, project, { sessionId: `local-${sessionId}`, backendSessionId: proxyOf(sessionId), owner: { sessionId, daemonEpoch: null } });
  });
};

it("keeps a crashed pane as ended on its own desktop only, until it is closed", async () => {
  const owner = ownerMachine({ running: ["pty-1"], tabs: [sharedTab("near", "pty-1")] });
  owner.crashed.add("pty-crashed");
  const one = desktop({ near: paneOf("pty-1"), work: paneOf("pty-crashed") });
  const two = desktop({ near: paneOf("pty-1") });
  await settle();
  await settleLoss(one, "pty-crashed");
  expect(one.state().sessions["local-pty-crashed"]).toMatchObject({
    lifecycle: "exited", continuity: { reason: "endedByOwner" },
  });
  await settle(60_000);
  expect(one.tabs().sort()).toEqual(["near", "work"]);
  expect(two.tabs()).toEqual(["near"]);
  expect(sessionsIn(owner.stored().tabs)).toEqual(["pty-1"]);

  owner.crashed.delete("pty-crashed");
  owner.closed.add("pty-crashed");
  await settle(60_000);
  expect(one.tabs()).toEqual(["near"]);
});

it("keeps a shared pane that crashed on every desktop until one of them closes it", async () => {
  const owner = ownerMachine({ running: ["pty-1", "pty-2"], tabs: [sharedTab("near", "pty-1"), sharedTab("work", "pty-2")] });
  const windows = [0, 1].map(() => desktop({ near: paneOf("pty-1"), work: paneOf("pty-2") }));
  await settle();
  owner.running.pop();
  owner.crashed.add("pty-2");
  owner.restart();
  for (const window of windows) await settleLoss(window, "pty-2");
  await settle(60_000);
  for (const window of windows) {
    expect(window.tabs().sort()).toEqual(["near", "work"]);
    expect(window.state().sessions["local-pty-2"].lifecycle).toBe("exited");
  }

  windows[0].update((state) => ({ ...state, layout: layoutReducer(state.layout, { type: "CLOSE_TAB", tabId: "work" }) }));
  await settle();
  expect(sessionsIn(owner.stored().tabs)).toEqual(["pty-1"]);
  for (const window of windows) expect(window.tabs()).toEqual(["near"]);
});
