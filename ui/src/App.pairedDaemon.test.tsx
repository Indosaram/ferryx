import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { RegisteredProject } from "./lib/tauri";
import type { RegisteredRemoteProject } from "./lib/remoteProject";
import { resetAttentionStoreForTests, setAttentionSnapshotForTests } from "./lib/attentionStore";
import { EMPTY_ATTENTION_SNAPSHOT, type AttentionItem } from "./lib/attentionTypes";

const deletion = vi.hoisted(() => ({
  createPairedWorktreeActions: vi.fn(), previewDelete: vi.fn(), deleteSafe: vi.fn(),
  previewWorktreeDelete: vi.fn(), deleteWorktree: vi.fn(), deleteWorktreeDestructive: vi.fn(),
}));
vi.mock("./lib/pairedWorktreeActions", async (importOriginal) => ({
  ...await importOriginal<typeof import("./lib/pairedWorktreeActions")>(),
  createPairedWorktreeActions: deletion.createPairedWorktreeActions,
}));
vi.mock("./components/Sidebar", () => ({ Sidebar: ({ onDeleteWorktree, onSelectWorktree }: {
  onDeleteWorktree: (row: import("./lib/types").Worktree) => void;
  onSelectWorktree?: (row: import("./lib/types").Worktree) => void;
}) => <div>
  <button onClick={() => onDeleteWorktree(pairedWorktree)}>Delete paired fixture</button>
  {onSelectWorktree ? <button onClick={() => onSelectWorktree(pairedWorktree)}>Select paired worktree</button> : null}
  {onSelectWorktree ? <button onClick={() => onSelectWorktree(secondPairedWorktree)}>Select second paired worktree</button> : null}
</div> }));

const inventory = vi.hoisted(() => ({ refresh: vi.fn().mockResolvedValue(undefined) }));
vi.mock("./lib/pairedHostInventory", async (importOriginal) => ({
  ...await importOriginal<typeof import("./lib/pairedHostInventory")>(),
  pairedHostInventory: inventory,
}));

