import { act, cleanup, fireEvent, render, renderHook, screen, waitFor } from "@testing-library/react";
import { useReducer, useRef, useState } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const native = vi.hoisted(() => ({ invoke: vi.fn() }));

// Only the native boundary is replaced: every caller, the paired adapter and the host store are real.
vi.mock("@tauri-apps/api/core", async (importOriginal) => ({
  ...(await importOriginal<typeof import("@tauri-apps/api/core")>()),
  isTauri: () => true,
  invoke: native.invoke,
}));
vi.mock("@tauri-apps/api/event", async (importOriginal) => ({
  ...(await importOriginal<typeof import("@tauri-apps/api/event")>()),
  listen: async () => () => undefined,
}));

vi.mock("@tauri-apps/api/window", async (importOriginal) => ({
  ...(await importOriginal<typeof import("@tauri-apps/api/window")>()),
  getCurrentWindow: () => ({ label: "main", onDragDropEvent: async () => () => undefined }),
}));

import fixtures from "../../../docs/evidence/paired-daemon/fixtures/contracts.json";
import { TerminalPane } from "../components/TerminalPane";
import { collectAutoResumeCandidates } from "../lib/agentAutoResume";
import { persistProjects } from "../lib/appShellPersistence";
import { canRetryPane, resetPaneContinuitySupport } from "../lib/paneContinuity";
import { createPairedDaemonProjectAdapter, type PairedHostOperationRequest } from "../lib/pairedDaemonProject";
import { followUnattachedPanes, pairedPaneRetry, retryUnadoptedPane } from "../lib/pairedPaneRebind";
import { isMachineAwaited, noteMachineAsked, pairedMachineKey, resetMachineContactForTests } from "../lib/machineContact";
import { startPairedRemoteWatcher } from "../lib/pairedRemoteWatcher";
import { resetPairedSessionOwnersForTest } from "../lib/pairedSessionOwners";
import { paneHolder } from "../lib/recoveryReasonCopy";
import type { PaneContinuity, RegisteredProject, TerminalRemoteStatus, TerminalSession } from "../lib/types";
import type { PaneMark } from "../lib/workspaceView";
import { createLayoutState } from "./layout";
import { ownerHeldSessions } from "./ownerHeldSessions";
import { listPairedProjectWorktrees } from "./pairedProjectWorktrees";
import { remoteHostKey, remoteHostStore } from "./remoteHostStore";
import type { SharedLayout } from "./layoutSync";
import { useLayoutSync, usePairedLayoutAdapter } from "./useLayoutSync";
import { useUnsavedPanes } from "./useUnsavedPanes";
import { readSharedLayout } from "../lib/unusedSession";
import { clearHmrWorkspaceState } from "./hmrWorkspaceState";
import { resetWorkspaceRestore } from "./workspaceRestore";
import { clearWorkspaceSnapshot } from "./workspaceSnapshotCache";
import { useWorkspaceStore, workspaceReducer, type WorkspaceAction, type WorkspaceServices, type WorkspaceState } from "./workspaceStore";
import { createWorkspaceViewStore, viewOwnersOf } from "./workspaceViewSync";

const MACHINE = "machine-a";
const RELAY = "https://relay.example";
const HOST = remoteHostKey(RELAY, MACHINE);
const GENERATION = "3";
const PROXY_PREFIX = "daemon-session:";
const REQUEST = "00000000-0000-4000-8000-000000000001";
const project: RegisteredProject = {
  workspaceId: `daemon:${"b".repeat(64)}`, repoRoot: "/home/test/app",
  target: { kind: "pairedDaemon", hostId: HOST }, remoteWorkspaceId: "project-a",
};

type OwnerRow = { sessionId: string; running: boolean; daemonEpoch?: string; continuity?: PaneContinuity };

