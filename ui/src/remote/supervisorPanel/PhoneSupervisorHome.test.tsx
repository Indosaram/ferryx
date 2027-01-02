import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import type { SupervisorChatSurfaceProps } from "../../components/supervisorChat/SupervisorChatSurface";
import type { PanelActions } from "../../lib/supervisorPanel/actions";
import type { PanelSnapshot } from "../../lib/supervisorPanel/contract";
import { panelSnapshotFixture } from "../../lib/supervisorPanel/fixtures";
import { PhoneHomeView, type PhoneHomeViewProps } from "../home/PhoneHomeView";
import { chatInputs, fakeMachine, json, THREAD } from "../supervisorChat/phoneChatTestUtils";
import { PhoneSupervisorHome, type PhoneSupervisorHomeProps } from "./PhoneSupervisorHome";
import { WidePanel } from "./WidePanel";

const surfaceSpy = vi.hoisted(() => ({ props: [] as SupervisorChatSurfaceProps[] }));

vi.mock("../../components/supervisorChat/SupervisorChatSurface", () => ({
  SupervisorChatSurface: (props: SupervisorChatSurfaceProps) => {
    surfaceSpy.props.push(props);
    return (
      <div data-testid="chat-surface" data-thread={props.threadId ?? ""} data-variant={props.variant}>
        {props.headerActions}
        {/* The phone tests read the feed from the props. */}
        {props.variant === "desktop" ? props.banner : null}
        {props.variant === "desktop" ? props.feed?.map((entry) => <div key={entry.key}>{entry.node}</div>) : null}
      </div>
    );
  },
}));

const lastSurface = () => surfaceSpy.props[surfaceSpy.props.length - 1];

const NOW = Date.UTC(2026, 10, 2, 14, 17, 0);

function actionsMock(overrides: Partial<PanelActions> = {}): PanelActions {
  return {
    answer: vi.fn(async () => ({ ok: true }) as const),
    setPaused: vi.fn(async () => ({ ok: true }) as const),
    setLanePaused: vi.fn(async () => ({ ok: true }) as const),
    converse: vi.fn(async () => ({ ok: true }) as const),
    stop: vi.fn(async () => ({ ok: true }) as const),
    undo: vi.fn(async () => ({ ok: true }) as const),
    turnOn: vi.fn(async () => ({ ok: true }) as const),
    openSession: vi.fn(),
    ...overrides,
  };
}

function props(overrides: Partial<PhoneSupervisorHomeProps> = {}): PhoneSupervisorHomeProps {
  return {
    state: { kind: "ready", snapshot: panelSnapshotFixture },
    now: NOW,
    actions: actionsMock(),
    onRefresh: vi.fn(),
    ...overrides,
  };
}

function renderHome(overrides: Partial<PhoneSupervisorHomeProps> = {}) {
  const p = props(overrides);
  return { props: p, ...render(<PhoneSupervisorHome {...p} />) };
}

afterEach(() => {
  cleanup();
  surfaceSpy.props.length = 0;
});

