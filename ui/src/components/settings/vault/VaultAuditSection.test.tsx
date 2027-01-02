import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { VaultAuditSection } from "./VaultAuditSection";

const vault = vi.hoisted(() => ({
  getVaultAudit: vi.fn(),
  verifyVaultAudit: vi.fn(),
}));

vi.mock("../../../lib/vault", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../../../lib/vault")>()),
  getVaultAudit: vault.getVaultAudit,
  verifyVaultAudit: vault.verifyVaultAudit,
}));

describe("VaultAuditSection", () => {
  beforeEach(() => {
    vi.resetAllMocks();
    vault.getVaultAudit.mockResolvedValue([
      { seq: 2, event: "rejected", principal: "ferryx:ws:session-9" },
      { seq: 1, event: "granted", principal: "ferryx:ws:session-7" },
    ]);
  });
  afterEach(cleanup);

  it("lists events newest first with their sequence", async () => {
    render(<VaultAuditSection />);
    const rows = await screen.findAllByTestId("vault-audit-row");
    expect(rows).toHaveLength(2);
    expect(rows[0]).toHaveTextContent("#2");
    expect(rows[0]).toHaveTextContent("rejected");
  });

  it("shows an empty state before anything is recorded", async () => {
    vault.getVaultAudit.mockResolvedValue([]);
    render(<VaultAuditSection />);
    expect(await screen.findByTestId("vault-audit-count")).toHaveTextContent("No audit events yet");
  });

  it("reports a passing chain with the number of events", async () => {
    vault.verifyVaultAudit.mockResolvedValue({ ok: true, entries: 2, files: 1 });
    render(<VaultAuditSection />);
    fireEvent.click(screen.getByTestId("vault-audit-verify"));
    const verdict = await screen.findByTestId("vault-audit-verified");
    expect(verdict).toHaveTextContent("Chain intact across 2 events");
  });

  it("names the sequence a tampered chain broke at", async () => {
    vault.verifyVaultAudit.mockRejectedValue({
      code: "AUDIT_TAMPER",
      message: "chain broke at event 7: PreviousHashMismatch",
      details: { seq: 7, reason: "PreviousHashMismatch" },
    });
    render(<VaultAuditSection />);
    fireEvent.click(screen.getByTestId("vault-audit-verify"));
    const verdict = await screen.findByTestId("vault-audit-unverified");
    expect(verdict).toHaveTextContent("The audit chain could not be verified because a record does not match.");
    expect(screen.getByTestId("vault-audit-seq")).toHaveTextContent("event 7");
    expect(verdict).toHaveTextContent("rotate affected secrets");
    expect(screen.getByTestId("error-detail")).toHaveTextContent("AUDIT_TAMPER");
    expect(screen.getByTestId("error-detail")).toHaveTextContent("PreviousHashMismatch");
  });

  it("puts structured reason in Details when the message carries neither", async () => {
    vault.verifyVaultAudit.mockRejectedValue({
      code: "AUDIT_TAMPER",
      message: "verification failed",
      details: { seq: 7, reason: "PreviousHashMismatch" },
    });
    render(<VaultAuditSection />);
    fireEvent.click(screen.getByTestId("vault-audit-verify"));
    await screen.findByTestId("vault-audit-unverified");
    expect(screen.getByTestId("vault-audit-seq")).toHaveTextContent("7");
    expect(screen.getByTestId("error-detail")).toHaveTextContent("verification failed");
    expect(screen.getByTestId("error-detail")).toHaveTextContent("PreviousHashMismatch");
  });

  it("never calls a failed chain intact", async () => {
    vault.verifyVaultAudit.mockRejectedValue({ code: "BROKER_UNAVAILABLE", message: "no writer" });
    render(<VaultAuditSection />);
    fireEvent.click(screen.getByTestId("vault-audit-verify"));
    expect(await screen.findByTestId("vault-audit-unverified")).toBeInTheDocument();
    expect(screen.queryByTestId("vault-audit-verified")).toBeNull();
  });

  it("reports a plain failure to read the log and keeps the code in Details", async () => {
    vault.getVaultAudit.mockRejectedValue({ code: "BROKER_UNAVAILABLE", message: "no writer" });
    render(<VaultAuditSection />);
    const alert = await screen.findByRole("alert");
    expect(alert).toHaveTextContent("The vault service is not available right now.");
    expect(screen.getByTestId("error-detail")).toHaveTextContent("BROKER_UNAVAILABLE");
  });
});
