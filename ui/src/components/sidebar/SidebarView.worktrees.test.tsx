import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it } from "vitest";

import { sidebarLiveState, type SidebarModel, type SidebarWorktreeNode } from "./sidebarModel";
import { SidebarView } from "./SidebarView";

const node = (path: string, label: string, machineKey: string, root: boolean): SidebarWorktreeNode => ({
  key: `sidebar-worktree:ferryx:${path}`, workspaceId: machineKey === "local" ? "ferryx" : "daemon:ferryx", path,
  worktreeSlug: null, lifecycleKey: `p:ferryx${path}`, lifecycle: "active", pinnedTabs: [], label,
  hostLabel: machineKey === "local" ? null : "Studio", stale: false, listingFailure: null, machineKey, root,
});

const model: SidebarModel = {
  schemaVersion: 1, revision: 1, generatedAt: "2026-12-15T00:00:00Z", source: "desktop",
  collapsedGroupIds: [], advancedFeatures: false, showWorktrees: false, emptyState: null,
  projects: [{
    groupId: "ferryx", label: "ferryx", hostLabel: null, primaryWorkspaceId: "ferryx", status: null,
    members: [
      { workspaceId: "ferryx", kind: "local", machineId: null },
      { workspaceId: "daemon:ferryx", kind: "paired", machineId: "m-studio" },
    ],
    filterLabels: ["ferryx"], worktreesEmptyHint: null,
    worktrees: [
      node("/code/ferryx", "main", "local", true),
      node("/code/ferryx-wt/alpha", "alpha", "local", false),
      node("/work/ferryx", "studio-main", "machine:m-studio", true),
      node("/code/ferryx-wt/bravo", "bravo", "local", false),
      node("/work/ferryx-wt/charlie", "charlie", "machine:m-studio", false),
    ],
  }],
};

function renderView(query = "", shown = model) {
  return render(
    <SidebarView
      model={shown}
      live={sidebarLiveState(shown, {}, query)}
      filter={{ query, onChange: () => undefined }}
      actions={{ selectWorktree: () => undefined, toggleGroup: () => undefined }}
    />,
  );
}

const rowLabels = () => screen.queryAllByRole("listitem").map((item) => item.textContent ?? "");

afterEach(() => cleanup());

describe("SidebarView worktrees", () => {
  it("draws one block per machine with only its checkout until the worktrees are asked for", () => {
    renderView();
    const labels = rowLabels();
    expect(labels.some((text) => text.startsWith("main"))).toBe(true);
    expect(labels.some((text) => text.startsWith("studio-main"))).toBe(true);
    expect(labels.some((text) => text.startsWith("alpha") || text.startsWith("bravo") || text.startsWith("charlie"))).toBe(false);

    const toggles = screen.getAllByTestId("sidebar-worktrees-toggle");
    expect(toggles.map((toggle) => toggle.textContent)).toEqual(["2 worktrees", "1 worktree"]);

    fireEvent.click(toggles[0]);
    const opened = rowLabels();
    const index = (prefix: string) => opened.findIndex((text) => text.startsWith(prefix));
    expect([index("main"), index("alpha"), index("bravo"), index("studio-main")]).toEqual([0, 1, 2, 4]);
    expect(index("charlie")).toBe(-1);
    expect(screen.getAllByTestId("sidebar-worktrees-toggle")[0]).toHaveAttribute("aria-expanded", "true");
  });

  it("shows every matching worktree while the filter has a query", () => {
    renderView("char");
    expect(rowLabels().some((text) => text.startsWith("charlie"))).toBe(true);
    expect(screen.queryAllByTestId("sidebar-worktrees-toggle")).toHaveLength(0);
  });

  it("lists every worktree with no toggle once the owner turns worktrees on", () => {
    renderView("", { ...model, showWorktrees: true });
    expect(rowLabels().filter((text) => /^(alpha|bravo|charlie)/.test(text))).toHaveLength(3);
    expect(screen.queryAllByTestId("sidebar-worktrees-toggle")).toHaveLength(0);
  });
});
