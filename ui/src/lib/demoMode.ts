import type { RegisteredProject, Worktree } from "./types";

export const DEMO_WORKSPACE_ID = "ferryx-demo";
export const DEMO_REPO_ROOT = "/demo/ferryx-demo";

export type DemoAgentPane = {
  id: string;
  title: string;
  agentType: "claude" | "codex";
  worktreeSlug: string;
  branch: string;
  status: "working" | "waiting" | "done";
  lines: string[];
};

export type DemoPreviewTab = {
  id: string;
  title: string;
  url: string;
  worktreeSlug: string;
};

export type DemoWorkspaceFixture = {
  workspace: RegisteredProject;
  worktrees: Worktree[];
  panes: DemoAgentPane[];
  previewTab: DemoPreviewTab;
};

/**
 * Checks whether a URL search string opts into non-Tauri demo preview mode (`?demo=1` or `?demo=true`).
 */
export function isDemoModeSearch(search: string | null | undefined): boolean {
  if (!search) return false;
  const params = new URLSearchParams(search.startsWith("?") ? search.slice(1) : search);
  const raw = params.get("demo")?.trim().toLowerCase();
  return raw === "1" || raw === "true";
}

/**
 * Builds the self-contained staged demo workspace fixture (`ferryx-demo`).
 * Includes 2 isolated worktrees (`wt-auth-refactor`, `wt-perf-bench`), 2 simulated parallel
 * agent terminal panes, and 1 split preview tab.
 */
export function createDemoWorkspaceFixture(): DemoWorkspaceFixture {
  const workspace: RegisteredProject = {
    workspaceId: DEMO_WORKSPACE_ID,
    repoRoot: DEMO_REPO_ROOT,
    gitRoot: DEMO_REPO_ROOT,
    hostLabel: "demo-sandbox",
  };

  const worktrees: Worktree[] = [
    {
      path: `${DEMO_REPO_ROOT}/.worktrees/wt-auth-refactor`,
      branch: "refs/heads/feat/wt-auth-refactor",
      head: "a1b2c3d4",
      isMain: false,
      identity: {
        kind: "managed",
        workspaceId: DEMO_WORKSPACE_ID,
        slug: "wt-auth-refactor",
      },
    } as unknown as Worktree,
    {
      path: `${DEMO_REPO_ROOT}/.worktrees/wt-perf-bench`,
      branch: "refs/heads/perf/wt-perf-bench",
      head: "e5f6a7b8",
      isMain: false,
      identity: {
        kind: "managed",
        workspaceId: DEMO_WORKSPACE_ID,
        slug: "wt-perf-bench",
      },
    } as unknown as Worktree,
  ];

  const panes: DemoAgentPane[] = [
    {
      id: "demo-pane-claude",
      title: "Claude Code · wt-auth-refactor",
      agentType: "claude",
      worktreeSlug: "wt-auth-refactor",
      branch: "feat/wt-auth-refactor",
      status: "working",
      lines: [
        "$ claude --worktree wt-auth-refactor",
        "Analyzing session middleware and token refresh flow...",
        "Updated 3 files: auth/session.ts, auth/guard.ts, auth/session.test.ts",
        "Running unit tests: 18 passed, 0 failed.",
      ],
    },
    {
      id: "demo-pane-codex",
      title: "Codex · wt-perf-bench",
      agentType: "codex",
      worktreeSlug: "wt-perf-bench",
      branch: "perf/wt-perf-bench",
      status: "done",
      lines: [
        "$ codex --worktree wt-perf-bench",
        "Benchmarking frame pacing across split terminal panes...",
        "Median render time reduced from 11.4ms to 4.2ms (-63%).",
        "Ready for review — no real files or daemon PTYs were modified.",
      ],
    },
  ];

  const previewTab: DemoPreviewTab = {
    id: "demo-preview-tab",
    title: "Live Preview · localhost:4173",
    url: "https://example.com/ferryx-demo-preview",
    worktreeSlug: "wt-auth-refactor",
  };

  return { workspace, worktrees, panes, previewTab };
}
