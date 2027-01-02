import "./worktree-disk-test-dom";
import { cleanup, fireEvent, render } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import { ConfirmCloseTabDialog } from "./ConfirmCloseTabDialog";

afterEach(cleanup);

describe("ConfirmCloseTabDialog", () => {
  it("focuses the confirm action on mount and supports keyboard navigation, Enter, and Escape", () => {
    const opener = document.createElement("textarea");
    document.body.appendChild(opener);
    opener.focus();

    const onCancel = vi.fn();
    const onConfirm = vi.fn();
    const { getByRole, unmount } = render(
      <ConfirmCloseTabDialog
        tabLabel="main"
        kind="pane"
        liveSessionCount={1}
        activeAgentCount={1}
        onCancel={onCancel}
        onConfirm={onConfirm}
      />,
    );

    const cancelButton = getByRole("button", { name: "Cancel" });
    const confirmButton = getByRole("button", { name: "Close pane" });

    expect(document.activeElement).toBe(confirmButton);

    // Repeated or IME-composing Enter does not confirm.
    fireEvent.keyDown(confirmButton, { key: "Enter", repeat: true });
    fireEvent.keyDown(confirmButton, { key: "Enter", isComposing: true });
    expect(onConfirm).not.toHaveBeenCalled();

    fireEvent.keyDown(confirmButton, { key: "Enter" });
    expect(onConfirm).toHaveBeenCalledTimes(1);

    // Shift+Arrow does not hijack text selection inside the dialog body.
    fireEvent.keyDown(confirmButton, { key: "ArrowLeft", shiftKey: true });
    expect(document.activeElement).toBe(confirmButton);

    // ArrowLeft / Tab cycle cleanly between Cancel and Close pane without escaping the dialog.
    fireEvent.keyDown(confirmButton, { key: "ArrowLeft" });
    expect(document.activeElement).toBe(cancelButton);
    fireEvent.keyDown(cancelButton, { key: "Enter" });
    expect(onCancel).toHaveBeenCalledTimes(1);

    fireEvent.keyDown(cancelButton, { key: "Tab" });
    expect(document.activeElement).toBe(confirmButton);

    fireEvent.keyDown(confirmButton, { key: "Tab" });
    expect(document.activeElement).toBe(cancelButton);

    fireEvent.keyDown(window, { key: "Escape" });
    expect(onCancel).toHaveBeenCalledTimes(2);

    unmount();
    expect(document.activeElement).toBe(opener);
    opener.remove();
  });
});
