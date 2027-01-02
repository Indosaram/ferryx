import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import { createSupervisorChatClient } from "../../lib/supervisorChat";
import { paneHolder } from "../../lib/supervisorPaneFake";
import type { PanelActions } from "../../lib/supervisorPanel/actions";
import type { PanelSnapshot, WorkItem } from "../../lib/supervisorPanel/contract";
import { panelSnapshotFixture } from "../../lib/supervisorPanel/fixtures";
import type { SessionTriageApi } from "../../lib/supervisorPanel/usePanelAttention";
import { revokeDrafts } from "../../remote/chat/composer/draftStorage";
import { DesktopSupervisorWorkspace } from "./DesktopSupervisorWorkspace";
import { PanelSurface } from "./PanelSurface";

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

afterEach(() => {
  cleanup();
  revokeDrafts(window.localStorage);
});

describe("DesktopSupervisorWorkspace", () => {
  it("renders All sessions sidebar with filters, Needs you cards, In progress, Done automatically and Rules", () => {
    render(
      <DesktopSupervisorWorkspace
        snapshot={panelSnapshotFixture}
        actions={actionsMock()}
        nowMs={NOW}
      />,
    );

    expect(screen.getByTestId("desktop-supervisor-workspace")).toBeInTheDocument();
    expect(screen.getAllByTestId("session-row")).toHaveLength(5);
    expect(screen.getAllByTestId("decision-card")).toHaveLength(2);
    expect(screen.getAllByTestId("handling-row")).toHaveLength(1);
    expect(screen.getByTestId("supervisor-rules-list")).toBeInTheDocument();
    expect(screen.getByTestId("supervisor-call")).toHaveTextContent("Call supervisor");

    fireEvent.click(screen.getByRole("tab", { name: "Waiting 2" }));
    expect(screen.getAllByTestId("session-row")).toHaveLength(2);
  });

  it("never answers on a page-level Enter; a focused card answers after its grace window", async () => {
    const actions = actionsMock();
    render(<DesktopSupervisorWorkspace snapshot={panelSnapshotFixture} actions={actions} nowMs={NOW} />);

    await act(async () => {
      fireEvent.keyDown(window, { key: "Enter" });
      fireEvent.keyDown(window, { key: "Backspace", metaKey: true });
    });
    expect(actions.answer).not.toHaveBeenCalled();

    const card = screen.getByRole("article", { name: "Decision for Fix relay reconnect" });
    card.focus();
    fireEvent.keyDown(card, { key: "2" });
    expect(within(card).getByTestId("decision-queued")).toHaveTextContent("Sending 2. Deny");
    expect(actions.answer).not.toHaveBeenCalled();
    fireEvent.keyDown(card, { key: "Escape" });
    expect(within(card).queryByTestId("decision-queued")).toBeNull();

    fireEvent.keyDown(card, { key: "Enter" });
    await act(async () => fireEvent.click(within(card).getByRole("button", { name: "Send now" })));
    expect(actions.answer).toHaveBeenCalledTimes(1);
    expect(actions.answer).toHaveBeenCalledWith(
      { sessionRef: "mac:relay", promptId: "prompt-relay-1", screenRevision: "rev-relay-41" },
      0,
    );
  });

  const answerRelayThenDrop = async () => {
    const actions = actionsMock();
    const { rerender } = render(<DesktopSupervisorWorkspace snapshot={panelSnapshotFixture} actions={actions} nowMs={NOW} />);
    const card = screen.getByRole("article", { name: "Decision for Fix relay reconnect" });
    card.focus();
    fireEvent.keyDown(card, { key: "Enter" });
    await act(async () => fireEvent.click(within(card).getByRole("button", { name: "Send now" })));
    // Settle the accepted answer, which the workspace remembers for its confirmation.
    await act(async () => {
      await vi.mocked(actions.answer).mock.results[0]?.value;
    });
    // Still asked on the hub's last screen: the live card stays, no confirmation yet.
    expect(screen.queryByTestId("decision-confirmed")).toBeNull();
    const answered = {
      ...panelSnapshotFixture,
      decisions: panelSnapshotFixture.decisions.filter((decision) => decision.prompt.promptId !== "prompt-relay-1"),
    };
    rerender(<DesktopSupervisorWorkspace snapshot={answered} actions={actions} nowMs={NOW} />);
    expect(screen.queryByRole("article", { name: "Decision for Fix relay reconnect" })).toBeNull();
    expect(screen.getByTestId("decision-confirmed")).toHaveTextContent("Answered Fix relay reconnect · Allow");
  };

  it("confirms an answered question in Needs you, then fades it out", async () => {
    vi.useFakeTimers();
    try {
      await answerRelayThenDrop();
      await act(async () => {
        vi.advanceTimersByTime(1600);
      });
      expect(screen.getByTestId("decision-confirmed")).toHaveClass("opacity-0");
      await act(async () => {
        vi.advanceTimersByTime(150);
      });
      expect(screen.queryByTestId("decision-confirmed")).toBeNull();
    } finally {
      vi.useRealTimers();
    }
  });

  it("drops the confirmation without a fade under reduced motion", async () => {
    vi.useFakeTimers();
    vi.stubGlobal("matchMedia", vi.fn((query: string) => ({ matches: query.includes("prefers-reduced-motion") })));
    try {
      await answerRelayThenDrop();
      await act(async () => {
        vi.advanceTimersByTime(1600);
      });
      expect(screen.queryByTestId("decision-confirmed")).toBeNull();
    } finally {
      vi.unstubAllGlobals();
      vi.useRealTimers();
    }
  });

  it("shows a waiting session as a card with Open terminal as its primary action", () => {
    const actions = actionsMock();
    const noRobloxQuestion = {
      ...panelSnapshotFixture,
      decisions: panelSnapshotFixture.decisions.filter((decision) => decision.sessionRef !== "win:roblox"),
    };
    render(<DesktopSupervisorWorkspace snapshot={noRobloxQuestion} actions={actions} nowMs={NOW} />);
    const card = screen.getByRole("article", { name: "Roblox build is waiting" });
    expect(card).toHaveAttribute("data-testid", "waiting-row");
    fireEvent.click(within(card).getByRole("button", { name: "Open Roblox build terminal" }));
    expect(actions.openSession).toHaveBeenCalledWith("win:roblox");
  });

  it("selects a session from the list to show its details, and opens the terminal only on request", async () => {
    const actions = actionsMock();
    render(<DesktopSupervisorWorkspace snapshot={panelSnapshotFixture} actions={actions} nowMs={NOW} />);

    const row = () => screen.getAllByTestId("session-row").find((r) => r.textContent?.includes("Release notes for 11.2"))!;
    fireEvent.click(row());
    expect(actions.openSession).not.toHaveBeenCalled();
    expect(row()).toHaveAttribute("aria-current", "true");
    const detail = screen.getByTestId("supervisor-session-detail");
    expect(detail).toHaveTextContent("Release notes for 11.2");
    fireEvent.click(within(detail).getByRole("button", { name: "Open terminal" }));
    expect(actions.openSession).toHaveBeenCalledWith("omarchy:notes");

    fireEvent.click(within(detail).getByRole("button", { name: "Close session details" }));
    expect(screen.queryByTestId("supervisor-session-detail")).toBeNull();
    fireEvent.doubleClick(row());
    expect(actions.openSession).toHaveBeenCalledTimes(2);

    // A session with a question shows it in its details, not twice.
    fireEvent.click(screen.getAllByTestId("session-row").find((r) => r.textContent?.includes("Fix relay reconnect"))!);
    expect(within(screen.getByTestId("supervisor-session-detail")).getByTestId("decision-card")).toBeInTheDocument();
    expect(screen.getAllByTestId("decision-card")).toHaveLength(2);
  });

  it("holds a stop, reports undo and pause, and dispatches rule toggles", async () => {
    const actions = actionsMock();
    render(<DesktopSupervisorWorkspace snapshot={panelSnapshotFixture} actions={actions} nowMs={NOW} />);

    fireEvent.click(screen.getByRole("button", { name: "Stop Windows installer tests" }));
    expect(actions.stop).not.toHaveBeenCalled();
    await act(async () => fireEvent.click(screen.getByRole("button", { name: "Stop Windows installer tests now" })));
    expect(actions.stop).toHaveBeenCalledWith("win:wintests");
    expect(screen.getByTestId("supervisor-panel-notice")).toHaveTextContent("Stopped Windows installer tests");

    const all = screen.queryByRole("button", { name: /^All \d+$/ });
    if (all) fireEvent.click(all);
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Undo: Answered Release notes: v2026.1102.1" }));
    });
    expect(actions.undo).toHaveBeenCalledWith(4);
    expect(screen.getByTestId("supervisor-panel-notice")).toHaveTextContent("Undone: Answered Release notes");

    fireEvent.click(screen.getByRole("button", { name: "More supervisor actions" }));
    await act(async () => fireEvent.click(screen.getByRole("menuitem", { name: "Pause supervisor" })));
    expect(actions.setPaused).toHaveBeenCalledWith(true);
    expect(screen.getByTestId("supervisor-panel-notice")).toHaveTextContent("Supervisor paused");

    const toggle = screen.getByRole("switch", { name: "Retry server errors" });
    await act(async () => {
      fireEvent.click(toggle);
    });
    expect(actions.converse).toHaveBeenCalledWith(expect.stringContaining("retrying upstream server errors"), []);
  });

  it("talks to the supervisor from a composer pinned under the main column", async () => {
    const actions = actionsMock({ converse: vi.fn(async () => ({ ok: true, reply: { text: "On it.", evidence: [] } }) as const) });
    render(<DesktopSupervisorWorkspace snapshot={panelSnapshotFixture} actions={actions} nowMs={NOW} />);
    const input = screen.getByRole("textbox", { name: "Tell the supervisor anything" });
    fireEvent.change(input, { target: { value: "@roblox stop", selectionStart: 12 } });
    fireEvent.keyDown(input, { key: "Escape" });
    await act(async () => fireEvent.keyDown(input, { key: "Enter" }));
    expect(actions.converse).toHaveBeenCalledWith("@roblox stop", ["win:roblox"]);
    expect(await screen.findByTestId("supervisor-reply")).toHaveTextContent("On it.");
  });

  it("shows the stored conversation beside the log", () => {
    const transcript = {
      messages: [{ id: 1, role: "owner" as const, text: "How is the relay?", evidence: [], requestId: "r1", createdAtMs: NOW }],
      exportFile: vi.fn(),
    };
    render(<DesktopSupervisorWorkspace snapshot={panelSnapshotFixture} actions={actionsMock()} nowMs={NOW} transcript={transcript} />);
    expect(screen.getAllByTestId("transcript-row")[0]).toHaveTextContent("How is the relay?");
  });

  it("says when it last heard from the supervisor, and shows only a spinner while it reconnects", () => {
    const { rerender } = render(
      <DesktopSupervisorWorkspace
        snapshot={panelSnapshotFixture}
        actions={actionsMock()}
        nowMs={NOW}
        connection={{ updatedAtMs: NOW - 5 * 60_000, reconnecting: false }}
      />,
    );
    expect(screen.getByTestId("supervisor-connection")).toHaveTextContent("Updated 5 min ago");
    rerender(
      <DesktopSupervisorWorkspace
        snapshot={panelSnapshotFixture}
        actions={actionsMock()}
        nowMs={NOW}
        connection={{ updatedAtMs: NOW, reconnecting: true }}
      />,
    );
    expect(screen.getAllByTestId("supervisor-reconnecting").length).toBeGreaterThan(0);
    expect(screen.queryByRole("button", { name: "Try again" })).toBeNull();
  });

  it("shows a skeleton while loading, and only a spinner when the first read got no answer", () => {
    const { rerender } = render(<DesktopSupervisorWorkspace snapshot={null} actions={actionsMock()} nowMs={NOW} />);
    expect(screen.getByTestId("supervisor-loading")).toBeInTheDocument();
    rerender(
      <DesktopSupervisorWorkspace
        snapshot={null}
        actions={actionsMock()}
        nowMs={NOW}
        connection={{ updatedAtMs: null, reconnecting: true }}
      />,
    );
    expect(screen.getByTestId("supervisor-reconnecting")).toBeInTheDocument();
    expect(screen.queryByRole("alert")).toBeNull();
    expect(screen.queryByRole("button", { name: "Try again" })).toBeNull();
  });

  it("folds the right column under the main one, then hides the session list, as the window narrows", () => {
    let report: ((width: number) => void) | null = null;
    vi.stubGlobal(
      "ResizeObserver",
      class {
        constructor(callback: ResizeObserverCallback) {
          report = (width) => callback([{ contentRect: { width } } as ResizeObserverEntry], this as never);
        }
        observe() {}
        unobserve() {}
        disconnect() {}
      },
    );
    try {
      render(<DesktopSupervisorWorkspace snapshot={panelSnapshotFixture} actions={actionsMock()} nowMs={NOW} />);
      expect(screen.getByTestId("supervisor-side-column")).toBeInTheDocument();
      act(() => report!(1000));
      expect(screen.queryByTestId("supervisor-side-column")).toBeNull();
      expect(screen.getByTestId("supervisor-folded-side")).toBeInTheDocument();
      expect(screen.getByTestId("supervisor-session-list")).toBeInTheDocument();
      act(() => report!(800));
      expect(screen.queryByTestId("supervisor-session-list")).toBeNull();
      fireEvent.click(screen.getByRole("button", { name: "Show the session list" }));
      expect(screen.getByTestId("supervisor-session-list")).toBeInTheDocument();
      fireEvent.keyDown(window, { key: "\\", code: "Backslash", metaKey: true });
      expect(screen.queryByTestId("supervisor-session-list")).toBeNull();
    } finally {
      vi.unstubAllGlobals();
    }
  });

  it("lists every supervisor goal in Work with its origin, state and what done means", () => {
    const work: WorkItem[] = [
      {
        goalId: "goal-owner",
        title: "Write result.txt",
        runState: "running",
        origin: "owner",
        doneMeans: ["result.txt contains READY", "the verifier exits 0"],
        detail: null,
        updatedAtMs: NOW,
      },
      {
        goalId: "goal-cron",
        title: "Fix cron nightly",
        runState: "awaiting_owner",
        origin: "cron",
        doneMeans: ["the job's next run succeeds"],
        detail: "CRON_PUBLISH_APPROVAL: approve the rerun",
        updatedAtMs: NOW - 60_000,
      },
    ];
    render(<DesktopSupervisorWorkspace snapshot={{ ...panelSnapshotFixture, work }} actions={actionsMock()} nowMs={NOW} />);

    const section = screen.getByRole("region", { name: "Work" });
    const rows = within(section).getAllByTestId("work-row");
    expect(rows.map((row) => row.dataset.origin)).toEqual(["owner", "cron"]);
    expect(rows[0]).toHaveTextContent("Write result.txt");
    expect(rows[0]).toHaveTextContent("You · Running");
    expect(within(rows[0]).getByRole("list", { name: "Done means for Write result.txt" }).textContent).toBe(
      "result.txt contains READYthe verifier exits 0",
    );
    expect(rows[1]).toHaveTextContent("Cron · Needs you");
    expect(rows[1]).toHaveTextContent("CRON_PUBLISH_APPROVAL: approve the rerun");
    expect(within(rows[1]).getByRole("img", { name: "Needs you" })).toBeInTheDocument();
    expect(within(rows[1]).getByRole("listitem")).toHaveTextContent("the job's next run succeeds");
    // Work sits above In progress.
    const inProgress = screen.getByRole("region", { name: "In progress" });
    expect(section.compareDocumentPosition(inProgress) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
  });

  it("renders an older hub's snapshot without a work list and without the Work section", () => {
    expect(panelSnapshotFixture).not.toHaveProperty("work");
    render(<DesktopSupervisorWorkspace snapshot={panelSnapshotFixture} actions={actionsMock()} nowMs={NOW} />);
    expect(screen.getByRole("region", { name: "In progress" })).toBeInTheDocument();
    expect(screen.queryByRole("region", { name: "Work" })).not.toBeInTheDocument();
    expect(screen.queryAllByTestId("work-row")).toHaveLength(0);
  });

  it("opens the unified Speaking pixel call surface from Call supervisor", () => {
    render(<DesktopSupervisorWorkspace snapshot={panelSnapshotFixture} actions={actionsMock()} nowMs={NOW} />);
    fireEvent.click(screen.getByTestId("supervisor-call"));
    const dialog = screen.getByTestId("voice-call");
    expect(within(dialog).getByTestId("voice-call-pixel-canvas")).toBeInTheDocument();
    expect(within(dialog).getByTestId("voice-call-timer")).toHaveTextContent("00:00");
  });

  it("shows snoozed, delivery and held-draft chips on waiting rows and session list rows", () => {
    const clearUnknownDraft = vi.fn(async () => true);
    const triage: SessionTriageApi = {
      apply: (snapshot) => snapshot,
      mark: vi.fn(async () => undefined),
      undo: vi.fn(async () => undefined),
      mutationFailed: vi.fn(),
      answerInbox: vi.fn(async () => true),
      clearUnknownDraft,
      pending: new Set(),
    };
    const snapshot: PanelSnapshot = {
      ...panelSnapshotFixture,
      decisions: [],
      sessions: panelSnapshotFixture.sessions.map((session) =>
        session.sessionRef === "mac:relay"
          ? {
              ...session,
              snoozeUntilMs: NOW + 60 * 60_000,
              deliveryState: JSON.stringify({ state: "queued", reason: "HUMAN_DRAFT_UNKNOWN", draftRequestId: "draft-1" }),
              draftHeld: true,
            }
          : session,
      ),
    };

    render(<DesktopSupervisorWorkspace snapshot={snapshot} actions={actionsMock()} triage={triage} nowMs={NOW} />);

    const waitingRow = screen.getAllByTestId("waiting-row").find((row) => row.textContent?.includes("Fix relay reconnect"))!;
    expect(within(waitingRow).getByTestId("snoozed-pill")).toHaveTextContent(/^Snoozed until /);
    expect(within(waitingRow).getByTestId("delivery-pill")).toHaveTextContent("queued(draft held)");
    expect(within(waitingRow).getByTestId("held-draft")).toHaveTextContent("Held: draft active");
    expect(within(waitingRow).getByRole("button", { name: "Open Fix relay reconnect terminal" })).toBeInTheDocument();
    fireEvent.click(within(waitingRow).getByRole("button", { name: "Clear unknown draft & resume" }));
    expect(clearUnknownDraft).toHaveBeenCalledWith("mac:relay", "draft-1");

    const listRow = screen.getAllByTestId("session-row").find((row) => row.textContent?.includes("Fix relay reconnect"))!;
    expect(within(listRow).getByTestId("snoozed-pill")).toHaveTextContent(/^Snoozed until /);
    expect(within(listRow).getByTestId("delivery-pill")).toHaveTextContent("queued(draft held)");
  });

  it("shows snoozed, delivery and held-draft chips in the sidebar PanelSurface", () => {
    const clearUnknownDraft = vi.fn(async () => true);
    const triage: SessionTriageApi = {
      apply: (snapshot) => snapshot,
      mark: vi.fn(async () => undefined),
      undo: vi.fn(async () => undefined),
      mutationFailed: vi.fn(),
      answerInbox: vi.fn(async () => true),
      clearUnknownDraft,
      pending: new Set(),
    };
    const snapshot: PanelSnapshot = {
      ...panelSnapshotFixture,
      decisions: [],
      sessions: panelSnapshotFixture.sessions.map((session) =>
        session.sessionRef === "mac:relay"
          ? {
              ...session,
              snoozeUntilMs: NOW + 60 * 60_000,
              deliveryState: JSON.stringify({ state: "queued", reason: "HUMAN_DRAFT_UNKNOWN", draftRequestId: "draft-2" }),
              draftHeld: true,
            }
          : session,
      ),
    };

    render(<PanelSurface snapshot={snapshot} actions={actionsMock()} triage={triage} nowMs={NOW} />);

    const row = screen.getAllByTestId("session-row").find((item) => item.textContent?.includes("Fix relay reconnect"))!;
    expect(within(row).getByTestId("snoozed-pill")).toHaveTextContent(/^Snoozed until /);
    expect(within(row).getByTestId("delivery-pill")).toHaveTextContent("queued(draft held)");
    expect(screen.getByTestId("held-draft")).toHaveTextContent("Held: draft active");
    fireEvent.click(screen.getByRole("button", { name: "Clear unknown draft & resume" }));
    expect(clearUnknownDraft).toHaveBeenCalledWith("mac:relay", "draft-2");
  });

  it("moves focus to the Selected session region when a session is selected", () => {
    render(<DesktopSupervisorWorkspace snapshot={panelSnapshotFixture} actions={actionsMock()} nowMs={NOW} />);

    const row = screen.getAllByTestId("session-row").find((r) => r.textContent?.includes("Release notes for 11.2"))!;
    fireEvent.click(row);
    const detail = screen.getByRole("region", { name: "Selected session" });
    expect(detail).toBe(screen.getByTestId("supervisor-session-detail"));
    expect(detail).toHaveAttribute("tabindex", "-1");
    expect(document.activeElement).toBe(detail);
  });

  it("ignores Cmd/Ctrl+Backslash when the workspace is hidden", () => {
    render(<DesktopSupervisorWorkspace snapshot={panelSnapshotFixture} actions={actionsMock()} nowMs={NOW} visible={false} />);

    expect(screen.getByTestId("supervisor-session-list")).toBeInTheDocument();
    fireEvent.keyDown(window, { key: "\\", code: "Backslash", metaKey: true });
    fireEvent.keyDown(window, { key: "\\", code: "Backslash", ctrlKey: true });
    expect(screen.getByTestId("supervisor-session-list")).toBeInTheDocument();
  });

  it("uses ActionLog heading with count for Done automatically today whether empty or populated, with unique ids", () => {
    render(
      <>
        <DesktopSupervisorWorkspace snapshot={{ ...panelSnapshotFixture, log: [] }} actions={actionsMock()} nowMs={NOW} />
        <DesktopSupervisorWorkspace snapshot={panelSnapshotFixture} actions={actionsMock()} nowMs={NOW} />
      </>,
    );

    const regions = screen.getAllByRole("region", { name: "Done automatically today" });
    const headings = screen.getAllByRole("heading", { name: "Done automatically today" });
    expect(regions).toHaveLength(2);
    expect(headings).toHaveLength(2);
    expect(regions[0]).toHaveTextContent("0");
    expect(regions[0]).toHaveTextContent("Nothing handled automatically today.");
    expect(regions[1]).toHaveTextContent("4");
    expect(headings[0].id).toBeTruthy();
    expect(headings[1].id).toBeTruthy();
    expect(headings[0].id).not.toBe(headings[1].id);
    expect(regions[0].getAttribute("aria-labelledby")).toBe(headings[0].id);
    expect(regions[1].getAttribute("aria-labelledby")).toBe(headings[1].id);
  });
});

