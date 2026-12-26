// Vault data for the settings QA page: every panel filled, one approval per kind.
import type { WireApproval } from "../lib/vault";

const HTTP = { kind: "http" as const, host_allow: ["api.openai.com"], header_name: "Authorization" };
const NOW = Math.floor(Date.now() / 1000);

const APPROVALS: Record<string, WireApproval> = {
  http: {
    id: "ap-http",
    principal: "machine:build-linux/ferryx:9f2c4be0-1a77:5c1e7d02-88ab",
    kind: { kind: "lease", item_id: "it-openai", purpose: HTTP, reason: "Summarize the merged pull requests" },
    requested_ttl: 900,
    requested_uses: 1,
  },
  exec: {
    id: "ap-exec",
    principal: "claude-code",
    kind: {
      kind: "lease",
      item_id: "it-deploy",
      purpose: { kind: "exec", program_path: "/bin/zsh", interpreter: true },
      reason: "Deploy the preview site",
    },
    exec_details: {
      program_path: "/bin/zsh",
      program_sha256: "9f2c4be01a77d3528c6e0b41f5a9d8e7c3b2a19081726354af0be1cd2f3e4a5b",
      argv_template: [{ Literal: "-c" }, { Literal: "scripts/deploy-preview.sh --environment staging --wait" }],
      interpreter_warning: true,
    },
    requested_ttl: 900,
    requested_uses: 1,
  },
  need: {
    id: "ap-need",
    principal: "codex",
    kind: {
      kind: "need",
      title: "Stripe test key",
      item_kind: "api_key",
      reason: "The checkout test calls the Stripe sandbox",
      hosts: ["api.stripe.com"],
      header: "Authorization",
      prefix: "Bearer ",
    },
    requested_ttl: 900,
    requested_uses: 1,
  },
};

export function qaApprovals(kinds: string | null): WireApproval[] {
  return (kinds ?? "").split(",").flatMap((kind) => APPROVALS[kind] ?? []);
}

export const QA_VAULT_ITEMS = [
  { id: "it-openai", kind: "api_key", title: "OpenAI", tags: ["work"], origin: null, version: 3 },
  { id: "it-deploy", kind: "api_key", title: "Deploy token", tags: [], origin: null, version: 1 },
  { id: "it-github", kind: "login", title: "GitHub", tags: ["shared"], origin: "https://github.com", version: 7 },
  { id: "it-ssh", kind: "ssh_key", title: "Production bastion with a rather long name", tags: [], origin: null, version: 2 },
];

/** Answers one `cmd_vault_owner_op`; `empty` is a new vault. */
export function qaVaultOwnerOp(op: { method: string; params?: Record<string, unknown> }, kinds: string | null, empty: boolean) {
  const filled = <T,>(rows: T[]) => (empty ? [] : rows);
  switch (op.method) {
    case "approvals.list":
      return qaApprovals(kinds);
    case "items.list":
      return filled(QA_VAULT_ITEMS);
    case "item.settings": {
      const item = QA_VAULT_ITEMS.find((candidate) => candidate.id === op.params?.id) ?? QA_VAULT_ITEMS[0];
      return {
        ...item,
        has_username: item.kind === "login",
        settings: item.kind === "api_key" ? { "kfx.http.hosts": "api.openai.com", "kfx.http.header": "Authorization", "kfx.http.prefix": "Bearer " } : {},
      };
    }
    case "grant.list":
      return filled([
        { id: "gr-1", principal: "machine:build-linux/ferryx:9f2c4be0-1a77:5c1e7d02-88ab", item_id: "it-openai", purpose: HTTP, expires_at: NOW + 3000, uses_left: 18 },
        { id: "gr-2", principal: "claude-code", item_id: "it-github", purpose: { kind: "browser_fill", origin: "https://github.com" }, expires_at: NOW + 80_000, uses_left: 4 },
      ]);
    case "approver.list":
      return filled([{ id: "phone-1", label: "iPhone" }]);
    case "approver.requests":
      return filled([{ id: "phone-2", label: "Pixel", code: "K7QM-24TX" }]);
    case "provider.list":
      return [
        { kind: "onepassword", connected: !empty, path: "/usr/local/bin/op", available_path: "/usr/local/bin/op", unlocked: null },
        { kind: "bitwarden", connected: !empty, path: "/usr/local/bin/bw", available_path: empty ? null : "/usr/local/bin/bw", unlocked: false },
      ];
    case "holder.get":
      return { hostId: null, hosts: filled([{ hostId: "h1", displayLabel: "MacBook Pro", online: true }, { hostId: "h2", displayLabel: "build-linux", online: false }]) };
    case "devices.list":
      return [{ deviceId: "dev-9f2c4be01a77", name: "MacBook Pro", addedAtMs: (NOW - 900_000) * 1000, lastSeenAtMs: NOW * 1000 }];
    case "sync.status":
      return { hosts: filled([{ hostId: "h2", displayLabel: "build-linux", online: true, enrolled: true, hostDeviceId: "dev-2", lastSyncAt: (NOW - 90) * 1000, lastError: null }]) };
    case "policy.show":
      return { toml: empty ? "" : '[[rule]]\neffect = "ask"\nprincipal = "agent:*"\n', integrity: null };
    case "audit.tail":
      return filled([
        JSON.stringify({ seq: 42, ts: NOW - 20, event: "lease_redeemed", principal: "claude-code", item_id: "it-openai", purpose_kind: "http" }),
        JSON.stringify({ seq: 41, ts: NOW - 60, event: "approval_granted", principal: "claude-code", item_id: "it-openai", approver: "touch_id" }),
      ]);
    case "mcp.list":
      return ["claude", "codex", "opencode", "mhc", "cursor"].map((agent, index) => ({ agent, enabled: !empty && index < 2, supported: agent !== "cursor" }));
    default:
      return { ok: true };
  }
}
