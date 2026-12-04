import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";

/**
 * Bridge to the daemon-hosted keyferryx broker.
 *
 * The wire contract below is transcribed from keyferryx-core at the rev Ferryx pins
 * (`crates/keyferryx-core/src/service/{owner,protocol}.rs`) and the daemon's
 * `VaultStatusV1` / `VaultOwnerV1` request pair. Field names are the ones that cross the
 * wire unchanged: `ApprovalInfo` and `ItemSummary` carry no serde rename, so they stay
 * snake_case, while the daemon status struct is camelCase.
 *
 * Two Tauri commands carry everything, and they are the only names this module needs if the
 * backend renames them:
 *   - `cmd_vault_status`      -> daemon `VaultStatusV1`
 *   - `cmd_vault_owner_op`    -> daemon `VaultOwnerV1 { op: { method, params } }`
 * A broker failure arrives as a rejected invoke with `{ code, message, details }`; nothing in
 * this module inspects the prose of an error.
 */
export const VAULT_STATUS_COMMAND = "cmd_vault_status";
export const VAULT_OWNER_COMMAND = "cmd_vault_owner_op";

/** Emitted whenever the owner's pending approval list changes. */
export const VAULT_APPROVALS_EVENT = "vault-approvals-changed";

export type VaultBrokerStatus = {
  ready: boolean;
  code?: string;
  writerEpoch?: number;
};

export type VaultItemKind = "login" | "api_key" | "note" | "ssh_key";

export type VaultExecPurpose = {
  kind: "exec";
  programPath: string;
  interpreter: boolean;
  /** Pinned program digest, from the approval's `exec_details` (the purpose itself has none). */
  programSha256?: string;
  /** The argv template: literals as written, parameters as `{name}`. */
  argv?: string[];
};

export type VaultHttpPurpose = { kind: "http"; hostAllow: string[]; headerName: string };

/** Purpose projection sent to the owner. Never carries secret material. */
export type VaultPurpose =
  | VaultExecPurpose
  | VaultHttpPurpose
  | { kind: "browser_fill"; origin: string }
  | { kind: "ssh_askpass"; host: string };

/** Why the owner is being asked. */
export type VaultApprovalKind =
  | { kind: "register_agent"; name: string }
  | { kind: "lease"; itemId: string; purpose: VaultPurpose; reason: string };

export type VaultApproval = {
  id: string;
  kind: VaultApprovalKind;
  principal: string;
  itemId?: string;
  requestedTtl: number;
  requestedUses: number;
};

export type VaultSecretSummary = {
  id: string;
  kind: VaultItemKind;
  title: string;
  tags: string[];
  origin?: string;
  version: number;
};

export type VaultPolicy = {
  toml: string;
  /** `malformed_envelope` | `bad_signature` | `invalid_policy` | `rollback`, when tampered. */
  integrity?: string;
  integrityOk: boolean;
};

export type VaultAuditEntry = {
  seq: number;
  ts?: number;
  deviceId?: string;
  writerEpoch?: number;
  event: string;
  principal?: string;
  itemId?: string;
  leaseId?: string;
  purposeKind?: string;
  approver?: string;
};

/** Audit verification: either the whole chain walks, or the call fails with a code. */
export type VaultAuditVerification = {
  ok: boolean;
  entries: number;
  files?: number;
};

export type VaultDevice = { deviceId: string; name?: string; addedAtMs?: number; lastSeenAtMs?: number };

export type VaultDeviceJoin = {
  deviceId: string;
  name?: string;
  /** Six digits, shown as `XXX-XXX`. */
  sasCode: string;
};

export type VaultRotatedItem = { id: string; title: string };

export type VaultRemovalResult = { rotatedItems: VaultRotatedItem[] };

/** Agents with an MCP registration path; every other agent is listed as unsupported. */
export const VAULT_MCP_AGENTS = ["claude", "codex", "opencode", "mhc"] as const;
export type VaultMcpAgent = (typeof VAULT_MCP_AGENTS)[number];

export type VaultMcpRegistration = { agent: string; enabled: boolean; supported: boolean };

