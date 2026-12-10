import { afterEach, describe, expect, it, vi } from "vitest";
import { resolveActivityIndicator, summarizeActivities, type TerminalActivity } from "./activity";
import {
  attentionBySessionIdOf,
  backendSessionIdOf,
  groupOf,
  withAttention,
  type Attention,
  type AttentionGroup,
  type SessionAttention,
} from "./attentionGroup";
import {
  selectUnifiedAttentionCounts,
  selectUnifiedInboxItems,
  type UnifiedInboxItem,
  type UnifiedWorkspaceAttention,
} from "./attentionProjection";
import {
  publishWindowAttentionItems,
  readPeerWindowAttentionItems,
  removeWindowAttentionItems,
  resetNotificationLeaderForTests,
  WINDOW_ATTENTION_STALE_MS,
} from "./notificationLeader";
import {
  applySessionStatusEvent,
  configureSessionStatusStoreSourceForTests,
  getSessionStatusSnapshot,
  isEpisodeOptimisticallyAcked,
  recordOptimisticAck,
  resetSessionStatusStoreForTests,
  startSessionStatusStore,
} from "./sessionStatusStore";
import type { Escalation, FleetSession, PanelSnapshot, PendingPrompt } from "./supervisorPanel/contract";
import { emptyPanelSnapshot } from "./supervisorPanel/emptySnapshot";
import { selectSessionActivity, selectWorktreeActivitySummaries, type WorkspaceState } from "../state/workspaceStore";

const NOW = Date.UTC(2026, 11, 3, 12, 0, 0);

function makeAttention(
  group: AttentionGroup,
  overrides: Partial<Attention["axes"]> = {},
): Attention {
  const defaultAxes: Attention["axes"] = {
    demand: group === "needsYou" ? "approval" : "none",
    activity: group === "working" ? "working" : "stopped",
    completion: group === "unread" ? "reported" : "none",
    read: group === "seen" ? "read" : "unread",
    ownership: "owner",
  };
  return {
    group,
    axes: { ...defaultAxes, ...overrides },
  };
}

function makePrompt(promptId: string, kind: PendingPrompt["kind"] = "approval"): PendingPrompt {
  return {
    promptId,
    kind,
    question: `Action required for ${promptId}?`,
    command: kind === "approval" ? "bun test" : null,
    options: ["Allow", "Deny"],
    screenRevision: `rev-${promptId}`,
  };
}

function makeFleetSession(
  sessionRef: string,
  overrides: Partial<FleetSession> = {},
): FleetSession {
  const sep = sessionRef.lastIndexOf(":");
  const hostId = overrides.hostId ?? (sep >= 0 ? sessionRef.slice(0, sep) : "local");
  const backendId = backendSessionIdOf(sessionRef);
  return {
    sessionRef,
    hostId,
    hostLabel: overrides.hostLabel ?? hostId,
    title: overrides.title ?? `Session ${backendId}`,
    cwd: overrides.cwd ?? `/work/${backendId}`,
    agent: "claude",
    state: "idle",
    stateSource: "provider",
    stateSinceMs: NOW - 60_000,
    screenChangedAtMs: NOW - 30_000,
    pendingPrompt: null,
    lastAssistantLine: "Ready.",
    updatedAtMs: NOW,
    stale: false,
    ...overrides,
  };
}

function makeEscalation(
  sessionRef: string,
  promptId: string,
  kind: PendingPrompt["kind"] = "approval",
  createdAtMs = NOW - 15_000,
): Escalation {
  return {
    sessionRef,
    prompt: makePrompt(promptId, kind),
    recommendedIndex: 0,
    reason: `Supervisor recommends allowing ${promptId}`,
    createdAtMs,
  };
}

function hasValidJumpTarget(item: UnifiedInboxItem): boolean {
  return Boolean(item.sessionRef)
    || Boolean(item.workspaceId && item.sessionId)
    || Boolean(item.workspaceId && item.tabId);
}

type PeerWindowSpec = {
  readonly windowId: string;
  readonly updatedAtMs: number;
  readonly snapshot: PanelSnapshot;
  readonly workspaces: readonly UnifiedWorkspaceAttention[];
};

type MatrixScenario = {
  readonly name: string;
  readonly nowMs: number;
  readonly snapshot: PanelSnapshot;
  readonly workspaces: readonly UnifiedWorkspaceAttention[];
  readonly peerWindows?: readonly PeerWindowSpec[];
  readonly expectedKeys: readonly string[];
};

