import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { VaultSecretsSection } from "./VaultSecretsSection";

const vault = vi.hoisted(() => ({
  listVaultSecrets: vi.fn(),
  addVaultSecret: vi.fn(),
  deleteVaultSecret: vi.fn(),
}));

vi.mock("../../../lib/vault", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../../../lib/vault")>()),
  listVaultSecrets: vault.listVaultSecrets,
  addVaultSecret: vault.addVaultSecret,
  deleteVaultSecret: vault.deleteVaultSecret,
}));

const existing = {
  id: "item-1",
  kind: "api_key" as const,
  title: "OpenAI",
  tags: ["cloud-host"],
  origin: "https://api.openai.com",
  version: 3,
};

function fillDraft(value: string) {
  fireEvent.change(screen.getByTestId("vault-secret-title"), { target: { value: "Stripe" } });
  fireEvent.change(screen.getByTestId("vault-secret-value"), { target: { value } });
}

describe("VaultSecretsSection", () => {
  beforeEach(() => {
    vi.resetAllMocks();
    vault.listVaultSecrets.mockResolvedValue([existing]);
    vault.addVaultSecret.mockResolvedValue("item-2");
    vault.deleteVaultSecret.mockResolvedValue(undefined);
  });
  afterEach(cleanup);

  it("lists what the broker reports", async () => {
    render(<VaultSecretsSection />);
    expect(await screen.findByTestId("vault-secret-row")).toHaveTextContent("OpenAI");
    expect(screen.getByTestId("vault-secret-row")).toHaveTextContent("API key");
  });

  it("shows an empty state when nothing is stored", async () => {
    vault.listVaultSecrets.mockResolvedValue([]);
    render(<VaultSecretsSection />);
    expect(await screen.findByTestId("vault-secrets-empty")).toBeInTheDocument();
  });

  it("shows a structured read failure rather than claiming there are no items", async () => {
    vault.listVaultSecrets.mockRejectedValue({ code: "METHOD_NOT_AVAILABLE", message: "method is not available" });
    render(<VaultSecretsSection />);
    expect(await screen.findByRole("alert")).toHaveTextContent("METHOD_NOT_AVAILABLE");
  });

  it("sends the typed value once and clears it as soon as the broker answers", async () => {
    render(<VaultSecretsSection />);
    fillDraft("sk-live-PLACEHOLDER");
    fireEvent.click(screen.getByTestId("vault-secret-add"));
    await vi.waitFor(() =>
      expect(vault.addVaultSecret).toHaveBeenCalledWith({
        kind: "api_key",
        title: "Stripe",
        origin: undefined,
        tags: [],
        secret: "sk-live-PLACEHOLDER",
      }),
    );
    await vi.waitFor(() => expect(screen.getByTestId("vault-secret-value")).toHaveValue(""));
  });

  it("clears the typed value even when the add fails", async () => {
    vault.addVaultSecret.mockRejectedValue({ code: "POLICY_DENIED", message: "policy refused this item" });
    render(<VaultSecretsSection />);
    fillDraft("sk-live-PLACEHOLDER");
    fireEvent.click(screen.getByTestId("vault-secret-add"));
    expect(await screen.findByRole("alert")).toHaveTextContent("POLICY_DENIED");
    expect(screen.getByTestId("vault-secret-value")).toHaveValue("");
  });

  it("keeps the typed value out of the document after a successful add", async () => {
    render(<VaultSecretsSection />);
    fillDraft("sk-live-PLACEHOLDER");
    fireEvent.click(screen.getByTestId("vault-secret-add"));
    await vi.waitFor(() => expect(screen.getByTestId("vault-secret-value")).toHaveValue(""));
    expect(document.body.innerHTML).not.toContain("sk-live-PLACEHOLDER");
  });

  it("clears the typed value when the section unmounts mid-edit", async () => {
    const { unmount } = render(<VaultSecretsSection />);
    fillDraft("sk-live-PLACEHOLDER");
    unmount();
    expect(document.body.innerHTML).not.toContain("sk-live-PLACEHOLDER");
  });

  it("will not submit an empty value", async () => {
    render(<VaultSecretsSection />);
    fireEvent.change(screen.getByTestId("vault-secret-title"), { target: { value: "Stripe" } });
    expect(screen.getByTestId("vault-secret-add")).toBeDisabled();
  });

  it("deletes an item and drops the row", async () => {
    render(<VaultSecretsSection />);
    fireEvent.click(await screen.findByTestId("vault-secret-delete"));
    await vi.waitFor(() => expect(vault.deleteVaultSecret).toHaveBeenCalledWith("item-1"));
    await vi.waitFor(() => expect(screen.queryByTestId("vault-secret-row")).toBeNull());
  });

  it("reports a delete failure as a structured code", async () => {
    vault.deleteVaultSecret.mockRejectedValue({ code: "ITEM_NOT_FOUND", message: "gone" });
    render(<VaultSecretsSection />);
    fireEvent.click(await screen.findByTestId("vault-secret-delete"));
    expect(await screen.findByRole("alert")).toHaveTextContent("ITEM_NOT_FOUND");
    expect(screen.getByTestId("vault-secret-row")).toBeInTheDocument();
  });
});
