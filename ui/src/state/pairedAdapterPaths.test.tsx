import { cleanup, renderHook, waitFor } from "@testing-library/react";
import { useReducer } from "react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";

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

import fixtures from "../../../docs/evidence/paired-daemon/fixtures/contracts.json";
import { persistProjects } from "../lib/appShellPersistence";
import { canRetryPane, resetPaneContinuitySupport } from "../lib/paneContinuity";
import type { PairedHostOperationRequest } from "../lib/pairedDaemonProject";
import { followUnattachedPanes, pairedPaneRetry } from "../lib/pairedPaneRebind";
import { resetPairedSessionOwnersForTest } from "../lib/pairedSessionOwners";
import type { PaneContinuity, RegisteredProject, TerminalSession } from "../lib/types";
import type { PaneMark } from "../lib/workspaceView";
import { createLayoutState } from "./layout";
import { ownerHeldSessions } from "./ownerHeldSessions";
import { listPairedProjectWorktrees } from "./pairedProjectWorktrees";
import { remoteHostKey, remoteHostStore } from "./remoteHostStore";
import { usePairedLayoutAdapter } from "./useLayoutSync";
import { useUnsavedPanes } from "./useUnsavedPanes";
import { workspaceReducer, type WorkspaceAction, type WorkspaceState } from "./workspaceStore";
import { createWorkspaceViewStore, viewOwnersOf } from "./workspaceViewSync";

const MACHINE = "machine-a";
const RELAY = "https://relay.example";
const HOST = remoteHostKey(RELAY, MACHINE);
const GENERATION = "3";
const PROXY_PREFIX = "daemon-session:";
const project: RegisteredProject = {
  workspaceId: `daemon:${"b".repeat(64)}`, repoRoot: "/home/test/app",
  target: { kind: "pairedDaemon", hostId: HOST }, remoteWorkspaceId: "project-a",
};

type OwnerRow = { sessionId: string; running: boolean; continuity?: PaneContinuity };

/** The owner machine behind the native commands; it does not answer while `gate` is pending. */
function ownerMachine(rows: OwnerRow[] = []) {
  let waiting: (() => void)[] = [];
  const owner = {
    rows, gate: Promise.resolve(), kinds: [] as string[], restored: [] as string[],
    view: { workspaceId: "project-a", revision: 1, worktreeOrder: ["main", "wt:a"], marks: [] as PaneMark[] },
  };
  const target = (sessionId: string) => ({ machineId: MACHINE, daemonEpoch: "7", sessionId });
  const rowOf = ({ sessionId, running, continuity }: OwnerRow) => ({
    target: target(sessionId), workspaceId: "project-a", worktree: null, cwd: "/home/test/app", cols: 120, rows: 36,
    running, providerSession: null, startSequence: "0", endSequence: "0", ...(continuity ? { continuity } : {}),
  });
  const answer = async ({ operation }: PairedHostOperationRequest): Promise<{ kind: string; data: unknown }> => {
    switch (operation.kind) {
      case "capabilities":
        return { kind: "capabilities", data: {
          apiVersion: 1, machineId: MACHINE, daemonEpoch: "7", platform: "linux", accessScope: "machine", permission: "control",
          capabilities: ["machineWorkspaceV1", "managedWorktreesV1", "terminalCreateV1", "layoutSyncV1", "paneContinuityV1", "workspaceViewV1"],
          limits: { directoryEntries: 1000, terminalSessions: 64 },
        } };
      case "projects":
        return { kind: "projects", data: {
          revision: "1", completeness: "complete", unavailableWorkspaceIds: [],
          projects: [{ ...fixtures.find((row) => row.kind === "project")?.value, ...project }],
        } };
      case "worktrees":
        return { kind: "worktrees", data: { revision: "1", worktrees: [] } };
      case "sessions":
        return { kind: "sessions", data: {
          revision: "1", completeness: "complete", unavailableWorkspaceIds: [], sessions: owner.rows.map(rowOf),
        } };
      case "session":
        return { kind: "session", data: {
          status: "exited", session: rowOf({ sessionId: operation.sessionId, running: false }), exit: { code: 1, signal: null },
        } };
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
    request: PairedHostOperationRequest; descriptor: { target: { sessionId: string } };
  }) => {
    if (command === "paired_host_operation") {
      owner.kinds.push(args.request.operation.kind);
      await owner.gate;
      return { hostId: HOST, generation: GENERATION, result: structuredClone(await answer(args.request)) };
    }
    if (command === "cmd_paired_terminal_reattach") return `${PROXY_PREFIX}${args.descriptor.target.sessionId}`;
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
