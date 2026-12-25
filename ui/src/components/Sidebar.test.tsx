import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import type { Worktree } from "../lib/types";
import type { AttentionItem } from "../lib/attentionTypes";
import { resetSessionStatusStoreForTests } from "../lib/sessionStatusStore";
import { contrastRatio, type ThemeRgbColor } from "../lib/themePalettes";
import { clearWorkspaceSnapshot, getWorkspaceSnapshot, setWorkspaceSnapshot } from "../state/workspaceSnapshotCache";
import type { WorkspaceState } from "../state/workspaceStore";
import { SIDEBAR_COLLAPSED_PROJECTS_STORAGE_KEY, SIDEBAR_WIDTH_STORAGE_KEY, Sidebar } from "./Sidebar";

const tauriMocks = vi.hoisted(() => ({
  resetAgentState: vi.fn(async () => undefined),
}));

vi.mock("../lib/tauri", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../lib/tauri")>();
  return {
    ...actual,
    resetAgentState: tauriMocks.resetAgentState,
  };
});

const toastMocks = vi.hoisted(() => ({
  info: vi.fn(),
  success: vi.fn(),
  error: vi.fn(),
}));

vi.mock("sonner", () => ({
  toast: toastMocks,
}));

const nativeMenu = vi.hoisted(() => ({
  openNativePopupMenu: vi.fn(),
}));

vi.mock("../lib/nativeMenu", () => ({
  openNativePopupMenu: nativeMenu.openNativePopupMenu,
}));

function lastSidebarMenuCall(): { items: Array<{ kind: string; id?: string; label?: string; enabled?: boolean }>; onAction: (id: string) => void } {
  const calls = nativeMenu.openNativePopupMenu.mock.calls;
  const last = calls[calls.length - 1];
  return { items: last[1], onAction: last[3] };
}

const worktree: Worktree = {
  path: "/repo/main",
  head: "abc123",
  branch: "refs/heads/orca/ws/main",
  bare: false,
  detached: false,
  locked: null,
  prunable: null,
};

const defaultWorktree: Worktree = {
  path: "/repos/default/feature",
  head: "def456",
  branch: "refs/heads/orca/default/feature",
  bare: false,
  detached: false,
  locked: null,
  prunable: null,
};

const qaWorktree: Worktree = {
  path: "/repos/rorca-qa/regression",
  head: "789abc",
  branch: "refs/heads/orca/rorca-qa/regression",
  bare: false,
  detached: false,
  locked: null,
  prunable: null,
};

const accordionProjects = [
  { workspaceId: "default", repoRoot: "/repos/default", gitRoot: "/repos/default" },
  { workspaceId: "rorca-qa", repoRoot: "/repos/rorca-qa", gitRoot: "/repos/rorca-qa" },
];

function projectRow(workspaceId: string) {
  return screen.getByRole("button", { name: workspaceId });
}

function projectToggle(workspaceId: string) {
  return screen.getByRole("button", { name: new RegExp(`^(Expand|Collapse) ${workspaceId}$`) });
}

beforeEach(() => {
  localStorage.clear();
  localStorage.setItem("ferryx.sidebar.showWorktrees", "true");
});
afterEach(() => { cleanup(); resetSessionStatusStoreForTests(); });

const projects = [
  { workspaceId: "maho-workspace", repoRoot: "/repos/maho-workspace", gitRoot: "/repos/maho-workspace" },
  { workspaceId: "content-intel-dashboard", repoRoot: "/repos/content-intel-dashboard", gitRoot: "/repos/content-intel-dashboard" },
];

function baseProps(overrides: Record<string, unknown> = {}) {
  return {
    worktrees: [worktree],
    agents: [],
    activePath: worktree.path,
    onSelectWorktree: vi.fn(),
    onCreateWorktree: vi.fn(),
    onAddProject: vi.fn(),
    onOpenSettings: vi.fn(),
    onToggle: vi.fn(),
    ...overrides,
  } as any;
}

function renderSidebar(overrides: Record<string, unknown> = {}) {
  return render(<Sidebar {...baseProps(overrides)} />);
}

