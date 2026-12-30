import { describe, expect, it } from "vitest";

import type { PairedHostReachabilityView } from "../lib/pairedHostReachability";
import type { RegisteredProject } from "../lib/tauri";
import type { TerminalSession, Worktree } from "../lib/types";
import { createLayoutState } from "./layout";
import type { RemoteHostState } from "./remoteHostStore";
import {
  applyWorktreeOrder,
  groupWorktreesByProject,
  worktreeSortableId,
} from "../components/sidebar/sidebarRows";
import { canonicalJson, deepEqualJson } from "./layoutSync";
import {
  findTabIdForSession,
  getSessionsForTabs,
  selectTabActivitySummaries,
  selectWorktreeActivitySummaries,
  type WorkspaceState,
} from "./workspaceStore";

const makeWorktree = (path: string, branch: string | null, extra: Partial<Worktree> = {}): Worktree => ({
  path,
  head: "deadbeef",
  branch,
  bare: false,
  detached: false,
  locked: null,
  prunable: null,
  ...extra,
});

const EMPTY_REMOTE: RemoteHostState = {
  hosts: {},
  activeHostId: null,
  discovering: false,
  nativeStatus: "ready",
  machineFeaturesEnabled: true,
};

const UNSUPPORTED_REACHABILITY: PairedHostReachabilityView = { supported: false, entry: null };

describe("Win #1: sidebarRows groupWorktreesByProject & applyWorktreeOrder", () => {
  it("groups large multi-project worktree lists in O(P + W) and deduplicates repeated keys", () => {
    const projectCount = 120;
    const worktreesPerProject = 5;
    const projects: RegisteredProject[] = [];
    const inactiveProjectWorktrees: Record<string, Worktree[]> = {};

    for (let p = 0; p < projectCount; p++) {
      const id = `proj-${p}`;
      const root = `/code/proj-${p}`;
      projects.push({
        workspaceId: id,
        repoRoot: root,
        gitRoot: root,
        gitRemote: `git@github.com:org/proj-${p}.git`,
      });
      if (p > 0) {
        const list: Worktree[] = [];
        for (let w = 0; w < worktreesPerProject; w++) {
          list.push(makeWorktree(w === 0 ? root : `${root}/.wt/w-${w}`, `branch-${w}`));
        }
        inactiveProjectWorktrees[id] = list;
      }
    }

    // Active project has a duplicate row for the same path; first-seen wins (exact parity).
    const activeWorktrees: Worktree[] = [
      makeWorktree("/code/proj-0", "main", { stale: false }),
      makeWorktree("/code/proj-0", "main", { stale: true }),
      makeWorktree("/code/proj-0/.wt/w-1", "branch-1"),
    ];

    const grouped = groupWorktreesByProject({
      worktrees: activeWorktrees,
      projects,
      activeProjectId: "proj-0",
      inactiveProjectWorktrees,
      hosts: [],
      remoteState: EMPTY_REMOTE,
      reachability: () => UNSUPPORTED_REACHABILITY,
    });

    expect(grouped.size).toBe(projectCount);
    const activeRows = grouped.get("proj-0") ?? [];
    expect(activeRows).toHaveLength(2);
    expect(activeRows[0].path).toBe("/code/proj-0");
    expect(activeRows[0].stale).toBe(false);

    for (let p = 1; p < projectCount; p++) {
      expect(grouped.get(`proj-${p}`)).toHaveLength(worktreesPerProject);
    }
  });

  it("applyWorktreeOrder handles qualified keys, member keys, fallback paths, duplicates, and stale order entries", () => {
    const rows: Worktree[] = [
      makeWorktree("/code/a", "main", { workspaceId: "ws1" }),
      makeWorktree("/code/b", "feat-b", { workspaceId: "ws1" }),
      makeWorktree("/code/c", "feat-c"),
      makeWorktree("/code/d", "feat-d", { workspaceId: "ws2" }),
    ];
    const grouped = new Map<string, Worktree[]>([["proj-1", rows]]);
    const qualifiedB = worktreeSortableId("proj-1", "/code/b", "ws1");

    const ordered = applyWorktreeOrder(grouped, {
      "proj-1": [
        "missing::/nowhere",
        "/code/c",
        qualifiedB,
        qualifiedB, // duplicate order entry must not duplicate row
        "ws2:/code/d", // member-qualified fallback
      ],
    });

    expect((ordered.get("proj-1") ?? []).map((r) => r.path)).toEqual([
      "/code/c",
      "/code/b",
      "/code/d",
      "/code/a",
    ]);
  });

  it("applyWorktreeOrder preserves original order when savedOrder is empty or contains only stale keys", () => {
    const rows: Worktree[] = [
      makeWorktree("/code/1", "b1"),
      makeWorktree("/code/2", "b2"),
    ];
    const grouped = new Map<string, Worktree[]>([["proj-1", rows]]);
    expect((applyWorktreeOrder(grouped, {}).get("proj-1") ?? []).map((r) => r.path)).toEqual([
      "/code/1",
      "/code/2",
    ]);
    expect(
      (applyWorktreeOrder(grouped, { "proj-1": ["stale-1", "stale-2"] }).get("proj-1") ?? []).map(
        (r) => r.path,
      ),
    ).toEqual(["/code/1", "/code/2"]);
  });
});

