import { act, cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import type { PanelActions } from "../../lib/supervisorPanel/actions";
import type { PanelSnapshot } from "../../lib/supervisorPanel/contract";
import { panelSnapshotFixture } from "../../lib/supervisorPanel/fixtures";
import { PhoneHomeView, type PhoneHomeViewProps } from "../home/PhoneHomeView";
import { PhoneSupervisorHome, type PhoneSupervisorHomeProps } from "./PhoneSupervisorHome";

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

afterEach(cleanup);

describe("PhoneSupervisorHome (v10 iOS-native redesign)", () => {
  it("shows one decision card at a time with recommended option first and a pager for the rest", () => {
    renderHome();
    const cards = screen.getAllByTestId("decision-card");
    expect(cards).toHaveLength(1);
    const options = within(cards[0]).getAllByRole("button").filter((b) => b.hasAttribute("data-recommended"));
    expect(options[0]).toHaveAttribute("data-recommended", "true");
    expect(options.slice(1).every((option) => option.getAttribute("data-recommended") === "false")).toBe(true);
    expect(screen.getByTestId("supervisor-status-line")).toHaveTextContent("2 questions for you");
    expect(screen.getByTestId("decision-pager")).toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "Next question" }));
    expect(screen.getByRole("article", { name: "Decision for Roblox build" })).toBeInTheDocument();
  });

  it("omits the permanent bottom composer on the Supervisor home screen", () => {
    renderHome();
    expect(screen.queryByTestId("phone-panel-composer")).toBeNull();
    expect(screen.getByTestId("supervisor-call")).toBeInTheDocument();
  });

  it("answers with the prompt's id and screen revision, then re-enables the buttons", async () => {
    const actions = actionsMock();
    renderHome({ actions });
    const card = screen.getByRole("article", { name: "Decision for Fix relay reconnect" });
    await act(async () => fireEvent.click(within(card).getByRole("button", { name: "Allow" })));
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
      fireEvent.click(within(card).getAllByRole("button").find((b) => b.hasAttribute("data-recommended"))!),
    );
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
    expect(screen.getByRole("heading", { name: "Done automatically" })).toBeInTheDocument();
    expect(screen.getByText("Unverified")).toBeInTheDocument();
    expect(screen.getByText(/You picked the stable tag the last 4 times/)).toBeInTheDocument();

    await act(async () => fireEvent.click(screen.getByRole("button", { name: "Stop Windows installer tests" })));
    expect(actions.stop).toHaveBeenCalledWith("win:wintests");

    await act(async () =>
      fireEvent.click(screen.getByRole("button", { name: "Undo: Answered Release notes: v2026.1102.1" })),
    );
    expect(actions.undo).toHaveBeenCalledWith(4);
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
      lease: <div data-testid="standby-lease-stub">Standby</div>,
      suppressSetupCard: true,
    });
    expect(screen.getByTestId("standby-lease-stub")).toBeInTheDocument();
    expect(screen.queryByTestId("setup-card")).toBeNull();
    expect(screen.queryByText(/Watching 0 sessions/)).toBeNull();
  });

  it("shows the loading and error states with the pull hint", () => {
    const { unmount } = renderHome({ state: { kind: "loading" } });
    expect(screen.getByTestId("phone-panel-loading")).toBeInTheDocument();
    unmount();
    renderHome({ state: { kind: "error", message: "Couldn't read the supervisor panel." } });
    expect(screen.getByTestId("phone-panel-error")).toHaveTextContent("Pull down to try again.");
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
});
