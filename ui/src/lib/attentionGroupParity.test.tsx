// One session list, four surfaces: the supervisor panel row, the sidebar worktree slot, the tab dot
// and the phone's pane row must all draw the daemon's attention group for each session. Each
// fixture's local state deliberately disagrees with its group, so a surface that judges for itself
// instead of reading `attention.group` fails here.
import { DndContext } from "@dnd-kit/core";
import { SortableContext, horizontalListSortingStrategy } from "@dnd-kit/sortable";
import { cleanup, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import { deriveFocusedTerminal } from "../App";
import { laneLifecycleKey } from "../lib/sidebarPersistence";
import type { SidebarModel } from "../components/sidebar/sidebarModel";
import { sidebarLiveState } from "../components/sidebar/sidebarModel";
import { worktreeRowSlot } from "../components/sidebar/sidebarSlots";
import { PanelSurface } from "../components/supervisorPanel/PanelSurface";
import { SortableTab } from "../components/tab-dnd/SortableTab";
import { TerminalSplitView } from "../components/TerminalSplitView";
import { remoteSidebarSignals, sidebarAttentionByMachine } from "../remote/remoteSidebarLive";
import type { RemoteSessionInventory } from "../remote/remoteSessionInventory";
import { sessionStatus, statusLine } from "../remote/supervisorPanel/panelModel";
import { selectSessionActivity, selectTabActivitySummaries, selectWorktreeActivitySummaries, type WorkspaceState } from "../state/workspaceStore";
import { attentionBySessionIdOf, effectiveAttentionGroup, groupOf, withAttention, type AttentionGroup } from "./attentionGroup";
import { selectUnifiedInboxItems } from "./attentionProjection";
import { resolveActivityIndicator, summarizeActivities, type TerminalActivity } from "./activity";
import { effectiveSessionAttentionGroup } from "./sessionStatusStore";
import type { AttentionAxes, FleetSession, PanelSnapshot, PendingPrompt, UndoHandle } from "./supervisorPanel/contract";
import { emptyPanelSnapshot } from "./supervisorPanel/emptySnapshot";
import { buildPanelView } from "./supervisorPanel/model";
import type { LayoutState, WorkspaceTab } from "./types";

// The pane frame is read from what TerminalSplitView hands its terminal pane.
vi.mock("../components/TerminalPane", () => ({
  TerminalPane: ({ needsAttention }: { needsAttention?: boolean }) => (
    <div data-testid="terminal-pane" data-needs-attention={String(Boolean(needsAttention))} />
  ),
}));

afterEach(cleanup);

const NOW = Date.UTC(2026, 10, 12, 9, 0, 0);

describe("effective attention contract parity", () => {
  it("matches the Rust expectation across all 576 triage combinations", () => {
    let count = 0;
    for (const demand of ["none", "question", "approval", "error"] as const) {
      for (const activity of ["working", "stopped", "unknown"] as const) {
        for (const completion of ["reported", "none"] as const) {
          for (const read of ["read", "unread"] as const) {
            for (const ownership of ["owner", "delegated", "supervisor"] as const) {
              const axes: AttentionAxes = { demand, activity, completion, read, ownership };
              for (const settled of [false, true]) {
                for (const snoozed of [false, true]) {
                  const expected: AttentionGroup = demand !== "none" ? "needsYou"
                    : ownership === "supervisor" && activity !== "working" ? "seen"
                    : activity === "working" ? "working"
                    : completion === "reported" && read === "unread" && !settled && !snoozed ? "unread"
                    : "seen";
                  expect(effectiveAttentionGroup(axes, settled, snoozed)).toBe(expected);
                  count += 1;
                }
              }
            }
          }
        }
      }
    }
    expect(count).toBe(576);
  });

  it("wakes snoozed and settled sessions immediately on question, approval or error", () => {
    for (const demand of ["question", "approval", "error"] as const) {
      expect(effectiveAttentionGroup({
        demand, activity: "stopped", completion: "reported", read: "read", ownership: "supervisor",
      }, true, true)).toBe("needsYou");
    }
  });

  it("keeps non-blocking inbox asks unread and blocking asks in needsYou", () => {
    const prompt: PendingPrompt = {
      promptId: "inbox-1", kind: "question", question: "Continue?", command: null,
      options: [], screenRevision: null, origin: "inboxAsk", blocking: false,
    };
    for (const blocking of [false, true]) {
      const ask = { ...prompt, blocking };
      expect(effectiveAttentionGroup({
        demand: ask.blocking ? "question" : "none", activity: "stopped", completion: "reported",
        read: "unread", ownership: "owner",
      }, false, false)).toBe(blocking ? "needsYou" : "unread");
    }
  });

  it("reads legacy JSON without the additive optional fields", () => {
    const legacy: FleetSession = {
      sessionRef: "mac:s1", hostId: "mac", hostLabel: "Mac", title: "task", cwd: "/work",
      agent: "claude", state: "idle", stateSource: "provider", stateSinceMs: null,
      screenChangedAtMs: null, lastAssistantLine: null, updatedAtMs: 1, stale: false,
      pendingPrompt: {
        promptId: "p1", kind: "question", question: "Continue?", command: null,
        options: [], screenRevision: null,
      },
    };
    expect(JSON.parse(JSON.stringify(legacy))).toEqual(legacy);
    expect(legacy.pendingPrompt?.origin).toBeUndefined();
    expect(legacy.pendingPrompt?.blocking).toBeUndefined();
    expect(legacy.settledAtMs).toBeUndefined();
    expect(legacy.summaryText).toBeUndefined();
    expect(legacy.draftHeld).toBeUndefined();
  });

  it("mirrors the Rust session, secret metadata and undo camelCase fields", () => {
    const prompt: PendingPrompt = {
      promptId: "p1", kind: "question", question: "Token?", command: null, options: [], screenRevision: null,
      origin: "inboxSecret", blocking: true, replaceKey: "token-1",
      secretMeta: { name: "token", ephemeralPubkeyB64: "public-a", machineAttachPubkeyB64: "public-b" },
    };
    const extensions = {
      settledAtMs: 10, snoozeUntilMs: 20, triageRevision: 3, lastAction: "answered", summaryText: "Ready",
      summaryUpdatedAtMs: 30, summaryStale: false, accountId: "a1", accountLabel: "Work",
      hostResourceRef: "resource-1", deliveryState: "delivered", draftHeld: true,
    } satisfies Partial<FleetSession>;
    const handle: UndoHandle = {
      kind: "sessionTriage", payload: {
        sessionId: "mac:s1", expectedEpisode: "episode-1", expectedRevision: 2,
        previousSettledAtMs: null, previousSnoozeUntilMs: 30,
      },
    };
    expect(JSON.parse(JSON.stringify({ prompt, extensions, handle }))).toEqual({ prompt, extensions, handle });
    expect(Object.keys(prompt.secretMeta ?? {}).sort()).toEqual(["ephemeralPubkeyB64", "machineAttachPubkeyB64", "name"]);
  });
});

type Fixture = { id: string; group: AttentionGroup; state: FleetSession["state"]; local: "working" | "waiting" | "done" };

// Local state and wire state contradict the group on purpose.
const FIXTURES: Fixture[] = [
  { id: "a", group: "needsYou", state: "idle", local: "working" },
  { id: "b", group: "unread", state: "working", local: "waiting" },
  { id: "c", group: "working", state: "blocked", local: "done" },
  { id: "d", group: "seen", state: "blocked", local: "waiting" },
];

function fleetSession(fixture: Fixture, group: AttentionGroup): FleetSession {
  return {
    sessionRef: `mac:backend-${fixture.id}`,
    hostId: "mac",
    hostLabel: "mac",
    title: `session ${fixture.id}`,
    cwd: `/${fixture.id}`,
    agent: "claude",
    state: fixture.state,
    stateSource: "provider",
    stateSinceMs: NOW,
    screenChangedAtMs: NOW,
    pendingPrompt: null,
    lastAssistantLine: null,
    updatedAtMs: NOW,
    stale: false,
    attention: {
      axes: { demand: "none", activity: "unknown", completion: "none", read: "unread", ownership: "owner" },
      group,
    },
    reason: `why ${fixture.id}`,
  };
}

function workspace(): WorkspaceState {
  return {
    workspaceId: "w",
    activeWorktreePath: "/a",
    unreadTabIds: {},
    unreadWorktreePaths: {},
    worktrees: FIXTURES.map((f) => ({ path: `/${f.id}`, head: "abc", branch: `ferryx/w/${f.id}`, bare: false, detached: false, locked: null, prunable: null })),
    sessions: Object.fromEntries(FIXTURES.map((f) => [f.id, {
      id: f.id, cwd: `/${f.id}`, worktreePath: `/${f.id}`, workspaceId: "w", backendSessionId: `backend-${f.id}`, worktree: null, lifecycle: "working",
    }])),
    layout: { tabs: FIXTURES.map((f) => ({ id: `tab-${f.id}`, label: f.id, sessionId: f.id })), activeTabId: "tab-a", layoutsByTabId: {} },
    activityBySessionId: Object.fromEntries(FIXTURES.map((f) => [f.id, { state: f.local, seen: false, title: "", isAgent: true }])),
  } as unknown as WorkspaceState;
}

const PANEL_GLYPH: Record<string, AttentionGroup> = { needsYou: "needsYou", unread: "unread", working: "working", idle: "seen" };
const SLOT: Record<string, AttentionGroup> = { waiting: "needsYou", done: "unread", working: "working", null: "seen" };
const TAB: Record<string, AttentionGroup> = { "tab-waiting-indicator": "needsYou", "tab-done-indicator": "unread", "tab-working-indicator": "working", none: "seen" };
const PHONE: Record<string, AttentionGroup> = { waiting: "needsYou", done: "unread", working: "working", none: "seen" };
const PHONE_PANEL: Record<string, AttentionGroup> = { waiting: "needsYou", working: "working", idle: "seen" };

function tabIndicator(tabId: string, summary: ReturnType<typeof selectTabActivitySummaries>[string]): string {
  const tab = { id: tabId, label: tabId, sessionId: tabId.slice(4) } as WorkspaceTab;
  const view = render(
    <DndContext>
      <SortableContext items={[`tab:${tab.id}`]} strategy={horizontalListSortingStrategy}>
        <SortableTab
          tab={tab} groupId="g" index={0} active={false} unread={false} activity={summary}
          isRenaming={false} renameValue="" onRenameValueChange={vi.fn()} onCommitRename={vi.fn()}
          onCancelRename={vi.fn()} onActivate={vi.fn()} onClose={vi.fn()} onContextMenu={vi.fn()}
        />
      </SortableContext>
    </DndContext>,
  );
  const dot = view.container.querySelector('[data-testid^="tab-"][data-testid$="-indicator"], [data-testid="tab-unread-dot"]');
  view.unmount();
  return dot?.getAttribute("data-testid") ?? "none";
}

/** Whether the pane of fixture `id` draws the attention frame, from its activity with the group laid over. */
function paneFrame(state: WorkspaceState, id: string, attention: ReturnType<typeof attentionBySessionIdOf>): boolean {
  const layout: LayoutState = {
    tabs: [{ id: `tab-${id}`, label: id, sessionId: id }],
    activeTabId: `tab-${id}`,
    layoutsByTabId: {
      [`tab-${id}`]: { root: { type: "leaf", leafId: "leaf" }, activeLeafId: "leaf", expandedLeafId: null, sessionIdsByLeafId: { leaf: id } },
    },
  } as unknown as LayoutState;
  // What App hands TerminalSplitView: the pane's activity with the daemon group laid over it.
  const activity = selectSessionActivity(state, id, attention)!;
  const view = render(<TerminalSplitView layout={layout} sessions={{ [id]: state.sessions[id] }} activityBySessionId={{ [id]: activity }} />);
  const framed = view.getByTestId("terminal-pane").getAttribute("data-needs-attention") === "true";
  view.unmount();
  return framed;
}

/** The group each surface draws for each fixture session. */
function surfaces(groups: Record<string, AttentionGroup>) {
  const sessions = FIXTURES.map((f) => fleetSession(f, groups[f.id]));
  const snapshot: PanelSnapshot = { decisions: [], handling: [], sessions, log: [], rules: [], paused: false, setupRequired: false };
  const attention = attentionBySessionIdOf(sessions);
  const state = workspace();

  const panelRows = buildPanelView(snapshot, { nowMs: NOW }).sessions;
  const worktreeSummaries = selectWorktreeActivitySummaries(state, attention);
  const tabSummaries = selectTabActivitySummaries(state, attention);
  const phoneTabs = deriveFocusedTerminal("w", state, [], attention)?.terminalTabs ?? [];

  return Object.fromEntries(FIXTURES.map((f) => [f.id, {
    panel: PANEL_GLYPH[panelRows.find((row) => row.sessionRef === `mac:backend-${f.id}`)!.glyph],
    sidebar: SLOT[String(worktreeRowSlot({ activitySummary: worktreeSummaries[`/${f.id}`], unread: false, agentState: undefined }))],
    tab: TAB[tabIndicator(`tab-${f.id}`, tabSummaries[`tab-${f.id}`])],
    phone: PHONE[phoneTabs.find((tab) => tab.sessionId === `backend-${f.id}`)?.activityState ?? "none"],
    phonePanel: PHONE_PANEL[sessionStatus(sessions.find((s) => s.sessionRef === `mac:backend-${f.id}`)!).kind],
    // The frame draws for needsYou and unread only.
    frame: paneFrame(state, f.id, attention),
  }]));
}

const groupsOf = (fixtures: Fixture[]) => Object.fromEntries(fixtures.map((f) => [f.id, f.group]));
const framed = (group: AttentionGroup) => group === "needsYou" || group === "unread";
// The phone panel status has no unread kind: an unread completion is an idle row there.
const phonePanelOf = (group: AttentionGroup) => (group === "unread" ? "seen" : group);

describe("one attention group on every surface", () => {
  it("draws each session's daemon group in the panel, sidebar slot, tab, phone row, phone panel and pane frame", () => {
    const drawn = surfaces(groupsOf(FIXTURES));
    for (const f of FIXTURES) {
      expect(drawn[f.id]).toEqual({
        panel: f.group, sidebar: f.group, tab: f.group, phone: f.group, phonePanel: phonePanelOf(f.group), frame: framed(f.group),
      });
    }
  });

  it("moves all four views together when one session's group changes", () => {
    const before = surfaces(groupsOf(FIXTURES));
    const after = surfaces({ ...groupsOf(FIXTURES), a: "working" });
    expect(before.a).toEqual({ panel: "needsYou", sidebar: "needsYou", tab: "needsYou", phone: "needsYou", phonePanel: "needsYou", frame: true });
    expect(after.a).toEqual({ panel: "working", sidebar: "working", tab: "working", phone: "working", phonePanel: "working", frame: false });
    for (const id of ["b", "c", "d"]) expect(after[id]).toEqual(before[id]);
  });

  it("says no lane waits on the owner when the only blocked session is seen", () => {
    const seenBlocked = fleetSession(FIXTURES[3], "seen");
    const snapshot: PanelSnapshot = { decisions: [], handling: [], sessions: [seenBlocked], log: [], rules: [], paused: false, setupRequired: false };
    expect(statusLine(snapshot)).not.toContain("waiting for you");
    expect(statusLine({ ...snapshot, sessions: [fleetSession(FIXTURES[0], "needsYou")] })).toBe("1 lane is waiting for you.");
  });

  it("gives the waiting age only to a needs-you row", () => {
    const sessions = [fleetSession(FIXTURES[3], "seen"), { ...fleetSession(FIXTURES[0], "needsYou"), state: "blocked" as const }];
    const snapshot: PanelSnapshot = { decisions: [], handling: [], sessions, log: [], rules: [], paused: false, setupRequired: false };
    const rows = buildPanelView(snapshot, { nowMs: NOW + 5 * 60_000 }).sessions;
    expect(rows.find((row) => row.glyph === "idle")?.age).toBeNull();
    expect(rows.find((row) => row.glyph === "needsYou")?.age).toBe("waiting 5 min");
  });

  it("draws a paired machine's sidebar row from the pinned hub, with no desktop publishing for it", () => {
    // The pinned hub lists the paired machine's session: an acknowledged open question (seen).
    const hubSessions = [{ ...fleetSession(FIXTURES[3], "seen"), sessionRef: "laptop:backend-q", hostId: "laptop" }];
    // The paired machine has no publishing desktop: an inventory-built model, whose inventory still says waiting.
    const model: SidebarModel = {
      schemaVersion: 1, revision: 1, generatedAt: "", source: "inventory", collapsedGroupIds: [], advancedFeatures: true, emptyState: null,
      projects: [{
        groupId: "p", label: "p", hostLabel: "laptop", members: [{ workspaceId: "w", kind: "local", machineId: "laptop" }],
        primaryWorkspaceId: "w", status: null, filterLabels: ["p"], worktreesEmptyHint: null,
        worktrees: [{ key: "w:/q", workspaceId: "w", path: "/q", worktreeSlug: null, lifecycleKey: laneLifecycleKey({ workspaceId: "w", path: "/q", worktreeSlug: null }), lifecycle: "active" as const, pinnedTabs: [], label: "main", hostLabel: null, stale: false, listingFailure: null }],
      }],
    } as unknown as SidebarModel;
    const inventory: RemoteSessionInventory = {
      machineId: "laptop", revision: "1", completeness: "complete", unavailableWorkspaceIds: [], fetchedAt: 0,
      entries: [{
        machineId: "laptop", workspaceId: "w", worktreeSlug: null, worktreeLabel: null, sessionId: "backend-q", daemonEpoch: null,
        title: null, running: true, agentType: "claude", providerSessionId: null, activityState: "waiting",
      }],
    };
    const attention = sidebarAttentionByMachine(["desk", "laptop"], "desk", hubSessions);
    const slot = (byMachine: typeof attention) =>
      sidebarLiveState(model, remoteSidebarSignals(model, inventory, null, null, byMachine?.laptop), "").rows["w:/q"]?.slot ?? null;

    expect(slot(attention)).toBeNull();
    // Without the hub's judgment the inventory alone would say needs-you.
    expect(slot(undefined)).toBe("waiting");
  });

  it("shows the reason as the panel row's second line", () => {
    const sessions = FIXTURES.map((f) => fleetSession(f, f.group));
    const snapshot: PanelSnapshot = { decisions: [], handling: [], sessions, log: [], rules: [], paused: false, setupRequired: false };
    render(<PanelSurface snapshot={snapshot} actions={{ openSession: vi.fn() } as never} nowMs={NOW} touch />);
    const row = screen.getAllByTestId("session-row").find((r) => r.textContent?.includes("session a"))!;
    expect(row).toHaveAttribute("data-state", "needs");
    expect(row.textContent).toContain("why a");
  });
});

describe("groupOf for older peers", () => {
  it("maps a session without attention from its state", async () => {
    const { groupOf } = await import("./attentionGroup");
    expect(groupOf({ state: "blocked" })).toBe("needsYou");
    expect(groupOf({ state: "waiting", seen: true })).toBe("seen");
    expect(groupOf({ state: "done" })).toBe("unread");
    expect(groupOf({ state: "working" })).toBe("working");
    expect(groupOf({ state: "idle" })).toBe("seen");
    expect(groupOf({ state: "unknown" })).toBe("seen");
    expect(groupOf({ attention: { group: "working" }, state: "blocked" })).toBe("working");
  });

  it("extracts backend session ids from relay paired-host sessionRefs for attention and navigation", async () => {
    const { backendSessionIdOf } = await import("./attentionGroup");
    const { findSessionByBackendId } = await import("../components/supervisorPanel/findSession");
    const relayRef = "https://relay.ferryx.dev/host/peer-machine-1:backend-a";
    expect(backendSessionIdOf(relayRef)).toBe("backend-a");
    expect(backendSessionIdOf("local:backend-b")).toBe("backend-b");

    const mapped = attentionBySessionIdOf([{ ...fleetSession(FIXTURES[0], "needsYou"), sessionRef: relayRef, hostId: "https://relay.ferryx.dev/host/peer-machine-1" }]);
    expect(mapped["backend-a"]).toMatchObject({ group: "needsYou" });
    expect(findSessionByBackendId(relayRef, [["w", workspace()]])).toEqual({ workspaceId: "w", sessionId: "a" });
  });
});

describe("local terminal and daemon fusion", () => {
  it.each(["screen", "title"] as const)("keeps live %s work and input visible until the matching episode is acknowledged", (source) => {
    for (const state of ["working", "waiting"] as const) {
      const local: TerminalActivity = { state, source, title: "", isAgent: true, episodeId: "new", seen: false };
      for (const daemon of [
        { group: "seen" as const },
        { group: "seen" as const, read: true, episodeId: "old" },
        { group: "seen" as const, read: false, episodeId: "new" },
      ]) {
        expect(resolveActivityIndicator(summarizeActivities([withAttention(local, daemon)!]))).toBe(state);
      }
      expect(groupOf(withAttention(local, { group: "seen", read: true, episodeId: "new" })!)).toBe("seen");
      expect(groupOf(withAttention(local, { group: "seen", exited: true })!)).toBe("seen");
      expect(groupOf(withAttention({ ...local, episodeId: undefined }, { group: "seen", read: true, episodeId: "new" })!)).toBe(state === "working" ? "working" : "needsYou");
    }
  });

  it("uses daemon needs-input over local work in workspace selectors and the row", () => {
    const state = workspace();
    const activity = state.activityBySessionId!;
    activity.a = { state: "working", source: "screen", title: "", isAgent: true };
    const summary = selectWorktreeActivitySummaries(state, { "backend-a": { group: "needsYou" } })["/a"];
    expect(resolveActivityIndicator(summary)).toBe("waiting");
    expect(worktreeRowSlot({ activitySummary: summary, unread: false, agentState: undefined })).toBe("waiting");
    const live = selectWorktreeActivitySummaries(state, { "backend-a": { group: "seen" } })["/a"];
    expect(worktreeRowSlot({ activitySummary: live, unread: false, agentState: undefined })).toBe("working");
    const mixed = summarizeActivities([activity.a, { state: "done", title: "", isAgent: true }]);
    expect(worktreeRowSlot({ activitySummary: mixed, unread: false, agentState: undefined })).toBe("working");
    expect(mixed.doneCount).toBe(1);
  });

  it("carries failure health, error outcome and episode metadata from the feed", () => {
    const session = { ...fleetSession(FIXTURES[0], "needsYou"), health: { type: "failed" as const, reason: "exit" }, outcome: "error" as const, episodeId: "e", completedAtMs: 20, lastSeenAtMs: 10 };
    const activity = withAttention(undefined, attentionBySessionIdOf([session])["backend-a"])!;
    expect(activity).toMatchObject({ failed: true, outcome: "error", episodeId: "e", completedAtMs: 20, lastSeenAtMs: 10 });
    expect(summarizeActivities([activity])).toMatchObject({ failedCount: 1, hasFailed: true });
    expect(resolveActivityIndicator(summarizeActivities([activity]))).toBe("failed");
    expect(groupOf({ ...activity, attention: { group: "seen" } })).toBe("needsYou");
  });

  it("expires daemon working leases without discarding fresh local work", () => {
    const stale = { group: "working" as const, leaseExpiresAtMs: 0 };
    expect(groupOf({ attention: stale })).toBe("seen");
    expect(groupOf({ attention: stale, state: "working", source: "screen" })).toBe("working");
    expect(groupOf({ attention: { ...stale, leaseExpiresAtMs: Number.MAX_SAFE_INTEGER } })).toBe("working");
  });

  it("honors daemon-acknowledged failed/error FleetSessions as seen while preserving unacked local failures (F2-B2)", () => {
    const acknowledgedFailed: FleetSession = {
      ...fleetSession(FIXTURES[3], "seen"),
      state: "idle",
      outcome: "error",
      health: { type: "failed", reason: "exit" },
      episodeId: "ep-fail-1",
      completedAtMs: 20,
      lastSeenAtMs: null,
      attention: {
        axes: { demand: "error", activity: "stopped", completion: "reported", read: "read", ownership: "owner" },
        group: "seen",
      },
    };
    expect(groupOf(acknowledgedFailed)).toBe("seen");
    expect(effectiveSessionAttentionGroup(acknowledgedFailed)).toBe("seen");
    expect(selectUnifiedInboxItems({ snapshot: { ...emptyPanelSnapshot(), sessions: [acknowledgedFailed] } })).toEqual([]);
    expect(withAttention(undefined, attentionBySessionIdOf([acknowledgedFailed])["backend-d"])).toBeUndefined();

    // Unacknowledged local failure from a newer episode must still surface as needsYou.
    const localNewerFailure: TerminalActivity = {
      state: "done",
      title: "claude",
      isAgent: true,
      seen: false,
      failed: true,
      outcome: "error",
      episodeId: "ep-local-2",
    };
    const fusedMismatch = withAttention(localNewerFailure, attentionBySessionIdOf([acknowledgedFailed])["backend-d"])!;
    expect(groupOf(fusedMismatch)).toBe("needsYou");

    // Matching episodeId acknowledges the local failure cleanly to seen.
    const fusedMatched = withAttention(
      { ...localNewerFailure, episodeId: "ep-fail-1" },
      attentionBySessionIdOf([acknowledgedFailed])["backend-d"],
    )!;
    expect(groupOf(fusedMatched)).toBe("seen");
  });
});