describe("Win #3: deepEqualJson parity with canonicalJson", () => {
  const cases: Array<[string, unknown, unknown]> = [
    ["primitives equal", 42, 42],
    ["primitives mismatch", 42, "42"],
    ["null vs undefined", null, undefined],
    ["NaN equals null like JSON.stringify", Number.NaN, null],
    ["Infinity equals null like JSON.stringify", Number.POSITIVE_INFINITY, null],
    ["negative zero equals positive zero", -0, 0],
    ["object key order independent", { b: 1, a: { y: 2, x: [3, 4] } }, { a: { x: [3, 4], y: 2 }, b: 1 }],
    ["undefined object properties ignored", { a: 1, b: undefined }, { a: 1 }],
    ["both sides undefined properties ignored", { a: 1, x: undefined }, { a: 1, y: undefined }],
    ["extra defined key mismatch", { a: 1, b: null }, { a: 1 }],
    ["array undefined coerced to null like JSON.stringify", [1, undefined, 3], [1, null, 3]],
    ["array length mismatch", [1, 2], [1, 2, 3]],
    ["array vs object mismatch", [1, 2], { 0: 1, 1: 2 }],
    ["deeply nested mismatch", { a: [{ b: { c: 1 } }] }, { a: [{ b: { c: 2 } }] }],
  ];

  for (const [label, left, right] of cases) {
    it(`matches canonicalJson equality for: ${label}`, () => {
      const expected = canonicalJson(left) === canonicalJson(right);
      expect(deepEqualJson(left, right)).toBe(expected);
      expect(deepEqualJson(right, left)).toBe(expected);
    });
  }
});

describe("Win #5: workspaceStore O(T) tab/session traversal across active + parked worktreeLayouts", () => {
  const makeSession = (
    id: string,
    worktreePath: string,
    lifecycle: TerminalSession["lifecycle"],
  ): TerminalSession => ({
    id,
    cwd: worktreePath,
    workspaceId: "ws",
    worktree: null,
    worktreePath,
    backendSessionId: `backend-${id}`,
    lifecycle,
  });

  it("finds sessions, tab summaries, and worktree summaries across mounted and parked worktree layouts", () => {
    const s1 = makeSession("sess-1", "/repo/main", "working");
    const s2 = makeSession("sess-2", "/repo/wt-a", "working");
    const s3 = makeSession("sess-3", "/repo/wt-b", "working");

    const state: WorkspaceState = {
      worktrees: [
        makeWorktree("/repo/main", "main"),
        makeWorktree("/repo/wt-a", "wt-a"),
        makeWorktree("/repo/wt-b", "wt-b"),
      ],
      activeWorktreePath: "/repo/main",
      sessions: {
        [s1.id]: s1,
        [s2.id]: s2,
        [s3.id]: s3,
      },
      activityBySessionId: {
        [s1.id]: { state: "working", title: "Main", isAgent: true, agentType: "claude" },
        [s2.id]: { state: "waiting", title: "WT A", isAgent: true, agentType: "claude" },
        [s3.id]: { state: "done", title: "WT B", isAgent: true, agentType: "claude" },
      },
      layout: {
        ...createLayoutState(),
        tabs: [
          {
            id: "tab-main",
            label: "Main",
            sessionId: s1.id,
          },
        ],
        activeTabId: "tab-main",
      },
      worktreeLayouts: {
        "/repo/wt-a": {
          ...createLayoutState(),
          tabs: [
            {
              id: "tab-a",
              label: "WT A",
              sessionId: s2.id,
            },
          ],
          activeTabId: "tab-a",
        },
        "/repo/wt-b": {
          ...createLayoutState(),
          tabs: [
            {
              id: "tab-b",
              label: "WT B",
              sessionId: s3.id,
            },
          ],
          activeTabId: "tab-b",
        },
      },
    };

    expect(findTabIdForSession(state, s1.id)).toBe("tab-main");
    expect(findTabIdForSession(state, s2.id)).toBe("tab-a");
    expect(findTabIdForSession(state, s3.id)).toBe("tab-b");
    expect(findTabIdForSession(state, "missing-session")).toBeNull();

    expect(getSessionsForTabs(state, ["tab-main", "tab-b"]).map((s) => s.id)).toEqual([s1.id, s3.id]);
    expect(getSessionsForTabs(state, [])).toEqual([]);

    const tabSummaries = selectTabActivitySummaries(state);
    expect(tabSummaries["tab-main"]?.hasWorking).toBe(true);
    expect(tabSummaries["tab-a"]?.hasWaiting).toBe(true);
    expect(tabSummaries["tab-b"]?.hasDone).toBe(true);

    const wtSummaries = selectWorktreeActivitySummaries(state);
    expect(wtSummaries["/repo/main"]?.hasWorking).toBe(true);
    expect(wtSummaries["/repo/wt-a"]?.hasWaiting).toBe(true);
    expect(wtSummaries["/repo/wt-b"]?.hasDone).toBe(true);
  });
});
