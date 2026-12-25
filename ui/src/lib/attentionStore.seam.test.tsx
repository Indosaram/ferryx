import { act, cleanup, render, screen, waitFor } from "@testing-library/react";
import { StrictMode, useState } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { useAttentionNavigation } from "./attentionNavigation";
import {
  getAttentionSnapshot,
  resetAttentionStoreForTests,
  stopAttentionStore,
  subscribeAttentionSnapshot,
  useAttentionCounts,
  useAttentionStore,
} from "./attentionStore";
import { EMPTY_ATTENTION_SNAPSHOT, type AttentionSnapshot, type NavigationTarget } from "./attentionTypes";
import type { ActivityMode } from "./sidebarPersistence";

const bridge = vi.hoisted(() => {
  const snapshotHandlers = new Set<(snap: AttentionSnapshot) => void>();
  const navigateHandlers = new Set<(target: NavigationTarget) => void>();
  let unlistenSnapshotCount = 0;
  let unlistenNavigateCount = 0;

  return {
    snapshotHandlers,
    navigateHandlers,
    getUnlistenSnapshotCount: () => unlistenSnapshotCount,
    getUnlistenNavigateCount: () => unlistenNavigateCount,
    resetCounts: () => {
      snapshotHandlers.clear();
      navigateHandlers.clear();
      unlistenSnapshotCount = 0;
      unlistenNavigateCount = 0;
    },
    getAttentionSnapshot: vi.fn<() => Promise<AttentionSnapshot>>(),
    onAttentionSnapshotUpdated: vi.fn(async (handler: (snap: AttentionSnapshot) => void) => {
      snapshotHandlers.add(handler);
      return () => {
        if (snapshotHandlers.delete(handler)) {
          unlistenSnapshotCount += 1;
        }
      };
    }),
    onAttentionNavigate: vi.fn(async (handler: (target: NavigationTarget) => void) => {
      navigateHandlers.add(handler);
      return () => {
        if (navigateHandlers.delete(handler)) {
          unlistenNavigateCount += 1;
        }
      };
    }),
    markAttentionNavigationReady: vi.fn(async () => undefined),
    dispatchAttentionAction: vi.fn(async () => undefined),
    emitSnapshot: (snap: AttentionSnapshot) => {
      for (const h of [...snapshotHandlers]) h(snap);
    },
    emitNavigate: (target: NavigationTarget) => {
      for (const h of [...navigateHandlers]) h(target);
    },
  };
});

vi.mock("./tauri", () => ({
  isTauriRuntime: () => true,
  getAttentionSnapshot: bridge.getAttentionSnapshot,
  onAttentionSnapshotUpdated: bridge.onAttentionSnapshotUpdated,
  onAttentionNavigate: bridge.onAttentionNavigate,
  markAttentionNavigationReady: bridge.markAttentionNavigationReady,
  dispatchAttentionAction: bridge.dispatchAttentionAction,
}));

function makeSnapshot(revision: number, includeMailItem = false): AttentionSnapshot {
  const sessionItem = {
    key: { type: "session" as const, hostId: "local", backendSessionId: "bk-ws2" },
    kind: "approval" as const,
    shelf: "stage" as const,
    status: { type: "active" as const },
    title: "Claude needs input",
    body: "ws-2",
    episodeId: `ep-${revision}`,
    workspaceLabel: "ws-2",
    worktreeLabel: "feat-notify",
    agentLabel: "Claude",
    target: {
      type: "session" as const,
      hostId: "local",
      backendSessionId: "bk-ws2",
      workspaceHint: "ws-2",
    },
    promptAction: null,
    createdAtMs: 1_000,
    updatedAtMs: 1_000 + revision,
    turnDurationMs: null,
    bannerShown: true,
    muted: false,
  };
  const mailItem = {
    key: { type: "mail" as const, accountId: "acc-1", emailId: "msg-1" },
    kind: "mail" as const,
    shelf: "center" as const,
    status: { type: "active" as const },
    title: "Alice",
    body: "Review ready",
    episodeId: null,
    workspaceLabel: null,
    worktreeLabel: null,
    agentLabel: null,
    target: { type: "mail" as const, accountId: "acc-1", emailId: "msg-1" },
    promptAction: null,
    createdAtMs: 1_000,
    updatedAtMs: 1_000 + revision,
    turnDurationMs: null,
    bannerShown: true,
    muted: false,
  };
  const items = includeMailItem ? [sessionItem, mailItem] : [sessionItem];
  return {
    revision,
    items,
    stage: [sessionItem],
    center: includeMailItem ? [mailItem] : [],
    counts: {
      dockBadge: 1,
      trayCount: 1,
      inboxStage: 1,
      inboxCenter: includeMailItem ? 1 : 0,
      supervisorNeedsYou: 1,
      worktreesBadge: 1,
      mailBadge: includeMailItem ? 1 : 0,
    },
    chattyPrompt: null,
    mutedSessions: [],
  };
}

