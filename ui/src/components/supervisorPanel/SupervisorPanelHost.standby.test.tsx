import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import { EMPTY_SNAPSHOT, getLastPanelSnapshot, resetLastUnifiedSupervisorForTest, setSupervisorSnapshotForTest } from "../../lib/supervisor";
import { normalizeSnapshot, type SupervisorHubState } from "../../lib/supervisorModel";
import type { PanelActions } from "../../lib/supervisorPanel/actions";
import type { PanelEvent, PanelSnapshot, WorkItem } from "../../lib/supervisorPanel/contract";
import { panelSnapshotFixture } from "../../lib/supervisorPanel/fixtures";
import { createSupervisorChatClient } from "../../lib/supervisorChat";
import { paneHolder } from "../../lib/supervisorPaneFake";
import { RECONNECT_RETRY_MS } from "../../lib/supervisorConnection";
import { SupervisorPanelHost, watchClientLostWrites, type SupervisorPanelHostProps } from "./SupervisorPanelHost";
import type { SupervisorCallResult, UnifiedSupervisorClient } from "../../lib/unifiedSupervisor";

afterEach(() => {
  cleanup();
  resetLastUnifiedSupervisorForTest();
  act(() => setSupervisorSnapshotForTest(EMPTY_SNAPSHOT));
});

const NOW = Date.UTC(2026, 11, 13, 9, 30, 0);
const HOLDER = "MacBook Pro";
const LAYOUTS = ["workspace", "sidebar"] as const;
type Layout = (typeof LAYOUTS)[number];

const WORK: WorkItem[] = [
  { goalId: "goal-docs", title: "Write the standby docs", runState: "running", origin: "owner", doneMeans: [], detail: null, updatedAtMs: NOW },
];
const HOLDER_PANEL: PanelSnapshot = { ...panelSnapshotFixture, work: WORK };

function standbyHub(overrides: Partial<SupervisorHubState> = {}): SupervisorHubState {
  return {
    available: true,
    running: false,
    role: "standby",
    holderMachineId: "pro",
    holderLabel: HOLDER,
    holderPaired: true,
    holderPairing: "paired",
    holderView: { reachedAtMs: NOW - 60_000, error: null },
    adoptable: [{ goalId: "goal-old", title: "Old goal", supervisorId: "sup-air", fromMachine: "Air" }],
    ...overrides,
  };
}

function setHub(hub: SupervisorHubState) {
  act(() => setSupervisorSnapshotForTest({ ...EMPTY_SNAPSHOT, hub }));
}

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

function renderHost(layout: Layout, extra: Partial<SupervisorPanelHostProps> = {}, overrides: Partial<PanelActions> = {}) {
  const actions = actionsMock(overrides);
  const onFocusSession = vi.fn();
  const load = vi.fn(() => Promise.resolve(HOLDER_PANEL));
  const refreshHub = vi.fn(async () => undefined);
  const adoptArchived = vi.fn(async () => ({ kind: "ok" as const, value: {} }));
  const handlers: Array<(event: PanelEvent) => void> = [];
  render(
    <SupervisorPanelHost
      onFocusSession={onFocusSession}
      load={load}
      subscribe={(handler) => {
        handlers.push(handler);
        return Promise.resolve(() => undefined);
      }}
      actionsFor={({ openSession }) => ({ ...actions, openSession })}
      now={() => NOW}
      loadTranscript={async (cursor) => ({ messages: [], nextCursor: cursor, hasMore: false })}
      loadPrs={async () => ({ prs: [], outage: null, refreshedAtMs: NOW })}
      refreshHub={refreshHub}
      adoptArchived={adoptArchived}
      layout={layout}
      {...(layout === "workspace" ? { chatClient: createSupervisorChatClient(paneHolder().transport) } : {})}
      {...extra}
    />,
  );
  return { actions, onFocusSession, load, refreshHub, adoptArchived, handlers };
}

