import { afterEach, describe, expect, it, vi } from "vitest";

import vectors from "../../../contracts/notification-wire-vectors.json";
import { routeAttentionNavigation } from "./attentionNavigation";
import {
  getAttentionSnapshot,
  overlayAttentionOnPaneActivity,
  overlayAttentionOnTabSummaries,
  overlayAttentionOnWorktreeSummaries,
  resetAttentionStoreForTests,
  selectAttentionByBackendSessionId,
  selectAttentionForKey,
  selectAttentionItemForSession,
  setAttentionSnapshotForTests,
} from "./attentionStore";
import type { AttentionSnapshot, NavigationTarget, NotificationSettings } from "./attentionTypes";

describe("contracts/notification-wire-vectors.json", () => {
  afterEach(() => {
    resetAttentionStoreForTests();
  });

  it("matches the AttentionSnapshot wire vector schema and counts", () => {
    const snapshot: AttentionSnapshot = vectors.attentionSnapshot as AttentionSnapshot;
    setAttentionSnapshotForTests(snapshot);

    expect(getAttentionSnapshot().revision).toBe(7);
    expect(getAttentionSnapshot().stage).toHaveLength(1);
    expect(getAttentionSnapshot().center).toHaveLength(1);
    expect(getAttentionSnapshot().counts.dockBadge).toBe(1);
    expect(getAttentionSnapshot().chattyPrompt).toEqual({
      sessionRef: "local:sess-chatty",
      count: 10,
      muted: false,
    });
    expect(getAttentionSnapshot().mutedSessions).toEqual(["local:sess-muted"]);

    const bySession = selectAttentionByBackendSessionId(getAttentionSnapshot());
    expect(bySession.get("sess-abc")?.kind).toBe("approval");
    expect(selectAttentionItemForSession(getAttentionSnapshot(), "sess-abc", "local")?.promptAction).toEqual({
      type: "toolApproval",
      toolName: "bash",
      summary: "Run cargo test",
    });
    expect(
      selectAttentionForKey(getAttentionSnapshot(), {
        type: "mail",
        accountId: "acc-1",
        emailId: "msg-42",
      })?.title,
    ).toBe("Alice");
  });

  it("routes every NavigationTarget wire vector variant to the right activity mode", () => {
    const targets = vectors.navigationTargets as NavigationTarget[];
    const modes: string[] = [];
    const onNavigateSession = vi.fn();
    const onNavigateMail = vi.fn();
    const onNavigateBrowserApproval = vi.fn();
    const onNavigateSupervisorChat = vi.fn();
    const onNavigateSupervisorDecision = vi.fn();

    for (const target of targets) {
      routeAttentionNavigation(target, {
        onSelectActivityMode: (mode) => modes.push(mode),
        onNavigateSession,
        onNavigateMail,
        onNavigateBrowserApproval,
        onNavigateSupervisorChat,
        onNavigateSupervisorDecision,
      });
    }

    expect(modes).toEqual(["worktrees", "mail", "browser", "supervisor", "supervisor"]);
    expect(onNavigateSession).toHaveBeenCalledWith(targets[0]);
    expect(onNavigateMail).toHaveBeenCalledWith({ accountId: "acc-1", emailId: "msg-42" });
    expect(onNavigateBrowserApproval).toHaveBeenCalledWith(targets[2]);
    expect(onNavigateSupervisorChat).toHaveBeenCalledWith(targets[3]);
    expect(onNavigateSupervisorDecision).toHaveBeenCalledWith(targets[4]);
  });

  it("satisfies the NotificationSettings wire vector shape", () => {
    const settings: NotificationSettings = vectors.notificationSettings as NotificationSettings;
    expect(settings.enabled).toBe(true);
    expect(settings.attentionFrame).toBe(true);
    expect(settings.notifyOnFinish).toBe(false);
    expect(settings.includeMailInDockBadge).toBe(false);
    expect(settings.phoneFinishedMode).toBe("longTurns");
    expect(settings.phoneLoudness).toEqual({
      decision: "timeSensitive",
      finished: "passive",
      error: "active",
    });
  });

  it("overlays session attention onto pane, tab, and worktree summaries", () => {
    const snapshot = vectors.attentionSnapshot as AttentionSnapshot;
    const sessions = {
      s1: {
        id: "s1",
        cwd: "/repo/wt-1",
        worktreePath: "/repo/wt-1",
        workspaceId: "ws-1",
        backendSessionId: "sess-abc",
      },
    } as unknown as Record<string, import("./types").TerminalSession>;
    const panes = overlayAttentionOnPaneActivity(snapshot, sessions, {});
    expect(panes.s1?.state).toBe("waiting");
    expect(panes.s1?.seen).toBe(false);

    const tabs = overlayAttentionOnTabSummaries(
      snapshot,
      {
        tabs: [{ id: "tab-1", label: "term", sessionId: "s1" }],
        activeTabId: "tab-1",
        layoutsByTabId: {},
      } as unknown as import("./types").LayoutState,
      sessions,
      {},
    );
    expect(tabs["tab-1"]?.waitingCount).toBe(1);

    const worktrees = overlayAttentionOnWorktreeSummaries(
      snapshot,
      [{ path: "/repo/wt-1" } as import("./types").Worktree],
      sessions,
      {},
    );
    expect(worktrees["/repo/wt-1"]?.hasWaiting).toBe(true);
  });
});
