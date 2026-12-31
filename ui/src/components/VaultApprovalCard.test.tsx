import { Profiler } from "react";
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { VaultApprovalCard } from "./VaultApprovalCard";
import type { VaultApproval } from "../lib/vault";
import { extractVaultError } from "../lib/vault";
import { isBrowserModeBlockedByModal } from "../lib/shortcuts";

const vault = vi.hoisted(() => ({
  listVaultApprovals: vi.fn(),
  decideVaultApproval: vi.fn(),
  fulfillVaultNeed: vi.fn(),
  listVaultSecrets: vi.fn(),
  onVaultApprovals: vi.fn(),
  listener: null as null | ((pending: VaultApproval[]) => void),
}));

vi.mock("../lib/vault", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../lib/vault")>()),
  listVaultApprovals: vault.listVaultApprovals,
  decideVaultApproval: vault.decideVaultApproval,
  fulfillVaultNeed: vault.fulfillVaultNeed,
  listVaultSecrets: vault.listVaultSecrets,
  onVaultApprovals: vault.onVaultApprovals,
}));

const execApproval: VaultApproval = {
  id: "ap-1",
  principal: "ferryx:ws-1:session-7",
  itemId: "item-openai",
  requestedTtl: 900,
  requestedUses: 1,
  kind: {
    kind: "lease",
    itemId: "item-openai",
    reason: "run the release notes generator",
    purpose: {
      kind: "exec",
      programPath: "/usr/local/bin/node",
      interpreter: false,
      programSha256: "9f2c1d7b4e8a6c0d5f3b2a1e9d8c7b6a5f4e3d2c1b0a9f8e7d6c5b4a39281706",
      argv: ["node", "scripts/release.mjs", "--dry-run"],
    },
  },
};

const interpreterApproval: VaultApproval = {
  ...execApproval,
  id: "ap-2",
  kind: {
    ...execApproval.kind,
    purpose: { kind: "exec", programPath: "/bin/sh", interpreter: true },
  } as VaultApproval["kind"],
};

const httpApproval: VaultApproval = {
  id: "ap-3",
  principal: "claude-code",
  itemId: "item-stripe",
  requestedTtl: 300,
  requestedUses: 1,
  kind: {
    kind: "lease",
    itemId: "item-stripe",
    reason: "create one refund",
    purpose: { kind: "http", hostAllow: ["api.stripe.com"], headerName: "Authorization" },
  },
};

const registerApproval: VaultApproval = {
  id: "ap-4",
  principal: "anonymous",
  requestedTtl: 0,
  requestedUses: 0,
  kind: { kind: "register_agent", name: "codex-cli" },
};

const needApproval: VaultApproval = {
  id: "ap-5",
  principal: "ferryx-supervisor:thread-1:turn-2",
  requestedTtl: 0,
  requestedUses: 0,
  kind: {
    kind: "need",
    title: "Stripe",
    itemKind: "api_key",
    reason: "create a refund",
    hosts: ["api.stripe.com"],
    header: "Authorization",
    prefix: "Bearer ",
  },
};

const stripeItem = { id: "item-stripe", kind: "api_key" as const, title: "Stripe", tags: [], version: 1 };

function backend(pending: VaultApproval[]) {
  vault.listVaultSecrets.mockResolvedValue([]);
  vault.fulfillVaultNeed.mockResolvedValue(undefined);
  vault.listVaultApprovals.mockResolvedValue(pending);
  vault.decideVaultApproval.mockResolvedValue(undefined);
  vault.onVaultApprovals.mockImplementation(async (listener: (next: VaultApproval[]) => void) => {
    vault.listener = listener;
    return () => {
      vault.listener = null;
    };
  });
}

