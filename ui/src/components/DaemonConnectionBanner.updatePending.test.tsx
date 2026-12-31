import "@testing-library/jest-dom/vitest";
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const invoke = vi.fn();
vi.mock("@tauri-apps/api/core", () => ({ invoke: (...args: unknown[]) => invoke(...args) }));

import { DaemonConnectionBanner } from "./DaemonConnectionBanner";

const pendingError = (liveSessions: number | null) => ({
  code: "DAEMON_UPDATE_PENDING",
  message: "Update installed; terminals are still running on the previous version",
  details: { runningVersion: "2026.1013.2", liveSessions, retireRequested: true },
});

describe("DaemonConnectionBanner update pending", () => {
  beforeEach(() => invoke.mockReset());
  afterEach(() => cleanup());

  it("unknown count: button disabled, explains, sends nothing", () => {
    render(<DaemonConnectionBanner error={pendingError(null)} onRetry={vi.fn()} />);
    const button = screen.getByTestId("daemon-restart-terminals");
    expect(button).toBeDisabled();
    expect(screen.getByTestId("daemon-update-pending-text")).toHaveTextContent(
      "cannot be managed from this version and keeps running until its terminals close",
    );
    fireEvent.click(button);
    expect(invoke).not.toHaveBeenCalled();
  });

  it("names the running version per pane and offers restart now or later", () => {
    render(<DaemonConnectionBanner error={pendingError(2)} onRetry={vi.fn()} />);
    expect(screen.getByTestId("daemon-update-pending-text")).toHaveTextContent(
      "These terminals are on 2026.1013.2. 2 terminals are still on it.",
    );
    expect(screen.getByTestId("daemon-restart-terminals")).toHaveTextContent("Restart now");
    fireEvent.click(screen.getByTestId("daemon-restart-later"));
    expect(screen.getByTestId("daemon-update-pending-deferred")).toHaveTextContent(
      "keeps running on the previous version until its terminal closes",
    );
    expect(screen.queryByTestId("daemon-restart-confirm")).toBeNull();
    expect(invoke).not.toHaveBeenCalled();
  });

  it("known count: confirm names n and sends Shutdown once", async () => {
    invoke.mockResolvedValueOnce({ outcome: "accepted", live: 2 });
    const onRetry = vi.fn();
    render(<DaemonConnectionBanner error={pendingError(2)} onRetry={onRetry} />);
    expect(screen.getByTestId("daemon-update-pending-text")).toHaveTextContent(
      "These terminals are on 2026.1013.2. 2 terminals are still on it.",
    );
    fireEvent.click(screen.getByTestId("daemon-restart-terminals"));
    expect(invoke).not.toHaveBeenCalled();
    expect(screen.getByTestId("daemon-restart-confirm-text")).toHaveTextContent("2 running terminals");
    fireEvent.click(screen.getByTestId("daemon-restart-confirm"));
    await waitFor(() => expect(onRetry).toHaveBeenCalledTimes(1));
    expect(invoke).toHaveBeenCalledTimes(1);
    expect(invoke).toHaveBeenCalledWith("cmd_daemon_restart_previous_terminals", { confirmLiveSessions: 2 });
  });

  it("count changed: nothing exits, the count is re-read", async () => {
    invoke
      .mockResolvedValueOnce({ outcome: "countChanged", live: 3 })
      .mockResolvedValueOnce({ runningVersion: "2026.1013.2", liveSessions: 3, retireRequested: true });
    const onRetry = vi.fn();
    render(<DaemonConnectionBanner error={pendingError(2)} onRetry={onRetry} />);
    fireEvent.click(screen.getByTestId("daemon-restart-terminals"));
    fireEvent.click(screen.getByTestId("daemon-restart-confirm"));
    await waitFor(() =>
      expect(screen.getByTestId("daemon-update-pending-text")).toHaveTextContent("3 terminals are still on it"),
    );
    expect(onRetry).not.toHaveBeenCalled();
    expect(invoke.mock.calls.map((call) => call[0])).toEqual([
      "cmd_daemon_restart_previous_terminals",
      "cmd_daemon_update_pending_status",
    ]);
  });

  it("refused: shows plain notice and keeps refusal code behind Details", async () => {
    invoke.mockResolvedValueOnce({ outcome: "refused", code: "BUSY_HANDOVER" });
    render(<DaemonConnectionBanner error={pendingError(2)} onRetry={vi.fn()} />);
    fireEvent.click(screen.getByTestId("daemon-restart-terminals"));
    fireEvent.click(screen.getByTestId("daemon-restart-confirm"));
    expect(
      await screen.findByText("The previous version couldn't restart right now, so nothing was closed."),
    ).toBeInTheDocument();
    const details = screen.getAllByTestId("error-detail");
    const refusalDetail = details.find((el) => el.textContent === "BUSY_HANDOVER");
    expect(refusalDetail).toBeDefined();
    expect(refusalDetail?.closest("details")).not.toHaveAttribute("open");
  });
});