/** Owner-authored remote exec pin. A remote agent may only request execution through these. */
export type VaultRemotePinParam = { name: string; pattern?: string };

export type VaultRemotePin = {
  name: string;
  programPath: string;
  programSha256: string;
  argv: string[];
  params: VaultRemotePinParam[];
  items: string[];
  machine?: string | null;
  envName: string;
};

export type VaultError = { code: string; message: string; details?: unknown };

const FALLBACK_CODE = "VAULT_IPC_FAILED";

/**
 * Structured IPC errors only. The backend sends `{ code, message, details }`; anything else is
 * reported as a transport failure rather than guessed at from its text.
 */
export function extractVaultError(err: unknown): VaultError {
  if (err && typeof err === "object") {
    const record = err as Record<string, unknown>;
    const rawCode = typeof record.code === "string" ? record.code.trim() : "";
    const code = rawCode || FALLBACK_CODE;
    const rawMessage = typeof record.message === "string" ? record.message.trim() : "";
    return { code, message: rawMessage || code, details: record.details };
  }
  if (typeof err === "string" && err.trim()) return { code: FALLBACK_CODE, message: err.trim() };
  return { code: FALLBACK_CODE, message: "The vault request failed." };
}

export function vaultErrorCode(err: unknown): string {
  return extractVaultError(err).code;
}

/** The broker emits six raw digits; keep an already formatted code unchanged. */
export function formatSasCode(raw: string): string {
  const digits = raw.trim();
  if (!/^\d{6}$/.test(digits)) return digits;
  return `${digits.slice(0, 3)}-${digits.slice(3)}`;
}

function hasTauriInternals(): boolean {
  if (typeof window === "undefined") return false;
  return "__TAURI_INTERNALS__" in window;
}

async function ownerOp<T>(method: string, params?: Record<string, unknown>): Promise<T> {
  if (!hasTauriInternals()) throw { code: "VAULT_UNAVAILABLE", message: "The vault needs the desktop app." };
  return invoke<T>(VAULT_OWNER_COMMAND, { op: params ? { method, params } : { method } });
}

export function getVaultBrokerStatus(): Promise<VaultBrokerStatus> {
  if (!hasTauriInternals()) return Promise.resolve({ ready: false, code: "VAULT_UNAVAILABLE" });
  return invoke<VaultBrokerStatus>(VAULT_STATUS_COMMAND);
}

type WirePurpose =
  | { kind: "exec"; program_path: string; interpreter: boolean; argv_template?: WireArgSlot[] }
  | { kind: "http"; host_allow: string[]; header_name: string }
  | { kind: "browser_fill"; origin: string }
  | { kind: "ssh_askpass"; host: string };

type WireApprovalKind =
  | { kind: "register_agent"; name: string }
  | { kind: "lease"; item_id: string; purpose: WirePurpose; reason: string };

type WireApproval = {
  id: string;
  kind: WireApprovalKind;
  principal: string;
  item_id?: string | null;
  requested_ttl: number;
  requested_uses: number;
  /** What the broker resolved at request time; present on exec leases. */
  exec_details?: WireExecDetails | null;
};

/** keyferryx `ArgSlot`, externally tagged. */
type WireArgSlot = { Literal: string } | { Param: { name: string; pattern?: string } };

type WireExecDetails = {
  program_path: string;
  program_sha256: string;
  argv_template: WireArgSlot[];
  /** The broker's own interpreter check of the pinned program. */
  interpreter_warning: boolean;
};

function argvOf(slots: WireArgSlot[] | undefined): string[] | undefined {
  return slots?.map((slot) => ("Literal" in slot ? slot.Literal : `{${slot.Param.name}}`));
}

function toPurpose(wire: WirePurpose, exec?: WireExecDetails | null): VaultPurpose {
  switch (wire.kind) {
    case "exec":
      // The purpose's `interpreter` is the agent's own claim; the warning comes from the
      // broker's check of the program, so an agent cannot hide it by declaring false.
      return {
        kind: "exec",
        programPath: wire.program_path,
        interpreter: exec?.interpreter_warning === true || wire.interpreter === true,
        programSha256: exec?.program_sha256,
        argv: argvOf(exec?.argv_template ?? wire.argv_template),
      };
    case "http":
      return { kind: "http", hostAllow: wire.host_allow ?? [], headerName: wire.header_name };
    case "browser_fill":
      return { kind: "browser_fill", origin: wire.origin };
    case "ssh_askpass":
      return { kind: "ssh_askpass", host: wire.host };
  }
}

