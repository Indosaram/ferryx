import { fireEvent, render, screen } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";
import { MailPaneWidthContext } from "../../app/pane_width";

vi.mock("../store", () => ({ mailSettingsStore: { readSettings: vi.fn().mockResolvedValue([]) } }));
vi.mock("../mail_accounts", () => ({ MailAccountsPane: () => <button type="button">accounts pane</button> }));
vi.mock("../mail_behavior", () => ({ MailBehaviorPane: () => null }));
vi.mock("../mail_calendar", () => ({ MailCalendarPane: () => null }));
vi.mock("../mail_overview", () => ({ MailPane: () => null }));
vi.mock("../mail_rules", () => ({ MailRulesPane: () => null }));
vi.mock("../mail_security", () => ({ MailSecurityPane: () => null }));
vi.mock("../mail_signatures", () => ({ MailSignaturesPane: () => null }));

const { MailSettings } = await import("../MailSettings");

describe("MailSettings overlay", () => {
  it("is a modal dialog that Escape closes", () => {
    const onClose = vi.fn();
    render(<MailSettings initialPane="mail-accounts" onClose={onClose} />);
    const dialog = screen.getByRole("dialog");
    expect(dialog).toHaveAttribute("aria-modal", "true");
    fireEvent.keyDown(screen.getByText("accounts pane"), { key: "Escape" });
    expect(onClose).toHaveBeenCalledOnce();
  });

  it("lays out by the mail pane's width, not the window's", () => {
    const { rerender } = render(
      <MailPaneWidthContext.Provider value={500}>
        <MailSettings initialPane="mail-accounts" onClose={vi.fn()} />
      </MailPaneWidthContext.Provider>,
    );
    expect(screen.getByTestId("mail-settings").className).toContain("flex-col");
    rerender(
      <MailPaneWidthContext.Provider value={1200}>
        <MailSettings initialPane="mail-accounts" onClose={vi.fn()} />
      </MailPaneWidthContext.Provider>,
    );
    expect(screen.getByTestId("mail-settings").className).toContain("flex-row");
  });
});
