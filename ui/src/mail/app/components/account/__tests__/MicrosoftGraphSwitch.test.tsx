import { act, render, screen, fireEvent, waitFor } from "@testing-library/react";
import { describe, it, expect, vi, beforeEach } from "vitest";
import { MicrosoftGraphSwitch } from "../MicrosoftGraphSwitch";
import { TestProviders } from "../../../test/mocks";
import * as api from "../../../api";
import { listen } from "../../../events";

vi.mock("../../../api", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../../../api")>()),
  probeMicrosoftAccess: vi.fn(),
  startOAuth2: vi.fn(async () => "state"),
}));
vi.mock("../../../events", () => ({ listen: vi.fn(async () => () => {}) }));

const access = (imap: "ok" | "disabled", switchOffered: boolean) => ({
  account_id: "a1",
  imap,
  smtp: "disabled" as const,
  switch_offered: switchOffered,
});

describe("MicrosoftGraphSwitch", () => {
  beforeEach(() => {
    vi.clearAllMocks();
  });

  it("asks for consent only after the user accepts, and mentions administrator approval", async () => {
    vi.mocked(api.probeMicrosoftAccess).mockResolvedValue(access("disabled", true));
    render(<MicrosoftGraphSwitch accountId="a1" />, { wrapper: TestProviders });

    const accept = await screen.findByRole("button", { name: "Switch to Microsoft Graph" });
    expect(screen.getByText(/administrator/)).toBeInTheDocument();
    expect(api.startOAuth2).not.toHaveBeenCalled();
    fireEvent.click(accept);

    await waitFor(() => expect(api.startOAuth2).toHaveBeenCalledWith("outlook_graph", "a1"));
  });

  it("offers the switch again when the provider refuses the sign-in", async () => {
    let fail: ((event: { event: string; payload: unknown }) => void) | undefined;
    vi.mocked(listen).mockImplementation(async (name, handler) => {
      if (name === "auth-sign-in-failed") fail = handler as typeof fail;
      return () => {};
    });
    vi.mocked(api.probeMicrosoftAccess).mockResolvedValue(access("disabled", true));
    render(<MicrosoftGraphSwitch accountId="a1" />, { wrapper: TestProviders });
    const accept = await screen.findByRole("button", { name: "Switch to Microsoft Graph" });
    fireEvent.click(accept);
    await waitFor(() => expect(api.startOAuth2).toHaveBeenCalled());

    act(() => fail?.({ event: "auth-sign-in-failed", payload: { state: "state" } }));

    expect(await screen.findByRole("alert")).toHaveTextContent("Failed to sign in");
    expect(accept).toBeEnabled();
  });

  it("renders nothing for a working account", async () => {
    vi.mocked(api.probeMicrosoftAccess).mockResolvedValue(access("ok", false));
    render(<MicrosoftGraphSwitch accountId="a1" />, { wrapper: TestProviders });

    await waitFor(() => expect(api.probeMicrosoftAccess).toHaveBeenCalledWith("a1"));
    expect(screen.queryByRole("button", { name: "Switch to Microsoft Graph" })).not.toBeInTheDocument();
  });
});