function toApproval(wire: WireApproval): VaultApproval {
  return {
    id: wire.id,
    kind: wire.kind.kind === "lease"
      ? {
          kind: "lease",
          itemId: wire.kind.item_id,
          purpose: toPurpose(wire.kind.purpose, wire.exec_details),
          reason: wire.kind.reason,
        }
      : { kind: "register_agent", name: wire.kind.name },
    principal: wire.principal,
    itemId: wire.item_id ?? (wire.kind.kind === "lease" ? wire.kind.item_id : undefined),
    requestedTtl: wire.requested_ttl,
    requestedUses: wire.requested_uses,
  };
}

export async function listVaultApprovals(): Promise<VaultApproval[]> {
  const wire = await ownerOp<WireApproval[]>("approvals.list");
  return (wire ?? []).map(toApproval);
}

/** Subscribes to the broker's approval-changed event. Web mode registers nothing. */
export function onVaultApprovals(listener: (approvals: VaultApproval[]) => void): Promise<UnlistenFn> {
  if (!hasTauriInternals()) return Promise.resolve(() => undefined);
  return listen<WireApproval[]>(VAULT_APPROVALS_EVENT, (event) => {
    listener((event.payload ?? []).map(toApproval));
  });
}

/**
 * Applies a decision. Approval makes the broker run OS user presence itself; this call only
 * asks for it, so a UI that never reached the user cannot approve anything.
 */
export function decideVaultApproval(
  id: string,
  decision: { approve: boolean; ttlSecs?: number; interpreterApproved?: boolean },
): Promise<void> {
  const params: Record<string, unknown> = { approval_id: id, approve: decision.approve };
  if (decision.approve && decision.ttlSecs !== undefined) params.ttl_override = decision.ttlSecs;
  if (decision.approve && decision.interpreterApproved) params.interpreter_approved = true;
  return ownerOp<void>("decide", params);
}

type WireItemSummary = {
  id: string;
  kind: VaultItemKind;
  title: string;
  tags?: string[];
  origin?: string | null;
  version: number;
};

function toSecretSummary(wire: WireItemSummary): VaultSecretSummary {
  return {
    id: wire.id,
    kind: wire.kind,
    title: wire.title,
    tags: wire.tags ?? [],
    origin: wire.origin ?? undefined,
    version: wire.version,
  };
}

/**
 * The owner surface exposes no item list in the pinned rev, so the list is derived from the
 * broker's `list_items` agent projection only when the backend provides one. Callers get an
 * empty list rather than an invented one when the method is unavailable.
 */
export async function listVaultSecrets(): Promise<VaultSecretSummary[]> {
  const wire = await ownerOp<WireItemSummary[]>("items.list");
  return (wire ?? []).map(toSecretSummary);
}

export type VaultSecretDraft = {
  kind: VaultItemKind;
  title: string;
  username?: string;
  origin?: string;
  tags?: string[];
  /** Sent once. The caller clears its own copy in `finally`. */
  secret: string;
};

/** Adds one item. Returns the broker-assigned id. */
export async function addVaultSecret(draft: VaultSecretDraft): Promise<string> {
  const params: Record<string, unknown> = {
    kind: draft.kind,
    title: draft.title,
    secret: draft.secret,
  };
  if (draft.username) params.username = draft.username;
  if (draft.origin) params.origin = draft.origin;
  if (draft.tags?.length) params.tags = draft.tags;
  const result = await ownerOp<{ id: string }>("item.add", params);
  return result?.id ?? "";
}

export function deleteVaultSecret(id: string): Promise<void> {
  return ownerOp<void>("item.delete", { id });
}

/** Presence-gated reveal. The value must never be written to state, storage or a log. */
export async function revealVaultSecret(id: string): Promise<string> {
  const result = await ownerOp<{ secret: string }>("reveal", { id });
  return result?.secret ?? "";
}

