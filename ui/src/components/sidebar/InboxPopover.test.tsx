import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import { panelSnapshotFixture } from "../../lib/supervisorPanel/fixtures";
import type { PanelEvent, PanelSnapshot } from "../../lib/supervisorPanel/contract";
import type { PanelActions } from "../../lib/supervisorPanel/actions";
import { emptyPanelSnapshot } from "../../lib/supervisorPanel/emptySnapshot";
import { selectUnifiedInboxItems, type UnifiedInboxItem } from "../../lib/attentionProjection";
import { isEpisodeOptimisticallyAcked, resetSessionStatusStoreForTests } from "../../lib/sessionStatusStore";
import { InboxPopover } from "./InboxPopover";

afterEach(() => { cleanup(); resetSessionStatusStoreForTests(); });

function actions(overrides: Partial<PanelActions> = {}): PanelActions {
  return {
    answer: vi.fn(async () => ({ ok: true as const })),
    setPaused: vi.fn(async () => ({ ok: true as const })),
    setLanePaused: vi.fn(async () => ({ ok: true as const })),
    converse: vi.fn(async () => ({ ok: true as const })),
    stop: vi.fn(async () => ({ ok: true as const })),
    undo: vi.fn(async () => ({ ok: true as const })),
    turnOn: vi.fn(async () => ({ ok: true as const })),
    openSession: vi.fn(),
    ...overrides,
  };
}

/** A feed that hands back its handlers, so a test can push one `panel.*` frame. */
function feed() {
  const handlers: Array<(event: PanelEvent) => void> = [];
  return {
    handlers,
    subscribe: async (handler: (event: PanelEvent) => void) => {
      handlers.push(handler);
      return () => undefined;
    },
  };
}

function renderInbox(overrides: {
  snapshot?: PanelSnapshot;
  load?: () => Promise<PanelSnapshot>;
  actions?: PanelActions;
  onClose?: () => void;
  onFocusSession?: (sessionRef: string) => void;
} = {}) {
  const onClose = overrides.onClose ?? vi.fn();
  const onFocusSession = overrides.onFocusSession ?? vi.fn();
  const channel = feed();
  // Mirrors desktopPanelActions: the popover hands its session focus in as `openSession`.
  const actionsFor = vi.fn((input: { openSession: (sessionRef: string) => void }) =>
    overrides.actions ?? actions({ openSession: input.openSession }),
  );
  const result = render(
    <InboxPopover
      onClose={onClose}
      onFocusSession={onFocusSession}
      load={overrides.load ?? (async () => overrides.snapshot ?? panelSnapshotFixture)}
      subscribe={channel.subscribe}
      actionsFor={actionsFor}
      now={() => Date.UTC(2026, 10, 2, 14, 17, 0)}
    />,
  );
  return { ...result, onClose, onFocusSession, channel, actionsFor };
}

