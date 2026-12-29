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
import { adoptUnshownTerminal, askSshMachineAgain, closeUnusedSession, readSharedLayout, sharedLayoutShows } from "./unusedSession";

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
      sessions?: { id: string; cwd: string; continuity?: object }[];
    }) {
      const { capabilities = ["layoutSyncV1"], shown = null, owner = "owner-late", revision = 1, completeness = "complete", sessions = [] } = answer;
      ipc.invoke.mockImplementation(async (command: string, args: { request: { hostId: string; generation: string; operation: { kind: string } } }) => {
        if (command === "cmd_paired_session_owner") return owner;
        const { hostId: target, generation, operation } = args.request;
        const result = operation.kind === "capabilities"
          ? { kind: "capabilities", data: { ...fixtures.find((row) => row.kind === "capabilities")?.value, machineId, capabilities } }
          : operation.kind === "sessions"
          ? { kind: "sessions", data: { revision: "1", completeness, unavailableWorkspaceIds: [], sessions: sessions.map(({ id, cwd, continuity }) => ({
              target: { machineId, daemonEpoch: "7", sessionId: id }, workspaceId: "project-a", worktree: null, cwd, cols: 80, rows: 24,
              running: true, providerSession: null, startSequence: "0", endSequence: "0", ...(continuity ? { continuity } : {}),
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
      function connect(answer: Parameters<typeof serve>[0], linked = true) {
        serve(answer);
        const operate = ipc.invoke.getMockImplementation()!;
        ipc.invoke.mockImplementation(async (command: string, args: { descriptor: { target: { sessionId: string } } }) => {
          if (command === "paired_host_list") return linked ? [{ hostId, generation: "7", sshHostId: "server" }] : [];
          if (command === "cmd_paired_terminal_reattach") return `daemon-session:${args.descriptor.target.sessionId}`;
          if (command === "paired_host_operation") return operate(command, args);
          throw { code: "NOT_FOUND", message: command };
        });
        vi.mocked(describeTerminal).mockImplementation(async (sessionId) => ({ sessionId, incarnation: "life", cols: 80, rows: 24, running: true }));
        vi.mocked(layoutGetCurrent).mockResolvedValue(layout(null));
        setEffectiveProjects([{ workspaceId: sshWorkspace, repoRoot: "/repo", target: { kind: "ssh", hostId: "server" } }]);
      }
      const adopt = (shown: Record<string, TerminalSession> = {}, tabId?: string) => adoptUnshownTerminal(
        { workspaceId: sshWorkspace, worktree: null, worktreePath: "/repo" },
        { worktreePaths: ["/repo"], tabId, getSessions: () => shown, claim: () => true },
      );
      /** The documents as another desktop left them when the terminals had been listed. */
      function publishAfterListing(documents: { worktree?: string; workspace?: string }) {
        vi.mocked(layoutGetCurrent).mockImplementation(async (_workspaceId, worktreeKey) => {
          const hasListed = ipc.invoke.mock.calls.some(([, args]) => args?.request?.operation?.kind === "sessions");
          return layout((hasListed && (worktreeKey ? documents.worktree : documents.workspace)) || null);
        });
      }

      it("attaches to a terminal of the worktree that no pane shows", async () => {
        connect(listed);
        await expect(adopt()).resolves.toMatchObject({ sessionId: "daemon-session:here", daemonEpoch: "7", session: { cwd: "/repo", running: true, incarnation: "life" } });
        expect(ipc.invoke).toHaveBeenCalledWith("cmd_paired_terminal_reattach", expect.objectContaining({ workspaceId: sshWorkspace }));
      });

      it.each([
        ["worktree", "daemon-session:here"],
        ["workspace", "daemon-session:here"],
        ["worktree", `ssh-pending:${hostId.length}:${hostId}here`],
      ])("leaves a terminal to the tab another desktop just gave it in the %s document (%s)", async (document, pane) => {
        connect(listed);
        publishAfterListing({ [document]: pane });
        await expect(adopt({}, "mine")).resolves.toBeNull();
      });

      it("leaves a terminal alone that waits for its desktop to give it a tab", async () => {
        connect({ ...listed, sessions: [{ ...here, continuity: { state: "none", owned: true, awaitsTabIn: "project-a" } }] });
        await expect(adopt()).resolves.toBeNull();
        expect(ipc.invoke).not.toHaveBeenCalledWith("cmd_paired_terminal_reattach", expect.anything());
      });

      it("opens nothing when the document shows a running terminal in the pane's own tab", async () => {
        connect({ ...listed, sessions: [{ id: "unshown", cwd: "/repo" }, here] });
        publishAfterListing({ worktree: "daemon-session:here" });
        await expect(adopt({}, "tab")).rejects.toMatchObject({
          code: "TERMINAL_OPENS_FROM_LAYOUT", message: expect.stringContaining("already running on the server"),
        });
      });

      it("leaves a terminal alone that a pane shows", async () => {
        connect(listed);
        const shown = { id: "other", workspaceId: sshWorkspace, backendSessionId: "daemon-session:here", lifecycle: "running" } as TerminalSession;
        await expect(adopt({ other: shown })).resolves.toBeNull();
      });

      it("finds nothing to attach to on a server without Ferryx", async () => {
        connect(listed, false);
        await expect(adopt()).resolves.toBeNull();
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
