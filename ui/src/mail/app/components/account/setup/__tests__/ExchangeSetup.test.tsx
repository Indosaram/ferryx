import { render, screen, fireEvent, waitFor } from "@testing-library/react";
import { describe, it, expect, vi, beforeEach } from "vitest";
import { ExchangeSetup } from "../ExchangeSetup";
import { TestProviders } from "../../../../test/mocks";
import * as api from "../../../../api";

vi.mock("../../../../api", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../../../../api")>()),
  testConnection: vi.fn(async () => true),
  createAccount: vi.fn(async () => ({ id: "account-1" })),
  discoverExchange: vi.fn(),
}));

describe("Exchange setup", () => {
  beforeEach(() => {
    vi.clearAllMocks();
  });

  function renderForm(onSuccess = vi.fn()) {
    render(<ExchangeSetup onSuccess={onSuccess} onBack={vi.fn()} />, { wrapper: TestProviders });
    fireEvent.change(screen.getByLabelText("Email address", { exact: false }), {
      target: { value: "ann@corp.example" },
    });
    fireEvent.change(screen.getByLabelText("Password"), { target: { value: "pw" } });
  }

  it("asks before the password goes to Autodiscover", async () => {
    vi.mocked(api.discoverExchange).mockResolvedValue({
      status: "found",
      url: "https://mail.corp.example/EWS/Exchange.asmx",
    });
    renderForm();
    fireEvent.click(screen.getByRole("button", { name: "Find server automatically" }));
    expect(screen.getByText("autodiscover.corp.example")).toBeInTheDocument();
    expect(api.discoverExchange).not.toHaveBeenCalled();

    fireEvent.click(screen.getByRole("button", { name: "Send and search" }));
    await waitFor(() =>
      expect(screen.getByLabelText("Server address")).toHaveValue("https://mail.corp.example/EWS/Exchange.asmx"),
    );
  });

  it("asks again before the password follows a redirect", async () => {
    const redirected = "https://auto.other.example/autodiscover/autodiscover.xml";
    vi.mocked(api.discoverExchange)
      .mockResolvedValueOnce({ status: "redirect", url: redirected, email: null })
      .mockResolvedValueOnce({ status: "manual", reason: "none" });
    renderForm();
    fireEvent.click(screen.getByRole("button", { name: "Find server automatically" }));
    fireEvent.click(screen.getByRole("button", { name: "Send and search" }));

    expect(await screen.findByText(redirected)).toBeInTheDocument();
    expect(api.discoverExchange).toHaveBeenCalledTimes(1);

    fireEvent.click(screen.getByRole("button", { name: "Send and search" }));
    await waitFor(() => expect(api.discoverExchange).toHaveBeenCalledTimes(2));
    expect(vi.mocked(api.discoverExchange).mock.calls[1][0]).toMatchObject({ url: redirected, redirects: 1 });
  });

  it("adds the account with the service address for both directions", async () => {
    const onSuccess = vi.fn();
    renderForm(onSuccess);
    fireEvent.change(screen.getByLabelText("Server address"), { target: { value: "mail.corp.example" } });
    fireEvent.click(screen.getByRole("button", { name: "Add account" }));

    await waitFor(() => expect(onSuccess).toHaveBeenCalledWith("account-1"));
    expect(vi.mocked(api.createAccount).mock.calls[0][0]).toMatchObject({
      protocol: "ews",
      imap_host: "mail.corp.example",
      smtp_host: "mail.corp.example",
      username: "ann@corp.example",
    });
  });

  it("shows why the server refused and creates nothing", async () => {
    vi.mocked(api.testConnection).mockRejectedValue(new Error("add it with Microsoft sign-in"));
    renderForm();
    fireEvent.change(screen.getByLabelText("Server address"), { target: { value: "outlook.office365.com" } });
    fireEvent.click(screen.getByRole("button", { name: "Add account" }));

    expect(await screen.findByRole("alert")).toBeInTheDocument();
    expect(screen.getByTestId("error-detail")).toHaveTextContent("Microsoft sign-in");
    expect(api.createAccount).not.toHaveBeenCalled();
  });
});