/** The owner machine behind the native commands; it does not answer while `gate` is pending. */
function ownerMachine(rows: OwnerRow[] = []) {
  let waiting: (() => void)[] = [];
  let layoutPolls: (() => void)[] = [];
  const owner = {
    rows, gate: Promise.resolve(), kinds: [] as string[], restored: [] as string[],
    view: { workspaceId: "project-a", revision: 1, worktreeOrder: ["main", "wt:a"], marks: [] as PaneMark[] },
    layout: { workspaceId: "project-a", worktreeKey: "main", revision: 1, tabs: [] } as SharedLayout,
    /** What this computer's daemon answers the next adoption with, instead of a proxy. */
    refusal: null as { code: string } | null,
    /** What a session list waits for, or fails with. */
    beforeListing: async (): Promise<void> => {},
    completeness: "complete", restoresPanes: true, exitCode: 1, availability: "ready",
    /** What Git's answer waits for, or fails with. */
    beforeWorktrees: async (): Promise<void> => {},
    /** What the question about one session waits for, or fails with. */
    beforeRecord: async (_sessionId: string): Promise<void> => {},
    /** Stores another desktop's document and answers the polls for a newer one. */
    publish: (tabs: SharedLayout["tabs"]): void => {
      owner.layout = { ...owner.layout, revision: owner.layout.revision + 1, tabs };
      const woken = layoutPolls;
      layoutPolls = [];
      for (const wake of woken) wake();
    },
  };
  const target = (sessionId: string) => ({
    machineId: MACHINE, daemonEpoch: owner.rows.find((row) => row.sessionId === sessionId)?.daemonEpoch ?? "7", sessionId,
  });
  const rowOf = ({ sessionId, running, continuity }: OwnerRow) => ({
    target: target(sessionId), workspaceId: "project-a", worktree: null, cwd: "/home/test/app", cols: 120, rows: 36,
    running, providerSession: null, startSequence: "0", endSequence: "0", ...(continuity ? { continuity } : {}),
  });
  const answer = async ({ operation }: PairedHostOperationRequest): Promise<{ kind: string; data: unknown }> => {
    switch (operation.kind) {
      case "capabilities":
        return { kind: "capabilities", data: {
          apiVersion: 1, machineId: MACHINE, daemonEpoch: "7", platform: "linux", accessScope: "machine", permission: "control",
          capabilities: ["machineWorkspaceV1", "managedWorktreesV1", "terminalCreateV1", "layoutSyncV1", "workspaceViewV1",
            ...(owner.restoresPanes ? ["paneContinuityV1"] : [])],
          limits: { directoryEntries: 1000, terminalSessions: 64 },
        } };
      case "projects":
        return { kind: "projects", data: {
          revision: "1", completeness: "complete", unavailableWorkspaceIds: [],
          projects: [{ ...fixtures.find((row) => row.kind === "project")?.value, ...project, availability: owner.availability }],
        } };
      case "worktrees":
        await owner.beforeWorktrees();
        return { kind: "worktrees", data: { revision: "1", worktrees: [] } };
      case "sessions":
        await owner.beforeListing();
        return { kind: "sessions", data: {
          revision: "1", completeness: owner.completeness, unavailableWorkspaceIds: [], sessions: owner.rows.map(rowOf),
        } };
      case "session":
        await owner.beforeRecord(operation.sessionId);
        return { kind: "session", data: {
          status: "exited", session: rowOf({ sessionId: operation.sessionId, running: false }), exit: { code: owner.exitCode, signal: null },
        } };
      case "layoutGet":
        while (operation.afterRevision === owner.layout.revision) {
          await new Promise<void>((wake) => { layoutPolls.push(wake); });
        }
        return { kind: "layout", data: owner.layout };
      case "layoutPut":
        owner.layout = { ...owner.layout, revision: owner.layout.revision + 1, tabs: operation.tabs as SharedLayout["tabs"] };
        return { kind: "layout", data: owner.layout };
      case "restorePane":
        owner.restored.push(operation.sessionId);
        return { kind: "restorePane", data: null };
      case "viewGet":
        while (operation.afterRevision === owner.view.revision) {
          await new Promise<void>((wake) => { waiting.push(wake); });
        }
        return { kind: "view", data: owner.view };
      case "viewPut": {
        if (operation.baseRevision !== owner.view.revision) return { kind: "viewConflict", data: owner.view };
        owner.view = {
          ...owner.view, revision: owner.view.revision + 1,
          ...(operation.worktreeOrder ? { worktreeOrder: operation.worktreeOrder } : {}),
          marks: owner.view.marks.map((mark) =>
            operation.read.some((read) => read.leafId === mark.leafId && read.episodeId === mark.episodeId) ? { ...mark, readAt: 1 } : mark),
        };
        const woken = waiting;
        waiting = [];
        for (const wake of woken) wake();
        return { kind: "view", data: owner.view };
      }
      default:
        throw new Error(`unexpected operation ${operation.kind}`);
    }
  };
  native.invoke.mockImplementation(async (command: string, args: {
    request: PairedHostOperationRequest; descriptor: { target: { sessionId: string } }; sessionId: string;
  }) => {
    if (command === "paired_host_operation") {
      owner.kinds.push(args.request.operation.kind);
      await owner.gate;
      return { hostId: HOST, generation: GENERATION, result: structuredClone(await answer(args.request)) };
    }
    if (command === "cmd_paired_terminal_reattach") {
      const { refusal } = owner;
      owner.refusal = null;
      if (refusal) throw refusal;
      return `${PROXY_PREFIX}${args.descriptor.target.sessionId}`;
    }
    if (command === "cmd_terminal_describe") {
      return { sessionId: args.sessionId, incarnation: "life-1", isPairedProxy: true, running: true };
    }
    throw new Error(`unexpected command ${command}`);
  });
  return owner;
}

