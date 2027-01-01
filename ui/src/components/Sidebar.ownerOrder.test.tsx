import "@testing-library/jest-dom/vitest";
import { act, cleanup, render, screen, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { SIDEBAR_COLLAPSED_PROJECTS_STORAGE_KEY, SIDEBAR_WORKTREE_ORDER_STORAGE_KEY } from "../lib/storageKeys";
import type { Worktree } from "../lib/types";
import { workspaceViewStore } from "../state/workspaceViewSync";
import { createFakeViewOwner, whenViews } from "../test/fakeViewOwner";
import { ownerRowKey } from "./sidebar/ownerOrder";
import { worktreeActivityKey } from "./sidebar/sidebarModel";
import { Sidebar } from "./Sidebar";

function worktree(slug: string): Worktree {
  return {
    path: `/repos/alpha/${slug}`,
    head: slug,
    branch: `refs/heads/orca/alpha/${slug}`,
    bare: false,
    detached: false,
    locked: null,
    prunable: null,
  };
}

const first = worktree("first");
const second = worktree("second");
const key = (row: Worktree) => ownerRowKey(row, { workspaceId: "alpha", repoRoot: "/repos/alpha" });
const storedOrder = { alpha: [`sidebar-worktree:alpha:${second.path}`, `sidebar-worktree:alpha:${first.path}`] };

function renderSidebar(overrides: Partial<React.ComponentProps<typeof Sidebar>> = {}) {
  return render(
    <Sidebar
      projects={[{ workspaceId: "alpha", repoRoot: "/repos/alpha", gitRoot: "/repos/alpha" }]}
      activeProjectId="alpha"
      worktrees={[first, second]}
      agents={[]}
      activePath=""
      onSelectWorktree={vi.fn()}
      onCreateWorktree={vi.fn()}
      {...overrides}
    />,
  );
}

function visibleWorktreeNames() {
  return within(screen.getByRole("list", { name: "alpha worktrees" }))
    .getAllByRole("button", { name: /first|second/ })
    .map((button) => button.textContent?.trim());
}

beforeEach(() => {
  localStorage.clear();
  localStorage.setItem("ferryx.sidebar.showWorktrees", "true");
  localStorage.setItem(SIDEBAR_COLLAPSED_PROJECTS_STORAGE_KEY, JSON.stringify([]));
});

afterEach(() => {
  cleanup();
  workspaceViewStore.follow([]);
  workspaceViewStore.setUnreadKeys({});
});

describe("Sidebar owner order", () => {
  it("puts the owner's order over this desktop's", async () => {
    localStorage.setItem(SIDEBAR_WORKTREE_ORDER_STORAGE_KEY, JSON.stringify(storedOrder));
    const owner = createFakeViewOwner("alpha", { worktreeOrder: [key(first), key(second)] });
    renderSidebar();
    expect(visibleWorktreeNames()).toEqual(["second", "first"]);

    await act(async () => {
      workspaceViewStore.follow([owner.owner]);
      await whenViews(workspaceViewStore, () => workspaceViewStore.getSnapshot().orders.alpha !== undefined);
    });

    expect(visibleWorktreeNames()).toEqual(["first", "second"]);
    expect(owner.writes).toEqual([]);
  });

  it("puts the owner's order over the hub's", async () => {
    const owner = createFakeViewOwner("alpha", { worktreeOrder: [key(first), key(second)] });
    workspaceViewStore.follow([owner.owner]);
    await whenViews(workspaceViewStore, () => workspaceViewStore.getSnapshot().orders.alpha !== undefined);

    renderSidebar({ laneOrder: { alpha: ["w:alpha/second", "w:alpha/first"] } });

    expect(visibleWorktreeNames()).toEqual(["first", "second"]);
  });

  it("hands the local order to an owner that stores none", async () => {
    localStorage.setItem(SIDEBAR_WORKTREE_ORDER_STORAGE_KEY, JSON.stringify(storedOrder));
    const owner = createFakeViewOwner("alpha");
    renderSidebar();

    // The hand-over is a sidebar effect, and React holds renders until `act` returns: wait for
    // the read inside one scope and for the write it causes in the next.
    await act(async () => {
      workspaceViewStore.follow([owner.owner]);
      await whenViews(workspaceViewStore, () => workspaceViewStore.getSnapshot().views.alpha !== undefined);
    });
    await act(() =>
      whenViews(workspaceViewStore, () => workspaceViewStore.getSnapshot().orders.alpha !== undefined));

    expect(owner.view.worktreeOrder).toEqual([key(second), key(first)]);
    expect(owner.writes).toHaveLength(1);
  });

  it("keeps the local order for an owner without the capability", async () => {
    localStorage.setItem(SIDEBAR_WORKTREE_ORDER_STORAGE_KEY, JSON.stringify(storedOrder));
    let answered!: () => void;
    const read = new Promise<void>((resolve) => { answered = resolve; });
    renderSidebar();

    await act(async () => {
      workspaceViewStore.follow([{
        workspaceId: "alpha",
        ownerKey: "old",
        connect: () => ({
          read: async () => { answered(); return null; },
          write: async () => { throw new Error("an old owner is never written"); },
        }),
      }]);
      await read;
    });

    expect(visibleWorktreeNames()).toEqual(["second", "first"]);
    expect(workspaceViewStore.getSnapshot().views).toEqual({});
  });
});

describe("Sidebar owner marks", () => {
  it("lights only the row of the workspace that owns the mark", () => {
    renderSidebar();
    const unreadDots = () => screen.getByRole("list", { name: "alpha worktrees" })
      .querySelectorAll('[data-status-state="unread"]');

    act(() => workspaceViewStore.setUnreadKeys({ [worktreeActivityKey("daemon:other", second.path)]: true }));
    expect(unreadDots()).toHaveLength(0);

    act(() => workspaceViewStore.setUnreadKeys({ [worktreeActivityKey("alpha", second.path)]: true }));
    expect(unreadDots()).toHaveLength(1);
    expect(unreadDots()[0].closest("button")).toHaveTextContent("second");
  });
});
