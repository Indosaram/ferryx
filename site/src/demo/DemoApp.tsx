import { lazy, Suspense, useEffect, useMemo, useRef, useState, useSyncExternalStore } from "react";
import { createPortal } from "react-dom";
import { DesktopActivityBar, MAC_TRAFFIC_LIGHT_OVERHANG } from "@ui/components/activity/DesktopActivityBar";
import { Sidebar } from "@ui/components/Sidebar";
import { TerminalSplitView, type RenderChatPane, type RenderChatPaneArgs } from "@ui/components/TerminalSplitView";
import { useWorkspaceRuntime } from "@ui/state/workspaceRuntime";
import { collectLeafIds } from "@ui/state/paneTree";
import { useWorkspaceStore } from "@ui/state/workspaceStore";
import { registerProject } from "@ui/lib/tauri";
import type { RegisteredProject } from "@ui/lib/tauri";
import type { ActivityMode } from "@ui/lib/sidebarPersistence";
import { DesktopChatPane } from "@ui/components/DesktopChatPane";
import { ChatDensityProvider } from "@ui/remote/chat/ChatDensityContext";
import { useMahoBrowserShell } from "@ui/components/browser/maho/MahoBrowserShell";
import type { BrowserAgentActivity } from "@ui/components/browser/maho/MahoAgentControl";
import { MailPane } from "@ui/components/MailPane";
import { AddWorktreeDialog } from "@ui/components/ProjectDialogs";
import { GlobalRemoteDesktopCanvas } from "@ui/components/remoteDesktop/GlobalRemoteDesktopCanvas";
import { RemoteDesktopActivitySidebar } from "@ui/components/remoteDesktop/RemoteDesktopActivitySidebar";
import { SupervisorPanelHost } from "@ui/components/supervisorPanel/SupervisorPanelHost";
import { WorktreeDeleteDialog } from "@ui/components/WorktreeDeleteDialog";
import { ContextMenuHost } from "@ui/components/ui/ContextMenuHost";
import { toast, Toaster } from "@ui/components/ui/sonner";
import { NativeTerminalVisibilityProvider } from "@ui/lib/nativeTerminalVisibility";
import { MAIL_ONBOARDING_COMPLETED_STORAGE_KEY } from "@ui/lib/storageKeys";
import { DEMO_BROWSER_URL, on, PRICING_PAGE } from "../mock/backend";
import { DemoTerminal } from "./DemoTerminal";
import { WINDOWS_PC } from "./remoteDesktop";
import { DEMO_LANES, supervisorSources } from "./supervisor";
import { demoActivity, pricingPage, sessionFor } from "./script";
import type { DirtyState, Worktree } from "@ui/lib/types";
import type { ActivitySummary } from "@ui/lib/activity";

const project: RegisteredProject = { workspaceId: "website", repoRoot: ".", gitRoot: "." };
const BROWSER_VIEWPORT = '[data-testid="browser-viewport"]';
// Mirrors the desktop new-tab menu, which lists agents resolved as enabled + available.
const DEMO_AGENTS = [
  { name: "claude", available: true, enabled: true, command: "claude", args: "" },
  { name: "codex", available: true, enabled: true, command: "codex", args: "" },
  { name: "omo", available: true, enabled: true, command: "omo", args: "" },
  { name: "opencode", available: true, enabled: true, command: "opencode", args: "" },
  { name: "cursor", available: true, enabled: true, command: "cursor-agent", args: "" },
  { name: "copilot", available: true, enabled: true, command: "copilot", args: "" },
  { name: "antigravity", available: true, enabled: true, command: "agy", args: "" },
];

const DEMO_WORKTREE_STATUSES: Record<string, DirtyState> = {
  ".": { isDirty: false, files: [] },
  "../website-login": { isDirty: true, files: [{ path: "src/auth/session.ts", statusCode: "M" }] },
  "../website-dark": { isDirty: false, files: [] },
};
const idle: ActivitySummary = { workingCount: 0, waitingCount: 0, doneCount: 1, runningCount: 0, hasWorking: false, hasWaiting: false, hasDone: true, hasUnread: false, agentType: "claude", outcome: "done" };

