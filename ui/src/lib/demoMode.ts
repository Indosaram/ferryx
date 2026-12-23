import type { PersistedWorkspaceSession, RegisteredProject, Worktree } from "./types";

export const DEMO_WORKSPACE_ID = "ferryx-demo";
export const DEMO_REPO_ROOT = "/demo/ferryx-demo";

export type DemoStorageAdapter = {
  getItem: (key: string) => string | null;
  setItem: (key: string, value: string) => void;
  removeItem: (key: string) => void;
  clear: () => void;
  keys: () => string[];
};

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
  session: PersistedWorkspaceSession;
};

export type DemoWorkspaceServices = {
  readonly isDemo: true;
  readonly storage: DemoStorageAdapter;
  readonly listWorktrees: (workspaceId: string) => Promise<Worktree[]>;
  readonly saveSession: (session: PersistedWorkspaceSession) => Promise<void>;
  readonly loadSession: () => Promise<PersistedWorkspaceSession>;
  readonly clearSession: () => Promise<void>;
  readonly getPersistedSessionSnapshot: () => PersistedWorkspaceSession;
  readonly getWriteCount: () => number;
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
 * Creates an isolated in-memory storage adapter so `--demo` never mutates real `localStorage` keys.
 */
export function createInMemoryDemoStorage(): DemoStorageAdapter {
  const store = new Map<string, string>();
  return {
    getItem: (key) => store.get(key) ?? null,
    setItem: (key, value) => {
      store.set(key, String(value));
    },
    removeItem: (key) => {
      store.delete(key);
    },
    clear: () => {
      store.clear();
    },
    keys: () => Array.from(store.keys()),
  };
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

  const session: PersistedWorkspaceSession = {
    version: 3,
    timestamp: 0,
    activeWorkspaceId: DEMO_WORKSPACE_ID,
    workspaces: {
      [DEMO_WORKSPACE_ID]: {
        workspaceId: DEMO_WORKSPACE_ID,
        repoRoot: DEMO_REPO_ROOT,
        worktrees: worktrees.map((wt) => wt.path),
        layout: {
          groups: [{ id: "demo-group-1", tabIds: ["demo-tab-agents", previewTab.id] }],
          activeGroupId: "demo-group-1",
          tabs: [
            {
              id: "demo-tab-agents",
              label: "Parallel Agents",
              kind: "terminal",
              worktreePath: worktrees[0].path,
            },
            {
              id: previewTab.id,
              label: previewTab.title,
              kind: "browser",
              url: previewTab.url,
              worktreePath: worktrees[0].path,
            },
          ],
        },
      } as unknown as PersistedWorkspaceSession["workspaces"][string],
    },
  };

  return { workspace, worktrees, panes, previewTab, session };
}

/**
 * Self-contained in-memory workspace services for isolated `--demo` mode.
 * All session persistence calls are safe in-memory no-ops and never touch disk,
 * `localStorage`, or a running user daemon.
 */
export function createDemoWorkspaceServices(
  fixture: DemoWorkspaceFixture = createDemoWorkspaceFixture(),
): DemoWorkspaceServices {
  const storage = createInMemoryDemoStorage();
  let currentSession: PersistedWorkspaceSession = structuredClone(fixture.session);
  let writeCount = 0;

  return {
    isDemo: true,
    storage,
    listWorktrees: async (workspaceId: string) =>
      workspaceId === DEMO_WORKSPACE_ID ? fixture.worktrees.map((wt) => ({ ...wt })) : [],
    saveSession: async (session: PersistedWorkspaceSession) => {
      writeCount += 1;
      currentSession = structuredClone(session);
    },
    loadSession: async () => structuredClone(currentSession),
    clearSession: async () => {
      writeCount += 1;
      currentSession = structuredClone(fixture.session);
    },
    getPersistedSessionSnapshot: () => structuredClone(currentSession),
    getWriteCount: () => writeCount,
  };
}