const paneOf = (ownerSessionId: string, more: Partial<TerminalSession> = {}): TerminalSession => ({
  id: `local-${ownerSessionId}`, cwd: "/home/test/app", workspaceId: project.workspaceId, worktree: null,
  backendSessionId: `${PROXY_PREFIX}${ownerSessionId}`, ownerSessionId, lifecycle: "working", ...more,
});

function windowWith(...panes: TerminalSession[]) {
  let state: WorkspaceState = {
    workspaceId: project.workspaceId, worktrees: [], activeWorktreePath: null, layout: createLayoutState([]),
    sessions: Object.fromEntries(panes.map((pane) => [pane.id, pane])),
  };
  return {
    context: {
      getState: () => state,
      dispatch: (_workspaceId: string, action: WorkspaceAction) => { state = workspaceReducer(state, action); },
    },
    pane: (ownerSessionId: string) => state.sessions[`local-${ownerSessionId}`],
  };
}

/** The store as the app runs it, with a promise for the next state that holds. */
function followViews() {
  const store = createWorkspaceViewStore();
  store.follow(viewOwnersOf([project], remoteHostStore.getState()));
  const until = (holds: () => boolean) => new Promise<void>((resolve) => {
    const check = () => { if (holds()) { unsubscribe(); resolve(); } };
    const unsubscribe = store.subscribe(check);
    if (holds()) { unsubscribe(); resolve(); }
  });
  return { store, until };
}

beforeEach(() => {
  persistProjects([project]);
  remoteHostStore.setState((state) => ({
    ...state, nativeStatus: "ready", machineFeaturesEnabled: true,
    hosts: { [HOST]: {
      hostId: HOST, name: "Owner", address: RELAY, relayOrigin: RELAY, transport: "relay", machineId: MACHINE,
      authStatus: "paired", grantScope: "machine", generation: GENERATION, online: true,
    } },
  }));
});

afterEach(() => {
  cleanup();
  window.localStorage.clear();
  // The host stays known: the desktop's store takes back a forgotten one only with a newer pairing.
  resetPairedSessionOwnersForTest();
  resetPaneContinuitySupport();
  resetMachineContactForTests();
});

it("keeps worktrees dragged before the owner's first answer and stores their order on it", async () => {
  const owner = ownerMachine();
  let answer = () => {};
  owner.gate = new Promise<void>((resolve) => { answer = resolve; });
  const { store } = followViews();

  const dragged = store.reorder(project.workspaceId, ["wt:a", "main"], ["main", "wt:a"]);
  answer();
  await dragged;

  expect(owner.view.worktreeOrder).toEqual(["wt:a", "main"]);
  expect(store.getSnapshot().orders[project.workspaceId]).toEqual(["wt:a", "main"]);
  store.follow([]);
});

it("marks a pane read on its owner, for every desktop that follows it", async () => {
  const owner = ownerMachine();
  owner.view.marks = [{ leafId: "leaf", state: "unread", episodeId: "done:1" }];
  const reader = followViews(), other = followViews();
  const markIn = ({ store }: typeof reader) => store.getSnapshot().views[project.workspaceId]?.marks[0];
  await Promise.all([reader, other].map((desktop) => desktop.until(() => markIn(desktop) !== undefined)));

  await reader.store.markRead(project.workspaceId, "leaf");
  await other.until(() => markIn(other)?.readAt !== undefined);

  expect(owner.view.marks[0]).toMatchObject({ episodeId: "done:1", readAt: 1 });
  for (const { store } of [reader, other]) store.follow([]);
});

it("follows a replaced pane, ends a held one and asks only once what the owner supports", async () => {
  const owner = ownerMachine([
    { sessionId: "new", running: true, continuity: { state: "restored", owned: true, recoveredFrom: "old" } },
  ]);
  const desktop = windowWith(
    paneOf("old", { continuity: { state: "restoring", owned: true } }),
    paneOf("held", { recoveryState: { phase: "blocked", reason: "CONTROL_CONFLICT" } }),
  );
  await followUnattachedPanes(desktop.context, HOST, () => [project]);

  expect(desktop.pane("old")).toMatchObject({ backendSessionId: `${PROXY_PREFIX}new`, ownerSessionId: "new" });
  expect(desktop.pane("held")).toMatchObject({ lifecycle: "exited", continuity: { reason: "endedByOwner" } });
  expect(owner.kinds.filter((kind) => kind === "capabilities")).toHaveLength(1);
});

