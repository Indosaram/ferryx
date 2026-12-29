import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import { EMPTY_SNAPSHOT, getLastPanelSnapshot, resetLastUnifiedSupervisorForTest, setSupervisorSnapshotForTest } from "../../lib/supervisor";
import { normalizeSnapshot, type SupervisorHubState } from "../../lib/supervisorModel";
import type { PanelActions } from "../../lib/supervisorPanel/actions";
import type { PanelEvent, PanelSnapshot, WorkItem } from "../../lib/supervisorPanel/contract";
import { panelSnapshotFixture } from "../../lib/supervisorPanel/fixtures";
import { createFakeChatTransport } from "../../lib/supervisorChatFake";
import { createSupervisorChatClient } from "../../lib/supervisorChat";
import type { OutboxEntry } from "../../lib/supervisorChatTypes";
import { holderFailureText } from "./HolderBanner";
import { localTimeLabel } from "./PanelSurface";
import { SupervisorPanelHost, watchClientHolderFailures, type SupervisorPanelHostProps } from "./SupervisorPanelHost";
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
      {...extra}
    />,
  );
  return { actions, onFocusSession, load, refreshHub, adoptArchived, handlers };
}

const banner = () => screen.getByTestId("supervisor-holder-banner");
// The removed manual move, built by concatenation so a search for it finds only real code.
const MOVE_LABEL = ["Move", "supervisor", "here"].join(" ");
const MOVE_TEST_ID = ["supervisor", "move", "here"].join("-");
const UNREACHABLE: SupervisorHubState["holderView"] = { reachedAtMs: NOW - 300_000, error: { code: "SUPERVISOR_UNAVAILABLE", message: "" } };

function outboxEntry(requestId: string, state: OutboxEntry["state"] = "queued"): OutboxEntry {
  return { requestId, threadId: "thread-1", prompt: "ship it", originMachineId: "mach-fake", createdAt: "2026-12-16T00:00:00Z", state };
}
const composer = () => screen.getByRole("textbox", { name: "Tell the supervisor anything" });
const chatComposer = () => screen.getByRole("textbox", { name: "Message Supervisor" });

/** The workspace is the chat; the holder's work list sits in its Details sheet. */
async function openWorkspaceDetails() {
  fireEvent.click(await screen.findByTestId("supervisor-details-toggle"));
  return within(screen.getByTestId("supervisor-details")).findAllByTestId("work-row");
}

