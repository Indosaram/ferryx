import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import fixtures from "../../../docs/evidence/paired-daemon/fixtures/contracts.json";
import type { SharedLayout } from "../state/layoutSync";
import { remoteHostKey, remoteHostStore } from "../state/remoteHostStore";
import { clearWorkspaceSnapshot, setWorkspaceSnapshot } from "../state/workspaceSnapshotCache";
import type { WorkspaceState } from "../state/workspaceStore";
import { setEffectiveProjects } from "./effectiveProjects";
import { describeTerminal, layoutGetCurrent, type RegisteredProject } from "./tauri";
import type { TerminalSession } from "./types";
import { resetPaneContinuitySupport } from "./paneContinuity";
import { adoptUnshownTerminal, askSshMachineAgain, closeHeldTerminal, closeUnusedSession, readSharedLayout, sharedLayoutShows } from "./unusedSession";

const ipc = vi.hoisted(() => ({ invoke: vi.fn() }));
vi.mock("@tauri-apps/api/core", async (importOriginal) => ({
  ...(await importOriginal<typeof import("@tauri-apps/api/core")>()),
  invoke: ipc.invoke,
  isTauri: () => true,
}));
vi.mock("./tauri", async (importOriginal) => ({
  ...(await importOriginal<typeof import("./tauri")>()),
  layoutGetCurrent: vi.fn(),
  describeTerminal: vi.fn(),
}));

const place = { workspaceId: "ws", worktree: { wsId: "ws", slug: "feat-1" }, worktreePath: "/repo/feat-1" };

function layout(backendSessionId: string | null): SharedLayout {
  return {
    workspaceId: "ws",
    revision: 1,
    tabs: backendSessionId === null ? [] : [{
      id: "tab", kind: "terminal", label: "main", pinned: false,
      paneTree: {
        type: "split", direction: "vertical", ratio: 0.5,
        first: { type: "leaf", leafId: "one", backendSessionId: "other" },
        second: { type: "leaf", leafId: "two", backendSessionId },
      },
    }],
  };
}

describe("askSshMachineAgain", () => {
  afterEach(() => setEffectiveProjects([]));

  it("asks for the current layout of one project of the machine", async () => {
    vi.mocked(layoutGetCurrent).mockReset().mockResolvedValue(null);
    const project = (workspaceId: string, hostId: string): RegisteredProject =>
      ({ workspaceId, repoRoot: "/repo", target: { kind: "ssh", hostId } });
    setEffectiveProjects([project("ssh:other", "other"), project("ssh:one", "server"), project("ssh:two", "server")]);
    await askSshMachineAgain("server");
    await askSshMachineAgain("unknown");
    expect(vi.mocked(layoutGetCurrent).mock.calls).toEqual([["ssh:one"]]);
  });
});