it("records a replacement without the epoch of the session it replaced", async () => {
  const owner = ownerMachine([{ sessionId: "new", running: false, daemonEpoch: "8" }]);
  const desktop = windowWith(paneOf("old", { daemonEpoch: "7", continuity: { state: "restoring", owned: true } }));
  owner.beforeRecord = async (sessionId) => {
    if (sessionId === "old") {
      throw { machineError: { code: "SESSION_NOT_FOUND", message: "gone", retryable: false, requestId: REQUEST,
        details: { replacementSessionId: "new" } }, ambiguous: false };
    }
  };
  await followUnattachedPanes(desktop.context, HOST, () => [project]);
  expect(desktop.pane("old")).toMatchObject({ ownerSessionId: "new", daemonEpoch: null, remoteConnectionState: "reconnecting" });

  // The next check asks about the replacement under its own epoch.
  owner.exitCode = 0;
  await followUnattachedPanes(desktop.context, HOST, () => [project]);
  expect(desktop.pane("old")).toBeUndefined();
});

it("offers Retry for a crashed agent once its owner's next start can resume it, and sends it there", async () => {
  const owner = ownerMachine();
  const desktop = windowWith(paneOf("agent", { lifecycle: "exited", continuity: { state: "none", owned: true, reason: "endedByOwner", mayReturn: true } }));
  const { context } = desktop;
  await followUnattachedPanes(context, HOST, () => [project]);
  expect(canRetryPane(desktop.pane("agent").continuity)).toBe(false);

  owner.rows = [{ sessionId: "agent", running: false, continuity: { state: "interrupted", owned: true, reason: "endedAtShutdown" } }];
  await followUnattachedPanes(context, HOST, () => [project]);
  expect(canRetryPane(desktop.pane("agent").continuity)).toBe(true);
  await pairedPaneRetry(desktop.pane("agent"))!();

  expect(owner.restored).toEqual(["agent"]);
});

/** A desktop that has never shown the owner's one pane and takes it from the shared layout; `view` draws the pane. */
function desktopTakingSharedPane({ view = false } = {}) {
  let state: WorkspaceState = {
    workspaceId: project.workspaceId, worktrees: [], activeWorktreePath: project.repoRoot, layout: createLayoutState([]), sessions: {},
  };
  let announce: (status: TerminalRemoteStatus) => void = () => undefined;
  const errors: unknown[] = [];
  let refresh = () => {};
  let isDrawn = view;
  const context = {
    getState: () => state,
    dispatch: (_workspaceId: string, action: WorkspaceAction) => { state = workspaceReducer(state, action); refresh(); },
  };
  const pane = () => state.sessions["layout-sync:pty-1"];
  const stop = startPairedRemoteWatcher({
    ...context, listProjects: () => [project], refreshPaired: () => () => undefined, retryIntervalMs: 0,
    subscribeStatus: async (handler) => { announce = handler; return () => undefined; },
  });
  function Desktop() {
    const [, setTurn] = useState(0);
    refresh = () => setTurn((turn) => turn + 1);
    useLayoutSync({
      project, state, getState: () => state, enabled: true, adapter: usePairedLayoutAdapter(project),
      dispatch: (action) => context.dispatch(project.workspaceId, action), onError: (error) => errors.push(error),
    });
    return isDrawn && pane() ? (
      <TerminalPane
        session={pane()}
        active
        onRefreshSessionIdentity={(_id, onResult) => retryUnadoptedPane(context, HOST, () => [project], pane(), onResult)}
      />
    ) : null;
  }
  const { unmount } = render(<Desktop />);
  return { context, errors, announce: (status: TerminalRemoteStatus) => announce(status), pane,
    draw: () => act(() => { isDrawn = true; refresh(); }),
    close: () => { unmount(); stop(); } };
}

const sharedPane: SharedLayout["tabs"] = [{
  id: "tab-1", kind: "terminal", label: "main", pinned: false,
  paneTree: { type: "leaf", leafId: "leaf-1", backendSessionId: "pty-1" },
}];

