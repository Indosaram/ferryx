import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import {
  MidThreadSwitchConfirmation,
  PaneExecutionModeControls,
} from "./PaneExecutionModeControls";

afterEach(() => {
  cleanup();
});

describe("PaneExecutionModeControls", () => {
  it("defaults to Terminal PTY active and toggles into Structured mode", () => {
    const onModeChange = vi.fn();
    render(
      <PaneExecutionModeControls
        currentHarness="claude"
        onModeChange={onModeChange}
        onDropToRawTerminal={vi.fn()}
      />,
    );

    expect(screen.getByTestId("pane-mode-pty")).toHaveAttribute("aria-pressed", "true");
    expect(screen.getByTestId("pane-mode-structured")).toHaveAttribute("aria-pressed", "false");
    expect(screen.queryByTestId("pane-drop-to-raw-terminal")).toBeNull();

    fireEvent.click(screen.getByTestId("pane-mode-structured"));
    expect(onModeChange).toHaveBeenCalledWith({
      mode: "structured",
      harnessId: "claude",
      modelId: null,
      effort: null,
      threadId: null,
    });
  });

  it("shows harness selector, usage summary, and Drop to raw terminal button in Structured mode", () => {
    const onModeChange = vi.fn();
    const onRequestHarnessSwitch = vi.fn();
    const onDropToRawTerminal = vi.fn();

    render(
      <PaneExecutionModeControls
        mode={{ mode: "structured", harnessId: "claude", modelId: "claude-sonnet-4-6", threadId: "th-1" }}
        currentHarness="claude"
        availableHarnesses={[
          { id: "codex", label: "Codex" },
          { id: "claude", label: "Claude" },
        ]}
        usage={{ inputTokens: 1000, outputTokens: 500, totalTokens: 1500, costUsd: 0.0042 }}
        onModeChange={onModeChange}
        onRequestHarnessSwitch={onRequestHarnessSwitch}
        onDropToRawTerminal={onDropToRawTerminal}
      />,
    );

    expect(screen.getByTestId("pane-mode-structured")).toHaveAttribute("aria-pressed", "true");
    expect(screen.getByTestId("pane-structured-usage")).toHaveTextContent("1.5k tok · $0.0042");

    fireEvent.change(screen.getByTestId("pane-structured-harness-select"), {
      target: { value: "codex" },
    });
    expect(onRequestHarnessSwitch).toHaveBeenCalledWith("codex");

    fireEvent.click(screen.getByTestId("pane-drop-to-raw-terminal"));
    expect(onDropToRawTerminal).toHaveBeenCalledTimes(1);

    fireEvent.click(screen.getByTestId("pane-mode-pty"));
    expect(onModeChange).toHaveBeenCalledWith({ mode: "pty" });
  });
});

describe("MidThreadSwitchConfirmation", () => {
  it("allows editing target model and bounded handoff summary before confirming", () => {
    const onCancel = vi.fn();
    const onConfirm = vi.fn();

    render(
      <MidThreadSwitchConfirmation
        request={{
          fromHarness: "claude",
          toHarness: "codex",
          toModel: null,
          handoffSummary: "Handoff from claude to codex (2 prior messages)",
        }}
        worktreePath="/repo/.ferryx-worktrees/ws-1/dual-mode"
        onCancel={onCancel}
        onConfirm={onConfirm}
      />,
    );

    expect(screen.getByRole("dialog")).toHaveTextContent("Switch harness mid-thread");
    expect(screen.getByTestId("mid-thread-switch-worktree")).toHaveTextContent(
      "/repo/.ferryx-worktrees/ws-1/dual-mode",
    );

    fireEvent.change(screen.getByTestId("mid-thread-switch-model-input"), {
      target: { value: "gpt-5.4" },
    });
    fireEvent.change(screen.getByTestId("mid-thread-handoff-summary"), {
      target: { value: "Edited summary for Codex" },
    });

    fireEvent.click(screen.getByTestId("mid-thread-switch-submit"));
    expect(onConfirm).toHaveBeenCalledWith({
      fromHarness: "claude",
      toHarness: "codex",
      toModel: "gpt-5.4",
      handoffSummary: "Edited summary for Codex",
    });

    fireEvent.click(screen.getByTestId("mid-thread-switch-cancel"));
    expect(onCancel).toHaveBeenCalledTimes(1);
  });
});
