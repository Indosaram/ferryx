import { afterEach, describe, expect, it } from "vitest";
import {
  partitionAttentionShelves,
  selectUnifiedAttentionCounts,
  selectUnifiedInboxItems,
  type UnifiedInboxItem,
} from "./attentionProjection";
import { panelSnapshotFixture } from "./supervisorPanel/fixtures";
import { emptyPanelSnapshot } from "./supervisorPanel/emptySnapshot";
import { recordOptimisticAck, resetSessionStatusStoreForTests } from "./sessionStatusStore";

afterEach(resetSessionStatusStoreForTests);

describe("unified attention projection", () => {
  it("merges an escalation into its waiting session, never including working sessions", () => {
    const items = selectUnifiedInboxItems({ snapshot: panelSnapshotFixture });
    expect(items).toHaveLength(2);
    expect(items.every((item) => item.decision !== null)).toBe(true);
    expect(selectUnifiedAttentionCounts(items)).toEqual({ inboxCount: 2, worktreesBadge: 2, dockBadge: 2, supervisorDecisionCount: 2, supervisorNeedsYouCount: 2 });
  });

  it("retains prompt dismissal watermarks across repeated frames but admits a new prompt", () => {
    const decision = panelSnapshotFixture.decisions[0]!;
    // A decision counts only while its session is in the fleet.
    const sessions = panelSnapshotFixture.sessions.filter((session) => session.sessionRef === decision.sessionRef);
    const snapshot = { ...panelSnapshotFixture, sessions, decisions: [decision] };
    const first = selectUnifiedInboxItems({ snapshot })[0]!;
    recordOptimisticAck(first.sessionRef!, first.episodeId, first.promptId);
    expect(selectUnifiedInboxItems({ snapshot })).toEqual([]);
    expect(selectUnifiedInboxItems({ snapshot: { ...snapshot, decisions: [{ ...snapshot.decisions[0]!, prompt: { ...snapshot.decisions[0]!.prompt, promptId: "next" } }] } })).toHaveLength(1);
  });

  it("uses canonical host identity across parked panes and fleet, and rejects seen and expired demand", () => {
    const waiting = panelSnapshotFixture.sessions[0]!;
    const snapshot = { ...emptyPanelSnapshot(), sessions: [waiting,
      { ...waiting, sessionRef: "local:expired", hostId: "local", leaseExpiresAtMs: 1 },
      { ...waiting, sessionRef: "mac:seen", state: "idle" as const, pendingPrompt: null,
        completedAtMs: 2, lastSeenAtMs: 3 },
    ] };
    const items = selectUnifiedInboxItems({ snapshot, nowMs: 100, workspaces: [{
      workspaceId: "parked", hostId: "mac", locationLabel: "Parked / branch",
      sessions: [{ sessionId: "pane", backendSessionId: "relay", tabId: "tab" }],
      activityBySessionId: { pane: { state: "waiting", title: "Local", isAgent: true } },
    }] });
    expect(items).toHaveLength(1);
    expect(items[0]).toMatchObject({ key: "mac:relay", workspaceId: "parked", sessionId: "pane", tabId: "tab" });
  });

  it("lists an SSH project's pane once, under the SSH host's name, beside the daemon's own row", () => {
    const waiting = panelSnapshotFixture.sessions[0]!;
    const snapshot = { ...emptyPanelSnapshot(), sessions: [
      { ...waiting, sessionRef: "local:ssh-pane", hostId: "local", hostLabel: "This computer" },
    ] };
    const items = selectUnifiedInboxItems({ snapshot, nowMs: 100, workspaces: [{
      workspaceId: "ssh:build:project", hostId: "local", hostLabel: "build", locationLabel: "project (build)",
      sessions: [{ sessionId: "pane", sessionRef: "local:ssh-pane", backendSessionId: "ssh-pane", tabId: "tab" }],
      activityBySessionId: { pane: { state: "waiting", title: "project", isAgent: true } },
    }] });
    expect(items).toHaveLength(1);
    expect(items[0]).toMatchObject({ key: "local:ssh-pane", hostLabel: "build", locationLabel: "project (build)", tabId: "tab" });
  });

  it("keeps an unreachable paired host's demand out of the Inbox and badge until it is fresh again", () => {
    const waiting = { ...panelSnapshotFixture.sessions[0]!, hostId: "studio", sessionRef: "studio:relay" };
    const decision = { ...panelSnapshotFixture.decisions[0]!, sessionRef: "studio:relay" };
    const stale = { ...emptyPanelSnapshot(), sessions: [{ ...waiting, stale: true }], decisions: [decision] };
    expect(selectUnifiedInboxItems({ snapshot: stale })).toEqual([]);
    expect(selectUnifiedAttentionCounts(selectUnifiedInboxItems({ snapshot: stale })).dockBadge).toBe(0);
    const fresh = { ...stale, sessions: [waiting] };
    expect(selectUnifiedInboxItems({ snapshot: fresh })).toHaveLength(1);
    expect(selectUnifiedAttentionCounts(selectUnifiedInboxItems({ snapshot: fresh })).dockBadge).toBe(1);
  });

  it("keeps an unreachable paired host's demand out of a workspace pane's Inbox row", () => {
    const waiting = { ...panelSnapshotFixture.sessions[0]!, hostId: "studio", sessionRef: "studio:relay",
      attention: { axes: { demand: "approval" as const, activity: "stopped" as const, completion: "none" as const,
        read: "unread" as const, ownership: "owner" as const }, group: "needsYou" as const } };
    const workspaces = [{ workspaceId: "daemon:studio", hostId: "studio", locationLabel: "Studio / main",
      sessions: [{ sessionId: "pane", backendSessionId: "relay", tabId: "tab" }], activityBySessionId: {} }];
    const snapshot = { ...emptyPanelSnapshot(), sessions: [{ ...waiting, stale: true }] };
    expect(selectUnifiedInboxItems({ snapshot, workspaces })).toEqual([]);
    const items = selectUnifiedInboxItems({ snapshot: { ...snapshot, sessions: [waiting] }, workspaces });
    expect(items).toHaveLength(1);
    expect(items[0]).toMatchObject({ key: "studio:relay", workspaceId: "daemon:studio", sessionId: "pane" });
  });

  it("includes local and parked attention with supervisor off, sorting urgency then return time then key", () => {
    const snapshot = emptyPanelSnapshot();
    const workspace = {
      workspaceId: "project", locationLabel: "Project / branch",
      sessions: [{ sessionId: "waiting" }, { sessionId: "failed" }, { sessionId: "done" }, { sessionId: "working" }],
      activityBySessionId: {
        waiting: { state: "waiting" as const, title: "Question", isAgent: true, episodeAtMs: 10 },
        failed: { state: "done" as const, title: "Failed", isAgent: true, failed: true, completedAtMs: 20 },
        done: { state: "done" as const, title: "Done", isAgent: true, completedAtMs: 100 },
        working: { state: "working" as const, title: "Working", isAgent: true },
      },
      tabs: [{ id: "bell", unread: true, bellEpisodeId: "ring-1", bellAtMs: 200 }],
    };
    const items = selectUnifiedInboxItems({ snapshot, workspaces: [workspace] });
    expect(items.map((item) => item.kind)).toEqual(["failed", "question", "bell", "completed"]);
    expect(selectUnifiedInboxItems({ snapshot, workspaces: [workspace], peerWindowItems: items })).toEqual(items);
    const tied = items.map((item) => ({ ...item, returnAtMs: 0 }));
    expect(selectUnifiedInboxItems({ snapshot, peerWindowItems: tied }).map((item) => item.key)).toEqual(["project:failed", "project:waiting", "project:bell", "project:done"]);
  });

  it("partitions attention items into Stage (urgent active) and Center (finished, snoozed, muted/chatty)", () => {
    const baseItem = (overrides: Partial<UnifiedInboxItem> & Pick<UnifiedInboxItem, "key">): UnifiedInboxItem => ({
      kind: "approval",
      sessionRef: null,
      backendSessionId: null,
      workspaceId: "ws",
      sessionId: overrides.key,
      tabId: null,
      worktreePath: null,
      title: overrides.key,
      locationLabel: "repo / main",
      hostLabel: null,
      reason: null,
      returnAtMs: 1_000,
      episodeId: `ep-${overrides.key}`,
      promptId: null,
      decision: null,
      ...overrides,
    });

    const items: UnifiedInboxItem[] = [
      baseItem({ key: "tool-1", promptAction: { type: "toolApproval", toolName: "bash", summary: "run tests" } }),
      baseItem({ key: "tool-2", kind: "failed" }),
      baseItem({ key: "snoozed-1", triageState: "snoozed", promptAction: { type: "permissionOverlay", scope: "fs:write" } }),
      baseItem({ key: "finished-1", kind: "completed" }),
      baseItem({ key: "chatty-1", chatty: true }),
      baseItem({ key: "muted-1", sessionId: "s-muted" }),
      baseItem({ key: "expired-snooze", snoozeUntilMs: 500 }),
    ];

    const shelves = partitionAttentionShelves(items, {
      nowMs: 1_000,
      mutedSessionIds: new Set(["s-muted"]),
    });

    expect(shelves.stage.map((i) => i.key)).toEqual(["tool-1", "tool-2", "expired-snooze"]);
    expect(shelves.center.map((i) => i.key)).toEqual(["snoozed-1", "finished-1", "chatty-1", "muted-1"]);
  });
});