// The app focuses its message box on open. Inside the landing page that would take the keyboard
// from someone still scrolling, so focus calls wait for the first click or key in the demo.
const appFocus = HTMLElement.prototype.focus;
HTMLElement.prototype.focus = () => {};
for (const type of ["pointerdown", "keydown"]) {
  window.addEventListener(type, () => { HTMLElement.prototype.focus = appFocus; }, { capture: true, once: true });
}

const SettingsDialog = lazy(() => import("@ui/components/SettingsDialog").then((m) => ({ default: m.SettingsDialog })));
const SystemResourcesDialog = lazy(() => import("@ui/components/SystemResourcesDialog").then((m) => ({ default: m.SystemResourcesDialog })));

/** No agent drives the browser on this page, so its agent controls stay at rest. */
const NO_BROWSER_AGENT: BrowserAgentActivity = {
  activeTasks: [], pendingApprovals: [], controlledBrowserIds: [], handoffRequests: [], badgeCount: 0, errorCode: null, busy: false, controllers: [],
  controllerLabelFor: () => null, controllerIdFor: () => null, taskStatusFor: () => "running", planeFor: () => "embedded", receiptFor: () => null, stateFor: () => "idle",
  takeOver: async () => undefined, doneHandoff: async () => undefined, respondToHelp: async () => undefined, revokeController: async () => undefined, resolveApproval: async () => undefined,
};

// The mail client opens with a welcome tour on first use; visitors go straight to the inbox.
localStorage.setItem(MAIL_ONBOARDING_COMPLETED_STORAGE_KEY, "true");

const renderDemoChat: RenderChatPane = (args) => <DemoChat {...args} />;
function DemoChat({ session, active, visible, onShowTerminal }: RenderChatPaneArgs) {
  const demo = sessionFor(session.cwd ?? ".");
  useSyncExternalStore(demo.subscribe, demo.version);
  const chatSession = useMemo(
    () => ({ ...session, agentType: "claude", ownerId: "demo", daemonEpoch: "1", cwd: `~/code/${(session.cwd ?? ".").replace(/^\.\.\//, "").replace(/^\.$/, "website")}`, lifecycle: demo.working ? "working" as const : "waiting" as const }),
    [session, demo.working],
  );
  return (
    <ChatDensityProvider value="desktop">
      <DesktopChatPane session={chatSession} visible={visible} active={active} onViewTerminal={onShowTerminal} identity={DEMO_IDENTITY} transport={demo.transport} pollMs={350} />
    </ChatDensityProvider>
  );
}
const DEMO_IDENTITY = { hostId: "local" };

const working: ActivitySummary = { ...idle, workingCount: 1, doneCount: 0, runningCount: 1, hasWorking: true, hasDone: false, outcome: undefined };
const waiting: ActivitySummary = { ...idle, waitingCount: 1, doneCount: 0, runningCount: 1, hasWaiting: true, hasDone: false, outcome: undefined };

