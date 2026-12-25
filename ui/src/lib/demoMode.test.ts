import { describe, expect, it } from "vitest";
import {
  DEMO_WORKSPACE_ID,
  createDemoWorkspaceFixture,
  isDemoModeSearch,
} from "./demoMode";

describe("demoMode", () => {
  it("detects ?demo=1 and ?demo=true URL query params only", () => {
    expect(isDemoModeSearch("?demo=1")).toBe(true);
    expect(isDemoModeSearch("demo=true")).toBe(true);
    expect(isDemoModeSearch("?foo=bar&demo=1")).toBe(true);
    expect(isDemoModeSearch("?demo=0")).toBe(false);
    expect(isDemoModeSearch("?demo=false")).toBe(false);
    expect(isDemoModeSearch("")).toBe(false);
    expect(isDemoModeSearch(undefined)).toBe(false);
  });

  it("builds a staged ferryx-demo fixture with 2 worktrees, 2 agent panes, and 1 preview tab", () => {
    const fixture = createDemoWorkspaceFixture();
    expect(fixture.workspace.workspaceId).toBe(DEMO_WORKSPACE_ID);
    expect(fixture.worktrees).toHaveLength(2);
    expect(fixture.worktrees.map((w) => w.path)).toEqual([
      expect.stringContaining("wt-auth-refactor"),
      expect.stringContaining("wt-perf-bench"),
    ]);
    expect(fixture.panes).toHaveLength(2);
    expect(fixture.panes.map((p) => p.agentType)).toEqual(["claude", "codex"]);
    expect(fixture.previewTab.id).toBe("demo-preview-tab");
  });
});