describe("closeUnusedSession", () => {
  const close = vi.fn(async () => undefined);

  beforeEach(() => {
    close.mockClear();
    vi.mocked(layoutGetCurrent).mockReset();
    vi.stubGlobal("__TAURI_INTERNALS__", {});
  });
  afterEach(() => {
    vi.unstubAllGlobals();
    clearWorkspaceSnapshot();
  });

  it("closes a session that no pane and no shared layout names", async () => {
    vi.mocked(layoutGetCurrent).mockResolvedValue(layout(null));
    await closeUnusedSession("late", { place, getSessions: () => ({}), close });
    expect(close).toHaveBeenCalledWith("late");
  });

  it("keeps a session another workspace shows", async () => {
    vi.mocked(layoutGetCurrent).mockResolvedValue(layout(null));
    setWorkspaceSnapshot("ws-2", {
      sessions: { pane: { id: "pane", backendSessionId: "late" } },
    } as unknown as WorkspaceState);
    await closeUnusedSession("late", { place, getSessions: () => ({}), close });
    expect(close).not.toHaveBeenCalled();
  });

  it("keeps a session the worktree's shared layout names", async () => {
    vi.mocked(layoutGetCurrent).mockImplementation(async (_workspace, key) => layout(key === "wt:feat-1" ? "late" : null));
    await expect(sharedLayoutShows("late", place)).resolves.toBe(true);
    await closeUnusedSession("late", { place, getSessions: () => ({}), close });
    expect(close).not.toHaveBeenCalled();
  });

  it("keeps a session a pane takes while the layout is read", async () => {
    let answer!: (document: SharedLayout) => void;
    vi.mocked(layoutGetCurrent).mockImplementation(() => new Promise((resolve) => {
      const previous = answer;
      answer = (document) => { previous?.(document); resolve(document); };
    }));
    let sessions = {};
    const closing = closeUnusedSession("late", { place, getSessions: () => sessions, close });
    sessions = { pane: { id: "pane", backendSessionId: "late" } };
    answer(layout(null));
    await closing;
    expect(close).not.toHaveBeenCalled();
  });

  it("closes the session when the local daemon has no shared layouts", async () => {
    vi.mocked(layoutGetCurrent).mockResolvedValue(null);
    await closeUnusedSession("late", { place, getSessions: () => ({}), close });
    expect(close).toHaveBeenCalledWith("late");
  });

  it("keeps the session while its SSH target does not answer for the layout", async () => {
    vi.mocked(layoutGetCurrent).mockRejectedValue({ code: "MACHINE_SERVICE_UNAVAILABLE", message: "" });
    await closeUnusedSession("late", { place: { ...place, workspaceId: "ssh:host:project" }, getSessions: () => ({}), close });
    expect(close).not.toHaveBeenCalled();
  });

  describe("on a paired computer", () => {
    const machineId = "machine-a";
    const hostId = remoteHostKey("https://relay.test", machineId);
    const workspaceId = "daemon:paired:project";

    function serve(answer: {
      capabilities?: string[]; shown?: string | null; owner?: string | null; revision?: number; completeness?: string;
      sessions?: { id: string; cwd: string; running?: boolean; continuity?: object }[];
    }) {
      const { capabilities = ["layoutSyncV1"], shown = null, owner = "owner-late", revision = 1, completeness = "complete", sessions = [] } = answer;
      ipc.invoke.mockImplementation(async (command: string, args: { request: { hostId: string; generation: string; operation: { kind: string } } }) => {
        if (command === "cmd_paired_session_owner") return owner;
        const { hostId: target, generation, operation } = args.request;
        const result = operation.kind === "capabilities"
          ? { kind: "capabilities", data: { ...fixtures.find((row) => row.kind === "capabilities")?.value, machineId, capabilities } }
          : operation.kind === "sessions"
          ? { kind: "sessions", data: { revision: "1", completeness, unavailableWorkspaceIds: [], sessions: sessions.map(({ id, cwd, running = true, continuity }) => ({
              target: { machineId, daemonEpoch: "7", sessionId: id }, workspaceId: "project-a", worktree: null, cwd, cols: 80, rows: 24,
              running, providerSession: null, startSequence: "0", endSequence: "0", ...(continuity ? { continuity } : {}),
            })) } }
          : { kind: "layout", data: { ...layout(shown), revision } };
        return { hostId: target, generation, result };
      });
    }

    beforeEach(() => {
      ipc.invoke.mockReset();
      remoteHostStore.setHosts([{
        hostId, machineId, generation: "7", name: machineId, address: "https://relay.test", relayOrigin: "https://relay.test",
        transport: "relay", authStatus: "paired", grantScope: "machine", online: true,
      }]);
      remoteHostStore.setState((state) => ({ ...state, nativeStatus: "ready" }));
      setEffectiveProjects([{
        workspaceId, repoRoot: "/repo", remoteWorkspaceId: "project-a", target: { kind: "pairedDaemon", hostId },
      } as unknown as RegisteredProject]);
    });
    // The host stays in the store: a desktop store never takes a removed host back at its old generation.
    afterEach(() => {
      setEffectiveProjects(null);
      resetPaneContinuitySupport();
    });

    const read = () => readSharedLayout(workspaceId, { worktreeKey: "main", worktreePath: "/repo", worktreePaths: ["/repo"] });
    const restores = ["layoutSyncV1", "terminalCreateV1", "paneContinuityV1"];
    const here = { id: "here", cwd: "/repo" };

    it("reads the terminals of a worktree without a document from the owner's list", async () => {
      serve({ capabilities: restores, revision: 0, sessions: [here, { id: "elsewhere", cwd: "/other" }] });
      expect((await read())?.tabs.map((tab) => tab.id)).toEqual(["tab:owner-here"]);
    });

    it("counts, beside a document, only a terminal that still awaits its tab", async () => {
      const awaiting = { id: "new", cwd: "/repo", continuity: { state: "none", owned: true, awaitsTabIn: "project-a" } };
      serve({ capabilities: restores, revision: 4, sessions: [here, awaiting] });
      expect((await read())?.tabs.map((tab) => tab.id)).toEqual(["tab:owner-new"]);
    });

    it("does not take an incomplete list for an empty worktree", async () => {
      serve({ capabilities: restores, revision: 0, completeness: "partial" });
      await expect(read()).rejects.toThrow("could not list all its terminals");
    });

    it("has no layout from an owner without shared layouts", async () => {
      serve({ capabilities: ["sessionsV1"] });
      await expect(read()).resolves.toBeNull();
    });

    describe("reached over SSH", () => {
      const sshWorkspace = "ssh:project";
      const listed = { capabilities: ["terminalCreateV1"], sessions: [{ id: "elsewhere", cwd: "/other" }, here] };
      function connect(answer: Parameters<typeof serve>[0], linked: boolean | "second" = true) {
        serve(answer);
        const operate = ipc.invoke.getMockImplementation()!;
        ipc.invoke.mockImplementation(async (command: string, args: { sessionId: string; descriptor: { target: { sessionId: string } } }) => {
          if (command === "cmd_paired_session_owner") return args.sessionId.replace("daemon-session:", "");
          if (command === "paired_host_list") return linked ? [{ hostId, generation: "7", ...(linked === "second" ? { sshHostId: "first", sshAliasHostIds: ["server"] } : { sshHostId: "server" }) }] : [];
          if (command === "cmd_paired_terminal_reattach") return `daemon-session:${args.descriptor.target.sessionId}`;
          if (command === "paired_host_operation") return operate(command, args);
          throw { code: "NOT_FOUND", message: command };
        });
        vi.mocked(describeTerminal).mockImplementation(async (sessionId) => ({ sessionId, incarnation: "life", cols: 80, rows: 24, running: true }));
        vi.mocked(layoutGetCurrent).mockResolvedValue(layout(null));
        setEffectiveProjects([{ workspaceId: sshWorkspace, repoRoot: "/repo", target: { kind: "ssh", hostId: "server" } }]);
      }
      const adopt = (sessions: Record<string, TerminalSession> = {}, lastBackendSessionId: string | null = null) => adoptUnshownTerminal(
        { id: "asking", workspaceId: sshWorkspace, worktree: null, worktreePath: "/repo", lastBackendSessionId },
        { worktreePaths: ["/repo"], at: { tabId: "tab", leafId: "two" }, getSessions: () => sessions, claim: () => true },
      );
      const proxy = (id: string) => `daemon-session:${id}`;
      const otherPane = (overrides: Partial<TerminalSession>) =>
        ({ other: { id: "other", workspaceId: sshWorkspace, backendSessionId: null, lifecycle: "running", ...overrides } as TerminalSession });
      const awaited = { state: "none", owned: true, awaitsTabIn: "project-a" };
      const own = { id: "own", cwd: "/repo" };
      const restored = { id: "again", cwd: "/repo", continuity: { state: "restored", owned: true, recoveredFrom: "own" } };
      const restoring = { id: "own", cwd: "/repo", running: false, continuity: { state: "restoring", owned: true } };
      const elsewhere = { ...layout(proxy("here")), tabs: layout(proxy("here")).tabs.map((tab) => ({ ...tab, id: "another-tab" })) };
      type Row = NonNullable<Parameters<typeof serve>[0]["sessions"]>[number];
      type Cell = {
        last?: string; rows: Row[]; document?: SharedLayout; workspaceDocument?: SharedLayout; lookupFails?: boolean;
        /** What the owner lists after it was asked to start its terminal again, and how it refused. */
        restore?: { rows: Row[]; error?: string; survivor?: string }; olderOwner?: boolean; says?: string;
        sessions?: Record<string, TerminalSession>; partial?: boolean; noFerryx?: boolean; then: string;
      };
      const shell = "start a shell";
      const wait = "TERMINAL_STILL_STARTING";
      const unknown = "WORKTREE_PANES_UNKNOWN";
      const held = "TERMINAL_HELD";
      const interrupted = { ...restoring, continuity: { state: "interrupted", owned: true } };
      const failed = { ...restoring, continuity: { state: "failed", owned: true, reason: "spawnFailed" } };

      const lost = { ...here, continuity: { ...awaited, unclaimed: true } };

      it.each<[string, Cell]>([
        ["its own terminal runs", { last: "own", rows: [lost, own], then: "own" }],
        ["its own terminal runs and the document shows it here", { last: "own", rows: [own], document: layout(proxy("own")), then: "own" }],
        ["its own terminal was never named", { last: "own", rows: [{ ...own, continuity: awaited }], then: "own" }],
        ["its own terminal works in another folder", { last: "own", rows: [{ ...own, cwd: "/other" }], then: "own" }],
        ["its own terminal was restored under a new id", { last: "own", rows: [restored], then: "again" }],
        ["its own terminal runs in an incomplete list", { last: "own", rows: [own], partial: true, then: "own" }],
        ["its own terminal is being restored", { last: "own", rows: [restoring, lost], then: wait }],
        ["its own terminal is shown by another pane", { last: "own", rows: [own], sessions: otherPane({ backendSessionId: proxy("own") }), then: shell }],
        ["its own terminal ended", { last: "own", rows: [{ ...own, running: false }], then: shell }],
        ["its own terminal is gone", { last: "own", rows: [], then: shell }],
        ["its own terminal ended and another one is lost", { last: "own", rows: [lost], then: "here" }],
        ["its own terminal is missing from an incomplete list", { last: "own", rows: [lost], partial: true, then: unknown }],
        ["its own terminal was on a server without Ferryx", { last: "own", rows: [own], noFerryx: true, then: shell }],
        ["the document shows a terminal in its place", { rows: [lost, own], document: layout(proxy("own")), then: "own" }],
        ["the document of the worktree names it elsewhere", { rows: [lost], document: elsewhere, then: shell }],
        ["the document of the workspace names it elsewhere", { rows: [lost], workspaceDocument: elsewhere, then: shell }],
        ["the document names it while it had no process", {
          rows: [lost], document: { ...elsewhere, tabs: layout(`ssh-pending:${hostId.length}:${hostId}here`).tabs.map((tab) => ({ ...tab, id: "another-tab" })) }, then: shell,
        }],
        ["a desktop named it in another project", { rows: [here], then: shell }],
        ["its owner starts its interrupted terminal again", { last: "own", rows: [interrupted, lost], restore: { rows: [restored, lost] }, then: "again" }],
        ["its owner starts its failed terminal again", { last: "own", rows: [failed], restore: { rows: [restored] }, then: "again" }],
        ["the document shows its failed terminal under a newer id", {
          last: "own", rows: [{ ...failed, id: "second", continuity: { ...failed.continuity, recoveredFrom: "first" } }],
          document: layout(`ssh-pending:${hostId.length}:${hostId}second`),
          restore: { rows: [{ ...restored, continuity: { ...restored.continuity, recoveredFrom: "second" } }] }, then: "again",
        }],
        ["the answer to the restore is lost but it worked", { last: "own", rows: [failed], restore: { rows: [restored], error: "TIMEOUT" }, then: "again" }],
        ["its owner is still starting it", { last: "own", rows: [failed], restore: { rows: [restoring] }, then: wait }],
        ["its owner cannot start it", {
          last: "own", rows: [failed, lost], restore: { rows: [failed, lost], error: "PANE_NOT_RESTORABLE" }, then: held, says: "could not be started again",
        }],
        ["its agent outlived it", {
          last: "own", rows: [failed], restore: { rows: [failed], error: "PANE_NOT_RESTORABLE", survivor: "claude" }, then: held, says: "An agent (claude, pid 42)",
        }],
        ["its owner is too old to start it", { last: "own", rows: [failed], olderOwner: true, then: held, says: "too old" }],
        ["its owner dropped it after all", { last: "own", rows: [failed], restore: { rows: [], error: "PANE_NOT_RESTORABLE" }, then: shell }],
        ["its own terminal cannot be looked up", { last: "own", rows: [own], lookupFails: true, then: unknown }],
        ["another pane here shows it", { rows: [lost], sessions: otherPane({ backendSessionId: proxy("here") }), then: shell }],
        ["another pane here had it last", { rows: [lost], sessions: otherPane({ lastBackendSessionId: proxy("here") }), then: shell }],
        ["its desktop may still name it", { rows: [{ ...here, continuity: awaited }], then: wait }],
        ["its desktop never named it", { rows: [{ ...here, continuity: { ...awaited, unclaimed: true } }], then: "here" }],
        ["a lost one runs beside one just opened", { rows: [{ ...own, continuity: awaited }, lost], then: "here" }],
        ["nobody shows it", { rows: [lost], then: "here" }],
        ["a supervisor runs it", { rows: [{ ...here, continuity: { state: "none", owned: true, background: true } }], then: shell }],
        ["nothing runs", { rows: [], then: shell }],
        ["the list is incomplete", { rows: [lost], partial: true, then: unknown }],
        ["the server has no Ferryx", { rows: [lost], noFerryx: true, then: shell }],
      ])("Retry when %s", async (_name, cell) => {
        const rows = [...cell.rows];
        connect({
          capabilities: ["terminalCreateV1", ...(cell.olderOwner ? [] : ["paneContinuityV1"])],
          sessions: rows, completeness: cell.partial ? "partial" : "complete",
        }, !cell.noFerryx);
        const list = ipc.invoke.getMockImplementation()!;
        const asked: string[] = [];
        ipc.invoke.mockImplementation(async (command: string, args: { request: { operation: { kind: string; sessionId: string } } }) => {
          if (command !== "paired_host_operation" || args.request.operation.kind !== "restorePane") return list(command, args);
          asked.push(args.request.operation.sessionId);
          rows.splice(0, rows.length, ...cell.restore!.rows);
          const { error, survivor } = cell.restore!;
          if (error) throw { machineError: { code: error, message: "refused", requestId: "00000000-0000-4000-8000-000000000001",
            retryable: false, details: survivor ? { survivorPid: 42, survivorCommand: survivor } : {} } };
          return { hostId, generation: "7", result: { kind: "restorePane", data: null } };
        });
        if (cell.lookupFails) {
          const answer = ipc.invoke.getMockImplementation()!;
          ipc.invoke.mockImplementation(async (command: string, args: unknown) => {
            if (command === "cmd_paired_session_owner") throw { code: "SESSION_NOT_FOUND", message: "", details: { reason: "pairedLookupFailed" } };
            return answer(command, args);
          });
        }
        // Another desktop publishes while this one asks: only what is read after the list counts.
        vi.mocked(layoutGetCurrent).mockImplementation(async (_workspaceId, worktreeKey) => {
          const hasListed = ipc.invoke.mock.calls.some(([, args]) => args?.request?.operation?.kind === "sessions");
          const document = worktreeKey ? cell.document : cell.workspaceDocument;
          return (hasListed && document) || layout(null);
        });
        let said = "";
        const outcome = await adopt(cell.sessions, cell.last ? proxy(cell.last) : null)
          .then((taken) => taken?.sessionId ?? shell, (error: { code: string; message: string }) => { said = error.message; return error.code; });
        const isTaken = ![shell, wait, unknown, held].includes(cell.then);
        expect(said).toContain(cell.says ?? "");
        expect(asked).toEqual(cell.restore ? [cell.rows[0].id] : []);
        expect(outcome).toBe(isTaken ? proxy(cell.then) : cell.then);
        // Only the terminal taken becomes one of the project's.
        const linked = ipc.invoke.mock.calls.filter(([command, args]) => command === "cmd_paired_terminal_reattach" && args.workspaceId);
        expect(linked.map(([, args]) => [args.descriptor.target.sessionId, args.workspaceId]))
          .toEqual(isTaken ? [[cell.then, sshWorkspace]] : []);
      });

      it.each<[string, Row[], Record<string, TerminalSession>, boolean]>([
        ["interrupted", [interrupted], {}, true],
        ["failed", [failed], {}, true],
        ["failed under a newer id", [{ ...failed, id: "second", continuity: { ...failed.continuity, recoveredFrom: "own" } }], {}, true],
        ["running", [own], {}, false],
        ["being restored", [restoring], {}, false],
        ["restored", [restored], {}, false],
        ["gone", [{ ...failed, id: "someone-else" }], {}, false],
        ["failed but shown by another pane", [failed], otherPane({ backendSessionId: proxy("own") }), false],
      ])("closes the last terminal of a restarted pane only while its owner holds it stopped: %s", async (_state, sessions, panes, isClosed) => {
        connect({ ...listed, sessions });
        await closeHeldTerminal({ id: "asking", workspaceId: sshWorkspace, worktree: null, lastBackendSessionId: proxy("own") }, () => panes, close);
        expect(close.mock.calls).toEqual(isClosed ? [[proxy("own")]] : []);
      });

      it("installs a proxy for the chosen terminal only, and for none when no row qualifies", async () => {
        const reattached = () => ipc.invoke.mock.calls.filter(([command]) => command === "cmd_paired_terminal_reattach")
          .map(([, args]) => [args.descriptor.target.sessionId, args.workspaceId]);
        const inUse = { id: "shown", cwd: "/repo", continuity: awaited };
        const young = { id: "young", cwd: "/repo", continuity: awaited };
        connect({ ...listed, sessions: [inUse, young, lost, { ...lost, id: "also-lost" }] });
        await expect(adopt(otherPane({ backendSessionId: proxy("shown") }))).resolves.toMatchObject({ sessionId: proxy("here") });
        expect(reattached()).toEqual([["here", sshWorkspace]]);

        ipc.invoke.mockClear();
        connect({ ...listed, sessions: [inUse, young] });
        await expect(adopt(otherPane({ backendSessionId: proxy("shown") }))).rejects.toMatchObject({ code: "TERMINAL_STILL_STARTING" });
        expect(reattached()).toEqual([]);
      });

      it("reattaches the running terminal for the second saved SSH host of a machine", async () => {
        connect({ ...listed, sessions: [lost] }, "second");
        await expect(adopt()).resolves.toMatchObject({ sessionId: "daemon-session:here" });
      });

      it("describes the terminal it attaches to", async () => {
        connect({ ...listed, sessions: [lost] });
        await expect(adopt()).resolves.toMatchObject({ sessionId: "daemon-session:here", daemonEpoch: "7", session: { cwd: "/repo", running: true, incarnation: "life" } });
      });

      it("does not take a silent machine or an incomplete list for an empty worktree", async () => {
        connect({ ...listed, sessions: [], completeness: "partial" });
        await expect(adopt()).rejects.toMatchObject({ code: "WORKTREE_PANES_UNKNOWN" });
        connect(listed);
        vi.mocked(layoutGetCurrent).mockRejectedValue({ code: "MACHINE_SERVICE_UNAVAILABLE", message: "" });
        await expect(adopt()).rejects.toMatchObject({ code: "WORKTREE_PANES_UNKNOWN" });
        connect(listed);
        vi.mocked(layoutGetCurrent).mockImplementation(async (_workspaceId, worktreeKey) => {
          if (worktreeKey) return layout(null);
          throw { code: "TIMEOUT", message: "" };
        });
        await expect(adopt()).rejects.toMatchObject({ code: "WORKTREE_PANES_UNKNOWN" });
        expect(ipc.invoke).not.toHaveBeenCalledWith("cmd_paired_terminal_reattach", expect.anything());
      });
    });

    const settle = () => closeUnusedSession("proxy-late", { place: { ...place, workspaceId }, getSessions: () => ({}), close });

    it("keeps a session the owner's layout names by the owner's own id", async () => {
      serve({ shown: "owner-late" });
      await settle();
      expect(close).not.toHaveBeenCalled();
      expect(layoutGetCurrent).not.toHaveBeenCalled();
    });

    it("closes a session the owner's layout does not name", async () => {
      serve({ shown: "owner-other" });
      await settle();
      expect(close).toHaveBeenCalledWith("proxy-late");
    });

    it("closes the session when the owner has no shared layouts", async () => {
      serve({ capabilities: ["sessionsV1"] });
      await settle();
      expect(close).toHaveBeenCalledWith("proxy-late");
    });

    it("keeps the session while the owner's id for it is not known", async () => {
      serve({ owner: null });
      await settle();
      expect(close).not.toHaveBeenCalled();
    });
  });
});
