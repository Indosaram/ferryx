import { act, cleanup, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import { NativeTerminalVisibilityProvider } from "../lib/nativeTerminalVisibility";
import { useMailPaneVisible } from "../mail/app/pane_scope";
import { MailPane } from "./MailPane";

vi.mock("../mail/app/app", () => ({
  MailRoot: function MockMailRoot() {
    const visible = useMailPaneVisible();
    return <div data-testid="mock-mail-root" data-visible={String(visible)} />;
  },
}));

vi.mock("../mail/app/i18n", () => ({}));

vi.mock("../mail/settings/MailSettings", () => ({
  MailSettings: ({ initialPane }: { initialPane: string }) => (
    <div data-testid="mock-mail-settings" data-pane={initialPane} />
  ),
}));

afterEach(cleanup);

describe("MailPane", () => {
  it("combines its visible prop with enclosing NativeTerminalVisibilityProvider visibility and gates settings events", async () => {
    render(
      <>
        <NativeTerminalVisibilityProvider visible={false}>
          <div data-testid="worktree-split-host">
            <MailPane visible={true} />
          </div>
        </NativeTerminalVisibilityProvider>
        <div data-testid="mail-mode-host">
          <MailPane visible={true} trafficLightClearancePx={24} />
        </div>
      </>,
    );

    const roots = await screen.findAllByTestId("mock-mail-root");
    expect(roots).toHaveLength(2);
    expect(roots[0]).toHaveAttribute("data-visible", "false");
    expect(roots[1]).toHaveAttribute("data-visible", "true");

    const panes = screen.getAllByTestId("mail-pane");
    expect(panes[0]).toHaveAttribute("hidden");
    expect(panes[1]).not.toHaveAttribute("hidden");
    expect(panes[1].style.getPropertyValue("--mail-traffic-light-clearance")).toBe("24px");
    expect(panes[1].style.getPropertyValue("--mail-traffic-light-top-clearance")).toBe("36px");

    act(() => {
      window.dispatchEvent(new CustomEvent("ferryx:mail-open-settings", { detail: { pane: "mail-security" } }));
    });

    const settingsDialogs = await screen.findAllByTestId("mock-mail-settings");
    expect(settingsDialogs).toHaveLength(1);
    expect(settingsDialogs[0]).toHaveAttribute("data-pane", "mail-security");
    expect(screen.getByTestId("mail-mode-host")).toContainElement(settingsDialogs[0]);
  });
});