const native = vi.hoisted(() => ({
  registerProject: vi.fn(), registerRemoteProject: vi.fn(), listWorktrees: vi.fn(),
  spawnTerminalDetailed: vi.fn(), spawnTerminal: vi.fn(), watchDagProject: vi.fn(),
  loadSession: vi.fn(), saveSession: vi.fn(), isTauriRuntime: vi.fn(),
  remoteSelection: null as null | ((payload: import("./lib/tauri").RemoteSelectionRequestedPayload) => void),
  closeGuard: null as null | (() => Promise<void>),
  newTab: null as null | (() => void),
  split: null as null | (() => void),
  palette: null as null | (() => void),
}));
vi.mock("./lib/tauri", async (importOriginal) => ({
  ...await importOriginal<typeof import("./lib/tauri")>(),
  ...native,
  previewWorktreeDelete: deletion.previewWorktreeDelete,
  deleteWorktree: deletion.deleteWorktree,
  deleteWorktreeDestructive: deletion.deleteWorktreeDestructive,
  getInitialProject: async () => ({ workspaceId: "local", repoRoot: "/local", gitRoot: null }),
  detectAgents: async () => [],
  listTerminalSessions: async () => [],
  listTerminalInventory: async () => [],
  layoutGetCurrent: async () => null,
  spawnTerminalSplitOperation: async (request: import("./lib/types").SplitOperationRequest): Promise<import("./lib/types").SplitOperationResponse> => {
    await Promise.resolve();
    if (request.action === "prepare") return { action: "prepare", prepared: {
      identity: { requestId: request.requestId, originEpoch: "epoch", expiresAtUnixMs: Date.now() + 60_000 },
      workspaceId: request.request.workspaceId, worktree: request.request.worktree,
      cwd: request.request.cwd ?? "/local", shell: request.request.shell ?? null, cols: 80, rows: 24,
    } };
    return { action: request.action, operation: request.action === "cancel"
      ? { state: "cancelled" } : { state: "absent", canCreate: true } };
  },
  attachTerminal: async (request: string | import("./lib/tauri").AttachTerminalRequest) => {
    const sessionId = typeof request === "string" ? request : request.sessionId;
    const { getDurableNativeBinding, emitNativeTerminalPresentation } = await import("./lib/nativeTerminalLifecycle");
    const attachTuple = getDurableNativeBinding(sessionId)!;
    const saved = native.saveSession.mock.calls.at(-1)?.[0] as import("./lib/types").PersistedWorkspaceSession;
    const persisted = Object.values(saved.workspaces).flatMap(workspace => Object.values(workspace.terminalSessions))
      .find(owner => owner.localSessionId === attachTuple.frontendSessionId);
    expect(persisted?.spawnIntent?.attachTuple).toEqual(attachTuple);
    emitNativeTerminalPresentation(attachTuple);
    return { sessionId, daemonEpoch: "epoch", historyStartSequence: null, historyEndSequence: null,
      history: "", gap: null, attachTuple };
  },
  ensureTerminalEvents: async () => undefined,
  onWorktreeChanged: async () => () => undefined,
  onTerminalLifecycle: async () => () => undefined,
  onTerminalOutput: async () => () => undefined,
  onNewTerminalTabMenu: async (handler: () => void) => { native.newTab = handler; return () => { native.newTab = null; }; },
  onNewWindowMenu: async () => () => undefined,
  onSplitRightMenu: async (handler: () => void) => { native.split = handler; return () => { native.split = null; }; },
  onCommandPaletteMenu: async (handler: () => void) => { native.palette = handler; return () => { native.palette = null; }; },
  onCloseTabMenu: async () => () => undefined,
  onSelectWorktreeMenu: async () => () => undefined,
  onRemoteSelectionRequested: async (handler: (payload: import("./lib/tauri").RemoteSelectionRequestedPayload) => void) => {
    native.remoteSelection = handler;
    return () => { native.remoteSelection = null; };
  },
  listenDagRunUpdated: async () => () => undefined,
  publishFocusedTerminal: async () => undefined,
  observeAttention: async () => undefined,
  dispatchAttentionAction: async () => undefined,
  getAttentionSnapshot: async () => ({
    revision: 0,
    items: [],
    stage: [],
    center: [],
    counts: { dockBadge: 0, trayCount: 0, inboxStage: 0, inboxCenter: 0, supervisorNeedsYou: 0, worktreesBadge: 0, mailBadge: 0 },
    chattyPrompt: null,
    mutedSessions: [],
  }),
  onAttentionSnapshotUpdated: async () => () => undefined,
  onAttentionNavigate: async () => () => undefined,
  markAttentionNavigationReady: async () => undefined,
  onNotificationSettingsChanged: async () => () => undefined,
  getNotificationSettings: async () => ({}),
  setNotificationSettings: async (s: unknown) => s,
}));
// No case here has terminals of another desktop; no paired machine answers for its shared layout.
vi.mock("./lib/unusedSession", async (importOriginal) => ({
  ...await importOriginal<typeof import("./lib/unusedSession")>(),
  readSharedLayout: async () => null,
}));
vi.mock("./lib/remoteDirectories", () => ({
  listRemoteDirectories: vi.fn(async (_host: string, path: string | null) => ({
    path: path ?? "/srv/repo",
    parentPath: null,
    homePath: "/home/ubuntu",
    entries: [],
    truncated: false,
  })),
}));
vi.mock("./lib/remoteProject", async (importOriginal) => ({
  ...await importOriginal<typeof import("./lib/remoteProject")>(),
  registerRemoteProject: native.registerRemoteProject,
}));
vi.mock("./lib/sshHosts", async (importOriginal) => ({ ...await importOriginal<typeof import("./lib/sshHosts")>(), useSshHosts: () => ({
  hosts: hosts.current, loading: false, error: null, refresh: async () => hosts.current,
}) }));
const hosts = vi.hoisted(() => ({ current: [] as Array<{ id: string; label: string; hostname: string }> }));
vi.mock("./lib/terminalEvents", async (importOriginal) => ({ ...await importOriginal<typeof import("./lib/terminalEvents")>(), ensureTerminalEvents: async () => undefined }));
vi.mock("./lib/updater", () => ({ subscribeUpdateStatus: () => () => undefined, startUpdatePolling: () => undefined, registerWindowCloseGuard: (guard: () => Promise<void>) => { native.closeGuard = guard; return () => { native.closeGuard = null; }; } }));
vi.mock("@tauri-apps/api/event", () => ({ listen: async () => () => undefined }));
vi.mock("@tauri-apps/api/window", () => ({ getCurrentWindow: () => ({ isFocused: async () => true, onFocusChanged: async () => () => undefined }) }));
vi.mock("./lib/updateToast", () => ({ initUpdateToasts: () => () => undefined }));
vi.mock("./components/SettingsDialog", () => ({ SettingsDialog: ({ initialSection }: { initialSection?: string }) => <div data-testid="settings-section">{initialSection}</div> }));
const toastMocks = vi.hoisted(() => ({ warning: vi.fn(), info: vi.fn() }));
vi.mock("./components/ui/sonner", async (importOriginal) => {
  const actual = await importOriginal<typeof import("./components/ui/sonner")>();
  return { ...actual, toast: Object.assign(actual.toast, { warning: toastMocks.warning, info: toastMocks.info }) };
});
// "View another machine" mode replaces the split view with that machine's own view.
vi.mock("./remote/RemoteApp", async (importOriginal) => ({
  ...await importOriginal<typeof import("./remote/RemoteApp")>(),
  RemoteHostConnection: () => <div data-testid="remote-host-view" />,
}));
// The props App last handed the split view, so tests can drive its chat callbacks directly.
// The feature tip's action, as its "Use Chat UI" button would run it.
const tips = vi.hoisted(() => ({ run: null as null | ((action: import("./lib/featureTips").FeatureTipAction) => void) }));
vi.mock("./state/useTipAndStarNag", async (importOriginal) => {
  const actual = await importOriginal<typeof import("./state/useTipAndStarNag")>();
  return { ...actual, useTipAndStarNag: (args: Parameters<typeof actual.useTipAndStarNag>[0]) => {
    const state = actual.useTipAndStarNag(args);
    tips.run = state.runTipAction;
    return state;
  } };
});
const split = vi.hoisted(() => ({ props: null as null | {
  layout: import("./lib/types").LayoutState;
  sessions: Record<string, import("./lib/types").TerminalSession>;
  onNewChat?: (agent: { name: string; command: string; args: string }) => Promise<void>;
  onSetPaneView?: (tabId: string, leafId: string, view: "terminal" | "chat") => void;
  onSplitPane?: (tabId: string, leafId: string, direction: "horizontal" | "vertical", options?: { startup?: import("./lib/tauri").SpawnTerminalRequest["startup"]; agentType?: string }) => void;
  onOpenNewShell?: (sessionId: string) => Promise<void>;
  chatViewAvailable?: boolean;
  chatRemoteProject?: boolean;
  remoteHostLabel?: string;
} }));
vi.mock("./components/TerminalSplitView", () => ({ TerminalSplitView: (props: NonNullable<typeof split.props> & {
  onAddTab: () => void;
  onSplitPane: (tabId: string, leafId: string, direction: "horizontal") => void;
}) => {
  split.props = props;
  const { onAddTab, onSplitPane, layout } = props;
  return <div>
  <output data-testid="active-tab">{layout.activeTabId}</output>
  <button onClick={() => onAddTab()}>New remote tab</button>
  <button onClick={() => {
    const tab = layout.tabs[0];
    const leaf = layout.layoutsByTabId![tab.id].activeLeafId!;
    onSplitPane(tab.id, leaf, "horizontal");
  }}>Split remote pane</button>
</div>;
} }));

