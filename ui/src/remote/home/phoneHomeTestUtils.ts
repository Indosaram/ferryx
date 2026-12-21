// Test helper: open the worktree picker on whichever phone surface is showing. On the phone
// home (no session open yet) the picker is the Worktrees screen the panel's "+" opens; on the
// phone Session screen it is that same screen behind Back; elsewhere it is the "Change workspace
// context" drawer.
import { act, fireEvent, screen, waitFor } from "@testing-library/react";

export async function openWorkspacePicker(options: { timeout?: number } = {}): Promise<HTMLElement> {
  const trigger = await waitFor(
    () => {
      const found =
        screen.queryByTestId("phone-panel-start-session") ??
        screen.queryByTestId("remote-worktrees-inline") ??
        screen.queryByRole("button", { name: /Change workspace context/i }) ??
        screen.queryByTestId("mobile-session-back");
      if (!found) throw new Error("Neither the panel's start button nor the workspace context trigger is rendered");
      return found;
    },
    options.timeout === undefined ? undefined : { timeout: options.timeout },
  );
  // The Worktrees screen the panel's "+" opens is already the picker when it is showing.
  if (trigger.getAttribute("data-testid") === "remote-worktrees-inline") return trigger;
  // A phone Session screen has no context switcher: its Back returns to the Worktrees home.
  const onHome = ["phone-panel-start-session", "mobile-session-back"].includes(trigger.getAttribute("data-testid") ?? "");
  if (onHome || (trigger.getAttribute("aria-expanded") !== null && trigger.getAttribute("aria-expanded") !== "true")) {
    act(() => {
      fireEvent.click(trigger);
    });
  }
  return waitFor(() => {
    // Back can land on another home tab; the Worktrees tab is one tap from there.
    const worktreesTab = onHome ? screen.queryByTestId("phone-panel-start-session") : null;
    if (worktreesTab && worktreesTab.getAttribute("aria-current") !== "page") {
      act(() => {
        fireEvent.click(worktreesTab);
      });
    }
    const picker = onHome
      ? screen.queryByTestId("remote-worktrees-inline")
      : (screen.queryByRole("dialog", { name: "Workspace context" }) ?? screen.queryByTestId("remote-desktop-sidebar"));
    if (!picker) throw new Error("The worktree picker did not open");
    return picker;
  });
}
