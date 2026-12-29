import { act, cleanup, renderHook } from "@testing-library/react";
import { useState } from "react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";

const native = vi.hoisted(() => ({ invoke: vi.fn() }));

// Only the native boundary is replaced: the hooks, the paired adapter and the host store are real.
vi.mock("@tauri-apps/api/core", async (importOriginal) => ({
  ...(await importOriginal<typeof import("@tauri-apps/api/core")>()),
  isTauri: () => true,
  invoke: native.invoke,
}));

import { resetPaneContinuitySupport } from "../lib/paneContinuity";
import type { PairedHostOperationRequest } from "../lib/pairedDaemonProject";
import { resetPairedSessionOwnersForTest, resolvePairedSessionOwners } from "../lib/pairedSessionOwners";
import type { RegisteredProject } from "../lib/types";
import { createLayoutState, layoutReducer } from "./layout";
import { remoteHostKey, remoteHostStore } from "./remoteHostStore";
import { useLayoutSync, usePairedLayoutAdapter } from "./useLayoutSync";
import type { WorkspaceState } from "./workspaceStore";

const REPO_ROOT = "/home/test/app";
const MACHINE = "machine-a";
const RELAY = "https://relay.example";
const HOST = remoteHostKey(RELAY, MACHINE);
const GENERATION = "3";
const PROXY = `daemon-session:${"a".repeat(64)}`;
const project: RegisteredProject = {
  workspaceId: `daemon:${"b".repeat(64)}`,
  repoRoot: REPO_ROOT,
  target: { kind: "pairedDaemon", hostId: HOST },
  remoteWorkspaceId: "project-a",
};

/** The owner machine behind the desktop's native commands; it refuses the first `refusals` capability requests. */
function ownerMachine(refusals: number) {
  let stored = { workspaceId: "project-a", worktreeKey: "main", revision: 0, tabs: [] as { id: string }[] };
  let refusing = refusals;
  const running: string[] = [];
  const waiting: (() => void)[] = [];
  const answer = async ({ operation }: PairedHostOperationRequest): Promise<{ kind: string; data: unknown }> => {
    switch (operation.kind) {
      case "capabilities":
        if (refusing > 0) {
          refusing -= 1;
          throw new Error("owner away");
        }
        return { kind: "capabilities", data: {
          apiVersion: 1, machineId: MACHINE, daemonEpoch: "7", platform: "linux", accessScope: "machine", permission: "control",
          capabilities: ["terminalCreateV1", "layoutSyncV1", "paneContinuityV1"],
          limits: { directoryEntries: 1000, terminalSessions: 64 },
        } };
      case "sessions":
        return { kind: "sessions", data: {
          revision: "1", completeness: "complete", unavailableWorkspaceIds: [],
          sessions: running.map((sessionId) => ({
            target: { machineId: MACHINE, daemonEpoch: "7", sessionId }, workspaceId: "project-a", worktree: null,
            cwd: REPO_ROOT, cols: 120, rows: 36, running: true, providerSession: null, startSequence: "0", endSequence: "0",
          })),
        } };
      case "layoutGet":
        while (operation.afterRevision === stored.revision) await new Promise<void>((resolve) => { waiting.push(resolve); });
        return { kind: "layout", data: stored };
      case "layoutPut":
        if (operation.baseRevision !== stored.revision) return { kind: "layoutConflict", data: stored };
        stored = { ...stored, revision: stored.revision + 1, tabs: operation.tabs as { id: string }[] };
        for (const wake of waiting.splice(0)) wake();
        return { kind: "layout", data: stored };
      default:
        throw new Error(`unexpected operation ${operation.kind}`);
    }
  };
  native.invoke.mockImplementation(async (command: string, args: { request: PairedHostOperationRequest }) => {
    if (command === "paired_host_operation") {
      return { hostId: HOST, generation: GENERATION, result: structuredClone(await answer(args.request)) };
    }
    if (command === "cmd_paired_session_owner") return running[0] ?? null;
    if (command === "cmd_paired_terminal_reattach") return PROXY;
    throw new Error(`unexpected command ${command}`);
  });
  return { running, stored: () => stored };
}

function desktop() {
  return renderHook(() => {
    const [state, setState] = useState<WorkspaceState>(() => ({
      worktrees: [], activeWorktreePath: REPO_ROOT, sessions: {}, layout: createLayoutState(),
    }));
    useLayoutSync({
      project,
      state,
      enabled: true,
      adapter: usePairedLayoutAdapter(project),
      dispatch: (action) => { if (action.type === "RESTORE_WORKSPACE") setState(action.state); },
    });
    return { state, setState };
  }).result;
}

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
  resetPairedSessionOwnersForTest();
  resetPaneContinuitySupport();
  vi.useRealTimers();
});

it.each([0, 3])("shows a terminal opened on one desktop on the other, after %i failed first contacts", async (refusals) => {
  const owner = ownerMachine(refusals);
  const one = desktop();
  const two = desktop();
  const settle = () => act(async () => { await vi.advanceTimersByTimeAsync(10_000); });
  await settle();
  expect(owner.stored().revision).toBe(0);

  owner.running.push("pty-1");
  act(() => {
    one.current.setState((state) => ({
      ...state,
      sessions: { s1: {
        id: "s1", cwd: REPO_ROOT, workspaceId: project.workspaceId, worktree: null, backendSessionId: PROXY, lifecycle: "working",
      } },
      layout: layoutReducer(state.layout, { type: "ADD_TAB", tab: { id: "opened", label: "Terminal 1", sessionId: "s1" } }),
    }));
    // The app asks for the owner's id of every paired pane it shows.
    resolvePairedSessionOwners([PROXY]);
  });
  await settle();

  expect(owner.stored().tabs.map((tab) => tab.id)).toEqual(["opened"]);
  expect(JSON.stringify(owner.stored().tabs)).toContain('"backendSessionId":"pty-1"');
  for (const window of [one, two]) {
    expect(window.current.state.layout.tabs.map((tab) => tab.id)).toEqual(["opened"]);
  }
});