export default function DemoApp() {
  // Phones get a terminal-only hero: the 236px sidebar plus a side-by-side split leaves
  // ~80px per pane on a 390px viewport, so narrow visitors see just the terminal.
  // Decided once at mount; the demo never re-stages, so rotation keeps the initial shape.
  const [isNarrow] = useState(() => window.matchMedia("(max-width: 639px)").matches);
  const [projects] = useState([project]);
  const store = useWorkspaceStore({ workspaceId: project.workspaceId });
  const { state } = store;
  const { refreshWorktrees, reportRuntimeError } = useWorkspaceRuntime({ workspaceId: project.workspaceId, activeWorktreePath: state.activeWorktreePath, syncWorktrees: store.syncWorktrees, ensureTabForWorktree: store.ensureTabForWorktree });
  // refreshWorktrees takes refresh options, not the registration result, so call it explicitly.
  useEffect(() => { void registerProject({ workspaceId: project.workspaceId, repoPath: "." }).then(() => refreshWorktrees()).catch(reportRuntimeError); }, [refreshWorktrees, reportRuntimeError]);
  const splitStagedRef = useRef(false);

  // Stage the shipped side-by-side layout once a terminal tab exists: a browser tab
  // dropped into its own group is the same path the desktop app takes for a split.
  // The guard checks live state, not just a ref: StrictMode double-invokes this effect
  // and the await below leaves a window where a ref alone still admits a second tab.
  useEffect(() => {
    if (splitStagedRef.current) return;
    if (isNarrow) {
      splitStagedRef.current = true;
      return;
    }
    if (state.layout.tabs.some((tab) => tab.kind === "browser")) {
      splitStagedRef.current = true;
      return;
    }
    const terminalTab = state.layout.tabs.find((tab) => tab.kind !== "browser");
    const groupId = state.layout.focusedGroupId ?? Object.keys(state.layout.tabGroups ?? {})[0];
    if (!terminalTab || !groupId) return;
    splitStagedRef.current = true;
    void (async () => {
      const browserTabId = await store.createBrowserTab(DEMO_BROWSER_URL, "Preview");
      if (browserTabId) store.moveTabToSplit(browserTabId, groupId, "horizontal", "second");
    })().catch(reportRuntimeError);
  }, [isNarrow, state.layout, store, reportRuntimeError]);

  // The daemon and libghostty are not on this page: the terminal view is drawn into the pane's
  // own surface element, and both views read the same scripted session.
  const [terminalHosts, setTerminalHosts] = useState<readonly Element[]>([]);
  const demoSession = sessionFor(state.activeWorktreePath ?? ".");
  const activityVersion = useSyncExternalStore(demoActivity.subscribe, demoActivity.version);
  const paneSessions = useMemo(
    () => Object.fromEntries(Object.entries(state.sessions).map(([id, session]) => [id, { ...session, agentType: "claude" }])),
    [state.sessions],
  );
  const activityByWorktree = useMemo(
    () => Object.fromEntries(state.worktrees.map(({ path }) => {
      const { prompt, working: busy } = sessionFor(path);
      return [path, prompt ? waiting : busy ? working : idle];
    })),
    [activityVersion, state.worktrees],
  );
  const stagedLeaves = useRef(new Set<string>());
  useEffect(() => {
    for (const tab of state.layout.tabs) {
      const pane = state.layout.layoutsByTabId[tab.id];
      if (tab.kind === "browser" || !pane) continue;
      for (const leafId of collectLeafIds(pane.root)) {
        if (stagedLeaves.current.has(leafId)) continue;
        stagedLeaves.current.add(leafId);
        store.setPaneView(tab.id, leafId, "chat");
      }
    }
  }, [state.layout, store]);
  const [activityMode, setActivityMode] = useState<ActivityMode>("worktrees");
  const [sidebarOpen, setSidebarOpen] = useState(() => !isNarrow);
  const [remoteHostId, setRemoteHostId] = useState<string | null>(null);
  const [mailVisited, setMailVisited] = useState(false);
  const [dialog, setDialog] = useState<"settings" | "resources" | "create" | null>(null);
  const [deleting, setDeleting] = useState<Worktree | null>(null);
  const handleActivityModeChange = (next: ActivityMode) => {
    if (next === activityMode) {
      setSidebarOpen((open) => !open);
      return;
    }
    if (next === "mail") setMailVisited(true);
    setActivityMode(next);
    setSidebarOpen(true);
  };
  const toggleSidebar = () => setSidebarOpen((open) => !open);
  const browserMode = useMahoBrowserShell({ active: activityMode === "browser", drawerOpen: sidebarOpen, activity: NO_BROWSER_AGENT, onToggleSidebar: toggleSidebar, onOpenDrawer: sidebarOpen ? undefined : toggleSidebar });
  const openWorktree = (worktree: Worktree) => {
    setActivityMode("worktrees");
    void store.ensureTabForWorktree(worktree);
  };
  const openSupervisedSession = (sessionRef: string) => {
    const lane = DEMO_LANES.find(({ path }) => sessionRef === `local:${path}`);
    const worktree = lane && state.worktrees.find(({ path }) => path === lane.path);
    if (worktree) openWorktree(worktree);
    else {
      setRemoteHostId(WINDOWS_PC);
      setActivityMode("remoteDesktop");
    }
  };
  useEffect(() => on("demo_other_site", () => { toast("This page only has the pricing page. The installed app opens any site."); }), []);
  useEffect(() => {
    const collect = () => {
      const found = [...document.querySelectorAll('[data-testid="terminal-pane-surface"]')];
      setTerminalHosts((known) => found.length === known.length && found.every((host, i) => host === known[i]) ? known : found);
    };
    collect();
    const observer = new MutationObserver(collect);
    observer.observe(document.body, { childList: true, subtree: true });
    return () => observer.disconnect();
  }, []);
  // Every browser tab gets its own copy of the page; panes mount and unmount as tabs change.
  useEffect(() => {
    const send = (frame: HTMLIFrameElement) => frame.contentWindow?.postMessage(pricingPage.get(), location.origin);
    const attach = () => {
      for (const viewport of document.querySelectorAll(BROWSER_VIEWPORT)) {
        if (viewport.querySelector("iframe")) continue;
        const frame = document.createElement("iframe");
        frame.className = "absolute inset-0 h-full w-full border-0 bg-white";
        frame.title = "Pricing page preview";
        frame.onload = () => send(frame);
        frame.src = PRICING_PAGE;
        viewport.appendChild(frame);
      }
    };
    attach();
    const unsubscribe = pricingPage.subscribe(() => document.querySelectorAll<HTMLIFrameElement>(`${BROWSER_VIEWPORT} iframe`).forEach(send));
    const stopReload = on("demo_reload", () => {
      for (const frame of document.querySelectorAll<HTMLIFrameElement>(`${BROWSER_VIEWPORT} iframe`)) if (frame.checkVisibility()) frame.contentWindow?.location.reload();
    });
    const observer = new MutationObserver(attach);
    observer.observe(document.body, { childList: true, subtree: true });
    return () => { observer.disconnect(); unsubscribe(); stopReload(); };
  }, []);
  const openTab = () => {
    const worktree = state.worktrees.find((w) => w.path === state.activeWorktreePath) ?? state.worktrees[0];
    if (worktree) void store.openTab(worktree);
  };
  const action = (fn: (...args: any[]) => any) => (...args: any[]) => void Promise.resolve(fn(...args)).catch(reportRuntimeError);
  const showDesktopRail = !isNarrow;
  const showSidebarDrawer = showDesktopRail && sidebarOpen && activityMode === "worktrees";
  const tabBarLeadingSpacer = isNarrow ? 72 : showSidebarDrawer ? 0 : MAC_TRAFFIC_LIGHT_OVERHANG;
  return <div className="relative h-screen overflow-hidden bg-background">
    <div className="flex h-full min-h-0 select-none font-sans text-foreground">
      {showDesktopRail ? (
        <DesktopActivityBar
          mode={activityMode}
          onModeChange={handleActivityModeChange}
          sidebarOpen={sidebarOpen}
          onToggleSidebar={toggleSidebar}
          onOpenResources={() => setDialog("resources")}
          onOpenSettings={() => setDialog("settings")}
          isMac={true}
        />
      ) : null}
      {showSidebarDrawer ? (
        <Sidebar
          open={true}
          view="worktrees"
          widthMode="worktrees"
          hideViewTabs
          hideRailControls
          isMac={false}
          trafficLightClearancePx={MAC_TRAFFIC_LIGHT_OVERHANG}
          projects={projects}
          activeProjectId={project.workspaceId}
          worktrees={state.worktrees}
          statuses={DEMO_WORKTREE_STATUSES}
          activityByWorktreePath={activityByWorktree}
          agents={store.agents}
          activePath={state.activeWorktreePath ?? ""}
          onSelectWorktree={openWorktree}
          onCreateWorktree={() => setDialog("create")}
          onDeleteWorktree={setDeleting}
        />
      ) : null}
      {activityMode === "supervisor" ? (
        <SupervisorPanelHost {...supervisorSources} onFocusSession={openSupervisedSession} layout="workspace" visible trafficLightClearancePx={MAC_TRAFFIC_LIGHT_OVERHANG} />
      ) : null}
      {browserMode.drawer}
      {activityMode === "remoteDesktop" && sidebarOpen ? <RemoteDesktopActivitySidebar activeHostId={remoteHostId} onSelectHost={setRemoteHostId} /> : null}
      <NativeTerminalVisibilityProvider visible={activityMode === "worktrees"}>
      <div hidden={activityMode !== "worktrees"} className={`${activityMode === "worktrees" ? "flex" : "hidden"} h-full min-w-0 flex-1 flex-col overflow-hidden bg-background`}><TerminalSplitView layout={state.layout} sessions={paneSessions} unreadTabIds={state.unreadTabIds} activityByTabId={store.tabActivity} agents={DEMO_AGENTS} defaultAgentId="claude" leadingSpacer={tabBarLeadingSpacer} onOpenSettings={() => setDialog("settings")} onLaunchAgent={openTab} onActivateTab={store.activateTab} onCloseTab={action(store.closeTab)} onMoveTabToGroup={store.moveTabToGroup} onRenameTab={store.renameTab} onToggleTabPin={store.setTabPinned} onCloseOtherTabs={store.closeOtherTabs} onCloseTabsToRight={store.closeTabsToRight} onCloseTabsToLeft={store.closeTabsToLeft} onSplitPane={() => undefined} onClosePane={() => undefined} onMoveTabToSplit={() => undefined} chatViewAvailable onSetPaneView={store.setPaneView} renderChatPane={renderDemoChat} onSetRatio={store.setPaneRatio} onSetGroupRatio={store.setTabGroupRatio} onSwapPanes={store.swapPanes} onFocusPane={store.focusPane} onAddTab={openTab} onAddBrowserTab={() => void store.createBrowserTab(DEMO_BROWSER_URL, "Preview")} onNavigateBrowserTab={(id, url) => void store.navigateBrowserTab(id, url)} onReloadBrowserTab={(id) => void store.reloadBrowserTab(id)} /></div>
      </NativeTerminalVisibilityProvider>
      {browserMode.canvas}
      <GlobalRemoteDesktopCanvas active={activityMode === "remoteDesktop"} activeHostId={remoteHostId} onSelectHost={setRemoteHostId} />
      {mailVisited ? (
        <section aria-label="Mail" hidden={activityMode !== "mail"} className={`${activityMode === "mail" ? "flex" : "hidden"} h-full min-w-0 flex-1 overflow-hidden bg-background`}>
          <MailPane visible={activityMode === "mail"} trafficLightClearancePx={MAC_TRAFFIC_LIGHT_OVERHANG} />
        </section>
      ) : null}
    </div>
    {/* The desktop window gets native macOS controls; the rail clears the 36px titlebar strip
       and the drawer/tab strip clears the remaining horizontal overhang. */}
    <div className="pointer-events-none absolute left-0 top-0 z-30 flex h-titlebar items-center gap-2 pl-3.5">
      <i className="h-3 w-3 rounded-full bg-[#ff5f57]" />
      <i className="h-3 w-3 rounded-full bg-[#febc2e]" />
      <i className="h-3 w-3 rounded-full bg-[#28c840]" />
    </div>
    {browserMode.overlays}
    <Suspense fallback={null}>
      {dialog === "settings" ? <SettingsDialog open onClose={() => setDialog(null)} hasActiveWorkspaceBrowser={false} /> : null}
      {dialog === "resources" ? <SystemResourcesDialog onClose={() => setDialog(null)} /> : null}
    </Suspense>
    {dialog === "create" ? (
      <AddWorktreeDialog
        project={project}
        agents={DEMO_AGENTS}
        defaultAgentId="claude"
        onClose={() => setDialog(null)}
        onCreated={async (worktree) => { await refreshWorktrees(); openWorktree(worktree); }}
      />
    ) : null}
    {deleting ? (
      <WorktreeDeleteDialog
        workspaceId={project.workspaceId}
        project={project}
        worktree={deleting}
        onClose={() => setDeleting(null)}
        onDeleted={() => {
          if (deleting.path === state.activeWorktreePath) openWorktree(state.worktrees[0]);
          void refreshWorktrees();
        }}
      />
    ) : null}
    <ContextMenuHost />
    <Toaster />
    {terminalHosts.map((host, i) => createPortal(<DemoTerminal session={demoSession} />, host, String(i)))}
  </div>;
}
