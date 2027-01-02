import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import type { SummaryDryRunResult, SummaryOptInState } from "../../lib/tauri";
import { SessionSummarySettings } from "./SessionSummarySettings";

afterEach(cleanup);

const DRY_RUN: SummaryDryRunResult = {
  enabled: false,
  dryRunCompleted: true,
  estimatedDailyUsd: 0.12,
  dailyCapUsd: 1,
  sessionCount: 1,
  reason: "disabled",
  sessions: [
    {
      sessionId: "s1",
      estimate: {
        eligible: true,
        newMessages: 12,
        estimatedInputTokens: 3000,
        estimatedOutputTokens: 200,
        modelId: "small",
        estimatedCostMicrousd: 1200,
        dailyRemainingMicrousd: 500_000,
      },
    },
  ],
};

const ENABLED: SummaryOptInState = {
  enabled: true,
  dryRunCompleted: true,
  estimatedDailyUsd: 0,
  dailyCapUsd: 1,
  sessionCount: 0,
  reason: "enabled",
};

describe("SessionSummarySettings", () => {
  it("starts off and turns on only after a dry-run estimate", async () => {
    const estimate = vi.fn(async () => DRY_RUN);
    const setEnabled = vi.fn(async () => ENABLED);
    render(<SessionSummarySettings estimate={estimate} setEnabled={setEnabled} />);

    expect(screen.getByText("Summaries are off")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Turn on" })).toBeDisabled();

    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Run dry-run estimate" }));
    });
    expect(estimate).toHaveBeenCalledWith(null);
    expect(screen.getByTestId("summary-dry-run-result")).toHaveTextContent("12 new messages");
    expect(screen.getByTestId("summary-dry-run-result")).toHaveTextContent("cap $1.00");
    expect(setEnabled).not.toHaveBeenCalled();

    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Turn on" }));
    });
    expect(setEnabled).toHaveBeenCalledWith(true);
    expect(screen.getByText("Summaries are on")).toBeInTheDocument();
    expect(screen.getByTestId("summary-opt-in-state")).toHaveTextContent("$0.00 of $1.00 spent today");
  });

  it("reports no sessions instead of an empty estimate", async () => {
    const empty: SummaryDryRunResult = { ...DRY_RUN, sessionCount: 0, reason: "no_sessions", sessions: [] };
    render(<SessionSummarySettings estimate={async () => empty} setEnabled={async () => ENABLED} />);

    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Run dry-run estimate" }));
    });
    expect(screen.getByTestId("summary-dry-run-result")).toHaveTextContent("Nothing to summarize yet");
  });

  it("stays off and says why when enabling is refused", async () => {
    const setEnabled = vi.fn(async (): Promise<SummaryOptInState> => {
      throw { code: "UNSUPPORTED", message: "No summary model is configured" };
    });
    render(<SessionSummarySettings estimate={async () => DRY_RUN} setEnabled={setEnabled} />);

    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Run dry-run estimate" }));
    });
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Turn on" }));
    });
    expect(screen.getByRole("alert")).toHaveTextContent("Couldn't turn on session summaries.");
    expect(screen.getByTestId("error-detail")).toHaveTextContent("UNSUPPORTED: No summary model is configured");
    expect(screen.getByText("Summaries are off")).toBeInTheDocument();
  });
});
