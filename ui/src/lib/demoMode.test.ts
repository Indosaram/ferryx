import { describe, expect, it, vi } from "vitest";
import {
  DEMO_WORKSPACE_ID,
  createDemoWorkspaceFixture,
  createDemoWorkspaceServices,
  createInMemoryDemoStorage,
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
    expect(fixture.session.activeWorkspaceId).toBe(DEMO_WORKSPACE_ID);
  });

  it("keeps demo storage isolated in memory without mutating real localStorage", () => {
    const setItemSpy = vi.fn();
    const originalStorage = globalThis.localStorage;
    Object.defineProperty(globalThis, "localStorage", {
      configurable: true,
      value: {
        getItem: () => null,
        setItem: setItemSpy,
        removeItem: vi.fn(),
        clear: vi.fn(),
      },
    });
    try {
      const storage = createInMemoryDemoStorage();
      storage.setItem("ferryx.projects", JSON.stringify([{ workspaceId: DEMO_WORKSPACE_ID }]));
      expect(storage.getItem("ferryx.projects")).toContain(DEMO_WORKSPACE_ID);
      expect(storage.keys()).toEqual(["ferryx.projects"]);
      storage.removeItem("ferryx.projects");
      expect(storage.getItem("ferryx.projects")).toBeNull();
      expect(setItemSpy).not.toHaveBeenCalled();
    } finally {
      Object.defineProperty(globalThis, "localStorage", {
        configurable: true,
        value: originalStorage,
      });
    }
  });

  it("keeps DemoWorkspaceServices persistence purely in memory", async () => {
    const services = createDemoWorkspaceServices();
    expect(services.isDemo).toBe(true);

    const worktrees = await services.listWorktrees(DEMO_WORKSPACE_ID);
    expect(worktrees).toHaveLength(2);
    expect(await services.listWorktrees("other-workspace")).toEqual([]);

    const initial = await services.loadSession();
    expect(initial.activeWorkspaceId).toBe(DEMO_WORKSPACE_ID);

    await services.saveSession({
      ...initial,
      timestamp: 12345,
    });
    expect(services.getWriteCount()).toBe(1);
    expect(services.getPersistedSessionSnapshot().timestamp).toBe(12345);

    await services.clearSession();
    expect(services.getWriteCount()).toBe(2);
    expect(services.getPersistedSessionSnapshot().timestamp).toBe(0);
  });
});