describe("Sidebar navigation", () => {
  it("starts a tabless active workspace collapsed even when saved as expanded", () => {
    localStorage.setItem(SIDEBAR_COLLAPSED_PROJECTS_STORAGE_KEY, JSON.stringify([]));
    renderSidebar({
      projects: accordionProjects,
      activeProjectId: "default",
      worktrees: [defaultWorktree],
      emptyWorkspaceIds: ["default"],
    });

    expect(projectToggle("default")).toHaveAttribute("aria-expanded", "false");
    expect(screen.queryByRole("list", { name: "default worktrees" })).not.toBeInTheDocument();
  });

  it.each(["chevron", "project name"])("expands a tabless workspace and reveals worktrees after clicking its %s", (target) => {
    renderSidebar({
      projects: accordionProjects,
      activeProjectId: "default",
      worktrees: [defaultWorktree],
      emptyWorkspaceIds: ["default"],
    });

    expect(projectToggle("default")).toHaveAttribute("aria-expanded", "false");
    expect(screen.queryByRole("list", { name: "default worktrees" })).not.toBeInTheDocument();

    fireEvent.click(target === "chevron" ? projectToggle("default") : projectRow("default"));

    expect(projectToggle("default")).toHaveAttribute("aria-expanded", "true");
    const list = screen.getByRole("list", { name: "default worktrees" });
    expect(list).toBeInTheDocument();
    expect(within(list).getByRole("button", { name: /feature/ })).toBeInTheDocument();
  });

  it("reveals the primary worktree when expanding an empty workspace that has only a primary root", () => {
    const primaryWorktree: Worktree = {
      path: "/repos/default",
      head: "def123",
      branch: "refs/heads/main",
      bare: false,
      detached: false,
      locked: null,
      prunable: null,
    };
    renderSidebar({
      projects: accordionProjects,
      activeProjectId: "default",
      worktrees: [primaryWorktree],
      emptyWorkspaceIds: ["default"],
    });

    expect(projectToggle("default")).toHaveAttribute("aria-expanded", "false");
    fireEvent.click(projectToggle("default"));

    expect(projectToggle("default")).toHaveAttribute("aria-expanded", "true");
    const list = screen.getByRole("list", { name: "default worktrees" });
    expect(within(list).getByRole("button", { name: /main/ })).toBeInTheDocument();
  });

  it("collapses when the final tab closes and restores rows after a tab opens without clicks", () => {
    const props = baseProps({
      projects: accordionProjects,
      activeProjectId: "default",
      worktrees: [defaultWorktree],
      emptyWorkspaceIds: [],
    });
    const view = render(<Sidebar {...props} />);
    expect(screen.getByRole("list", { name: "default worktrees" })).toBeInTheDocument();

    view.rerender(<Sidebar {...props} emptyWorkspaceIds={["default"]} />);
    expect(projectToggle("default")).toHaveAttribute("aria-expanded", "false");
    expect(screen.queryByRole("list", { name: "default worktrees" })).not.toBeInTheDocument();

    view.rerender(<Sidebar {...props} emptyWorkspaceIds={[]} />);
    expect(projectToggle("default")).toHaveAttribute("aria-expanded", "true");
    expect(screen.getByRole("list", { name: "default worktrees" })).toBeInTheDocument();
  });

  it("toggles expansion when clicked while empty and auto-collapses when the final tab closes", () => {
    const props = baseProps({
      projects: accordionProjects,
      activeProjectId: "default",
      worktrees: [defaultWorktree],
      emptyWorkspaceIds: [],
    });
    const view = render(<Sidebar {...props} />);
    expect(screen.getByRole("list", { name: "default worktrees" })).toBeInTheDocument();

    // Collapse when empty
    view.rerender(<Sidebar {...props} emptyWorkspaceIds={["default"]} />);
    expect(projectToggle("default")).toHaveAttribute("aria-expanded", "false");
    expect(screen.queryByRole("list", { name: "default worktrees" })).not.toBeInTheDocument();

    // Click toggle while empty expands and reveals worktrees
    fireEvent.click(projectToggle("default"));
    expect(projectToggle("default")).toHaveAttribute("aria-expanded", "true");
    const list = screen.getByRole("list", { name: "default worktrees" });
    expect(list).toBeInTheDocument();
    expect(within(list).getByRole("button", { name: /feature/ })).toBeInTheDocument();

    // Clicking again collapses
    fireEvent.click(projectToggle("default"));
    expect(projectToggle("default")).toHaveAttribute("aria-expanded", "false");
    expect(screen.queryByRole("list", { name: "default worktrees" })).not.toBeInTheDocument();

    // Normal tab reopening restores expansion
    view.rerender(<Sidebar {...props} emptyWorkspaceIds={[]} />);
    expect(projectToggle("default")).toHaveAttribute("aria-expanded", "true");
    expect(screen.getByRole("list", { name: "default worktrees" })).toBeInTheDocument();

    // Normal toggling permitted now that it is not empty
    fireEvent.click(projectToggle("default"));
    expect(projectToggle("default")).toHaveAttribute("aria-expanded", "false");
    expect(screen.queryByRole("list", { name: "default worktrees" })).not.toBeInTheDocument();

    fireEvent.click(projectToggle("default"));
    expect(projectToggle("default")).toHaveAttribute("aria-expanded", "true");
    expect(screen.getByRole("list", { name: "default worktrees" })).toBeInTheDocument();
  });

  it("renders cached worktrees for a newly active project while active store rows are temporarily empty", () => {
    localStorage.setItem(SIDEBAR_COLLAPSED_PROJECTS_STORAGE_KEY, JSON.stringify([]));
    const cachedWorktree: Worktree = {
      path: "/repos/alpha/feature",
      head: "123456",
      branch: "refs/heads/orca/alpha/feature",
      bare: false,
      detached: false,
      locked: null,
      prunable: null,
    };
    const projects = [
      { workspaceId: "alpha", repoRoot: "/repos/alpha", gitRoot: "/repos/alpha" },
      { workspaceId: "beta", repoRoot: "/repos/beta", gitRoot: "/repos/beta" },
    ];

    renderSidebar({
      projects,
      activeProjectId: "alpha",
      worktrees: [],
      inactiveProjectWorktrees: { alpha: [cachedWorktree] },
    });

    const alphaList = screen.getByRole("list", { name: "alpha worktrees" });
    expect(within(alphaList).getByRole("button", { name: /feature/ })).toBeInTheDocument();
  });

  it("renders local worktrees for an inactive project immediately when opened while active project is empty", () => {
    localStorage.setItem(SIDEBAR_COLLAPSED_PROJECTS_STORAGE_KEY, JSON.stringify([]));
    const projects = [
      { workspaceId: "alpha", repoRoot: "/repos/alpha", gitRoot: "/repos/alpha" },
      { workspaceId: "beta", repoRoot: "/repos/beta", gitRoot: "/repos/beta" },
    ];
    const betaMain: Worktree = {
      path: "/repos/beta",
      head: "b111",
      branch: "refs/heads/main",
      bare: false,
      detached: false,
      locked: null,
      prunable: null,
    };
    const betaFeature: Worktree = {
      path: "/repos/beta/.orca-worktrees/wt-feat",
      head: "b222",
      branch: "refs/heads/orca/beta/feat",
      bare: false,
      detached: false,
      locked: null,
      prunable: null,
    };

    renderSidebar({
      projects,
      activeProjectId: "alpha",
      worktrees: [],
      inactiveProjectWorktrees: { beta: [betaMain, betaFeature] },
    });

    const betaList = screen.getByRole("list", { name: "beta worktrees" });
    expect(within(betaList).getByRole("button", { name: /main/ })).toBeInTheDocument();
    expect(within(betaList).getByRole("button", { name: /feat/ })).toBeInTheDocument();
  });

  it("lists an inactive project's own rows so index-based selection can reach them", () => {
    localStorage.setItem(SIDEBAR_COLLAPSED_PROJECTS_STORAGE_KEY, JSON.stringify([]));
    const projects = [
      { workspaceId: "alpha", repoRoot: "/repos/alpha", gitRoot: "/repos/alpha" },
      { workspaceId: "plain", repoRoot: "/repos/plain", gitRoot: null },
    ];
    const alphaRoot: Worktree = {
      path: "/repos/alpha",
      head: "",
      branch: null,
      bare: false,
      detached: false,
      locked: null,
      prunable: null,
    };

    renderSidebar({
      projects,
      activeProjectId: "alpha",
      worktrees: [alphaRoot],
      activePath: alphaRoot.path,
    });

    // Both groups render rows, so Cmd+N ordering spans alpha then plain.
    expect(within(screen.getByRole("list", { name: "alpha worktrees" })).getAllByRole("button")).not.toHaveLength(0);
    expect(within(screen.getByRole("list", { name: "plain worktrees" })).getByText("plain")).toBeInTheDocument();
  });

  it("renders the folder row for an active non-Git project even before the store lists it", () => {
    localStorage.setItem(SIDEBAR_COLLAPSED_PROJECTS_STORAGE_KEY, JSON.stringify([]));
    const plainProject = { workspaceId: "plain", repoRoot: "/repos/plain", gitRoot: null };

    // A plain project has no git worktrees, so the store list is empty. The
    // sidebar must still offer its folder root as a selectable row.
    renderSidebar({
      projects: [plainProject],
      activeProjectId: "plain",
      worktrees: [],
      activePath: "",
    });

    const plainList = screen.getByRole("list", { name: "plain worktrees" });
    expect(within(plainList).getByText("plain")).toBeInTheDocument();
  });

  it("attributes a branch-less root worktree to the project that owns its path, not the active project", () => {
    localStorage.setItem(SIDEBAR_COLLAPSED_PROJECTS_STORAGE_KEY, JSON.stringify([]));
    const mixedProjects = [
      { workspaceId: "orca-lite", repoRoot: "/repos/orca-lite", gitRoot: "/repos/orca-lite" },
      { workspaceId: "superwiki", repoRoot: "/repos/superwiki", gitRoot: null },
    ];
    const superwikiRoot: Worktree = {
      path: "/repos/superwiki",
      head: "",
      branch: null,
      bare: false,
      detached: false,
      locked: null,
      prunable: null,
    };

    renderSidebar({
      projects: mixedProjects,
      activeProjectId: "orca-lite",
      worktrees: [superwikiRoot],
      activePath: superwikiRoot.path,
    });

    const superwikiList = screen.getByRole("list", { name: "superwiki worktrees" });
    expect(within(superwikiList).getByText("superwiki")).toBeInTheDocument();
    expect(screen.queryByRole("list", { name: "orca-lite worktrees" })).not.toBeInTheDocument();
  });

  it("collapses and reopens a project when its name is clicked", () => {
    localStorage.setItem(SIDEBAR_COLLAPSED_PROJECTS_STORAGE_KEY, JSON.stringify([]));
    const onSelectWorktree = vi.fn();
    renderSidebar({
      projects: accordionProjects,
      activeProjectId: "default",
      worktrees: [defaultWorktree],
      onSelectWorktree,
    });

    expect(projectToggle("default")).toHaveAttribute("aria-expanded", "true");

    fireEvent.click(projectRow("default"));

    expect(projectToggle("default")).toHaveAttribute("aria-expanded", "false");
    expect(screen.queryByRole("list", { name: "default worktrees" })).not.toBeInTheDocument();

    fireEvent.click(projectRow("default"));

    expect(projectToggle("default")).toHaveAttribute("aria-expanded", "true");
    expect(screen.getByRole("list", { name: "default worktrees" })).toBeInTheDocument();
    // Opening and closing a project never opens one of its worktrees.
    expect(onSelectWorktree).not.toHaveBeenCalled();
  });

  it("expands a collapsed project when its name is clicked without changing the active project", () => {
    const onSelectWorktree = vi.fn();
    renderSidebar({
      projects: accordionProjects,
      activeProjectId: "default",
      worktrees: [defaultWorktree, qaWorktree],
      onSelectWorktree,
    });

    expect(projectToggle("rorca-qa")).toHaveAttribute("aria-expanded", "false");

    fireEvent.click(projectRow("rorca-qa"));

    expect(projectToggle("rorca-qa")).toHaveAttribute("aria-expanded", "true");
    expect(screen.getByRole("list", { name: "rorca-qa worktrees" })).toBeInTheDocument();
    expect(onSelectWorktree).not.toHaveBeenCalled();
    expect(projectRow("default")).toHaveAttribute("aria-current", "true");
    expect(projectRow("rorca-qa")).not.toHaveAttribute("aria-current");
  });

  it("still collapses a project from its chevron", () => {
    renderSidebar({ projects: accordionProjects, activeProjectId: "default", worktrees: [defaultWorktree] });

    fireEvent.click(projectToggle("default"));

    expect(projectToggle("default")).toHaveAttribute("aria-expanded", "false");
    expect(screen.queryByRole("list", { name: "default worktrees" })).not.toBeInTheDocument();
  });

  it("does not highlight an inactive project's row when the active path is stale", () => {
    localStorage.setItem(SIDEBAR_COLLAPSED_PROJECTS_STORAGE_KEY, JSON.stringify([]));
    const qaRow = {
      path: "/repos/rorca-qa/regression",
      head: "789abc",
      branch: "refs/heads/orca/rorca-qa/regression",
      bare: false,
      detached: false,
      locked: null,
      prunable: null,
    } as any;

    renderSidebar({
      projects: accordionProjects,
      activeProjectId: "default",
      worktrees: [],
      inactiveProjectWorktrees: { "rorca-qa": [qaRow] },
      activePath: qaRow.path,
    });

    const qaList = screen.getByRole("list", { name: "rorca-qa worktrees" });
    expect(within(qaList).queryByRole("button", { current: true })).toBeNull();
  });

  it("highlights the active worktree only inside the project that owns it", () => {
    localStorage.setItem(SIDEBAR_COLLAPSED_PROJECTS_STORAGE_KEY, JSON.stringify([]));
    const sharedPath = "/repos/shared-folder";
    const activeRoot = {
      path: sharedPath,
      head: "",
      branch: null,
      bare: false,
      detached: false,
      locked: null,
      prunable: null,
    } as any;

    renderSidebar({
      projects: [
        { workspaceId: "alpha", repoRoot: sharedPath, gitRoot: null },
        { workspaceId: "beta", repoRoot: "/repos/beta", gitRoot: "/repos/beta" },
      ],
      activeProjectId: "alpha",
      worktrees: [activeRoot],
      inactiveProjectWorktrees: { beta: [activeRoot] },
      activePath: sharedPath,
    });

    const alphaList = screen.getByRole("list", { name: "alpha worktrees" });
    const betaList = screen.getByRole("list", { name: "beta worktrees" });

    expect(within(alphaList).getByRole("button", { current: true })).toBeInTheDocument();
    expect(within(betaList).queryByRole("button", { current: true })).toBeNull();
  });

  it("lists inactive project worktrees instead of the empty-state message", () => {
    localStorage.setItem(SIDEBAR_COLLAPSED_PROJECTS_STORAGE_KEY, JSON.stringify([]));
    renderSidebar({
      projects: accordionProjects,
      activeProjectId: "default",
      worktrees: [defaultWorktree],
      inactiveProjectWorktrees: { "rorca-qa": [qaWorktree] },
    });

    const qaList = screen.getByRole("list", { name: "rorca-qa worktrees" });
    expect(within(qaList).getByText("regression")).toBeInTheDocument();
    expect(screen.queryByText(/No Git worktrees/i)).not.toBeInTheDocument();
  });

  it("uses the 236px parity width by default", () => {
    renderSidebar();
    expect(screen.getByRole("complementary")).toHaveStyle({ width: "236px" });
  });

  it("keeps only global actions in the sidebar titlebar", () => {
    const onAddProject = vi.fn();
    const onCreateWorktree = vi.fn();
    renderSidebar({ projects, activeProjectId: "maho-workspace", onAddProject, onCreateWorktree });

    expect(screen.queryByText("Agents")).not.toBeInTheDocument();
    expect(screen.queryByText("Active agents")).not.toBeInTheDocument();
    expect(screen.queryByText("Workspace")).not.toBeInTheDocument();
    expect(screen.queryByText("Search workspaces")).not.toBeInTheDocument();
    // The only list header is the "Projects N" section header (count = project groups).
    expect(screen.getByText("Projects").parentElement).toHaveTextContent(`Projects${projects.length}`);

    const titlebar = screen.getByTestId("sidebar-drag-region");
    expect(within(titlebar).getByRole("button", { name: "Hide sidebar" })).toBeInTheDocument();

    // Worktree creation is a per-project action, so the global titlebar must not offer it.
    expect(within(titlebar).queryByRole("button", { name: /add worktree/i })).not.toBeInTheDocument();

    const addProjectBtn = within(titlebar).getByRole("button", { name: "Add project" });
    expect(addProjectBtn).toHaveAttribute("data-shortcut", "project.add");
    fireEvent.click(addProjectBtn);
    expect(onAddProject).toHaveBeenCalledOnce();
    expect(onCreateWorktree).not.toHaveBeenCalled();
  });

  it("puts the Inbox at the titlebar's right end and opens its popup from there", async () => {
    renderSidebar({ projects, activeProjectId: "maho-workspace", inboxCount: 2 });

    const titlebar = screen.getByTestId("sidebar-drag-region");
    const inboxButton = within(titlebar).getByRole("button", { name: "Open inbox (2)" });
    // The button is the last control in the titlebar, after the sidebar's own actions.
    const controls = within(titlebar).getAllByRole("button");
    expect(controls[controls.length - 1]).toBe(inboxButton);
    const badge = within(inboxButton).getByTestId("inbox-badge");
    expect(badge).toHaveTextContent("2");
    expect(badge).toHaveClass("text-[10px]", "text-background");
    expect(badge).not.toHaveClass("text-[9px]", "text-black");

    // The popup is not mounted until the button asks for it.
    expect(screen.queryByTestId("inbox-popover")).toBeNull();
    fireEvent.click(inboxButton);
    expect(await screen.findByTestId("inbox-popover")).toBeInTheDocument();
    expect(screen.getByRole("dialog", { name: "Inbox" })).toBeInTheDocument();
  });

  it("keeps inbox badge contrast >= 4.5 for text-background on bg-status-warning in dark and light themes", () => {
    const parseHex = (hex: string): ThemeRgbColor => {
      const match = /^#([0-9a-f]{2})([0-9a-f]{2})([0-9a-f]{2})$/i.exec(hex.trim());
      if (!match) throw new Error(`Expected 6-digit hex color, got ${hex}`);
      return {
        r: Number.parseInt(match[1]!, 16),
        g: Number.parseInt(match[2]!, 16),
        b: Number.parseInt(match[3]!, 16),
      };
    };
    const readBlock = (css: string, selector: string): string => {
      const escaped = selector.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
      const match = new RegExp(`${escaped}\\s*\\{([^}]*)\\}`).exec(css);
      if (!match) throw new Error(`Missing CSS block for ${selector}`);
      return match[1]!;
    };
    const readVar = (block: string, name: string): string | null => {
      const escaped = name.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
      const match = new RegExp(`${escaped}\\s*:\\s*(#[0-9a-f]{6})\\s*;`, "i").exec(block);
      return match ? match[1]! : null;
    };

    const indexCss = readFileSync(resolve(__dirname, "../index.css"), "utf-8");
    const runtimeCss = readFileSync(resolve(__dirname, "../settings-runtime.css"), "utf-8");
    const rootBlock = readBlock(indexCss, ":root");
    const darkBlock = readBlock(runtimeCss, ':root[data-theme="dark"]');
    const lightBlock = readBlock(runtimeCss, ':root[data-theme="light"]');

    const rootWarning = readVar(rootBlock, "--status-warning");
    expect(rootWarning).not.toBeNull();

    const themes = [
      {
        name: "charcoal",
        background: readVar(rootBlock, "--background"),
        statusWarning: rootWarning,
      },
      {
        name: "dark",
        background: readVar(darkBlock, "--background"),
        statusWarning: readVar(darkBlock, "--status-warning") ?? rootWarning,
      },
      {
        name: "light",
        background: readVar(lightBlock, "--background"),
        statusWarning: readVar(lightBlock, "--status-warning"),
      },
    ];

    for (const theme of themes) {
      expect(theme.background, `${theme.name} --background`).not.toBeNull();
      expect(theme.statusWarning, `${theme.name} --status-warning`).not.toBeNull();
      expect(
        contrastRatio(parseHex(theme.background!), parseHex(theme.statusWarning!)),
        `${theme.name}: ${theme.background} on ${theme.statusWarning}`,
      ).toBeGreaterThanOrEqual(4.5);
    }
  });

  it("passes AttentionItems and focus and dismissal handlers to the popup", async () => {
    const item: AttentionItem = {
      key: { type: "session", hostId: "mac", backendSessionId: "relay" },
      kind: "approval",
      shelf: "stage",
      status: { type: "active" },
      title: "Fix relay reconnect",
      body: "mac / main",
      episodeId: "prompt:relay-1",
      workspaceLabel: "ferryx",
      worktreeLabel: "main",
      agentLabel: "Claude",
      target: { type: "session", hostId: "mac", backendSessionId: "relay", workspaceHint: null },
      promptAction: null,
      createdAtMs: 1_000,
      updatedAtMs: 2_000,
      turnDurationMs: null,
      bannerShown: true,
      muted: false,
    };
    const items: AttentionItem[] = [item];
    const onFocusInboxItem = vi.fn();
    const onAcknowledgeInboxItem = vi.fn();
    const onAcknowledgeAllInbox = vi.fn();
    renderSidebar({ inboxItems: items, onFocusInboxItem, onAcknowledgeInboxItem, onAcknowledgeAllInbox });
    fireEvent.click(screen.getByTestId("inbox-open-button"));
    const popup = await screen.findByTestId("inbox-popover");
    fireEvent.click(within(popup).getByRole("button", { name: new RegExp(`^${item.title}`) }));
    expect(onFocusInboxItem).toHaveBeenCalledWith(item);
    fireEvent.click(within(popup).getByRole("button", { name: `Dismiss ${item.title}` }));
    expect(onAcknowledgeInboxItem).toHaveBeenCalledWith(item);
    fireEvent.click(within(popup).getByRole("button", { name: "Mark all read" }));
    expect(onAcknowledgeAllInbox).toHaveBeenCalledOnce();
  });

  it("closes the Inbox popup from its close button and from Escape", async () => {
    renderSidebar({ projects, activeProjectId: "maho-workspace", inboxCount: 1 });

    fireEvent.click(screen.getByRole("button", { name: "Open inbox (1)" }));
    expect(await screen.findByTestId("inbox-popover")).toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "Close inbox" }));
    expect(screen.queryByTestId("inbox-popover")).toBeNull();

    fireEvent.click(screen.getByRole("button", { name: "Open inbox (1)" }));
    expect(await screen.findByTestId("inbox-popover")).toBeInTheDocument();
    fireEvent.keyDown(window, { key: "Escape" });
    expect(screen.queryByTestId("inbox-popover")).toBeNull();
  });

  it("gives every project row its own add-worktree action bound to that exact project", () => {
    const onCreateWorktree = vi.fn();
    renderSidebar({ projects, activeProjectId: "maho-workspace", onCreateWorktree });

    for (const project of projects) {
      expect(screen.getByRole("button", { name: `Add worktree to ${project.workspaceId}` })).toBeInTheDocument();
    }

    // The collapsed, non-active project still exposes creation, and passes its own project object.
    fireEvent.click(screen.getByRole("button", { name: "Add worktree to content-intel-dashboard" }));
    expect(onCreateWorktree).toHaveBeenCalledExactlyOnceWith(projects[1]);

    onCreateWorktree.mockClear();
    fireEvent.click(screen.getByRole("button", { name: "Add worktree to maho-workspace" }));
    expect(onCreateWorktree).toHaveBeenCalledExactlyOnceWith(projects[0]);

    // Creating from a project row is not a collapse toggle.
    expect(projectToggle("content-intel-dashboard")).toHaveAttribute("aria-expanded", "false");
  });

  it("nests each project's worktrees inside that project's own tree group", () => {
    renderSidebar({ projects, activeProjectId: "maho-workspace" });

    expect(screen.getAllByText("Projects")).toHaveLength(1);
    expect(screen.getByText("Projects").parentElement).toHaveTextContent(`Projects${projects.length}`);
    expect(screen.queryByText("Worktrees")).not.toBeInTheDocument();

    const activeToggle = projectToggle("maho-workspace");
    const collapsedToggle = projectToggle("content-intel-dashboard");
    expect(activeToggle).toHaveAttribute("aria-expanded", "true");
    expect(collapsedToggle).toHaveAttribute("aria-expanded", "false");

    // The worktree list is a descendant of the expanded project's group, not a sibling section.
    const group = screen.getByRole("list", { name: "maho-workspace worktrees" });
    expect(projectRow("maho-workspace").closest("div")?.parentElement).toContainElement(group);
    expect(group).toContainElement(screen.getByRole("button", { name: /main/ }));

    // The collapsed project renders no worktrees of its own.
    expect(screen.queryByRole("list", { name: "content-intel-dashboard worktrees" })).not.toBeInTheDocument();
  });

  it("toggles a project from its tree row and selects a worktree from inside the nested group", () => {
    const onSelectWorktree = vi.fn();
    renderSidebar({ projects, activeProjectId: "maho-workspace", onSelectWorktree });

    fireEvent.click(projectRow("content-intel-dashboard"));
    expect(projectToggle("content-intel-dashboard")).toHaveAttribute("aria-expanded", "true");
    expect(onSelectWorktree).not.toHaveBeenCalled();

    const group = screen.getByRole("list", { name: "maho-workspace worktrees" });
    fireEvent.click(within(group).getByRole("button", { name: /main/ }));
    // The row reaches the app stamped with the project whose list shows it.
    expect(onSelectWorktree).toHaveBeenCalledWith({ ...worktree, workspaceId: "maho-workspace" });
  });

  it("keeps each project's open state independent when toggling default or rorca-qa", () => {
    renderSidebar({
      projects: accordionProjects,
      activeProjectId: "default",
      worktrees: [defaultWorktree, qaWorktree],
      activePath: defaultWorktree.path,
    });

    expect(projectToggle("default")).toHaveAttribute("aria-expanded", "true");
    expect(projectToggle("rorca-qa")).toHaveAttribute("aria-expanded", "false");

    // Opening rorca-qa leaves default open.
    fireEvent.click(projectToggle("rorca-qa"));
    expect(projectToggle("rorca-qa")).toHaveAttribute("aria-expanded", "true");
    expect(projectToggle("default")).toHaveAttribute("aria-expanded", "true");
    expect(screen.getByRole("list", { name: "default worktrees" })).toBeInTheDocument();
    expect(screen.getByRole("list", { name: "rorca-qa worktrees" })).toBeInTheDocument();

    // Closing default leaves rorca-qa open.
    fireEvent.click(projectToggle("default"));
    expect(projectToggle("default")).toHaveAttribute("aria-expanded", "false");
    expect(projectToggle("rorca-qa")).toHaveAttribute("aria-expanded", "true");
    expect(screen.queryByRole("list", { name: "default worktrees" })).not.toBeInTheDocument();
    expect(screen.getByRole("list", { name: "rorca-qa worktrees" })).toBeInTheDocument();

    // Reopening default does not close rorca-qa.
    fireEvent.click(projectToggle("default"));
    expect(projectToggle("default")).toHaveAttribute("aria-expanded", "true");
    expect(projectToggle("rorca-qa")).toHaveAttribute("aria-expanded", "true");
  });

  it("toggling a project does not change which project is active", () => {
    renderSidebar({
      projects: accordionProjects,
      activeProjectId: "default",
      worktrees: [defaultWorktree, qaWorktree],
    });

    fireEvent.click(projectToggle("rorca-qa"));
    expect(projectRow("default")).toHaveAttribute("aria-current", "true");
    expect(projectRow("rorca-qa")).not.toHaveAttribute("aria-current");
  });

  it("persists collapsed projects across remounts", () => {
    const { unmount } = renderSidebar({
      projects: accordionProjects,
      activeProjectId: "default",
      worktrees: [defaultWorktree, qaWorktree],
    });

    fireEvent.click(projectToggle("default"));
    fireEvent.click(projectToggle("rorca-qa"));
    expect(JSON.parse(localStorage.getItem(SIDEBAR_COLLAPSED_PROJECTS_STORAGE_KEY) ?? "[]")).toEqual(["default"]);

    unmount();
    renderSidebar({
      projects: accordionProjects,
      activeProjectId: "default",
      worktrees: [defaultWorktree, qaWorktree],
    });

    expect(projectToggle("default")).toHaveAttribute("aria-expanded", "false");
    expect(projectToggle("rorca-qa")).toHaveAttribute("aria-expanded", "true");
  });

  it("routes each worktree under the project that owns its branch", () => {
    renderSidebar({
      projects: accordionProjects,
      activeProjectId: "default",
      worktrees: [defaultWorktree, qaWorktree],
      activePath: defaultWorktree.path,
    });

    fireEvent.click(projectToggle("rorca-qa"));

    const defaultGroup = screen.getByRole("list", { name: "default worktrees" });
    const qaGroup = screen.getByRole("list", { name: "rorca-qa worktrees" });

    expect(within(defaultGroup).getByRole("button", { name: /feature/ })).toBeInTheDocument();
    expect(within(defaultGroup).queryByRole("button", { name: /regression/ })).not.toBeInTheDocument();
    expect(within(qaGroup).getByRole("button", { name: /regression/ })).toBeInTheDocument();
    expect(within(qaGroup).queryByRole("button", { name: /feature/ })).not.toBeInTheDocument();
  });

  it("hooks worktree creation and deletion into the owning project group", () => {
    const onCreateWorktree = vi.fn();
    const onDeleteWorktree = vi.fn();
    renderSidebar({
      projects: accordionProjects,
      activeProjectId: "default",
      worktrees: [defaultWorktree, qaWorktree],
      activePath: defaultWorktree.path,
      onCreateWorktree,
      onDeleteWorktree,
    });

    fireEvent.click(projectToggle("rorca-qa"));
    const qaGroup = screen.getByRole("list", { name: "rorca-qa worktrees" });

    fireEvent.click(within(qaGroup).getByRole("button", { name: "Delete worktree" }));
    expect(onDeleteWorktree).toHaveBeenCalledWith(qaWorktree);

    fireEvent.click(screen.getByRole("button", { name: "Add worktree to rorca-qa" }));
    expect(onCreateWorktree).toHaveBeenCalledExactlyOnceWith(accordionProjects[1]);
  });

  it("drops the per-worktree status refresh control and git dirty text while the dirty row stays selectable", () => {
    const onSelectWorktree = vi.fn();
    renderSidebar({
      projects: accordionProjects,
      activeProjectId: "default",
      worktrees: [defaultWorktree, qaWorktree],
      activePath: defaultWorktree.path,
      statuses: { [defaultWorktree.path]: { isDirty: true, files: [{ statusCode: "M", path: "src/main.ts" }] } },
      onSelectWorktree,
    });

    expect(screen.queryByRole("button", { name: /refresh worktree status/i })).not.toBeInTheDocument();

    // Git dirty state is not displayed; the row and its delete action remain.
    expect(screen.queryByText(/Dirty/)).not.toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Delete worktree" })).toBeInTheDocument();
    const dirtyRow = document.querySelector<HTMLButtonElement>(`button[data-shortcut-worktree-path="${defaultWorktree.path}"]`)!;
    expect(dirtyRow).not.toBeNull();
    fireEvent.click(dirtyRow);
    expect(onSelectWorktree).toHaveBeenCalledWith(expect.objectContaining({ path: defaultWorktree.path }));
  });

  it("renders no empty-state row or message for a project with no worktrees", () => {
    const onCreateWorktree = vi.fn();
    renderSidebar({
      projects: accordionProjects,
      activeProjectId: "default",
      worktrees: [defaultWorktree],
      onCreateWorktree,
    });

    fireEvent.click(projectToggle("rorca-qa"));

    expect(screen.queryByRole("list", { name: "rorca-qa worktrees" })).not.toBeInTheDocument();
    expect(screen.queryByText(/No Git worktrees/i)).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: /create the first worktree/i })).toBeNull();

    fireEvent.click(screen.getByRole("button", { name: "Add worktree to rorca-qa" }));
    expect(onCreateWorktree).toHaveBeenCalledExactlyOnceWith(accordionProjects[1]);
  });

  it("marks the active worktree inside the nested group as current", () => {
    renderSidebar({ projects, activeProjectId: "maho-workspace", activePath: worktree.path });

    const group = screen.getByRole("list", { name: "maho-workspace worktrees" });
    expect(within(group).getByRole("button", { name: /main/ })).toHaveAttribute("aria-current", "true");
  });

  it("keeps all titlebar actions out of the Tauri drag region", () => {
    renderSidebar();
    const dragBackground = screen.getByTestId("sidebar-drag-region");
    expect(dragBackground).toHaveAttribute("data-tauri-drag-region");
    for (const name of ["Hide sidebar", "Add project", "Open inbox"]) {
      expect(screen.getByRole("button", { name })).toHaveClass("no-drag");
    }
    expect(screen.getByRole("separator", { name: "Resize sidebar" })).toHaveClass("no-drag");
  });

  it("shows the context chip on its own row under the titlebar, above the project tree", () => {
    renderSidebar({ projects, activeProjectId: "maho-workspace", contextChip: <span data-testid="context-chip">maho-workspace</span> });

    const chip = screen.getByTestId("context-chip");
    expect(screen.getByTestId("sidebar-drag-region")).not.toContainElement(chip);
    expect(chip.compareDocumentPosition(screen.getByText("Projects")) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
  });

  it("restores, drags, clamps, and persists sidebar width", () => {
    localStorage.setItem(SIDEBAR_WIDTH_STORAGE_KEY, "390");
    renderSidebar();

    const sidebar = screen.getByRole("complementary");
    const handle = screen.getByRole("separator", { name: "Resize sidebar" });
    expect(sidebar).toHaveStyle({ width: "390px" });

    fireEvent.pointerDown(handle, { clientX: 390, pointerId: 1 });
    fireEvent.pointerMove(window, { clientX: 600, pointerId: 1 });
    expect(sidebar).toHaveStyle({ width: "420px" });
    fireEvent.pointerUp(window, { clientX: 600, pointerId: 1 });
    expect(localStorage.getItem(SIDEBAR_WIDTH_STORAGE_KEY)).toBe("420");

    fireEvent.pointerDown(handle, { clientX: 420, pointerId: 2 });
    fireEvent.pointerMove(window, { clientX: 40, pointerId: 2 });
    expect(sidebar).toHaveStyle({ width: "220px" });
    fireEvent.pointerUp(window, { clientX: 40, pointerId: 2 });
    expect(localStorage.getItem(SIDEBAR_WIDTH_STORAGE_KEY)).toBe("220");
  });

  it("resizes with the arrow keys within the min/max bounds and persists the width", () => {
    localStorage.setItem(SIDEBAR_WIDTH_STORAGE_KEY, "300");
    renderSidebar();

    const sidebar = screen.getByRole("complementary");
    const handle = screen.getByRole("separator", { name: "Resize sidebar" });
    expect(handle).toHaveAttribute("tabindex", "0");

    fireEvent.keyDown(handle, { key: "ArrowRight" });
    expect(sidebar).toHaveStyle({ width: "316px" });
    expect(localStorage.getItem(SIDEBAR_WIDTH_STORAGE_KEY)).toBe("316");

    for (let i = 0; i < 20; i += 1) fireEvent.keyDown(handle, { key: "ArrowLeft" });
    expect(sidebar).toHaveStyle({ width: "220px" });
    for (let i = 0; i < 20; i += 1) fireEvent.keyDown(handle, { key: "ArrowRight" });
    expect(sidebar).toHaveStyle({ width: "420px" });
    expect(handle).toHaveAttribute("aria-valuenow", "420");
  });

  it("ends a resize drag on lost pointer capture and masks native views while dragging", () => {
    localStorage.setItem(SIDEBAR_WIDTH_STORAGE_KEY, "300");
    renderSidebar();

    const sidebar = screen.getByRole("complementary");
    const handle = screen.getByRole("separator", { name: "Resize sidebar" });
    expect(screen.queryByTestId("sidebar-resize-mask")).toBeNull();

    fireEvent.pointerDown(handle, { clientX: 300, pointerId: 1 });
    expect(screen.getByTestId("sidebar-resize-mask")).toBeInTheDocument();
    fireEvent.pointerMove(window, { clientX: 340, pointerId: 1 });
    expect(sidebar).toHaveStyle({ width: "340px" });

    fireEvent.lostPointerCapture(handle, { pointerId: 1 });
    expect(screen.queryByTestId("sidebar-resize-mask")).toBeNull();
    expect(localStorage.getItem(SIDEBAR_WIDTH_STORAGE_KEY)).toBe("340");

    fireEvent.pointerMove(window, { clientX: 400, pointerId: 1 });
    expect(sidebar).toHaveStyle({ width: "340px" });
  });

  it("renders exactly one visible sidebar divider without redundant aside border", () => {
    renderSidebar();
    const sidebar = screen.getByRole("complementary");
    expect(sidebar).not.toHaveClass("border-r");
    expect(sidebar).not.toHaveClass("border-worktree-sidebar-border");

    const separator = screen.getByRole("separator", { name: "Resize sidebar" });
    expect(separator).toBeInTheDocument();
    expect(separator).toHaveClass("group");
    expect(separator.querySelector(".bg-worktree-sidebar-border")).toBeInTheDocument();
  });

  it("calls onToggle or onHide when Hide sidebar button is clicked", () => {
    const onToggle = vi.fn();
    renderSidebar({ onToggle });

    fireEvent.click(screen.getByRole("button", { name: "Hide sidebar" }));
    expect(onToggle).toHaveBeenCalledOnce();
  });

  it("renders null when open is false", () => {
    const { container } = renderSidebar({ open: false });
    expect(container).toBeEmptyDOMElement();
  });

  it("initializes knownProjectsRef lazily without allocating a new Set on every render (F-shell-03)", () => {
    const sourcePath = resolve(__dirname, "Sidebar.tsx");
    const source = readFileSync(sourcePath, "utf-8");

    // When: checking Sidebar knownProjectsRef initialization
    // Then: it must not allocate new Set(projects.map(...)) as an eager useRef parameter
    expect(source).not.toContain("useRef<Set<string>>(new Set");
    expect(source).not.toMatch(/useRef<Set<string>>\(\s*new Set/);
  });

  it("hides add-worktree button when project gitRoot is null and shows it when gitRoot is set", () => {
    const mixedProjects = [
      { workspaceId: "git-proj", repoRoot: "/repos/git-proj", gitRoot: "/repos/git-proj" },
      { workspaceId: "plain-proj", repoRoot: "/repos/plain-proj", gitRoot: null },
    ];
    renderSidebar({ projects: mixedProjects, activeProjectId: "git-proj" });

    expect(screen.getByRole("button", { name: "Add worktree to git-proj" })).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Add worktree to plain-proj" })).not.toBeInTheDocument();
  });

  it("triggers onRemoveProject from project native context menu Remove Project action", () => {
    const onRemoveProject = vi.fn();
    nativeMenu.openNativePopupMenu.mockResolvedValue(() => undefined);
    const testProjects = [
      { workspaceId: "proj-1", repoRoot: "/repos/proj-1", gitRoot: "/repos/proj-1" },
    ];
    renderSidebar({ projects: testProjects, onRemoveProject });

    const projectButton = screen.getByRole("button", { name: "proj-1" });
    fireEvent.contextMenu(projectButton, { clientX: 50, clientY: 50 });

    expect(nativeMenu.openNativePopupMenu).toHaveBeenCalledTimes(1);
    const { items, onAction } = lastSidebarMenuCall();
    const removeItem = items.find((item) => item.id === "remove");
    expect(removeItem?.label).toBe("Remove Project");
    expect(removeItem?.enabled).toBe(true);

    onAction("remove");
    expect(onRemoveProject).toHaveBeenCalledWith(testProjects[0]);
  });

  it("triggers onRemoveProject from the project More actions native menu anchored at the button", () => {
    const onRemoveProject = vi.fn();
    nativeMenu.openNativePopupMenu.mockClear();
    nativeMenu.openNativePopupMenu.mockResolvedValue(() => undefined);
    const testProjects = [
      { workspaceId: "proj-1", repoRoot: "/repos/proj-1", gitRoot: "/repos/proj-1" },
    ];
    renderSidebar({ projects: testProjects, onRemoveProject });

    const moreBtn = screen.getByRole("button", { name: "More actions for proj-1" });
    moreBtn.getBoundingClientRect = () => ({ left: 120, bottom: 64, top: 44, right: 140, width: 20, height: 20, x: 120, y: 44, toJSON: () => ({}) });

    fireEvent.click(moreBtn);

    expect(nativeMenu.openNativePopupMenu).toHaveBeenCalledTimes(1);
    const [command, , position] = nativeMenu.openNativePopupMenu.mock.calls[0];
    expect(command).toBe("cmd_native_sidebar_context_menu");
    expect(position).toEqual({ x: 120, y: 64 });
    const { items, onAction } = lastSidebarMenuCall();
    const removeItem = items.find((item) => item.id === "remove");
    expect(removeItem?.label).toBe("Remove Project");
    expect(removeItem?.enabled).toBe(true);
    expect(onRemoveProject).not.toHaveBeenCalled();

    onAction("remove");
    expect(onRemoveProject).toHaveBeenCalledWith(testProjects[0]);
  });

  it("keeps Past conversations and Remove inside the menu, leaving only + and More actions on the row", () => {
    const onOpenHistory = vi.fn();
    nativeMenu.openNativePopupMenu.mockClear();
    nativeMenu.openNativePopupMenu.mockResolvedValue(() => undefined);
    const testProjects = [
      { workspaceId: "proj-1", repoRoot: "/repos/proj-1", gitRoot: "/repos/proj-1" },
    ];
    renderSidebar({ projects: testProjects, onOpenHistory, onRemoveProject: vi.fn() });

    expect(screen.queryByRole("button", { name: /past conversations/i })).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: /remove project/i })).not.toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Add worktree to proj-1" })).toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "More actions for proj-1" }));
    const { items, onAction } = lastSidebarMenuCall();
    expect(items.find((item) => item.id === "past-conversations")?.enabled).toBe(true);
    onAction("past-conversations");
    expect(onOpenHistory).toHaveBeenCalledWith(testProjects[0]);
  });

  describe("with the Supervisor panel as the sidebar", () => {
    const panelProps = (overrides: Record<string, unknown> = {}) => ({
      onFocusSupervisorSession: vi.fn(),
      projects,
      activeProjectId: "maho-workspace",
      ...overrides,
    });

    it("opens on the one Supervisor panel, full height, with no Inbox tab beside it", async () => {
      renderSidebar(panelProps());
      expect(await screen.findByTestId("supervisor-panel")).toBeInTheDocument();
      expect(screen.getByRole("tab", { name: "Supervisor" })).toHaveAttribute("aria-selected", "true");
      expect(screen.getAllByTestId("supervisor-panel")).toHaveLength(1);
      expect(screen.getByTestId("supervisor-panel").className).not.toMatch(/max-h-/);
      expect(screen.getByTestId("supervisor-panel").className).toContain("flex-1");
      expect(screen.getByTestId("worktree-region")).not.toBeVisible();
      // The only other view is the project tree: no Inbox tab, no badge, no mark-all-read.
      expect(screen.getAllByRole("tab").map((tab) => tab.textContent)).toEqual(["Supervisor", "Worktrees"]);
      expect(screen.queryByRole("tab", { name: /Inbox/ })).toBeNull();

      expect(screen.queryByRole("button", { name: "Mark all read" })).toBeNull();

    });

    it("keeps the project tree one tab away and returns to the panel", async () => {
      const onSelectWorktree = vi.fn();
      renderSidebar(panelProps({ onSelectWorktree }));
      fireEvent.click(screen.getByRole("tab", { name: "Worktrees" }));
      expect(screen.getByTestId("worktree-region")).toBeVisible();
      const group = screen.getByRole("list", { name: "maho-workspace worktrees" });
      fireEvent.click(within(group).getByRole("button", { name: /main/ }));
      expect(onSelectWorktree).toHaveBeenCalledWith({ ...worktree, workspaceId: "maho-workspace" });
      fireEvent.click(screen.getByRole("tab", { name: "Supervisor" }));
      expect(await screen.findByTestId("supervisor-panel")).toBeInTheDocument();
    });

    it("is 380px wide by default and resizes within 320 to 480", () => {
      renderSidebar(panelProps());
      const sidebar = screen.getByRole("complementary");
      const handle = screen.getByRole("separator", { name: "Resize sidebar" });
      expect(sidebar).toHaveStyle({ width: "380px" });
      expect(handle).toHaveAttribute("aria-valuemin", "320");
      expect(handle).toHaveAttribute("aria-valuemax", "480");

      fireEvent.pointerDown(handle, { clientX: 380, pointerId: 1 });
      fireEvent.pointerMove(window, { clientX: 900, pointerId: 1 });
      expect(sidebar).toHaveStyle({ width: "480px" });
      fireEvent.pointerUp(window, { clientX: 900, pointerId: 1 });
      expect(localStorage.getItem(SIDEBAR_WIDTH_STORAGE_KEY)).toBe("480");

      fireEvent.pointerDown(handle, { clientX: 480, pointerId: 2 });
      fireEvent.pointerMove(window, { clientX: 10, pointerId: 2 });
      expect(sidebar).toHaveStyle({ width: "320px" });
      fireEvent.pointerUp(window, { clientX: 10, pointerId: 2 });
      expect(localStorage.getItem(SIDEBAR_WIDTH_STORAGE_KEY)).toBe("320");
    });

    it("keeps the 236px project tree when a host offers no panel", () => {
      renderSidebar({ projects, activeProjectId: "maho-workspace" });
      expect(screen.getByRole("complementary")).toHaveStyle({ width: "236px" });
      expect(screen.queryByRole("tablist")).toBeNull();
    });
  });

  it("offers the resource panel from the sidebar footer", () => {
    const onOpenResources = vi.fn();
    renderSidebar({ projects, activeProjectId: "maho-workspace", onOpenResources });

    const button = screen.getByRole("button", { name: "System resources" });
    fireEvent.click(button);

    expect(onOpenResources).toHaveBeenCalledTimes(1);
  });

  it("hides shell-owned rail controls when hideRailControls is set or callbacks are omitted", () => {
    const { rerender } = render(
      <Sidebar
        projects={projects}
        activeProjectId="maho-workspace"
        worktrees={[worktree]}
        agents={[]}
        activePath={worktree.path}
        onSelectWorktree={vi.fn()}
        onCreateWorktree={vi.fn()}
        onAddProject={vi.fn()}
      />,
    );
    expect(screen.queryByRole("button", { name: "Hide sidebar" })).toBeNull();
    expect(screen.queryByRole("button", { name: "System resources" })).toBeNull();
    expect(screen.queryByRole("button", { name: "Settings" })).toBeNull();

    rerender(
      <Sidebar
        {...baseProps({
          projects,
          activeProjectId: "maho-workspace",
          onOpenResources: vi.fn(),
          hideRailControls: true,
        })}
      />,
    );
    expect(screen.queryByRole("button", { name: "Hide sidebar" })).toBeNull();
    expect(screen.queryByRole("button", { name: "System resources" })).toBeNull();
    expect(screen.queryByRole("button", { name: "Settings" })).toBeNull();
    expect(screen.getByRole("button", { name: "Add project" })).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Open inbox" })).toBeInTheDocument();
    expect(document.querySelector('[data-slot="sidebar-footer"]')).toBeNull();
  });

  it("renders emptyState hint text when a project has zero worktrees", () => {
    const emptyProjects = [
      { workspaceId: "empty-proj", repoRoot: "/repos/empty-proj", gitRoot: "/repos/empty-proj" },
    ];
    renderSidebar({
      projects: emptyProjects,
      activeProjectId: "empty-proj",
      worktrees: [],
    });

    expect(screen.getByText("No worktrees listed yet.")).toBeInTheDocument();
  });

  it("uses paired reveal wording in project context menu for paired projects", () => {
    nativeMenu.openNativePopupMenu.mockResolvedValue(() => undefined);
    const pairedProject = {
      workspaceId: "daemon:omarchy:ferryx",
      repoRoot: "/home/indo/code/ferryx",
      gitRoot: "/home/indo/code/ferryx",
      remoteWorkspaceId: "ferryx",
      target: { kind: "pairedDaemon" as const, hostId: "omarchy" },
    };
    renderSidebar({ projects: [pairedProject], activeProjectId: pairedProject.workspaceId, worktrees: [], onRemoveProject: vi.fn() });

    fireEvent.contextMenu(screen.getByRole("button", { name: "ferryx (omarchy)" }), { clientX: 40, clientY: 40 });
    const { items } = lastSidebarMenuCall();
    expect(items.find((item) => item.id === "reveal")).toMatchObject({
      label: "Local reveal unavailable on paired machine",
      enabled: false,
    });
  });

  it("resets an inactive project row from its cached snapshot instead of falling back to the active workspace", async () => {
    clearWorkspaceSnapshot();
    tauriMocks.resetAgentState.mockClear();
    toastMocks.info.mockClear();
    toastMocks.success.mockClear();
    nativeMenu.openNativePopupMenu.mockResolvedValue(() => undefined);
    localStorage.setItem(SIDEBAR_COLLAPSED_PROJECTS_STORAGE_KEY, JSON.stringify([]));

    const activeResetSpy = vi.fn();
    const inactiveWorktree: Worktree = {
      workspaceId: "daemon:omarchy:ferryx",
      path: "/home/indo/code/ferryx",
      head: "abc123",
      branch: "refs/heads/main",
      bare: false,
      detached: false,
      locked: null,
      prunable: null,
      hostLabel: "omarchy",
    };

    const inactiveSnapshot = {
      workspaceId: "daemon:omarchy:ferryx",
      sessions: {
        "sess-remote": {
          id: "sess-remote",
          backendSessionId: "omarchy:backend-1",
          cwd: "/home/indo/code/ferryx",
          worktreePath: "/home/indo/code/ferryx",
        },
      },
      activityBySessionId: {
        "sess-remote": { state: "waiting" },
      },
      attentionEpisodeAtBySession: {
        "sess-remote": 1234,
      },
    } as unknown as WorkspaceState;
    setWorkspaceSnapshot("daemon:omarchy:ferryx", inactiveSnapshot);

    renderSidebar({
      projects: [
        { workspaceId: "maho-workspace", repoRoot: "/repos/maho-workspace", gitRoot: "/repos/maho-workspace" },
        {
          workspaceId: "daemon:omarchy:ferryx",
          repoRoot: "/home/indo/code/ferryx",
          gitRoot: "/home/indo/code/ferryx",
          remoteWorkspaceId: "ferryx",
          target: { kind: "pairedDaemon" as const, hostId: "omarchy" },
        },
      ],
      activeProjectId: "maho-workspace",
      inactiveProjectWorktrees: {
        "daemon:omarchy:ferryx": [inactiveWorktree],
      },
      onResetAgentState: activeResetSpy,
    });

    const list = screen.getByRole("list", { name: "daemon:omarchy:ferryx worktrees" });
    const row = within(list).getByRole("button", { name: /main/ }).closest(".group\\/worktree-row")!;
    fireEvent.contextMenu(row, { clientX: 60, clientY: 60 });

    const { onAction } = lastSidebarMenuCall();
    onAction("reset-agent-state");
    await waitFor(() => {
      expect(toastMocks.success).toHaveBeenCalledWith("Agent state reset");
    });

    expect(activeResetSpy).not.toHaveBeenCalled();
    expect(tauriMocks.resetAgentState).toHaveBeenCalledWith("omarchy:backend-1");
    expect(getWorkspaceSnapshot("daemon:omarchy:ferryx")?.activityBySessionId).toEqual({});
    expect(getWorkspaceSnapshot("daemon:omarchy:ferryx")?.attentionEpisodeAtBySession).toEqual({});

    // When no matching session exists in the snapshot, report info rather than a false success.
    toastMocks.success.mockClear();
    clearWorkspaceSnapshot("daemon:omarchy:ferryx");
    onAction("reset-agent-state");
    await waitFor(() => {
      expect(toastMocks.info).toHaveBeenCalledWith("No active agent session for this row");
    });
    expect(toastMocks.success).not.toHaveBeenCalled();
    clearWorkspaceSnapshot();
  });

  it("renders FolderPlus icon on the Add project button while keeping its accessible name and shortcut tooltip", () => {
    renderSidebar({ onAddProject: vi.fn() });

    const button = screen.getByRole("button", { name: /^Add project$/ });
    expect(button).toHaveAttribute("data-shortcut", "project.add");
    expect(button.getAttribute("title")).toMatch(/^Add project \(.+\)$/);
    expect(button.querySelector("svg.lucide-folder-plus")).toBeInTheDocument();
    expect(button.querySelector("svg.lucide-plus")).not.toBeInTheDocument();
  });
});
