import { fireEvent, screen } from "@testing-library/react";
import { flushSync } from "react-dom";

/** Switches RemoteApp into Terminal view on both desktop (header toggle) and phone (More actions menu). */
export function openRemoteTerminalView(): void {
  const direct = screen.queryByTestId("remote-view-mode-terminal");
  if (direct) {
    fireEvent.click(direct);
    return;
  }
  if (screen.queryByTestId("remote-terminal")) return;
  pickOverflowAction("overflow-action-open-terminal");
}

/** True once the authenticated workspace top bar is mounted (desktop or mobile). */
export function hasRemoteWorkspaceHeader(): boolean {
  return (
    screen.queryByTestId("remote-view-mode-terminal") !== null ||
    screen.queryByTestId("mobile-top-bar") !== null
  );
}

/** Opens the overflow sheet and picks one of its actions (the phone's home for view switches). */
function pickOverflowAction(testId: string): void {
  flushSync(() => {
    fireEvent.click(screen.getByRole("button", { name: "More actions" }));
  });
  fireEvent.click(screen.getByTestId(testId));
}

/** Switches RemoteApp back to Chat: the header's Back to chat, or the phone's More actions menu. */
export function openRemoteChatView(): void {
  const direct = screen.queryByTestId("remote-view-mode-chat");
  if (direct) {
    fireEvent.click(direct);
    return;
  }
  pickOverflowAction("overflow-action-open-chat");
}

/**
 * Opens the Sessions sheet: the desktop-width top bar's Sessions counter, or on the phone the
 * session title (a switcher once more than one session is open) or the More actions menu.
 */
export function openRemoteSessionSwitcher(): void {
  const direct =
    screen.queryByRole("button", { name: /^Sessions \(/ }) ?? screen.queryByTestId("mobile-topbar-session-switcher");
  if (direct) {
    fireEvent.click(direct);
    return;
  }
  pickOverflowAction("overflow-action-switch-session");
}
