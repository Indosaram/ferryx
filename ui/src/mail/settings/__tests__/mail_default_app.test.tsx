import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";
import { DefaultMailApp } from "../mail_default_app";

const mocks = vi.hoisted(() => ({
  getDefaultMailStatus: vi.fn(),
  makeDefaultMail: vi.fn(),
}));

vi.mock("react-i18next", () => ({ useTranslation: () => ({ t: (key: string) => key }) }));
vi.mock("../../../lib/browserTauri", () => mocks);

describe("DefaultMailApp", () => {
  it("shows the status and changes it only on a click", async () => {
    mocks.getDefaultMailStatus
      .mockResolvedValueOnce({ state: "notDefault", current: "Apple Mail" })
      .mockResolvedValueOnce({ state: "default" });
    mocks.makeDefaultMail.mockResolvedValueOnce({ outcome: "requested" });

    render(<DefaultMailApp />);
    const action = await screen.findByTestId("default-mail-action");
    expect(screen.getByTestId("default-mail-status").textContent).toBe("mailSettings.defaultApp.notDefault");
    expect(screen.getByText("mailSettings.defaultApp.description")).toBeTruthy();
    expect(mocks.makeDefaultMail).not.toHaveBeenCalled();

    fireEvent.click(action);
    await waitFor(() =>
      expect(screen.getByTestId("default-mail-status").textContent).toBe("mailSettings.defaultApp.isDefault"),
    );
    expect(screen.queryByTestId("default-mail-action")).toBeNull();
  });
});