import { App } from "./App";
import { ACTIVE_PROJECT_STORAGE_KEY, PROJECTS_STORAGE_KEY } from "./lib/storageKeys";
import { getWorkspaceRestoreStatus, resetWorkspaceRestore } from "./state/workspaceRestore";
import { isMacShortcutPlatform } from "./lib/shortcuts";
import { chatBindingNotice, chatBindingOf } from "./lib/sessionLifecycle";

const remote: RegisteredProject = { workspaceId: "ssh:remote", repoRoot: "/srv/repo", gitRoot: "/srv/repo", target: { kind: "ssh", hostId: "build" } };
const registered: RegisteredRemoteProject = { workspaceId: remote.workspaceId, repoRoot: remote.repoRoot, gitRoot: remote.gitRoot!, hostId: "build", hostLabel: "Build machine" };
function seed(projects: RegisteredProject[], active = projects[0]?.workspaceId) {
  localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify(projects));
  if (active) localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, active);
}
async function mount() { await act(async () => { render(<App />); }); }
// 7e8fdfb7 uses detailed spawn for new tabs as well as split panes.
beforeEach(() => {
  localStorage.clear(); resetWorkspaceRestore(); vi.clearAllMocks(); hosts.current = [];
  native.isTauriRuntime.mockReturnValue(false);
  native.registerProject.mockImplementation(async (request: { workspaceId: string; repoPath: string }) => ({ workspaceId: request.workspaceId, repoRoot: request.repoPath, gitRoot: null }));
  native.registerRemoteProject.mockResolvedValue(registered);
  native.listWorktrees.mockResolvedValue([]);
  native.loadSession.mockResolvedValue(null); native.saveSession.mockResolvedValue(undefined);
  native.watchDagProject.mockImplementation(async (projectPath: string) => ({ projectPath, runs: [] }));
  native.spawnTerminal.mockResolvedValue("backend-new");
  native.spawnTerminalDetailed.mockImplementation(async (request: { cwd?: string }) => {
    const sessionId = `backend-${native.spawnTerminalDetailed.mock.calls.length}`;
    return { sessionId, daemonEpoch: "epoch", session: { sessionId, incarnation: `life:${sessionId}`,
      cwd: request.cwd ?? remote.repoRoot, cols: 80, rows: 24, running: true } };
  });
});
afterEach(() => { cleanup(); remoteHostStore.reset(); split.props = null; });


import { remoteHostStore } from "./state/remoteHostStore";
const paired: RegisteredProject = { workspaceId: `daemon:${"a".repeat(64)}`, repoRoot: "/srv/repo", gitRoot: null,
  target: { kind: "pairedDaemon", hostId: "host-a" }, remoteWorkspaceId: "remote-project" };

const pairedWorktree: import("./lib/types").Worktree = {
  workspaceId: paired.workspaceId, path: "/srv/repo/feature", head: "abc123",
  branch: "refs/heads/orca/remote-project/feature", bare: false, detached: false, locked: null, prunable: null,
};
const secondPairedWorktree: import("./lib/types").Worktree = {
  ...pairedWorktree, path: "/srv/repo/second", head: "def456", branch: "refs/heads/orca/remote-project/second",
};

