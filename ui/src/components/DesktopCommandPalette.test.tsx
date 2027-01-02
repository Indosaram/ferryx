import { fireEvent, render, screen, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { setAdvancedFeaturesFallbackForTests } from "../lib/advancedFeatures";
import type { AttentionItem } from "../lib/attentionTypes";
import { publishMailPaletteBridge } from "../lib/commandPalette/mailBridge";
import { clearPaletteMru, loadPaletteMru, recordPaletteMru } from "../lib/commandPalette/mru";
import type { RegisteredProject } from "../lib/tauri";
import type { Worktree } from "../lib/types";
import { isMacShortcutPlatform } from "../lib/shortcuts";
import { browserStore } from "../state/browserStore";
import { remoteHostStore } from "../state/remoteHostStore";
import type { WorkspaceActivitySource, WorkspaceState } from "../state/workspaceStore";
import { DesktopCommandPalette } from "./DesktopCommandPalette";

vi.mock("../lib/browserTauri", () => ({
  focusAppWebview: vi.fn().mockResolvedValue(undefined),
  focusBrowser: vi.fn().mockResolvedValue(undefined),
}));

const activeProject: RegisteredProject = {
  workspaceId: "ws-ferryx",
  repoRoot: "/code/ferryx",
  gitRoot: "/code/ferryx",
};

const otherProject: RegisteredProject = {
  workspaceId: "ws-site",
  repoRoot: "/code/site",
  gitRoot: "/code/site",
};

const wtMain: Worktree = {
  path: "/code/ferryx",
  head: "aaa111",
  branch: "refs/heads/main",
  bare: false,
  detached: false,
  locked: null,
  prunable: null,
};

const wtFeature: Worktree = {
  path: "/code/ferryx/.ferryx-worktrees/ws-ferryx/fix-palette",
  head: "bbb222",
  branch: "refs/heads/ferryx/ws-ferryx/fix-palette",
  bare: false,
  detached: false,
  locked: null,
  prunable: null,
};

const wtSite: Worktree = {
  path: "/code/site",
  head: "ccc333",
  branch: "refs/heads/main",
  bare: false,
  detached: false,
  locked: null,
  prunable: null,
};

const stubActivityViews = {
  agents: [],
  tabActivity: {},
  worktreeActivity: {},
  worktreeActivityByKey: {},
  paneActivityBySessionId: {},
  parkedSnapshots: [],
  sessionStatus: {},
  attentionBySessionId: {},
} as unknown as ReturnType<WorkspaceActivitySource["getViews"]>;

const stubActivity: WorkspaceActivitySource = {
  subscribe: () => () => {},
  getState: () => makeWorkspaceState(),
  getViews: () => stubActivityViews,
  setInputs: () => {},
  publishInputs: () => {},
};

function makeWorkspaceState(): WorkspaceState {
  return {
    workspaceId: "ws-ferryx",
    repoRoot: "/code/ferryx",
    worktrees: [wtMain, wtFeature],
    activeWorktreePath: wtMain.path,
    sessions: {},
    layout: {
      tabs: [
        { id: "tab-1", label: "main", sessionId: "s-1" },
        { id: "tab-2", label: "claude-agent", sessionId: "s-2" },
      ],
      activeTabId: "tab-1",
      layoutsByTabId: {
        "tab-1": { root: { type: "leaf", leafId: "leaf-1" }, activeLeafId: "leaf-1", sessionIdsByLeafId: { "leaf-1": "s-1" } },
        "tab-2": { root: { type: "leaf", leafId: "leaf-2" }, activeLeafId: "leaf-2", sessionIdsByLeafId: { "leaf-2": "s-2" } },
      },
    },
  } as unknown as WorkspaceState;
}

describe("DesktopCommandPalette", () => {
  beforeEach(() => {
    window.localStorage.clear();
    setAdvancedFeaturesFallbackForTests(true);
    clearPaletteMru();
    publishMailPaletteBridge(null);
    browserStore.reset();
    remoteHostStore.reset();
  });

  afterEach(() => {
    publishMailPaletteBridge(null);
    remoteHostStore.reset();
  });

  it("surfaces Attention, MRU bounce-back, multi-project worktrees, settings 13 sections, browser tabs, remote machines, and mail commands", () => {
    const onSelectActivityMode = vi.fn();
    const onSelectWorktree = vi.fn();
    const onSelectProject = vi.fn();
    const onSelectTab = vi.fn();
    const onFocusInboxItem = vi.fn();
    const onOpenSettings = vi.fn();
    const onOpenBrowserFullscreen = vi.fn();
    const onOpenBrowserBeside = vi.fn();
    const onOpenRemoteDesktop = vi.fn();
    const onOpenRemoteDesktopBeside = vi.fn();
    const onRenameTab = vi.fn();
    const onCreateWorktree = vi.fn();
    const onOpenMail = vi.fn();
    const mailCompose = vi.fn();

    // Seed MRU: active is wtMain, previous is wtFeature
    recordPaletteMru(`wt:ws-ferryx:${wtFeature.path}`);
    recordPaletteMru(`wt:ws-ferryx:${wtMain.path}`);

    // Seed open browser tabs (one normal, one private)
    browserStore.upsertTab({ browserId: "b-public", url: "https://github.com/ferryx/app", title: "Ferryx PR", spaceId: "space-default" });
    browserStore.upsertTab({ browserId: "b-private", url: "https://secret.example", title: "Private Doc", spaceId: "space-default", private: true });

    // Seed paired online remote host
    remoteHostStore.upsertHost({
      hostId: "host-omarchy",
      name: "omarchy",
      displayName: "Omarchy Box",
      address: "https://relay.example",
      transport: "relay",
      authStatus: "paired",
      grantScope: "machine",
      online: true,
    });

    // Seed Mail bridge
    publishMailPaletteBridge({
      commands: [{ id: "new-email", label: "New Email", category: "compose", handler: mailCompose }],
      openCompose: mailCompose,
    });

    const inboxItem: AttentionItem = {
      key: { type: "session", hostId: "local", backendSessionId: "s-2" },
      kind: "question",
      shelf: "stage",
      status: { type: "active" },
      title: "Agent needs answer",
      body: "Waiting for confirmation",
      episodeId: null,
      workspaceLabel: "ferryx",
      worktreeLabel: "fix-palette",
      agentLabel: null,
      target: { type: "session", hostId: "local", backendSessionId: "s-2", workspaceHint: "ws-ferryx" },
      promptAction: null,
      createdAtMs: Date.now(),
      updatedAtMs: Date.now(),
      turnDurationMs: null,
      bannerShown: true,
      muted: false,
    };

    render(
      <DesktopCommandPalette
        open
        activityMode="browser"
        projects={[activeProject, otherProject]}
        activeProject={activeProject}
        state={makeWorkspaceState()}
        inactiveProjectWorktrees={{ "ws-site": [wtSite] }}
        activity={stubActivity}
        inboxItems={[inboxItem]}
        shortcutHandlers={{
          "tab.select1": vi.fn(),
          "workspace.select1": vi.fn(),
          "sidebar.left.toggle": vi.fn(),
        }}
        shortcutContext={{ hasActiveTab: true, hasActiveWorktree: true }}
        onSelectProject={onSelectProject}
        onSelectWorktree={onSelectWorktree}
        onSelectTab={onSelectTab}
        onSelectActivityMode={onSelectActivityMode}
        onFocusInboxItem={onFocusInboxItem}
        onCreateWorktree={onCreateWorktree}
        onRenameTab={onRenameTab}
        onOpenBrowserFullscreen={onOpenBrowserFullscreen}
        onOpenBrowserBeside={onOpenBrowserBeside}
        onOpenRemoteDesktop={onOpenRemoteDesktop}
        onOpenRemoteDesktopBeside={onOpenRemoteDesktopBeside}
        onOpenMail={onOpenMail}
        onOpenSettings={onOpenSettings}
        onClose={vi.fn()}
      />,
    );

    const dialog = screen.getByRole("dialog", { name: "Command palette" });
    const input = screen.getByRole("combobox", { name: "Search commands" });

    // 1. Attention is first, Recent has previous worktree, Private browser tab is excluded outside private context
    expect(within(dialog).getByRole("region", { name: "Needs Attention" })).toBeInTheDocument();
    expect(within(dialog).getByRole("region", { name: "Recent" })).toHaveTextContent("fix-palette");
    expect(within(dialog).queryByText("Private Doc")).not.toBeInTheDocument();
    expect(within(dialog).getByText("Ferryx PR")).toBeInTheDocument();
    expect(within(dialog).getByText("Omarchy Box")).toBeInTheDocument();

    // Numbered shortcuts are excluded from Commands
    expect(dialog.querySelector('[data-command-id="tab.select1"]')).toBeNull();
    expect(dialog.querySelector('[data-command-id="workspace.select1"]')).toBeNull();

    // 2. Selecting a worktree while in Browser mode switches activityMode to "worktrees"
    fireEvent.change(input, { target: { value: "site" } });
    const worktreesRegion = within(dialog).getByRole("region", { name: "Worktrees" });
    fireEvent.click(within(worktreesRegion).getByRole("button", { name: /site/i }));
    expect(onSelectActivityMode).toHaveBeenCalledWith("worktrees");
    expect(onSelectWorktree).toHaveBeenCalledWith(wtSite);

    // 3. Settings scope `,` searches all 14 sections (including MCP) by keyword
    fireEvent.change(input, { target: { value: ",scrollback" } });
    fireEvent.click(within(dialog).getByRole("button", { name: /Settings: Terminal/i }));
    expect(onOpenSettings).toHaveBeenCalledWith("terminal");
    fireEvent.change(input, { target: { value: ",mcp" } });
    fireEvent.click(within(dialog).getByRole("button", { name: /Settings: MCP Server/i }));
    expect(onOpenSettings).toHaveBeenCalledWith("mcp");

    // 4. Browser tab Alt+Enter opens beside terminal without reloading
    fireEvent.change(input, { target: { value: "@Ferryx PR" } });
    fireEvent.keyDown(input, { key: "Enter", altKey: true });
    expect(onOpenBrowserBeside).toHaveBeenCalledWith("b-public");
    expect(loadPaletteMru()[0]).toBe("browser:b-public");

    // 5. Remote machine Alt+Enter opens beside terminal
    fireEvent.change(input, { target: { value: "@Omarchy" } });
    fireEvent.keyDown(input, { key: "Enter", altKey: true });
    expect(onOpenRemoteDesktopBeside).toHaveBeenCalledWith("host-omarchy");

    // 6. Mail bridge command works from outside Mail mode (opens Mail + runs handler)
    fireEvent.change(input, { target: { value: ">New Email" } });
    fireEvent.click(within(dialog).getByRole("button", { name: /Mail: New Email/i }));
    expect(onOpenMail).toHaveBeenCalledOnce();
    expect(mailCompose).toHaveBeenCalledOnce();

    // 7. Tab sub-actions -> inline Rename prompt (cross-platform Mod+.)
    const isMac = isMacShortcutPlatform();
    fireEvent.change(input, { target: { value: "claude-agent" } });
    fireEvent.keyDown(input, { key: ".", metaKey: isMac, ctrlKey: !isMac });
    const renameBtn = within(dialog).getByRole("button", { name: /Rename tab/i });
    fireEvent.click(renameBtn);
    const renameInput = within(dialog).getByRole("textbox", { name: "Rename tab" });
    fireEvent.change(renameInput, { target: { value: "Review PR" } });
    fireEvent.keyDown(renameInput, { key: "Enter" });
    expect(onRenameTab).toHaveBeenCalledWith("tab-2", "Review PR");
  });

  it("leaves the tab and the remote desktop on screen out of Recent, but only in the mode that shows them", () => {
    remoteHostStore.upsertHost({
      hostId: "host-omarchy",
      name: "omarchy",
      displayName: "Omarchy Box",
      address: "https://relay.example",
      transport: "relay",
      authStatus: "paired",
      grantScope: "machine",
      online: true,
    });
    recordPaletteMru("tab:ws-ferryx:tab-2");
    recordPaletteMru("rd:host-omarchy");
    recordPaletteMru("tab:ws-ferryx:tab-1");
    const split = makeWorkspaceState();
    split.layout.layoutsByTabId!["tab-1"].contentsByLeafId = { "leaf-1": { kind: "remoteDesktop", hostId: "host-omarchy" } };
    const palette = (activityMode: "worktrees" | "remoteDesktop", state = makeWorkspaceState()) => (
      <DesktopCommandPalette
        open
        activityMode={activityMode}
        projects={[activeProject]}
        activeProject={activeProject}
        state={state}
        inactiveProjectWorktrees={{}}
        activity={stubActivity}
        inboxItems={[]}
        remoteDesktopHostId="host-omarchy"
        onSelectProject={vi.fn()}
        onSelectWorktree={vi.fn()}
        onSelectTab={vi.fn()}
        onSelectActivityMode={vi.fn()}
        onFocusInboxItem={vi.fn()}
        onOpenSettings={vi.fn()}
        onClose={vi.fn()}
      />
    );
    const recentIds = () =>
      within(screen.getByRole("region", { name: "Recent" }))
        .getAllByText(/^(main|claude-agent|Omarchy Box)$/)
        .map((node) => node.textContent);

    const { rerender } = render(palette("worktrees"));
    expect(recentIds()).toEqual(["Omarchy Box", "claude-agent"]);
    rerender(palette("remoteDesktop"));
    expect(recentIds()).toEqual(["main", "claude-agent"]);
    // A Remote Desktop pane focused in a worktree split is on screen too.
    rerender(palette("worktrees", split));
    expect(recentIds()).toEqual(["claude-agent"]);
  });

  it("does not focus a hidden Maho browser webview when dismissed outside Browser mode", async () => {
    const browserTauri = await import("../lib/browserTauri");
    const focusBrowserSpy = vi.mocked(browserTauri.focusBrowser);
    focusBrowserSpy.mockClear();
    browserStore.upsertTab({
      browserId: "b-hidden",
      url: "https://example.com",
      title: "Hidden Browser Tab",
      spaceId: "space-default",
    });
    const hasFocusSpy = vi.spyOn(document, "hasFocus").mockReturnValue(false);

    const state = makeWorkspaceState();
    const { rerender } = render(
      <DesktopCommandPalette
        open={true}
        activityMode="worktrees"
        projects={[activeProject]}
        activeProject={activeProject}
        state={state}
        inactiveProjectWorktrees={{}}
        activity={stubActivity}
        inboxItems={[]}
        onSelectProject={vi.fn()}
        onSelectWorktree={vi.fn()}
        onSelectTab={vi.fn()}
        onSelectActivityMode={vi.fn()}
        onFocusInboxItem={vi.fn()}
        onOpenSettings={vi.fn()}
        onClose={vi.fn()}
      />,
    );

    rerender(
      <DesktopCommandPalette
        open={false}
        activityMode="worktrees"
        projects={[activeProject]}
        activeProject={activeProject}
        state={state}
        inactiveProjectWorktrees={{}}
        activity={stubActivity}
        inboxItems={[]}
        onSelectProject={vi.fn()}
        onSelectWorktree={vi.fn()}
        onSelectTab={vi.fn()}
        onSelectActivityMode={vi.fn()}
        onFocusInboxItem={vi.fn()}
        onOpenSettings={vi.fn()}
        onClose={vi.fn()}
      />,
    );
    expect(focusBrowserSpy).not.toHaveBeenCalled();
    hasFocusSpy.mockRestore();
  });

  it("passes explicit target worktree and tabId on New terminal tab and Restart pane sub-actions", () => {
    const isMac = isMacShortcutPlatform();
    const state = makeWorkspaceState();
    const onAddTerminalTab = vi.fn();
    const onRestartPane = vi.fn();
    const onSelectWorktree = vi.fn();
    const onSelectActivityMode = vi.fn();

    render(
      <DesktopCommandPalette
        open={true}
        activityMode="mail"
        projects={[activeProject]}
        activeProject={activeProject}
        state={state}
        inactiveProjectWorktrees={{}}
        activity={stubActivity}
        inboxItems={[]}
        onSelectProject={vi.fn()}
        onSelectWorktree={onSelectWorktree}
        onSelectTab={vi.fn()}
        onSelectActivityMode={onSelectActivityMode}
        onFocusInboxItem={vi.fn()}
        onAddTerminalTab={onAddTerminalTab}
        onRestartPane={onRestartPane}
        onOpenSettings={vi.fn()}
        onClose={vi.fn()}
      />,
    );

    const dialog = screen.getByRole("dialog", { name: "Command palette" });
    const input = within(dialog).getByRole("combobox");
    fireEvent.change(input, { target: { value: "fix-palette" } });
    fireEvent.keyDown(input, { key: ".", metaKey: isMac, ctrlKey: !isMac });
    fireEvent.click(within(dialog).getByRole("button", { name: /New terminal tab/i }));
    expect(onAddTerminalTab).toHaveBeenCalledWith(undefined, wtFeature);
    expect(onSelectActivityMode).toHaveBeenCalledWith("worktrees");
    // Selecting an empty worktree opens a tab in it, so doing both would leave two tabs.
    expect(onSelectWorktree).not.toHaveBeenCalled();

    // Pop back out of Actions mode since the test keeps `open={true}` after `onClose`.
    fireEvent.click(within(dialog).getByRole("button", { name: "Back to commands" }));
    fireEvent.change(within(dialog).getByRole("combobox"), { target: { value: "claude-agent" } });
    fireEvent.keyDown(within(dialog).getByRole("combobox"), { key: ".", metaKey: isMac, ctrlKey: !isMac });
    fireEvent.click(within(dialog).getByRole("button", { name: /Restart pane/i }));
    expect(onRestartPane).toHaveBeenCalledWith("tab-2");
  });

  it("lists declarative workspace actions and invokes onRunWorkspaceAction", () => {
    const state = makeWorkspaceState();
    const onRunWorkspaceAction = vi.fn();
    const onClose = vi.fn();
    const action = {
      id: "lint-ui",
      label: "Lint Frontend",
      description: "Run ESLint on ui/src",
      command: "bun",
      args: ["run", "lint"],
      cwdRelative: "ui",
      confirm: true,
      category: "lint" as const,
    };

    render(
      <DesktopCommandPalette
        open={true}
        activityMode="worktrees"
        projects={[activeProject]}
        activeProject={activeProject}
        state={state}
        inactiveProjectWorktrees={{}}
        activity={stubActivity}
        inboxItems={[]}
        workspaceActions={[action]}
        onRunWorkspaceAction={onRunWorkspaceAction}
        onSelectProject={vi.fn()}
        onSelectWorktree={vi.fn()}
        onSelectTab={vi.fn()}
        onSelectActivityMode={vi.fn()}
        onFocusInboxItem={vi.fn()}
        onOpenSettings={vi.fn()}
        onClose={onClose}
      />,
    );

    const dialog = screen.getByRole("dialog", { name: "Command palette" });
    const input = within(dialog).getByRole("combobox");
    fireEvent.change(input, { target: { value: "> Lint Frontend" } });
    fireEvent.click(within(dialog).getByRole("button", { name: /Lint Frontend/i }));

    expect(onRunWorkspaceAction).toHaveBeenCalledWith(action);
    expect(onClose).toHaveBeenCalled();
  });

  it("displays friendly host names instead of raw relay URLs on Needs Attention items", () => {
    const relayHostId = "https://relay.ferryx.dev/host/79b83fa8-5857-4934-9f20-ea220eb946f9";
    remoteHostStore.upsertHost({
      hostId: relayHostId,
      machineId: "79b83fa8-5857-4934-9f20-ea220eb946f9",
      name: "Mac Studio",
      displayName: "Mac Studio",
      address: "https://relay.ferryx.dev",
      relayOrigin: "https://relay.ferryx.dev",
      transport: "relay",
      authStatus: "paired",
      grantScope: "machine",
      online: true,
    });

    const remoteInboxItem: AttentionItem = {
      key: { type: "session", hostId: relayHostId, backendSessionId: "s-remote" },
      kind: "completed",
      shelf: "center",
      status: { type: "active" },
      title: "Claude finished",
      body: "ferryx",
      episodeId: null,
      workspaceLabel: "ferryx",
      worktreeLabel: null,
      agentLabel: "Claude",
      target: { type: "session", hostId: relayHostId, backendSessionId: "s-remote", workspaceHint: "ferryx" },
      promptAction: null,
      createdAtMs: Date.now(),
      updatedAtMs: Date.now(),
      turnDurationMs: null,
      bannerShown: true,
      muted: false,
    };

    render(
      <DesktopCommandPalette
        open={true}
        activityMode="worktrees"
        projects={[activeProject]}
        activeProject={activeProject}
        state={makeWorkspaceState()}
        inactiveProjectWorktrees={{}}
        activity={stubActivity}
        inboxItems={[remoteInboxItem]}
        onSelectProject={vi.fn()}
        onSelectWorktree={vi.fn()}
        onSelectTab={vi.fn()}
        onSelectActivityMode={vi.fn()}
        onFocusInboxItem={vi.fn()}
        onOpenSettings={vi.fn()}
        onClose={vi.fn()}
      />,
    );

    const dialog = screen.getByRole("dialog", { name: "Command palette" });
    const row = within(dialog).getByRole("button", { name: /Claude finished/i });
    expect(row).toHaveTextContent("ferryx · Mac Studio");
    expect(row).not.toHaveTextContent("https://relay.ferryx.dev");
  });

  it("falls back to a short computer label for unlisted relay URLs on Needs Attention items", () => {
    const unknownRelayHostId = "https://relay.ferryx.dev/host/abcdef12-0000-4000-8000-000000000000";
    const unknownItem: AttentionItem = {
      key: { type: "session", hostId: unknownRelayHostId, backendSessionId: "s-unknown" },
      kind: "completed",
      shelf: "center",
      status: { type: "active" },
      title: "Antigravity finished",
      body: "project",
      episodeId: null,
      workspaceLabel: "project",
      worktreeLabel: null,
      agentLabel: "Antigravity",
      target: { type: "session", hostId: unknownRelayHostId, backendSessionId: "s-unknown", workspaceHint: "project" },
      promptAction: null,
      createdAtMs: Date.now(),
      updatedAtMs: Date.now(),
      turnDurationMs: null,
      bannerShown: true,
      muted: false,
    };

    render(
      <DesktopCommandPalette
        open={true}
        activityMode="worktrees"
        projects={[activeProject]}
        activeProject={activeProject}
        state={makeWorkspaceState()}
        inactiveProjectWorktrees={{}}
        activity={stubActivity}
        inboxItems={[unknownItem]}
        onSelectProject={vi.fn()}
        onSelectWorktree={vi.fn()}
        onSelectTab={vi.fn()}
        onSelectActivityMode={vi.fn()}
        onFocusInboxItem={vi.fn()}
        onOpenSettings={vi.fn()}
        onClose={vi.fn()}
      />,
    );

    const dialog = screen.getByRole("dialog", { name: "Command palette" });
    const row = within(dialog).getByRole("button", { name: /Antigravity finished/i });
    expect(row).toHaveTextContent("project · Computer abcd");
    expect(row).not.toHaveTextContent("https://relay.ferryx.dev");
  });
});
