import { act, cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import type { PanelActions } from "../../lib/supervisorPanel/actions";
import type { WorkItem } from "../../lib/supervisorPanel/contract";
import { panelSnapshotFixture } from "../../lib/supervisorPanel/fixtures";
import { DesktopSupervisorWorkspace } from "./DesktopSupervisorWorkspace";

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

afterEach(cleanup);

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

  it("answers the first decision on Enter and alternate on Cmd+Backspace", async () => {
    const actions = actionsMock();
    render(<DesktopSupervisorWorkspace snapshot={panelSnapshotFixture} actions={actions} nowMs={NOW} />);

    await act(async () => {
      fireEvent.keyDown(window, { key: "Enter" });
    });
    expect(actions.answer).toHaveBeenCalledWith(
      { sessionRef: "mac:relay", promptId: "prompt-relay-1", screenRevision: "rev-relay-41" },
      0,
    );

    await act(async () => {
      fireEvent.keyDown(window, { key: "Backspace", metaKey: true });
    });
    expect(actions.answer).toHaveBeenCalledWith(
      { sessionRef: "mac:relay", promptId: "prompt-relay-1", screenRevision: "rev-relay-41" },
      1,
    );
  });

  it("opens the clicked session in the existing terminal and dispatches rule toggle + undo + stop", async () => {
    const actions = actionsMock();
    render(<DesktopSupervisorWorkspace snapshot={panelSnapshotFixture} actions={actions} nowMs={NOW} />);

    const sessionRow = screen.getAllByTestId("session-row").find((r) => r.textContent?.includes("Release notes for 11.2"))!;
    fireEvent.click(sessionRow);
    expect(actions.openSession).toHaveBeenCalledWith("omarchy:notes");

    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Stop Windows installer tests" }));
    });
    expect(actions.stop).toHaveBeenCalledWith("win:wintests");

    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Undo: Answered Release notes: v2026.1102.1" }));
    });
    expect(actions.undo).toHaveBeenCalledWith(4);

    const toggle = screen.getByRole("switch", { name: "Retry server errors" });
    await act(async () => {
      fireEvent.click(toggle);
    });
    expect(actions.converse).toHaveBeenCalledWith(expect.stringContaining("retrying upstream server errors"), []);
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
});
