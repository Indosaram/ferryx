import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import { resetAttentionStoreForTests, setAttentionSnapshotForTests } from "../../lib/attentionStore";
import type { AttentionItem, AttentionSnapshot } from "../../lib/attentionTypes";
import { panelSnapshotFixture } from "../../lib/supervisorPanel/fixtures";
import type { PanelEvent, PanelSnapshot } from "../../lib/supervisorPanel/contract";
import type { PanelActions } from "../../lib/supervisorPanel/actions";
import { emptyPanelSnapshot } from "../../lib/supervisorPanel/emptySnapshot";
import { resetSessionStatusStoreForTests } from "../../lib/sessionStatusStore";
import { resetSshHostsCache } from "../../lib/sshHosts";
import { remoteHostStore } from "../../state/remoteHostStore";

const tauriMocks = vi.hoisted(() => ({
  dispatchAttentionAction: vi.fn(async (_action: unknown) => undefined),
}));

vi.mock("../../lib/tauri", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../../lib/tauri")>()),
  dispatchAttentionAction: (action: unknown) => tauriMocks.dispatchAttentionAction(action),
}));

import { InboxPopover } from "./InboxPopover";

afterEach(() => {
  cleanup();
  resetAttentionStoreForTests();
  resetSessionStatusStoreForTests();
  resetSshHostsCache();
  remoteHostStore.reset();
  tauriMocks.dispatchAttentionAction.mockReset();
  tauriMocks.dispatchAttentionAction.mockResolvedValue(undefined);
});

function makeItem(overrides: Partial<AttentionItem> & { id?: string } = {}): AttentionItem {
  const bid = overrides.id ?? "sess-1";
  return {
    key: { type: "session", hostId: "local", backendSessionId: bid },
    kind: "approval",
    shelf: "stage",
    status: { type: "active" },
    title: "Session needs input",
    body: "repo / main",
    episodeId: `ep-${bid}`,
    workspaceLabel: "repo",
    worktreeLabel: "main",
    agentLabel: "Claude",
    target: { type: "session", hostId: "local", backendSessionId: bid, workspaceHint: "ws-1" },
    promptAction: null,
    createdAtMs: 1_000,
    updatedAtMs: 2_000,
    turnDurationMs: null,
    bannerShown: true,
    muted: false,
    ...overrides,
  };
}

function makeSnapshot(items: AttentionItem[], extra: Partial<AttentionSnapshot> = {}): AttentionSnapshot {
  const stage = items.filter((item) => item.status.type === "active" && item.shelf === "stage");
  const center = items.filter((item) => item.status.type === "active" && item.shelf === "center");
  return {
    revision: 1,
    items,
    stage,
    center,
    counts: {
      dockBadge: stage.length + center.length,
      trayCount: stage.length + center.length,
      inboxStage: stage.length,
      inboxCenter: center.length,
      supervisorNeedsYou: stage.length,
      worktreesBadge: stage.length + center.length,
      mailBadge: 0,
    },
    chattyPrompt: null,
    mutedSessions: [],
    ...extra,
  };
}

function itemForSessionRef(sessionRef: string, title: string, overrides: Partial<AttentionItem> = {}): AttentionItem {
  const idx = sessionRef.indexOf(":");
  const hostId = idx >= 0 ? sessionRef.slice(0, idx) : "local";
  const backendSessionId = idx >= 0 ? sessionRef.slice(idx + 1) : sessionRef;
  return makeItem({
    key: { type: "session", hostId, backendSessionId },
    target: { type: "session", hostId, backendSessionId, workspaceHint: null },
    title,
    ...overrides,
  });
}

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

function fixtureDecisionItems(): AttentionItem[] {
  return panelSnapshotFixture.decisions.map((decision) =>
    itemForSessionRef(decision.sessionRef, decision.prompt.question, {
      episodeId: decision.prompt.promptId,
    }),
  );
}

