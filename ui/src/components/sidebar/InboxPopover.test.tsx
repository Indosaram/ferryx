import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import { panelSnapshotFixture } from "../../lib/supervisorPanel/fixtures";
import type { PanelEvent, PanelSnapshot } from "../../lib/supervisorPanel/contract";
import type { PanelActions } from "../../lib/supervisorPanel/actions";
import { emptyPanelSnapshot } from "../../lib/supervisorPanel/emptySnapshot";
import { selectUnifiedInboxItems } from "../../lib/attentionProjection";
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
    const load = vi.fn(async () => ({ ...panelSnapshotFixture, decisions: [], sessions: [] }));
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
});

describe("InboxPopover age tick while the window is hidden", () => {
  let visibility: DocumentVisibilityState = "visible";

  /** Flips the page's visibility the way a minimize or restore does, then announces it. */
  function setVisibility(state: DocumentVisibilityState) {
    visibility = state;
    Object.defineProperty(document, "visibilityState", { configurable: true, get: () => visibility });
    Object.defineProperty(document, "hidden", { configurable: true, get: () => visibility === "hidden" });
    document.dispatchEvent(new Event("visibilitychange"));
  }

  function resetVisibility() {
    visibility = "visible";
    Reflect.deleteProperty(document, "visibilityState");
    Reflect.deleteProperty(document, "hidden");
  }

  /** Records `visibilitychange` listeners so a test can prove unmount removed every one it added. */
  function trackVisibilityListeners() {
    const add = vi.spyOn(document, "addEventListener");
    const remove = vi.spyOn(document, "removeEventListener");
    const listeners = (calls: ReadonlyArray<readonly unknown[]>) =>
      calls.filter(([type]) => type === "visibilitychange").map(([, listener]) => listener);
    return {
      added: () => listeners(add.mock.calls).length,
      live: () => {
        const removed = new Set(listeners(remove.mock.calls));
        return listeners(add.mock.calls).filter((listener) => !removed.has(listener));
      },
    };
  }

  afterEach(() => {
    resetVisibility();
    vi.restoreAllMocks();
    vi.useRealTimers();
  });

  async function mountWithClock() {
    vi.useFakeTimers();
    vi.setSystemTime(Date.UTC(2026, 10, 2, 14, 17, 0));
    // The popover reads the clock only for its age tick, so the mock counts ticks.
    const now = vi.fn(() => Date.now());
    const view = render(
      <InboxPopover
        onClose={vi.fn()}
        onFocusSession={vi.fn()}
        load={async () => panelSnapshotFixture}
        subscribe={feed().subscribe}
        actionsFor={() => actions()}
        now={now}
      />,
    );
    await act(async () => {
      await vi.advanceTimersByTimeAsync(0);
    });
    now.mockClear();
    return { now, ...view };
  }

  it("does not tick while hidden and refreshes at once on reveal", async () => {
    const { now } = await mountWithClock();
    act(() => vi.advanceTimersByTime(30_000));
    expect(now).toHaveBeenCalledTimes(1);

    act(() => setVisibility("hidden"));
    expect(document.hidden).toBe(true);
    now.mockClear();
    act(() => vi.advanceTimersByTime(60_000));
    expect(now).not.toHaveBeenCalled();

    act(() => setVisibility("visible"));
    expect(now).toHaveBeenCalledTimes(1);
    act(() => vi.advanceTimersByTime(30_000));
    expect(now).toHaveBeenCalledTimes(2);
  });

  it("stops ticking and drops its visibility listener on unmount", async () => {
    const listeners = trackVisibilityListeners();
    const { now, unmount } = await mountWithClock();
    expect(listeners.added()).toBeGreaterThan(0);

    unmount();
    expect(listeners.live()).toEqual([]);
    act(() => setVisibility("hidden"));
    act(() => setVisibility("visible"));
    act(() => vi.advanceTimersByTime(60_000));
    expect(now).not.toHaveBeenCalled();
  });
});