it("binds a pane of the shared layout to its proxy and offers to take it from the desktop that holds it", async () => {
  const owner = ownerMachine([{ sessionId: "pty-1", running: true }]);
  owner.layout.tabs = sharedPane;
  const desktop = desktopTakingSharedPane();
  const proxy = `${PROXY_PREFIX}pty-1`;
  await waitFor(() => expect(desktop.pane()).toMatchObject({ backendSessionId: proxy, incarnation: "life-1", daemonEpoch: "7" }));

  desktop.announce({
    sessionId: proxy, state: "disconnected", generation: 0, replayGap: null,
    failure: { kind: "disconnected", message: "CONTROL_CONFLICT", holder: "Studio", takeover: true },
    descriptor: { backendSessionId: proxy, hostId: HOST, incarnation: "life-1", daemonEpoch: "7",
      target: { machineId: MACHINE, daemonEpoch: "7", sessionId: "pty-1" } },
  });
  expect(paneHolder(desktop.pane())).toBe("Studio");
  desktop.close();
});

describe("opening a worktree with the store and the layout sync together", () => {
  const checkout = { path: project.repoRoot, head: "abc", branch: "refs/heads/main", bare: false, detached: false, locked: null, prunable: null };
  const clear = () => { resetWorkspaceRestore(); clearHmrWorkspaceState(); clearWorkspaceSnapshot(); };
  beforeEach(clear);
  afterEach(() => { cleanup(); clear(); });

  function openDesktop() {
    const spawnTerminal = vi.fn(async () => `${PROXY_PREFIX}mine`);
    const services: WorkspaceServices = {
      ensureTerminalEvents: async () => undefined, listWorktrees: async () => [checkout], onWorktreeChanged: async () => () => undefined,
      isTauriRuntime: () => true, spawnTerminal, closeTerminal: async () => undefined, waitForTerminalExit: async () => undefined,
      readSharedLayout,
    };
    const { result } = renderHook(() => {
      const store = useWorkspaceStore({ workspaceId: project.workspaceId, services, registeredProjects: [project] });
      const latest = useRef(store.state);
      latest.current = store.state;
      useLayoutSync({
        project, state: store.state, getState: () => latest.current, dispatch: store.dispatchWorkspaceAction,
        enabled: store.state.activeWorktreePath !== null, adapter: usePairedLayoutAdapter(project),
      });
      return store;
    });
    return { result, spawnTerminal, open: () => act(async () => { await result.current.ensureTabForWorktree(checkout); }) };
  }

  it.each([
    ["the shared layout names", 1, sharedPane, "tab-1"],
    ["the owner lists before any layout names it", 0, [], "tab:owner-pty-1"],
  ])("starts no shell and then shows the terminal %s", async (_case, revision, tabs, tabId) => {
    const owner = ownerMachine([{ sessionId: "pty-1", running: true }]);
    owner.layout = { ...owner.layout, revision, tabs };
    const desktop = openDesktop();
    await desktop.open();
    await waitFor(() => {
      const { layout, sessions } = desktop.result.current.state;
      expect(layout.tabs.map((tab) => tab.id)).toEqual([tabId]);
      expect(Object.values(sessions).map((session) => session.backendSessionId)).toEqual([`${PROXY_PREFIX}pty-1`]);
    }, { timeout: 5_000 });
    await desktop.open();
    expect(desktop.spawnTerminal).not.toHaveBeenCalled();
  });

  it("starts one shell once the owner has said that there is none", async () => {
    ownerMachine();
    const desktop = openDesktop();
    await desktop.open();
    expect(desktop.spawnTerminal).toHaveBeenCalledTimes(1);
    expect(desktop.result.current.state.layout.tabs).toHaveLength(1);
  });
});