function WindowView({
  label,
  initialMode = "worktrees",
  onNavigateSession,
}: {
  label: string;
  initialMode?: ActivityMode;
  onNavigateSession?: (target: Extract<NavigationTarget, { type: "session" }>) => void;
}) {
  const snapshot = useAttentionStore();
  const counts = useAttentionCounts();
  const [mode, setMode] = useState<ActivityMode>(initialMode);
  const [focusedSession, setFocusedSession] = useState<string>("none");

  useAttentionNavigation({
    onSelectActivityMode: setMode,
    onNavigateSession: (target) => {
      setFocusedSession(`${target.workspaceHint ?? ""}:${target.backendSessionId}`);
      onNavigateSession?.(target);
    },
  });

  return (
    <div data-testid={`window-${label}`}>
      <span data-testid={`${label}-revision`}>{snapshot.revision}</span>
      <span data-testid={`${label}-badge`}>{counts.dockBadge}</span>
      <span data-testid={`${label}-stage`}>{counts.inboxStage}</span>
      <span data-testid={`${label}-center`}>{counts.inboxCenter}</span>
      <span data-testid={`${label}-mode`}>{mode}</span>
      <span data-testid={`${label}-focused`}>{focusedSession}</span>
    </div>
  );
}

describe("attentionStore & attentionNavigation seam", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    bridge.resetCounts();
    resetAttentionStoreForTests();
    bridge.getAttentionSnapshot.mockResolvedValue(EMPTY_ATTENTION_SNAPSHOT);
  });

  afterEach(() => {
    cleanup();
    resetAttentionStoreForTests();
  });

  it("StrictMode double-mount and unmount leave zero leaked listeners", async () => {
    const { unmount } = render(
      <StrictMode>
        <WindowView label="strict" />
      </StrictMode>,
    );

    await waitFor(() => {
      expect(bridge.markAttentionNavigationReady).toHaveBeenCalled();
      expect(bridge.snapshotHandlers.size).toBe(1);
      expect(bridge.navigateHandlers.size).toBe(1);
    });

    // StrictMode's simulated unmount cleaned up the first mount's registrations.
    expect(bridge.getUnlistenSnapshotCount()).toBe(1);
    expect(bridge.getUnlistenNavigateCount()).toBe(1);

    unmount();

    expect(bridge.snapshotHandlers.size).toBe(0);
    expect(bridge.navigateHandlers.size).toBe(0);
    expect(bridge.getUnlistenSnapshotCount()).toBe(2);
    expect(bridge.getUnlistenNavigateCount()).toBe(2);

    // Late events after unmount must not invoke any handlers or dispatch actions.
    act(() => {
      bridge.emitSnapshot(makeSnapshot(99));
      bridge.emitNavigate({
        type: "session",
        hostId: "local",
        backendSessionId: "bk-late",
        workspaceHint: "ws-2",
      });
    });
    expect(getAttentionSnapshot().revision).toBe(0);
    expect(bridge.dispatchAttentionAction).not.toHaveBeenCalled();
  });

  it("HMR stopAttentionStore disposes active subscription without leaks across reload", async () => {
    const calls: number[] = [];
    const unsubA = subscribeAttentionSnapshot(() => calls.push(getAttentionSnapshot().revision));
    await waitFor(() => expect(bridge.snapshotHandlers.size).toBe(1));

    // Simulate HMR `import.meta.hot.dispose` teardown.
    stopAttentionStore();
    expect(bridge.snapshotHandlers.size).toBe(0);
    expect(bridge.getUnlistenSnapshotCount()).toBe(1);

    // Stale event emitted while disposed is ignored.
    act(() => {
      bridge.emitSnapshot(makeSnapshot(10));
    });
    expect(getAttentionSnapshot().revision).toBe(0);
    expect(calls).toEqual([]);

    unsubA();

    // Fresh subscription after HMR re-mounts cleanly with a new generation.
    const unsubB = subscribeAttentionSnapshot(() => calls.push(getAttentionSnapshot().revision));
    await waitFor(() => expect(bridge.snapshotHandlers.size).toBe(1));
    act(() => {
      bridge.emitSnapshot(makeSnapshot(11));
    });
    expect(getAttentionSnapshot().revision).toBe(11);
    expect(calls).toEqual([11]);
    unsubB();
    expect(bridge.snapshotHandlers.size).toBe(0);
  });

  it("delivers identical attention_snapshot_updated state across multiple windows and rejects stale revisions", async () => {
    render(
      <>
        <WindowView label="main" />
        <WindowView label="ws2" />
      </>,
    );

    await waitFor(() => expect(bridge.snapshotHandlers.size).toBe(1));

    const snap5 = makeSnapshot(5, true);
    act(() => {
      bridge.emitSnapshot(snap5);
    });

    expect(screen.getByTestId("main-revision").textContent).toBe("5");
    expect(screen.getByTestId("ws2-revision").textContent).toBe("5");
    expect(screen.getByTestId("main-badge").textContent).toBe("1");
    expect(screen.getByTestId("ws2-badge").textContent).toBe("1");
    expect(screen.getByTestId("main-stage").textContent).toBe("1");
    expect(screen.getByTestId("ws2-stage").textContent).toBe("1");
    expect(screen.getByTestId("main-center").textContent).toBe("1");
    expect(screen.getByTestId("ws2-center").textContent).toBe("1");

    // Out-of-order stale revision 4 must be ignored by all windows.
    act(() => {
      bridge.emitSnapshot(makeSnapshot(4, false));
    });
    expect(screen.getByTestId("main-revision").textContent).toBe("5");
    expect(screen.getByTestId("ws2-revision").textContent).toBe("5");

    // Cleared revision 6 updates both windows identically.
    act(() => {
      bridge.emitSnapshot({ ...EMPTY_ATTENTION_SNAPSHOT, revision: 6 });
    });
    expect(screen.getByTestId("main-badge").textContent).toBe("0");
    expect(screen.getByTestId("ws2-badge").textContent).toBe("0");
  });

  it("attention_navigate switches mode from mail to worktrees, focuses pane, and dispatches ack", async () => {
    const onNavigateSession = vi.fn();
    render(
      <WindowView
        label="ws2"
        initialMode="mail"
        onNavigateSession={onNavigateSession}
      />,
    );

    await waitFor(() => {
      expect(bridge.navigateHandlers.size).toBe(1);
      expect(bridge.markAttentionNavigationReady).toHaveBeenCalledTimes(1);
    });

    expect(screen.getByTestId("ws2-mode").textContent).toBe("mail");

    const target: NavigationTarget = {
      type: "session",
      hostId: "local",
      backendSessionId: "bk-ws2",
      workspaceHint: "ws-2",
    };

    act(() => {
      bridge.emitNavigate(target);
    });

    expect(screen.getByTestId("ws2-mode").textContent).toBe("worktrees");
    expect(screen.getByTestId("ws2-focused").textContent).toBe("ws-2:bk-ws2");
    expect(onNavigateSession).toHaveBeenCalledWith(target);
    expect(bridge.dispatchAttentionAction).toHaveBeenCalledWith({
      type: "acknowledge",
      key: {
        type: "session",
        hostId: "local",
        backendSessionId: "bk-ws2",
      },
    });
  });
});
