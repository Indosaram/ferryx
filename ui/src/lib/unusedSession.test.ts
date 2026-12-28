import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { SharedLayout } from "../state/layoutSync";
import { clearWorkspaceSnapshot, setWorkspaceSnapshot } from "../state/workspaceSnapshotCache";
import type { WorkspaceState } from "../state/workspaceStore";
import { layoutGet } from "./tauri";
import { closeUnusedSession, sharedLayoutShows } from "./unusedSession";

vi.mock("./tauri", async (importOriginal) => ({
  ...(await importOriginal<typeof import("./tauri")>()),
  layoutGet: vi.fn(),
}));

const place = { workspaceId: "ws", worktree: { wsId: "ws", slug: "feat-1" }, worktreePath: "/repo/feat-1" };

function layout(backendSessionId: string | null): SharedLayout {
  return {
    workspaceId: "ws",
    revision: 1,
    tabs: backendSessionId === null ? [] : [{
      id: "tab", kind: "terminal", label: "main", pinned: false,
      paneTree: {
        type: "split", direction: "vertical", ratio: 0.5,
        first: { type: "leaf", leafId: "one", backendSessionId: "other" },
        second: { type: "leaf", leafId: "two", backendSessionId },
      },
    }],
  };
}

describe("closeUnusedSession", () => {
  const close = vi.fn(async () => undefined);

  beforeEach(() => {
    close.mockClear();
    vi.mocked(layoutGet).mockReset();
    vi.stubGlobal("__TAURI_INTERNALS__", {});
  });
  afterEach(() => {
    vi.unstubAllGlobals();
    clearWorkspaceSnapshot();
  });

  it("closes a session that no pane and no shared layout names", async () => {
    vi.mocked(layoutGet).mockResolvedValue(layout(null));
    await closeUnusedSession("late", { place, getSessions: () => ({}), close });
    expect(close).toHaveBeenCalledWith("late");
  });

  it("keeps a session another workspace shows", async () => {
    vi.mocked(layoutGet).mockResolvedValue(layout(null));
    setWorkspaceSnapshot("ws-2", {
      sessions: { pane: { id: "pane", backendSessionId: "late" } },
    } as unknown as WorkspaceState);
    await closeUnusedSession("late", { place, getSessions: () => ({}), close });
    expect(close).not.toHaveBeenCalled();
  });

  it("keeps a session the worktree's shared layout names", async () => {
    vi.mocked(layoutGet).mockImplementation(async (_workspace, _revision, key) => layout(key === "wt:feat-1" ? "late" : null));
    await expect(sharedLayoutShows("late", place)).resolves.toBe(true);
    await closeUnusedSession("late", { place, getSessions: () => ({}), close });
    expect(close).not.toHaveBeenCalled();
  });

  it("keeps a session a pane takes while the layout is read", async () => {
    let answer!: (document: SharedLayout) => void;
    vi.mocked(layoutGet).mockImplementation(() => new Promise((resolve) => {
      const previous = answer;
      answer = (document) => { previous?.(document); resolve(document); };
    }));
    let sessions = {};
    const closing = closeUnusedSession("late", { place, getSessions: () => sessions, close });
    sessions = { pane: { id: "pane", backendSessionId: "late" } };
    answer(layout(null));
    await closing;
    expect(close).not.toHaveBeenCalled();
  });
});