describe("InboxPopover", () => {
  it("renders one answerable card per decision the panel holds", async () => {
    renderInbox();

    const popup = await screen.findByTestId("inbox-popover");
    expect(screen.getByRole("dialog", { name: "Inbox" })).toBe(popup);
    await waitFor(() =>
      expect(within(popup).getAllByTestId("decision-card")).toHaveLength(panelSnapshotFixture.decisions.length),
    );
    expect(within(popup).getByText("Run the relay database migration?")).toBeInTheDocument();
    expect(within(popup).getAllByRole("region", { name: /^Inbox item for/ })).toHaveLength(2);
  });

  it("answers through the panel's guarded route with the option index the owner clicked", async () => {
    const panelActions = actions();
    renderInbox({ actions: panelActions });

    const popup = await screen.findByTestId("inbox-popover");
    await waitFor(() => expect(within(popup).getAllByTestId("decision-card")).toHaveLength(2));

    const relay = within(popup).getByRole("article", { name: "Decision for Fix relay reconnect" });
    fireEvent.click(within(relay).getByRole("button", { name: "Allow" }));
    // The answer is held in its grace window until it is sent.
    expect(panelActions.answer).not.toHaveBeenCalled();
    expect(within(relay).getByTestId("decision-queued")).toHaveTextContent("Sending 1. Allow");
    fireEvent.click(within(relay).getByRole("button", { name: "Send now" }));

    await waitFor(() =>
      expect(panelActions.answer).toHaveBeenCalledWith(
        { sessionRef: "mac:relay", promptId: "prompt-relay-1", screenRevision: "rev-relay-41" },
        0,
      ),
    );
  });

  it("opens the session's terminal from a card's header", async () => {
    const onFocusSession = vi.fn();
    const onClose = vi.fn();
    renderInbox({ onFocusSession, onClose });

    const popup = await screen.findByTestId("inbox-popover");
    await waitFor(() => expect(within(popup).getAllByTestId("decision-card")).toHaveLength(2));
    fireEvent.click(within(popup).getByRole("button", { name: "Open Fix relay reconnect terminal" }));

    expect(onFocusSession).toHaveBeenCalledWith("mac:relay");
  });

  it("says the inbox is clear when the panel holds no decision", async () => {
    renderInbox({ snapshot: { ...panelSnapshotFixture, decisions: [], sessions: [] } });

    const popup = await screen.findByTestId("inbox-popover");
    await waitFor(() => expect(within(popup).getByTestId("inbox-empty")).toBeInTheDocument());
    expect(within(popup).getByTestId("inbox-empty")).toHaveTextContent("Nothing is waiting on you.");
    // Opened already empty: the static state, no celebratory check.
    expect(within(popup).queryByTestId("success-check")).toBeNull();
    expect(within(popup).queryAllByTestId("decision-card")).toHaveLength(0);

  });

  it("shows an empty inbox with supervisor off when there is no actionable attention", async () => {
    renderInbox({ load: async () => emptyPanelSnapshot() });

    const popup = await screen.findByTestId("inbox-popover");
    expect(within(popup).getByTestId("inbox-empty")).toBeInTheDocument();
  });

  it("follows a panel decision frame without reading the hub again", async () => {
    const channel = feed();
    // A decision only counts while its session is live in the fleet.
    const liveSession = { ...panelSnapshotFixture.sessions[0]!, state: "idle" as const, pendingPrompt: null };
    const load = vi.fn(async () => ({ ...panelSnapshotFixture, decisions: [], sessions: [liveSession] }));
    render(
      <InboxPopover
        onClose={vi.fn()}
        onFocusSession={vi.fn()}
        load={load}
        subscribe={channel.subscribe}
        actionsFor={() => actions()}
        now={() => Date.UTC(2026, 10, 2, 14, 17, 0)}
      />,
    );

    const popup = await screen.findByTestId("inbox-popover");
    await waitFor(() => expect(within(popup).getByTestId("inbox-empty")).toBeInTheDocument());

    const decision = panelSnapshotFixture.decisions[0]!;
    act(() => channel.handlers.forEach((handler) => handler({ type: "panel.decision", sessionRef: decision.sessionRef, decision })));

    await waitFor(() => expect(within(popup).getAllByTestId("decision-card")).toHaveLength(1));
    expect(within(popup).getByText("Run the relay database migration?")).toBeInTheDocument();
    // The frame was folded in, so the popup did not re-read the snapshot for it.
    expect(load).toHaveBeenCalledTimes(1);
  });

  it("closes on Escape and on its close button", async () => {
    const onClose = vi.fn();
    renderInbox({ onClose });
    await screen.findByTestId("inbox-popover");

    fireEvent.keyDown(window, { key: "Escape" });
    expect(onClose).toHaveBeenCalledTimes(1);

    fireEvent.click(screen.getByRole("button", { name: "Close inbox" }));
    expect(onClose).toHaveBeenCalledTimes(2);
  });

  it("closes on a press outside the popup but not on one inside it", async () => {
    const onClose = vi.fn();
    renderInbox({ onClose });
    const popup = await screen.findByTestId("inbox-popover");

    fireEvent.pointerDown(within(popup).getByRole("heading", { name: "Inbox" }));
    expect(onClose).not.toHaveBeenCalled();

    fireEvent.pointerDown(document.body);
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it("keeps a stale refusal in the card instead of closing it", async () => {
    const panelActions = actions({
      answer: vi.fn(async () => ({ ok: false as const, stale: true, message: "ignored" })),
    });
    renderInbox({ actions: panelActions });

    const popup = await screen.findByTestId("inbox-popover");
    await waitFor(() => expect(within(popup).getAllByTestId("decision-card")).toHaveLength(2));
    const relay = within(popup).getByRole("article", { name: "Decision for Fix relay reconnect" });
    fireEvent.click(within(relay).getByRole("button", { name: "Allow" }));
    fireEvent.click(within(relay).getByRole("button", { name: "Send now" }));

    expect(await within(relay).findByTestId("decision-card-error")).toHaveTextContent("This question changed. Look again.");
  });

  it("is portalled to <body>, outside the app root, so no pane paints over it", async () => {
    renderInbox();
    const popup = await screen.findByTestId("inbox-popover");
    expect(popup).toHaveAttribute("aria-modal", "true");
    expect(popup.parentElement?.parentElement).toBe(document.body);
  });

  it("renders waiting, failed, completed and bell items with supervisor off and clears all immediately", async () => {
    const snapshot = emptyPanelSnapshot();
    const items = selectUnifiedInboxItems({ snapshot, workspaces: [{
      workspaceId: "project", locationLabel: "Project / branch",
      sessions: [{ sessionId: "wait" }, { sessionId: "fail" }, { sessionId: "done" }],
      activityBySessionId: {
        wait: { state: "waiting", title: "Waiting", isAgent: true },
        fail: { state: "done", title: "Failed", failed: true, isAgent: true },
        done: { state: "done", title: "Completed", isAgent: true },
      },
      tabs: [{ id: "bell", title: "Bell", unread: true, bellEpisodeId: "ring" }],
    }] });
    const acknowledgeAll = vi.fn();
    const focus = vi.fn();
    render(<InboxPopover onClose={vi.fn()} onFocusSession={vi.fn()} items={items}
      onFocusItem={focus} onAcknowledgeAll={acknowledgeAll}
      load={async () => snapshot} subscribe={async () => () => undefined} actionsFor={() => actions()} />);
    const popup = await screen.findByTestId("inbox-popover");
    expect(within(popup).getAllByRole("region", { name: /^Inbox item for/ })).toHaveLength(4);
    fireEvent.click(within(popup).getByRole("button", { name: /^Waiting/ }));
    expect(focus).toHaveBeenCalledWith(items.find((item) => item.title === "Waiting"));
    fireEvent.click(within(popup).getByRole("button", { name: "Mark all read" }));
    expect(within(popup).getByTestId("inbox-empty")).toBeInTheDocument();
    // Clearing the last item while open draws the check once.
    expect(within(within(popup).getByTestId("inbox-empty")).getByTestId("success-check")).toHaveAttribute("data-animate", "true");
    expect(within(popup).getByText("All caught up")).toBeInTheDocument();
    expect(acknowledgeAll).toHaveBeenCalledOnce();
  });

  it("dismisses an escalated occurrence immediately and only a new prompt can re-enter", async () => {
    const snapshot = { ...panelSnapshotFixture, decisions: [panelSnapshotFixture.decisions[0]!], sessions: [panelSnapshotFixture.sessions[0]!] };
    const { channel } = renderInbox({ snapshot });
    await screen.findByRole("button", { name: "Allow" });
    fireEvent.click(screen.getByRole("button", { name: "Dismiss Fix relay reconnect" }));
    expect(screen.getByTestId("inbox-empty")).toBeInTheDocument();
    expect(isEpisodeOptimisticallyAcked("mac:relay", null, "prompt-relay-1")).toBe(true);
    const decision = snapshot.decisions[0]!;
    act(() => channel.handlers.forEach((handler) => handler({ type: "panel.decision", sessionRef: decision.sessionRef, decision })));
    expect(screen.getByTestId("inbox-empty")).toBeInTheDocument();
    act(() => channel.handlers.forEach((handler) => handler({ type: "panel.decision", sessionRef: decision.sessionRef,
      decision: { ...decision, prompt: { ...decision.prompt, promptId: "new-prompt" } } })));
    expect(await screen.findByRole("button", { name: "Allow" })).toBeInTheDocument();
    expect(screen.getAllByRole("region", { name: /^Inbox item for/ })).toHaveLength(1);
  });

  it("renders Stage with only urgent ToolApproval items and Center with snoozed and finished items", async () => {
    const snapshot = emptyPanelSnapshot();
    const makeItem = (overrides: Partial<UnifiedInboxItem> & Pick<UnifiedInboxItem, "key" | "title">): UnifiedInboxItem => ({
      kind: "approval",
      sessionRef: null,
      backendSessionId: overrides.key,
      workspaceId: "ws-1",
      sessionId: overrides.key,
      tabId: null,
      worktreePath: null,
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
      makeItem({
        key: "s1",
        title: "Approve bash",
        promptAction: { type: "toolApproval", toolName: "bash", summary: "bun test" },
      }),
      makeItem({
        key: "s2",
        title: "Approve write",
        promptAction: { type: "toolApproval", toolName: "write", summary: "edit config" },
      }),
      makeItem({
        key: "s3",
        title: "Snoozed review",
        triageState: "snoozed",
      }),
      makeItem({
        key: "s4",
        title: "Finished build",
        kind: "completed",
      }),
    ];
    const onRespondPromptAction = vi.fn(async () => ({ ok: true as const }));

    render(
      <InboxPopover
        onClose={vi.fn()}
        onFocusSession={vi.fn()}
        items={items}
        onRespondPromptAction={onRespondPromptAction}
        load={async () => snapshot}
        subscribe={async () => () => undefined}
        actionsFor={() => actions()}
      />,
    );

    const stage = await screen.findByTestId("attention-shelf-stage");
    const center = screen.getByTestId("attention-shelf-center");

    expect(within(stage).getAllByRole("region", { name: /^Inbox item for/ })).toHaveLength(2);
    expect(within(stage).getAllByRole("button", { name: "Approve" })).toHaveLength(2);
    expect(within(stage).getAllByRole("button", { name: "Deny" })).toHaveLength(2);
    expect(within(center).getAllByRole("region", { name: /^Inbox item for/ })).toHaveLength(2);
    expect(within(center).getByText("Snoozed review")).toBeInTheDocument();
    expect(within(center).getByText("Finished build")).toBeInTheDocument();

    fireEvent.click(within(stage).getAllByRole("button", { name: "Approve" })[0]!);
    await waitFor(() =>
      expect(onRespondPromptAction).toHaveBeenCalledWith(
        { episodeId: "ep-s1", actionChoice: "approve" },
        expect.objectContaining({ sessionId: "s1" }),
      ),
    );

    // Center shelf is collapsible.
    fireEvent.click(within(center).getByRole("button", { name: /Center/ }));
    expect(within(center).queryByText("Finished build")).toBeNull();
  });

  it("displays the CHATTY mute banner and toggles mute state on click", async () => {
    const onMute = vi.fn(async () => undefined);
    const snapshot = emptyPanelSnapshot();
    const items: UnifiedInboxItem[] = [
      {
        key: "s-chatty",
        kind: "approval",
        sessionRef: null,
        backendSessionId: "s-chatty",
        workspaceId: "ws-1",
        sessionId: "s-chatty",
        tabId: null,
        worktreePath: null,
        title: "Chatty session",
        locationLabel: "repo / main",
        hostLabel: null,
        reason: null,
        returnAtMs: 1_000,
        episodeId: "ep-chatty",
        promptId: null,
        decision: null,
      },
    ];

    render(
      <InboxPopover
        onClose={vi.fn()}
        onFocusSession={vi.fn()}
        items={items}
        chattyPrompt={{ sessionId: "s-chatty", count: 10, muted: false }}
        onMuteSessionNotifications={onMute}
        load={async () => snapshot}
        subscribe={async () => () => undefined}
        actionsFor={() => actions()}
      />,
    );

    const banner = await screen.findByTestId("chatty-mute-banner");
    expect(banner).toHaveTextContent("This session sent 10+ background alerts — Mute?");
    expect(screen.getByTestId("attention-shelf-stage")).toBeInTheDocument();

    fireEvent.click(screen.getByTestId("chatty-mute-toggle"));
    await waitFor(() => expect(onMute).toHaveBeenCalledWith("s-chatty", true));
    expect(screen.getByTestId("chatty-mute-toggle")).toHaveTextContent("Unmute");
    // Muting moves that session's background alerts from Stage to Center.
    expect(screen.queryByTestId("attention-shelf-stage")).toBeNull();
    expect(screen.getByTestId("attention-shelf-center")).toBeInTheDocument();
  });

  it("handles already-settled PromptAction with inline feedback and reconciles shelf state", async () => {
    const load = vi.fn(async () => emptyPanelSnapshot());
    const onRespondPromptAction = vi.fn(async () => ({
      ok: false as const,
      error: { reason: "episodeSettled" as const },
    }));
    const items: UnifiedInboxItem[] = [
      {
        key: "s-stale",
        kind: "approval",
        sessionRef: null,
        backendSessionId: "s-stale",
        workspaceId: "ws-1",
        sessionId: "s-stale",
        tabId: null,
        worktreePath: null,
        title: "Stale approval",
        locationLabel: "repo / main",
        hostLabel: null,
        reason: null,
        returnAtMs: 1_000,
        episodeId: "ep-stale",
        promptId: null,
        decision: null,
        promptAction: { type: "permissionOverlay", scope: "network" },
      },
    ];

    render(
      <InboxPopover
        onClose={vi.fn()}
        onFocusSession={vi.fn()}
        items={items}
        onRespondPromptAction={onRespondPromptAction}
        load={load}
        subscribe={async () => () => undefined}
        actionsFor={() => actions()}
      />,
    );

    const approve = await screen.findByRole("button", { name: "Approve" });
    fireEvent.click(approve);

    const notice = await screen.findByTestId("inbox-reconcile-notice");
    expect(notice).toHaveTextContent("already settled");
    expect(screen.getByTestId("inbox-empty")).toBeInTheDocument();
    expect(load).toHaveBeenCalledTimes(2);
  });
});
