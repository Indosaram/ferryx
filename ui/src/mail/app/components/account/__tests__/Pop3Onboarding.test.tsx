import { render, screen, fireEvent, waitFor } from "@testing-library/react";
import { describe, it, expect, vi, beforeEach } from "vitest";
import { CredentialsStep } from "../setup/CredentialsStep";
import { TestProviders } from "../../../test/mocks";
import * as api from "../../../api";

vi.mock("../../../api", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../../../api")>()),
  testConnection: vi.fn(async () => true),
  discoverMailSettings: vi.fn(),
}));

describe("POP3 onboarding", () => {
  beforeEach(() => {
    vi.clearAllMocks();
  });

  function renderStep() {
    render(<CredentialsStep providerHint="other" onSuccess={vi.fn()} onBack={vi.fn()} />, {
      wrapper: TestProviders,
    });
    fireEvent.change(screen.getByLabelText("Email address", { exact: false }), {
      target: { value: "a@example.com" },
    });
    fireEvent.change(screen.getByLabelText("Password"), { target: { value: "pw" } });
  }

  it("sends an IMAP request without a protocol field", async () => {
    renderStep();
    fireEvent.change(screen.getAllByLabelText("Host")[0], { target: { value: "imap.example.com" } });
    fireEvent.change(screen.getAllByLabelText("Host")[1], { target: { value: "smtp.example.com" } });
    fireEvent.click(screen.getByRole("button", { name: "Test Connection" }));
    await waitFor(() => expect(api.testConnection).toHaveBeenCalled());
    expect(vi.mocked(api.testConnection).mock.calls[0][0]).not.toHaveProperty("protocol");
  });

  it("uses port 995, states the limits and keeps mail on the server by default", async () => {
    renderStep();
    fireEvent.keyDown(screen.getByLabelText("Incoming mail protocol"), { key: "ArrowDown" });
    fireEvent.keyDown(await screen.findByRole("option", { name: "POP3" }), { key: "Enter" });

    expect(screen.getByRole("note")).toHaveTextContent("POP3");
    expect(screen.getByRole("checkbox")).not.toBeChecked();
    fireEvent.change(screen.getAllByLabelText("Host")[0], { target: { value: "pop.example.com" } });
    fireEvent.change(screen.getAllByLabelText("Host")[1], { target: { value: "smtp.example.com" } });
    fireEvent.click(screen.getByRole("button", { name: "Test Connection" }));

    await waitFor(() => expect(api.testConnection).toHaveBeenCalled());
    expect(vi.mocked(api.testConnection).mock.calls[0][0]).toMatchObject({
      protocol: "pop3",
      pop3_delete_after_download: false,
      imap_host: "pop.example.com",
      imap_port: 995,
    });
    expect(api.discoverMailSettings).not.toHaveBeenCalled();
  });
});
