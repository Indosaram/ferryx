import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { RegisteredProject } from "./lib/tauri";
import type { RegisteredRemoteProject } from "./lib/remoteProject";
import type { PersistedWorkspaceSession, Worktree } from "./lib/types";

const native = vi.hoisted(() => ({
  registerProject: vi.fn(), registerRemoteProject: vi.fn(), listWorktrees: vi.fn(),
  listPairedProjectWorktrees: vi.fn<typeof import("./state/pairedProjectWorktrees").listPairedProjectWorktrees>(),
  spawnTerminalDetailed: vi.fn(), spawnTerminal: vi.fn(), closeTerminal: vi.fn(), watchDagProject: vi.fn(),
  loadSession: vi.fn(), saveSession: vi.fn(), isTauriRuntime: vi.fn(),
  layoutGetCurrent: vi.fn<typeof import("./lib/tauri").layoutGetCurrent>(),
  layoutGet: vi.fn<typeof import("./lib/tauri").layoutGet>(),
  layoutPut: vi.fn<typeof import("./lib/tauri").layoutPut>(),
  getTerminalRemoteStatus: vi.fn<typeof import("./lib/tauri").getTerminalRemoteStatus>(),
  retryTerminalRemoteSession: vi.fn(),
  retryPairedSession: vi.fn<typeof import("./lib/tauri").retryPairedSession>(),
  onTerminalRemoteStatus: vi.fn(),
  remoteStatusHandler: null as null | ((status: import("./lib/types").TerminalRemoteStatus) => void),
  reconnect: null as null | ((sessionId: string) => Promise<void>),
  openNewShell: null as null | ((sessionId: string) => Promise<void>),
  sessions: {} as Record<string, import("./lib/types").TerminalSession>,
  refresh: null as null | ((sessionId: string, onResult: (result: import("./state/workspaceStore").LocalRecoveryAdmissionResult) => void) => () => void),
  remoteSelection: null as null | ((payload: import("./lib/tauri").RemoteSelectionRequestedPayload) => void),
  closeGuard: null as null | (() => Promise<void>),
}));
vi.mock("./lib/tauri", async (importOriginal) => ({
  ...await importOriginal<typeof import("./lib/tauri")>(),
  ...native,
  getInitialProject: async () => ({ workspaceId: "local", repoRoot: "/local", gitRoot: null }),
  detectAgents: async () => [],
  listTerminalSessions: async () => [],
  listTerminalInventory: async () => [],
  ensureTerminalEvents: async () => undefined,
  onWorktreeChanged: async () => () => undefined,
  onTerminalLifecycle: async () => () => undefined,
  onTerminalOutput: async () => () => undefined,
  onTerminalRemoteStatus: (...args: any[]) => native.onTerminalRemoteStatus(...args),
  onNewTerminalTabMenu: async () => () => undefined,
  onNewWindowMenu: async () => () => undefined,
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
  getSupervisorPanel: async () => ({ decisions: [], handling: [], sessions: [], log: [], rules: [], paused: false, setupRequired: true }),
  onSupervisorPanelEvent: async () => () => undefined,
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
vi.mock("./lib/browserTauri", async (importOriginal) => ({
  ...await importOriginal<typeof import("./lib/browserTauri")>(),
  createBrowser: async (request: { url: string }) => ({
    browserId: "browser-split", url: request.url, title: "", loading: false, canGoBack: false, canGoForward: false, profileId: "default",
  }),
}));
vi.mock("./state/pairedProjectWorktrees", async (importOriginal) => ({
  ...await importOriginal<typeof import("./state/pairedProjectWorktrees")>(),
  listPairedProjectWorktrees: native.listPairedProjectWorktrees,
}));
const reachability = vi.hoisted(() => ({
  entry: null as import("./lib/pairedHostReachability").HostReachability | null,
  listeners: new Set<() => void>(),
  set(state: "online" | "offline" | null) {
    this.entry = state && { hostId: "host-a", generation: "1", state, checkedAtMs: 1, lastError: null };
    for (const listener of [...this.listeners]) listener();
  },
}));
vi.mock("./lib/pairedHostReachability", async (importOriginal) => {
  const { useSyncExternalStore } = await import("react");
  const subscribe = (listener: () => void) => {
    reachability.listeners.add(listener);
    return () => { reachability.listeners.delete(listener); };
  };
  return {
    ...await importOriginal<typeof import("./lib/pairedHostReachability")>(),
    usePairedHostReachability: () => {
      const entry = useSyncExternalStore(subscribe, () => reachability.entry);
      return { supported: entry !== null, entry };
    },
  };
});
vi.mock("./lib/sshHosts", async (importOriginal) => ({ ...await importOriginal<typeof import("./lib/sshHosts")>(), useSshHosts: () => ({
  hosts: hosts.current, loading: false, error: null, refresh: async () => hosts.current,
}) }));
const hosts = vi.hoisted(() => ({ current: [] as Array<{ id: string; label: string; hostname: string }> }));
vi.mock("./lib/terminalEvents", async (importOriginal) => ({ ...await importOriginal<typeof import("./lib/terminalEvents")>(), ensureTerminalEvents: async () => undefined }));
vi.mock("./lib/updater", async (importOriginal) => ({
  ...await importOriginal<typeof import("./lib/updater")>(),
  getCurrentVersion: async () => "2026.1004.1",
  subscribeUpdateStatus: () => () => undefined,
  startUpdatePolling: () => undefined,
  stopUpdatePolling: () => undefined,
  registerWindowCloseGuard: (guard: () => Promise<void>) => { native.closeGuard = guard; return () => { native.closeGuard = null; }; },
}));
vi.mock("@tauri-apps/api/event", () => ({ listen: async () => () => undefined }));
vi.mock("@tauri-apps/api/window", () => ({ getCurrentWindow: () => ({ isFocused: async () => true, onFocusChanged: async () => () => undefined }) }));
vi.mock("./lib/updateToast", () => ({ initUpdateToasts: () => () => undefined }));
let appRebindHandler: ((sessionId: string, backendSessionId: string, cwd?: string, daemonEpoch?: string | null, incarnation?: string | null) => Promise<void>) | null = null;
vi.mock("./lib/sessionLifecycle", async (importOriginal) => {
  const actual = await importOriginal<typeof import("./lib/sessionLifecycle")>();
  return {
    ...actual,
    setSessionRebindHandler: (handler: any) => {
      appRebindHandler = handler;
      actual.setSessionRebindHandler(handler);
    },
  };
});
const toastMocks = vi.hoisted(() => ({ warning: vi.fn(), dismiss: null as null | (() => void) }));
vi.mock("./components/ui/sonner", async (importOriginal) => {
  const actual = await importOriginal<typeof import("./components/ui/sonner")>();
  toastMocks.dismiss = () => actual.toast.dismiss();
  return { ...actual, toast: Object.assign(actual.toast, { warning: toastMocks.warning }) };
});
vi.mock("./components/SettingsDialog", () => ({ SettingsDialog: ({ initialSection, remoteContext, onClose, onOpenMachineProject }: {
  initialSection?: string;
  onClose?: () => void;
  remoteContext?: import("./lib/machineNavigation").RemoteContext;
  onOpenMachineProject?: (target: import("./lib/machineNavigation").MachineProjectTarget, context: import("./lib/machineNavigation").RemoteContext) => void;
}) => <div>
  <div data-testid="settings-section">{initialSection}</div>
  <output data-testid="settings-remote-context">{JSON.stringify(remoteContext)}</output>
  <button onClick={onClose}>Close settings</button>
  <button onClick={() => onOpenMachineProject?.({ kind: "pairedDaemon", hostId: "h", generation: "1" }, { page: "machines", filter: "all" })}>Open paired project</button>
</div> }));
vi.mock("./components/NativeTerminalPane", async (importOriginal) => ({
  ...await importOriginal<typeof import("./components/NativeTerminalPane")>(), NativeTerminalPane: () => null,
}));
vi.mock("./components/TerminalSplitView", () => ({ TerminalSplitView: ({ onAddTab, onCloseTab, onSplitPane, onSplitWithBrowser, layout, sessions, onReconnectSshSession, onOpenNewShell, onRefreshSessionIdentity }: {
  onAddTab: () => void;
  onCloseTab: (tabId: string) => void;
  onSplitPane: (tabId: string, leafId: string, direction: "horizontal") => void;
  onSplitWithBrowser: (tabId: string, leafId: string, direction: "horizontal") => void;
  layout: import("./lib/types").LayoutState;
  sessions: Record<string, import("./lib/types").TerminalSession>;
  onReconnectSshSession: (sessionId: string) => Promise<void>;
  onOpenNewShell: (sessionId: string) => Promise<void>;
  onRefreshSessionIdentity: (sessionId: string, onResult: (result: import("./state/workspaceStore").LocalRecoveryAdmissionResult) => void) => () => void;
}) => { native.reconnect = onReconnectSshSession; native.openNewShell = onOpenNewShell; native.sessions = sessions; native.refresh = onRefreshSessionIdentity; return <div>
  <output data-testid="active-tab">{layout.activeTabId}</output>
  <div data-testid="active-pane" data-tab-id={layout.activeTabId ?? undefined}
    data-leaf-id={(layout.activeTabId && layout.layoutsByTabId?.[layout.activeTabId]?.activeLeafId) || undefined} />
  <button onClick={() => onAddTab()}>New remote tab</button>
  <button onClick={() => { if (layout.activeTabId) onCloseTab(layout.activeTabId); }}>Close remote tab</button>
  <button onClick={() => {
    const tab = layout.tabs[0];
    const leaf = layout.layoutsByTabId![tab.id].activeLeafId!;
    onSplitPane(tab.id, leaf, "horizontal");
  }}>Split remote pane</button>
  <output data-testid="browser-pane-count">{Object.values(layout.layoutsByTabId ?? {}).flatMap((tab) =>
    JSON.stringify(tab).match(/"browserId"/g) ?? []).length}</output>
  <button onClick={() => {
    const tab = layout.tabs[0];
    onSplitWithBrowser(tab.id, layout.layoutsByTabId![tab.id].activeLeafId!, "horizontal");
  }}>Split with browser</button>
</div>; } }));

import { App } from "./App";
import { OUTAGE_NOTICE_GRACE_MS, TerminalPane } from "./components/TerminalPane";
import { noteMachineAnswered, noteMachineUnreachable, resetMachineContactForTests, sshMachineKey } from "./lib/machineContact";
import { ACTIVE_PROJECT_STORAGE_KEY, PROJECTS_STORAGE_KEY, SIDEBAR_COLLAPSED_PROJECTS_STORAGE_KEY } from "./lib/storageKeys";
import { getWorkspaceRestoreStatus, resetWorkspaceRestore, setWorkspaceRestoreStatus } from "./state/workspaceRestore";
import { saveGeneralSettings } from "./lib/generalSettings";
import { nativePairedHostCommands } from "./lib/pairedHostInventory";
import { remoteHostStore } from "./state/remoteHostStore";
import { clearWorkspaceSnapshot, getWorkspaceSnapshot } from "./state/workspaceSnapshotCache";
import { clearHmrWorkspaceState } from "./state/hmrWorkspaceState";
import { resetAttentionStoreForTests, setAttentionSnapshotForTests } from "./lib/attentionStore";
import type { AttentionItem } from "./lib/attentionTypes";
import { isMacShortcutPlatform } from "./lib/shortcuts";
import { getStartupSettledSnapshot, markStartupSettled, resetStartupSettledForTests, scheduleStartupBootstraps } from "./state/startupSettled";

function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (reason: unknown) => void;
  const promise = new Promise<T>((yes, no) => { resolve = yes; reject = no; });
  return { promise, resolve, reject };
}
const remote: RegisteredProject = { workspaceId: "ssh:remote", repoRoot: "/srv/repo", gitRoot: "/srv/repo", target: { kind: "ssh", hostId: "build" } };
const registered: RegisteredRemoteProject = { workspaceId: remote.workspaceId, repoRoot: remote.repoRoot, gitRoot: remote.gitRoot!, hostId: "build", hostLabel: "Build machine" };
function seed(projects: RegisteredProject[], active = projects[0]?.workspaceId) {
  localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify(projects));
  if (active) localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, active);
}
async function mount() { await act(async () => { render(<App />); }); }
// The Activity Bar selects the sidebar's view; the project tree is one rail button away.
async function showWorktrees() { await act(async () => { fireEvent.click(screen.getByRole("tab", { name: "Worktrees" })); }); }
// A project header only opens and closes its group (643a94400); the sidebar switches projects by
// selecting one of the project's worktrees, here its root row.
async function selectProjectRoot(header: string, groupId: string, row: string) {
  const toggle = screen.getByRole("button", { name: new RegExp(`^(Expand|Collapse) ${header}$`) });
  if (toggle.getAttribute("aria-expanded") !== "true") await act(async () => { fireEvent.click(toggle); });
  const rows = screen.getByRole("list", { name: `${groupId} worktrees` });
  await act(async () => { fireEvent.click(within(rows).getByRole("button", { name: new RegExp(`^${row}\\b`) })); });
}
// 7e8fdfb7 uses detailed spawn for new tabs so their durable identity is available immediately.
beforeEach(() => {
  localStorage.clear(); resetWorkspaceRestore(); vi.clearAllMocks(); hosts.current = []; resetMachineContactForTests();
  clearWorkspaceSnapshot(); clearHmrWorkspaceState(); remoteHostStore.reset();
  resetAttentionStoreForTests();
  native.listPairedProjectWorktrees.mockReset();
  native.listPairedProjectWorktrees.mockResolvedValue([]);
  // clearAllMocks keeps implementations; a connected status from one test must not settle the next.
  native.getTerminalRemoteStatus.mockReset();
  native.retryPairedSession.mockReset();
  native.isTauriRuntime.mockReturnValue(false);
  const remoteStatusListeners = new Set<(status: import("./lib/types").TerminalRemoteStatus) => void>();
  native.onTerminalRemoteStatus.mockImplementation(async (handler: (status: import("./lib/types").TerminalRemoteStatus) => void) => {
    remoteStatusListeners.add(handler);
    native.remoteStatusHandler = (status: import("./lib/types").TerminalRemoteStatus) => {
      for (const listener of Array.from(remoteStatusListeners)) listener(status);
    };
    return () => {
      remoteStatusListeners.delete(handler);
      if (remoteStatusListeners.size === 0) native.remoteStatusHandler = null;
    };
  });
  native.registerProject.mockImplementation(async (request: { workspaceId: string; repoPath: string }) => ({ workspaceId: request.workspaceId, repoRoot: request.repoPath, gitRoot: null }));
  native.registerRemoteProject.mockResolvedValue(registered);
  native.listWorktrees.mockResolvedValue([]);
  native.loadSession.mockResolvedValue(null); native.saveSession.mockResolvedValue(undefined);
  native.closeTerminal.mockResolvedValue(undefined);
  native.watchDagProject.mockImplementation(async (projectPath: string) => ({ projectPath, runs: [] }));
  native.layoutGetCurrent.mockResolvedValue(null);
  native.layoutGet.mockRejectedValue(new Error("no shared layouts here"));
  native.layoutPut.mockRejectedValue(new Error("no shared layouts here"));
  vi.spyOn(nativePairedHostCommands, "list").mockResolvedValue([]);
  native.spawnTerminal.mockResolvedValue("backend-new");
  native.spawnTerminalDetailed.mockImplementation(async (request: { cwd?: string }) => {
    const id = `backend-${native.spawnTerminalDetailed.mock.calls.length}`;
    return {
      sessionId: id,
      daemonEpoch: "epoch",
      session: { sessionId: id, incarnation: `life:${id}`, cwd: request.cwd ?? remote.repoRoot, cols: 80, rows: 24, running: true },
    };
  });
});
afterEach(() => {
  toastMocks.dismiss?.();
  cleanup();
  reachability.set(null);
  remoteHostStore.reset(); clearWorkspaceSnapshot(); clearHmrWorkspaceState();
  resetAttentionStoreForTests();
  vi.clearAllTimers();
  vi.useRealTimers();
});