describe("SupervisorPanelHost on a standby paired to the holder", () => {
  it("renders the holder's work list and chat in the workspace, with the holder banner", async () => {
    setHub(standbyHub());
    renderHost("workspace");
    expect(await openWorkspaceDetails()).toHaveLength(1);
    expect(chatComposer()).toBeEnabled();
    expect(screen.queryByTestId("supervisor-standby")).toBeNull();
    expect(banner().dataset.state).toBe("live");
    expect(banner()).toHaveTextContent(HOLDER);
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

  it("renders the compact panel in the sidebar with the holder banner and a working Adopt row, no move", async () => {
    setHub(standbyHub());
    const { adoptArchived, onFocusSession } = renderHost("sidebar");
    expect(await screen.findAllByTestId("decision-card")).toHaveLength(2);
    expect(composer()).toBeEnabled();
    expect(screen.queryByTestId("desktop-supervisor-workspace")).toBeNull();
    expect(screen.queryByTestId("supervisor-standby")).toBeNull();
    const row = within(banner()).getByTestId("supervisor-holder-actions");
    expect(within(row).queryByRole("button", { name: MOVE_LABEL })).toBeNull();
    expect(screen.queryByTestId(MOVE_TEST_ID)).toBeNull();
    await act(async () => fireEvent.click(within(row).getByRole("button", { name: "Adopt Old goal" })));
    expect(adoptArchived).toHaveBeenCalledWith(["goal-old"]);
    // A pane the holder lists for this computer opens the local pane.
    fireEvent.click(within(screen.getByRole("region", { name: "Sessions" })).getByText("Release notes for 11.2"));
    expect(onFocusSession).toHaveBeenCalledWith("omarchy:notes");
  });

  it.each(LAYOUTS)("shows the last view read-only with a retry when the holder is unreachable (%s)", async (layout) => {
    setHub(standbyHub({ holderView: { reachedAtMs: NOW - 300_000, error: { code: "SUPERVISOR_UNAVAILABLE", message: "unreachable" } } }));
    const { refreshHub, load } = renderHost(layout);
    // The sidebar lists the holder's sessions; the workspace shows its questions in the chat feed.
    const shown = layout === "sidebar" ? "session-row" : "decision-card";
    await waitFor(() => expect(screen.getAllByTestId(shown).length).toBeGreaterThan(0));
    expect(banner().dataset.state).toBe("offline");
    expect(banner().dataset.code).toBe("SUPERVISOR_UNAVAILABLE");
    expect(within(banner()).getByTestId("supervisor-holder-text")).toHaveTextContent(
      `${HOLDER} is unreachable. Messages you send are queued here and delivered when it returns or when this machine takes over.`,
    );
    if (layout === "sidebar") {
      expect(composer()).toBeDisabled();
    } else {
      // Sends in open sessions are held here; only a new session waits for the holder.
      expect(screen.getByTestId("chat-new-session")).toBeDisabled();
      expect(screen.getByTestId("chat-readonly")).toBeInTheDocument();
    }
    expect(screen.getAllByRole("button", { name: "Allow" })[0]).toBeDisabled();
    await act(async () => fireEvent.click(screen.getByTestId("supervisor-holder-retry")));
    expect(refreshHub).toHaveBeenCalledTimes(1);
    expect(load).toHaveBeenCalledTimes(2);
  });

  it.each(LAYOUTS)("counts this machine's queued sends while the holder is unreachable and follows outbox changes (%s)", async (layout) => {
    setHub(standbyHub({ holderView: UNREACHABLE }));
    const transport = createFakeChatTransport();
    transport.state.outbox = [outboxEntry("req-1"), outboxEntry("req-2"), outboxEntry("req-3", "failed")];
    renderHost(layout, { chatClient: createSupervisorChatClient(transport) });
    const outbox = await within(await screen.findByTestId("supervisor-holder-banner")).findByTestId("supervisor-holder-outbox");
    expect(outbox).toHaveTextContent("2 messages are queued here.");
    transport.state.outbox = [...transport.state.outbox, outboxEntry("req-4")];
    await act(async () => transport.emit({ kind: "outboxChanged", machineId: "mach-fake", queued: 3, failed: 1 }));
    await waitFor(() => expect(within(banner()).getByTestId("supervisor-holder-outbox")).toHaveTextContent("3 messages are queued here."));
  });

  it.each(LAYOUTS)("counts the supervisor chat's held messages with the queued sends while the holder is unreachable (%s)", async (layout) => {
    setHub(standbyHub({ holderView: UNREACHABLE }));
    const held = { session: "default", text: "ship it", request: { kind: "submit", requestId: "h1", params: { text: "ship it" } } };
    window.localStorage.setItem("ferryx.supervisorPane.outbox.default", JSON.stringify([held, { ...held, request: { ...held.request, requestId: "h2" }, reason: "refused" }]));
    const transport = createFakeChatTransport();
    transport.state.outbox = [outboxEntry("req-1")];
    try {
      renderHost(layout, { chatClient: createSupervisorChatClient(transport) });
      const outbox = await within(await screen.findByTestId("supervisor-holder-banner")).findByTestId("supervisor-holder-outbox");
      await waitFor(() => expect(outbox.dataset.count).toBe("2"));
    } finally {
      window.localStorage.removeItem("ferryx.supervisorPane.outbox.default");
    }
  });

  it("shows no holder outbox count while the holder answers in sidebar chat", async () => {
    setHub(standbyHub());
    const transport = createFakeChatTransport();
    transport.state.outbox = [outboxEntry("req-1")];
    renderHost("sidebar", { chatClient: createSupervisorChatClient(transport) });
    const shelf = await screen.findByTestId("decision-shelf");
    expect(within(shelf).getByTestId("decision-card")).toBeInTheDocument();
    expect(within(shelf).getByTestId("decision-shelf-pager")).toHaveTextContent("1 of 2");
    expect(banner().dataset.state).toBe("live");
    expect(screen.queryByTestId("supervisor-holder-outbox")).toBeNull();
    // Only the chat surface reads its thread outbox once on mount; the live holder banner does not poll it.
    expect(transport.calls.filter((op) => op.op === "outboxList")).toHaveLength(1);
  });

  it("keeps the last panel read when a later read is refused because the holder is unreachable", async () => {
    setHub(standbyHub());
    renderHost("sidebar");
    expect(await screen.findAllByTestId("decision-card")).toHaveLength(2);
    cleanup();
    const load = vi.fn(() => Promise.reject({ code: "SUPERVISOR_UNAVAILABLE", message: "the holder did not answer" }));
    renderHost("sidebar", { load });
    await waitFor(() => expect(banner().dataset.state).toBe("offline"));
    expect(screen.getAllByTestId("decision-card")).toHaveLength(2);
    expect(composer()).toBeDisabled();
    expect(screen.queryByTestId("supervisor-read-error")).toBeNull();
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
    await waitFor(() => expect(banner()).toHaveTextContent("Mac mini"));
    expect(banner().dataset.state).toBe("offline");
    expect(screen.queryAllByTestId("decision-card")).toHaveLength(0);
    expect(screen.queryByText("Release notes for 11.2")).toBeNull();
    expect(banner().textContent).not.toContain("Showing what it reported");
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
    expect(banner()).toHaveTextContent("Mac mini");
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
    await waitFor(() => expect(banner().dataset.state).toBe("offline"));
    expect(screen.queryAllByTestId("decision-card")).toHaveLength(0);
    await waitFor(() => expect(handlers).toHaveLength(1));
    await act(async () => handlers[0]({ type: "panel.resync", reason: "holderConnected" }));
    expect(refreshHub).toHaveBeenCalledTimes(1);
    await waitFor(() => expect(banner().dataset.state).toBe("live"));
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
    expect(banner().dataset.state).toBe("live");
    await act(async () => handlers[0]({ type: "panel.resync", reason: "holderUnreachable" }));
    expect(refreshHub).toHaveBeenCalledTimes(1);
    await waitFor(() => expect(banner().dataset.state).toBe("offline"));
    expect(banner().dataset.code).toBe("SUPERVISOR_UNAVAILABLE");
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

  it("turns read-only and reads the hub again when a write is refused because the holder is unreachable", async () => {
    setHub(standbyHub());
    const setPaused = vi.fn(async () => ({ ok: false, stale: false, message: "unreachable", code: "SUPERVISOR_UNAVAILABLE" }) as const);
    const { refreshHub } = renderHost("workspace", {}, { setPaused });
    await openWorkspaceDetails();
    expect(banner().dataset.state).toBe("live");
    expect(screen.getByTestId("chat-new-session")).toBeEnabled();
    fireEvent.click(screen.getByRole("button", { name: "More supervisor actions" }));
    await act(async () => fireEvent.click(screen.getByRole("menuitem", { name: "Pause supervisor" })));
    expect(setPaused).toHaveBeenCalledWith(true);
    expect(banner().dataset.state).toBe("offline");
    expect(refreshHub).toHaveBeenCalledTimes(1);
    expect(screen.getByTestId("chat-new-session")).toBeDisabled();
    expect(screen.getAllByRole("button", { name: "Allow" })[0]).toBeDisabled();
  });

  it("dates the header and the banner by the holder's last answer while it is unreachable", async () => {
    setHub(standbyHub());
    renderHost("workspace");
    await openWorkspaceDetails();
    cleanup();
    setHub(standbyHub({ holderView: { reachedAtMs: NOW - 300_000, error: { code: "SUPERVISOR_UNAVAILABLE", message: "" } } }));
    const load = vi.fn(() => Promise.reject({ code: "SUPERVISOR_UNAVAILABLE", message: "the holder did not answer" }));
    renderHost("workspace", { load });
    await waitFor(() => expect(load).toHaveBeenCalled());
    await openWorkspaceDetails();
    // The chat sidebar's header names the age on its status dot.
    expect(screen.getByTestId("supervisor-connection")).toHaveAccessibleName("Updated 5 min ago");
    expect(banner()).toHaveTextContent(`Showing what it reported at ${localTimeLabel(NOW - 300_000)}`);
  });

  it("asks to re-pair when the holder refuses with SUPERVISOR_HOLDER_REPAIR_REQUIRED", async () => {
    setHub(standbyHub({ holderView: { reachedAtMs: null, error: { code: "SUPERVISOR_HOLDER_REPAIR_REQUIRED", message: "" } } }));
    renderHost("sidebar");
    await screen.findByTestId("supervisor-holder-banner");
    expect(banner().dataset.code).toBe("SUPERVISOR_HOLDER_REPAIR_REQUIRED");
    const hint = holderFailureText("SUPERVISOR_HOLDER_REPAIR_REQUIRED", HOLDER);
    expect(hint).not.toBe(holderFailureText("SUPERVISOR_UNAVAILABLE", HOLDER));
    expect(within(banner()).getByTestId("supervisor-holder-text")).toHaveTextContent(hint);
  });

  it.each(LAYOUTS)("keeps the standby card on a standby not paired to the holder (%s)", async (layout) => {
    setHub(standbyHub({ holderPaired: false, holderPairing: "not paired to holder" }));
    renderHost(layout);
    expect(await screen.findByTestId("supervisor-standby")).toBeInTheDocument();
    expect(screen.queryByTestId("supervisor-holder-banner")).toBeNull();
  });

  it.each(LAYOUTS)("keeps the standby card when an older daemon sends no holder view (%s)", async (layout) => {
    setHub(standbyHub({ holderView: undefined }));
    renderHost(layout);
    expect(await screen.findByTestId("supervisor-standby")).toBeInTheDocument();
    expect(screen.queryByTestId("supervisor-holder-banner")).toBeNull();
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

describe("watchClientHolderFailures", () => {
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
    const watched = watchClientHolderFailures(client(refused), onFailure);
    await expect(watched.request({ type: "goal" } as never)).resolves.toBe(refused);
    await expect(watched.remember({ type: "teach" } as never)).resolves.toBe(refused);
    expect(onFailure).toHaveBeenCalledTimes(2);
    expect(onFailure).toHaveBeenCalledWith({ code: "SUPERVISOR_UNAVAILABLE", message: "the holder did not answer" });
  });

  it("reports nothing for a success or a refusal that is not about reaching the holder", async () => {
    const onFailure = vi.fn();
    await watchClientHolderFailures(client(conflict), onFailure).request({ type: "goal" } as never);
    await watchClientHolderFailures(client({ kind: "ok", value: {} }), onFailure).request({ type: "goal" } as never);
    expect(onFailure).not.toHaveBeenCalled();
  });
});
