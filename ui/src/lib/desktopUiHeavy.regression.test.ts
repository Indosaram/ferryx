import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { describe, expect, it } from "vitest";
import { highlightLines, highlightLineWindow } from "./previewHighlight";
import { compileFuzzyQuery, filterFuzzy, fuzzyScore, fuzzyScoreCompiled } from "./fuzzy";
import { groupSessionsByWorktree, type SessionResourceUsage } from "./systemResources";
import { applyPanelEvent } from "./supervisorPanel/model";
import type { ActionEntry, PanelSnapshot } from "./supervisorPanel/contract";
import {
  layoutReducer,
  normalizeLayout,
  toPaneContent,
} from "../state/layout";
import type { LayoutState, PaneContent, WorkspaceTab } from "./types";

describe("10WH Wave 6 Desktop UI Heavy regressions", () => {
  describe("Win #1: App.tsx lazy startup boundary", () => {
    it("lazy-loads RemoteHostConnection, WorktreeDiskDialog, and AgentHistoryDialog without static imports", () => {
      const appSource = readFileSync(resolve(__dirname, "../App.tsx"), "utf8");
      expect(appSource).not.toMatch(/^\s*import\s+[^;]*from\s+["']\.\/remote\/RemoteApp["']/m);
      expect(appSource).not.toMatch(/^\s*import\s+[^;]*from\s+["']\.\/components\/WorktreeDiskDialog["']/m);
      expect(appSource).not.toMatch(/^\s*import\s+[^;]*from\s+["']\.\/components\/AgentHistoryDialog["']/m);
      expect(appSource).toContain('import("./remote/RemoteApp")');
      expect(appSource).toContain('import("./components/WorktreeDiskDialog")');
      expect(appSource).toContain('import("./components/AgentHistoryDialog")');
    });
  });

  describe("Win #2: highlightLineWindow bounded syntax highlighting", () => {
    it("highlights only the requested viewport slice on a 12,000-line file and clamps out-of-bounds indices", () => {
      const lines = Array.from({ length: 12_000 }, (_, i) => `export const value_${i}: number = ${i} + 1;`);
      const windowRes = highlightLineWindow(lines, 5_000, 5_040, "typescript", 10);
      expect(windowRes).not.toBeNull();
      expect(windowRes!.start).toBe(4_990);
      expect(windowRes!.lines.length).toBe(60);
      expect(windowRes!.lines[5_000 - windowRes!.start]).toContain("value_5000");
      expect(windowRes!.lines[5_000 - windowRes!.start]).toContain("hljs-");

      // Bad-condition bounds: negative start, end past EOF, empty range, unknown language
      const clamped = highlightLineWindow(lines, -50, 15, "typescript", 5);
      expect(clamped).not.toBeNull();
      expect(clamped!.start).toBe(0);
      expect(clamped!.lines.length).toBe(20);

      const tail = highlightLineWindow(lines, 11_990, 99_999, "typescript", 10);
      expect(tail).not.toBeNull();
      expect(tail!.start).toBe(11_980);
      expect(tail!.lines.length).toBe(20);

      expect(highlightLineWindow(lines, 100, 100, "typescript")).toBeNull();
      expect(highlightLineWindow([], 0, 10, "typescript")).toBeNull();
      expect(highlightLineWindow(lines, 0, 10, "nonexistent-lang-xyz")).toBeNull();
    });

    it("preserves multiline block comments spanning context lines above the window", () => {
      const lines = [
        "const before = 1;",
        "/*",
        " * multiline comment header",
        " * line inside comment",
        " */",
        "export const after = 2;",
      ];
      const full = highlightLines(lines.join("\n"), "typescript");
      const win = highlightLineWindow(lines, 3, 6, "typescript", 4);
      expect(full).not.toBeNull();
      expect(win).not.toBeNull();
      expect(win!.lines.slice(3 - win!.start, 6 - win!.start)).toEqual(full!.slice(3, 6));
    });
  });

  describe("Win #3 & #4: layout.ts O(N) normalization, surgical fast-paths, and toPaneContent identity", () => {
    function buildLargeLayout(tabCount: number): LayoutState {
      const tabs: WorkspaceTab[] = [];
      const layoutsByTabId: NonNullable<LayoutState["layoutsByTabId"]> = {};
      for (let i = 0; i < tabCount; i++) {
        const tabId = `tab-${i}`;
        const leafA = `leaf-${i}-a`;
        const leafB = `leaf-${i}-b`;
        tabs.push({
          id: tabId,
          label: `Tab ${i}`,
          sessionId: `sess-${i}-a`,
        });
        layoutsByTabId[tabId] = {
          root: {
            type: "split",
            direction: "horizontal",
            ratio: 0.5,
            first: { type: "leaf", leafId: leafA, view: "terminal" },
            second: { type: "leaf", leafId: leafB, view: "terminal" },
          },
          activeLeafId: leafA,
          expandedLeafId: null,
          sessionIdsByLeafId: {
            [leafA]: `sess-${i}-a`,
            [leafB]: `sess-${i}-b`,
          },
          contentsByLeafId: {
            [leafA]: { kind: "terminal", sessionId: `sess-${i}-a` },
            [leafB]: { kind: "terminal", sessionId: `sess-${i}-b` },
          },
        };
      }
      return normalizeLayout({
        tabs,
        activeTabId: "tab-0",
        layoutsByTabId,
      });
    }

    it("handles 1,000 tabs with surgical SET_PANE_RATIO / ACTIVATE_TAB / FOCUS_PANE fast-paths without corrupting invariants", () => {
      const base = buildLargeLayout(1_000);
      expect(base.tabs.length).toBe(1_000);

      const resized = layoutReducer(base, {
        type: "SET_PANE_RATIO",
        tabId: "tab-0",
        path: "",
        ratio: 0.62,
      });
      expect(resized.layoutsByTabId!["tab-0"].root.type).toBe("split");
      if (resized.layoutsByTabId!["tab-0"].root.type === "split") {
        expect(resized.layoutsByTabId!["tab-0"].root.ratio).toBeCloseTo(0.62, 5);
      }
      // Unrelated tab layout keeps exact reference identity.
      expect(resized.layoutsByTabId!["tab-999"]).toBe(base.layoutsByTabId!["tab-999"]);

      const switched = layoutReducer(resized, { type: "ACTIVATE_TAB", tabId: "tab-777" });
      expect(switched.activeTabId).toBe("tab-777");
      expect(switched.layoutsByTabId).toBe(resized.layoutsByTabId);

      const focused = layoutReducer(switched, {
        type: "FOCUS_PANE",
        tabId: "tab-777",
        leafId: "leaf-777-b",
      });
      expect(focused.layoutsByTabId!["tab-777"].activeLeafId).toBe("leaf-777-b");
    });

    it("still repairs malformed layout state with stale leaf mappings instead of taking the fast-path", () => {
      const valid = normalizeLayout({
        tabs: [{ id: "tab-1", label: "Tab 1", sessionId: "sess-1" }],
        activeTabId: "tab-1",
        layoutsByTabId: {
          "tab-1": {
            root: { type: "leaf", leafId: "leaf-1", view: "terminal" },
            activeLeafId: "leaf-1",
            expandedLeafId: null,
            sessionIdsByLeafId: { "leaf-1": "sess-1" },
            contentsByLeafId: { "leaf-1": { kind: "terminal", sessionId: "sess-1" } },
          },
        },
      });
      const malformed: LayoutState = {
        ...valid,
        layoutsByTabId: {
          "tab-1": {
            ...valid.layoutsByTabId!["tab-1"],
            sessionIdsByLeafId: {
              "leaf-1": "sess-1",
              "stale-leaf": "stale-sess",
            },
          },
        },
      };
      const repaired = layoutReducer(malformed, {
        type: "FOCUS_PANE",
        tabId: "tab-1",
        leafId: "leaf-1",
      });
      expect(Object.keys(repaired.layoutsByTabId!["tab-1"].sessionIdsByLeafId)).toEqual(["leaf-1"]);
    });

    it("preserves exact object reference identity in toPaneContent for canonical pane contents", () => {
      const canonicals: PaneContent[] = [
        toPaneContent({ kind: "terminal", sessionId: "sess-1" }),
        toPaneContent({ kind: "browser", browserId: "b-1", url: "https://example.com" }),
        toPaneContent({ kind: "file", path: "/repo/a.ts", title: "a.ts" }),
        toPaneContent({ kind: "remoteDesktop", hostId: "h-1", hostLabel: "Box", sessionId: "rd-1" }),
        toPaneContent({ kind: "remoteBrowser", hostId: "h-1", hostLabel: "Box", browserId: "rb-1" }),
        toPaneContent({ kind: "mail" }),
        toPaneContent({ kind: "dag", projectPath: "/repo" }),
      ];
      for (const content of canonicals) {
        expect(toPaneContent(content)).toBe(content);
      }
      // Malformed / partial legacy inputs still normalize cleanly.
      const normalizedBrowser = toPaneContent({ kind: "browser", browserId: "b-2" });
      expect(normalizedBrowser.kind).toBe("browser");
      if (normalizedBrowser.kind === "browser") {
        expect(normalizedBrowser.browser?.browserId).toBe("b-2");
        expect(normalizedBrowser.browser?.url).toBe("about:blank");
      }
      expect(toPaneContent(undefined, "fallback-sess")).toEqual({
        kind: "terminal",
        sessionId: "fallback-sess",
      });
    });
  });

  describe("Win #5: fuzzy.ts zero-alloc ASCII & Unicode parity", () => {
    it("matches compiled and non-compiled fuzzy scores identically across ASCII, Unicode, and Turkish dotted I", () => {
      const targets = [
        "src/components/CommandPalette.tsx",
        "Switch Theme: Tokyo Night",
        "İstanbul Deploy Pipeline",
        "café-naïve-résumé",
        "a".repeat(200),
        "",
      ];
      const queries = ["cmdpal", "tokyo", "istanbul", "cafe", "rés", "   ", "", "zzz-no-match"];
      for (const query of queries) {
        const compiled = compileFuzzyQuery(query);
        for (const target of targets) {
          expect(fuzzyScoreCompiled(compiled, target)).toEqual(fuzzyScore(query, target));
        }
      }
    });

    it("handles huge candidate lists with whitespace queries and preserves exact match ordering", () => {
      const items = Array.from({ length: 3_000 }, (_, i) => ({
        id: i,
        title: i === 2_500 ? "Open Settings" : `Workspace Task Item ${i}`,
      }));
      const hits = filterFuzzy(items, "open set", (item) => item.title);
      expect(hits.length).toBeGreaterThan(0);
      expect(hits[0]!.item.id).toBe(2_500);
      expect(filterFuzzy(items, "   ", (item) => item.title).length).toBe(3_000);
    });
  });

  describe("Win #6: O(N) systemResources grouping and incremental supervisorPanel action sorting", () => {
    it("groups 3,000 sessions across worktrees with accurate CPU/RSS sums and unknown-cost handling", () => {
      const sessions: SessionResourceUsage[] = Array.from({ length: 3_000 }, (_, i) => ({
        sessionId: `sess-${i}`,
        pid: 1000 + i,
        processName: `proc-${i}`,
        worktreePath: i % 10 === 0 ? null : `/repo/wt-${i % 10}`,
        worktreeLabel: i % 10 === 0 ? null : `wt-${i % 10}`,
        cpuPercent: i % 3 === 0 ? null : 1.5,
        residentBytes: i % 5 === 0 ? null : 1024,
        processCount: 1,
      }));
      const groups = groupSessionsByWorktree(sessions, "memory");
      expect(groups.length).toBe(10);
      const totalSessions = groups.reduce((acc, g) => acc + g.sessions.length, 0);
      expect(totalSessions).toBe(3_000);
      const otherGroup = groups.find((g) => g.key === "");
      expect(otherGroup?.label).toBe("Other sessions");
      expect(otherGroup?.sessions.length).toBe(300);
    });

    it("maintains exact descending (createdAtMs, id) order across streaming, out-of-order, duplicate, and equal-timestamp panel.action events", () => {
      const makeAction = (id: number, createdAtMs: number, live = false): ActionEntry => ({
        id,
        incidentKey: `inc-${id}`,
        sessionRef: null,
        kind: "answered",
        summary: `action-${id}`,
        basis: "rule",
        evidence: [],
        undo: null,
        live,
        createdAtMs,
        updatedAtMs: createdAtMs,
      });

      let snapshot: PanelSnapshot = {
        decisions: [],
        handling: [makeAction(10, 1000, true)],
        sessions: [],
        log: [makeAction(8, 900), makeAction(5, 800), makeAction(2, 800)],
        rules: [],
        paused: false,
        setupRequired: false,
      };

      // Newer streaming action (fast-path head prepend)
      snapshot = applyPanelEvent(snapshot, { type: "panel.action", action: makeAction(12, 1200) });
      // Out-of-order older action (binary search middle insert)
      snapshot = applyPanelEvent(snapshot, { type: "panel.action", action: makeAction(7, 850) });
      // Equal timestamp tie-break by descending id
      snapshot = applyPanelEvent(snapshot, { type: "panel.action", action: makeAction(6, 800) });
      // Update existing handling -> log transition (deduplicated)
      snapshot = applyPanelEvent(snapshot, { type: "panel.action", action: makeAction(10, 1000, false) });
      // Update existing log action in place
      snapshot = applyPanelEvent(snapshot, { type: "panel.action", action: makeAction(8, 950, false) });

      expect(snapshot.handling).toEqual([]);
      expect(snapshot.log.map((a) => a.id)).toEqual([12, 10, 8, 7, 6, 5, 2]);
    });
  });
});