const spinner = () => screen.queryAllByTestId("supervisor-reconnecting");
/** Nothing on screen says where the supervisor runs, that it cannot be reached, or asks to try again. */
function expectOnlySpinner() {
  expect(spinner().length).toBeGreaterThan(0);
  expect(document.body.textContent).not.toMatch(/MacBook Pro|Mac mini|unreachable|can't reach|couldn't read|not paired|runs on/i);
  expect(screen.queryByRole("button", { name: "Try again" })).toBeNull();
}
// The removed manual move, built by concatenation so a search for it finds only real code.
const MOVE_LABEL = ["Move", "supervisor", "here"].join(" ");
const MOVE_TEST_ID = ["supervisor", "move", "here"].join("-");
const UNREACHABLE: SupervisorHubState["holderView"] = { reachedAtMs: NOW - 300_000, error: { code: "SUPERVISOR_UNAVAILABLE", message: "" } };

const composer = () => screen.getByRole("textbox", { name: "Tell the supervisor anything" });
// The supervisor chat is the ordinary pane chat; its composer is the pane chat's message box.
const chatComposer = () => screen.getByTestId("chat-composer-textarea");

/** The workspace is the chat; the holder's work list sits in its Details sheet. */
async function openWorkspaceDetails() {
  // The header is there while the panel loads and is drawn again with the chat.
  await screen.findByTestId("chat-composer-textarea");
  fireEvent.click(screen.getByTestId("supervisor-details-toggle"));
  return within(screen.getByTestId("supervisor-details")).findAllByTestId("work-row");
}