describe("a pane of the shared layout without a proxy", () => {
  beforeEach(() => { vi.useFakeTimers(); });
  afterEach(() => { vi.useRealTimers(); });

  const advance = (ms: number) => act(async () => { await vi.advanceTimersByTimeAsync(ms); });
  const notice = () => screen.getByTestId("terminal-pane-overlay");

  /** Shows the pane; the terminal view may also ask for things that are not the owner's. */
  function show(owner: ReturnType<typeof ownerMachine>, leaf: object = {}, view = true) {
    owner.layout.tabs = sharedPane.map((tab) => ({ ...tab, paneTree: { ...tab.paneTree, ...leaf } }) as typeof tab);
    const answer = native.invoke.getMockImplementation()!;
    const answered = ["paired_host_operation", "cmd_paired_terminal_reattach", "cmd_terminal_describe"];
    native.invoke.mockImplementation(async (command: string, args: unknown) =>
      answered.includes(command) ? answer(command, args) : undefined);
    return desktopTakingSharedPane({ view });
  }

  it.each([
    ["never answers", (released: Promise<void>) => released, [{ sessionId: "pty-1", running: true }]],
    ["fails", async () => { throw { code: "TIMEOUT", message: "TIMEOUT" }; }, [{ sessionId: "pty-1", running: true }]],
    ["lacks the pane", async () => {}, []],
  ] as const)("names its state and offers Retry when the owner's list %s", async (_case, beforeListing, rows) => {
    const owner = ownerMachine([...rows]);
    let release = () => {};
    const released = new Promise<void>((resolve) => { release = resolve; });
    owner.beforeListing = () => beforeListing(released);
    // The owner still holds the pane, whatever its list says.
    const answer = native.invoke.getMockImplementation()!;
    native.invoke.mockImplementation(async (command: string, args: { request?: PairedHostOperationRequest }) =>
      args?.request?.operation.kind === "session"
        ? { hostId: HOST, generation: GENERATION, result: { kind: "session", data: {
            status: "running",
            session: { target: { machineId: MACHINE, daemonEpoch: "7", sessionId: "pty-1" }, workspaceId: "project-a", worktree: null,
              cwd: "/home/test/app", cols: 120, rows: 36, running: true, providerSession: null, startSequence: "0", endSequence: "0" },
          } } }
        : answer(command, args));
    const desktop = show(owner);

    await advance(1_000);
    expect(notice()).toHaveAttribute("data-pane-status-bar", "docked");
    expect(notice()).toHaveTextContent("Reconnecting...");
    expect(screen.queryByRole("button", { name: "Retry session recovery" })).toBeNull();

    await advance(11_000);
    expect(notice()).toHaveTextContent("The machine isn't answering yet.");
    expect(notice()).not.toHaveTextContent("TIMEOUT");
    const lists = () => owner.kinds.filter((kind) => kind === "sessions").length;
    const before = lists();
    fireEvent.click(screen.getByRole("button", { name: "Retry session recovery" }));
    await advance(0);
    expect(lists()).toBeGreaterThan(before);
    expect(native.invoke.mock.calls.map(([command]) => command)).not.toContain("cmd_native_terminal_attach");
    desktop.close();
    // Reads of one machine are shared, so one left waiting would hold up the next case.
    release();
    await advance(0);
  });

  const noReason: PaneContinuity = { state: "none", owned: true };
  it.each([
    ["a crashed agent's", undefined, 1], ["a crashed agent's", noReason, 1],
    ["a finished shell's", undefined, 0], ["a finished shell's", noReason, 0],
  ] as const)("reads the end of %s row that only says nothing runs (%o), after the first list failed", async (_case, continuity, exitCode) => {
    const owner = ownerMachine([{ sessionId: "pty-1", running: false, ...(continuity ? { continuity } : {}) }]);
    owner.exitCode = exitCode;
    owner.beforeListing = async () => { throw { code: "TIMEOUT", message: "TIMEOUT" }; };
    const desktop = show(owner, exitCode === 1 ? { agentType: "claude", providerSession: { key: "session_id", id: "conversation" } } : {});
    await advance(1_000);
    expect(notice()).toHaveTextContent("Reconnecting...");

    owner.beforeListing = async () => {};
    fireEvent.focus(window);
    await advance(1_000);
    if (exitCode === 0) {
      expect(desktop.pane()).toBeUndefined();
      expect(desktop.context.getState().layout.tabs).toEqual([]);
    } else {
      expect(desktop.pane()).toMatchObject({ lifecycle: "exited", continuity: { reason: "endedByOwner" } });
      expect(notice()).toHaveTextContent("Remote session ended");
      expect(collectAutoResumeCandidates(desktop.context.getState())).toEqual([]);
    }
    desktop.close();
  });

  it("reads the end of a row that only says nothing runs from the first list", async () => {
    const desktop = show(ownerMachine([{ sessionId: "pty-1", running: false }]));
    await advance(1_000);
    expect(desktop.pane()).toMatchObject({ lifecycle: "exited", continuity: { reason: "endedByOwner" } });
    expect(notice()).toHaveTextContent("Remote session ended");
    desktop.close();
  });

  /**
   * Adopts `pty-1` at epoch 7; the owner then restarts, and its document names `pty-2` of epoch 8. The
   * view is drawn after that: how a live terminal attaches is not the subject here.
   */
  async function restartOwner(owner: ReturnType<typeof ownerMachine>, leaf: object) {
    const desktop = show(owner, leaf, false);
    await advance(1_000);
    expect(desktop.pane()).toMatchObject({ backendSessionId: `${PROXY_PREFIX}pty-1`, daemonEpoch: "7" });
    owner.rows = [{ sessionId: "pty-2", running: false, daemonEpoch: "8" }];
    await act(async () => {
      owner.publish(sharedPane.map((tab) => ({ ...tab, paneTree: { ...tab.paneTree, ...leaf, backendSessionId: "pty-2" } }) as typeof tab));
    });
    await advance(1_000);
    desktop.draw();
    return desktop;
  }
  const agentLeaf = { agentType: "claude", providerSession: { key: "session_id", id: "conversation" } };

  it.each([
    ["crashed agent", 1, "at once"], ["crashed agent", 1, "after Retry"],
    ["finished shell", 0, "at once"], ["finished shell", 0, "after Retry"],
  ] as const)("reads the end of a %s (code %i) %s when its owner restarted it under another epoch", async (_what, exitCode, how) => {
    const owner = ownerMachine([{ sessionId: "pty-1", running: true }]);
    owner.exitCode = exitCode;
    if (how === "after Retry") owner.beforeRecord = async () => { throw { code: "TIMEOUT", message: "TIMEOUT" }; };
    const desktop = await restartOwner(owner, exitCode === 1 ? agentLeaf : {});

    if (how === "after Retry") {
      // Never the new id under the old epoch, and no proxy of the new session is claimed.
      expect(desktop.pane()).toMatchObject({ ownerSessionId: "pty-2", daemonEpoch: null, remoteConnectionState: "reconnecting" });
      await advance(11_000);
      expect(notice()).toHaveTextContent("The machine isn't answering yet.");
      owner.beforeRecord = async () => {};
      fireEvent.click(screen.getByRole("button", { name: "Retry session recovery" }));
      await advance(0);
    }
    if (exitCode === 0) {
      expect(desktop.pane()).toBeUndefined();
      expect(desktop.context.getState().layout.tabs).toEqual([]);
    } else {
      expect(desktop.pane()).toMatchObject({ lifecycle: "exited", ownerSessionId: "pty-2", continuity: { reason: "endedByOwner" } });
      expect(notice()).toHaveTextContent("Remote session ended");
      expect(collectAutoResumeCandidates(desktop.context.getState())).toEqual([]);
    }
    desktop.close();
  });

  it("follows the restored session, with its epoch, once it runs", async () => {
    const owner = ownerMachine([{ sessionId: "pty-1", running: true }]);
    owner.beforeRecord = async () => { throw { code: "TIMEOUT", message: "TIMEOUT" }; };
    const desktop = await restartOwner(owner, {});
    owner.rows = [{ sessionId: "pty-2", running: true, daemonEpoch: "8" }];
    fireEvent.focus(window);
    await advance(1_000);
    expect(desktop.pane()).toMatchObject({ backendSessionId: `${PROXY_PREFIX}pty-2`, ownerSessionId: "pty-2", daemonEpoch: "8" });
    desktop.close();
  });

  it("loses the pane of an owner that restores nothing only after two complete lists", async () => {
    const owner = ownerMachine([]);
    owner.restoresPanes = false;
    owner.completeness = "partial";
    // Such an owner has no record of a pane it does not list.
    const answer = native.invoke.getMockImplementation()!;
    native.invoke.mockImplementation(async (command: string, args: { request?: PairedHostOperationRequest }) =>
      args?.request?.operation.kind === "session"
        ? { hostId: HOST, generation: GENERATION, result: { kind: "session", data: {
            status: "expired", target: { machineId: MACHINE, daemonEpoch: "7", sessionId: "pty-1" },
          } } }
        : answer(command, args));
    const desktop = show(owner);
    await advance(1_000);
    fireEvent.focus(window);
    await advance(1_000);
    expect(desktop.pane()).toMatchObject({ backendSessionId: "pty-1", remoteConnectionState: "reconnecting" });
    expect(desktop.pane().lifecycle).not.toBe("exited");

    owner.completeness = "complete";
    fireEvent.focus(window);
    await advance(1_000);
    expect(desktop.pane()).toMatchObject({ lifecycle: "exited", backendUnavailableReason: "remote_session_gone" });
    desktop.close();
  });

  it("is shown as ended once the owner has a record of its end", async () => {
    const desktop = show(ownerMachine([]));
    await advance(1_000);
    expect(desktop.pane()).toMatchObject({ lifecycle: "exited", continuity: { reason: "endedByOwner" } });
    expect(notice()).toHaveTextContent("Remote session ended");
    desktop.close();
  });
});