function renderInbox(overrides: {
  snapshot?: PanelSnapshot;
  attentionItems?: AttentionItem[];
  load?: () => Promise<PanelSnapshot>;
  actions?: PanelActions;
  onClose?: () => void;
  onFocusSession?: (sessionRef: string) => void;
} = {}) {
  const onClose = overrides.onClose ?? vi.fn();
  const onFocusSession = overrides.onFocusSession ?? vi.fn();
  const channel = feed();
  if (overrides.attentionItems !== undefined) {
    setAttentionSnapshotForTests(makeSnapshot(overrides.attentionItems));
  }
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
  it("renders one answerable card per decision when attentionStore has stage items", async () => {
    renderInbox({ attentionItems: fixtureDecisionItems() });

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
    renderInbox({ actions: panelActions, attentionItems: fixtureDecisionItems() });

    const popup = await screen.findByTestId("inbox-popover");
    await waitFor(() => expect(within(popup).getAllByTestId("decision-card")).toHaveLength(2));

    const relay = within(popup).getByRole("article", { name: "Decision for Fix relay reconnect" });
    fireEvent.click(within(relay).getByRole("button", { name: "Allow" }));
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

  const approval = { type: "toolApproval", toolName: "bash", summary: "bun test" } as const;
  const approvalItems = () => fixtureDecisionItems().map((item) => ({ ...item, promptAction: approval }));

  it("answers an approval with an agent's third option from the card, by prompt id and revision", async () => {
    const panelActions = actions();
    const snapshot: PanelSnapshot = {
      ...panelSnapshotFixture,
      decisions: panelSnapshotFixture.decisions.map((decision) => ({
        ...decision,
        prompt: { ...decision.prompt, options: ["Allow", "Allow all", "Reject"] },
      })),
    };
    renderInbox({ actions: panelActions, attentionItems: approvalItems(), snapshot });

    const popup = await screen.findByTestId("inbox-popover");
    const relay = await within(popup).findByRole("article", { name: "Decision for Fix relay reconnect" });
    expect(within(popup).queryByText("Look at the terminal to answer.")).toBeNull();
    fireEvent.click(within(relay).getByRole("button", { name: "Reject" }));
    fireEvent.click(within(relay).getByRole("button", { name: "Send now" }));

    await waitFor(() =>
      expect(panelActions.answer).toHaveBeenCalledWith(
        { sessionRef: "mac:relay", promptId: "prompt-relay-1", screenRevision: "rev-relay-41" },
        2,
      ),
    );
  });

  it("offers only the pane when an older daemon sends no prompt for an approval", async () => {
    const onFocusSession = vi.fn();
    renderInbox({
      onFocusSession,
      attentionItems: approvalItems(),
      snapshot: { ...panelSnapshotFixture, decisions: [] },
    });

    const popup = await screen.findByTestId("inbox-popover");
    expect(within(popup).queryByRole("button", { name: "Allow" })).toBeNull();
    fireEvent.click(within(popup).getAllByRole("button", { name: "Open pane" })[0]!);

    expect(onFocusSession).toHaveBeenCalledWith("mac:relay");
  });

  it("opens the session's terminal from a card's header", async () => {
    const onFocusSession = vi.fn();
    const onClose = vi.fn();
    renderInbox({ onFocusSession, onClose, attentionItems: fixtureDecisionItems() });

    const popup = await screen.findByTestId("inbox-popover");
    await waitFor(() => expect(within(popup).getAllByTestId("decision-card")).toHaveLength(2));
    fireEvent.click(within(popup).getByRole("button", { name: "Open Fix relay reconnect terminal" }));

    expect(onFocusSession).toHaveBeenCalledWith("mac:relay");
  });

  it("says the inbox is clear when attentionStore holds no items", async () => {
    renderInbox({
      snapshot: { ...panelSnapshotFixture, decisions: [], sessions: [] },
      attentionItems: [],
    });

    const popup = await screen.findByTestId("inbox-popover");
    await waitFor(() => expect(within(popup).getByTestId("inbox-empty")).toBeInTheDocument());
    expect(within(popup).getByTestId("inbox-empty")).toHaveTextContent("Nothing is waiting on you.");
    expect(within(popup).queryByTestId("success-check")).toBeNull();
    expect(within(popup).queryAllByTestId("decision-card")).toHaveLength(0);
  });

  it("shows an empty inbox with supervisor off when there is no actionable attention", async () => {
    renderInbox({ load: async () => emptyPanelSnapshot(), attentionItems: [] });

    const popup = await screen.findByTestId("inbox-popover");
    expect(within(popup).getByTestId("inbox-empty")).toBeInTheDocument();
  });

  it("follows a panel decision frame without reading the hub again", async () => {
    const channel = feed();
    const decision = panelSnapshotFixture.decisions[0]!;
    setAttentionSnapshotForTests(
      makeSnapshot([itemForSessionRef(decision.sessionRef, decision.prompt.question)]),
    );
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
    await waitFor(() => expect(within(popup).queryAllByTestId("decision-card")).toHaveLength(0));

    act(() => channel.handlers.forEach((handler) => handler({ type: "panel.decision", sessionRef: decision.sessionRef, decision })));

    await waitFor(() => expect(within(popup).getAllByTestId("decision-card")).toHaveLength(1));
    expect(within(popup).getByText("Run the relay database migration?")).toBeInTheDocument();
    expect(load).toHaveBeenCalledTimes(1);
  });

  it("closes on Escape and on its close button", async () => {
    const onClose = vi.fn();
    renderInbox({ onClose, attentionItems: fixtureDecisionItems() });
    await screen.findByTestId("inbox-popover");

    fireEvent.keyDown(window, { key: "Escape" });
    expect(onClose).toHaveBeenCalledTimes(1);

    fireEvent.click(screen.getByRole("button", { name: "Close inbox" }));
    expect(onClose).toHaveBeenCalledTimes(2);
  });

  it("closes on a press outside the popup but not on one inside it", async () => {
    const onClose = vi.fn();
    renderInbox({ onClose, attentionItems: fixtureDecisionItems() });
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
    renderInbox({ actions: panelActions, attentionItems: fixtureDecisionItems() });

    const popup = await screen.findByTestId("inbox-popover");
    await waitFor(() => expect(within(popup).getAllByTestId("decision-card")).toHaveLength(2));
    const relay = within(popup).getByRole("article", { name: "Decision for Fix relay reconnect" });
    fireEvent.click(within(relay).getByRole("button", { name: "Allow" }));
    fireEvent.click(within(relay).getByRole("button", { name: "Send now" }));

    expect(await within(relay).findByTestId("decision-card-error")).toHaveTextContent("This question changed. Look again.");
  });

  it("is portalled to <body>, outside the app root, so no pane paints over it", async () => {
    renderInbox({ attentionItems: fixtureDecisionItems() });
    const popup = await screen.findByTestId("inbox-popover");
    expect(popup).toHaveAttribute("aria-modal", "true");
    expect(popup.parentElement?.parentElement).toBe(document.body);
  });

  it("renders waiting, failed, completed and bell items across stage/center and clears all when snapshot empties", async () => {
    const items: AttentionItem[] = [
      makeItem({ id: "wait", kind: "question", shelf: "stage", title: "Waiting" }),
      makeItem({ id: "fail", kind: "failed", shelf: "stage", title: "Failed" }),
      makeItem({ id: "done", kind: "completed", shelf: "center", title: "Completed" }),
      makeItem({ id: "bell", kind: "bell", shelf: "center", title: "Bell" }),
    ];
    setAttentionSnapshotForTests(makeSnapshot(items));
    const acknowledgeAll = vi.fn(() => {
      setAttentionSnapshotForTests(makeSnapshot([]));
    });
    const focus = vi.fn();
    render(
      <InboxPopover
        onClose={vi.fn()}
        onFocusSession={vi.fn()}
        onFocusItem={focus}
        onAcknowledgeAll={acknowledgeAll}
        load={async () => emptyPanelSnapshot()}
        subscribe={async () => () => undefined}
        actionsFor={() => actions()}
      />,
    );
    const popup = await screen.findByTestId("inbox-popover");
    expect(within(popup).getAllByRole("region", { name: /^Inbox item for/ })).toHaveLength(4);
    fireEvent.click(within(popup).getByRole("button", { name: /^Waiting/ }));
    expect(focus).toHaveBeenCalledWith(items[0]);
    fireEvent.click(within(popup).getByRole("button", { name: "Mark all read" }));
    expect(within(popup).getByTestId("inbox-empty")).toBeInTheDocument();
    expect(within(within(popup).getByTestId("inbox-empty")).getByTestId("success-check")).toHaveAttribute("data-animate", "true");
    expect(within(popup).getByText("All caught up")).toBeInTheDocument();
    expect(acknowledgeAll).toHaveBeenCalledOnce();
  });

  it("renders Stage with urgent PromptAction items and Center with snoozed and finished items", async () => {
    const items: AttentionItem[] = [
      makeItem({
        id: "s1",
        shelf: "stage",
        title: "Approve bash",
        promptAction: { type: "askOverlay", question: "Run it?", options: ["Approve", "Deny"] },
      }),
      makeItem({
        id: "s2",
        shelf: "stage",
        title: "Approve write",
        promptAction: { type: "askOverlay", question: "Run it?", options: ["Approve", "Deny"] },
      }),
      makeItem({
        id: "s3",
        shelf: "center",
        title: "Snoozed review",
        status: { type: "snoozed", untilMs: 9_999_999 },
      }),
      makeItem({
        id: "s4",
        shelf: "center",
        kind: "completed",
        title: "Finished build",
      }),
    ];
    // Mark s3 as active on the center shelf as Rust emits snoozed/moved-to-center items.
    const activeSnoozed: AttentionItem = { ...items[2]!, status: { type: "active" } };
    const provided = [items[0]!, items[1]!, activeSnoozed, items[3]!];
    setAttentionSnapshotForTests(makeSnapshot(provided));
    const onRespondPromptAction = vi.fn(async () => ({ ok: true as const }));

    render(
      <InboxPopover
        onClose={vi.fn()}
        onFocusSession={vi.fn()}
        onRespondPromptAction={onRespondPromptAction}
        load={async () => emptyPanelSnapshot()}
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
        { episodeId: "ep-s1", actionChoice: "Approve" },
        expect.objectContaining({ sessionRef: "local:s1" }),
      ),
    );

    fireEvent.click(within(center).getByRole("button", { name: /Center/ }));
    expect(within(center).queryByText("Finished build")).toBeNull();
  });

  it("displays the CHATTY mute banner and updates shelf when snapshot reflects mute", async () => {
    const item = makeItem({ id: "s-chatty", shelf: "stage", title: "Chatty session" });
    setAttentionSnapshotForTests(
      makeSnapshot([item], {
        chattyPrompt: { sessionRef: "local:s-chatty", count: 10, muted: false },
      }),
    );
    const onMute = vi.fn(async (sessionRef: string, muted: boolean) => {
      setAttentionSnapshotForTests(
        makeSnapshot(
          [{ ...item, shelf: muted ? "center" : "stage", muted }],
          {
            chattyPrompt: { sessionRef, count: 10, muted },
            mutedSessions: muted ? [sessionRef] : [],
          },
        ),
      );
    });

    render(
      <InboxPopover
        onClose={vi.fn()}
        onFocusSession={vi.fn()}
        onMuteSessionNotifications={onMute}
        load={async () => emptyPanelSnapshot()}
        subscribe={async () => () => undefined}
        actionsFor={() => actions()}
      />,
    );

    const banner = await screen.findByTestId("chatty-mute-banner");
    expect(banner).toHaveTextContent("s-chatty sent 10 background alerts — Mute?");
    expect(screen.getByTestId("attention-shelf-stage")).toBeInTheDocument();

    fireEvent.click(screen.getByTestId("chatty-mute-toggle"));
    await waitFor(() => expect(onMute).toHaveBeenCalledWith("local:s-chatty", true));
    await waitFor(() => expect(screen.getByTestId("chatty-mute-toggle")).toHaveTextContent("Unmute"));
    expect(screen.queryByTestId("attention-shelf-stage")).toBeNull();
    expect(screen.getByTestId("attention-shelf-center")).toBeInTheDocument();
  });

  it("dismisses the chatty banner until the burst episode ends without muting", async () => {
    setAttentionSnapshotForTests(
      makeSnapshot([], {
        chattyPrompt: { sessionRef: "local:s-chatty", count: 11, muted: false },
      }),
    );
    const onMute = vi.fn();
    const onFocusSession = vi.fn();

    render(
      <InboxPopover
        onClose={vi.fn()}
        onFocusSession={onFocusSession}
        onMuteSessionNotifications={onMute}
        load={async () => emptyPanelSnapshot()}
        subscribe={async () => () => undefined}
        actionsFor={() => actions()}
      />,
    );

    const banner = await screen.findByTestId("chatty-mute-banner");
    expect(banner).toHaveTextContent("s-chatty sent 11 background alerts — Mute?");
    expect(within(banner).getByRole("button", { name: "Dismiss chatty alert banner" })).toBeInTheDocument();
    expect(within(banner).getByTestId("chatty-mute-toggle")).toHaveTextContent("Mute");
    expect(onMute).not.toHaveBeenCalled();

    // Clicking the label focuses the noisy session.
    fireEvent.click(within(banner).getByTestId("chatty-mute-focus"));
    expect(onFocusSession).toHaveBeenCalledWith("local:s-chatty");

    // The episode ends when Rust clears the prompt; a later burst prompts again.
    setAttentionSnapshotForTests(makeSnapshot([], {}));
    setAttentionSnapshotForTests(
      makeSnapshot([], {
        chattyPrompt: { sessionRef: "local:s-chatty", count: 10, muted: false },
      }),
    );
    await screen.findByTestId("chatty-mute-banner");
  });

  it("handles already-settled PromptAction with inline feedback and reconciles shelf state", async () => {
    const load = vi.fn(async () => emptyPanelSnapshot());
    const item = makeItem({
      id: "s-stale",
      shelf: "stage",
      title: "Stale approval",
      // Approvals are answered through their decision card; the inline buttons are an ask's options.
      promptAction: { type: "askOverlay", question: "Run it?", options: ["Approve", "Deny"] },
    });
    setAttentionSnapshotForTests(makeSnapshot([item]));
    const onRespondPromptAction = vi.fn(async () => ({
      ok: false as const,
      error: { reason: "episodeSettled" as const },
    }));

    render(
      <InboxPopover
        onClose={vi.fn()}
        onFocusSession={vi.fn()}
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
    expect(load).toHaveBeenCalledTimes(2);
  });

  it("surfaces IPC errors from the default PromptAction onRespond handler instead of reporting ok", async () => {
    const warnSpy = vi.spyOn(console, "warn").mockImplementation(() => undefined);
    try {
      const item = makeItem({
        id: "s-ipc-fail",
        shelf: "stage",
        title: "Approve deploy",
        promptAction: { type: "askOverlay", question: "Run it?", options: ["Approve", "Deny"] },
      });
      setAttentionSnapshotForTests(makeSnapshot([item]));
      tauriMocks.dispatchAttentionAction.mockRejectedValueOnce(new Error("daemon disconnected"));

      render(
        <InboxPopover
          onClose={vi.fn()}
          onFocusSession={vi.fn()}
          load={async () => emptyPanelSnapshot()}
          subscribe={async () => () => undefined}
          actionsFor={() => actions()}
        />,
      );

      fireEvent.click(await screen.findByRole("button", { name: "Approve" }));

      const err = await screen.findByTestId("prompt-action-error");
      expect(err).toHaveTextContent("Couldn't send that response.");
      expect(err).not.toHaveTextContent("daemon disconnected");
      expect(screen.queryByTestId("prompt-action-resolved")).toBeNull();
      expect(warnSpy).toHaveBeenCalledWith("respond prompt action failed", expect.any(Error));
    } finally {
      warnSpy.mockRestore();
    }
  });

  it("catches dispatchAttentionAction rejections on acknowledge, acknowledgeAll, settle, and snooze without unhandled rejections", async () => {
    const warnSpy = vi.spyOn(console, "warn").mockImplementation(() => undefined);
    try {
      const item = makeItem({ id: "s-err", shelf: "stage", title: "Failing action item" });
      setAttentionSnapshotForTests(makeSnapshot([item]));
      tauriMocks.dispatchAttentionAction.mockRejectedValue(new Error("ipc failed"));

      render(
        <InboxPopover
          onClose={vi.fn()}
          onFocusSession={vi.fn()}
          load={async () => emptyPanelSnapshot()}
          subscribe={async () => () => undefined}
          actionsFor={() => actions()}
        />,
      );

      const popup = await screen.findByTestId("inbox-popover");
      fireEvent.click(within(popup).getByRole("button", { name: "Dismiss Failing action item" }));
      fireEvent.click(within(popup).getByRole("button", { name: "Mark all read" }));

      // Triage menu actions: Done (settle), Snooze 1 hour, Snooze until 09:00
      for (const testId of [
        "session-triage-done",
        "session-triage-snooze-1h",
        "session-triage-snooze-0900",
      ]) {
        fireEvent.click(within(popup).getByRole("button", { name: "Triage Failing action item" }));
        fireEvent.click(screen.getByTestId(testId));
      }

      await waitFor(() => {
        expect(tauriMocks.dispatchAttentionAction).toHaveBeenCalledTimes(5);
        expect(warnSpy).toHaveBeenCalledTimes(5);
      });
    } finally {
      warnSpy.mockRestore();
    }
  });

  it("resolves paired relay host URLs to friendly display names, constrains overflow without clipping triage menus, and formats chatty refs", async () => {
    const relayHostId = "https://relay.ferryx.dev/host/79b83fa8-5857-4934-9f20-ea220eb946f9";
    const shiftedRelayHostId = "https://relay-kr.ferryx.dev/host/79b83fa8-5857-4934-9f20-ea220eb946f9";
    const unknownRelayHostId = "https://relay.ferryx.dev/host/abcdef12-0000-4000-8000-000000000000";
    remoteHostStore.setState((prev) => ({
      ...prev,
      hosts: {
        ...prev.hosts,
        [relayHostId]: {
          hostId: relayHostId,
          machineId: "79b83fa8-5857-4934-9f20-ea220eb946f9",
          displayName: "",
          name: "Mac Studio",
          address: "https://relay.ferryx.dev",
          relayOrigin: "https://relay.ferryx.dev",
          transport: "relay",
          authStatus: "paired",
          online: true,
        },
      },
    }));

    const items = [
      makeItem({
        id: "s-mac",
        key: { type: "session", hostId: shiftedRelayHostId, backendSessionId: "s-mac" },
        target: { type: "session", hostId: shiftedRelayHostId, backendSessionId: "s-mac", workspaceHint: "ferryx" },
        kind: "completed",
        shelf: "center",
        title: "Antigravity finished",
        body: "ferryx",
        workspaceLabel: "ferryx",
        worktreeLabel: null,
      }),
      makeItem({
        id: "s-unknown",
        key: { type: "session", hostId: unknownRelayHostId, backendSessionId: "s-unknown" },
        target: { type: "session", hostId: unknownRelayHostId, backendSessionId: "s-unknown", workspaceHint: "project" },
        kind: "completed",
        shelf: "center",
        title: "Claude finished",
        body: "project",
        workspaceLabel: "project",
        worktreeLabel: null,
      }),
    ];

    setAttentionSnapshotForTests(
      makeSnapshot(items, {
        chattyPrompt: { sessionRef: `${relayHostId}:daemon-session:proxy-42`, count: 10, muted: true },
        mutedSessions: [`${relayHostId}:daemon-session:proxy-42`],
      }),
    );

    render(
      <InboxPopover
        onClose={vi.fn()}
        onFocusSession={vi.fn()}
        load={async () => emptyPanelSnapshot()}
        subscribe={async () => () => undefined}
        actionsFor={() => actions()}
      />,
    );

    const popup = await screen.findByTestId("inbox-popover");
    const cardSection = within(popup).getByRole("region", { name: "Inbox item for Antigravity finished" });
    expect(cardSection.className).not.toContain("overflow-hidden");
    const cardButton = within(cardSection).getByRole("button", { name: /^Antigravity finished/ });
    expect(cardButton.className).toContain("overflow-hidden");
    expect(within(cardButton).getByText("Antigravity finished")).toBeInTheDocument();
    expect(within(cardButton).getByText("ferryx")).toBeInTheDocument();

    const badges = within(popup).getAllByTestId("inbox-item-host-label");
    expect(badges[0]).toHaveTextContent("Mac Studio");
    expect(badges[0]).not.toHaveTextContent("https://relay");
    expect(badges[0]?.className).toContain("truncate");
    expect(badges[0]?.className).toContain("max-w-");

    // Unlisted relay URL falls back to Computer <short-id> rather than raw URL.
    expect(badges[1]).toHaveTextContent("Computer abcd");
    expect(badges[1]).not.toHaveTextContent("https://relay.ferryx.dev");

    // Chatty mute banner preserves colon-containing backend session ids without raw relay URLs.
    const banner = within(popup).getByTestId("chatty-mute-banner");
    expect(banner).toHaveTextContent("Background alerts muted for Mac Studio:daemon-session:proxy-42.");
    expect(banner).not.toHaveTextContent("https://relay.ferryx.dev");

    // Opening the triage menu on the paired card stays reachable and dispatches settle.
    fireEvent.click(within(cardSection).getByRole("button", { name: "Triage Antigravity finished" }));
    fireEvent.click(screen.getByTestId("session-triage-done"));
    await waitFor(() =>
      expect(tauriMocks.dispatchAttentionAction).toHaveBeenCalledWith({
        type: "settle",
        key: items[0]!.key,
      }),
    );
  });

  it("formats unmapped, bare, and trailing-colon relay chatty refs without leaking raw URLs", async () => {
    const relayHostId = "https://relay.ferryx.dev/host/79b83fa8-5857-4934-9f20-ea220eb946f9";
    remoteHostStore.setState((prev) => ({
      ...prev,
      hosts: {
        ...prev.hosts,
        [relayHostId]: {
          hostId: relayHostId,
          machineId: "79b83fa8-5857-4934-9f20-ea220eb946f9",
          displayName: "Mac Studio",
          name: "Mac Studio",
          address: "https://relay.ferryx.dev",
          relayOrigin: "https://relay.ferryx.dev",
          transport: "relay",
          authStatus: "paired",
          online: true,
        },
      },
    }));

    const cases: ReadonlyArray<{ sessionRef: string; expected: string }> = [
      { sessionRef: `unmapped:${relayHostId}:s1`, expected: "Mac Studio:s1" },
      { sessionRef: relayHostId, expected: "Mac Studio" },
      { sessionRef: `${relayHostId}:`, expected: "Mac Studio" },
      { sessionRef: "local:daemon-session:proxy-1", expected: "daemon-session:proxy-1" },
    ];

    for (const testCase of cases) {
      cleanup();
      setAttentionSnapshotForTests(
        makeSnapshot([], {
          chattyPrompt: { sessionRef: testCase.sessionRef, count: 12, muted: false },
        }),
      );
      render(
        <InboxPopover
          onClose={vi.fn()}
          onFocusSession={vi.fn()}
          load={async () => emptyPanelSnapshot()}
          subscribe={async () => () => undefined}
          actionsFor={() => actions()}
        />,
      );
      const banner = await screen.findByTestId("chatty-mute-banner");
      expect(banner).toHaveTextContent(`${testCase.expected} sent 12 background alerts — Mute?`);
      expect(banner).not.toHaveTextContent("https://relay.ferryx.dev");
    }
  });

  it("replaces raw relay URL hostLabel on LiveDecision cards with the resolved friendly machine name", async () => {
    const relayHostId = "https://relay.ferryx.dev/host/79b83fa8-5857-4934-9f20-ea220eb946f9";
    const sessionRef = `${relayHostId}:s-live`;
    remoteHostStore.setState((prev) => ({
      ...prev,
      hosts: {
        ...prev.hosts,
        [relayHostId]: {
          hostId: relayHostId,
          machineId: "79b83fa8-5857-4934-9f20-ea220eb946f9",
          displayName: "Mac Studio",
          name: "Mac Studio",
          address: "https://relay.ferryx.dev",
          relayOrigin: "https://relay.ferryx.dev",
          transport: "relay",
          authStatus: "paired",
          online: true,
        },
      },
    }));

    const liveDecision = {
      ...panelSnapshotFixture.decisions[0]!,
      sessionRef,
    };
    const liveSession = {
      ...panelSnapshotFixture.sessions[0]!,
      sessionRef,
      hostId: relayHostId,
      hostLabel: relayHostId,
      state: "blocked" as const,
      stale: false,
      pendingPrompt: liveDecision.prompt,
    };
    const item = makeItem({
      id: "s-live",
      key: { type: "session", hostId: relayHostId, backendSessionId: "s-live" },
      target: { type: "session", hostId: relayHostId, backendSessionId: "s-live", workspaceHint: "ferryx" },
      kind: "approval",
      shelf: "stage",
      title: liveDecision.prompt.question,
      episodeId: liveDecision.prompt.promptId,
    });

    renderInbox({
      snapshot: { ...panelSnapshotFixture, decisions: [liveDecision], sessions: [liveSession] },
      attentionItems: [item],
    });

    const popup = await screen.findByTestId("inbox-popover");
    const card = await within(popup).findByTestId("decision-card");
    expect(card).toHaveTextContent("Mac Studio");
    expect(card).not.toHaveTextContent("https://relay.ferryx.dev");
  });

  it("keeps item title and resolved host label visible when a live decision lacks a screenRevision for LiveDecision", async () => {
    const relayHostId = "https://relay.ferryx.dev/host/79b83fa8-5857-4934-9f20-ea220eb946f9";
    const sessionRef = `${relayHostId}:s-fallback`;
    const barePrompt = {
      ...panelSnapshotFixture.decisions[0]!.prompt,
      screenRevision: null,
    };
    const bareDecision = {
      ...panelSnapshotFixture.decisions[0]!,
      sessionRef,
      prompt: barePrompt,
    };
    const liveSession = {
      ...panelSnapshotFixture.sessions[0]!,
      sessionRef,
      hostId: relayHostId,
      hostLabel: relayHostId,
      state: "blocked" as const,
      stale: false,
      pendingPrompt: barePrompt,
    };
    const item = makeItem({
      id: "s-fallback",
      key: { type: "session", hostId: relayHostId, backendSessionId: "s-fallback" },
      target: { type: "session", hostId: relayHostId, backendSessionId: "s-fallback", workspaceHint: "ferryx" },
      kind: "approval",
      shelf: "stage",
      title: "Claude needs input",
      workspaceLabel: "ferryx",
      worktreeLabel: null,
      promptAction: { type: "toolApproval", toolName: "bash", summary: "bun test" },
    });
    const load = vi.fn(async () => ({
      ...panelSnapshotFixture,
      decisions: [bareDecision],
      sessions: [liveSession],
    }));

    renderInbox({ load, attentionItems: [item] });

    const popup = await screen.findByTestId("inbox-popover");
    await waitFor(() => expect(load).toHaveBeenCalledTimes(1));
    await waitFor(() => expect(within(popup).getByText("Look at the terminal to answer.")).toBeInTheDocument());
    expect(within(popup).queryByTestId("decision-card")).toBeNull();
    expect(within(popup).getByText("Claude needs input")).toBeInTheDocument();
    expect(within(popup).getByTestId("inbox-item-host-label")).toHaveTextContent("Computer 79b8");
  });
});
