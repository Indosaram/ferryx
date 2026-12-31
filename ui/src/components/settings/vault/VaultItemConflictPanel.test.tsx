import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import type { VaultItemVersionSummary, VaultSecretSummary } from "../../../lib/vault";
import { VaultSecretsSection } from "./VaultSecretsSection";

const vault = vi.hoisted(() => ({
  listVaultSecrets: vi.fn(),
  addVaultSecret: vi.fn(),
  deleteVaultSecret: vi.fn(),
  listVaultItemVersions: vi.fn(),
  resolveVaultItem: vi.fn(),
  restoreVaultItem: vi.fn(),
  listRestorableVaultItems: vi.fn(),
  revealVaultSecret: vi.fn(),
  listVaultDevices: vi.fn(),
}));

vi.mock("../../../lib/vault", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../../../lib/vault")>()),
  listVaultSecrets: vault.listVaultSecrets,
  addVaultSecret: vault.addVaultSecret,
  deleteVaultSecret: vault.deleteVaultSecret,
  listVaultItemVersions: vault.listVaultItemVersions,
  resolveVaultItem: vault.resolveVaultItem,
  restoreVaultItem: vault.restoreVaultItem,
  listRestorableVaultItems: vault.listRestorableVaultItems,
  revealVaultSecret: vault.revealVaultSecret,
  listVaultDevices: vault.listVaultDevices,
}));

const conflictedItem: VaultSecretSummary = {
  id: "item-stripe",
  kind: "api_key",
  title: "Stripe Prod (MacBook)",
  tags: ["billing", "prod"],
  origin: "https://api.stripe.com",
  version: 4,
};

const revA: VaultItemVersionSummary = {
  rev: "rev-macbook-aaa",
  kind: "api_key",
  title: "Stripe Prod (MacBook)",
  origin: "https://api.stripe.com",
  tags: ["billing", "macbook"],
  editedAt: 1_735_200_000,
  writer: "dev-macbook",
  deleted: false,
  restorable: false,
};

const revB: VaultItemVersionSummary = {
  rev: "rev-studio-bbb",
  kind: "api_key",
  title: "Stripe Prod (Studio)",
  origin: "https://dashboard.stripe.com",
  tags: ["billing", "studio"],
  editedAt: 1_735_200_120,
  writer: "dev-studio",
  deleted: false,
  restorable: false,
};

