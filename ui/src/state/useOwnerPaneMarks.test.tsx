import { act, cleanup, renderHook, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

vi.mock("../lib/nativeWindowFocus", () => ({ getNativeWindowFocused: () => true }));

import * as attention from "../lib/attentionStore";
import * as tauri from "../lib/tauri";
import { worktreeActivityKey } from "../components/sidebar/sidebarModel";
import { createFakeViewOwner, whenViews } from "../test/fakeViewOwner";
import { createLayoutState } from "./layout";
import { useOwnerPaneMarks } from "./useOwnerPaneMarks";
import { workspaceViewStore } from "./workspaceViewSync";
import type { WorkspaceState } from "./workspaceStore";

const state: WorkspaceState = {
  worktrees: [],
  activeWorktreePath: "/repo",
  sessions: {
    s1: { id: "s1", cwd: "/repo", workspaceId: "daemon:ws", worktree: null, backendSessionId: "b1", lifecycle: "working" },
  },
  layout: {
    ...createLayoutState([{ id: "tab", label: "tab", sessionId: "s1" }], "tab"),
    layoutsByTabId: {
      tab: { root: { type: "leaf", leafId: "leaf" }, activeLeafId: "leaf", expandedLeafId: null, sessionIdsByLeafId: { leaf: "s1" } },
    },
  },
};

const render = (viewing: boolean) => renderHook(() => useOwnerPaneMarks({
  enabled: false, projects: [], workspaceId: "daemon:ws", state, parked: [], viewing, markSessionSeen: () => {},
}));

afterEach(() => {
  cleanup();
  workspaceViewStore.follow([]);
  vi.restoreAllMocks();
});

describe("useOwnerPaneMarks", () => {
  const mark = { leafId: "leaf", state: "unread" as const, episodeId: "done:1" };

  it("scopes an owner mark to its workspace, never to the bare path", async () => {
    const owner = createFakeViewOwner("daemon:ws", { marks: [mark] });
    render(false);
    workspaceViewStore.follow([owner.owner]);

    await whenViews(workspaceViewStore, () => Object.keys(workspaceViewStore.getSnapshot().unreadKeys).length > 0);

    expect(workspaceViewStore.getSnapshot().unreadKeys).toEqual({ [worktreeActivityKey("daemon:ws", "/repo")]: true });
  });

  it("leaves a newer prompt alone when an older episode was read elsewhere", async () => {
    const markSessionSeen = vi.fn();
    vi.spyOn(attention, "getAttentionSnapshot").mockReturnValue({
      items: [{ key: { type: "session", backendSessionId: "b1" }, episodeId: "prompt:2", state: "pending" }],
    } as unknown as ReturnType<typeof attention.getAttentionSnapshot>);
    vi.spyOn(attention, "isAttentionItemActive").mockReturnValue(true);
    const dispatch = vi.spyOn(tauri, "dispatchAttentionAction").mockResolvedValue(undefined as never);
    const owner = createFakeViewOwner("daemon:ws", { marks: [{ ...mark, episodeId: "prompt:1", readAt: 1 }] });
    renderHook(() => useOwnerPaneMarks({
      enabled: false, projects: [], workspaceId: "daemon:ws", state, parked: [], viewing: false, markSessionSeen,
    }));
    workspaceViewStore.follow([owner.owner]);
    await whenViews(workspaceViewStore, () => workspaceViewStore.getSnapshot().views["daemon:ws"] !== undefined);
    await act(async () => {});

    expect(markSessionSeen).not.toHaveBeenCalled();
    expect(dispatch).not.toHaveBeenCalled();
  });

  it("marks the viewed pane read when the native window has focus and the webview does not", async () => {
    vi.spyOn(document, "hasFocus").mockReturnValue(false);
    const owner = createFakeViewOwner("daemon:ws", { marks: [mark] });
    render(true);
    workspaceViewStore.follow([owner.owner]);

    await waitFor(() => expect(owner.view.marks[0].readAt).toBeDefined());
  });
});
