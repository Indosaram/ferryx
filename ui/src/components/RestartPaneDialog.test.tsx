import "./worktree-disk-test-dom";
import { cleanup, fireEvent, render } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import { RestartPaneDialog } from "./RestartPaneDialog";

afterEach(cleanup);

const baseProps = {
  agentName: "Claude",
  canResume: true,
  onCancel: vi.fn(),
  onResume: vi.fn(),
  onFreshShell: vi.fn(),
};

describe("RestartPaneDialog", () => {
  it("offers resume and plain-shell restart for a resumable agent", () => {
    const props = { ...baseProps, onResume: vi.fn(), onFreshShell: vi.fn() };
    const { getByTestId } = render(<RestartPaneDialog {...props} />);

    fireEvent.click(getByTestId("restart-pane-resume"));
    expect(props.onResume).toHaveBeenCalledTimes(1);

    fireEvent.click(getByTestId("restart-pane-shell"));
    expect(props.onFreshShell).toHaveBeenCalledTimes(1);
  });

  it("omits the resume choice when the provider session cannot continue", () => {
    const { queryByTestId, getByTestId } = render(
      <RestartPaneDialog {...baseProps} canResume={false} />,
    );

    expect(queryByTestId("restart-pane-resume")).toBeNull();
    expect(getByTestId("restart-pane-shell")).toBeTruthy();
  });

  it("states that a non-resumable restart ends the session", () => {
    const { getByTestId } = render(<RestartPaneDialog {...baseProps} canResume={false} />);

    // The old single-click path silently dropped the agent; the destructive choice must say so.
    expect(getByTestId("restart-pane-drop-notice").textContent).toContain("ends this");
    expect(getByTestId("restart-pane-shell").textContent).toContain("End session");
  });

  it("keeps the plain-shell label neutral when resuming is offered", () => {
    const { getByTestId, queryByTestId } = render(<RestartPaneDialog {...baseProps} />);

    expect(queryByTestId("restart-pane-drop-notice")).toBeNull();
    expect(getByTestId("restart-pane-shell").textContent).toBe("Restart as plain shell");
  });

  it("cancels on Escape and on backdrop click without choosing", () => {
    const onCancel = vi.fn();
    const onResume = vi.fn();
    const onFreshShell = vi.fn();
    const { getByRole } = render(
      <RestartPaneDialog {...baseProps} onCancel={onCancel} onResume={onResume} onFreshShell={onFreshShell} />,
    );

    fireEvent.keyDown(window, { key: "Escape" });
    expect(onCancel).toHaveBeenCalledTimes(1);

    fireEvent.mouseDown(getByRole("dialog").parentElement!);
    expect(onCancel).toHaveBeenCalledTimes(2);
    expect(onResume).not.toHaveBeenCalled();
    expect(onFreshShell).not.toHaveBeenCalled();
  });

  it("focuses the primary action on mount and supports keyboard navigation and Enter confirmation", () => {
    const onCancel = vi.fn();
    const onResume = vi.fn();
    const onFreshShell = vi.fn();
    const { getByTestId, getByRole } = render(
      <RestartPaneDialog {...baseProps} onCancel={onCancel} onResume={onResume} onFreshShell={onFreshShell} />,
    );

    const resumeButton = getByTestId("restart-pane-resume");
    const shellButton = getByTestId("restart-pane-shell");
    const cancelButton = getByRole("button", { name: "Cancel" });

    expect(document.activeElement).toBe(resumeButton);

    // Enter confirms the focused primary action once (ignoring key repeat).
    fireEvent.keyDown(resumeButton, { key: "Enter", repeat: true });
    expect(onResume).not.toHaveBeenCalled();
    fireEvent.keyDown(resumeButton, { key: "Enter" });
    expect(onResume).toHaveBeenCalledTimes(1);

    // Shift+Arrow does not hijack text selection inside the dialog body.
    fireEvent.keyDown(resumeButton, { key: "ArrowDown", shiftKey: true });
    expect(document.activeElement).toBe(resumeButton);

    // ArrowDown and Tab move through resume -> shell -> cancel -> resume (trapped).
    fireEvent.keyDown(resumeButton, { key: "ArrowDown" });
    expect(document.activeElement).toBe(shellButton);
    fireEvent.keyDown(shellButton, { key: "Enter" });
    expect(onFreshShell).toHaveBeenCalledTimes(1);

    fireEvent.keyDown(shellButton, { key: "Tab" });
    expect(document.activeElement).toBe(cancelButton);
    fireEvent.keyDown(cancelButton, { key: "Enter" });
    expect(onCancel).toHaveBeenCalledTimes(1);

    fireEvent.keyDown(cancelButton, { key: "ArrowDown" });
    expect(document.activeElement).toBe(resumeButton);

    fireEvent.keyDown(resumeButton, { key: "ArrowUp" });
    expect(document.activeElement).toBe(cancelButton);

    fireEvent.keyDown(cancelButton, { key: "Home" });
    expect(document.activeElement).toBe(resumeButton);

    fireEvent.keyDown(resumeButton, { key: "End" });
    expect(document.activeElement).toBe(cancelButton);
  });

  it("focuses the plain-shell button when resume is unavailable and restores focus to opener on close", () => {
    const opener = document.createElement("textarea");
    document.body.appendChild(opener);
    opener.focus();

    const onFreshShell = vi.fn();
    const { getByTestId, unmount } = render(
      <RestartPaneDialog {...baseProps} canResume={false} onFreshShell={onFreshShell} />,
    );

    const shellButton = getByTestId("restart-pane-shell");
    expect(document.activeElement).toBe(shellButton);

    // IME composition Enter must not trigger restart.
    fireEvent.keyDown(shellButton, { key: "Enter", isComposing: true });
    expect(onFreshShell).not.toHaveBeenCalled();

    fireEvent.keyDown(shellButton, { key: "Enter" });
    expect(onFreshShell).toHaveBeenCalledTimes(1);

    unmount();
    expect(document.activeElement).toBe(opener);
    opener.remove();
  });
});
