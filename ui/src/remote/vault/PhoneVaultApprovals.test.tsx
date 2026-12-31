import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import type { HostRequest } from "../headlessBrowserApi";
import { PhoneVaultApprovals } from "./PhoneVaultApprovals";

const native = vi.hoisted(() => ({
  callNative: vi.fn(),
}));

vi.mock("../secretSeal", () => ({
  callNative: native.callNative,
}));

const APPROVER_KEY = "ferryx.vaultApprover";

const leaseWire = JSON.stringify({
  id: "ap-1",
  kind: {
    kind: "lease",
    item_id: "item-openai",
    reason: "run release notes",
    purpose: { kind: "http", host_allow: ["api.openai.com"], header_name: "Authorization" },
  },
  principal: "claude-code",
  item_id: "item-openai",
  requested_ttl: 300,
  requested_uses: 1,
});

const needWire = JSON.stringify({
  id: "ap-need",
  kind: {
    kind: "need",
    title: "Stripe",
    item_kind: "api_key",
    reason: "create a refund",
    hosts: ["api.stripe.com"],
    header: "Authorization",
    prefix: "Bearer ",
  },
  principal: "ferryx-supervisor:thread-1",
  requested_ttl: 0,
  requested_uses: 0,
});

function jsonResponse(body: unknown, ok = true): Response {
  return {
    ok,
    json: async () => body,
  } as Response;
}