export async function getVaultPolicy(): Promise<VaultPolicy> {
  const wire = await ownerOp<{ toml?: string | null; integrity?: string | null }>("policy.show");
  const integrity = wire?.integrity ?? undefined;
  return { toml: wire?.toml ?? "", integrity, integrityOk: !integrity };
}

export async function applyVaultPolicy(toml: string): Promise<VaultPolicy> {
  await ownerOp<{ ok: boolean }>("policy.apply", { toml });
  return getVaultPolicy();
}

/** Audit lines come back as stored JSONL, newest first. A malformed line is skipped, not fatal. */
export async function getVaultAudit(limit = 50): Promise<VaultAuditEntry[]> {
  const lines = await ownerOp<string[]>("audit.tail", { n: limit });
  const entries: VaultAuditEntry[] = [];
  for (const line of lines ?? []) {
    let raw: Record<string, unknown>;
    try {
      raw = JSON.parse(line) as Record<string, unknown>;
    } catch {
      continue;
    }
    if (typeof raw.seq !== "number") continue;
    entries.push({
      seq: raw.seq,
      ts: typeof raw.ts === "number" ? raw.ts : undefined,
      deviceId: typeof raw.device_id === "string" ? raw.device_id : undefined,
      writerEpoch: typeof raw.writer_epoch === "number" ? raw.writer_epoch : undefined,
      event: typeof raw.event === "string" ? raw.event : "unknown",
      principal: typeof raw.principal === "string" ? raw.principal : undefined,
      itemId: typeof raw.item_id === "string" ? raw.item_id : undefined,
      leaseId: typeof raw.lease_id === "string" ? raw.lease_id : undefined,
      purposeKind: typeof raw.purpose_kind === "string" ? raw.purpose_kind : undefined,
      approver: typeof raw.approver === "string" ? raw.approver : undefined,
    });
  }
  return entries;
}

/**
 * Walks the audit chain. A broken chain fails the call, so a thrown error means "could not
 * verify" — never "intact".
 */
export async function verifyVaultAudit(): Promise<VaultAuditVerification> {
  const wire = await ownerOp<{ entries: number; files?: number }>("audit.verify");
  return { ok: true, entries: wire?.entries ?? 0, files: wire?.files };
}

/**
 * Devices and MCP registrations are owned by todos 21 and 17. The methods below are declared to
 * their intended shape; until those land the broker answers METHOD_NOT_AVAILABLE and the
 * sections show their empty state.
 */
export function listVaultDevices(): Promise<VaultDevice[]> {
  return ownerOp<VaultDevice[]>("devices.list");
}

export function listVaultDeviceJoins(): Promise<VaultDeviceJoin[]> {
  return ownerOp<VaultDeviceJoin[]>("devices.pending_joins");
}

/**
 * Approves a pending join. `sasCode` is what the user typed after reading the code on both
 * screens; the broker re-derives it from the stored join and compares, so a wrong or missing
 * code refuses instead of enrolling a device.
 */
export function approveVaultDeviceJoin(deviceId: string, sasCode: string): Promise<VaultDevice> {
  return ownerOp<VaultDevice>("devices.approve_join", {
    device_id: deviceId,
    sas_confirmed: true,
    sas_code: sasCode,
  });
}

export function removeVaultDevice(deviceId: string): Promise<VaultRemovalResult> {
  return ownerOp<VaultRemovalResult>("devices.remove", { device_id: deviceId });
}

/**
 * The joining device's own derivation of the six-digit code, parked by
 * `ferryx-cli vault join begin` on this machine.
 *
 * It is not a host value: the digits were computed here from the host's public keys and this
 * device's own join request. A host that answered with a code would have failed to parse.
 */
export type VaultJoinStart = {
  deviceId: string;
  name: string;
  /** This device's own derivation, formatted `XXX-XXX`. Never the host's. */
  sasCode: string;
  /** Present for daemon-proxied paired-host joins; absent for CLI-parked joins. */
  hostId?: string;
};

