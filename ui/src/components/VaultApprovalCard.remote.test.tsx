import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { VaultApprovalCard } from "./VaultApprovalCard";
import type {
  RemoteApprovalOffer,
  RemoteApprovalResolvedEvent,
} from "../lib/remoteApprovals";

const localVault = vi.hoisted(() => ({
  listVaultApprovals: vi.fn(),
  decideVaultApproval: vi.fn(),
  onVaultApprovals: vi.fn(),
}));

const remoteApi = vi.hoisted(() => ({
  listRemoteApprovals: vi.fn(),
  decideRemoteApproval: vi.fn(),
  onRemoteApprovalOffered: vi.fn(),
  onRemoteApprovalResolved: vi.fn(),
  offeredListener: null as null | ((offer: RemoteApprovalOffer) => void),
  resolvedListener: null as null | ((resolved: RemoteApprovalResolvedEvent) => void),
}));

vi.mock("../lib/vault", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../lib/vault")>()),
  listVaultApprovals: localVault.listVaultApprovals,
  decideVaultApproval: localVault.decideVaultApproval,
  onVaultApprovals: localVault.onVaultApprovals,
}));

vi.mock("../lib/remoteApprovals", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../lib/remoteApprovals")>()),
  listRemoteApprovals: remoteApi.listRemoteApprovals,
  decideRemoteApproval: remoteApi.decideRemoteApproval,
  onRemoteApprovalOffered: remoteApi.onRemoteApprovalOffered,
  onRemoteApprovalResolved: remoteApi.onRemoteApprovalResolved,
}));

const remoteVaultOffer: RemoteApprovalOffer = {
  approvalId: "11111111-1111-4111-8111-111111111111",
  kind: "vault",
  targetDeviceId: "22222222-2222-4222-8222-222222222222",
  targetMachineName: "build-linux-01",
  targetHostId: "https://relay.ferryx.dev/host/build-linux-01",
  agentLabel: "agent:claude:001",
  itemTitle: "Stripe Production Key",
  operation: "vault.http",
  useSummary: "Send secret in Authorization header to api.stripe.com.",
  requestDigestB64: "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
  nonceB64: "BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB=",
  expiresAt: 1_900_000_000,
  interpreterRequested: false,
  requestedTtl: 900,
  reason: "create refund invoice",
};

const remoteBrowserOffer: RemoteApprovalOffer = {
  approvalId: "33333333-3333-4333-8333-333333333333",
  kind: "browser",
  targetDeviceId: "22222222-2222-4222-8222-222222222222",
  targetMachineName: "headless-runner-02",
  targetHostId: "https://relay.ferryx.dev/host/headless-runner-02",
  agentLabel: "codex-agent",
  itemTitle: "cookies on https://bank.example",
  operation: "browser.cookies",
  useSummary: "Access browser cookies on https://bank.example.",
  requestDigestB64: "CCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCC=",
  nonceB64: "DDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDD=",
  expiresAt: 1_900_000_000,
  interpreterRequested: false,
  origin: "https://bank.example",
};

const remoteInterpreterOffer: RemoteApprovalOffer = {
  ...remoteVaultOffer,
  approvalId: "44444444-4444-4444-8444-444444444444",
  operation: "vault.exec",
  useSummary: "Run pinned program /bin/sh.",
  interpreterRequested: true,
  programPath: "/bin/sh",
  programSha256: "9f2c1d7b4e8a6c0d5f3b2a1e9d8c7b6a5f4e3d2c1b0a9f8e7d6c5b4a39281706",
};

function setupMocks(offers: RemoteApprovalOffer[]) {
  localVault.listVaultApprovals.mockResolvedValue([]);
  localVault.decideVaultApproval.mockResolvedValue(undefined);
  localVault.onVaultApprovals.mockResolvedValue(() => undefined);

  remoteApi.listRemoteApprovals.mockResolvedValue(offers);
  remoteApi.decideRemoteApproval.mockResolvedValue({
    ok: true,
    approvalId: offers[0]?.approvalId ?? "",
    decision: "approve",
    resolvedByDeviceId: "approver-device",
    presenceMethod: "remote_attested",
  });
  remoteApi.onRemoteApprovalOffered.mockImplementation(
    async (listener: (offer: RemoteApprovalOffer) => void) => {
      remoteApi.offeredListener = listener;
      return () => {
        remoteApi.offeredListener = null;
      };
    },
  );
  remoteApi.onRemoteApprovalResolved.mockImplementation(
    async (listener: (resolved: RemoteApprovalResolvedEvent) => void) => {
      remoteApi.resolvedListener = listener;
      return () => {
        remoteApi.resolvedListener = null;
      };
    },
  );
}

