import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { VaultSecretsSection } from "./VaultSecretsSection";

const vault = vi.hoisted(() => ({
  listVaultSecrets: vi.fn(),
  addVaultSecret: vi.fn(),
  deleteVaultSecret: vi.fn(),
  getVaultItem: vi.fn(),
  patchVaultItem: vi.fn(),
  revealVaultSecret: vi.fn(),
}));

vi.mock("../../../lib/vault", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../../../lib/vault")>()),
  listVaultSecrets: vault.listVaultSecrets,
  addVaultSecret: vault.addVaultSecret,
  deleteVaultSecret: vault.deleteVaultSecret,
  getVaultItem: vault.getVaultItem,
  patchVaultItem: vault.patchVaultItem,
  revealVaultSecret: vault.revealVaultSecret,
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

  it("shows a plain read failure rather than claiming there are no items", async () => {
    vault.listVaultSecrets.mockRejectedValue({ code: "METHOD_NOT_AVAILABLE", message: "method is not available" });
    render(<VaultSecretsSection />);
    expect(await screen.findByRole("alert")).toHaveTextContent("This version of Ferryx doesn't support this yet.");
    expect(screen.getByTestId("error-detail")).toHaveTextContent("METHOD_NOT_AVAILABLE");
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
    expect(await screen.findByRole("alert")).toHaveTextContent("This action isn't allowed by your vault policy.");
    expect(screen.getByTestId("error-detail")).toHaveTextContent("POLICY_DENIED");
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

  it("reports a plain delete failure and keeps the code in Details", async () => {
    vault.deleteVaultSecret.mockRejectedValue({ code: "ITEM_NOT_FOUND", message: "gone" });
    render(<VaultSecretsSection />);
    fireEvent.click(await screen.findByTestId("vault-secret-delete"));
    expect(await screen.findByRole("alert")).toHaveTextContent("That item no longer exists.");
    expect(screen.getByTestId("error-detail")).toHaveTextContent("ITEM_NOT_FOUND");
    expect(screen.getByTestId("vault-secret-row")).toBeInTheDocument();
  });

  it("edits delivery without resending the stored value", async () => {
    vault.getVaultItem.mockResolvedValue({
      id: "item-1", kind: "api_key", title: "OpenAI", tags: [], hasUsername: false, settings: {},
    });
    vault.patchVaultItem.mockResolvedValue(undefined);
    render(<VaultSecretsSection />);
    fireEvent.click(await screen.findByTestId("vault-secret-edit"));
    fireEvent.change(await screen.findByTestId("vault-secret-hosts"), { target: { value: "api.openai.com" } });
    expect(screen.getByTestId("vault-secret-save")).toBeDisabled();
    fireEvent.change(screen.getByTestId("vault-secret-header"), { target: { value: "Authorization" } });
    fireEvent.click(screen.getByTestId("vault-secret-save"));
    await vi.waitFor(() => expect(vault.patchVaultItem).toHaveBeenCalled());
    const [id, patch] = vault.patchVaultItem.mock.calls[0];
    expect(id).toBe("item-1");
    expect(patch.secret).toBeUndefined();
    expect(patch.settings).toMatchObject({
      "kfx.http.hosts": "api.openai.com",
      "kfx.http.header": "Authorization",
      "kfx.provider": null,
    });
  });

  it("shows a revealed value and hides it on the next click", async () => {
    vault.revealVaultSecret.mockResolvedValue("sk-live-PLACEHOLDER");
    render(<VaultSecretsSection />);
    fireEvent.click(await screen.findByTestId("vault-secret-reveal"));
    await vi.waitFor(() => expect(screen.getByTestId("vault-secret-revealed")).toHaveTextContent("sk-live-PLACEHOLDER"));
    fireEvent.click(screen.getByTestId("vault-secret-reveal"));
    expect(document.body.innerHTML).not.toContain("sk-live-PLACEHOLDER");
  });
});
