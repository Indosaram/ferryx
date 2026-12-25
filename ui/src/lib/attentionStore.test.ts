import { afterEach, describe, expect, it, vi } from "vitest";

import { EMPTY_ATTENTION_SNAPSHOT, type AttentionSnapshot } from "./attentionTypes";
import {
  getAttentionSnapshot,
  overlayAttentionOnPaneActivity,
  resetAttentionStoreForTests,
  setAttentionSnapshotForTests,
  subscribeAttentionSnapshot,
} from "./attentionStore";

function makeSnapshot(revision: number, kind: "approval" | "completed" | "bell" | "failed" = "completed"): AttentionSnapshot {
  const item = {
    key: { type: "session" as const, hostId: "local", backendSessionId: "b-1" },
    kind,
    shelf: kind === "completed" || kind === "bell" ? ("center" as const) : ("stage" as const),
    status: { type: "active" as const },
    title: "Test",
    body: "Body",
    episodeId: `ep-${revision}`,
    workspaceLabel: "ferryx",
    worktreeLabel: "main",
    agentLabel: "Claude",
    target: { type: "session" as const, hostId: "local", backendSessionId: "b-1", workspaceHint: "ws-1" },
    promptAction: null,
    createdAtMs: 1000,
    updatedAtMs: 1000 + revision,
    turnDurationMs: null,
    bannerShown: true,
    muted: false,
  };
  return {
    revision,
    items: [item],
    stage: item.shelf === "stage" ? [item] : [],
    center: item.shelf === "center" ? [item] : [],
    counts: {
      dockBadge: 1,
      trayCount: 1,
      inboxStage: item.shelf === "stage" ? 1 : 0,
      inboxCenter: item.shelf === "center" ? 1 : 0,
      supervisorNeedsYou: item.shelf === "stage" ? 1 : 0,
      worktreesBadge: 1,
      mailBadge: 0,
    },
    chattyPrompt: null,
    mutedSessions: [],
  };
}

describe("attentionStore", () => {
  afterEach(() => {
    resetAttentionStoreForTests();
  });

  it("notifies external subscribers on snapshot updates and resets cleanly", () => {
    const listener = vi.fn();
    const stop = subscribeAttentionSnapshot(listener);
    expect(getAttentionSnapshot()).toEqual(EMPTY_ATTENTION_SNAPSHOT);

    setAttentionSnapshotForTests(makeSnapshot(3, "completed"));
    expect(listener).toHaveBeenCalledTimes(1);
    expect(getAttentionSnapshot().revision).toBe(3);

    resetAttentionStoreForTests();
    expect(getAttentionSnapshot()).toEqual(EMPTY_ATTENTION_SNAPSHOT);
    stop();
  });

  it("clears stale local done state when Rust snapshot revision > 0 has no active item", () => {
    const sessions = {
      s1: {
        id: "s1",
        cwd: "/wt",
        workspaceId: "ws-1",
        backendSessionId: "b-1",
      },
    } as unknown as Record<string, import("./types").TerminalSession>;

    const overlaid = overlayAttentionOnPaneActivity(
      { ...EMPTY_ATTENTION_SNAPSHOT, revision: 2 },
      sessions,
      {
        s1: { state: "done", title: "Done", isAgent: true, seen: false },
      },
    );
    expect(overlaid.s1?.seen).toBe(true);
  });

  it("keeps live local working state ahead of completed snapshot items", () => {
    const sessions = {
      s1: {
        id: "s1",
        cwd: "/wt",
        workspaceId: "ws-1",
        backendSessionId: "b-1",
      },
    } as unknown as Record<string, import("./types").TerminalSession>;

    const overlaid = overlayAttentionOnPaneActivity(
      makeSnapshot(4, "completed"),
      sessions,
      {
        s1: { state: "working", title: "Working", isAgent: true },
      },
    );
    expect(overlaid.s1?.state).toBe("working");
  });
});
