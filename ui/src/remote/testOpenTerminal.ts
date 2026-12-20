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
  flushSync(() => {
    fireEvent.click(screen.getByRole("button", { name: "More actions" }));
  });
  fireEvent.click(screen.getByTestId("overflow-action-open-terminal"));
}

/** True once the authenticated workspace top bar is mounted (desktop or mobile). */
export function hasRemoteWorkspaceHeader(): boolean {
  return (
    screen.queryByTestId("remote-view-mode-terminal") !== null ||
    screen.queryByTestId("mobile-top-bar") !== null
  );
}
