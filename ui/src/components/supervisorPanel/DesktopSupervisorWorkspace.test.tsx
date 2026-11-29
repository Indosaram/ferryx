import { act, cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import type { PanelActions } from "../../lib/supervisorPanel/actions";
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

  it("opens the unified Speaking pixel call surface from Call supervisor", () => {
    render(<DesktopSupervisorWorkspace snapshot={panelSnapshotFixture} actions={actionsMock()} nowMs={NOW} />);
    fireEvent.click(screen.getByTestId("supervisor-call"));
    const dialog = screen.getByTestId("voice-call");
    expect(within(dialog).getByTestId("voice-call-pixel-canvas")).toBeInTheDocument();
    expect(within(dialog).getByTestId("voice-call-timer")).toHaveTextContent("00:00");
  });
});