describe("PhoneVaultApprovals", () => {
  beforeEach(() => {
    vi.resetAllMocks();
    localStorage.clear();
  });
  afterEach(() => {
    cleanup();
    localStorage.clear();
  });

  it("lists pending requests", async () => {
    localStorage.setItem(APPROVER_KEY, JSON.stringify({ id: "ph-1", publicKey: "pk-1" }));
    const request = vi.fn<HostRequest>().mockResolvedValue(
      jsonResponse({ approvals: [leaseWire], items: [], machines: [], approvers: ["ph-1"] }),
    );

    render(<PhoneVaultApprovals request={request} hostLabel="Studio Mac" />);

    expect(await screen.findByText(/^claude-code requests/)).toBeInTheDocument();
    expect(screen.getByText(/run release notes/)).toBeInTheDocument();
  });

  it("refusing sends no signature", async () => {
    localStorage.setItem(APPROVER_KEY, JSON.stringify({ id: "ph-1", publicKey: "pk-1" }));
    let current = [leaseWire];
    const request = vi.fn<HostRequest>(async (path) => {
      if (path === "/api/v1/vault/approvals") {
        return jsonResponse({ approvals: current, items: [], machines: [], approvers: ["ph-1"] });
      }
      if (path === "/api/v1/vault/approvals/answer") {
        current = [];
        return jsonResponse({ ok: true });
      }
      return jsonResponse({}, false);
    });

    render(<PhoneVaultApprovals request={request} hostLabel="Studio Mac" />);
    const deny = await screen.findByRole("button", { name: "Reject now" });
    fireEvent.click(deny);

    await waitFor(() => expect(screen.queryByText(/^claude-code requests/)).toBeNull());
    expect(native.callNative).not.toHaveBeenCalled();
    const answerCall = request.mock.calls.find(([path]) => path === "/api/v1/vault/approvals/answer");
    expect(JSON.parse(String(answerCall?.[1]?.body))).toEqual({ approvalId: "ap-1" });
  });

  it("approving asks the native signer and posts exactly what it returned", async () => {
    localStorage.setItem(APPROVER_KEY, JSON.stringify({ id: "ph-1", publicKey: "pk-1" }));
    const attestation = { approverId: "ph-1", signature: "sig-xyz", payload: "raw" };
    native.callNative.mockResolvedValue(attestation);

    let current = [leaseWire];
    const request = vi.fn<HostRequest>(async (path) => {
      if (path === "/api/v1/vault/approvals") {
        return jsonResponse({ approvals: current, items: [], machines: [], approvers: ["ph-1"] });
      }
      if (path === "/api/v1/vault/approvals/answer") {
        current = [];
        return jsonResponse({ ok: true });
      }
      return jsonResponse({}, false);
    });

    render(<PhoneVaultApprovals request={request} hostLabel="Studio Mac" />);
    const approve = await screen.findByRole("button", { name: "Approve" });
    fireEvent.click(approve);

    await waitFor(() => expect(screen.queryByText(/^claude-code requests/)).toBeNull());
    expect(native.callNative).toHaveBeenCalledWith("vault_approver_sign", {
      decision: expect.objectContaining({
        approval: leaseWire,
        hostLabel: "Studio Mac",
      }),
    });
    const answerCall = request.mock.calls.find(([path]) => path === "/api/v1/vault/approvals/answer");
    expect(JSON.parse(String(answerCall?.[1]?.body))).toEqual({
      approvalId: "ap-1",
      attestation,
    });
  });

  it("cannot approve when key is not accepted yet and shows its setup code", async () => {
    native.callNative.mockResolvedValue({ id: "ph-new", publicKey: "pk-new" });
    const request = vi.fn<HostRequest>(async (path) => {
      if (path === "/api/v1/vault/approvals") {
        return jsonResponse({ approvals: [leaseWire], items: [], machines: [], approvers: [] });
      }
      if (path === "/api/v1/vault/approver") {
        return jsonResponse({ code: "482-910" });
      }
      return jsonResponse({}, false);
    });

    render(<PhoneVaultApprovals request={request} hostLabel="Studio Mac" />);
    expect(await screen.findByTestId("phone-approver-setup")).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Approve" })).toBeNull();

    fireEvent.click(screen.getByTestId("phone-approver-ask"));
    expect(await screen.findByTestId("phone-approver-code")).toHaveTextContent("482-910");
  });

  it("leaves the request pending on USER_CANCELLED and maps bare code to a plain sentence", async () => {
    localStorage.setItem(APPROVER_KEY, JSON.stringify({ id: "ph-1", publicKey: "pk-1" }));
    native.callNative.mockRejectedValue({ code: "USER_CANCELLED", message: "USER_CANCELLED" });
    const request = vi.fn<HostRequest>(async () =>
      jsonResponse({ approvals: [leaseWire], items: [], machines: [], approvers: ["ph-1"] }),
    );

    render(<PhoneVaultApprovals request={request} hostLabel="Studio Mac" />);
    const approve = await screen.findByRole("button", { name: "Approve" });
    fireEvent.click(approve);

    const alert = await screen.findByRole("alert");
    expect(alert.querySelector("span")).toHaveTextContent("Approval was cancelled.");
    expect(alert.querySelector("span")).not.toHaveTextContent("USER_CANCELLED");
    expect(screen.getByText(/^claude-code requests/)).toBeInTheDocument();
  });

  it("sends the typed item for a need request and clears it from the screen afterwards", async () => {
    localStorage.setItem(APPROVER_KEY, JSON.stringify({ id: "ph-1", publicKey: "pk-1" }));
    const attestation = { approverId: "ph-1", signature: "sig-need" };
    native.callNative.mockResolvedValue(attestation);

    let current = [needWire];
    const request = vi.fn<HostRequest>(async (path) => {
      if (path === "/api/v1/vault/approvals") {
        return jsonResponse({ approvals: current, items: [], machines: [], approvers: ["ph-1"] });
      }
      if (path === "/api/v1/vault/approvals/answer") {
        current = [];
        return jsonResponse({ ok: true });
      }
      return jsonResponse({}, false);
    });

    render(<PhoneVaultApprovals request={request} hostLabel="Studio Mac" />);
    const secretInput = await screen.findByTestId("vault-secret-value");
    fireEvent.change(secretInput, { target: { value: "sk_live_test_123" } });
    fireEvent.click(screen.getByRole("button", { name: "Save to vault" }));

    await waitFor(() => expect(screen.queryByText(/create a refund/)).toBeNull());
    const answerCall = request.mock.calls.find(([path]) => path === "/api/v1/vault/approvals/answer");
    const body = JSON.parse(String(answerCall?.[1]?.body));
    expect(body.approvalId).toBe("ap-need");
    expect(body.attestation).toEqual(attestation);
    expect(JSON.parse(body.item)).toMatchObject({
      item: {
        title: "Stripe",
        kind: "api_key",
        secret: "sk_live_test_123",
      },
    });
  });
});