function projectAppGlobalAttention(scenario: Omit<MatrixScenario, "expectedKeys">) {
  const { nowMs, snapshot, workspaces, peerWindows = [] } = scenario;
  for (const peer of peerWindows) {
    const peerLocalItems = selectUnifiedInboxItems({
      snapshot: peer.snapshot,
      workspaces: peer.workspaces,
      nowMs: peer.updatedAtMs,
    });
    publishWindowAttentionItems(peerLocalItems, {
      windowId: peer.windowId,
      nowMs: peer.updatedAtMs,
    });
  }
  const localItems = selectUnifiedInboxItems({ snapshot, workspaces, nowMs });
  publishWindowAttentionItems(localItems, { windowId: "main", nowMs });
  const peerWindowItems = readPeerWindowAttentionItems({ selfWindowId: "main", nowMs });
  const appGlobalItems = selectUnifiedInboxItems({
    snapshot,
    workspaces,
    peerWindowItems,
    nowMs,
  });
  const counts = selectUnifiedAttentionCounts(appGlobalItems);
  return { appGlobalItems, counts };
}

afterEach(() => {
  localStorage.clear();
  resetSessionStatusStoreForTests();
  resetNotificationLeaderForTests();
});

describe("UI single-source attention projection architectural invariants", () => {
  it("Invariant 1: dockBadge === inboxCount === worktreesBadge === appGlobalItems.length across all session topologies", () => {
    const pairedHost = "https://relay.ferryx.dev/host/mac-studio";
    const pairedRef = `${pairedHost}:pty-paired-1`;
    const sshHost = "ssh:prod-box";
    const sshRef = `${sshHost}:pty-ssh-1`;

    const scenarios: MatrixScenario[] = [
      {
        name: "empty baseline",
        nowMs: NOW,
        snapshot: emptyPanelSnapshot(),
        workspaces: [],
        expectedKeys: [],
      },
      {
        name: "local sessions across waiting, failed, completed, working, and seen",
        nowMs: NOW,
        snapshot: emptyPanelSnapshot(),
        workspaces: [{
          workspaceId: "ws-local",
          hostId: "local",
          locationLabel: "ferryx / main",
          sessions: [
            { sessionId: "s-wait", sessionRef: "local:s-wait", backendSessionId: "s-wait", tabId: "t-wait", title: "Local wait" },
            { sessionId: "s-fail", sessionRef: "local:s-fail", backendSessionId: "s-fail", tabId: "t-fail", title: "Local fail" },
            { sessionId: "s-done", sessionRef: "local:s-done", backendSessionId: "s-done", tabId: "t-done", title: "Local done" },
            { sessionId: "s-work", sessionRef: "local:s-work", backendSessionId: "s-work", tabId: "t-work", title: "Local working" },
            { sessionId: "s-seen", sessionRef: "local:s-seen", backendSessionId: "s-seen", tabId: "t-seen", title: "Local seen" },
          ],
          activityBySessionId: {
            "s-wait": { state: "waiting", title: "Wait", isAgent: true, episodeAtMs: NOW - 1_000 },
            "s-fail": { state: "done", title: "Fail", isAgent: true, failed: true, completedAtMs: NOW - 2_000 },
            "s-done": { state: "done", title: "Done", isAgent: true, completedAtMs: NOW - 3_000 },
            "s-work": { state: "working", title: "Working", isAgent: true },
            "s-seen": { state: "done", title: "Seen", isAgent: true, seen: true, completedAtMs: NOW - 4_000, lastSeenAtMs: NOW - 3_500 },
          },
        }],
        expectedKeys: ["local:s-wait", "local:s-fail", "local:s-done"],
      },
      {
        name: "SSH workspace and daemon fleet merged cleanly plus SSH failed",
        nowMs: NOW,
        snapshot: {
          ...emptyPanelSnapshot(),
          setupRequired: false,
          sessions: [
            makeFleetSession(sshRef, {
              hostId: sshHost,
              hostLabel: "prod-box",
              workspaceId: "ws-ssh",
              state: "blocked",
              pendingPrompt: makePrompt("p-ssh", "question"),
              attention: makeAttention("needsYou", { demand: "question" }),
            }),
            makeFleetSession(`${sshHost}:pty-ssh-fail`, {
              hostId: sshHost,
              hostLabel: "prod-box",
              workspaceId: "ws-ssh",
              state: "idle",
              health: { type: "failed", reason: "SSH transport dropped" },
              outcome: "error",
              attention: makeAttention("needsYou", { demand: "error" }),
            }),
          ],
        },
        workspaces: [{
          workspaceId: "ws-ssh",
          hostId: sshHost,
          hostLabel: "prod-box",
          locationLabel: "remote / main",
          sessions: [{
            sessionId: "pane-ssh",
            backendSessionId: "pty-ssh-1",
            tabId: "tab-ssh",
            title: "SSH Pane",
          }],
          activityBySessionId: {
            "pane-ssh": { state: "waiting", title: "SSH Pane", isAgent: true, episodeAtMs: NOW - 500 },
          },
        }],
        expectedKeys: [sshRef, `${sshHost}:pty-ssh-fail`],
      },
      {
        name: "paired daemon host URL sessionRef preserves canonical identity across workspace and fleet",
        nowMs: NOW,
        snapshot: {
          ...emptyPanelSnapshot(),
          setupRequired: false,
          decisions: [makeEscalation(pairedRef, "p-paired", "approval")],
          sessions: [
            makeFleetSession(pairedRef, {
              hostId: pairedHost,
              hostLabel: "Mac Studio",
              workspaceId: "ws-paired",
              state: "blocked",
              pendingPrompt: makePrompt("p-paired", "approval"),
              attention: makeAttention("needsYou", { demand: "approval" }),
            }),
          ],
        },
        workspaces: [{
          workspaceId: "ws-paired",
          hostId: pairedHost,
          hostLabel: "Mac Studio",
          locationLabel: "studio / feat",
          sessions: [{
            sessionId: "pane-paired",
            backendSessionId: "pty-paired-1",
            tabId: "tab-paired",
            title: "Paired Pane",
          }],
          activityBySessionId: {
            "pane-paired": { state: "waiting", title: "Paired Pane", isAgent: true },
          },
        }],
        expectedKeys: [pairedRef],
      },
      {
        name: "unopened daemon sessions and Supervisor escalations",
        nowMs: NOW,
        snapshot: {
          ...emptyPanelSnapshot(),
          setupRequired: false,
          decisions: [makeEscalation("local:unopened-esc", "p-unopened", "approval")],
          sessions: [
            makeFleetSession("local:unopened-esc", {
              hostId: "local",
              workspaceId: "ws-unopened",
              state: "blocked",
              pendingPrompt: makePrompt("p-unopened", "approval"),
              attention: makeAttention("needsYou", { demand: "approval" }),
            }),
            makeFleetSession("local:unopened-done", {
              hostId: "local",
              workspaceId: "ws-unopened",
              state: "idle",
              episodeId: "ep-unopened-done",
              completedAtMs: NOW - 1_500,
              lastSeenAtMs: null,
              attention: makeAttention("unread"),
            }),
          ],
        },
        workspaces: [],
        expectedKeys: ["local:unopened-esc", "local:unopened-done"],
      },
      {
        name: "split-pane tab keeps attention panes and excludes sibling working pane",
        nowMs: NOW,
        snapshot: emptyPanelSnapshot(),
        workspaces: [{
          workspaceId: "ws-split",
          hostId: "local",
          locationLabel: "split / main",
          sessions: [
            { sessionId: "pane-working", sessionRef: "local:pane-working", backendSessionId: "pane-working", tabId: "tab-split", title: "Split Working" },
            { sessionId: "pane-waiting", sessionRef: "local:pane-waiting", backendSessionId: "pane-waiting", tabId: "tab-split", title: "Split Waiting" },
            { sessionId: "pane-done", sessionRef: "local:pane-done", backendSessionId: "pane-done", tabId: "tab-split", title: "Split Done" },
          ],
          activityBySessionId: {
            "pane-working": { state: "working", title: "Build", isAgent: true },
            "pane-waiting": { state: "waiting", title: "Approve", isAgent: true, episodeAtMs: NOW - 500 },
            "pane-done": { state: "done", title: "Finished", isAgent: true, completedAtMs: NOW - 800 },
          },
        }],
        expectedKeys: ["local:pane-waiting", "local:pane-done"],
      },
      {
        name: "bell-only tab counts unless its session is actively working",
        nowMs: NOW,
        snapshot: emptyPanelSnapshot(),
        workspaces: [{
          workspaceId: "ws-bell",
          hostId: "local",
          locationLabel: "bell / main",
          sessions: [
            { sessionId: "s-idle", tabId: "tab-bell-only", title: "Bell Tab" },
            { sessionId: "s-working", tabId: "tab-bell-working", title: "Working Tab" },
          ],
          activityBySessionId: {
            "s-working": { state: "working", title: "Running", isAgent: true },
          },
          tabs: [
            { id: "tab-bell-only", sessionId: "s-idle", title: "Bell Tab", unread: true, bellEpisodeId: "bell-1", bellAtMs: NOW - 400 },
            { id: "tab-bell-working", sessionId: "s-working", title: "Working Tab", unread: true, bellEpisodeId: "bell-2", bellAtMs: NOW - 200 },
          ],
        }],
        expectedKeys: ["ws-bell:s-idle"],
      },
      {
        name: "stale-lease evicts working/needsYou and decisions while preserving unread completion",
        nowMs: NOW,
        snapshot: {
          ...emptyPanelSnapshot(),
          setupRequired: false,
          decisions: [makeEscalation("local:stale-wait", "p-stale", "approval")],
          sessions: [
            makeFleetSession("local:stale-wait", {
              hostId: "local",
              state: "blocked",
              leaseExpiresAtMs: NOW - 1,
              pendingPrompt: makePrompt("p-stale", "approval"),
              attention: makeAttention("needsYou", { demand: "approval" }),
            }),
            makeFleetSession("local:stale-work", {
              hostId: "local",
              state: "working",
              leaseExpiresAtMs: NOW - 1,
              attention: makeAttention("working"),
            }),
            makeFleetSession("local:stale-unread", {
              hostId: "local",
              state: "idle",
              leaseExpiresAtMs: NOW - 1,
              episodeId: "ep-stale-unread",
              completedAtMs: NOW - 5_000,
              attention: makeAttention("unread"),
            }),
          ],
        },
        workspaces: [],
        expectedKeys: ["local:stale-unread"],
      },
      {
        name: "multi-window overlap union and dead-window eviction",
        nowMs: NOW,
        snapshot: emptyPanelSnapshot(),
        workspaces: [{
          workspaceId: "ws-main",
          hostId: "local",
          locationLabel: "main / wt",
          sessions: [
            { sessionId: "m1", sessionRef: "local:shared", backendSessionId: "shared", tabId: "t1", title: "Shared" },
            { sessionId: "m2", sessionRef: "local:main-only", backendSessionId: "main-only", tabId: "t2", title: "Main only" },
          ],
          activityBySessionId: {
            m1: { state: "waiting", title: "Shared", isAgent: true, episodeAtMs: NOW - 100 },
            m2: { state: "done", title: "Main only", isAgent: true, completedAtMs: NOW - 200 },
          },
        }],
        peerWindows: [
          {
            windowId: "ws-2",
            updatedAtMs: NOW - 2_000,
            snapshot: emptyPanelSnapshot(),
            workspaces: [{
              workspaceId: "ws-peer-2",
              hostId: "local",
              locationLabel: "peer2 / wt",
              sessions: [
                { sessionId: "p1", sessionRef: "local:shared", backendSessionId: "shared", tabId: "tp1", title: "Shared" },
                { sessionId: "p2", sessionRef: "local:peer-distinct", backendSessionId: "peer-distinct", tabId: "tp2", title: "Peer distinct" },
              ],
              activityBySessionId: {
                p1: { state: "waiting", title: "Shared", isAgent: true, episodeAtMs: NOW - 100 },
                p2: { state: "waiting", title: "Peer distinct", isAgent: true, episodeAtMs: NOW - 300 },
              },
            }],
          },
          {
            windowId: "ws-3",
            updatedAtMs: NOW - 1_000,
            snapshot: emptyPanelSnapshot(),
            workspaces: [{
              workspaceId: "ws-peer-3",
              hostId: "local",
              locationLabel: "peer3 / wt",
              sessions: [
                { sessionId: "p2b", sessionRef: "local:peer-distinct", backendSessionId: "peer-distinct", tabId: "tp2b", title: "Peer distinct" },
                { sessionId: "p3", sessionRef: "local:peer-three", backendSessionId: "peer-three", tabId: "tp3", title: "Peer three" },
              ],
              activityBySessionId: {
                p2b: { state: "waiting", title: "Peer distinct", isAgent: true, episodeAtMs: NOW - 300 },
                p3: { state: "done", title: "Peer three", isAgent: true, completedAtMs: NOW - 400 },
              },
            }],
          },
          {
            windowId: "ws-dead",
            updatedAtMs: NOW - WINDOW_ATTENTION_STALE_MS - 1,
            snapshot: emptyPanelSnapshot(),
            workspaces: [{
              workspaceId: "ws-dead-proj",
              hostId: "local",
              locationLabel: "dead / wt",
              sessions: [
                { sessionId: "d1", sessionRef: "local:dead-window-item", backendSessionId: "dead-window-item", tabId: "td1", title: "Dead window" },
              ],
              activityBySessionId: {
                d1: { state: "waiting", title: "Dead window", isAgent: true },
              },
            }],
          },
        ],
        expectedKeys: ["local:shared", "local:main-only", "local:peer-distinct", "local:peer-three"],
      },
    ];

    for (const scenario of scenarios) {
      localStorage.clear();
      resetSessionStatusStoreForTests();
      resetNotificationLeaderForTests();

      const { appGlobalItems, counts } = projectAppGlobalAttention(scenario);

      expect(counts.dockBadge, scenario.name).toBe(counts.inboxCount);
      expect(counts.inboxCount, scenario.name).toBe(counts.worktreesBadge);
      expect(counts.worktreesBadge, scenario.name).toBe(appGlobalItems.length);
      expect(new Set(appGlobalItems.map((item) => item.key)).size, scenario.name).toBe(appGlobalItems.length);
      expect(appGlobalItems.map((item) => item.key).sort(), scenario.name).toEqual([...scenario.expectedKeys].sort());
      for (const item of appGlobalItems) {
        expect(hasValidJumpTarget(item), `${scenario.name}: ${item.key}`).toBe(true);
      }
    }
  });

  it("Invariant 1b: combined cross-topology matrix + dead-window explicit close + closed-session removal", async () => {
    const pairedHost = "https://relay.ferryx.dev/host/studio";
    const snapshot: PanelSnapshot = {
      ...emptyPanelSnapshot(),
      setupRequired: false,
      decisions: [
        makeEscalation("local:esc-1", "p-esc-1", "approval"),
        makeEscalation("local:stale-esc", "p-stale-esc", "question"),
      ],
      sessions: [
        makeFleetSession("local:esc-1", {
          hostId: "local",
          state: "blocked",
          pendingPrompt: makePrompt("p-esc-1", "approval"),
          attention: makeAttention("needsYou", { demand: "approval" }),
        }),
        makeFleetSession("local:unopened-failed", {
          hostId: "local",
          state: "idle",
          health: { type: "failed", reason: "crash" },
          attention: makeAttention("needsYou", { demand: "error" }),
        }),
        makeFleetSession("local:working-heartbeat", {
          hostId: "local",
          state: "working",
          leaseExpiresAtMs: NOW + 60_000,
          attention: makeAttention("working"),
        }),
        makeFleetSession("local:stale-esc", {
          hostId: "local",
          state: "blocked",
          leaseExpiresAtMs: NOW - 5,
          pendingPrompt: makePrompt("p-stale-esc", "question"),
          attention: makeAttention("needsYou", { demand: "question" }),
        }),
        makeFleetSession(`${pairedHost}:pty-p1`, {
          hostId: pairedHost,
          hostLabel: "Studio",
          state: "idle",
          episodeId: "ep-paired-1",
          completedAtMs: NOW - 900,
          attention: makeAttention("unread"),
        }),
      ],
    };
    const workspaces: UnifiedWorkspaceAttention[] = [
      {
        workspaceId: "ws-local",
        hostId: "local",
        locationLabel: "local / main",
        sessions: [
          { sessionId: "l-split-work", sessionRef: "local:working-heartbeat", backendSessionId: "working-heartbeat", tabId: "t-split" },
          { sessionId: "l-split-wait", sessionRef: "local:l-split-wait", backendSessionId: "l-split-wait", tabId: "t-split" },
          { sessionId: "l-bell", tabId: "t-bell" },
        ],
        activityBySessionId: {
          "l-split-work": { state: "working", title: "Active", isAgent: true, source: "screen" },
          "l-split-wait": { state: "waiting", title: "Blocked", isAgent: true, source: "screen", episodeAtMs: NOW - 100 },
        },
        tabs: [
          { id: "t-bell", sessionId: "l-bell", title: "Bell", unread: true, bellEpisodeId: "bell-1", bellAtMs: NOW - 300 },
        ],
      },
      {
        workspaceId: "ws-ssh",
        hostId: "ssh:build",
        hostLabel: "build",
        locationLabel: "ssh / feat",
        sessions: [
          { sessionId: "ssh-1", backendSessionId: "pty-ssh-done", tabId: "t-ssh", title: "SSH done" },
        ],
        activityBySessionId: {
          "ssh-1": { state: "done", title: "SSH done", isAgent: true, completedAtMs: NOW - 600 },
        },
      },
    ];

    const initial = projectAppGlobalAttention({
      name: "combined",
      nowMs: NOW,
      snapshot,
      workspaces,
      peerWindows: [{
        windowId: "ws-closing",
        updatedAtMs: NOW - 1_000,
        snapshot: emptyPanelSnapshot(),
        workspaces: [{
          workspaceId: "ws-peer-only",
          hostId: "local",
          sessions: [
            { sessionId: "p-dup", sessionRef: "local:esc-1", backendSessionId: "esc-1", tabId: "tp-dup" },
            { sessionId: "p-uniq", sessionRef: "local:peer-uniq", backendSessionId: "peer-uniq", tabId: "tp-uniq" },
          ],
          activityBySessionId: {
            "p-dup": { state: "waiting", title: "Dup", isAgent: true },
            "p-uniq": { state: "waiting", title: "Peer Uniq", isAgent: true },
          },
        }],
      }],
    });

    expect(initial.appGlobalItems.map((item) => item.key).sort()).toEqual([
      `${pairedHost}:pty-p1`,
      "local:esc-1",
      "local:l-split-wait",
      "local:peer-uniq",
      "local:unopened-failed",
      "ssh:build:pty-ssh-done",
      "ws-local:l-bell",
    ]);
    expect(initial.counts).toMatchObject({
      inboxCount: 7,
      worktreesBadge: 7,
      dockBadge: 7,
      supervisorDecisionCount: 1,
    });

    // Closing the peer window removes only its unique contribution (7 -> 6).
    removeWindowAttentionItems("ws-closing");
    const afterWindowClose = selectUnifiedInboxItems({
      snapshot,
      workspaces,
      peerWindowItems: readPeerWindowAttentionItems({ selfWindowId: "main", nowMs: NOW }),
      nowMs: NOW,
    });
    const countsAfterWindowClose = selectUnifiedAttentionCounts(afterWindowClose);
    expect(countsAfterWindowClose.dockBadge).toBe(6);
    expect(countsAfterWindowClose.inboxCount).toBe(6);
    expect(countsAfterWindowClose.worktreesBadge).toBe(6);

    // Closing a daemon session via panel.sessionRemoved drops both its session and its decision (6 -> 5).
    configureSessionStatusStoreSourceForTests({
      load: async () => snapshot,
      subscribe: async () => () => undefined,
      subscribeReachability: () => () => undefined,
    });
    await startSessionStatusStore();
    applySessionStatusEvent({ type: "panel.sessionRemoved", sessionRef: "local:esc-1" });
    const storeSnapshot = getSessionStatusSnapshot();
    const afterSessionClosed = selectUnifiedInboxItems({
      snapshot: storeSnapshot,
      workspaces,
      nowMs: NOW,
    });
    const countsAfterSessionClosed = selectUnifiedAttentionCounts(afterSessionClosed);
    expect(afterSessionClosed.some((item) => item.sessionRef === "local:esc-1")).toBe(false);
    expect(countsAfterSessionClosed.dockBadge).toBe(5);
    expect(countsAfterSessionClosed.inboxCount).toBe(5);
    expect(countsAfterSessionClosed.worktreesBadge).toBe(5);
    expect(afterSessionClosed).toHaveLength(5);
  });

  it("Invariant 2: working sessions NEVER increment any badge and NEVER enter Inbox", () => {
    const cases: Array<{ name: string; snapshot: PanelSnapshot; workspaces: UnifiedWorkspaceAttention[] }> = [
      {
        name: "local live screen working",
        snapshot: emptyPanelSnapshot(),
        workspaces: [{
          workspaceId: "w1",
          hostId: "local",
          sessions: [{ sessionId: "s1", sessionRef: "local:s1", backendSessionId: "s1", tabId: "t1" }],
          activityBySessionId: { s1: { state: "working", source: "screen", title: "Working", isAgent: true } },
        }],
      },
      {
        name: "local live title working with unread bell on same tab",
        snapshot: emptyPanelSnapshot(),
        workspaces: [{
          workspaceId: "w2",
          hostId: "local",
          sessions: [{ sessionId: "s1", sessionRef: "local:s1", backendSessionId: "s1", tabId: "t1" }],
          activityBySessionId: { s1: { state: "working", source: "title", title: "Working", isAgent: true } },
          tabs: [{ id: "t1", sessionId: "s1", title: "Bell", unread: true, bellEpisodeId: "ring-while-working", bellAtMs: NOW }],
        }],
      },
      {
        name: "split-pane with multiple working panes",
        snapshot: emptyPanelSnapshot(),
        workspaces: [{
          workspaceId: "w3",
          hostId: "local",
          sessions: [
            { sessionId: "p1", sessionRef: "local:p1", backendSessionId: "p1", tabId: "t1" },
            { sessionId: "p2", sessionRef: "local:p2", backendSessionId: "p2", tabId: "t1" },
          ],
          activityBySessionId: {
            p1: { state: "working", source: "screen", title: "Pane 1", isAgent: true },
            p2: { state: "working", source: "screen", title: "Pane 2", isAgent: true },
          },
        }],
      },
      {
        name: "daemon active heartbeat across local, SSH, paired, and unopened working sessions",
        snapshot: {
          ...emptyPanelSnapshot(),
          setupRequired: false,
          sessions: [
            makeFleetSession("local:w-hb", { hostId: "local", state: "working", leaseExpiresAtMs: NOW + 60_000, attention: makeAttention("working") }),
            makeFleetSession("ssh:prod:w-ssh", { hostId: "ssh:prod", state: "working", leaseExpiresAtMs: NOW + 60_000, attention: makeAttention("working") }),
            makeFleetSession("https://relay.ferryx.dev/host/mac:w-paired", { hostId: "https://relay.ferryx.dev/host/mac", state: "working", leaseExpiresAtMs: NOW + 60_000, attention: makeAttention("working") }),
          ],
        },
        workspaces: [],
      },
      {
        name: "daemon working session suppresses stale escalation for same session",
        snapshot: {
          ...emptyPanelSnapshot(),
          setupRequired: false,
          decisions: [makeEscalation("local:w-esc", "p-old", "approval")],
          sessions: [
            makeFleetSession("local:w-esc", {
              hostId: "local",
              state: "working",
              leaseExpiresAtMs: NOW + 60_000,
              attention: makeAttention("working"),
            }),
          ],
        },
        workspaces: [],
      },
    ];

    for (const c of cases) {
      const items = selectUnifiedInboxItems({ snapshot: c.snapshot, workspaces: c.workspaces, nowMs: NOW });
      const counts = selectUnifiedAttentionCounts(items);
      expect(items, c.name).toEqual([]);
      expect(counts, c.name).toEqual({
        inboxCount: 0,
        worktreesBadge: 0,
        dockBadge: 0,
        supervisorDecisionCount: 0,
        supervisorNeedsYouCount: 0,
      });
    }
  });

  it("Invariant 3: episode-bound optimistic acknowledgment removes items immediately and prevents resurrection from stale snapshots or same promptId", async () => {
    const decision = makeEscalation("local:esc-ack", "prompt-ack-1", "approval");
    const escalatedSession = makeFleetSession("local:esc-ack", {
      hostId: "local",
      state: "blocked",
      pendingPrompt: decision.prompt,
      episodeId: "ep-esc-1",
      attention: makeAttention("needsYou", { demand: "approval" }),
    });
    const completedSession = makeFleetSession("local:done-ack", {
      hostId: "local",
      state: "idle",
      episodeId: "done:100",
      completedAtMs: NOW - 500,
      lastSeenAtMs: null,
      attention: makeAttention("unread"),
    });
    const staleSnapshot: PanelSnapshot = {
      ...emptyPanelSnapshot(),
      setupRequired: false,
      decisions: [decision],
      sessions: [escalatedSession, completedSession],
    };

    let resolveLoad!: (value: PanelSnapshot) => void;
    configureSessionStatusStoreSourceForTests({
      load: vi.fn(() => new Promise<PanelSnapshot>((done) => { resolveLoad = done; })),
      subscribe: vi.fn(async () => () => undefined),
      subscribeReachability: vi.fn(() => () => undefined),
    });

    const started = startSessionStatusStore();
    await Promise.resolve();

    // Seed initial live items before the delayed snapshot resolves.
    applySessionStatusEvent({ type: "panel.session", session: escalatedSession });
    applySessionStatusEvent({ type: "panel.decision", sessionRef: escalatedSession.sessionRef, decision });
    applySessionStatusEvent({ type: "panel.session", session: completedSession });

    const beforeAck = selectUnifiedInboxItems({ snapshot: getSessionStatusSnapshot(), nowMs: NOW });
    expect(beforeAck).toHaveLength(2);
    for (const item of beforeAck) expect(hasValidJumpTarget(item)).toBe(true);

    // Acknowledge the escalated item by promptId and the completed item by episodeId.
    const escItem = beforeAck.find((item) => item.sessionRef === "local:esc-ack")!;
    const doneItem = beforeAck.find((item) => item.sessionRef === "local:done-ack")!;
    recordOptimisticAck(escItem.sessionRef!, escItem.episodeId, escItem.promptId);
    recordOptimisticAck(doneItem.sessionRef!, doneItem.episodeId, doneItem.promptId);

    expect(isEpisodeOptimisticallyAcked("local:esc-ack", undefined, "prompt-ack-1")).toBe(true);
    expect(isEpisodeOptimisticallyAcked("local:done-ack", "done:100", null)).toBe(true);

    // Vanishes immediately from store-derived and raw-snapshot projections alike.
    expect(selectUnifiedInboxItems({ snapshot: getSessionStatusSnapshot(), nowMs: NOW })).toEqual([]);
    expect(selectUnifiedInboxItems({ snapshot: staleSnapshot, nowMs: NOW })).toEqual([]);
    expect(selectUnifiedAttentionCounts([])).toEqual({
      inboxCount: 0,
      worktreesBadge: 0,
      dockBadge: 0,
      supervisorDecisionCount: 0,
        supervisorNeedsYouCount: 0,
    });

    // Stale in-flight snapshot resolves -> must NOT resurrect either acknowledged item.
    resolveLoad(staleSnapshot);
    await started;
    expect(selectUnifiedInboxItems({ snapshot: getSessionStatusSnapshot(), nowMs: NOW })).toEqual([]);

    // Repeated unresolved escalation with the SAME promptId -> must NOT resurrect.
    applySessionStatusEvent({
      type: "panel.decision",
      sessionRef: escalatedSession.sessionRef,
      decision: { ...decision, createdAtMs: NOW + 1_000 },
    });
    applySessionStatusEvent({
      type: "panel.session",
      session: { ...escalatedSession, updatedAtMs: NOW + 1_000 },
    });
    expect(selectUnifiedInboxItems({ snapshot: getSessionStatusSnapshot(), nowMs: NOW })).toEqual([]);

    // Genuinely new promptId and new completion episode -> DO enter Inbox with valid jump targets.
    const nextDecision = makeEscalation("local:esc-ack", "prompt-ack-2", "question", NOW + 2_000);
    applySessionStatusEvent({
      type: "panel.decision",
      sessionRef: escalatedSession.sessionRef,
      decision: nextDecision,
    });
    applySessionStatusEvent({
      type: "panel.session",
      session: {
        ...completedSession,
        episodeId: "done:200",
        completedAtMs: NOW + 2_000,
        updatedAtMs: NOW + 2_000,
      },
    });
    const afterNewEpisodes = selectUnifiedInboxItems({ snapshot: getSessionStatusSnapshot(), nowMs: NOW + 2_000 });
    expect(afterNewEpisodes).toHaveLength(2);
    for (const item of afterNewEpisodes) expect(hasValidJumpTarget(item)).toBe(true);

    // Local / bell-only item acknowledgment works identically without sessionRef.
    const bellWorkspace: UnifiedWorkspaceAttention = {
      workspaceId: "ws-bell-ack",
      locationLabel: "bell / main",
      sessions: [{ sessionId: "pane-bell", tabId: "tab-bell", title: "Bell" }],
      tabs: [{ id: "tab-bell", sessionId: "pane-bell", title: "Bell", unread: true, bellEpisodeId: "bell-ep-1", bellAtMs: NOW }],
    };
    const bellItems = selectUnifiedInboxItems({ snapshot: emptyPanelSnapshot(), workspaces: [bellWorkspace], nowMs: NOW });
    expect(bellItems).toHaveLength(1);
    expect(hasValidJumpTarget(bellItems[0]!)).toBe(true);
    recordOptimisticAck(bellItems[0]!.sessionRef ?? bellItems[0]!.key, bellItems[0]!.episodeId, bellItems[0]!.promptId);
    expect(selectUnifiedInboxItems({ snapshot: emptyPanelSnapshot(), workspaces: [bellWorkspace], nowMs: NOW })).toEqual([]);
  });

  it("Invariant 4: daemon Seen NEVER hides live local working (attentionGroup fusion + workspace selector + projection)", () => {
    const seenAttention: SessionAttention = {
      group: "seen",
      read: true,
      episodeId: "ep-previous-turn",
      completedAtMs: NOW - 10_000,
      lastSeenAtMs: NOW - 5_000,
      exited: false,
    };
    const daemonSeenFleet = makeFleetSession("local:b-live", {
      hostId: "local",
      state: "idle",
      episodeId: "ep-previous-turn",
      completedAtMs: NOW - 10_000,
      lastSeenAtMs: NOW - 5_000,
      attention: makeAttention("seen", { read: "read", activity: "stopped" }),
    });

    for (const source of ["screen", "title"] as const) {
      const localWorking: TerminalActivity = {
        state: "working",
        source,
        title: "claude working",
        isAgent: true,
        seen: false,
        episodeId: "ep-live-turn",
      };

      // Direct groupOf + withAttention fusion must keep working.
      expect(groupOf({ ...localWorking, attention: seenAttention }), source).toBe("working");
      const fused = withAttention(localWorking, seenAttention);
      expect(fused, source).toBeDefined();
      expect(groupOf(fused!), source).toBe("working");
      expect(resolveActivityIndicator(summarizeActivities([fused!])), source).toBe("working");

      // Workspace selector fusion (selectSessionActivity / selectWorktreeActivitySummaries) must keep working.
      const wsState = {
        workspaceId: "ws-inv4",
        activeWorktreePath: "/repo/wt",
        unreadTabIds: {},
        unreadWorktreePaths: {},
        worktrees: [{ path: "/repo/wt", head: "abc", branch: "main", bare: false, detached: false, locked: null, prunable: null }],
        sessions: {
          "s-live": { id: "s-live", cwd: "/repo/wt", worktreePath: "/repo/wt", workspaceId: "ws-inv4", backendSessionId: "b-live", worktree: null, lifecycle: "working" },
        },
        layout: {
          tabs: [{ id: "tab-live", kind: "terminal", label: "Live", sessionId: "s-live" }],
          activeTabId: "tab-live",
          layoutsByTabId: {
            "tab-live": { root: { type: "leaf", leafId: "leaf-1" }, activeLeafId: "leaf-1", expandedLeafId: null, sessionIdsByLeafId: { "leaf-1": "s-live" } },
          },
        },
        activityBySessionId: { "s-live": localWorking },
      } as unknown as WorkspaceState;

      const attentionMap = attentionBySessionIdOf([daemonSeenFleet]);
      const sessionActivity = selectSessionActivity(wsState, "s-live", attentionMap);
      expect(sessionActivity, source).toBeDefined();
      expect(groupOf(sessionActivity!), source).toBe("working");
      const wtSummaries = selectWorktreeActivitySummaries(wsState, attentionMap);
      expect(resolveActivityIndicator(wtSummaries["/repo/wt"]), source).toBe("working");

      // Unified projection must neither hide working nor misclassify it into Inbox/badges.
      const items = selectUnifiedInboxItems({
        snapshot: { ...emptyPanelSnapshot(), setupRequired: false, sessions: [daemonSeenFleet] },
        workspaces: [{
          workspaceId: "ws-inv4",
          hostId: "local",
          sessions: [{ sessionId: "s-live", sessionRef: "local:b-live", backendSessionId: "b-live", tabId: "tab-live" }],
          activityBySessionId: { "s-live": localWorking },
          attentionBySessionId: attentionMap,
        }],
        nowMs: NOW,
      });
      expect(items, source).toEqual([]);
      expect(selectUnifiedAttentionCounts(items), source).toEqual({
        inboxCount: 0,
        worktreesBadge: 0,
        dockBadge: 0,
        supervisorDecisionCount: 0,
        supervisorNeedsYouCount: 0,
      });
    }

    // Contrast: if the daemon explicitly reports exited: true or acknowledges the exact same episodeId,
    // stale local state yields to seen.
    expect(groupOf({
      state: "working",
      source: "screen",
      seen: false,
      episodeId: "ep-previous-turn",
      attention: seenAttention,
    })).toBe("seen");
    expect(groupOf({
      state: "working",
      source: "screen",
      seen: false,
      attention: { ...seenAttention, exited: true },
    })).toBe("seen");
  });
});