describe("SupervisorPanelHost on a standby paired to the holder", () => {
  it("renders the holder's work list and chat in the workspace, without saying where it runs", async () => {
    setHub(standbyHub());
    renderHost("workspace");
    expect(await openWorkspaceDetails()).toHaveLength(1);
    expect(chatComposer()).toBeEnabled();
    expect(screen.queryByTestId("supervisor-standby")).toBeNull();
    await waitFor(() => expect(spinner()).toHaveLength(0));
    expect(document.body.textContent).not.toContain(HOLDER);
  });

  it("keeps Adopt in the workspace overflow menu, runs it, and offers no move", async () => {
    setHub(standbyHub());
    const { adoptArchived, actions } = renderHost("workspace");
    await openWorkspaceDetails();
    fireEvent.click(screen.getByRole("button", { name: "More supervisor actions" }));
    expect(screen.queryByRole("menuitem", { name: MOVE_LABEL })).toBeNull();
    expect(screen.queryByTestId(MOVE_TEST_ID)).toBeNull();
    await act(async () => fireEvent.click(screen.getByRole("menuitem", { name: "Adopt Old goal" })));
    expect(adoptArchived).toHaveBeenCalledWith(["goal-old"]);
    fireEvent.click(screen.getByRole("button", { name: "More supervisor actions" }));
    await act(async () => fireEvent.click(screen.getByRole("menuitem", { name: "Pause supervisor" })));
    expect(actions.setPaused).toHaveBeenCalledWith(true);
  });

  it("renders the compact panel in the sidebar with a working Adopt row, no move", async () => {
    setHub(standbyHub());
    const { adoptArchived, onFocusSession } = renderHost("sidebar");
    expect(await screen.findAllByTestId("decision-card")).toHaveLength(2);
    expect(composer()).toBeEnabled();
    expect(screen.queryByTestId("desktop-supervisor-workspace")).toBeNull();
    expect(screen.queryByTestId("supervisor-standby")).toBeNull();
    const row = screen.getByTestId("supervisor-holder-actions");
    expect(within(row).queryByRole("button", { name: MOVE_LABEL })).toBeNull();
    expect(screen.queryByTestId(MOVE_TEST_ID)).toBeNull();
    await act(async () => fireEvent.click(within(row).getByRole("button", { name: "Adopt Old goal" })));
    expect(adoptArchived).toHaveBeenCalledWith(["goal-old"]);
    // A pane the holder lists for this computer opens the local pane.
    fireEvent.click(within(screen.getByRole("region", { name: "Sessions" })).getByText("Release notes for 11.2"));
    expect(onFocusSession).toHaveBeenCalledWith("omarchy:notes");
  });

  it.each(LAYOUTS)("shows the last view read-only with only a spinner when the holder is unreachable (%s)", async (layout) => {
    setHub(standbyHub({ holderView: UNREACHABLE }));
    renderHost(layout);
    // The sidebar lists the holder's sessions; the workspace shows its questions in the chat feed.
    const shown = layout === "sidebar" ? "session-row" : "decision-card";
    await waitFor(() => expect(screen.getAllByTestId(shown).length).toBeGreaterThan(0));
    expectOnlySpinner();
    if (layout === "sidebar") {
      expect(composer()).toBeDisabled();
    } else {
      // Sends in open sessions are held here; only a new session waits for the holder.
      expect(screen.getByTestId("chat-new-session")).toBeDisabled();
      expect(await screen.findByTestId("chat-composer-textarea")).toBeEnabled();
      expect(screen.queryByTestId("chat-readonly")).toBeNull();
    }
    expect(screen.getAllByRole("button", { name: "Allow" })[0]).toBeDisabled();
  });

  it.each(LAYOUTS)("reads again on its own until the holder answers (%s)", async (layout) => {
    vi.useFakeTimers();
    try {
      setHub(standbyHub({ holderView: UNREACHABLE }));
      const refreshHub = vi.fn(async () => setHub(standbyHub()));
      const load = vi.fn((): Promise<PanelSnapshot> => Promise.resolve(HOLDER_PANEL));
      load.mockImplementationOnce(() => Promise.reject({ code: "SUPERVISOR_UNAVAILABLE", message: "the holder did not answer" }));
      renderHost(layout, { load, refreshHub });
      await act(async () => vi.advanceTimersByTimeAsync(0));
      expectOnlySpinner();
      await act(async () => vi.advanceTimersByTimeAsync(RECONNECT_RETRY_MS));
      expect(refreshHub).toHaveBeenCalledTimes(1);
      expect(load).toHaveBeenCalledTimes(2);
      expect(spinner()).toHaveLength(0);
      expect(screen.getAllByTestId("decision-card").length).toBeGreaterThan(0);
    } finally {
      vi.useRealTimers();
    }
  });

  it("keeps the last panel read when a later read is refused because the holder is unreachable", async () => {
    setHub(standbyHub());
    renderHost("sidebar");
    expect(await screen.findAllByTestId("decision-card")).toHaveLength(2);
    cleanup();
    const load = vi.fn(() => Promise.reject({ code: "SUPERVISOR_UNAVAILABLE", message: "the holder did not answer" }));
    renderHost("sidebar", { load });
    await waitFor(() => expectOnlySpinner());
    expect(screen.getAllByTestId("decision-card")).toHaveLength(2);
    expect(composer()).toBeDisabled();
  });

  it("opens this computer's sessions from the sidebar while the view is read-only", async () => {
    setHub(standbyHub({ holderView: { reachedAtMs: NOW - 300_000, error: { code: "SUPERVISOR_UNAVAILABLE", message: "" } } }));
    const { onFocusSession } = renderHost("sidebar");
    const sessions = await screen.findByRole("region", { name: "Sessions" });
    expect(composer()).toBeDisabled();
    fireEvent.click(within(sessions).getByText("Release notes for 11.2"));
    expect(onFocusSession).toHaveBeenCalledWith("omarchy:notes");
  });

  it("drops the previous holder's view when the lease moves to another holder", async () => {
    setHub(standbyHub());
    const load = vi.fn(() => Promise.resolve(HOLDER_PANEL));
    renderHost("sidebar", { load });
    expect(await screen.findAllByTestId("decision-card")).toHaveLength(2);
    load.mockImplementation(() => Promise.reject({ code: "SUPERVISOR_UNAVAILABLE", message: "the holder did not answer" }));
    setHub(standbyHub({ holderMachineId: "mini", holderLabel: "Mac mini", holderView: { reachedAtMs: null, error: { code: "SUPERVISOR_UNAVAILABLE", message: "" } } }));
    await waitFor(() => expect(load).toHaveBeenCalledTimes(2));
    expectOnlySpinner();
    expect(screen.queryAllByTestId("decision-card")).toHaveLength(0);
    expect(screen.queryByText("Release notes for 11.2")).toBeNull();
  });

  it("drops a first read that lands after the lease moved to another holder", async () => {
    setHub(standbyHub());
    let resolveFirst: (panel: PanelSnapshot) => void = () => undefined;
    const load = vi.fn(
      (): Promise<PanelSnapshot> => Promise.reject({ code: "SUPERVISOR_UNAVAILABLE", message: "the holder did not answer" }),
    );
    load.mockImplementationOnce(() => new Promise<PanelSnapshot>((resolve) => { resolveFirst = resolve; }));
    renderHost("sidebar", { load });
    setHub(standbyHub({ holderMachineId: "mini", holderLabel: "Mac mini", holderView: { reachedAtMs: null, error: { code: "SUPERVISOR_UNAVAILABLE", message: "" } } }));
    await waitFor(() => expect(load).toHaveBeenCalledTimes(2));
    await act(async () => resolveFirst(HOLDER_PANEL));
    expectOnlySpinner();
    expect(screen.queryAllByTestId("decision-card")).toHaveLength(0);
    expect(screen.queryByText("Release notes for 11.2")).toBeNull();
    expect(getLastPanelSnapshot("mini")).toBeNull();
    expect(getLastPanelSnapshot("pro")).toBeNull();
  });

  it("leaves the read-only view with fresh data when the holder comes back (panel.resync)", async () => {
    setHub(standbyHub({ holderView: { reachedAtMs: null, error: { code: "SUPERVISOR_UNAVAILABLE", message: "" } } }));
    const load = vi.fn((): Promise<PanelSnapshot> => Promise.resolve(HOLDER_PANEL));
    load.mockImplementationOnce(() => Promise.reject({ code: "SUPERVISOR_UNAVAILABLE", message: "the holder did not answer" }));
    const refreshHub = vi.fn(async () => setHub(standbyHub()));
    const { handlers } = renderHost("sidebar", { load, refreshHub });
    await waitFor(() => expectOnlySpinner());
    expect(screen.queryAllByTestId("decision-card")).toHaveLength(0);
    await waitFor(() => expect(handlers).toHaveLength(1));
    await act(async () => handlers[0]({ type: "panel.resync", reason: "holderConnected" }));
    expect(refreshHub).toHaveBeenCalledTimes(1);
    await waitFor(() => expect(spinner()).toHaveLength(0));
    expect(screen.getAllByTestId("decision-card")).toHaveLength(2);
    expect(composer()).toBeEnabled();
  });

  it("turns read-only when the relay says the holder stopped answering (panel.resync)", async () => {
    setHub(standbyHub());
    // The panel read keeps answering: only the hub's holderView.error can turn the view offline.
    const load = vi.fn((): Promise<PanelSnapshot> => Promise.resolve(HOLDER_PANEL));
    const refreshHub = vi.fn(async () =>
      setHub(standbyHub({ holderView: { reachedAtMs: NOW - 60_000, error: { code: "SUPERVISOR_UNAVAILABLE", message: "" } } })),
    );
    const { handlers } = renderHost("sidebar", { load, refreshHub });
    expect(await screen.findAllByTestId("decision-card")).toHaveLength(2);
    expect(spinner()).toHaveLength(0);
    await act(async () => handlers[0]({ type: "panel.resync", reason: "holderUnreachable" }));
    expect(refreshHub).toHaveBeenCalledTimes(1);
    await waitFor(() => expectOnlySpinner());
    await waitFor(() => expect(load).toHaveBeenCalledTimes(2));
    expect(screen.getAllByTestId("decision-card")).toHaveLength(2);
    expect(composer()).toBeDisabled();
  });

  it("reads only the panel again for a resync that names one session", async () => {
    setHub(standbyHub());
    const { handlers, load, refreshHub } = renderHost("sidebar");
    expect(await screen.findAllByTestId("decision-card")).toHaveLength(2);
    expect(load).toHaveBeenCalledTimes(1);
    await act(async () => handlers[0]({ type: "panel.resync", reason: "oversized", sessionRef: "local:s1" }));
    await waitFor(() => expect(load).toHaveBeenCalledTimes(2));
    expect(refreshHub).not.toHaveBeenCalled();
  });

  it("reads the panel once more, not once per event, when sessions change all the time", async () => {
    setHub(standbyHub());
    const { handlers, load } = renderHost("sidebar");
    expect(await screen.findAllByTestId("decision-card")).toHaveLength(2);
    vi.useFakeTimers();
    try {
      const changed = { type: "panel.resync", reason: "sessionUnavailable", sessionRef: "local:s1" } as const;
      await act(async () => { for (let count = 0; count < 20; count += 1) handlers[0](changed); });
      expect(load).toHaveBeenCalledTimes(2);
      // The events since that read are answered by one more a moment later, and nothing follows it.
      await act(async () => { await vi.advanceTimersByTimeAsync(1_000); });
      expect(load).toHaveBeenCalledTimes(2);
      await act(async () => { await vi.advanceTimersByTimeAsync(10_000); });
      expect(load).toHaveBeenCalledTimes(3);
      await act(async () => handlers[0](changed));
      expect(load).toHaveBeenCalledTimes(4);
    } finally {
      vi.useRealTimers();
    }
  });

  it("reads the panel again after a read that never ends", async () => {
    setHub(standbyHub());
    const { handlers, load } = renderHost("sidebar");
    expect(await screen.findAllByTestId("decision-card")).toHaveLength(2);
    vi.useFakeTimers();
    try {
      load.mockReturnValueOnce(new Promise(() => {}));
      await act(async () => handlers[0]({ type: "panel.resync", reason: "sessionUnavailable", sessionRef: "local:s1" }));
      expect(load).toHaveBeenCalledTimes(2);
      await act(async () => { await vi.advanceTimersByTimeAsync(60_000); });
      expect(load).toHaveBeenCalledTimes(3);
    } finally {
      vi.useRealTimers();
    }
  });

  it("turns read-only and reconnects when a write is refused because the holder is unreachable", async () => {
    setHub(standbyHub());
    const setPaused = vi.fn(async () => ({ ok: false, stale: false, message: "unreachable", code: "SUPERVISOR_UNAVAILABLE" }) as const);
    renderHost("workspace", {}, { setPaused });
    await openWorkspaceDetails();
    await waitFor(() => expect(spinner()).toHaveLength(0));
    expect(screen.getByTestId("chat-new-session")).toBeEnabled();
    fireEvent.click(screen.getByRole("button", { name: "More supervisor actions" }));
    await act(async () => fireEvent.click(screen.getByRole("menuitem", { name: "Pause supervisor" })));
    expect(setPaused).toHaveBeenCalledWith(true);
    expectOnlySpinner();
    expect(screen.getByTestId("chat-new-session")).toBeDisabled();
    expect(screen.getAllByRole("button", { name: "Allow" })[0]).toBeDisabled();
  });

  it.each(LAYOUTS)("asks to pair again and shows archived goals on a standby not paired to the holder (%s)", async (layout) => {
    setHub(standbyHub({ holderPaired: false, holderPairing: "not paired to holder" }));
    renderHost(layout);
    expect(await screen.findByTestId("supervisor-standby")).toBeInTheDocument();
    const banner = await screen.findByTestId("supervisor-reconnecting");
    expect(banner).toHaveAttribute("data-action", "pair");
    expect(banner).toHaveTextContent("Pair the supervisor's computer again.");
    expect(screen.getByTestId("supervisor-open-machine-settings")).toBeInTheDocument();
    expect(screen.queryAllByTestId("work-row")).toHaveLength(0);
  });

  it.each(LAYOUTS)("asks to update Ferryx on an outdated holder (%s)", async (layout) => {
    setHub(standbyHub({
      holderView: {
        reachedAtMs: 42,
        error: { code: "SUPERVISOR_HOLDER_OUTDATED", message: "old" },
      },
    }));
    renderHost(layout);
    const banner = await screen.findByTestId("supervisor-reconnecting");
    expect(banner).toHaveAttribute("data-action", "update");
    expect(banner).toHaveTextContent("Update Ferryx on the supervisor's computer.");
    expect(screen.getByTestId("supervisor-open-machine-settings")).toBeInTheDocument();
  });

  it.each(LAYOUTS)("shows the spinner and the archived goals when an older daemon sends no holder view (%s)", async (layout) => {
    setHub(standbyHub({ holderView: undefined }));
    renderHost(layout);
    expect(await screen.findByTestId("supervisor-standby")).toBeInTheDocument();
    expectOnlySpinner();
    expect(screen.queryAllByTestId("work-row")).toHaveLength(0);
  });
});