it("adopts a pane of the shared layout when the window is focused after the list failed", async () => {
  const owner = ownerMachine([{ sessionId: "pty-1", running: true }]);
  owner.layout.tabs = sharedPane;
  owner.beforeListing = async () => { throw { code: "TIMEOUT", message: "TIMEOUT" }; };
  const desktop = desktopTakingSharedPane();
  await waitFor(() => expect(desktop.errors.length).toBeGreaterThan(0));
  expect(desktop.pane()).toMatchObject({ backendSessionId: "pty-1", remoteConnectionState: "reconnecting" });

  // Only the watcher asks again.
  owner.beforeListing = async () => {};
  fireEvent.focus(window);
  await waitFor(() => expect(desktop.pane()).toMatchObject({
    backendSessionId: `${PROXY_PREFIX}pty-1`, ownerSessionId: "pty-1", remoteConnectionState: "connected",
  }));
  desktop.close();
});

it("adopts a pane of the shared layout later when this computer's daemon refused it first", async () => {
  const owner = ownerMachine([{ sessionId: "pty-1", running: true }]);
  owner.layout.tabs = sharedPane;
  owner.refusal = { code: "PAIRED_PROXY_BUSY" };
  const desktop = desktopTakingSharedPane();
  await waitFor(() => expect(desktop.errors).toHaveLength(1));
  expect(desktop.pane()).toMatchObject({ backendSessionId: "pty-1", remoteConnectionState: "reconnecting" });

  await followUnattachedPanes(desktop.context, HOST, () => [project]);
  expect(desktop.pane()).toMatchObject({ backendSessionId: `${PROXY_PREFIX}pty-1`, ownerSessionId: "pty-1" });
  desktop.close();
});