export type VaultJoinOutcome = {
  sasCode: string;
  hostDeviceId: string;
  pulledItems: number;
  pushedBatches: number;
};

export type VaultPairedJoinHost = {
  hostId: string;
  displayLabel: string;
  generation: string;
  status: string;
  relayOrigin: string;
};

export type VaultJoinPendingState = {
  pending: VaultJoinStart | null;
  hosts: VaultPairedJoinHost[];
};

/**
 * Legacy/CLI-compatible confirm path. `bearer` is a host machine token and MUST NOT be supplied
 * by renderer UI. The in-app UI uses `confirmPairedVaultJoin`, which routes through the daemon
 * over the paired-host secure transport where the bearer stays daemon-side.
 */
export function confirmVaultJoin(sasCode: string, bearer: string): Promise<VaultJoinOutcome> {
  return ownerOp<VaultJoinOutcome>("join.confirm", { sas_code: sasCode, bearer });
}

/** Lists machine-scoped paired hosts available for daemon-proxied in-app join. */
export function listVaultPairedJoinHosts(): Promise<VaultJoinPendingState> {
  return ownerOp<VaultJoinPendingState>("join.pending_hosts");
}

/** Starts a daemon-proxied join against an already paired machine host. No bearer reaches renderer. */
export function beginPairedVaultJoin(hostId: string, name: string): Promise<VaultJoinStart & { hostId: string }> {
  return ownerOp<VaultJoinStart & { hostId: string }>("join.begin_paired", { host_id: hostId, name });
}

/** Confirms a parked paired-host join through daemon-proxied secure transport. No bearer reaches renderer. */
export function confirmPairedVaultJoin(hostId: string, sasCode: string): Promise<VaultJoinOutcome> {
  return ownerOp<VaultJoinOutcome>("join.confirm_paired", { host_id: hostId, sas_code: sasCode });
}

export function cancelVaultJoin(): Promise<void> {
  return ownerOp<void>("join.cancel");
}

export function pendingVaultJoin(): Promise<VaultJoinStart | null> {
  return ownerOp<VaultJoinStart | null>("join.status");
}

export function getVaultMcpRegistrations(): Promise<VaultMcpRegistration[]> {
  return ownerOp<VaultMcpRegistration[]>("mcp.list");
}

export function setVaultMcpRegistration(agent: VaultMcpAgent, enabled: boolean): Promise<VaultMcpRegistration> {
  return ownerOp<VaultMcpRegistration>("mcp.set", { agent, enabled });
}

// ---------- Remote exec pins (task 20) ----------

export function listRemotePins(): Promise<VaultRemotePin[]> {
  return ownerOp<VaultRemotePin[]>("remote.pins.list");
}

export function upsertRemotePin(pin: VaultRemotePin): Promise<void> {
  return ownerOp<void>("remote.pins.upsert", {
    name: pin.name,
    program_path: pin.programPath,
    program_sha256: pin.programSha256,
    argv: pin.argv,
    params: pin.params.map((p) => (p.pattern ? { name: p.name, pattern: p.pattern } : { name: p.name })),
    items: pin.items,
    machine: pin.machine ?? null,
    env_name: pin.envName,
  });
}

export function removeRemotePin(name: string): Promise<void> {
  return ownerOp<void>("remote.pins.remove", { name });
}

export function remotePinDigest(programPath: string): Promise<string> {
  return ownerOp<{ sha256: string }>("remote.pins.digest", { program_path: programPath }).then(
    (result) => result?.sha256 ?? "",
  );
}

export function describePin(pin: VaultRemotePin): string {
  const lines = [
    `name: ${pin.name}`,
    `program: ${pin.programPath}`,
    `sha256: ${pin.programSha256}`,
    `argv: ${pin.argv.length ? pin.argv.join(" ") : "(none)"}`,
    `params: ${pin.params.length ? pin.params.map((p) => (p.pattern ? `${p.name} ${p.pattern}` : p.name)).join(", ") : "(none)"}`,
    `items: ${pin.items.join(", ")}`,
    `machine: ${pin.machine ?? "any"}`,
    `env: ${pin.envName}`,
  ];
  return lines.join("\n");
}