describe("DesktopSupervisorWorkspace chat", () => {
  async function chatFixture() {
    return { chat: { client: createSupervisorChatClient(paneHolder().transport) } };
  }

  it("mounts supervisor chat in the workspace and sends through its client", async () => {
    const holder = paneHolder();
    const actions = actionsMock();
    render(<DesktopSupervisorWorkspace snapshot={panelSnapshotFixture} actions={actions} nowMs={NOW} chat={{ client: createSupervisorChatClient(holder.transport) }} />);

    expect(screen.getByTestId("desktop-supervisor-workspace").dataset.layout).toBe("chat");
    const section = screen.getByTestId("supervisor-chat-surface");
    expect(section.dataset.variant).toBe("desktop");
    fireEvent.change(await within(section).findByTestId("chat-composer-textarea"), { target: { value: "status?" } });
    fireEvent.click(within(section).getByTestId("send-button"));

    await waitFor(() => expect(holder.of("submit")).toHaveLength(1));
    expect(holder.of("submit")[0]).toMatchObject({ session: "default", request: { params: { text: "status?" } } });
    expect(actions.converse).not.toHaveBeenCalled();
  });

  it("sends what Live voice hears to the pane session, not to the call's converse", async () => {
    const holder = paneHolder();
    const actions = actionsMock();
    const voicePort = {
      status: vi.fn(async () => ({
        available: true, reason: null, sttModel: "whisper-1", ttsModel: "tts-1", sttSource: "key" as const,
        speakAvailable: false, speakReason: null, ttsVoice: "alloy", sampleRate: 24_000, channels: 1,
        maxUtteranceMs: 30_000, minSpeechMs: 400, silenceMs: 700,
      })),
      record: vi.fn(async () => "UklGRg=="),
      stopRecording: vi.fn(),
      transcribe: vi.fn(async () => "check build status"),
      speak: vi.fn(async () => ({ audioBase64: "", mimeType: "audio/wav", characters: 0, durationMs: 0 })),
      play: vi.fn(async () => undefined),
      stopPlayback: vi.fn(),
    };
    render(
      <DesktopSupervisorWorkspace
        snapshot={panelSnapshotFixture}
        actions={actions}
        nowMs={NOW}
        chat={{ client: createSupervisorChatClient(holder.transport) }}
        voicePort={voicePort}
        visible
      />,
    );
    fireEvent.click(await within(screen.getByTestId("supervisor-chat-surface")).findByTestId("voice-conversation-button"));
    await waitFor(() => expect(holder.of("submit")[0]).toMatchObject({ session: "default", request: { params: { text: "check build status" } } }));
    expect(actions.converse).not.toHaveBeenCalled();
  });

  it("keeps the decisions in a read-only view but answers none of them", async () => {
    const { chat } = await chatFixture();
    const allow = () => within(screen.getByTestId("decision-shelf")).getAllByRole("button", { name: /^Allow/ });
    const view = render(<DesktopSupervisorWorkspace snapshot={panelSnapshotFixture} actions={actionsMock()} nowMs={NOW} chat={chat} />);
    await screen.findByTestId("decision-shelf");
    for (const button of allow()) expect(button).toBeEnabled();
    view.unmount();

    render(<DesktopSupervisorWorkspace snapshot={panelSnapshotFixture} actions={actionsMock()} nowMs={NOW} chat={chat} readOnly />);
    await screen.findByTestId("decision-shelf");
    expect(allow().length).toBeGreaterThan(0);
    for (const button of allow()) expect(button).toBeDisabled();
  });

  it("names the computers it does not supervise in the chat layout", async () => {
    const { chat } = await chatFixture();
    const snapshot = { ...panelSnapshotFixture, unsupervisedHosts: ["Lab"] };
    render(<DesktopSupervisorWorkspace snapshot={snapshot} actions={actionsMock()} nowMs={NOW} chat={chat} />);
    expect(await screen.findByTestId("unsupervised-notice")).toHaveTextContent("Lab");
  });

  it("keeps the session column, header actions and details in place in every state", async () => {
    window.localStorage.setItem("ferryx.supervisor.sidePanelOpen", "true");
    vi.stubGlobal("matchMedia", vi.fn(() => ({ matches: true, addEventListener: vi.fn(), removeEventListener: vi.fn() })));
    try {
      const { chat } = await chatFixture();
      const props = { actions: actionsMock(), nowMs: NOW, chat };
      const headerButtons = () =>
        within(screen.getByTestId("supervisor-section-tab-overview").closest("header")!)
          .getAllByRole("button")
          .map((button) => button.getAttribute("aria-label") ?? button.textContent);
      const view = render(<DesktopSupervisorWorkspace {...props} snapshot={null} />);
      const column = screen.getByTestId("supervisor-column");
      const details = screen.getByTestId("supervisor-details");
      const buttons = headerButtons();
      expect(screen.getByTestId("supervisor-loading")).toBeInTheDocument();
      expect(screen.getByTestId("chat-new-session")).toBeDisabled();

      const expectSameFrame = () => {
        expect(screen.getByTestId("supervisor-column")).toBe(column);
        expect(screen.getByTestId("supervisor-details")).toBe(details);
        expect(headerButtons()).toEqual(buttons);
      };
      view.rerender(<DesktopSupervisorWorkspace {...props} snapshot={null} connection={{ updatedAtMs: null, reconnecting: true }} />);
      expectSameFrame();
      view.rerender(<DesktopSupervisorWorkspace {...props} snapshot={{ ...panelSnapshotFixture, setupRequired: true }} />);
      expect(screen.getByTestId("setup-card")).toBeInTheDocument();
      expectSameFrame();
      view.rerender(<DesktopSupervisorWorkspace {...props} snapshot={panelSnapshotFixture} />);
      expect(await screen.findByTestId("chat-composer-textarea")).toBeInTheDocument();
      expectSameFrame();
      view.rerender(<DesktopSupervisorWorkspace {...props} snapshot={panelSnapshotFixture} readOnly connection={{ updatedAtMs: NOW, reconnecting: true }} />);
      expectSameFrame();
      fireEvent.click(screen.getByTestId("supervisor-section-tab-automations"));
      expect(screen.getByTestId("supervisor-automations-view")).toBeInTheDocument();
      expectSameFrame();
      // Picking a session leaves Automations for its chat.
      fireEvent.click(screen.getAllByTestId("chat-session-row")[0]!);
      expect(screen.queryByTestId("supervisor-automations-view")).toBeNull();
      expectSameFrame();
    } finally {
      vi.unstubAllGlobals();
      window.localStorage.removeItem("ferryx.supervisor.sidePanelOpen");
    }
  });

  it("renders no chat without a chat client", () => {
    render(<DesktopSupervisorWorkspace snapshot={panelSnapshotFixture} actions={actionsMock()} nowMs={NOW} />);
    expect(screen.queryByTestId("supervisor-chat-surface")).toBeNull();
    expect(screen.getByTestId("desktop-supervisor-workspace").dataset.layout).toBeUndefined();
  });

  it("docks pending decisions in DockedDecisionShelf outside the scrolling feed and aligns Details header height to h-10", async () => {
    const { chat } = await chatFixture();
    render(<DesktopSupervisorWorkspace snapshot={panelSnapshotFixture} actions={actionsMock()} nowMs={NOW} chat={chat} />);

    const shelf = await screen.findByTestId("decision-shelf");
    const feed = screen.getByTestId("chat-message-stream");
    expect(feed.contains(shelf)).toBe(false);
    expect(within(shelf).getByTestId("decision-shelf-pager")).toHaveTextContent("1 of 2");
    expect(within(feed).queryByTestId("decision-card")).toBeNull();

    // Details drawer header matches the unified desktop h-10 header height.
    fireEvent.click(screen.getByTestId("supervisor-details-toggle"));
    const details = screen.getByTestId("supervisor-details");
    const detailsHeader = details.firstElementChild as HTMLElement;
    expect(detailsHeader.className).toMatch(/\bh-10\b/);
    expect(detailsHeader.className).not.toMatch(/\bh-12\b/);
  });

});