describe("VaultApprovalCard (remote headless approvals)", () => {
  beforeEach(() => {
    vi.resetAllMocks();
    remoteApi.offeredListener = null;
    remoteApi.resolvedListener = null;
  });
  afterEach(cleanup);

  it("renders requesting machine, agent, item title, and intended use for a remote vault approval", async () => {
    setupMocks([remoteVaultOffer]);
    render(<VaultApprovalCard />);

    expect(await screen.findByTestId("vault-remote-machine")).toHaveTextContent("build-linux-01");
    expect(screen.getByTestId("vault-remote-agent")).toHaveTextContent("agent:claude:001");
    expect(screen.getByTestId("vault-remote-item")).toHaveTextContent("Stripe Production Key");
    expect(screen.getByTestId("vault-approval-purpose")).toHaveTextContent(
      "Send secret in Authorization header to api.stripe.com.",
    );
    expect(screen.getByTestId("vault-approval-reason")).toHaveTextContent("create refund invoice");
  });

  it("approves a remote vault request via remote attested decide with the chosen TTL", async () => {
    setupMocks([remoteVaultOffer]);
    render(<VaultApprovalCard />);

    const select = await screen.findByTestId("vault-ttl");
    fireEvent.change(select, { target: { value: "3600" } });
    fireEvent.click(screen.getByTestId("vault-approval-approve"));

    await vi.waitFor(() =>
      expect(remoteApi.decideRemoteApproval).toHaveBeenCalledWith({
        offer: remoteVaultOffer,
        approve: true,
        ttlSecs: 3600,
        interpreterApproved: undefined,
      }),
    );
    expect(localVault.decideVaultApproval).not.toHaveBeenCalled();
    await vi.waitFor(() => expect(screen.queryByTestId("vault-approval")).toBeNull());
  });

  it("denies a remote request immediately without presence or TTL", async () => {
    setupMocks([remoteVaultOffer]);
    render(<VaultApprovalCard />);

    fireEvent.click(await screen.findByTestId("vault-approval-reject"));

    await vi.waitFor(() =>
      expect(remoteApi.decideRemoteApproval).toHaveBeenCalledWith({
        offer: remoteVaultOffer,
        approve: false,
        ttlSecs: undefined,
        interpreterApproved: undefined,
      }),
    );
    await vi.waitFor(() => expect(screen.queryByTestId("vault-approval")).toBeNull());
  });

  it("renders a remote headless browser approval naming machine, agent, op + origin, and use", async () => {
    setupMocks([remoteBrowserOffer]);
    render(<VaultApprovalCard />);

    expect(await screen.findByTestId("vault-remote-machine")).toHaveTextContent("headless-runner-02");
    expect(screen.getByTestId("vault-remote-agent")).toHaveTextContent("codex-agent");
    expect(screen.getByTestId("vault-remote-item")).toHaveTextContent(
      "cookies on https://bank.example",
    );
    expect(screen.getByTestId("vault-remote-origin")).toHaveTextContent("https://bank.example");
    expect(screen.getByTestId("vault-approval-purpose")).toHaveTextContent(
      "Access browser cookies on https://bank.example.",
    );
    // Browser approvals do not show a vault lease TTL selector.
    expect(screen.queryByTestId("vault-ttl")).toBeNull();

    fireEvent.click(screen.getByTestId("vault-approval-approve"));
    await vi.waitFor(() =>
      expect(remoteApi.decideRemoteApproval).toHaveBeenCalledWith({
        offer: remoteBrowserOffer,
        approve: true,
        ttlSecs: undefined,
        interpreterApproved: undefined,
      }),
    );
  });

  it("blocks remote interpreter exec approval until warning is explicitly checked", async () => {
    setupMocks([remoteInterpreterOffer]);
    render(<VaultApprovalCard />);

    const approve = await screen.findByTestId("vault-approval-approve");
    expect(screen.getByTestId("vault-interpreter-warning")).toBeInTheDocument();
    expect(approve).toBeDisabled();

    fireEvent.click(screen.getByTestId("vault-interpreter-confirm"));
    await vi.waitFor(() => expect(screen.getByTestId("vault-approval-approve")).toBeEnabled());
    fireEvent.click(screen.getByTestId("vault-approval-approve"));

    await vi.waitFor(() =>
      expect(remoteApi.decideRemoteApproval).toHaveBeenCalledWith({
        offer: remoteInterpreterOffer,
        approve: true,
        ttlSecs: 900,
        interpreterApproved: true,
      }),
    );
  });

  it("closes the card immediately when remoteApprovalResolved arrives from another machine", async () => {
    setupMocks([remoteVaultOffer]);
    render(<VaultApprovalCard />);

    expect(await screen.findByTestId("vault-remote-machine")).toHaveTextContent("build-linux-01");
    expect(remoteApi.resolvedListener).not.toBeNull();

    act(() => {
      remoteApi.resolvedListener?.({
        approvalId: remoteVaultOffer.approvalId,
        targetDeviceId: remoteVaultOffer.targetDeviceId,
      });
    });

    await vi.waitFor(() => expect(screen.queryByTestId("vault-approval")).toBeNull());
  });

  it("shows a newly pushed remoteApprovalOffered card and surfaces refusal errors for retry", async () => {
    setupMocks([]);
    remoteApi.decideRemoteApproval.mockRejectedValueOnce({
      code: "APPROVAL_PRESENCE_DENIED",
      message: "local presence denied",
    });
    render(<VaultApprovalCard />);
    await vi.waitFor(() => expect(remoteApi.offeredListener).not.toBeNull());
    expect(screen.queryByTestId("vault-approval")).toBeNull();

    act(() => {
      remoteApi.offeredListener?.(remoteBrowserOffer);
    });
    expect(await screen.findByTestId("vault-remote-machine")).toHaveTextContent("headless-runner-02");

    fireEvent.click(screen.getByTestId("vault-approval-approve"));
    const alert = await screen.findByTestId("vault-approval-error");
    expect(alert).toHaveTextContent("Approval was cancelled.");
    expect(screen.getByTestId("error-detail")).toHaveTextContent("APPROVAL_PRESENCE_DENIED");
    expect(screen.getByTestId("vault-approval")).toBeInTheDocument();
  });
});