describe("App SSH project lifecycle", () => {
  it.each(["rejected", "unexpected"])("retains the SSH backend when retry is %s without spawning a shell", async mode => {
    seed([remote]);
    await mount();
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: /New Terminal/ })); });
    const snapshot = (await import("./state/workspaceSnapshotCache")).getWorkspaceSnapshot(remote.workspaceId)!;
    const retained = Object.values(snapshot.sessions)[0];
    const spawned = native.spawnTerminalDetailed.mock.calls.length;
    const retry = deferred<{ type: string }>();
    native.retryTerminalRemoteSession.mockReturnValue(retry.promise);
    let first!: Promise<void>;
    let second!: Promise<void>;
    await act(async () => {
      first = native.reconnect!(retained.id); second = native.reconnect!(retained.id);
      const failure = first.catch(error => error);
      const secondFailure = second.catch(error => error);
      if (mode === "rejected") retry.reject({ code: "SSH_CONNECT_FAILED", message: "offline" });
      else retry.resolve({ type: "unexpected" });
      expect(await failure).toMatchObject({ code: mode === "rejected" ? "SSH_CONNECT_FAILED" : "INVALID_RESPONSE" });
      expect(await secondFailure).toMatchObject({ code: mode === "rejected" ? "SSH_CONNECT_FAILED" : "INVALID_RESPONSE" });
    });
    expect(second).toBe(first);
    expect(native.retryTerminalRemoteSession).toHaveBeenCalledWith(retained.backendSessionId);
    expect(native.spawnTerminalDetailed).toHaveBeenCalledTimes(spawned);
    expect((await import("./state/workspaceSnapshotCache")).getWorkspaceSnapshot(remote.workspaceId)!.sessions[retained.id].backendSessionId).toBe(retained.backendSessionId);
  });
  it("keeps a refused SSH retry in its pane, in plain words", async () => {
    seed([remote]);
    await mount();
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: /New Terminal/ })); });
    const [pane] = Object.values(native.sessions);
    native.retryTerminalRemoteSession.mockResolvedValue({
      type: "remoteSessionError", failure: { kind: "missing", message: "remote session is not registered" },
    });
    let refusal: unknown;
    await act(async () => { refusal = await native.reconnect!(pane.id).catch((error: unknown) => error); });
    expect(refusal).toEqual({
      code: "SSH_RETRY_REFUSED", message: "Ferryx couldn't reconnect this pane. Retry, or open a new shell in it.",
    });
    // The pane's own notice shows it; a pane that attaches by itself must not raise a second one.
    expect(screen.queryByText(/couldn't reconnect this pane/)).not.toBeInTheDocument();
  });
  it("routes SSH identity Retry through the coalesced remote owner and fences the result", async () => {
    seed([remote]);
    await mount();
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: /New Terminal/ })); });
    const snapshot = (await import("./state/workspaceSnapshotCache")).getWorkspaceSnapshot(remote.workspaceId)!;
    const retained = Object.values(snapshot.sessions)[0];
    const retry = deferred<{ type: string }>();
    native.retryTerminalRemoteSession.mockReturnValue(retry.promise);
    const results: import("./state/workspaceStore").LocalRecoveryAdmissionResult[] = [];
    await act(async () => {
      native.refresh!(retained.id, result => results.push(result));
    });
    expect(results).toEqual([{ kind: "pending" }]);
    expect(native.retryTerminalRemoteSession).toHaveBeenCalledWith(retained.backendSessionId);
    expect(native.spawnTerminalDetailed).toHaveBeenCalledTimes(1);
    await act(async () => { retry.resolve({ type: "retryRemoteSessionOk" }); await retry.promise; });
    expect(results).toEqual([{ kind: "pending" }]);
    await act(async () => { native.remoteStatusHandler!({ sessionId: retained.backendSessionId!, state: "connected", generation: 4, failure: null, replayGap: null }); });
    expect(results.at(-1)).toMatchObject({ kind: "ready", session: {
      id: retained.id, backendSessionId: retained.backendSessionId,
      daemonEpoch: retained.daemonEpoch, incarnation: retained.incarnation,
      remoteConnectionState: "connected", remoteGeneration: 4,
    } });
    expect(native.spawnTerminalDetailed).toHaveBeenCalledTimes(1);
  });
  const connectedDetails = (backendSessionId: string, generation: number): import("./lib/types").RemoteSessionStatusResponse => ({
    type: "remoteSessionDetailsOk", legacyDirectSsh: false,
    details: {
      state: "connected", generation, failure: null, replayGap: null, attempts: 0, pid: 1234,
      descriptor: {
        backendSessionId,
        target: { hostId: "build", ownerId: "owner", backendSessionId: "remote-process", epoch: "1" },
        config: {}, clientRequestId: "request", remoteCursor: "0", cols: 80, rows: 24,
      },
    },
  });
  it("settles SSH identity Retry from the current status when the daemon already holds the session connected", async () => {
    seed([remote]);
    await mount();
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: /New Terminal/ })); });
    const retained = Object.values((await import("./state/workspaceSnapshotCache")).getWorkspaceSnapshot(remote.workspaceId)!.sessions)[0];
    // Retry on a connected session is a daemon no-op: no terminal_remote_status event ever follows.
    native.retryTerminalRemoteSession.mockResolvedValue({ type: "retryRemoteSessionOk" });
    native.getTerminalRemoteStatus.mockResolvedValue(connectedDetails(retained.backendSessionId!, 7));
    const results: import("./state/workspaceStore").LocalRecoveryAdmissionResult[] = [];
    await act(async () => { native.refresh!(retained.id, result => results.push(result)); });
    await act(async () => { await Promise.resolve(); });
    expect(native.getTerminalRemoteStatus).toHaveBeenCalledWith(retained.backendSessionId);
    expect(results).toEqual([{ kind: "pending" }, { kind: "ready", session: expect.objectContaining({
      id: retained.id, backendSessionId: retained.backendSessionId,
      remoteConnectionState: "connected", remoteGeneration: 7,
    }) }]);
    expect(native.spawnTerminalDetailed).toHaveBeenCalledTimes(1);
  });
  it("settles SSH identity Retry exactly once when the status event races the current-status read", async () => {
    seed([remote]);
    await mount();
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: /New Terminal/ })); });
    const retained = Object.values((await import("./state/workspaceSnapshotCache")).getWorkspaceSnapshot(remote.workspaceId)!.sessions)[0];
    native.retryTerminalRemoteSession.mockResolvedValue({ type: "retryRemoteSessionOk" });
    const status = deferred<import("./lib/types").RemoteSessionStatusResponse>();
    native.getTerminalRemoteStatus.mockReturnValue(status.promise);
    const results: import("./state/workspaceStore").LocalRecoveryAdmissionResult[] = [];
    await act(async () => { native.refresh!(retained.id, result => results.push(result)); });
    expect(native.getTerminalRemoteStatus).toHaveBeenCalledTimes(1);
    await act(async () => { native.remoteStatusHandler!({ sessionId: retained.backendSessionId!, state: "connected", generation: 5, failure: null, replayGap: null }); });
    await act(async () => { status.resolve(connectedDetails(retained.backendSessionId!, 9)); await status.promise; });
    expect(results.filter(result => result.kind === "ready")).toHaveLength(1);
    expect(results.at(-1)).toMatchObject({ kind: "ready", session: { remoteGeneration: 5 } });
  });
  it("keeps waiting for the status event when the current status after Retry is not connected", async () => {
    seed([remote]);
    await mount();
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: /New Terminal/ })); });
    const retained = Object.values((await import("./state/workspaceSnapshotCache")).getWorkspaceSnapshot(remote.workspaceId)!.sessions)[0];
    native.retryTerminalRemoteSession.mockResolvedValue({ type: "retryRemoteSessionOk" });
    const reconnecting = connectedDetails(retained.backendSessionId!, 7);
    native.getTerminalRemoteStatus.mockResolvedValue({ ...reconnecting, details: { ...reconnecting.details!, state: "reconnecting" } });
    const results: import("./state/workspaceStore").LocalRecoveryAdmissionResult[] = [];
    await act(async () => { native.refresh!(retained.id, result => results.push(result)); });
    await act(async () => { await Promise.resolve(); });
    expect(native.getTerminalRemoteStatus).toHaveBeenCalledTimes(1);
    expect(results).toEqual([{ kind: "pending" }]);
    await act(async () => { native.remoteStatusHandler!({ sessionId: retained.backendSessionId!, state: "connected", generation: 8, failure: null, replayGap: null }); });
    expect(results).toEqual([{ kind: "pending" }, { kind: "ready", session: expect.objectContaining({ remoteConnectionState: "connected", remoteGeneration: 8 }) }]);
  });
  it("keeps waiting for the status event when the current-status read after Retry fails", async () => {
    seed([remote]);
    await mount();
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: /New Terminal/ })); });
    const retained = Object.values((await import("./state/workspaceSnapshotCache")).getWorkspaceSnapshot(remote.workspaceId)!.sessions)[0];
    native.retryTerminalRemoteSession.mockResolvedValue({ type: "retryRemoteSessionOk" });
    native.getTerminalRemoteStatus.mockRejectedValue({ code: "DAEMON_UNAVAILABLE", message: "status read failed" });
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    const results: import("./state/workspaceStore").LocalRecoveryAdmissionResult[] = [];
    await act(async () => { native.refresh!(retained.id, result => results.push(result)); });
    await act(async () => { await Promise.resolve(); });
    expect(warn).toHaveBeenCalledWith("SSH status read after retry failed; waiting for status event", { code: "DAEMON_UNAVAILABLE", message: "status read failed" });
    warn.mockRestore();
    expect(results).toEqual([{ kind: "pending" }]);
    await act(async () => { native.remoteStatusHandler!({ sessionId: retained.backendSessionId!, state: "connected", generation: 6, failure: null, replayGap: null }); });
    expect(results).toEqual([{ kind: "pending" }, { kind: "ready", session: expect.objectContaining({ remoteConnectionState: "connected", remoteGeneration: 6 }) }]);
  });
  it("never settles a Retry cancelled while its current-status read is in flight", async () => {
    seed([remote]);
    await mount();
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: /New Terminal/ })); });
    const retained = Object.values((await import("./state/workspaceSnapshotCache")).getWorkspaceSnapshot(remote.workspaceId)!.sessions)[0];
    native.retryTerminalRemoteSession.mockResolvedValue({ type: "retryRemoteSessionOk" });
    const status = deferred<import("./lib/types").RemoteSessionStatusResponse>();
    native.getTerminalRemoteStatus.mockReturnValue(status.promise);
    const results: import("./state/workspaceStore").LocalRecoveryAdmissionResult[] = [];
    let cancel!: () => void;
    await act(async () => { cancel = native.refresh!(retained.id, result => results.push(result)); });
    expect(native.getTerminalRemoteStatus).toHaveBeenCalledTimes(1);
    cancel();
    await act(async () => { status.resolve(connectedDetails(retained.backendSessionId!, 9)); await status.promise; });
    expect(results).toEqual([{ kind: "pending" }]);
  });
  it("takes an SSH pane over from the device that holds it with one press, and never takes it back by itself", async () => {
    const sessionId = "daemon-session:shared";
    const heldBy = (holder: string) => ({ state: "disconnected" as const, generation: 0,
      failure: { kind: "disconnected" as const, message: "CONTROL_CONFLICT", holder, takeover: true } });
    let paired: import("./lib/types").PairedSessionStatus = heldBy("Studio");
    native.getTerminalRemoteStatus.mockImplementation(async () => ({ type: "remoteSessionDetailsOk", details: null, legacyDirectSsh: false, paired }));
    native.retryPairedSession.mockImplementation(async () => {
      paired = { state: "connected", generation: 3, failure: null };
      return { admitted: true, ownerUnavailable: false, staleTuple: false, blocked: false, affirmativeExit: false, actorIdentity: null };
    });
    native.spawnTerminalDetailed.mockResolvedValueOnce({ sessionId, daemonEpoch: "7",
      session: { sessionId, incarnation: "life", cwd: remote.repoRoot, cols: 80, rows: 24, running: true } });
    seed([remote]);
    await mount();
    native.isTauriRuntime.mockReturnValue(true);
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: /New Terminal/ })); });
    const pane = () => Object.values(native.sessions)[0]!;
    await waitFor(() => expect(pane().remoteFailure).toMatchObject({ holder: "Studio", takeover: true }));

    const shown = () => <TerminalPane session={pane()} active onReconnect={native.reconnect!} onOpenNewShell={native.openNewShell!}
      onRefreshSessionIdentity={native.refresh!} />;
    const view = render(shown());
    const notice = within(view.container);
    expect(notice.getByRole("heading")).toHaveTextContent("Open on Studio");
    expect(notice.getAllByRole("button")).toEqual([notice.getByRole("button", { name: "Use here" })]);
    expect(native.retryPairedSession).not.toHaveBeenCalled();

    await act(async () => { fireEvent.click(notice.getByRole("button", { name: "Use here" })); });
    await waitFor(() => expect(pane().remoteConnectionState).toBe("connected"));
    expect(native.retryPairedSession.mock.calls).toEqual([[
      { backendSessionId: sessionId, daemonEpoch: "7", incarnation: "life", takeover: true },
    ]]);

    paired = heldBy("Laptop");
    await act(async () => { native.remoteStatusHandler!({ sessionId, replayGap: null, ...heldBy("Laptop") }); });
    await waitFor(() => expect(pane().remoteFailure).toMatchObject({ holder: "Laptop" }));
    view.rerender(shown());
    expect(notice.getByRole("heading")).toHaveTextContent("Open on Laptop");
    expect(native.retryPairedSession).toHaveBeenCalledTimes(1);

    // The machine refuses the next takeover because a third device got there first.
    native.retryPairedSession.mockImplementation(async () => {
      paired = heldBy("Phone");
      native.remoteStatusHandler!({ sessionId, replayGap: null, ...heldBy("Phone") });
      return { admitted: true, ownerUnavailable: false, staleTuple: false, blocked: false, affirmativeExit: false, actorIdentity: null };
    });
    await act(async () => { fireEvent.click(notice.getByRole("button", { name: "Use here" })); });
    await waitFor(() => expect(pane().remoteFailure).toMatchObject({ holder: "Phone", takeover: true }));
    view.rerender(shown());
    expect(notice.getByRole("heading")).toHaveTextContent("Open on Phone");
    await waitFor(() => expect(notice.getByRole("button", { name: "Use here" })).toBeEnabled());
    expect(native.retryPairedSession).toHaveBeenCalledTimes(2);
    expect(native.retryTerminalRemoteSession).not.toHaveBeenCalled();
  });
  it.each([
    ["the retry reports the exit", true, { state: "expired", generation: 0, failure: null }, "Remote session ended"],
    ["the status after it is a plain exit", false, { state: "expired", generation: 0, failure: null }, "Remote session ended"],
    ["the machine recorded the end", false, { state: "expired", generation: 0, endedOnTarget: "ended",
      failure: { kind: "disconnected", message: "CONTROL_CONFLICT" } }, "Remote session ended"],
    ["the machine could not restore it", false, { state: "expired", generation: 0,
      continuity: { state: "failed", owned: true, reason: "spawnFailed" },
      failure: { kind: "disconnected", message: "CONTROL_CONFLICT" } }, "Session can't be restored"],
  ] as const)("shows a held SSH pane as over after Use here when %s", async (_how, affirmativeExit, after, heading) => {
    const sessionId = "daemon-session:shared";
    let paired: import("./lib/types").PairedSessionStatus = { state: "disconnected", generation: 0,
      failure: { kind: "disconnected", message: "CONTROL_CONFLICT", holder: "Studio", takeover: true } };
    native.getTerminalRemoteStatus.mockImplementation(async () => ({ type: "remoteSessionDetailsOk", details: null, legacyDirectSsh: false, paired }));
    native.retryPairedSession.mockImplementation(async () => {
      paired = after;
      return { admitted: !affirmativeExit, ownerUnavailable: false, staleTuple: false, blocked: false, affirmativeExit, actorIdentity: null };
    });
    native.spawnTerminalDetailed.mockResolvedValueOnce({ sessionId, daemonEpoch: "7",
      session: { sessionId, incarnation: "life", cwd: remote.repoRoot, cols: 80, rows: 24, running: true } });
    seed([remote]);
    await mount();
    native.isTauriRuntime.mockReturnValue(true);
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: /New Terminal/ })); });
    const pane = () => Object.values(native.sessions)[0]!;
    await waitFor(() => expect(pane().remoteFailure).toMatchObject({ holder: "Studio", takeover: true }));
    const shown = () => <TerminalPane session={pane()} active onReconnect={native.reconnect!} onOpenNewShell={native.openNewShell!}
      onRefreshSessionIdentity={native.refresh!} />;
    const view = render(shown());
    const notice = within(view.container);
    await act(async () => { fireEvent.click(notice.getByRole("button", { name: "Use here" })); });
    await waitFor(() => expect(pane().lifecycle).toBe("exited"));
    view.rerender(shown());
    expect(notice.getByRole("heading")).toHaveTextContent(heading);
    expect(notice.queryByRole("button", { name: "Use here" })).toBeNull();
    expect(native.retryPairedSession).toHaveBeenCalledTimes(1);
  });
  it.each([
    ["is carried to the session its machine restored the pane as", 0, false, true],
    ["leaves the restored session to a user who took it in between", 5, false, false],
    ["ends when the user types in the pane", 0, true, false],
  ])("a Use here press on an SSH pane %s", async (_what, takenGeneration, types, carried) => {
    const heldByStudio = (taken: number): import("./lib/types").PairedSessionStatus => ({ state: "disconnected", generation: 0,
      failure: { kind: "disconnected", message: "CONTROL_CONFLICT", holder: "Studio", takeover: true, takenGeneration: taken } });
    const statuses: Record<string, import("./lib/types").PairedSessionStatus> = {
      "daemon-session:old": heldByStudio(0), "daemon-session:restored": heldByStudio(takenGeneration),
    };
    native.getTerminalRemoteStatus.mockImplementation(async (id) => ({ type: "remoteSessionDetailsOk", details: null, legacyDirectSsh: false, paired: statuses[id]! }));
    native.retryTerminalRemoteSession.mockResolvedValue({ type: "retryRemoteSessionOk" });
    // The machine restarted: the press names the session it replaced.
    native.retryPairedSession.mockImplementation(async ({ backendSessionId }) => {
      statuses[backendSessionId] = backendSessionId === "daemon-session:old"
        ? { state: "expired", generation: 0, failure: { kind: "expired", message: "SESSION_NOT_FOUND" },
            replacement: { sessionId: "daemon-session:restored", daemonEpoch: "8", incarnation: "life-2" } }
        : { state: "connected", generation: 1, failure: null };
      return { admitted: true, ownerUnavailable: false, staleTuple: false, blocked: false, affirmativeExit: false, actorIdentity: null };
    });
    native.spawnTerminalDetailed.mockResolvedValueOnce({ sessionId: "daemon-session:old", daemonEpoch: "7",
      session: { sessionId: "daemon-session:old", incarnation: "life", cwd: remote.repoRoot, cols: 80, rows: 24, running: true } });
    seed([remote]);
    await mount();
    native.isTauriRuntime.mockReturnValue(true);
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: /New Terminal/ })); });
    const pane = () => Object.values(native.sessions)[0]!;
    await waitFor(() => expect(pane().remoteFailure).toMatchObject({ holder: "Studio", takeover: true }));
    const results: string[] = [];
    const press = native.refresh as unknown as import("react").ComponentProps<typeof TerminalPane>["onRefreshSessionIdentity"];
    await act(async () => { press!(pane().id, (result) => results.push(result.kind), undefined, true); });
    await waitFor(() => expect(results).toEqual(["pending", "cancelled"]));
    if (types) await act(async () => { fireEvent.keyDown(screen.getByTestId("active-pane"), { key: "a" }); });

    await act(async () => { native.remoteStatusHandler!({ sessionId: "daemon-session:old", state: "expired", generation: 0,
      failure: { kind: "expired", message: "SESSION_NOT_FOUND" }, replayGap: null }); });
    await waitFor(() => expect(pane().backendSessionId).toBe("daemon-session:restored"));
    if (carried) await waitFor(() => expect(pane()).toMatchObject({ remoteConnectionState: "connected", remoteFailure: null }));
    else await waitFor(() => expect(pane().remoteFailure).toMatchObject({ takenGeneration }));
    await waitFor(() => expect(native.retryPairedSession.mock.calls.map(([request]) => [request.backendSessionId, request.takeover])).toEqual([
      ["daemon-session:old", true], ...(carried ? [["daemon-session:restored", true]] : []),
    ]));
  });
  it("suppresses a cancelled SSH Retry callback and cancels when its owner tuple changes", async () => {
    seed([remote]);
    await mount();
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: /New Terminal/ })); });
    const snapshot = (await import("./state/workspaceSnapshotCache")).getWorkspaceSnapshot(remote.workspaceId)!;
    const retained = Object.values(snapshot.sessions)[0];
    const retry = deferred<{ type: string }>();
    native.retryTerminalRemoteSession.mockReturnValue(retry.promise);
    const cancelledResults: import("./state/workspaceStore").LocalRecoveryAdmissionResult[] = [];
    let cancel!: () => void;
    await act(async () => { cancel = native.refresh!(retained.id, result => cancelledResults.push(result)); });
    cancel();
    await act(async () => { retry.resolve({ type: "retryRemoteSessionOk" }); await retry.promise; });
    await act(async () => { if (native.remoteStatusHandler) native.remoteStatusHandler({ sessionId: retained.backendSessionId!, state: "connected", generation: 5, failure: null, replayGap: null }); });
    expect(cancelledResults).toEqual([{ kind: "pending" }]);

    const reboundRetry = deferred<{ type: string }>();
    native.retryTerminalRemoteSession.mockReturnValue(reboundRetry.promise);
    const reboundResults: import("./state/workspaceStore").LocalRecoveryAdmissionResult[] = [];
    native.refresh!(retained.id, result => reboundResults.push(result));
    await act(async () => {
      await appRebindHandler!(retained.id, retained.backendSessionId!, retained.cwd, "new-epoch");
    });
    await act(async () => { reboundRetry.resolve({ type: "retryRemoteSessionOk" }); await reboundRetry.promise; });
    await act(async () => { native.remoteStatusHandler!({ sessionId: retained.backendSessionId!, state: "connected", generation: 6, failure: null, replayGap: null }); });
    expect(reboundResults).toEqual([{ kind: "pending" }, { kind: "cancelled" }]);
    expect(native.remoteStatusHandler).toBeNull();
  });
  it("creates a new request when owner tuple changes and rejects old operation with RECOVERY_OWNER_CHANGED", async () => {
    seed([remote]);
    await mount();
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: /New Terminal/ })); });
    const snapshot = (await import("./state/workspaceSnapshotCache")).getWorkspaceSnapshot(remote.workspaceId)!;
    const retained = Object.values(snapshot.sessions)[0];
    const retry = deferred<{ type: string }>();
    native.retryTerminalRemoteSession.mockReturnValue(retry.promise);

    let first!: Promise<void>;
    act(() => { first = native.reconnect!(retained.id); });
    const firstError = first.catch(err => err);

    await act(async () => {
      await appRebindHandler!(retained.id, retained.backendSessionId!, retained.cwd, "epoch-mutated");
    });

    let second!: Promise<void>;
    act(() => { second = native.reconnect!(retained.id); });
    expect(second).not.toBe(first);
    const secondOutcome = second.then(() => "ok", err => err);

    await act(async () => { retry.resolve({ type: "retryRemoteSessionOk" }); await retry.promise; });
    await act(async () => {
      if (native.remoteStatusHandler) {
        native.remoteStatusHandler({ sessionId: retained.backendSessionId!, state: "connected", generation: 10, failure: null, replayGap: null });
      }
    });

    expect(await firstError).toMatchObject({ code: "RECOVERY_OWNER_CHANGED" });
    expect(await secondOutcome).toBe("ok");
  });
  it("preserves rebound SSH owner operation when earlier captured cancel is invoked and resolves ready", async () => {
    seed([remote]);
    await mount();
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: /New Terminal/ })); });
    const snapshot = (await import("./state/workspaceSnapshotCache")).getWorkspaceSnapshot(remote.workspaceId)!;
    const retained = Object.values(snapshot.sessions)[0];
    const oldRetry = deferred<{ type: string }>();
    const newRetry = deferred<{ type: string }>();
    native.retryTerminalRemoteSession
      .mockReturnValueOnce(oldRetry.promise)
      .mockReturnValueOnce(newRetry.promise);

    let oldReconnect!: Promise<void>;
    act(() => { oldReconnect = native.reconnect!(retained.id); });
    const oldOutcome = oldReconnect.catch(err => err);

    const oldResults: import("./state/workspaceStore").LocalRecoveryAdmissionResult[] = [];
    let oldCancel!: () => void;
    await act(async () => {
      oldCancel = native.refresh!(retained.id, res => oldResults.push(res));
    });
    expect(oldResults).toEqual([{ kind: "pending" }]);

    await act(async () => {
      await appRebindHandler!(retained.id, retained.backendSessionId!, retained.cwd, "epoch-rebound");
    });

    let newReconnect!: Promise<void>;
    act(() => { newReconnect = native.reconnect!(retained.id); });
    const newOutcome = newReconnect.then(() => "ok", err => err);

    const newResults: import("./state/workspaceStore").LocalRecoveryAdmissionResult[] = [];
    await act(async () => {
      native.refresh!(retained.id, res => newResults.push(res));
    });
    expect(newResults).toEqual([{ kind: "pending" }]);

    oldCancel();

    await act(async () => {
      oldRetry.resolve({ type: "retryRemoteSessionOk" });
      await oldRetry.promise;
    });
    await act(async () => {
      newRetry.resolve({ type: "retryRemoteSessionOk" });
      await newRetry.promise;
    });

    expect(native.remoteStatusHandler).not.toBeNull();
    await act(async () => {
      native.remoteStatusHandler!({
        sessionId: retained.backendSessionId!,
        state: "connected",
        generation: 7,
        failure: null,
        replayGap: null,
      });
    });

    // A pane disposing its refresh no longer cancels the button's wait; the old tuple ends
    // because its owner was rebound.
    expect(await oldOutcome).toMatchObject({ code: "RECOVERY_OWNER_CHANGED" });
    expect(oldResults).toEqual([{ kind: "pending" }]);
    expect(await newOutcome).toBe("ok");
    expect(newResults.at(-1)).toMatchObject({
      kind: "ready",
      session: {
        id: retained.id,
        backendSessionId: retained.backendSessionId,
        daemonEpoch: "epoch-rebound",
        remoteConnectionState: "connected",
        remoteGeneration: 7,
      },
    });
    expect(native.spawnTerminalDetailed).toHaveBeenCalledTimes(1);
  });
  it("keeps the Reconnect SSH wait alive when a pane identity refresh on the same owner is disposed", async () => {
    seed([remote]);
    await mount();
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: /New Terminal/ })); });
    const retained = Object.values((await import("./state/workspaceSnapshotCache")).getWorkspaceSnapshot(remote.workspaceId)!.sessions)[0];
    const retry = deferred<{ type: string }>();
    native.retryTerminalRemoteSession.mockReturnValue(retry.promise);
    let reconnect!: Promise<void>;
    let disposePane!: () => void;
    await act(async () => {
      disposePane = native.refresh!(retained.id, () => undefined);
      reconnect = native.reconnect!(retained.id);
    });
    const outcome = reconnect.then(() => "ok", error => error);
    // The pane effect re-runs (state flip) and disposes its refresh while the button still waits.
    disposePane();
    await act(async () => { retry.resolve({ type: "retryRemoteSessionOk" }); await retry.promise; });
    await act(async () => { native.remoteStatusHandler!({ sessionId: retained.backendSessionId!, state: "connected", generation: 3, failure: null, replayGap: null }); });
    expect(await outcome).toBe("ok");
    expect(native.retryTerminalRemoteSession).toHaveBeenCalledTimes(1);
  });
  it("aborts before retryTerminalRemoteSession when cancelled during listener registration", async () => {
    seed([remote]);
    await mount();
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: /New Terminal/ })); });
    const snapshot = (await import("./state/workspaceSnapshotCache")).getWorkspaceSnapshot(remote.workspaceId)!;
    const retained = Object.values(snapshot.sessions)[0];

    const registration = deferred<() => void>();
    native.onTerminalRemoteStatus.mockReturnValueOnce(registration.promise);
    native.retryTerminalRemoteSession.mockClear();

    const results: import("./state/workspaceStore").LocalRecoveryAdmissionResult[] = [];
    let cancel!: () => void;
    await act(async () => {
      cancel = native.refresh!(retained.id, res => results.push(res));
    });
    expect(results).toEqual([{ kind: "pending" }]);
    expect(native.retryTerminalRemoteSession).not.toHaveBeenCalled();

    cancel();

    const stopFn = vi.fn();
    await act(async () => {
      registration.resolve(stopFn);
      await registration.promise;
    });

    expect(native.retryTerminalRemoteSession).not.toHaveBeenCalled();
    expect(stopFn).toHaveBeenCalled();
  });
  it("shows progress throughout registration, restore, and first SSH tab creation", async () => {
    // Given an inactive remote root and independently controlled connection stages.
    seed([{ workspaceId: "local", repoRoot: remote.repoRoot, gitRoot: null }, remote]);
    localStorage.setItem(SIDEBAR_COLLAPSED_PROJECTS_STORAGE_KEY, "[]");
    await mount();
    const registration = deferred<RegisteredRemoteProject>();
    const restore = deferred<null>();
    const spawn = deferred<Awaited<ReturnType<typeof import("./lib/tauri").spawnTerminalDetailed>>>();
    native.registerRemoteProject.mockReturnValueOnce(registration.promise);
    native.loadSession.mockReturnValueOnce(restore.promise);
    native.spawnTerminalDetailed.mockReturnValueOnce(spawn.promise);

    // When the user selects the SSH root, each unresolved stage stays busy.
    await showWorktrees();
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: "Expand repo (build)" })); });
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: /repo build|\/srv\/repo SSH root/ })); });
    expect(screen.getByTestId("ssh-workspace-status")).toHaveAttribute("aria-busy", "true");
    expect(screen.queryByTestId("empty-workspace-view")).not.toBeInTheDocument();
    await act(async () => { registration.resolve(registered); await registration.promise; });
    expect(screen.getByTestId("ssh-workspace-status")).toHaveAttribute("aria-busy", "true");
    expect(screen.queryByTestId("empty-workspace-view")).not.toBeInTheDocument();
    await act(async () => { restore.resolve(null); await restore.promise; });
    expect(native.spawnTerminalDetailed).toHaveBeenCalledTimes(1);
    // First tab opens immediately in connecting state while spawn is in flight.
    expect(screen.queryByTestId("ssh-workspace-status")).not.toBeInTheDocument();
    expect(screen.queryByTestId("empty-workspace-view")).not.toBeInTheDocument();
    const pendingTabId = screen.getByTestId("active-tab").textContent;
    expect(pendingTabId).toBeTruthy();
    const pendingSession = Object.values(native.sessions)[0];
    expect(pendingSession).toMatchObject({ backendSessionId: null, lifecycle: "working", reconnectLifecycle: "spawning" });
    await act(async () => { spawn.resolve({ sessionId: "connected", daemonEpoch: "epoch", session: { sessionId: "connected", incarnation: "life:connected", cwd: remote.repoRoot, cols: 80, rows: 24, running: true } }); await spawn.promise; });

    // Then the same tab binds to the spawned session without an extra tab.
    expect(screen.queryByTestId("ssh-workspace-status")).not.toBeInTheDocument();
    expect(screen.getByTestId("active-tab").textContent).toBe(pendingTabId);
    expect(native.sessions[pendingSession.id]).toMatchObject({ backendSessionId: "connected", reconnectLifecycle: "idle" });
    expect(native.spawnTerminalDetailed).toHaveBeenCalledTimes(1);
  });

  it("opens a connecting tab immediately for manual first-tab creation and allows inline retry after failure", async () => {
    seed([remote]);
    await mount();
    expect(screen.getByTestId("empty-workspace-view")).toBeInTheDocument();
    const spawn = deferred<Awaited<ReturnType<typeof import("./lib/tauri").spawnTerminalDetailed>>>();
    native.spawnTerminalDetailed.mockReturnValueOnce(spawn.promise);
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: "New Terminal" })); });
    expect(screen.queryByTestId("empty-workspace-view")).not.toBeInTheDocument();
    expect(screen.queryByTestId("ssh-workspace-status")).not.toBeInTheDocument();
    const tabId = screen.getByTestId("active-tab").textContent;
    expect(tabId).toBeTruthy();
    const pendingSession = Object.values(native.sessions)[0];
    expect(pendingSession).toMatchObject({ backendSessionId: null, lifecycle: "working", reconnectLifecycle: "spawning" });
    await act(async () => {
      spawn.reject({ code: "SSH_CONNECT_FAILED", message: "Connection refused" });
      await spawn.promise.catch(() => undefined);
    });
    expect(native.sessions[pendingSession.id]).toMatchObject({
      backendSessionId: null,
      lifecycle: "exited",
      reconnectLifecycle: "idle",
      recoveryState: { phase: "startFailed", reason: "Something went wrong. Try again." },
    });
    await act(async () => { await native.openNewShell!(pendingSession.id); });
    expect(screen.queryByTestId("ssh-workspace-status")).not.toBeInTheDocument();
    expect(screen.getByTestId("active-tab").textContent).toBe(tabId);
    expect(native.sessions[pendingSession.id].backendSessionId).toBeTruthy();
  });

  it("replaces registration failure with progress on explicit retry", async () => {
    seed([remote]);
    native.registerRemoteProject.mockRejectedValueOnce({ code: "SSH_CONNECT_FAILED", message: "Connection refused" });
    await mount();
    expect(screen.getByTestId("ssh-workspace-status")).toHaveAttribute("aria-busy", "false");
    const registration = deferred<RegisteredRemoteProject>();
    native.registerRemoteProject.mockReturnValueOnce(registration.promise);
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: "Retry connection" })); });
    expect(screen.getByTestId("ssh-workspace-status")).toHaveAttribute("aria-busy", "true");
    await act(async () => { registration.resolve(registered); await registration.promise; });
    expect(screen.queryByTestId("ssh-workspace-status")).not.toBeInTheDocument();
    expect(screen.getByTestId("empty-workspace-view")).toBeInTheDocument();
  });

  it("explains a silent SSH machine within 15 seconds and opens the project by itself once it answers", async () => {
    vi.useFakeTimers();
    seed([remote]);
    const silent = deferred<RegisteredRemoteProject>();
    native.registerRemoteProject.mockReturnValueOnce(silent.promise);
    await mount();
    const status = () => within(screen.getByTestId("ssh-workspace-status"));
    expect(status().queryByRole("button")).toBeNull();
    await act(async () => { await vi.advanceTimersByTimeAsync(15_000); });
    // The attempt is still running: only the text and the actions came early.
    expect(screen.getByTestId("ssh-workspace-status")).toHaveTextContent("build isn't answering yet");
    expect(status().getByRole("button", { name: "Retry connection" })).toBeEnabled();
    expect(native.registerRemoteProject).toHaveBeenCalledTimes(1);

    await act(async () => {
      silent.reject({ code: "IO_ERROR", message: "SSH operation timed out", details: { stage: "environment" } });
      await silent.promise.catch(() => undefined);
    });
    expect(screen.getByTestId("ssh-workspace-status")).toHaveTextContent("Reconnecting…");
    expect(screen.getByTestId("ssh-workspace-status")).toHaveAttribute("aria-busy", "true");
    expect(screen.getByTestId("ssh-workspace-status")).not.toHaveTextContent("IO_ERROR");
    await act(async () => { await vi.advanceTimersByTimeAsync(30_000); });
    expect(native.registerRemoteProject).toHaveBeenCalledTimes(2);
    expect(screen.queryByTestId("ssh-workspace-status")).not.toBeInTheDocument();
    expect(screen.getByTestId("empty-workspace-view")).toBeInTheDocument();
  });

  it.each(["retry", "settings"] as const)("offers working %s when SSH registration fails with saved tabs", async (action) => {
    // Given: an SSH project with a retained tab, parked while a local project is selected.
    seed([remote, { workspaceId: "local", repoRoot: "/local", gitRoot: null }]);
    await mount();
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: "New Terminal" })); });
    const savedTab = screen.getByTestId("active-tab").textContent;
    await act(async () => { native.remoteSelection?.({ workspaceId: "local" }); });
    native.registerRemoteProject.mockRejectedValueOnce({ code: "SSH_CONNECT_FAILED", message: "Connection refused" });
    await act(async () => { native.remoteSelection?.({ workspaceId: remote.workspaceId }); });
    const banner = await screen.findByTestId("remote-registration-error");
    expect(banner).toHaveAttribute("role", "alert");
    expect(banner).toHaveTextContent("Ferryx couldn't open this project on build.");
    expect(banner).not.toHaveTextContent("Connection refused");
    expect(banner).not.toHaveTextContent("SSH_CONNECT_FAILED");
    expect(screen.getByTestId("active-tab").textContent).toBe(savedTab);
    expect(screen.queryByTestId("ssh-workspace-status")).not.toBeInTheDocument();
    const attempts = native.registerRemoteProject.mock.calls.length;

    // When: the user invokes the toast action.
    await act(async () => {
      fireEvent.click(within(banner).getByRole("button", { name: action === "retry" ? "Retry" : "Open Remote Settings" }));
      if (action === "settings") await import("./components/SettingsDialog");
    });

    // Then: retry registers the same remote root, or settings targets that SSH machine.
    if (action === "retry") {
      expect(native.registerRemoteProject).toHaveBeenCalledTimes(attempts + 1);
      expect(native.registerRemoteProject).toHaveBeenLastCalledWith({ workspaceId: remote.workspaceId, hostId: "build", repoPath: remote.repoRoot });
      await waitFor(() => expect(screen.queryByTestId("remote-registration-error")).not.toBeInTheDocument());
      expect(screen.getByTestId("active-tab").textContent).toBe(savedTab);
    } else {
      expect(screen.getByTestId("settings-section")).toHaveTextContent("remote");
      expect(JSON.parse(screen.getByTestId("settings-remote-context").textContent ?? "null")).toEqual({ page: "machines", filter: "ssh", machine: { kind: "ssh", hostId: "build" } });
    }
  });

  it.each(["retry", "settings"] as const)("offers working %s when paired project registration fails", async (action) => {
    // Given: paired support is enabled, but refreshing the owning daemon's worktrees fails.
    const paired: RegisteredProject = { workspaceId: `daemon:${"a".repeat(64)}`, repoRoot: "/srv/paired", gitRoot: null,
      target: { kind: "pairedDaemon", hostId: "https://relay.example/host/paired" }, remoteWorkspaceId: "paired-root" };
    remoteHostStore.setState(state => ({ ...state, nativeStatus: "ready", machineFeaturesEnabled: true }));
    seed([paired]);
    native.listPairedProjectWorktrees.mockRejectedValue({ code: "PAIRED_HOST_UNAVAILABLE", message: "Machine offline" });
    await mount();
    const banner = await screen.findByTestId("remote-registration-error");
    expect(banner).toHaveAttribute("role", "alert");
    expect(banner).toHaveTextContent("https://relay.example/host/paired isn't answering");
    expect(banner).not.toHaveTextContent("PAIRED_HOST_UNAVAILABLE");
    const attempts = native.listPairedProjectWorktrees.mock.calls.length;
    native.listPairedProjectWorktrees.mockResolvedValue([]);

    // When: the user invokes the toast action.
    await act(async () => {
      fireEvent.click(within(banner).getByRole("button", { name: action === "retry" ? "Retry" : "Open Remote Settings" }));
      if (action === "settings") await import("./components/SettingsDialog");
    });

    // Then: retry refreshes the paired project without local registration, or opens paired machines.
    if (action === "retry") {
      expect(native.listPairedProjectWorktrees.mock.calls.length).toBeGreaterThan(attempts);
      expect(native.listPairedProjectWorktrees).toHaveBeenLastCalledWith(expect.objectContaining({ workspaceId: paired.workspaceId, target: paired.target }));
      await waitFor(() => expect(screen.queryByTestId("remote-registration-error")).not.toBeInTheDocument());
      expect(native.registerProject).not.toHaveBeenCalled();
      expect(native.registerRemoteProject).not.toHaveBeenCalled();
    } else {
      expect(screen.getByTestId("settings-section")).toHaveTextContent("remote");
      expect(JSON.parse(screen.getByTestId("settings-remote-context").textContent ?? "null")).toEqual({ page: "machines", filter: "paired" });
    }
  });

  it("auto-clears paired registration error toast only on authoritative focus recovery (not null)", async () => {
    const paired: RegisteredProject = { workspaceId: `daemon:${"a".repeat(64)}`, repoRoot: "/srv/paired", gitRoot: null,
      target: { kind: "pairedDaemon", hostId: "https://relay.example/host/paired" }, remoteWorkspaceId: "paired-root" };
    remoteHostStore.setState(state => ({ ...state, nativeStatus: "ready", machineFeaturesEnabled: true }));
    seed([paired]);
    native.listPairedProjectWorktrees.mockRejectedValue({ code: "PAIRED_HOST_UNAVAILABLE", message: "Machine offline" });
    await mount();
    expect(await screen.findByTestId("remote-registration-error")).toHaveTextContent("https://relay.example/host/paired isn't answering");

    // Non-authoritative null must NOT clear the error toast.
    native.listPairedProjectWorktrees.mockResolvedValue(null);
    await act(async () => {
      window.dispatchEvent(new Event("focus"));
    });
    expect(screen.getByTestId("remote-registration-error")).toHaveTextContent("https://relay.example/host/paired isn't answering");

    // Authoritative list clears the toast cleanly.
    native.listPairedProjectWorktrees.mockResolvedValue([]);
    await act(async () => {
      window.dispatchEvent(new Event("focus"));
    });
    await waitFor(() => expect(screen.queryByTestId("remote-registration-error")).not.toBeInTheDocument());
  });

  it("honors Dismiss on paired registration error across focus refreshes until workspace re-entry", async () => {
    const paired: RegisteredProject = { workspaceId: `daemon:${"a".repeat(64)}`, repoRoot: "/srv/paired", gitRoot: null,
      target: { kind: "pairedDaemon", hostId: "https://relay.example/host/paired" }, remoteWorkspaceId: "paired-root" };
    remoteHostStore.setState(state => ({ ...state, nativeStatus: "ready", machineFeaturesEnabled: true }));
    seed([paired, { workspaceId: "local", repoRoot: "/local", gitRoot: null }]);
    native.listPairedProjectWorktrees.mockRejectedValue({ code: "PAIRED_HOST_UNAVAILABLE", message: "Machine offline" });
    await mount();
    const banner = await screen.findByTestId("remote-registration-error");

    await act(async () => {
      fireEvent.click(within(banner).getByRole("button", { name: "Dismiss" }));
    });
    await waitFor(() => expect(screen.queryByTestId("remote-registration-error")).not.toBeInTheDocument());

    const callsBeforeFocus = native.listPairedProjectWorktrees.mock.calls.length;
    await act(async () => {
      window.dispatchEvent(new Event("focus"));
    });
    expect(native.listPairedProjectWorktrees.mock.calls.length).toBe(callsBeforeFocus);
    expect(screen.queryByTestId("remote-registration-error")).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Copy" })).not.toBeInTheDocument();

    // Switching away and back resets dismissed state so the error can surface again.
    await act(async () => { native.remoteSelection?.({ workspaceId: "local" }); });
    await act(async () => { native.remoteSelection?.({ workspaceId: paired.workspaceId }); });
    expect(await screen.findByTestId("remote-registration-error")).toHaveTextContent("https://relay.example/host/paired isn't answering");
  });

  it("opens the SSH machine settings from the full-pane registration error", async () => {
    // Given: SSH registration failed before any tab was created.
    seed([remote]);
    native.registerRemoteProject.mockRejectedValueOnce({ code: "SSH_CONNECT_FAILED", message: "Connection refused" });
    await mount();

    // When: the user takes SshWorkspaceStatus's settings action.
    await act(async () => {
      fireEvent.click(within(screen.getByTestId("ssh-workspace-status")).getByRole("button", { name: "Open SSH Settings" }));
      await import("./components/SettingsDialog");
    });

    // Then: App's onOpenSettings callback opens the failing machine's remote settings.
    expect(screen.getByTestId("settings-section")).toHaveTextContent("remote");
    expect(JSON.parse(screen.getByTestId("settings-remote-context").textContent ?? "null")).toEqual({ page: "machines", filter: "ssh", machine: { kind: "ssh", hostId: "build" } });
  });

  it("does not save over a session file it cannot read, and says so", async () => {
    seed([{ workspaceId: "local", repoRoot: "/local", gitRoot: null }]);
    native.loadSession.mockRejectedValue({ code: "IO_ERROR", message: "locked" });
    await mount();
    await act(async () => { await native.closeGuard!(); });
    expect(native.saveSession).not.toHaveBeenCalled();
    expect(await screen.findByText(/saved layout could not be read/)).toBeInTheDocument();

    native.loadSession.mockResolvedValue(null);
    await act(async () => { await native.closeGuard!(); });
    expect(native.saveSession).toHaveBeenCalled();
  });

  describe("startup with a project on a paired machine", () => {
    const paired: RegisteredProject = { workspaceId: `daemon:${"a".repeat(64)}`, repoRoot: "/srv/paired", gitRoot: null,
      target: { kind: "pairedDaemon", hostId: "host-a" }, remoteWorkspaceId: "paired-root" };
    const run = { pairedHosts: vi.fn(), secondary: vi.fn() };
    let stop: () => void;
    /** Starts the bootstraps as main.tsx does; the inventory answers with `nativeStatus`. */
    function start(nativeStatus: "ready" | "unavailable") {
      resetStartupSettledForTests({ reveal: async () => undefined, scheduleFrame: () => undefined });
      run.pairedHosts.mockImplementation(() =>
        remoteHostStore.setState((state) => ({ ...state, nativeStatus, machineFeaturesEnabled: nativeStatus === "ready" })));
      stop = scheduleStartupBootstraps(run);
    }
    // clearAllMocks keeps the inventory answer an earlier case gave.
    beforeEach(() => { stop = () => undefined; run.pairedHosts.mockReset(); });
    afterEach(() => { stop(); cleanup(); resetStartupSettledForTests(); });

    it.each([
      ["lists its worktrees", async (): Promise<Worktree[] | null> => [{ workspaceId: paired.workspaceId, path: "/srv/paired", head: "", branch: "main", bare: false, detached: false, locked: null, prunable: null }], "first-meaningful-paint"],
      ["cannot be reached", async (): Promise<Worktree[] | null> => null, "first-meaningful-paint"],
      ["does not know the project", async (): Promise<Worktree[] | null> => { throw { code: "PROJECT_NOT_FOUND", message: "Alpha has no such project." }; }, "boot-error"],
    ] as const)("settles when the machine %s", async (_case, listing, reason) => {
      native.listPairedProjectWorktrees.mockImplementation(listing);
      seed([paired]);
      start("ready");
      await mount();
      await waitFor(() => expect(getStartupSettledSnapshot().reason).toBe(reason));
      expect(run.pairedHosts).toHaveBeenCalledTimes(1);
      expect(run.secondary).toHaveBeenCalledTimes(1);
      if (reason === "boot-error") {
        const banner = await screen.findByTestId("remote-registration-error");
        expect(banner).toHaveTextContent("Ferryx couldn't open this project on host-a.");
        expect(banner).not.toHaveTextContent("Alpha has no such project.");
      }
    });

    it("settles when the paired inventory cannot be read", async () => {
      seed([paired]);
      start("unavailable");
      await mount();
      await waitFor(() => expect(getStartupSettledSnapshot().reason).toBe("boot-error"));
      expect(run.secondary).toHaveBeenCalledTimes(1);
    });

    const pairedRow = (path: string): Worktree => ({
      workspaceId: paired.workspaceId, path, head: "", branch: "main", bare: false, detached: false, locked: null, prunable: null,
    });
    const feature = "/srv/paired/.ferryx-worktrees/paired-root/feature";
    /** A saved session with one pane in the project's root and one parked in its second worktree. */
    function savePanes() {
      const pane = (id: string, worktreePath: string) => ({ localSessionId: id, backendSessionId: `proxy-${id}`, worktreePath,
        cwd: worktreePath, createdAt: 1, daemonEpoch: "epoch", incarnation: `life-${id}` });
      const layout = (id: string) => ({ splitMode: "none", primaryTabId: `tab-${id}`, secondaryTabId: null, activeTabId: `tab-${id}`,
        tabs: [{ id: `tab-${id}`, label: id, sessionId: id, kind: "terminal" as const }] });
      const saved: PersistedWorkspaceSession = { version: 2, timestamp: 1, activeWorkspaceId: paired.workspaceId, workspaces: {
        [paired.workspaceId]: { activeWorktreePath: "/srv/paired", workspaceId: paired.workspaceId, repoRoot: "/srv/paired",
          target: paired.target, remoteWorkspaceId: "paired-root",
          worktrees: ["/srv/paired", feature].map((path) => ({ path, branch: "main", head: "HEAD", isMain: path !== feature, isLocked: false })),
          terminalSessions: { root: pane("root", "/srv/paired"), feature: pane("feature", feature) },
          layout: layout("root"), worktreeLayouts: { [feature]: layout("feature") } },
      } };
      native.loadSession.mockResolvedValue(saved);
    }
    const setHost = (online: boolean) => remoteHostStore.setState((state) => ({ ...state, nativeStatus: "ready", machineFeaturesEnabled: true,
      hosts: { "host-a": { hostId: "host-a", machineId: "machine-a", generation: "1", name: "Alpha", address: "", transport: "relay",
        authStatus: "paired", grantScope: "machine", online } } }));
    const sessionIds = () => Object.keys(getWorkspaceSnapshot(paired.workspaceId)?.sessions ?? {}).sort();

    it.each([["is offline", false], ["does not have the project ready", true]] as const)(
      "keeps the panes of every worktree while the machine %s and the window is focused", async (_case, online) => {
        savePanes();
        native.listPairedProjectWorktrees.mockResolvedValue(null);
        setHost(online);
        seed([paired]);
        await mount();
        await waitFor(() => expect(sessionIds()).toEqual(["feature", "root"]));

        const before = native.listPairedProjectWorktrees.mock.calls.length;
        await act(async () => { fireEvent.focus(window); });
        await waitFor(() => expect(native.listPairedProjectWorktrees.mock.calls.length).toBeGreaterThan(before));

        // The next listing that names worktrees proves that the one before it was settled.
        const added = "/srv/paired/.ferryx-worktrees/paired-root/added";
        native.listPairedProjectWorktrees.mockResolvedValue(["/srv/paired", feature, added].map(pairedRow));
        // The machine coming online lists again by itself; a project becoming ready is seen on focus.
        await act(async () => { if (online) fireEvent.focus(window); else setHost(true); });
        await waitFor(() => expect(getWorkspaceSnapshot(paired.workspaceId)?.worktrees.map((row) => row.path)).toEqual(["/srv/paired", feature, added]));
        expect(sessionIds()).toEqual(["feature", "root"]);
        expect(getWorkspaceSnapshot(paired.workspaceId)?.worktreeLayouts?.[feature]?.tabs.map((tab) => tab.id)).toEqual(["tab-feature"]);
        expect(native.closeTerminal).not.toHaveBeenCalled();
      });

    it("opens the project with its panes when the machine answers after the startup deadline", async () => {
      savePanes();
      native.listPairedProjectWorktrees.mockResolvedValue(["/srv/paired", feature].map(pairedRow));
      resetStartupSettledForTests({ reveal: async () => undefined, scheduleFrame: () => undefined });
      stop = scheduleStartupBootstraps(run);
      seed([paired]);
      await mount();
      await act(async () => { markStartupSettled("deadline"); });
      expect(getStartupSettledSnapshot().reason).toBe("deadline");
      expect(sessionIds()).toEqual([]);

      await act(async () => { setHost(true); });
      await waitFor(() => expect(sessionIds()).toEqual(["feature", "root"]));
      expect(await screen.findByTestId("active-tab")).toHaveTextContent("tab-root");
      expect(native.closeTerminal).not.toHaveBeenCalled();
    });

    it("explains a silent machine within 15 seconds and opens the project when the machine is back", async () => {
      vi.useFakeTimers();
      const silent = deferred<Worktree[] | null>();
      // The sidebar lists the project as well as the view, so every listing has to stay unanswered.
      native.listPairedProjectWorktrees.mockReturnValue(silent.promise);
      setHost(true);
      seed([paired]);
      await mount();
      await act(async () => { await vi.advanceTimersByTimeAsync(15_000); });
      const status = () => screen.getByTestId("paired-workspace-status");
      expect(status()).toHaveTextContent("host-a isn't answering yet");
      expect(within(status()).getByRole("button", { name: "Retry connection" })).toBeEnabled();

      await act(async () => {
        reachability.set("offline");
        silent.reject({ code: "TIMEOUT", message: "TIMEOUT" });
        await vi.advanceTimersByTimeAsync(0);
      });
      expect(status()).toHaveTextContent("Reconnecting…");
      expect(status()).toHaveAttribute("aria-busy", "true");
      expect(status()).not.toHaveTextContent("TIMEOUT");

      native.listPairedProjectWorktrees.mockResolvedValue([pairedRow("/srv/paired")]);
      await act(async () => { reachability.set("online"); await vi.advanceTimersByTimeAsync(0); });
      expect(screen.queryByTestId("paired-workspace-status")).not.toBeInTheDocument();
      expect(screen.getByTestId("empty-workspace-view")).toBeInTheDocument();
    });

    /** Advances the clock; a toast that this render asked for needs further turns to be drawn or taken away. */
    const passTime = async (ms: number) => {
      await act(async () => { await vi.advanceTimersByTimeAsync(ms); });
      for (let turn = 0; turn < 3; turn += 1) await act(async () => { await vi.advanceTimersByTimeAsync(250); });
    };

    it("shows a restored pane as reconnecting until the machine answers, whatever the local proxy last said", async () => {
      savePanes();
      // Saved panes are on screen only once the project is open; a machine not seen online yet lets it open unasked.
      native.listPairedProjectWorktrees.mockResolvedValue(null);
      setHost(false);
      seed([paired]);
      await mount();
      await waitFor(() => expect(sessionIds()).toContain("root"));

      vi.useFakeTimers();
      const silent = deferred<Worktree[] | null>();
      native.listPairedProjectWorktrees.mockReturnValue(silent.promise);
      await act(async () => { setHost(true); });
      await passTime(100);
      const saved = getWorkspaceSnapshot(paired.workspaceId)!.sessions.root!;
      expect(saved.backendSessionId).toBe("proxy-root");
      // The local daemon still holds the proxy of the last run and calls it attached.
      const attached = { ...saved, lifecycle: "running" as const, remoteConnectionState: "connected" as const };
      const pane = render(<TerminalPane session={attached} active />);
      await act(async () => { await vi.advanceTimersByTimeAsync(OUTAGE_NOTICE_GRACE_MS); });
      expect(within(pane.container).queryAllByText(/^Reconnecting/)).not.toHaveLength(0);

      await act(async () => { silent.resolve([pairedRow("/srv/paired"), pairedRow(feature)]); });
      await passTime(100);
      expect(within(pane.container).queryAllByText(/^Reconnecting/)).toHaveLength(0);
    });

    it("explains a silent machine within 15 seconds beside the saved tabs", async () => {
      savePanes();
      // The machine is not seen online yet, so the project opens with its tabs before it is asked.
      native.listPairedProjectWorktrees.mockResolvedValue(null);
      setHost(false);
      seed([paired]);
      await mount();
      await waitFor(() => expect(screen.getByTestId("active-tab")).toHaveTextContent("tab-root"));

      vi.useFakeTimers();
      const silent = deferred<Worktree[] | null>();
      native.listPairedProjectWorktrees.mockReturnValue(silent.promise);
      await act(async () => { setHost(true); });
      await passTime(8_000);
      expect(screen.queryByTestId("remote-registration-error")).not.toBeInTheDocument();
      await passTime(5_000);
      const notice = screen.getByTestId("remote-registration-error");
      expect(notice).toHaveTextContent("host-a isn't answering yet. Ferryx is still trying.");
      expect(within(notice).getByRole("button", { name: "Retry" })).toBeEnabled();
      expect(screen.getByTestId("active-tab")).toHaveTextContent("tab-root");

      await act(async () => { silent.resolve([pairedRow("/srv/paired"), pairedRow(feature)]); });
      await passTime(1_000);
      expect(screen.queryByTestId("remote-registration-error")).not.toBeInTheDocument();
    });

    it("keeps explaining a listing that still waits when an older one ends first", async () => {
      savePanes();
      native.listPairedProjectWorktrees.mockResolvedValue(null);
      setHost(true);
      seed([{ workspaceId: "local", repoRoot: "/local", gitRoot: null }, paired], paired.workspaceId);
      await mount();
      await waitFor(() => expect(screen.getByTestId("active-tab")).toHaveTextContent("tab-root"));

      vi.useFakeTimers();
      const select = (workspaceId: string) => act(async () => {
        native.remoteSelection!({ workspaceId });
        await vi.advanceTimersByTimeAsync(0);
      });
      const listAgain = () => act(async () => { fireEvent.focus(window); await vi.advanceTimersByTimeAsync(0); });
      const older = deferred<Worktree[] | null>();
      native.listPairedProjectWorktrees.mockReturnValue(older.promise);
      await listAgain();
      // Leaving the project and coming back lists it anew while the older listing still waits.
      await select("local");
      native.listPairedProjectWorktrees.mockResolvedValue(null);
      await select(paired.workspaceId);
      const newer = deferred<Worktree[] | null>();
      native.listPairedProjectWorktrees.mockReturnValue(newer.promise);
      await listAgain();
      await passTime(11_000);
      expect(screen.getByTestId("remote-registration-error")).toHaveTextContent("host-a isn't answering yet");

      await act(async () => { older.resolve(null); });
      await passTime(1_000);
      expect(screen.getByTestId("remote-registration-error")).toHaveTextContent("host-a isn't answering yet");
      await act(async () => { newer.resolve(null); });
      await passTime(1_000);
      expect(screen.queryByTestId("remote-registration-error")).not.toBeInTheDocument();
    });

    it("keeps the paired bootstraps behind the restore of a local project", async () => {
      const saved = deferred<null>();
      native.loadSession.mockReturnValueOnce(saved.promise);
      seed([{ workspaceId: "local", repoRoot: "/local", gitRoot: null }, paired], "local");
      start("ready");
      await mount();
      await waitFor(() => expect(native.loadSession).toHaveBeenCalled());
      expect(run.pairedHosts).not.toHaveBeenCalled();

      await act(async () => { saved.resolve(null); await saved.promise; });
      await waitFor(() => expect(run.pairedHosts).toHaveBeenCalledTimes(1));
      expect(getStartupSettledSnapshot().reason).toBe("first-meaningful-paint");
    });
  });

  it("says so when a New Terminal is discarded because the workspace changed mid-spawn", async () => {
    // Given: two local projects, and a spawn for the first that is still in flight.
    seed([{ workspaceId: "local", repoRoot: "/local", gitRoot: null }, { workspaceId: "other", repoRoot: "/other", gitRoot: null }]);
    await mount();
    const spawn = deferred<Awaited<ReturnType<typeof import("./lib/tauri").spawnTerminalDetailed>>>();
    native.spawnTerminalDetailed.mockReturnValueOnce(spawn.promise);
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: "New Terminal" })); });

    // When: the user switches project before the spawn returns, so the new tab is discarded.
    await showWorktrees();
    await selectProjectRoot("other", "other", "other");
    await act(async () => {
      spawn.resolve({ sessionId: "late", daemonEpoch: "epoch", session: { sessionId: "late", incarnation: "life:late", cwd: "/local", cols: 80, rows: 24, running: true } });
      await spawn.promise;
    });

    // Then: the discard is reported instead of silently producing no terminal.
    expect(toastMocks.warning).toHaveBeenCalledWith(expect.stringContaining("workspace changed"));
  });

  it("opens the first terminal of a local project selected while its saved layout is still loading", async () => {
    seed([{ workspaceId: "local", repoRoot: "/local", gitRoot: null }]);
    const saved = deferred<null>();
    native.loadSession.mockReturnValueOnce(saved.promise);
    await mount();
    await waitFor(() => expect(native.loadSession).toHaveBeenCalled());
    await act(async () => { native.remoteSelection!({ workspaceId: "local" }); });
    expect(native.spawnTerminalDetailed).not.toHaveBeenCalled();

    await act(async () => { saved.resolve(null); await saved.promise; });
    await waitFor(() => expect(native.spawnTerminalDetailed).toHaveBeenCalledTimes(1));
    expect(await screen.findByTestId("active-tab")).not.toBeEmptyDOMElement();
  });

  describe("a sidebar choice in a local project", () => {
    const managed = (slug: string) => `/other/.ferryx-worktrees/other/${slug}`;
    const row = (path: string, branch: string) =>
      ({ path, head: "", branch, bare: false, detached: false, locked: null, prunable: null });
    const clickRow = (name: string) => act(async () => {
      const rows = screen.getByRole("list", { name: "other worktrees" });
      fireEvent.click(within(rows).getByRole("button", { name: new RegExp(`^${name}\\b`) }));
    });
    const openedPaths = () => native.spawnTerminalDetailed.mock.calls
      .map(([request]) => request).filter((request) => request.workspaceId === "other").map((request) => request.cwd);
    const setOtherLayout = (status: "loading" | "restored") =>
      act(async () => { setWorkspaceRestoreStatus("other", status); });

    /** Two local projects, and a terminal opened in the second one's bravo worktree. */
    async function openBravo(gate: () => Promise<unknown> | undefined = () => undefined) {
      seed([{ workspaceId: "local", repoRoot: "/local", gitRoot: null }, { workspaceId: "other", repoRoot: "/other", gitRoot: "/other" }]);
      native.listWorktrees.mockImplementation(async (workspaceId: string) => workspaceId === "other"
        ? [row("/other", "main"), row(managed("bravo"), "ferryx/other/bravo"), row(managed("charlie"), "ferryx/other/charlie")] : []);
      native.registerProject.mockImplementation(async (request: { workspaceId: string; repoPath: string }) => {
        if (request.workspaceId === "other") await gate();
        return { workspaceId: request.workspaceId, repoRoot: request.repoPath, gitRoot: request.workspaceId === "other" ? "/other" : null };
      });
      await mount();
      await showWorktrees();
      const group = screen.getByRole("button", { name: /^(Expand|Collapse) other$/ });
      if (group.getAttribute("aria-expanded") !== "true") await act(async () => { fireEvent.click(group); });
      // A project shows its checkout row only, until its worktrees are asked for.
      const rows = screen.getByRole("list", { name: "other worktrees" });
      await act(async () => { fireEvent.click(within(rows).getByTestId("sidebar-worktrees-toggle")); });
      await clickRow("bravo");
      await waitFor(() => expect(openedPaths()).toEqual([managed("bravo")]));
      await waitFor(() => expect(getWorkspaceRestoreStatus("other")).toBe("restored"));
    }

    it("opens only the last worktree clicked while the saved layout is loading", async () => {
      await openBravo();
      await setOtherLayout("loading");
      await clickRow("main");
      await clickRow("charlie");
      expect(openedPaths()).toEqual([managed("bravo")]);

      await setOtherLayout("restored");
      await waitFor(() => expect(openedPaths()).toEqual([managed("bravo"), managed("charlie")]));
    });

    it("does not return to the queued worktree after a new terminal", async () => {
      await openBravo();
      await setOtherLayout("loading");
      await clickRow("charlie");
      await act(async () => { fireEvent.click(screen.getByRole("button", { name: "New remote tab" })); });
      await waitFor(() => expect(openedPaths()).toEqual([managed("bravo"), managed("bravo")]));

      await setOtherLayout("restored");
      expect(openedPaths()).toEqual([managed("bravo"), managed("bravo")]);
    });

    it("does not return to the queued worktree after a browser split", async () => {
      await openBravo();
      await setOtherLayout("loading");
      await clickRow("charlie");
      await act(async () => { fireEvent.click(screen.getByRole("button", { name: "Split with browser" })); });
      await waitFor(() => expect(screen.getByTestId("browser-pane-count")).not.toHaveTextContent(/^0$/));

      await setOtherLayout("restored");
      expect(openedPaths()).toEqual([managed("bravo")]);
    });

    it("stays on a browser tab opened by the shortcut after a queued worktree", async () => {
      await openBravo();
      const terminal = screen.getByTestId("active-tab").textContent;
      await setOtherLayout("loading");
      await clickRow("charlie");
      const mac = isMacShortcutPlatform();
      await act(async () => {
        fireEvent.keyDown(window, { key: "b", code: "KeyB", shiftKey: true, metaKey: mac, ctrlKey: !mac });
      });
      await waitFor(() => expect(screen.getByTestId("active-tab").textContent).not.toBe(terminal));
      const browser = screen.getByTestId("active-tab").textContent;

      await setOtherLayout("restored");
      expect(screen.getByTestId("active-tab").textContent).toBe(browser);
      expect(openedPaths()).toEqual([managed("bravo")]);
    });

    it("stays on the pane of a notification clicked after a queued worktree", async () => {
      await openBravo();
      const first = screen.getByTestId("active-tab").textContent;
      const { sessionId } = await native.spawnTerminalDetailed.mock.results.at(-1)!.value;
      await act(async () => { fireEvent.click(screen.getByRole("button", { name: "New remote tab" })); });
      await waitFor(() => expect(openedPaths()).toEqual([managed("bravo"), managed("bravo")]));
      expect(screen.getByTestId("active-tab").textContent).not.toBe(first);

      await setOtherLayout("loading");
      await clickRow("charlie");
      const item: AttentionItem = {
        key: { type: "session", hostId: "local", backendSessionId: sessionId },
        kind: "completed", shelf: "center", status: { type: "active" }, title: "Bravo finished", body: "",
        createdAtMs: 1, updatedAtMs: 1, bannerShown: true, muted: false,
      };
      act(() => setAttentionSnapshotForTests({
        revision: 1, items: [item], stage: [], center: [item],
        counts: { dockBadge: 1, trayCount: 1, inboxStage: 0, inboxCenter: 1, supervisorNeedsYou: 0, worktreesBadge: 1, mailBadge: 0 },
        mutedSessions: [],
      }));
      await act(async () => { fireEvent.click(screen.getByTestId("inbox-open-button")); });
      const inbox = await screen.findByTestId("inbox-popover");
      await act(async () => { fireEvent.click(within(inbox).getByRole("button", { name: /^Bravo finished/ })); });
      expect(screen.getByTestId("active-tab").textContent).toBe(first);

      await setOtherLayout("restored");
      expect(screen.getByTestId("active-tab").textContent).toBe(first);
      expect(openedPaths()).toEqual([managed("bravo"), managed("bravo")]);
    });

    it("stays on a file opened after a queued worktree", async () => {
      await openBravo();
      const terminal = screen.getByTestId("active-tab").textContent;
      const { sessionId } = await native.spawnTerminalDetailed.mock.results.at(-1)!.value;
      await setOtherLayout("loading");
      await clickRow("charlie");
      act(() => {
        window.dispatchEvent(new CustomEvent("ferryx:open-file-preview", {
          detail: {
            source: { leafId: "", sessionId: "", backendSessionId: sessionId, workspaceId: "local" },
            request: { path: `${managed("bravo")}/notes.txt`, backendSessionId: sessionId, line: null, col: null },
          },
        }));
      });
      const file = screen.getByTestId("active-tab").textContent;
      expect(file).not.toBe(terminal);

      await setOtherLayout("restored");
      expect(screen.getByTestId("active-tab").textContent).toBe(file);
      expect(openedPaths()).toEqual([managed("bravo")]);
    });

    it("opens a worktree at once when the project was already restored", async () => {
      let gate: Promise<unknown> | undefined;
      await openBravo(() => gate);
      await selectProjectRoot("local", "local", "local");
      await waitFor(() => expect(localStorage.getItem(ACTIVE_PROJECT_STORAGE_KEY)).toBe("local"));

      const registration = deferred<void>();
      gate = registration.promise;
      await clickRow("charlie");
      await waitFor(() => expect(openedPaths()).toEqual([managed("bravo"), managed("charlie")]));
      await act(async () => { registration.resolve(); await registration.promise; });
    });

    it("opens the chosen worktree when the registration fails", async () => {
      let gate: Promise<unknown> | undefined;
      await openBravo(() => gate);
      await selectProjectRoot("local", "local", "local");
      await waitFor(() => expect(localStorage.getItem(ACTIVE_PROJECT_STORAGE_KEY)).toBe("local"));

      const registration = deferred<void>();
      gate = registration.promise;
      await clickRow("charlie");
      await act(async () => {
        registration.reject({ code: "IO_ERROR", message: "not readable" });
        await registration.promise.catch(() => undefined);
      });
      await waitFor(() => expect(openedPaths()).toEqual([managed("bravo"), managed("charlie")]));
    });
  });

  it("does not leak a late SSH failure into the selected local workspace", async () => {
    seed([remote, { workspaceId: "local", repoRoot: "/local", gitRoot: null }]);
    const registration = deferred<RegisteredRemoteProject>();
    native.registerRemoteProject.mockReturnValueOnce(registration.promise);
    await mount();
    expect(screen.getByTestId("ssh-workspace-status")).toHaveAttribute("aria-busy", "true");
    // Switch through a remote selection; the local project opens its own first terminal.
    await act(async () => { native.remoteSelection!({ workspaceId: "local" }); });
    // That terminal is opened by effects that may still be running when the selection returns.
    const localTab = (await screen.findByTestId("active-tab")).textContent;
    await waitFor(() => expect(native.spawnTerminalDetailed).toHaveBeenCalled());
    await act(async () => {
      registration.reject({ code: "SSH_CONNECT_FAILED", message: "Connection refused" });
      await registration.promise.catch(() => undefined);
    });
    expect(screen.queryByTestId("ssh-workspace-status")).not.toBeInTheDocument();
    expect(screen.queryByTestId("remote-registration-error")).not.toBeInTheDocument();
    expect(screen.queryByText(/Connection refused/)).not.toBeInTheDocument();
    expect(screen.getByTestId("active-tab").textContent).toBe(localTab);
    expect(localStorage.getItem(ACTIVE_PROJECT_STORAGE_KEY)).toBe("local");
    expect(native.spawnTerminalDetailed.mock.calls.map(([request]) => request.workspaceId)).toEqual(["local"]);
  });

  it("focuses the existing SSH terminal addressed by its backend identity", async () => {
    native.spawnTerminalDetailed.mockResolvedValueOnce({ sessionId: "backend-first", daemonEpoch: "epoch", session: { sessionId: "backend-first", incarnation: "life:backend-first", cwd: remote.repoRoot, cols: 80, rows: 24, running: true } }).mockResolvedValueOnce({ sessionId: "backend-second", daemonEpoch: "epoch", session: { sessionId: "backend-second", incarnation: "life:backend-second", cwd: remote.repoRoot, cols: 80, rows: 24, running: true } });
    seed([remote]);
    await mount();
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: /New Terminal/ })); });
    const first = screen.getByTestId("active-tab").textContent;
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: "New remote tab" })); });
    if (!native.remoteSelection) throw new Error("Missing remote session bridge");
    expect(native.spawnTerminalDetailed).toHaveBeenCalledTimes(2);
    expect(screen.getByTestId("active-tab").textContent).not.toBe(first);
    await act(async () => {
      native.remoteSelection?.({ workspaceId: remote.workspaceId, sessionId: "backend-first" });
    });
    expect(screen.getByTestId("active-tab").textContent).toBe(first);
  });

  it("loads a stored remote target without registering its path locally", async () => {
    seed([remote]);
    const registration = deferred<RegisteredRemoteProject>();
    native.registerRemoteProject.mockReturnValue(registration.promise);
    await mount();
    expect(native.registerProject).not.toHaveBeenCalled();
    expect(native.registerRemoteProject).toHaveBeenCalledWith({ workspaceId: remote.workspaceId, hostId: "build", repoPath: remote.repoRoot });
    await act(async () => { registration.resolve(registered); await registration.promise; });
    await act(async () => {});
    expect(native.listWorktrees).toHaveBeenCalledWith(remote.workspaceId);
    expect(native.watchDagProject).not.toHaveBeenCalled();
    expect(screen.getByRole("button", { name: /New Terminal/ })).toBeInTheDocument();
    expect(JSON.parse(localStorage.getItem(PROJECTS_STORAGE_KEY)!)[0].target).toEqual(remote.target);
  });

  it("returns from a local project to the requested existing SSH session", async () => {
    native.spawnTerminalDetailed.mockResolvedValueOnce({ sessionId: "backend-ssh", daemonEpoch: "epoch", session: { sessionId: "backend-ssh", incarnation: "life:backend-ssh", cwd: remote.repoRoot, cols: 80, rows: 24, running: true } });
    seed([remote, { workspaceId: "local", repoRoot: "/local", gitRoot: null }]);
    await mount();
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: /New Terminal/ })); });
    const first = screen.getByTestId("active-tab").textContent;
    await act(async () => { native.remoteSelection?.({ workspaceId: "local" }); });
    expect(localStorage.getItem(ACTIVE_PROJECT_STORAGE_KEY)).toBe("local");
    await act(async () => {
      native.remoteSelection?.({ workspaceId: remote.workspaceId, sessionId: "backend-ssh" });
    });
    expect(localStorage.getItem(ACTIVE_PROJECT_STORAGE_KEY)).toBe(remote.workspaceId);
    expect(screen.getByTestId("active-tab").textContent).toBe(first);
    // Selecting the empty local project opened its own first terminal; the SSH one was not opened again.
    expect(native.spawnTerminalDetailed.mock.calls.map(([request]) => request.workspaceId)).toEqual([remote.workspaceId, "local"]);
  });

  it("opens the registered SSH project from remote without a preexisting terminal", async () => {
    seed([{ workspaceId: "local", repoRoot: "/local", gitRoot: null }, remote], "local");
    await mount();
    await act(async () => { native.remoteSelection?.({ workspaceId: remote.workspaceId }); });
    expect(localStorage.getItem(ACTIVE_PROJECT_STORAGE_KEY)).toBe(remote.workspaceId);
    expect(native.spawnTerminalDetailed).toHaveBeenCalledWith(expect.objectContaining({
      workspaceId: remote.workspaceId, cwd: remote.repoRoot,
    }));
  });

  it("opens an SSH folder inside a parent Git repository without selecting the local project", async () => {
    const folder: RegisteredProject = {
      workspaceId: "ssh:roblox", repoRoot: "C:\\Users\\sook\\code\\roblox-game-forge",
      gitRoot: "C:/Users/sook", gitBranch: "master", target: { kind: "ssh", hostId: "build" },
    };
    seed([{ workspaceId: "project", repoRoot: "/Users/indo/code/project", gitRoot: null }, folder], "project");
    localStorage.setItem(SIDEBAR_COLLAPSED_PROJECTS_STORAGE_KEY, "[]");
    native.registerRemoteProject.mockResolvedValue({
      workspaceId: folder.workspaceId, repoRoot: folder.repoRoot, gitRoot: folder.gitRoot,
      gitBranch: "master", hostId: "build", hostLabel: "Build machine",
    });
    native.listWorktrees.mockImplementation(async (workspaceId: string) => workspaceId === folder.workspaceId
      ? [{ path: "C:/Users/sook", head: "", branch: "master", bare: false, detached: false, locked: null, prunable: null }]
      : []);
    await mount();
    await showWorktrees();
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: "Expand roblox-game-forge (build)" })); });
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: "roblox-game-forge build" })); });

    expect(localStorage.getItem(ACTIVE_PROJECT_STORAGE_KEY)).toBe(folder.workspaceId);
    expect(native.spawnTerminalDetailed).toHaveBeenCalledWith(expect.objectContaining({
      workspaceId: folder.workspaceId, cwd: folder.repoRoot,
    }));
    expect(native.spawnTerminalDetailed.mock.calls.some(([request]) => request.workspaceId === "project" && request.cwd === "C:/Users/sook")).toBe(false);
  });

  it("handles the chooser's registered remote project through actual App registration", async () => {
    seed([]); hosts.current = [{ id: "build", label: "Build machine", hostname: "build.example" }];
    const registration = deferred<RegisteredRemoteProject>();
    native.registerRemoteProject.mockReturnValue(registration.promise);
    await mount();
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: "Add Project" })); });
    await act(async () => { fireEvent.click(screen.getByTestId("project-type-remote")); });
    await act(async () => { fireEvent.change(screen.getByTestId("remote-repo-path-input"), { target: { value: "/srv/input/" } }); });
    await act(async () => {});
    await act(async () => { fireEvent.click(screen.getByTestId("add-project-confirm-remote")); });
    await act(async () => { registration.resolve(registered); await registration.promise; });
    expect(native.registerProject).not.toHaveBeenCalled();
    expect(native.registerRemoteProject).toHaveBeenLastCalledWith({ workspaceId: remote.workspaceId, hostId: "build", repoPath: remote.repoRoot });
    expect(localStorage.getItem(ACTIVE_PROJECT_STORAGE_KEY)).toBe(remote.workspaceId);
    expect(screen.getByRole("button", { name: /New Terminal/ })).toBeInTheDocument();
  });

  it("routes the chooser Settings CTA to SSH machines, not inbound Remote Access", async () => {
    seed([]);
    await mount();
    fireEvent.click(screen.getByRole("button", { name: "Add Project" }));
    fireEvent.click(screen.getByTestId("project-type-remote"));
    await act(async () => {
      fireEvent.click(screen.getByTestId("configure-ssh-settings"));
      await import("./components/SettingsDialog");
    });
    expect(screen.getByTestId("settings-section")).toHaveTextContent("ssh");
    expect(screen.queryByRole("dialog", { name: "Add Project" })).not.toBeInTheDocument();
  });

  async function openSshSettingsFromWizard() {
    seed([]);
    await mount();
    act(() => { window.dispatchEvent(new Event("ferryx:open-onboarding")); });
    await screen.findByRole("dialog", { name: "Welcome to Ferryx" }, { timeout: 8000 });
    while (!screen.queryByTestId("onboarding-add-project")) {
      fireEvent.click(screen.getByTestId("onboarding-next"));
    }
    fireEvent.click(screen.getByTestId("onboarding-add-project"));
    fireEvent.click(screen.getByTestId("project-type-remote"));
    await act(async () => {
      fireEvent.click(screen.getByTestId("configure-ssh-settings"));
      await import("./components/SettingsDialog");
    });
    expect(screen.getByTestId("settings-section")).toHaveTextContent("ssh");
    // The wizard is painted over Settings, so it must stay away until Settings closes.
    expect(screen.queryByRole("dialog", { name: "Welcome to Ferryx" })).not.toBeInTheDocument();
  }

  it("brings the setup wizard back at its project step after SSH settings close", async () => {
    await openSshSettingsFromWizard();
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: "Close settings" })); });
    expect(await screen.findByRole("dialog", { name: "Welcome to Ferryx" })).toBeInTheDocument();
    expect(screen.getByTestId("onboarding-add-project")).toBeInTheDocument();
  }, 15000);

  it("resumes the setup wizard from the Add Project that Settings opened", async () => {
    await openSshSettingsFromWizard();
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: "Open paired project" })); });
    expect(screen.getByRole("dialog", { name: "Add Project from Computer" })).toBeInTheDocument();
    expect(screen.queryByRole("dialog", { name: "Welcome to Ferryx" })).not.toBeInTheDocument();
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: "Cancel" })); });
    expect(await screen.findByRole("dialog", { name: "Welcome to Ferryx" })).toBeInTheDocument();
  }, 15000);

  it("opens the paired project form for the machine Settings hands to Add Project", async () => {
    seed([]);
    await mount();
    fireEvent.click(screen.getByRole("button", { name: "Add Project" }));
    fireEvent.click(screen.getByTestId("project-type-remote"));
    await act(async () => {
      fireEvent.click(screen.getByTestId("configure-ssh-settings"));
      await import("./components/SettingsDialog");
    });
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: "Open paired project" })); });
    expect(screen.queryByTestId("settings-section")).not.toBeInTheDocument();
    expect(screen.getByRole("dialog", { name: "Add Project from Computer" })).toBeInTheDocument();
    // The machine selector is locked only when AddProjectDialog received a pairedDaemon initialTarget.
    expect(screen.getByRole("combobox", { name: "Paired machine" })).toBeDisabled();
  });

  it("opens a plain Add Project after a paired one from Settings is closed", async () => {
    seed([]);
    await mount();
    fireEvent.click(screen.getByRole("button", { name: "Add Project" }));
    fireEvent.click(screen.getByTestId("project-type-remote"));
    await act(async () => {
      fireEvent.click(screen.getByTestId("configure-ssh-settings"));
      await import("./components/SettingsDialog");
    });
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: "Open paired project" })); });
    expect(screen.getByRole("combobox", { name: "Paired machine" })).toBeDisabled();

    await act(async () => { fireEvent.click(screen.getByRole("button", { name: "Cancel" })); });
    expect(screen.queryByRole("dialog", { name: "Add Project from Computer" })).not.toBeInTheDocument();

    await act(async () => { fireEvent.click(screen.getByRole("button", { name: "Add Project" })); });
    // A stale pairedDaemon target would reopen the locked paired form instead of the location chooser.
    expect(screen.getByRole("dialog", { name: "Add Project" })).toBeInTheDocument();
    expect(screen.getByTestId("project-type-local")).toBeInTheDocument();
    expect(screen.queryByRole("dialog", { name: "Add Project from Computer" })).not.toBeInTheDocument();
    expect(screen.queryByRole("combobox", { name: "Paired machine" })).not.toBeInTheDocument();
  });

  it("adopts the server's canonical host-qualified ID and path before new tabs and splits", async () => {
    seed([{ ...remote, workspaceId: "alias", repoRoot: "/srv/input" }]);
    await mount();
    expect(localStorage.getItem(ACTIVE_PROJECT_STORAGE_KEY)).toBe(remote.workspaceId);
    expect(JSON.parse(localStorage.getItem(PROJECTS_STORAGE_KEY)!)).toEqual([expect.objectContaining(remote)]);
    const spawn = deferred<Awaited<ReturnType<typeof import("./lib/tauri").spawnTerminalDetailed>>>();
    native.spawnTerminalDetailed.mockReturnValueOnce(spawn.promise);
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: "New Terminal" })); });
    expect(native.spawnTerminalDetailed).toHaveBeenLastCalledWith(expect.objectContaining({ workspaceId: remote.workspaceId, cwd: remote.repoRoot, worktree: null }));
    await act(async () => { spawn.resolve({ sessionId: "remote-backend", daemonEpoch: "epoch", session: { sessionId: "remote-backend", incarnation: "life:remote-backend", cwd: remote.repoRoot, cols: 80, rows: 24, running: true } }); await spawn.promise; });
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: "New remote tab" })); });
    expect(native.spawnTerminalDetailed).toHaveBeenCalledTimes(2);
    expect(native.spawnTerminalDetailed.mock.calls.every(([request]) => request.workspaceId === remote.workspaceId && request.cwd === remote.repoRoot)).toBe(true);
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: "Split remote pane" })); });
    expect(native.spawnTerminalDetailed).toHaveBeenLastCalledWith(expect.objectContaining({ workspaceId: remote.workspaceId, worktree: null, cwd: null, inheritFromSessionId: "remote-backend" }));
    expect(native.registerProject).not.toHaveBeenCalled();
    expect(native.listWorktrees).toHaveBeenCalledWith(remote.workspaceId);
    expect(native.watchDagProject).not.toHaveBeenCalled();
  });

  it("selects inactive remote roots by workspace identity even when a local root has the same path", async () => {
    const local = { workspaceId: "local", repoRoot: remote.repoRoot, gitRoot: null };
    seed([local, remote]);
    localStorage.setItem(SIDEBAR_COLLAPSED_PROJECTS_STORAGE_KEY, "[]");
    await mount();
    const registration = deferred<RegisteredRemoteProject>();
    const restore = deferred<null>();
    native.loadSession.mockReturnValueOnce(restore.promise);
    native.registerRemoteProject.mockReturnValueOnce(registration.promise);
    await showWorktrees();
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: "Expand repo (build)" })); });
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: "repo build" })); });
    expect(localStorage.getItem(ACTIVE_PROJECT_STORAGE_KEY)).toBe(remote.workspaceId);
    expect(native.spawnTerminal).not.toHaveBeenCalled();
    expect(native.spawnTerminalDetailed).not.toHaveBeenCalled();
    await act(async () => { registration.resolve(registered); await registration.promise; });
    expect(native.spawnTerminal).not.toHaveBeenCalled();
    expect(native.spawnTerminalDetailed).not.toHaveBeenCalled();
    await act(async () => { restore.resolve(null); await restore.promise; });
    expect(native.spawnTerminalDetailed).toHaveBeenLastCalledWith(expect.objectContaining({ workspaceId: remote.workspaceId, cwd: remote.repoRoot }));
    // The local root shares the remote root's path; its row must resolve to the local project.
    await selectProjectRoot("local", "local", "repo");
    expect(localStorage.getItem(ACTIVE_PROJECT_STORAGE_KEY)).toBe(local.workspaceId);
    expect(native.registerProject.mock.calls.every(([request]) => request.workspaceId === "local")).toBe(true);
    expect(native.listWorktrees).toHaveBeenCalledWith("local");
    expect(native.listWorktrees).toHaveBeenCalledWith(remote.workspaceId);
  });

  it("leaves a rejected host unavailable instead of spawning locally", async () => {
    seed([remote]);
    const registration = deferred<RegisteredRemoteProject>();
    native.registerRemoteProject.mockReturnValue(registration.promise);
    await mount();
    await act(async () => { registration.reject({ code: "WORKSPACE_NOT_FOUND", message: "Host disabled" }); await registration.promise.catch(() => undefined); });
    expect(native.registerProject).not.toHaveBeenCalled();
    expect(native.spawnTerminal).not.toHaveBeenCalled();
    expect(native.spawnTerminalDetailed).not.toHaveBeenCalled();
    expect(native.listWorktrees).not.toHaveBeenCalled();
    expect(screen.queryByRole("button", { name: "New Terminal" })).not.toBeInTheDocument();
    native.registerRemoteProject.mockResolvedValue(registered);
    await act(async () => { window.dispatchEvent(new Event("focus")); });
    expect(native.registerRemoteProject).toHaveBeenCalledTimes(2);
    expect(native.registerRemoteProject).toHaveBeenLastCalledWith({ workspaceId: remote.workspaceId, hostId: "build", repoPath: remote.repoRoot });
    expect(screen.getByRole("button", { name: "New Terminal" })).toBeInTheDocument();
    expect(native.registerProject).not.toHaveBeenCalled();
  });

  it("dismisses the saved-tab SSH banner and stops focus retries until workspace re-entry", async () => {
    seed([remote, { workspaceId: "local", repoRoot: "/local", gitRoot: null }]);
    await mount();
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: "New Terminal" })); });
    await act(async () => { native.remoteSelection?.({ workspaceId: "local" }); });
    native.registerRemoteProject.mockRejectedValue({ code: "IO_ERROR", message: "SSH operation timed out" });
    await act(async () => { native.remoteSelection?.({ workspaceId: remote.workspaceId }); });
    const banner = await screen.findByTestId("remote-registration-error");
    const attemptsAfterFail = native.registerRemoteProject.mock.calls.length;

    await act(async () => {
      fireEvent.click(within(banner).getByRole("button", { name: "Dismiss" }));
    });
    await waitFor(() => expect(screen.queryByTestId("remote-registration-error")).not.toBeInTheDocument());

    await act(async () => { window.dispatchEvent(new Event("focus")); });
    expect(native.registerRemoteProject).toHaveBeenCalledTimes(attemptsAfterFail);

    native.registerRemoteProject.mockResolvedValue(registered);
    await act(async () => { native.remoteSelection?.({ workspaceId: "local" }); });
    await act(async () => { native.remoteSelection?.({ workspaceId: remote.workspaceId }); });
    expect(native.registerRemoteProject).toHaveBeenCalledTimes(attemptsAfterFail + 1);
  });

  const noGit = { code: "IO_ERROR", message: "Git could not read the project on the SSH host: sh: 1: git: not found",
    details: { stage: "execution", exitCode: 127, stderr: "sh: 1: git: not found" } };
  const openRoot = async () => {
    // A project without tabs starts folded, so its row is on screen only once the project is unfolded.
    // The machine is named by its host id until registration answers with its label.
    const toggle = screen.getByRole("button", { name: /^(Expand|Collapse) repo \((build|Build machine)\)$/ });
    if (toggle.getAttribute("aria-expanded") !== "true") await act(async () => { fireEvent.click(toggle); });
    await act(async () => {
      fireEvent.click(document.querySelector(`button[data-shortcut-worktree-path="${remote.repoRoot}"]`)!);
    });
  };

  it("asks an SSH machine again at once when a row is opened after failed attempts", async () => {
    seed([remote]);
    native.registerRemoteProject.mockRejectedValue(noGit);
    await mount();
    await showWorktrees();
    await act(async () => { window.dispatchEvent(new Event("focus")); });
    const failed = native.registerRemoteProject.mock.calls.length;
    await act(async () => { window.dispatchEvent(new Event("focus")); });
    expect(native.registerRemoteProject).toHaveBeenCalledTimes(failed);
    expect(screen.getByTestId("ssh-workspace-status")).toHaveTextContent("Ferryx couldn't open this project on build.");
    expect(screen.queryByText(/git: not found/)).not.toBeInTheDocument();

    native.registerRemoteProject.mockResolvedValue(registered);
    await openRoot();
    expect(native.registerRemoteProject).toHaveBeenCalledTimes(failed + 1);
    await waitFor(() => expect(screen.queryByTestId("ssh-workspace-status")).not.toBeInTheDocument());
  });

  it("asks for a failed SSH listing of an open project again when the window is focused", async () => {
    seed([remote]);
    native.registerRemoteProject.mockResolvedValue(registered);
    native.listWorktrees.mockRejectedValue(noGit);
    await mount();
    await waitFor(() => expect(screen.getByTestId("ssh-workspace-status")).toHaveTextContent("Ferryx couldn't open this project on build."));
    expect(screen.queryByText(/git: not found/)).not.toBeInTheDocument();

    native.listWorktrees.mockResolvedValue([]);
    await act(async () => { window.dispatchEvent(new Event("focus")); });
    await waitFor(() => expect(screen.queryByTestId("ssh-workspace-status")).not.toBeInTheDocument());
  });

  it("pauses between failed listings of an open SSH project, except after a sign that asking is worth it", async () => {
    seed([remote]);
    native.registerRemoteProject.mockResolvedValue(registered);
    native.listWorktrees.mockRejectedValue(noGit);
    await mount();
    await waitFor(() => expect(screen.getByTestId("ssh-workspace-status")).toHaveTextContent("Ferryx couldn't open this project on build."));
    expect(screen.queryByText(/git: not found/)).not.toBeInTheDocument();
    await showWorktrees();
    const asked = () => native.listWorktrees.mock.calls.length;
    const focus = () => act(async () => { window.dispatchEvent(new Event("focus")); });

    const first = asked();
    await focus();
    expect(asked()).toBe(first + 1);
    await focus();
    expect(asked()).toBe(first + 1);

    // Another request to the same machine succeeded.
    await act(async () => { noteMachineAnswered(sshMachineKey("build")); });
    await focus();
    expect(asked()).toBe(first + 2);
    await focus();
    expect(asked()).toBe(first + 2);

    await act(async () => { noteMachineUnreachable(sshMachineKey("build")); });
    await act(async () => { noteMachineAnswered(sshMachineKey("build")); });
    expect(asked()).toBe(first + 3);

    await openRoot();
    expect(asked()).toBeGreaterThan(first + 3);
  });

  it("keeps the pause between failed listings after the notice was dismissed", async () => {
    seed([remote]);
    native.registerRemoteProject.mockResolvedValue(registered);
    await mount();
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: "New Terminal" })); });
    native.listWorktrees.mockRejectedValue(noGit);
    const focus = () => act(async () => { window.dispatchEvent(new Event("focus")); });
    await focus();
    await focus();
    const banner = await screen.findByTestId("remote-registration-error");
    const asked = native.listWorktrees.mock.calls.length;

    await act(async () => { fireEvent.click(within(banner).getByRole("button", { name: "Dismiss" })); });
    await waitFor(() => expect(screen.queryByTestId("remote-registration-error")).not.toBeInTheDocument());
    await focus();
    expect(native.listWorktrees).toHaveBeenCalledTimes(asked);
    expect(screen.queryByTestId("remote-registration-error")).not.toBeInTheDocument();
  });

  it("backs off repeated focus retries after consecutive failures and ignores focus while in flight", async () => {
    seed([remote]);
    const inflight = deferred<RegisteredRemoteProject>();
    native.registerRemoteProject.mockReturnValueOnce(inflight.promise);
    await mount();
    expect(native.registerRemoteProject).toHaveBeenCalledTimes(1);

    // Focus while registration is in flight must not abort and restart it.
    await act(async () => { window.dispatchEvent(new Event("focus")); });
    expect(native.registerRemoteProject).toHaveBeenCalledTimes(1);

    native.registerRemoteProject.mockRejectedValue({ code: "IO_ERROR", message: "SSH operation timed out" });
    await act(async () => {
      inflight.reject({ code: "IO_ERROR", message: "SSH operation timed out" });
      await inflight.promise.catch(() => undefined);
    });

    // First focus retry after single failure runs immediately.
    await act(async () => { window.dispatchEvent(new Event("focus")); });
    expect(native.registerRemoteProject).toHaveBeenCalledTimes(2);

    // Subsequent immediate focus events are throttled by cooldown.
    await act(async () => { window.dispatchEvent(new Event("focus")); });
    expect(native.registerRemoteProject).toHaveBeenCalledTimes(2);

    // Explicit Retry bypasses cooldown.
    native.registerRemoteProject.mockResolvedValueOnce(registered);
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Retry connection" }));
    });
    expect(native.registerRemoteProject).toHaveBeenCalledTimes(3);
  });

  it("ignores remote registration that resolves after switching to a local project", async () => {
    seed([remote, { workspaceId: "local", repoRoot: "/local", gitRoot: null }]);
    const registration = deferred<RegisteredRemoteProject>();
    native.registerRemoteProject.mockReturnValue(registration.promise);
    await mount();
    // Switch the project alone, without opening a worktree that would spawn a local terminal.
    await act(async () => { native.remoteSelection!({ workspaceId: "local" }); });
    await act(async () => { registration.resolve({ ...registered, workspaceId: "ssh:changed", repoRoot: "/remote/changed" }); await registration.promise; });
    expect(localStorage.getItem(ACTIVE_PROJECT_STORAGE_KEY)).toBe("local");
    expect(JSON.parse(localStorage.getItem(PROJECTS_STORAGE_KEY)!).some((project: RegisteredProject) => project.workspaceId === "ssh:changed")).toBe(false);
    expect(native.spawnTerminal).not.toHaveBeenCalled();
    // The selected local project may open its own first tab; the stale SSH registration must not.
    expect(native.spawnTerminalDetailed.mock.calls.every(([request]) => request.workspaceId === "local" && request.cwd === "/local")).toBe(true);
    expect(native.registerProject.mock.calls.every(([request]) => request.workspaceId === "local")).toBe(true);
  });

  it.each([{ kind: "ssh" }, { kind: "ssh", hostId: "" }, null, { kind: "unknown" }])("rejects malformed stored targets without converting them to local: %j", async (target) => {
    localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify([{ ...remote, target }]));
    const error = vi.spyOn(console, "error").mockImplementation(() => undefined);
    try {
      await mount();
      expect(native.registerProject).not.toHaveBeenCalled();
      expect(native.registerRemoteProject).not.toHaveBeenCalled();
      expect(screen.getByTestId("no-projects-view")).toBeInTheDocument();
      expect(error).toHaveBeenCalled();
    } finally { error.mockRestore(); }
  });

  it("reattaches remote sessions after native startup without replacement and preserves their target and identity in the next save", async () => {
    native.isTauriRuntime.mockReturnValue(true);
    const status = deferred<import("./lib/types").RemoteSessionStatusResponse>();
    native.getTerminalRemoteStatus.mockReturnValue(status.promise);
    const saved: import("./lib/types").PersistedWorkspaceSession = {
      version: 2, timestamp: 1, activeWorkspaceId: remote.workspaceId,
      workspaces: { [remote.workspaceId]: {
        ...remote,
        worktrees: [{ path: remote.repoRoot, branch: "", head: "", isMain: true, isLocked: false }],
        activeWorktreePath: remote.repoRoot,
        layout: { tabs: [{ id: "saved-tab", label: "shell", sessionId: "saved-session" }], activeTabId: "saved-tab", splitMode: "none", primaryTabId: "saved-tab", secondaryTabId: null },
        terminalSessions: { "saved-session": { sessionId: "old-backend", localSessionId: "saved-session", backendSessionId: "old-backend", cwd: remote.repoRoot, worktreePath: remote.repoRoot, createdAt: 1 } },
      } },
    };
    native.loadSession.mockResolvedValue(saved);
    const registration = deferred<RegisteredRemoteProject>();
    native.registerRemoteProject.mockReturnValue(registration.promise);
    await mount();
    expect(native.spawnTerminal).not.toHaveBeenCalled();
    expect(native.spawnTerminalDetailed).not.toHaveBeenCalled();
    await act(async () => { registration.resolve(registered); await registration.promise; });
    expect(native.getTerminalRemoteStatus).toHaveBeenCalledWith("old-backend");
    await act(async () => {
      status.resolve({
        type: "remoteSessionDetailsOk", legacyDirectSsh: false,
        details: {
          state: "connected", generation: 2, failure: null, replayGap: null,
          attempts: 0, pid: 1234,
          descriptor: {
            backendSessionId: "old-backend",
            target: { hostId: "build", ownerId: "owner", backendSessionId: "remote-process", epoch: "1" },
            config: {}, clientRequestId: "original-request", remoteCursor: "0", cols: 80, rows: 24,
          },
        },
      });
      await status.promise;
    });
    expect(native.spawnTerminal).not.toHaveBeenCalled();
    expect(native.spawnTerminalDetailed).not.toHaveBeenCalled();
    expect(native.spawnTerminal).not.toHaveBeenCalled();
    expect(native.spawnTerminalDetailed).not.toHaveBeenCalled();
    expect(screen.getByTestId("active-tab")).toHaveTextContent("saved-tab");
    expect(native.registerProject).not.toHaveBeenCalled();
    expect(JSON.parse(localStorage.getItem(PROJECTS_STORAGE_KEY)!).find((project: RegisteredProject) => project.workspaceId === remote.workspaceId).target).toEqual(remote.target);
    expect(native.closeGuard).not.toBeNull();
    await act(async () => { await native.closeGuard!(); });
    expect(native.saveSession).toHaveBeenCalled();
    const latest = native.saveSession.mock.calls.at(-1)![0];
    expect(latest.workspaces[remote.workspaceId].target).toEqual(remote.target);
    expect(latest.workspaces[remote.workspaceId].terminalSessions["saved-session"]).toMatchObject({
      localSessionId: "saved-session", backendSessionId: "old-backend", cwd: remote.repoRoot,
    });
  });

  const featurePath = `${remote.repoRoot}/.ferryx-worktrees/remote/feature`;
  it.each([
    ["the main checkout", remote.repoRoot, "main"],
    // Its document is only known by this name once the first listing answered.
    ["a managed worktree", featurePath, "wt:feature"],
  ])("keeps a new shell opened in a saved pane of %s before the project was registered", async (_case, path, worktreeKey) => {
    native.isTauriRuntime.mockReturnValue(true);
    native.getTerminalRemoteStatus.mockReturnValue(new Promise(() => undefined));
    const row = { head: "", branch: "main", bare: false, detached: false, locked: null, prunable: null };
    native.listWorktrees.mockResolvedValue([
      { ...row, path: remote.repoRoot }, { ...row, path: featurePath, identity: { wsId: "remote", slug: "feature" } },
    ]);
    native.loadSession.mockResolvedValue({
      version: 2, timestamp: 1, activeWorkspaceId: remote.workspaceId,
      workspaces: { [remote.workspaceId]: {
        ...remote,
        worktrees: [remote.repoRoot, featurePath].map((each) => ({ path: each, branch: "", head: "", isMain: each === remote.repoRoot, isLocked: false })),
        activeWorktreePath: path,
        layout: { tabs: [{ id: "saved-tab", label: "shell", sessionId: "saved-session" }], activeTabId: "saved-tab", splitMode: "none", primaryTabId: "saved-tab", secondaryTabId: null },
        terminalSessions: { "saved-session": { sessionId: "ended", localSessionId: "saved-session", backendSessionId: "ended", cwd: path, worktreePath: path, createdAt: 1 } },
      } },
    });
    const registration = deferred<RegisteredRemoteProject>();
    native.registerRemoteProject.mockReturnValue(registration.promise);
    seed([remote]);
    await mount();
    await waitFor(() => expect(screen.getByTestId("active-tab")).toHaveTextContent("saved-tab"));
    const leafId = screen.getByTestId("active-pane").dataset.leafId!;
    // The machine's document still names the ended session when this window first reads it.
    let stored: import("./state/layoutSync").SharedLayout = { workspaceId: remote.workspaceId, worktreeKey, revision: 1, tabs: [{
      id: "saved-tab", kind: "terminal", label: "shell", pinned: false, paneTree: { type: "leaf", leafId, backendSessionId: "ended" },
    }] };
    native.layoutGet.mockImplementation(async (_workspaceId, afterRevision, key) =>
      (key !== worktreeKey || afterRevision === stored.revision ? new Promise<never>(() => undefined) : stored));
    native.layoutPut.mockImplementation(async (_workspaceId, base, tabs) => {
      if (base !== stored.revision) return { layout: stored, conflict: true };
      stored = { ...stored, revision: base + 1, tabs };
      return { layout: stored, conflict: false };
    });

    await act(async () => { await native.openNewShell!("saved-session"); });
    expect(native.sessions["saved-session"].backendSessionId).toBe("backend-1");
    expect(native.layoutGet).not.toHaveBeenCalled();
    await act(async () => { registration.resolve(registered); await registration.promise; });

    await waitFor(() => expect(native.layoutPut).toHaveBeenCalled());
    const [, base, tabs, key] = native.layoutPut.mock.calls[0];
    expect([base, key]).toEqual([1, worktreeKey]);
    expect(tabs).toMatchObject([{ id: "saved-tab", paneTree: { leafId, backendSessionId: "backend-1" } }]);
    expect(Object.values(native.sessions).map(({ id, backendSessionId }) => [id, backendSessionId])).toEqual([["saved-session", "backend-1"]]);
    expect(native.spawnTerminalDetailed).toHaveBeenCalledTimes(1);
  });

  it.each([
    ["shows the end its machine recorded", { state: "expired" as const, endedOnTarget: "ended" as const }, { backendSessionId: null, recoveryState: { phase: "exited" } }],
    ["follows it when it still runs", { state: "connected" as const }, { backendSessionId: "last-backend", recoveryState: null }],
  ])("asks what became of a restored SSH pane's last terminal and %s", async (_case, answer, expected) => {
    native.isTauriRuntime.mockReturnValue(true);
    native.getTerminalRemoteStatus.mockResolvedValue({
      type: "remoteSessionDetailsOk", details: null, legacyDirectSsh: false, paired: { generation: 1, failure: null, ...answer },
    });
    native.loadSession.mockResolvedValue({
      version: 2, timestamp: 1, activeWorkspaceId: remote.workspaceId,
      workspaces: { [remote.workspaceId]: {
        ...remote,
        worktrees: [{ path: remote.repoRoot, branch: "", head: "", isMain: true, isLocked: false }],
        activeWorktreePath: remote.repoRoot,
        layout: { tabs: [{ id: "saved-tab", label: "shell", sessionId: "saved-session" }], activeTabId: "saved-tab", splitMode: "none", primaryTabId: "saved-tab", secondaryTabId: null },
        terminalSessions: { "saved-session": { sessionId: "saved-session", localSessionId: "saved-session", backendSessionId: null, lastBackendSessionId: "last-backend", lifecycle: "exited", cwd: remote.repoRoot, worktreePath: remote.repoRoot, createdAt: 1 } },
      } },
    });
    await mount();
    await waitFor(() => expect(native.sessions["saved-session"]).toMatchObject(expected));
    expect(native.getTerminalRemoteStatus).toHaveBeenCalledWith("last-backend");
    expect(native.spawnTerminalDetailed).not.toHaveBeenCalled();
  });

  it("closing the last SSH tab with the confirmation turned off keeps it until the close is accepted without auto-reconnecting, and persists the empty layout", async () => {
    vi.useFakeTimers();
    try {
      native.isTauriRuntime.mockReturnValue(true);
      seed([remote]);
      // The startup feature tip is a dialog too; keep it out so "no dialog" means no close confirmation.
      saveGeneralSettings({ featureTipsEnabled: false, confirmCloseTab: false });
      const connectedStatus = {
        type: "remoteSessionDetailsOk" as const,
        legacyDirectSsh: false,
        details: {
          state: "connected" as const, generation: 2, failure: null, replayGap: null,
          attempts: 0, pid: 1234,
          descriptor: {
            backendSessionId: "old-backend",
            target: { hostId: "build", ownerId: "owner", backendSessionId: "remote-process", epoch: "1" },
            config: {}, clientRequestId: "original-request", remoteCursor: "0", cols: 80, rows: 24,
          },
        },
      };
      native.getTerminalRemoteStatus.mockResolvedValue(connectedStatus);
      native.loadSession.mockResolvedValue({
        version: 3, timestamp: 1, activeWorkspaceId: remote.workspaceId,
        workspaces: { [remote.workspaceId]: {
          ...remote,
          worktrees: [{ path: remote.repoRoot, branch: "", head: "", isMain: true, isLocked: false }],
          activeWorktreePath: remote.repoRoot,
          layout: {
            tabs: [{ id: "saved-tab", label: "shell", sessionId: "saved-session" }],
            activeTabId: "saved-tab", splitMode: "none", primaryTabId: "saved-tab", secondaryTabId: null,
          },
          terminalSessions: {
            "saved-session": {
              sessionId: "old-backend", localSessionId: "saved-session", backendSessionId: "old-backend",
              cwd: remote.repoRoot, worktreePath: remote.repoRoot, createdAt: 1,
            },
          },
        } },
      });

      await mount();
      await act(async () => { await Promise.resolve(); });
      expect(screen.getByTestId("active-tab")).toHaveTextContent("saved-tab");

      const closePending = deferred<void>();
      native.closeTerminal.mockReturnValue(closePending.promise);
      native.saveSession.mockClear();
      native.retryTerminalRemoteSession.mockClear();

      // Close the last remaining single-pane SSH tab: no confirmation dialog, and the tab stays
      // until the close is accepted, so a refused close cannot hide a running session.
      await act(async () => {
        fireEvent.click(screen.getByRole("button", { name: "Close remote tab" }));
      });
      expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
      expect(screen.getByTestId("active-tab")).toHaveTextContent("saved-tab");
      expect(native.closeTerminal).toHaveBeenCalledWith("old-backend", { removePanes: true });

      // While backend close is in flight, the daemon emits Disconnected (generation + 1).
      // SSH recovery must already be fenced so no automatic retry/reconnect is issued.
      await act(async () => {
        native.remoteStatusHandler?.({
          sessionId: "old-backend",
          state: "disconnected",
          generation: 3,
          failure: null,
          replayGap: null,
        });
        await vi.advanceTimersByTimeAsync(1000);
      });
      expect(native.retryTerminalRemoteSession).not.toHaveBeenCalled();
      expect(native.spawnTerminal).not.toHaveBeenCalled();
      expect(native.spawnTerminalDetailed).not.toHaveBeenCalled();

      // Saves made while the close was pending still hold the tab; only a later one counts.
      native.saveSession.mockClear();
      await act(async () => {
        closePending.resolve();
        await closePending.promise;
      });
      expect(screen.getByTestId("empty-workspace-view")).toBeInTheDocument();
      // The save is debounced from an effect that only runs once the act above has flushed.
      await act(async () => {
        await vi.advanceTimersByTimeAsync(500);
      });
      expect(native.retryTerminalRemoteSession).not.toHaveBeenCalled();

      // Debounced session persistence must save the now-empty workspace so the closed SSH tab
      // does not come back on restart.
      expect(native.saveSession).toHaveBeenCalled();
      const persisted = native.saveSession.mock.calls.at(-1)![0];
      expect(persisted.workspaces[remote.workspaceId].layout.tabs).toEqual([]);
      expect(persisted.workspaces[remote.workspaceId].terminalSessions).toEqual({});
    } finally {
      vi.useRealTimers();
    }
  });
});