describe("normalizeSnapshot holder fields", () => {
  it("reads the holder view, pairing and this machine's name on the holder", () => {
    const { hub } = normalizeSnapshot({
      hub: {
        role: "standby",
        holderPairing: "paired",
        selfHostIdOnHolder: "host-air",
        holderView: { reachedAtMs: 42, error: { code: "SUPERVISOR_HOLDER_OUTDATED", message: "old" } },
      },
    });
    expect(hub.holderPairing).toBe("paired");
    expect(hub.selfHostIdOnHolder).toBe("host-air");
    expect(hub.holderView).toEqual({ reachedAtMs: 42, error: { code: "SUPERVISOR_HOLDER_OUTDATED", message: "old" } });
  });

  it("leaves the holder view out for a daemon that does not send it", () => {
    expect(normalizeSnapshot({ hub: { role: "standby" } }).hub.holderView).toBeUndefined();
  });
});

describe("watchClientLostWrites", () => {
  const refused: SupervisorCallResult = { kind: "error", code: "SUPERVISOR_UNAVAILABLE", message: "the holder did not answer", status: null };
  const conflict: SupervisorCallResult = { kind: "error", code: "REVISION_CONFLICT", message: "moved", status: 409 };
  const client = (result: SupervisorCallResult): UnifiedSupervisorClient => ({
    request: vi.fn(async () => result),
    remember: vi.fn(async () => result),
    conversation: vi.fn(async () => result),
    memory: vi.fn(async () => result),
    refresh: vi.fn(),
  });

  it("reports a goal, hand-over or lane request the holder could not be reached for, and passes the result on", async () => {
    const onFailure = vi.fn();
    const watched = watchClientLostWrites(client(refused), onFailure);
    await expect(watched.request({ type: "goal" } as never)).resolves.toBe(refused);
    await expect(watched.remember({ type: "teach" } as never)).resolves.toBe(refused);
    expect(onFailure).toHaveBeenCalledTimes(2);
  });

  it("reports nothing for a success or a refusal that is not about reaching the holder", async () => {
    const onFailure = vi.fn();
    await watchClientLostWrites(client(conflict), onFailure).request({ type: "goal" } as never);
    await watchClientLostWrites(client({ kind: "ok", value: {} }), onFailure).request({ type: "goal" } as never);
    expect(onFailure).not.toHaveBeenCalled();
  });
});