describe("PhoneSupervisorHome (v10 iOS-native redesign)", () => {
  it("lists only the work that stopped, with its stop line", () => {
    const item = { runState: "paused" as const, origin: "owner" as const, doneMeans: [], detail: null, updatedAtMs: NOW };
    const work = [
      { ...item, goalId: "moving", title: "Moving goal" },
      { ...item, goalId: "held", title: "Held goal", blocks: [{ kind: "owner_pause", releaser: "owner", sinceMs: NOW, actions: ["resume"] }] },
    ];
    renderHome({ state: { kind: "ready", snapshot: { ...panelSnapshotFixture, work } } });

    const rows = screen.getAllByTestId("work-row");
    expect(rows).toHaveLength(1);
    expect(rows[0]).toHaveTextContent("Held goal");
    expect(within(rows[0]).getByTestId("stop-reason-line")).toHaveTextContent("you paused it");
  });

  it("shows one decision card at a time in the prompt's order, with a pager that says where you are", () => {
    renderHome();
    const cards = screen.getAllByTestId("decision-card");
    expect(cards).toHaveLength(1);
    const options = within(cards[0]).getAllByRole("button").filter((b) => b.hasAttribute("data-recommended"));
    expect(options.map((option) => option.getAttribute("data-option-number"))).toEqual(["1", "2"]);
    expect(options.filter((option) => option.getAttribute("data-recommended") === "true")).toHaveLength(1);
    expect(screen.getByTestId("decision-pager")).toHaveTextContent("Question 1 of 2");

    fireEvent.click(screen.getByRole("button", { name: "Next question" }));
    expect(screen.getByRole("article", { name: "Decision for Roblox build" })).toBeInTheDocument();
    expect(screen.getByTestId("decision-pager")).toHaveTextContent("Question 2 of 2");
  });

  it("keeps the question being read when an earlier one is answered elsewhere", () => {
    const { rerender, props: p } = renderHome();
    fireEvent.click(screen.getByRole("button", { name: "Next question" }));
    const [first, second, ...rest] = panelSnapshotFixture.decisions;
    const reordered = { ...panelSnapshotFixture, decisions: [second, first, ...rest] };
    rerender(<PhoneSupervisorHome {...p} state={{ kind: "ready", snapshot: reordered }} />);
    expect(screen.getByRole("article", { name: "Decision for Roblox build" })).toBeInTheDocument();
    rerender(<PhoneSupervisorHome {...p} state={{ kind: "ready", snapshot: { ...panelSnapshotFixture, decisions: [second, ...rest] } }} />);
    expect(screen.getByRole("article", { name: "Decision for Roblox build" })).toBeInTheDocument();
  });

  it("moves between questions with a horizontal swipe, not a vertical scroll", () => {
    renderHome();
    const area = screen.getByTestId("decision-swipe-area");
    fireEvent.touchStart(area, { touches: [{ clientX: 300, clientY: 200 }] });
    fireEvent.touchEnd(area, { changedTouches: [{ clientX: 290, clientY: 40 }] });
    expect(screen.getByRole("article", { name: "Decision for Fix relay reconnect" })).toBeInTheDocument();
    fireEvent.touchStart(area, { touches: [{ clientX: 300, clientY: 200 }] });
    fireEvent.touchEnd(area, { changedTouches: [{ clientX: 120, clientY: 210 }] });
    expect(screen.getByRole("article", { name: "Decision for Roblox build" })).toBeInTheDocument();
    fireEvent.touchStart(screen.getByTestId("decision-swipe-area"), { touches: [{ clientX: 100, clientY: 200 }] });
    fireEvent.touchEnd(screen.getByTestId("decision-swipe-area"), { changedTouches: [{ clientX: 300, clientY: 200 }] });
    expect(screen.getByRole("article", { name: "Decision for Fix relay reconnect" })).toBeInTheDocument();
  });

  it("pins a composer above the tab bar that talks to the supervisor", async () => {
    const actions = actionsMock({ converse: vi.fn(async () => ({ ok: true, reply: { text: "Sure.", evidence: [] } }) as const) });
    renderHome({ actions });
    const composer = screen.getByTestId("phone-panel-composer");
    const input = within(composer).getByRole("textbox", { name: "Tell the supervisor anything" });
    fireEvent.change(input, { target: { value: "how is it going", selectionStart: 15 } });
    await act(async () => fireEvent.click(within(composer).getByRole("button", { name: "Send" })));
    expect(actions.converse).toHaveBeenCalledWith("how is it going", []);
    expect(await within(composer).findByTestId("supervisor-reply")).toHaveTextContent("Sure.");
    expect(screen.getByTestId("supervisor-call")).toBeInTheDocument();
  });

  it("previews the running sessions on home", () => {
    renderHome();
    const preview = screen.getByTestId("phone-running-preview");
    expect(within(preview).getAllByTestId("session-row").length).toBeGreaterThan(0);
    expect(within(preview).getAllByTestId("session-row").length).toBeLessThanOrEqual(3);
  });

  it("opens the conversation as its own screen when there is one", () => {
    const transcript = {
      messages: [{ id: 1, role: "supervisor" as const, text: "Relay is green.", evidence: [], requestId: "r", createdAtMs: NOW }],
      refresh: vi.fn(async () => undefined),
      exportFile: vi.fn(),
    };
    renderHome({ transcript });
    fireEvent.click(screen.getByTestId("phone-supervisor-open-conversation"));
    expect(screen.getByRole("heading", { level: 1, name: "Conversation" })).toBeInTheDocument();
    expect(screen.getByTestId("transcript-row")).toHaveTextContent("Relay is green.");
  });

  it("gives each subview a history entry, so the back gesture returns home", async () => {
    renderHome();
    const before = window.history.length;
    fireEvent.click(screen.getByTestId("phone-supervisor-open-rules"));
    expect(window.history.length).toBe(before + 1);
    await act(async () => {
      window.dispatchEvent(new PopStateEvent("popstate", { state: null }));
    });
    expect(screen.getByTestId("phone-supervisor-home")).toHaveAttribute("data-subview", "home");
  });

  it("keeps the app's settings behind the profile button, apart from the supervisor's actions", () => {
    const onOpenAccount = vi.fn();
    const onOpenAppearance = vi.fn();
    renderHome({ onOpenAccount, onOpenAppearance, onStartSession: vi.fn() });
    fireEvent.click(screen.getByTestId("phone-supervisor-more"));
    expect(screen.getAllByRole("menuitem").map((item) => item.textContent)).toEqual(["Pause supervisor", "New session"]);
    fireEvent.keyDown(document, { key: "Escape" });
    fireEvent.click(screen.getByTestId("phone-profile-menu"));
    expect(screen.getAllByRole("menuitem").map((item) => item.textContent)).toEqual(["Appearance", "Account"]);
    fireEvent.click(screen.getByTestId("account-open"));
    expect(onOpenAccount).toHaveBeenCalled();
  });

  it("answers with the prompt's id and screen revision, then re-enables the buttons", async () => {
    const actions = actionsMock();
    renderHome({ actions });
    const card = screen.getByRole("article", { name: "Decision for Fix relay reconnect" });
    await act(async () => fireEvent.click(within(card).getByRole("button", { name: "Allow" })));
    expect(actions.answer).not.toHaveBeenCalled();
    await act(async () => fireEvent.click(within(card).getByRole("button", { name: "Send now" })));
    expect(actions.answer).toHaveBeenCalledWith(
      { sessionRef: "mac:relay", promptId: "prompt-relay-1", screenRevision: "rev-relay-41" },
      0,
    );
    expect(within(card).getByRole("button", { name: "Allow" })).toBeEnabled();
  });

  it("shows the refusal message inside the card when answering fails", async () => {
    const actions = actionsMock({
      answer: vi.fn(async () => ({ ok: false, stale: false, message: "This phone can only view the panel." }) as const),
    });
    renderHome({ actions });
    const card = screen.getByTestId("decision-card");
    await act(async () =>
      fireEvent.click(within(card).getAllByRole("button").find((b) => b.getAttribute("data-recommended") === "true")!),
    );
    await act(async () => fireEvent.click(within(card).getByRole("button", { name: "Send now" })));
    expect(within(card).getByRole("alert")).toHaveTextContent("only view");
  });

  it("opens the existing session view when a decision header is tapped", () => {
    const { props: p } = renderHome();
    fireEvent.click(screen.getByRole("button", { name: "Open Fix relay reconnect terminal" }));
    expect(p.actions.openSession).toHaveBeenCalledWith("mac:relay");
  });

  it("opens the All sessions subview, filters by status, and opens a session on tap", () => {
    const { props: p } = renderHome();
    fireEvent.click(screen.getByTestId("phone-supervisor-open-sessions"));
    expect(screen.getByRole("heading", { name: "All sessions" })).toBeInTheDocument();
    expect(screen.getAllByTestId("session-row")).toHaveLength(5);

    fireEvent.click(screen.getByRole("tab", { name: /Waiting/ }));
    expect(screen.getAllByTestId("session-row")).toHaveLength(2);

    fireEvent.click(screen.getByRole("tab", { name: /All/ }));
    const row = screen.getAllByTestId("session-row").find((item) => item.textContent?.includes("Release notes for 11.2"))!;
    fireEvent.click(row);
    expect(p.actions.openSession).toHaveBeenCalledWith("omarchy:notes");
  });

  it("renders an unknown session state as Idle with 'status unknown' in All sessions", () => {
    const snapshot: PanelSnapshot = {
      ...panelSnapshotFixture,
      decisions: [],
      handling: [],
      sessions: [{ ...panelSnapshotFixture.sessions[4], sessionRef: "mac:odd", state: "unknown" }],
    };
    renderHome({ state: { kind: "ready", snapshot } });
    fireEvent.click(screen.getByTestId("phone-supervisor-open-sessions"));
    const row = screen.getByTestId("session-row");
    expect(row).toHaveAttribute("data-state", "idle");
    expect(row).toHaveTextContent("status unknown");
  });

  it("opens Done automatically, stops retrying items, shows basis & Unverified, and undoes by id", async () => {
    const entry = { ...panelSnapshotFixture.log[0], evidence: [] };
    const actions = actionsMock();
    renderHome({
      actions,
      state: { kind: "ready", snapshot: { ...panelSnapshotFixture, log: [entry] } },
    });
    fireEvent.click(screen.getByTestId("phone-supervisor-open-activity"));
    expect(screen.getByRole("heading", { name: "Done automatically today" })).toBeInTheDocument();
    expect(screen.getByText("Unverified")).toBeInTheDocument();
    expect(screen.getByText(/You picked the stable tag the last 4 times/)).toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "Stop Windows installer tests" }));
    expect(actions.stop).not.toHaveBeenCalled();
    await act(async () => fireEvent.click(screen.getByRole("button", { name: "Stop Windows installer tests now" })));
    expect(actions.stop).toHaveBeenCalledWith("win:wintests");

    await act(async () =>
      fireEvent.click(screen.getByRole("button", { name: "Undo: Answered Release notes: v2026.1102.1" })),
    );
    expect(actions.undo).toHaveBeenCalledWith(4);
    expect(screen.getByTestId("supervisor-panel-notice")).toHaveTextContent("Undone: Answered Release notes");
  });

  it("opens Rules subview with toggle switches and dispatches rule changes via converse", async () => {
    const actions = actionsMock();
    renderHome({ actions });
    fireEvent.click(screen.getByTestId("phone-supervisor-open-rules"));
    expect(screen.getByRole("heading", { name: "Rules" })).toBeInTheDocument();
    const toggle = screen.getByRole("switch", { name: "Retry server errors" });
    expect(toggle).toHaveAttribute("aria-checked", "true");
    await act(async () => fireEvent.click(toggle));
    expect(actions.converse).toHaveBeenCalledWith(expect.stringContaining("retrying upstream server errors"), []);
  });

  it("toggles pause from the header more menu", async () => {
    const { props: p } = renderHome();
    fireEvent.click(screen.getByTestId("phone-supervisor-more"));
    await act(async () => fireEvent.click(screen.getByRole("menuitem", { name: "Pause supervisor" })));
    expect(p.actions.setPaused).toHaveBeenCalledWith(true);
  });

  it("keeps every control on home at least 44px tall", () => {
    renderHome();
    for (const button of screen.getAllByRole("button")) {
      expect(button.className).toMatch(/min-h-11|min-h-12|min-h-\[54px\]|h-11|size-11/);
    }
  });

  it("shows a setup card instead of the panel when setup is required, and turns it on", async () => {
    const { props: p } = renderHome({
      state: { kind: "ready", snapshot: { ...panelSnapshotFixture, setupRequired: true } },
      computerLabel: "maho-win",
    });
    expect(screen.getByTestId("setup-card")).toHaveTextContent("maho-win");
    expect(screen.queryByTestId("decision-card")).toBeNull();
    await act(async () => fireEvent.click(screen.getByRole("button", { name: "Turn on" })));
    expect(p.actions.turnOn).toHaveBeenCalled();
  });

  it("suppresses the setup card and zero-session subtitle when standby already accounts for the offline holder", () => {
    renderHome({
      state: { kind: "ready", snapshot: { ...panelSnapshotFixture, setupRequired: true } },
      notices: [{ key: "unpaired:laptop", body: <p data-testid="standby-lease-stub">Standby</p> }],
      suppressSetupCard: true,
    });
    expect(screen.getByTestId("standby-lease-stub")).toBeInTheDocument();
    expect(screen.queryByTestId("setup-card")).toBeNull();
    expect(screen.queryByText(/Watching 0 sessions/)).toBeNull();
  });

  it("shows the loading state, and only a spinner while the panel is out of touch", () => {
    const { unmount } = renderHome({ state: { kind: "loading" } });
    expect(screen.getByTestId("phone-panel-loading")).toBeInTheDocument();
    unmount();
    renderHome({ state: { kind: "reconnecting" } });
    expect(screen.getByTestId("supervisor-reconnecting")).toHaveTextContent("Reconnecting…");
    expect(screen.queryByRole("alert")).toBeNull();
    expect(screen.queryByRole("button", { name: "Try again" })).toBeNull();
  });

  it("renders the bottom Supervisor | Worktrees tab bar with pending decision badge in PhoneHomeView", () => {
    const onSelectTab = vi.fn();
    const view: PhoneHomeViewProps = {
      panel: props(),
      destination: "supervisor",
      onSelectTab,
      worktrees: <div data-testid="worktrees-slot" />,
    };
    render(<PhoneHomeView {...view} />);
    expect(screen.getByTestId("phone-home-nav")).toBeInTheDocument();
    expect(screen.getByTestId("phone-home-nav-supervisor-badge")).toHaveTextContent("2");
    fireEvent.click(screen.getByTestId("phone-panel-start-session"));
    expect(onSelectTab).toHaveBeenCalledWith("worktrees");
  });

  it("shows only the supervisor chat on home, docks decisions in the shelf, and hides double header in a thread", async () => {
    const holder = fakeMachine("mach-holder", "Studio", {
      "GET /api/v1/supervisor/chat/threads/thr-123": () => json(200, { thread: THREAD, turns: [], children: [] }),
    });
    renderHome({ chat: chatInputs([holder], "mach-holder"), chatThreadId: "thr-123" });
    const panel = screen.getByTestId("phone-chat-panel");
    expect(panel).toHaveAttribute("data-variant", "phone");
    expect(within(panel).getByTestId("chat-surface")).toHaveAttribute("data-thread", "thr-123");
    expect(within(panel).queryByTestId("phone-chat-route")).toBeNull();
    // Active mobile thread hides PhoneHomeHeader so only the chat header renders (no double header).
    expect(screen.queryByTestId("phone-home-header")).toBeNull();
    // Pending decisions route to DockedDecisionShelf (decisionItems), never into the scrollable feed.
    expect(lastSurface()?.decisionItems).toHaveLength(2);
    expect((lastSurface()?.feed ?? []).some((entry) => entry.key.startsWith("decision:"))).toBe(false);
    for (const button of within(panel).getAllByRole("button")) {
      expect(button.className).toMatch(/min-h-11/);
    }
    expect(screen.queryByRole("button", { name: /move/i })).toBeNull();

    // Returning to the thread list restores PhoneHomeHeader cleanly.
    act(() => lastSurface()?.onThreadChange?.(null));
    expect(screen.getByTestId("phone-home-header")).toBeInTheDocument();
  });

  it("names the computers it does not supervise as a supervisor message", () => {
    renderHome({
      state: { kind: "ready", snapshot: { ...panelSnapshotFixture, unsupervisedHosts: ["Lab"] } },
      chat: chatInputs([fakeMachine("mach-holder", "Studio", {})], "mach-holder"),
    });
    const entry = lastSurface()?.feed?.find((item) => item.key === "notice:unsupervised");
    render(<>{entry?.node}</>);
    expect(screen.getByTestId("supervisor-notice")).toHaveTextContent("Lab");
  });

  it("shows only the spinner, and no message about it, when the chat owns the screen", () => {
    renderHome({
      state: { kind: "reconnecting" },
      chat: chatInputs([fakeMachine("mach-holder", "Studio", {})], "mach-holder"),
    });
    expect(screen.getByTestId("supervisor-reconnecting")).toBeInTheDocument();
    expect(screen.queryAllByTestId("chat-feed-event")).toHaveLength(0);
    expect(screen.queryByRole("button", { name: "Try again" })).toBeNull();
    expect(screen.getByTestId("phone-supervisor-home").textContent).not.toMatch(/Studio|reach|offline/i);
  });

  it("shows a single desktop-density supervisor chat in the wide panel with decisions docked and no legacy PanelSurface", () => {
    render(
      <WidePanel
        state={{ kind: "ready", snapshot: panelSnapshotFixture }}
        now={NOW}
        actions={actionsMock()}
        chat={chatInputs([fakeMachine("mach-holder", "Studio", {})], "mach-holder")}
        chatThreadId="thr-9"
      />,
    );
    const panel = screen.getByTestId("phone-chat-panel");
    expect(panel).toHaveAttribute("data-variant", "wide");
    expect(within(panel).getByTestId("chat-surface")).toHaveAttribute("data-thread", "thr-9");
    expect(within(panel).getByTestId("chat-surface")).toHaveAttribute("data-variant", "desktop");
    expect(screen.queryByTestId("supervisor-panel-surface")).toBeNull();
    expect(screen.queryByRole("textbox", { name: "Tell the supervisor anything" })).toBeNull();
    expect(screen.queryByTestId("phone-chat-open-memory")).toBeNull();
    expect(lastSurface()?.decisionItems).toHaveLength(2);
  });

  it("names the computers it does not supervise in the wide chat", () => {
    render(
      <WidePanel
        state={{ kind: "ready", snapshot: { ...panelSnapshotFixture, unsupervisedHosts: ["Lab"] } }}
        now={NOW}
        actions={actionsMock()}
        chat={chatInputs([fakeMachine("mach-holder", "Studio", {})], "mach-holder")}
      />,
    );
    expect(within(screen.getByTestId("chat-surface")).getByTestId("unsupervised-notice")).toHaveTextContent("Lab");
  });

  it("shows what waits, stops, undoes, pauses and resumes from the wide chat", async () => {
    const actions = actionsMock({ undo: vi.fn(async () => ({ ok: false, stale: false, message: "It was already reopened." }) as const) });
    const wide = (paused: boolean) => (
      <WidePanel
        state={{
          kind: "ready",
          snapshot: {
            ...panelSnapshotFixture,
            paused,
            decisions: [],
            sessions: panelSnapshotFixture.sessions.map((session) =>
              session.sessionRef === "mac:relay" ? { ...session, pendingPrompt: null } : session,
            ),
          },
        }}
        now={NOW}
        actions={actions}
        chat={chatInputs([fakeMachine("mach-holder", "Studio", {})], "mach-holder")}
      />
    );
    const view = render(wide(false));
    const waiting = screen.getByRole("article", { name: "Fix relay reconnect is waiting" });
    fireEvent.click(within(waiting).getByRole("button", { name: "Open Fix relay reconnect terminal" }));
    expect(actions.openSession).toHaveBeenCalledWith("mac:relay");

    fireEvent.click(screen.getByRole("button", { name: "Stop Windows installer tests" }));
    await act(async () => fireEvent.click(screen.getByRole("button", { name: "Stop Windows installer tests now" })));
    await waitFor(() => expect(actions.stop).toHaveBeenCalledWith("win:wintests"));

    await act(async () => fireEvent.click(screen.getByRole("button", { name: /^Undo/ })));
    expect(actions.undo).toHaveBeenCalledWith(4);
    expect(screen.getByTestId("supervisor-panel-error")).toHaveTextContent("It was already reopened.");

    expect(screen.queryByRole("button", { name: "Resume" })).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "More supervisor actions" }));
    await act(async () => fireEvent.click(screen.getByRole("menuitem", { name: "Pause supervisor" })));
    expect(actions.setPaused).toHaveBeenLastCalledWith(true);
    view.rerender(wide(true));
    await act(async () => fireEvent.click(screen.getByRole("button", { name: "Resume" })));
    expect(actions.setPaused).toHaveBeenLastCalledWith(false);
  });

  it("lists only the stopped goals on the wide panel, with their stop line", () => {
    const item = { runState: "paused" as const, origin: "owner" as const, doneMeans: [], detail: null, updatedAtMs: NOW };
    const work = [
      { ...item, goalId: "moving", title: "Moving goal" },
      { ...item, goalId: "held", title: "Held goal", blocks: [{ kind: "owner_pause", releaser: "owner", sinceMs: NOW, actions: ["resume"] }] },
    ];
    render(<WidePanel state={{ kind: "ready", snapshot: { ...panelSnapshotFixture, work } }} now={NOW} actions={actionsMock()} />);

    const rows = screen.getAllByTestId("work-row");
    expect(rows).toHaveLength(1);
    expect(within(rows[0]).getByTestId("stop-reason-line")).toHaveTextContent("you paused it");
  });

  it("keeps the setup card in WidePanel when setupRequired is true even with chat configured", () => {
    render(
      <WidePanel
        state={{ kind: "ready", snapshot: { ...panelSnapshotFixture, setupRequired: true } }}
        now={NOW}
        actions={actionsMock()}
        computerLabel="Studio"
        chat={chatInputs([fakeMachine("mach-holder", "Studio", {})], "mach-holder")}
      />,
    );
    expect(screen.getByTestId("setup-card")).toHaveTextContent("Studio");
    expect(screen.queryByTestId("phone-chat-panel")).toBeNull();
  });

  it("shows only the spinner on the wide panel while it is out of touch", () => {
    render(<WidePanel state={{ kind: "reconnecting" }} now={NOW} actions={actionsMock()} />);
    expect(screen.getByTestId("supervisor-reconnecting")).toBeInTheDocument();
    expect(screen.queryByTestId("wide-panel-status")).toBeNull();
  });
});