it("shows the owner's not saved mark on a paired pane", async () => {
  ownerMachine([{ sessionId: "pty-1", running: true, continuity: { state: "none", owned: true, reason: "notSaved" } }]);
  const initial = windowWith(paneOf("pty-1")).context.getState();
  const { result } = renderHook(() => {
    const [state, dispatch] = useReducer(workspaceReducer, initial);
    useUnsavedPanes({ project, state, getState: () => state, dispatch, enabled: true, adapter: usePairedLayoutAdapter(project) });
    return state.sessions["local-pty-1"].continuity;
  });
  await waitFor(() => expect(result.current?.reason).toBe("notSaved"));
});

it("tells the panes the owner still holds from the ones it does not know", async () => {
  ownerMachine([{ sessionId: "pty-1", running: true }]);
  const isHeld = await ownerHeldSessions(project.workspaceId, project, undefined);
  expect(isHeld?.(paneOf("pty-1"), false)).toBe(true);
  expect(isHeld?.(paneOf("pty-2"), false)).toBe(false);
});

it("lists the worktrees of a paired project", async () => {
  const owner = ownerMachine();
  await expect(listPairedProjectWorktrees(project)).resolves.toEqual([]);
  expect(owner.kinds).toEqual(["capabilities", "projects", "worktrees"]);
});

describe("the wait for a machine that was asked", () => {
  const isAwaited = () => isMachineAwaited(project.workspaceId);
  beforeEach(() => { noteMachineAsked(project.workspaceId, pairedMachineKey(HOST)); });

  it("ends when the machine answers that the project's folder is not there", async () => {
    const owner = ownerMachine();
    owner.availability = "missing";
    await expect(listPairedProjectWorktrees(project)).resolves.toBeNull();
    expect(isAwaited()).toBe(false);
  });

  it("ends although Git there is too slow for the listing", async () => {
    const owner = ownerMachine();
    owner.beforeWorktrees = () => Promise.reject({ code: "TIMEOUT", machineError: null, requestId: null, ambiguous: false });
    await expect(listPairedProjectWorktrees(project)).rejects.toMatchObject({ code: "TIMEOUT" });
    expect(isAwaited()).toBe(false);
  });

  it.each([
    ["goes on while nothing answers", { code: "TIMEOUT", machineError: null, requestId: null, ambiguous: false }, true],
    ["goes on when the way there reports that it cannot be reached",
      { code: "HOST_UNAVAILABLE", requestId: REQUEST, ambiguous: false,
        machineError: { code: "HOST_UNAVAILABLE", message: "Unavailable", retryable: true, requestId: REQUEST, details: {} } }, true],
    ["ends when the machine refuses",
      { code: "PROJECT_NOT_FOUND", requestId: REQUEST, ambiguous: false,
        machineError: { code: "PROJECT_NOT_FOUND", message: "Not found", retryable: false, requestId: REQUEST, details: {} } }, false],
  ])("%s", async (_case, failure, awaited) => {
    const owner = ownerMachine();
    owner.gate = Promise.reject(failure);
    await expect(createPairedDaemonProjectAdapter({ hostId: HOST, generation: GENERATION }).capabilities())
      .rejects.toMatchObject({ code: failure.code });
    expect(isAwaited()).toBe(awaited);
  });
});
