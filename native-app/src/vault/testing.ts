// Vault requests as a computer sends them, for tests.
export const ID = "6a0f0f5e-0000-4000-8000-000000000001";
export const wire = (kind: object, more: object = {}) =>
  JSON.stringify({ id: ID, kind, principal: "machine:m-1/ferryx:claude", requested_ttl: 900, requested_uses: 1, ...more });

export const HTTP = { kind: "lease", item_id: "i-1", reason: "deploy", purpose: { kind: "http", host_allow: ["api.stripe.com"], header_name: "Authorization" } };
const argv = [{ Literal: "-c" }, { Param: { name: "script", pattern: ".*" } }];
export const EXEC = { kind: "lease", item_id: "i-1", reason: "", purpose: { kind: "exec", program_path: "/bin/sh", interpreter: false, argv_template: argv } };
export const SHELL = { exec_details: { program_path: "/bin/sh", program_sha256: "ab".repeat(32), argv_template: argv, interpreter_warning: true } };
export const NEED = { kind: "need", title: "Stripe", item_kind: "api_key", reason: "billing", hosts: ["api.stripe.com"], header: "Authorization", prefix: "Bearer ", origin: null };

export const listing = (approvals: string[], approvers: string[] = []) => ({
  approvals,
  approvers,
  items: [{ id: "i-1", title: "Stripe live" }, { id: "i-2", title: "GitHub" }],
  machines: [{ id: "m-1", name: "attic" }],
});