describe("App paired desktop shell", () => {
  it("routes deletion of an inactive paired project's worktree through its owning project", async () => {
    seed([{ workspaceId: "local", repoRoot: "/local", gitRoot: null }, paired], "local");
    deletion.previewDelete.mockResolvedValue({ branch: "orca/remote-project/feature", head: "abc123", upstream: null, merged: true, ahead: null, behind: null });
    deletion.deleteSafe.mockResolvedValue(undefined);
    deletion.createPairedWorktreeActions.mockReturnValue({ previewDelete: deletion.previewDelete, deleteSafe: deletion.deleteSafe, deleteDestructive: vi.fn() });
    await mount();
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: "Delete paired fixture" })); });
    // On the broken App call site this renders PAIRED_OWNER_REQUIRED instead.
    expect(deletion.createPairedWorktreeActions).toHaveBeenCalledWith(paired);
    expect(deletion.previewDelete).toHaveBeenCalledWith(pairedWorktree);
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: "Delete remote worktree" })); });
    expect(deletion.deleteSafe).toHaveBeenCalledWith(pairedWorktree);
    expect(screen.queryByRole("dialog", { name: "Delete worktree" })).not.toBeInTheDocument();
    expect(deletion.previewWorktreeDelete).not.toHaveBeenCalled();
    expect(deletion.deleteWorktree).not.toHaveBeenCalled();
    expect(deletion.deleteWorktreeDestructive).not.toHaveBeenCalled();
  });

  it("preserves paired ownership and reports disabled native support via toast without local registration", async () => {
    seed([paired]);
    await mount();
    expect(native.registerProject).not.toHaveBeenCalled();
    expect(native.registerRemoteProject).not.toHaveBeenCalled();
    expect(screen.getByRole("main")).toBeInTheDocument();
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
    // The paired machines are still being read: no warning may flash at the start.
    expect(remoteHostStore.getState().nativeStatus).toBeUndefined();
    expect(toastMocks.warning).not.toHaveBeenCalled();
    await act(async () => {
      remoteHostStore.setState((state) => ({ ...state, nativeStatus: "unavailable", machineFeaturesEnabled: false }));
    });
    // Mere loss of contact with the background service must not warn that paired terminals are off.
    expect(toastMocks.warning).not.toHaveBeenCalled();
    await act(async () => {
      remoteHostStore.setState((state) => ({ ...state, nativeStatus: "ready", machineFeaturesEnabled: false }));
    });
    expect(toastMocks.warning).toHaveBeenCalledWith(
      "Terminals on paired computers are turned off.",
      expect.objectContaining({ id: "paired-terminals-unavailable", duration: Infinity }),
    );
    expect(JSON.parse(localStorage.getItem(PROJECTS_STORAGE_KEY)!)[0]).toMatchObject(paired);
    await act(async () => {
      fireEvent.keyDown(window, { key: "t", code: "KeyT", metaKey: isMacShortcutPlatform(), ctrlKey: !isMacShortcutPlatform() });
      native.newTab!();
      native.split!();
    });
    expect(native.spawnTerminal).not.toHaveBeenCalled();
    expect(native.spawnTerminalDetailed).not.toHaveBeenCalled();
    expect(native.spawnTerminal).not.toHaveBeenCalled();
    expect(native.spawnTerminalDetailed).not.toHaveBeenCalled();
  });

  it("refreshes unavailable paired inventory when selecting its worktree from another project without refocusing the window", async () => {
    seed([{ workspaceId: "local", repoRoot: "/local", gitRoot: null }, paired], "local");
    await mount();
    remoteHostStore.setState((state) => ({ ...state, nativeStatus: "unavailable", machineFeaturesEnabled: false }));
    expect(inventory.refresh).not.toHaveBeenCalled();
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: "Select paired worktree" })); });
    expect(inventory.refresh).toHaveBeenCalledTimes(1);
    expect(native.spawnTerminal).not.toHaveBeenCalled();
    expect(native.spawnTerminalDetailed).not.toHaveBeenCalled();
  });

  it("refreshes unavailable inventory when selecting a different worktree in the active paired project", async () => {
    seed([paired], paired.workspaceId);
    await mount();
    remoteHostStore.setState((state) => ({ ...state, nativeStatus: "unavailable", machineFeaturesEnabled: false }));
    expect(inventory.refresh).not.toHaveBeenCalled();
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: "Select second paired worktree" })); });
    expect(inventory.refresh).toHaveBeenCalledTimes(1);
    expect(native.spawnTerminal).not.toHaveBeenCalled();
    expect(native.spawnTerminalDetailed).not.toHaveBeenCalled();
    await act(async () => {
      remoteHostStore.setState((state) => ({ ...state, nativeStatus: "ready", machineFeaturesEnabled: true }));
    });
    expect(native.spawnTerminalDetailed).toHaveBeenCalledWith(expect.objectContaining({
      workspaceId: paired.workspaceId, cwd: secondPairedWorktree.path,
      worktree: { wsId: "remote-project", slug: "second" },
    }));
  });

  it("saves a new terminal as soon as it has its session", async () => {
    seed([{ workspaceId: "local", repoRoot: "/local", gitRoot: null }]);
    native.listWorktrees.mockResolvedValue([{
      path: "/local", head: "abc123", branch: "refs/heads/main", bare: false, detached: false, locked: null, prunable: null,
    }]);
    await mount();
    await waitFor(() => expect(getWorkspaceRestoreStatus("local")).toBe("restored"));
    vi.useFakeTimers();
    try {
      native.saveSession.mockClear();
      await act(async () => { fireEvent.click(screen.getByRole("button", { name: "New Terminal" })); });
      // Effects run between the two; together they take less than the wait that groups other changes into one save.
      await act(async () => { await vi.advanceTimersByTimeAsync(100); });
      await act(async () => { await vi.advanceTimersByTimeAsync(100); });
      expect(native.spawnTerminalDetailed).toHaveBeenCalledTimes(1);
      const saved = native.saveSession.mock.lastCall?.[0] as import("./lib/types").PersistedWorkspaceSession | undefined;
      expect(Object.values(saved?.workspaces.local?.terminalSessions ?? {}).map((session) => session.backendSessionId)).toEqual(["backend-1"]);
    } finally {
      vi.useRealTimers();
    }
  });

  it("keeps local tabs and the palette mounted when inventory selection changes", async () => {
    seed([{ workspaceId: "local", repoRoot: "/local", gitRoot: null }]);
    await mount();
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: "New Terminal" })); });
    const tab = screen.getByTestId("active-tab").textContent;
    expect(native.palette).toBeTypeOf("function");
    await act(async () => { native.palette!(); });
    const palette = screen.getByRole("dialog");
    const main = screen.getByRole("main");
    await act(async () => { remoteHostStore.setActiveHost("host-a"); });
    expect(screen.getByRole("main")).toBe(main);
    expect(screen.getByRole("dialog")).toBe(palette);
    expect(screen.getByTestId("active-tab").textContent).toBe(tab);
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: "New remote tab" })); });
    expect(native.spawnTerminalDetailed).toHaveBeenCalledTimes(2);
    expect(native.newTab).toBeTypeOf("function");
    await act(async () => { native.newTab!(); });
    expect(native.spawnTerminalDetailed).toHaveBeenCalledTimes(3);
    expect(native.split).toBeTypeOf("function");
    await act(async () => { native.split!(); });
    expect(native.spawnTerminalDetailed).toHaveBeenCalledTimes(4);
    expect(native.spawnTerminalDetailed).toHaveBeenLastCalledWith(
      expect.objectContaining({ workspaceId: "local" }),
      expect.objectContaining({
        createOnly: true,
        preparedLocalSplit: expect.objectContaining({ workspaceId: "local" }),
        remainingMs: expect.any(Number),
      }),
    );
    await act(async () => { fireEvent.keyDown(window, { key: "Escape", code: "Escape" }); });
    await act(async () => {
      fireEvent.keyDown(window, { key: "t", code: "KeyT", metaKey: isMacShortcutPlatform(), ctrlKey: !isMacShortcutPlatform() });
    });
    expect(native.spawnTerminalDetailed).toHaveBeenCalledTimes(5);
  });

  it("selects a worktree on a paired machine and requests terminal spawn with worktree path and identity", async () => {
    remoteHostStore.setState(s => ({
      ...s,
      nativeStatus: "ready",
      machineFeaturesEnabled: true,
      hosts: {
        "host-a": {
          hostId: "host-a",
          name: "Host A",
          address: "127.0.0.1",
          transport: "relay",
          online: true,
          authStatus: "paired",
          grantScope: "machine",
          generation: "1",
          machineId: "m-1",
        },
      },
    }));
    seed([paired], paired.workspaceId);
    await mount();
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Select paired worktree" }));
    });
    expect(native.spawnTerminalDetailed).toHaveBeenCalledWith(
      expect.objectContaining({
        workspaceId: paired.workspaceId,
        worktree: { wsId: "remote-project", slug: "feature" },
        cwd: pairedWorktree.path,
      }),
    );
  });

  it("routes two different paired worktree selections to distinct backend spawn paths", async () => {
    remoteHostStore.setState(s => ({ ...s, nativeStatus: "ready", machineFeaturesEnabled: true }));
    seed([paired], paired.workspaceId);
    native.listWorktrees.mockResolvedValue([pairedWorktree, secondPairedWorktree]);
    await mount();
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: "Select paired worktree" })); });
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: "Select second paired worktree" })); });
    expect(native.spawnTerminalDetailed).toHaveBeenCalledWith(expect.objectContaining({
      workspaceId: paired.workspaceId, cwd: pairedWorktree.path,
      worktree: { wsId: "remote-project", slug: "feature" },
    }));
    expect(native.spawnTerminalDetailed).toHaveBeenCalledWith(expect.objectContaining({
      workspaceId: paired.workspaceId, cwd: secondPairedWorktree.path,
      worktree: { wsId: "remote-project", slug: "second" },
    }));
  });

  it("switches to paired project and preserves pending worktree when selected from another project", async () => {
    remoteHostStore.setState(s => ({
      ...s,
      nativeStatus: "ready",
      machineFeaturesEnabled: true,
      hosts: {
        "host-a": {
          hostId: "host-a",
          name: "Host A",
          address: "127.0.0.1",
          transport: "relay",
          online: true,
          authStatus: "paired",
          grantScope: "machine",
          generation: "1",
          machineId: "m-1",
        },
      },
    }));
    seed([{ workspaceId: "local", repoRoot: "/local", gitRoot: null }, paired], "local");
    await mount();
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Select paired worktree" }));
    });
    expect(native.spawnTerminalDetailed).toHaveBeenCalledWith(
      expect.objectContaining({
        workspaceId: paired.workspaceId,
        worktree: { wsId: "remote-project", slug: "feature" },
        cwd: pairedWorktree.path,
      }),
    );
  });

  it("opens the paired terminal tab immediately in connecting state while spawning and retries inline on failure", async () => {
    remoteHostStore.setState(s => ({
      ...s,
      nativeStatus: "ready",
      machineFeaturesEnabled: true,
      hosts: {
        "host-a": {
          hostId: "host-a",
          name: "Host A",
          displayName: "Host A",
          address: "127.0.0.1",
          transport: "relay",
          online: true,
          authStatus: "paired",
          grantScope: "machine",
          generation: "1",
          machineId: "m-1",
        },
      },
    }));
    seed([paired], paired.workspaceId);
    await mount();

    let rejectSpawn!: (error: unknown) => void;
    native.spawnTerminalDetailed.mockImplementationOnce(
      () => new Promise((_resolve, reject) => { rejectSpawn = reject; }),
    );
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Select paired worktree" }));
    });

    // Tab opens immediately before spawn finishes so TerminalPane renders its connecting screen.
    expect(screen.queryByTestId("paired-workspace-status")).not.toBeInTheDocument();
    const activeTabId = split.props!.layout.activeTabId!;
    expect(activeTabId).toBeTruthy();
    const tabLayout = split.props!.layout.layoutsByTabId![activeTabId];
    const sessionId = tabLayout.sessionIdsByLeafId[tabLayout.activeLeafId!];
    expect(split.props!.sessions[sessionId]).toMatchObject({
      backendSessionId: null,
      lifecycle: "working",
      reconnectLifecycle: "spawning",
    });

    await act(async () => {
      rejectSpawn({ code: "TIMEOUT", message: "Relay timed out", details: {} });
      await Promise.resolve();
    });

    expect(split.props!.sessions[sessionId]).toMatchObject({
      backendSessionId: null,
      lifecycle: "exited",
      reconnectLifecycle: "idle",
      recoveryState: { phase: "startFailed", reason: "That computer took too long to answer. Retry to reconnect." },
    });

    await act(async () => {
      await split.props!.onOpenNewShell!(sessionId);
    });
    expect(native.spawnTerminalDetailed).toHaveBeenCalledTimes(2);
    expect(split.props!.sessions[sessionId].backendSessionId).toBeTruthy();
    expect(screen.queryByTestId("paired-workspace-status")).not.toBeInTheDocument();
  });

  describe("chat on paired panes", () => {
    const claude = { name: "claude", command: "claude", args: "" };
    function readyHostA() {
      remoteHostStore.setState(s => ({
        ...s,
        nativeStatus: "ready",
        machineFeaturesEnabled: true,
        hosts: {
          "host-a": {
            hostId: "host-a", name: "Host A", displayName: "Host A", address: "127.0.0.1", transport: "relay",
            online: true, authStatus: "paired", grantScope: "machine", generation: "1", machineId: "m-1",
          },
        },
      }));
    }
    function leafOf(tabId: string) {
      const tabLayout = split.props!.layout.layoutsByTabId![tabId];
      const leafId = tabLayout.activeLeafId!;
      const root = tabLayout.root;
      return { leafId, view: root.type === "leaf" ? root.view ?? "terminal" : null, session: split.props!.sessions[tabLayout.sessionIdsByLeafId[leafId]] };
    }

    it("starts a chat in a paired project and lets only its daemon-proxied pane enter chat", async () => {
      readyHostA();
      seed([paired], paired.workspaceId);
      // The first pane is bound some other way; the chat pane is proxied by this daemon.
      native.spawnTerminalDetailed.mockImplementation(async (request: { cwd?: string }) => {
        const n = native.spawnTerminalDetailed.mock.calls.length;
        const sessionId = n === 1 ? "backend-1" : `daemon-session:${n}`;
        return { sessionId, daemonEpoch: "epoch", session: { sessionId, incarnation: `life:${sessionId}`,
          cwd: request.cwd ?? remote.repoRoot, cols: 80, rows: 24, running: true } };
      });
      await mount();
      await act(async () => { fireEvent.click(screen.getByRole("button", { name: "Select paired worktree" })); });
      expect(native.spawnTerminalDetailed).toHaveBeenCalledTimes(1);
      const legacyTab = split.props!.layout.activeTabId!;
      expect(split.props).toMatchObject({ chatViewAvailable: true, chatRemoteProject: true, remoteHostLabel: "Host A" });
      expect(split.props!.onNewChat).toBeTypeOf("function");

      await act(async () => { await split.props!.onNewChat!(claude); });
      expect(native.spawnTerminalDetailed).toHaveBeenCalledTimes(2);
      expect(native.spawnTerminalDetailed).toHaveBeenLastCalledWith(expect.objectContaining({
        workspaceId: paired.workspaceId,
        startup: { kind: "agentLaunch", command: "claude", args: [] },
      }));
      expect(toastMocks.warning).not.toHaveBeenCalledWith(expect.stringContaining("Chat"));
      const chatTab = split.props!.layout.activeTabId!;
      expect(chatTab).not.toBe(legacyTab);
      const chat = leafOf(chatTab);
      expect(chat).toMatchObject({ view: "chat", session: { backendSessionId: "daemon-session:2" } });

      await act(async () => { split.props!.onSetPaneView!(chatTab, chat.leafId, "terminal"); });
      expect(leafOf(chatTab).view).toBe("terminal");
      await act(async () => { split.props!.onSetPaneView!(chatTab, chat.leafId, "chat"); });
      expect(leafOf(chatTab).view).toBe("chat");

      const legacy = leafOf(legacyTab);
      expect(legacy.session.backendSessionId).toBe("backend-1");
      await act(async () => { split.props!.onSetPaneView!(legacyTab, legacy.leafId, "chat"); });
      expect(leafOf(legacyTab).view).toBe("terminal");
    });

    it("enters chat on a pane whose agent only the attention feed has named so far", async () => {
      readyHostA();
      seed([paired], paired.workspaceId);
      native.spawnTerminalDetailed.mockImplementation(async (request: { cwd?: string }) => {
        const sessionId = `daemon-session:${native.spawnTerminalDetailed.mock.calls.length}`;
        return { sessionId, daemonEpoch: "epoch", session: { sessionId, incarnation: `life:${sessionId}`,
          cwd: request.cwd ?? remote.repoRoot, cols: 80, rows: 24, running: true } };
      });
      await mount();
      await act(async () => { fireEvent.click(screen.getByRole("button", { name: "Select paired worktree" })); });
      const tab = split.props!.layout.activeTabId!;
      const { leafId, session } = leafOf(tab);
      expect(session.agentType ?? null).toBeNull();
      await act(async () => { split.props!.onSetPaneView!(tab, leafId, "chat"); });
      expect(leafOf(tab).view).toBe("terminal");

      const item: AttentionItem = {
        key: { type: "session", hostId: "host-a", backendSessionId: session.backendSessionId! }, kind: "completed", shelf: "center",
        status: { type: "active" }, title: "maho finished", body: "", agentLabel: "maho", createdAtMs: 1, updatedAtMs: 1,
        bannerShown: true, muted: false,
      };
      try {
        await act(async () => { setAttentionSnapshotForTests({ ...EMPTY_ATTENTION_SNAPSHOT, revision: 1, items: [item], center: [item] }); });
        await act(async () => { split.props!.onSetPaneView!(tab, leafId, "chat"); });
        expect(leafOf(tab).view).toBe("chat");
      } finally {
        resetAttentionStoreForTests();
      }
    });

    it("has the chat tip say a pane not bound yet is connecting and only a pane bound some other way must be reopened", async () => {
      readyHostA();
      seed([paired], paired.workspaceId);
      await mount();
      await act(async () => { fireEvent.click(screen.getByRole("button", { name: "Select paired worktree" })); });
      const tab = split.props!.layout.activeTabId!;
      // The first pane is bound, but not through this daemon (the old SSH helper's binding).
      expect(leafOf(tab).session.backendSessionId).toBe("backend-1");
      await act(async () => { tips.run!("use-chat-ui"); });
      expect(toastMocks.info).toHaveBeenLastCalledWith("Chat needs Ferryx's background service on Host A. Reopen this pane to use chat.");

      // A split whose spawn has not answered has no binding yet: it is still connecting. It runs an
      // agent, since a plain shell has no chat to open.
      let bind!: (value: unknown) => void;
      const binding = new Promise((resolve) => { bind = resolve; });
      native.spawnTerminalDetailed.mockReturnValueOnce(binding);
      await act(async () => {
        split.props!.onSplitPane!(tab, leafOf(tab).leafId, "horizontal", {
          startup: { kind: "agentLaunch", command: "claude", args: [] },
          agentType: "claude",
        });
      });
      const pending = leafOf(tab);
      expect(pending.session.backendSessionId).toBeNull();
      await act(async () => { tips.run!("use-chat-ui"); });
      expect(toastMocks.info).toHaveBeenLastCalledWith("Connecting chat to Host A…");

      // Once this daemon proxies it, the tip opens that pane in chat instead of explaining.
      const infos = toastMocks.info.mock.calls.length;
      await act(async () => {
        bind({ sessionId: "daemon-session:2", daemonEpoch: "epoch", session: { sessionId: "daemon-session:2",
          incarnation: "life:daemon-session:2", cwd: remote.repoRoot, cols: 80, rows: 24, running: true } });
        await binding;
      });
      expect(leafOf(tab).session.backendSessionId).toBe("daemon-session:2");
      await act(async () => { tips.run!("use-chat-ui"); });
      expect(toastMocks.info).toHaveBeenCalledTimes(infos);
      const findView = (node: import("./state/paneTree").PaneNode): string | undefined => node.type === "leaf"
        ? (node.leafId === pending.leafId ? node.view ?? "terminal" : undefined)
        : findView(node.first) ?? findView(node.second);
      expect(findView(split.props!.layout.layoutsByTabId![tab].root)).toBe("chat");
    });

    it("names a paired host with no label by its host id, the label its refusals carry", async () => {
      remoteHostStore.setState(s => ({ ...s, nativeStatus: "ready", machineFeaturesEnabled: true }));
      seed([paired], paired.workspaceId);
      await mount();
      await act(async () => { fireEvent.click(screen.getByRole("button", { name: "Select paired worktree" })); });
      expect(split.props).toMatchObject({ chatRemoteProject: true, remoteHostLabel: "host-a" });
      await act(async () => { tips.run!("use-chat-ui"); });
      expect(toastMocks.info).toHaveBeenLastCalledWith(expect.stringContaining("host-a"));
    });

    it("has the chat tip say chat could not connect when the pane's spawn on the paired host failed", async () => {
      readyHostA();
      seed([paired], paired.workspaceId);
      await mount();
      await act(async () => { fireEvent.click(screen.getByRole("button", { name: "Select paired worktree" })); });
      const tab = split.props!.layout.activeTabId!;
      native.spawnTerminalDetailed.mockRejectedValueOnce({ code: "HOST_UNAVAILABLE", message: "refused", details: {} });
      await act(async () => { fireEvent.click(screen.getByRole("button", { name: "Split remote pane" })); });
      const failed = leafOf(tab);
      expect(failed.session.backendSessionId).toBeNull();
      await act(async () => { tips.run!("use-chat-ui"); });
      expect(toastMocks.info).toHaveBeenLastCalledWith("Couldn't connect chat to Host A.");
    });

    it("starts a chat in an SSH project on a pane its target's daemon serves", async () => {
      seed([remote], remote.workspaceId);
      // A new SSH pane opens in the target's own daemon, which this daemon proxies.
      native.spawnTerminalDetailed.mockImplementation(async (request: { cwd?: string }) => {
        const sessionId = `daemon-session:${native.spawnTerminalDetailed.mock.calls.length}`;
        return { sessionId, daemonEpoch: "epoch", session: { sessionId, incarnation: `life:${sessionId}`,
          cwd: request.cwd ?? remote.repoRoot, cols: 80, rows: 24, running: true } };
      });
      await mount();
      // An SSH project with no saved tabs opens on the empty state; its first terminal brings up
      // the split view that hosts New chat.
      await act(async () => { fireEvent.click(screen.getByRole("button", { name: "New Terminal" })); });
      expect(split.props).toMatchObject({ chatViewAvailable: true, chatRemoteProject: true });
      const host = split.props!.remoteHostLabel!;
      const spawned = native.spawnTerminalDetailed.mock.calls.length;

      await act(async () => { await split.props!.onNewChat!(claude); });
      expect(native.spawnTerminalDetailed).toHaveBeenCalledTimes(spawned + 1);
      expect(native.spawnTerminalDetailed).toHaveBeenLastCalledWith(expect.objectContaining({ workspaceId: remote.workspaceId }));
      expect(toastMocks.warning).not.toHaveBeenCalledWith(expect.stringContaining("Chat"));
      const chat = leafOf(split.props!.layout.activeTabId!);
      expect(chat.view).toBe("chat");
      expect(chat.session.backendSessionId).toMatch(/^daemon-session:/);
      expect(chatBindingOf(true, chat.session)).toBe("capable");
      const infos = toastMocks.info.mock.calls.length;
      await act(async () => { tips.run!("use-chat-ui"); });
      expect(toastMocks.info).toHaveBeenCalledTimes(infos);
      expect(toastMocks.info).not.toHaveBeenCalledWith(chatBindingNotice("legacy", host));
    });

    it("keeps New chat and its shortcut unbound while another machine's view is active", async () => {
      readyHostA();
      seed([{ workspaceId: "local", repoRoot: "/local", gitRoot: null }]);
      await mount();
      await act(async () => { fireEvent.click(screen.getByRole("button", { name: "New Terminal" })); });
      expect(split.props).toMatchObject({ chatViewAvailable: true, chatRemoteProject: false });
      const onNewChat = split.props!.onNewChat!;
      expect(onNewChat).toBeTypeOf("function");

      await act(async () => { remoteHostStore.setActiveHost("host-a"); });
      expect(await screen.findByTestId("remote-host-view")).toBeInTheDocument();
      const spawned = native.spawnTerminalDetailed.mock.calls.length;
      await act(async () => {
        fireEvent.keyDown(window, { key: "t", code: "KeyT", altKey: true, metaKey: isMacShortcutPlatform(), ctrlKey: !isMacShortcutPlatform() });
      });
      expect(native.spawnTerminalDetailed).toHaveBeenCalledTimes(spawned);
      // The chord has no handler here, so not even the "no chat-capable agent" warning appears.
      expect(toastMocks.warning.mock.calls.flat().filter((message) => /chat/i.test(String(message)))).toEqual([]);

      // A New chat already in flight from the local view is refused, never spawned on this machine.
      await act(async () => { await onNewChat(claude); });
      expect(native.spawnTerminalDetailed).toHaveBeenCalledTimes(spawned);
      expect(toastMocks.warning).toHaveBeenCalledWith(expect.stringContaining("switch to Local"));
    });
  });
});