describe("VaultApprovalCard", () => {
  beforeEach(() => {
    vi.resetAllMocks();
    vault.listener = null;
  });
  afterEach(cleanup);

  it("renders nothing while no request is pending", async () => {
    backend([]);
    const { container } = render(<VaultApprovalCard />);
    await vi.waitFor(() => expect(vault.listVaultApprovals).toHaveBeenCalled());
    expect(container).toBeEmptyDOMElement();
  });

  it("shows the principal, the pinned program and the reason", async () => {
    backend([execApproval]);
    render(<VaultApprovalCard />);
    expect(await screen.findByTestId("vault-approval-title")).toHaveTextContent(
      "An agent requests item-openai",
    );
    expect(screen.getByTestId("vault-exec-details")).toHaveTextContent("/usr/local/bin/node");
    expect(screen.getByTestId("vault-exec-argv")).toHaveTextContent("node scripts/release.mjs --dry-run");
    expect(screen.getByTestId("vault-approval-reason")).toHaveTextContent("run the release notes generator");
  });

  it("shows only the short digest, never the whole hash", async () => {
    backend([execApproval]);
    render(<VaultApprovalCard />);
    const sha = await screen.findByTestId("vault-exec-sha");
    expect(sha).toHaveTextContent("9f2c1d7b4e8a");
    expect(sha.textContent).not.toContain("39281706");
  });

  it("shows the http allowlist and the single injected header", async () => {
    backend([httpApproval]);
    render(<VaultApprovalCard />);
    const details = await screen.findByTestId("vault-http-details");
    expect(details).toHaveTextContent("api.stripe.com");
    expect(details).toHaveTextContent("Authorization");
  });

  it("names an agent registration without a lease purpose", async () => {
    backend([registerApproval]);
    render(<VaultApprovalCard />);
    expect(await screen.findByTestId("vault-approval-title")).toHaveTextContent(
      "anonymous asks to register as codex-cli",
    );
    expect(screen.queryByTestId("vault-exec-details")).toBeNull();
  });

  it("blocks an interpreter until the warning is acknowledged", async () => {
    backend([interpreterApproval]);
    render(<VaultApprovalCard />);
    const approve = await screen.findByTestId("vault-approval-approve");
    expect(screen.getByTestId("vault-interpreter-warning")).toBeInTheDocument();
    expect(approve).toBeDisabled();
    fireEvent.click(approve);
    expect(vault.decideVaultApproval).not.toHaveBeenCalled();

    fireEvent.click(screen.getByTestId("vault-interpreter-confirm"));
    await vi.waitFor(() => expect(screen.getByTestId("vault-approval-approve")).toBeEnabled());
    fireEvent.click(screen.getByTestId("vault-approval-approve"));
    await vi.waitFor(() =>
      expect(vault.decideVaultApproval).toHaveBeenCalledWith("ap-2", {
        approve: true,
        ttlSecs: 900,
        interpreterApproved: true,
      }),
    );
  });

  it("marks the interpreter warning as destructive", async () => {
    backend([interpreterApproval]);
    render(<VaultApprovalCard />);
    const warning = await screen.findByTestId("vault-interpreter-warning");
    expect(warning.className).toContain("bg-destructive/10");
    expect(warning.className).toContain("text-destructive");
  });

  it("does not require the interpreter box for a non-interpreter program", async () => {
    backend([execApproval]);
    render(<VaultApprovalCard />);
    expect(await screen.findByTestId("vault-approval-approve")).toBeEnabled();
    expect(screen.queryByTestId("vault-interpreter-warning")).toBeNull();
  });

  it("sends the chosen access duration", async () => {
    backend([execApproval]);
    render(<VaultApprovalCard />);
    const select = await screen.findByTestId("vault-ttl");
    expect(select).toHaveValue("900");
    fireEvent.change(select, { target: { value: "3600" } });
    fireEvent.click(screen.getByTestId("vault-approval-approve"));
    await vi.waitFor(() =>
      expect(vault.decideVaultApproval).toHaveBeenCalledWith("ap-1", { approve: true, ttlSecs: 3600, interpreterApproved: undefined }),
    );
  });

  it("offers every ttl the settings contract names", async () => {
    backend([execApproval]);
    render(<VaultApprovalCard />);
    const options = await screen.findAllByRole("option");
    expect(options.map((option) => option.textContent)).toEqual(expect.arrayContaining(["5m", "15m", "1h", "4h", "24h"]));
  });

  it("rejects immediately, without asking for a duration", async () => {
    backend([httpApproval]);
    render(<VaultApprovalCard />);
    fireEvent.click(await screen.findByTestId("vault-approval-reject"));
    await vi.waitFor(() =>
      expect(vault.decideVaultApproval).toHaveBeenCalledWith("ap-3", {
        approve: false,
        ttlSecs: undefined,
        interpreterApproved: undefined,
      }),
    );
  });

  it("reports a plain broker error and keeps the code in Details", async () => {
    backend([execApproval]);
    vault.decideVaultApproval.mockRejectedValue({ code: "PRESENCE_DENIED", message: "user cancelled", details: {} });
    render(<VaultApprovalCard />);
    fireEvent.click(await screen.findByTestId("vault-approval-approve"));
    const alert = await screen.findByTestId("vault-approval-error");
    expect(alert).toHaveTextContent("Approval was cancelled.");
    expect(screen.getByTestId("error-detail")).toHaveTextContent("PRESENCE_DENIED");
    expect(screen.getByTestId("error-detail")).toHaveTextContent("user cancelled");
  });

  it("keeps the card open when the broker refuses, so the request can be retried", async () => {
    backend([execApproval]);
    vault.decideVaultApproval.mockRejectedValue({ code: "PRESENCE_DENIED", message: "user cancelled" });
    render(<VaultApprovalCard />);
    fireEvent.click(await screen.findByTestId("vault-approval-approve"));
    await screen.findByTestId("vault-approval-error");
    expect(screen.getByTestId("vault-approval")).toBeInTheDocument();
    expect(screen.getByTestId("vault-approval-approve")).toBeEnabled();
  });

  it("moves to the next request and resets the safety choices", async () => {
    backend([interpreterApproval, httpApproval]);
    render(<VaultApprovalCard />);
    fireEvent.click(await screen.findByTestId("vault-interpreter-confirm"));
    await vi.waitFor(() => expect(screen.getByTestId("vault-approval-approve")).toBeEnabled());
    fireEvent.click(screen.getByTestId("vault-approval-approve"));
    await vi.waitFor(() => expect(screen.getByTestId("vault-approval-title")).toHaveTextContent("claude-code"));
    expect(screen.queryByTestId("vault-interpreter-confirm")).toBeNull();
  });

  it("never shows a new request with the previous request's confirmation", async () => {
    backend([interpreterApproval]);
    const shown: { program: string | null; confirmed: boolean }[] = [];
    // Called for each commit after the DOM changed and before its effects run.
    const record = () => {
      const confirm = screen.queryByTestId<HTMLInputElement>("vault-interpreter-confirm");
      if (!confirm) return;
      shown.push({
        program: screen.getByTestId("vault-exec-details").textContent,
        confirmed: confirm.checked,
      });
    };
    render(
      <Profiler id="card" onRender={record}>
        <VaultApprovalCard />
      </Profiler>,
    );
    fireEvent.click(await screen.findByTestId("vault-interpreter-confirm"));
    expect(screen.getByTestId("vault-approval-approve")).toBeEnabled();

    const next = {
      ...interpreterApproval,
      id: "ap-6",
      kind: {
        ...interpreterApproval.kind,
        purpose: { kind: "exec", programPath: "/bin/bash", interpreter: true },
      } as VaultApproval["kind"],
    };
    act(() => vault.listener?.([next]));

    const commits = shown.filter((commit) => commit.program?.includes("/bin/bash"));
    expect(commits.length).toBeGreaterThan(0);
    expect(commits.every((commit) => !commit.confirmed)).toBe(true);
    expect(screen.getByTestId("vault-approval-approve")).toBeDisabled();
  });

  it("extracts a code and message from only a structured broker error", () => {
    expect(extractVaultError({ code: "PRESENCE_DENIED", message: "user cancelled", details: {} })).toEqual({
      code: "PRESENCE_DENIED",
      message: "user cancelled",
      details: {},
    });
    expect(extractVaultError(new Error("PRESENCE_DENIED").message)).toMatchObject({ code: "VAULT_IPC_FAILED" });
  });

  it("moves to the next request after a decision and keeps the count current", async () => {
    backend([execApproval, httpApproval]);
    render(<VaultApprovalCard />);
    expect(await screen.findByTestId("vault-approval-queued")).toHaveTextContent("1 more waiting");
    expect(screen.queryByTestId("vault-ttl")).toBeNull();
    fireEvent.click(screen.getByTestId("vault-approval-approve"));
    await vi.waitFor(() => expect(screen.getByTestId("vault-approval-title")).toHaveTextContent("claude-code"));
    expect(screen.queryByTestId("vault-approval-queued")).toBeNull();
  });

  it("prefers the broker's change event over the seed read", async () => {
    backend([]);
    render(<VaultApprovalCard />);
    await vi.waitFor(() => expect(vault.listener).not.toBeNull());
    act(() => vault.listener?.([httpApproval]));
    expect(await screen.findByTestId("vault-approval-title")).toHaveTextContent("claude-code");
    act(() => vault.listener?.([]));
    await vi.waitFor(() => expect(screen.queryByTestId("vault-approval")).toBeNull());
  });

  // F_theme r10: the card is not a modal, so the Browser-mode tab chords stay live while it shows.
  it("does not block the Browser-mode tab chords while pending", async () => {
    backend([execApproval]);
    render(<VaultApprovalCard />);
    await screen.findByTestId("vault-approval");
    expect(isBrowserModeBlockedByModal()).toBe(false);
  });

  it("names the requested item by its title", async () => {
    backend([httpApproval]);
    vault.listVaultSecrets.mockResolvedValue([stripeItem]);
    render(<VaultApprovalCard />);
    await vi.waitFor(() =>
      expect(screen.getByTestId("vault-approval-title")).toHaveTextContent("claude-code requests Stripe"),
    );
  });

  it("approves repeated use for a limited time and count", async () => {
    backend([httpApproval]);
    render(<VaultApprovalCard />);
    fireEvent.change(await screen.findByTestId("vault-repeat"), { target: { value: "20" } });
    fireEvent.click(screen.getByTestId("vault-approval-approve"));
    await vi.waitFor(() =>
      expect(vault.decideVaultApproval).toHaveBeenCalledWith("ap-3", {
        approve: true,
        ttlSecs: 900,
        grant: { ttlSecs: 900, maxUses: 20 },
      }),
    );
  });

  it("registers a needed secret with the owner's delivery rule", async () => {
    backend([needApproval]);
    render(<VaultApprovalCard />);
    expect(await screen.findByTestId("vault-need-save")).toBeDisabled();
    expect(screen.queryByTestId("vault-approval-approve")).toBeNull();
    fireEvent.change(screen.getByTestId("vault-secret-value"), { target: { value: "sk-PLACEHOLDER" } });
    fireEvent.click(screen.getByTestId("vault-need-save"));
    await vi.waitFor(() =>
      expect(vault.fulfillVaultNeed).toHaveBeenCalledWith("ap-5", {
        item: {
          kind: "api_key",
          title: "Stripe",
          tags: [],
          secret: "sk-PLACEHOLDER",
          settings: {
            "kfx.http.hosts": "api.stripe.com",
            "kfx.http.header": "Authorization",
            "kfx.http.prefix": "Bearer ",
          },
        },
      }),
    );
    await vi.waitFor(() => expect(screen.queryByTestId("vault-approval")).toBeNull());
  });

  it("answers a need with an item the vault already has", async () => {
    backend([needApproval]);
    vault.listVaultSecrets.mockResolvedValue([stripeItem]);
    render(<VaultApprovalCard />);
    fireEvent.change(await screen.findByTestId("vault-need-existing"), { target: { value: "item-stripe" } });
    fireEvent.click(screen.getByTestId("vault-need-save"));
    await vi.waitFor(() => expect(vault.fulfillVaultNeed).toHaveBeenCalledWith("ap-5", { itemId: "item-stripe" }));
  });
});