describe("Vault item conflict resolution and restore", () => {
  beforeEach(() => {
    vi.resetAllMocks();
    vault.listVaultSecrets.mockResolvedValue([conflictedItem]);
    vault.listVaultItemVersions.mockResolvedValue([revA, revB]);
    vault.resolveVaultItem.mockResolvedValue({
      keptId: "item-stripe",
      createdIds: [],
      version: 5,
    });
    vault.restoreVaultItem.mockResolvedValue({ ok: true, version: 6 });
    vault.listRestorableVaultItems.mockResolvedValue([]);
    vault.revealVaultSecret.mockResolvedValue("sk-live-SUPER-SECRET-VALUE");
    vault.listVaultDevices.mockResolvedValue([
      { deviceId: "dev-macbook", name: "MacBook Pro" },
      { deviceId: "dev-studio", name: "Studio Mac" },
    ]);
  });

  afterEach(cleanup);

  it("shows Two versions metadata comparison and never reveals secret values before presence-gated reveal", async () => {
    render(<VaultSecretsSection />);

    expect(await screen.findByTestId("vault-conflict-heading")).toHaveTextContent("Two versions");
    expect(screen.getByTestId("vault-secret-conflict-badge")).toHaveTextContent("Two versions");

    const cards = screen.getAllByTestId("vault-conflict-version");
    expect(cards).toHaveLength(2);
    expect(cards[0]).toHaveTextContent("Stripe Prod (MacBook)");
    expect(cards[0]).toHaveTextContent("https://api.stripe.com");
    expect(cards[0]).toHaveTextContent("billing, macbook");
    expect(cards[0]).toHaveTextContent("MacBook Pro");
    expect(cards[1]).toHaveTextContent("Stripe Prod (Studio)");
    expect(cards[1]).toHaveTextContent("https://dashboard.stripe.com");
    expect(cards[1]).toHaveTextContent("billing, studio");
    expect(cards[1]).toHaveTextContent("Studio Mac");

    // Secrets MUST NOT be requested or rendered before the owner triggers presence-gated Reveal.
    expect(vault.revealVaultSecret).not.toHaveBeenCalled();
    expect(screen.getAllByTestId("vault-conflict-secret-masked")).toHaveLength(2);
    expect(screen.queryByTestId("vault-conflict-revealed-secret")).toBeNull();
    expect(document.body.innerHTML).not.toContain("sk-live-SUPER-SECRET-VALUE");
  });

  it("reveals the secret only after presence confirmation passes and clears it when hidden or unmounted", async () => {
    const { unmount } = render(<VaultSecretsSection />);
    await screen.findByTestId("vault-conflict-panel");

    // Presence denied keeps the secret hidden and shows a plain error with detail behind Details.
    vault.revealVaultSecret.mockRejectedValueOnce({
      code: "PRESENCE_DENIED",
      message: "user presence was not confirmed",
    });
    fireEvent.click(screen.getByTestId("vault-conflict-reveal"));
    const alert = await screen.findByRole("alert");
    expect(alert).toHaveTextContent("Confirmation was cancelled.");
    expect(screen.getByTestId("error-detail")).toHaveTextContent("PRESENCE_DENIED");
    expect(screen.queryByTestId("vault-conflict-revealed-secret")).toBeNull();
    expect(document.body.innerHTML).not.toContain("sk-live-SUPER-SECRET-VALUE");

    // Presence approved shows the secret until Hide or unmount.
    vault.revealVaultSecret.mockResolvedValueOnce("sk-live-SUPER-SECRET-VALUE");
    fireEvent.click(screen.getByTestId("vault-conflict-reveal"));
    expect(await screen.findByTestId("vault-conflict-revealed-secret")).toHaveTextContent(
      "sk-live-SUPER-SECRET-VALUE",
    );

    fireEvent.click(screen.getByTestId("vault-conflict-hide-secret"));
    expect(screen.queryByTestId("vault-conflict-revealed-secret")).toBeNull();
    expect(document.body.innerHTML).not.toContain("sk-live-SUPER-SECRET-VALUE");

    // Also cleared on unmount if left revealed.
    vault.revealVaultSecret.mockResolvedValueOnce("sk-live-UNMOUNT-TEST");
    fireEvent.click(screen.getByTestId("vault-conflict-reveal"));
    await screen.findByTestId("vault-conflict-revealed-secret");
    unmount();
    expect(document.body.innerHTML).not.toContain("sk-live-UNMOUNT-TEST");
  });

  it("resolves with Keep this (mode: one) using the first head rev", async () => {
    render(<VaultSecretsSection />);
    await screen.findByTestId("vault-conflict-panel");

    vault.listVaultItemVersions.mockResolvedValueOnce([revA]);
    fireEvent.click(screen.getByTestId("vault-conflict-keep-this"));

    await vi.waitFor(() =>
      expect(vault.resolveVaultItem).toHaveBeenCalledWith("item-stripe", "rev-macbook-aaa", "one"),
    );
    await vi.waitFor(() => expect(screen.queryByTestId("vault-conflict-panel")).toBeNull());
  });

  it("resolves with Keep other (mode: one) using the second head rev", async () => {
    render(<VaultSecretsSection />);
    await screen.findByTestId("vault-conflict-panel");

    vault.listVaultItemVersions.mockResolvedValueOnce([revB]);
    fireEvent.click(screen.getByTestId("vault-conflict-keep-other"));

    await vi.waitFor(() =>
      expect(vault.resolveVaultItem).toHaveBeenCalledWith("item-stripe", "rev-studio-bbb", "one"),
    );
  });

  it("resolves with Keep both (mode: both) turning the other head into its own item", async () => {
    vault.resolveVaultItem.mockResolvedValueOnce({
      keptId: "item-stripe",
      createdIds: ["item-stripe-copy"],
      version: 5,
    });
    render(<VaultSecretsSection />);
    await screen.findByTestId("vault-conflict-panel");

    vault.listVaultSecrets.mockResolvedValueOnce([
      conflictedItem,
      {
        id: "item-stripe-copy",
        kind: "api_key",
        title: "Stripe Prod (Studio)",
        tags: ["billing", "studio"],
        origin: "https://dashboard.stripe.com",
        version: 5,
      },
    ]);
    vault.listVaultItemVersions.mockResolvedValue([revA]);

    fireEvent.click(screen.getByTestId("vault-conflict-keep-both"));

    await vi.waitFor(() =>
      expect(vault.resolveVaultItem).toHaveBeenCalledWith("item-stripe", "rev-macbook-aaa", "both"),
    );
    await vi.waitFor(() => expect(screen.getAllByTestId("vault-secret-row")).toHaveLength(2));
  });

  it("lists restorable deleted items and restores them through restoreVaultItem", async () => {
    vault.listVaultSecrets.mockResolvedValue([]);
    vault.listRestorableVaultItems.mockResolvedValueOnce([
      {
        id: "item-deleted-1",
        versions: [
          {
            rev: "rev-deleted-1",
            kind: "login",
            title: "GitHub Deploy",
            origin: "https://github.com",
            tags: ["ops"],
            editedAt: 1_735_190_000,
            writer: "dev-macbook",
            deleted: true,
            restorable: true,
          },
        ],
      },
    ]);
    render(<VaultSecretsSection />);

    const restorableSection = await screen.findByTestId("vault-restorable-section");
    expect(restorableSection).toHaveTextContent("GitHub Deploy");

    vault.listRestorableVaultItems.mockResolvedValueOnce([]);
    vault.listVaultSecrets.mockResolvedValueOnce([
      {
        id: "item-deleted-1",
        kind: "login",
        title: "GitHub Deploy",
        tags: ["ops"],
        origin: "https://github.com",
        version: 6,
      },
    ]);
    vault.listVaultItemVersions.mockResolvedValueOnce([]);

    fireEvent.click(screen.getByTestId("vault-item-restore"));
    await vi.waitFor(() =>
      expect(vault.restoreVaultItem).toHaveBeenCalledWith("item-deleted-1", "rev-deleted-1"),
    );
  });
});
