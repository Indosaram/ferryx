import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";

import { tr } from "../mail/app/i18n/language";
import { listRemoteDevices } from "./tauri";
import { userFacingError } from "./userFacingError";

/**
 * Bridge to the daemon-hosted keyferryx broker.
 *
 * The wire contract below is transcribed from keyferryx-core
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
export const BROWSER_SYNC_SET_VAULT_ACCOUNT_SYNC_COMMAND = "cmd_browser_sync_set_vault_account_sync";
export const BROWSER_SYNC_REMOVE_MACHINE_COMMAND = "cmd_browser_sync_remove_machine";
export const BROWSER_SYNC_REMOVE_MACHINE_CONFIRM_COMMAND = "cmd_browser_sync_remove_machine_confirm_text";

/** Unified confirmation text displayed before removing a synced machine across browser & vault. */
export const REMOVE_MACHINE_CONFIRM_TEXT =
  "Removing this machine revokes its vault and browser sync access, rotates your account sync key, and changes your recovery secret. Any edits the removed machine has not uploaded will be lost.";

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
  | { kind: "list_items" }
  | { kind: "lease"; itemId: string; purpose: VaultPurpose; reason: string }
  | ({ kind: "need" } & VaultNeed);

/** A secret an agent asks the owner to register. The delivery fields are only its suggestion. */
export type VaultNeed = {
  title: string;
  itemKind: VaultItemKind;
  reason: string;
  hosts: string[];
  header?: string;
  prefix?: string;
  origin?: string;
};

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

/** Metadata-only summary of one concurrent or restorable version head; never contains secrets. */
export type VaultItemVersionSummary = {
  rev: string;
  kind?: VaultItemKind;
  title?: string;
  origin?: string;
  tags: string[];
  /** Unix timestamp in seconds (as returned by `keyferryx-core::store::ItemVersionSummary`). */
  editedAt: number;
  writer: string;
  deleted: boolean;
  restorable: boolean;
};

export type VaultResolveMode = "one" | "both";

export type VaultResolveOutcome = {
  keptId: string;
  createdIds: string[];
  version: number;
};

export type VaultRestorableItem = {
  id: string;
  versions: VaultItemVersionSummary[];
};

export type VaultPolicyMergeNotice = {
  mergedAtMs: number;
  tightenedRules: string[];
  peerDeviceId: string;
  peerDeviceName?: string;
};

export type VaultPolicyRefusal = {
  code: string;
  plainMessage: string;
  signerDeviceId: string;
  atMs: number;
};

export type VaultPolicySyncStatus = {
  status: "idle" | "synced" | "merged" | "refused" | string;
  rev?: string;
  lastSyncedAtMs?: number;
  lastWriterDeviceId?: string;
  lastMerge?: VaultPolicyMergeNotice | null;
  lastRefusal?: VaultPolicyRefusal | null;
};

export type VaultSyncRoute = "direct" | "account" | "both" | "none";

export type VaultDeviceSyncStatus = {
  deviceId: string;
  name: string;
  hostId?: string;
  /** Milliseconds since the epoch, or null when this machine has not synced yet. */
  lastSync: number | null;
  route: VaultSyncRoute;
  pendingCount: number;
  lastError?: string | null;
  plainError?: string | null;
};

/**
 * Sync state of one paired machine, as the daemon reports it (`sync.status`).
 *
 * `lastError` is a stable code, never prose: the daemon names `DEVICE_REMOVED` when this vault
 * dropped the host's device and `HOST_VAULT_CHANGED` when the host now serves a different vault.
 * Anything else is a transport failure the daemon recorded verbatim.
 */
export type VaultSyncHost = {
  hostId: string;
  displayLabel: string;
  online: boolean;
  enrolled: boolean;
  hostDeviceId: string | null;
  /** Milliseconds since the epoch, or null when this host has not synced yet. */
  lastSyncAt: number | null;
  lastError: string | null;
  plainError?: string | null;
};

export type VaultSyncStatus = {
  hosts: VaultSyncHost[];
  accountSyncEnabled?: boolean;
  rotationPending?: boolean;
  pendingRotationDeviceId?: string | null;
  accountLastSync?: number | null;
  accountPendingCount?: number;
  policySync?: VaultPolicySyncStatus | null;
  confirmText?: string;
  devices?: VaultDeviceSyncStatus[];
};

export type VaultRotatedItem = { id: string; title: string };

export type VaultRemovalResult = { rotatedItems: VaultRotatedItem[] };

export type VaultUnifiedRemovalOutcome = {
  targetDeviceId: string;
  step: string;
  locallyRevoked: boolean;
  rotationPending: boolean;
  recoverySecretChanged: boolean;
  newRecoverySecret?: string | null;
  confirmText: string;
  rotatedItems: Array<[string, string]>;
  revokedPrincipals: string[];
  lastError?: string | null;
};

/** Agents with an MCP registration path; every other agent is listed as unsupported. */
export const VAULT_MCP_AGENTS = ["claude", "codex", "opencode", "mhc"] as const;
export type VaultMcpAgent = (typeof VAULT_MCP_AGENTS)[number];

export type VaultMcpRegistration = {
  agent: string;
  enabled: boolean;
  supported: boolean;
  /** Config file that still holds an entry an older Ferryx wrote; turning the agent off removes it. */
  legacyConfigPath?: string;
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

/** Plain-language sentence for a vault error, branched strictly on its code; never `CODE: message`. */
export function describeVaultError(err: unknown): string {
  const { code } = extractVaultError(err);
  switch (code) {
    case "BROKER_UNAVAILABLE":
      return tr("The vault service is not available right now.", "지금은 보관함 서비스를 사용할 수 없습니다.");
    case "VAULT_UNAVAILABLE":
      return tr("The vault needs the desktop app.", "보관함을 사용하려면 데스크톱 앱이 필요합니다.");
    case "VAULT_REQUEST_FAILED":
    case "VAULT_IPC_FAILED":
      return tr("The vault request failed.", "보관함 요청을 처리하지 못했습니다.");
    case "INVALID_ARGUMENT":
      return tr("That request is invalid or no longer waiting.", "요청이 올바르지 않거나 더 이상 대기 중이 아닙니다.");
    case "SECRET_NOT_FOUND":
      return tr("This phone's signing key is missing. Set up this phone again.", "이 휴대폰의 서명 키가 없습니다. 이 휴대폰을 다시 설정하세요.");
    case "USER_CANCELLED":
    case "PRESENCE_DENIED":
    case "APPROVAL_PRESENCE_DENIED":
      return tr("Approval cancelled.", "승인이 취소되었습니다.");
    case "APPROVER_NOT_FOUND":
      return tr("This phone is not accepted on the computer yet.", "이 휴대폰이 아직 컴퓨터에서 허용되지 않았습니다.");
    case "APPROVAL_NOT_FOUND":
      return tr("This request is no longer waiting.", "이 요청은 더 이상 대기 중이 아닙니다.");
    case "ITEM_NOT_FOUND":
      return tr("That item no longer exists.", "그 항목은 더 이상 없습니다.");
    case "PROVIDER_LOCKED":
      return tr("Unlock the password manager first.", "먼저 비밀번호 관리자의 잠금을 해제하세요.");
    case "NOT_CONNECTED":
      return tr("Connect the password manager first.", "먼저 비밀번호 관리자를 연결하세요.");
    case "PERMISSION_DENIED":
      return tr("You do not have permission to do that.", "이 작업을 수행할 권한이 없습니다.");
    case "POLICY_DENIED":
      return tr("This action isn't allowed by your vault policy.", "보관함 정책에 따라 이 작업을 수행할 수 없습니다.");
    case "METHOD_NOT_AVAILABLE":
    case "DAEMON_UPGRADE_REQUIRED":
      return tr("Update Ferryx on that computer and try again.", "그 컴퓨터에서 Ferryx를 업데이트한 뒤 다시 시도하세요.");
    case "BROKER_BUSY":
    case "VAULT_LOCKED":
      return tr("The vault is busy with another operation. Try again shortly.", "보관함이 다른 작업을 처리하고 있습니다. 잠시 후 다시 시도하세요.");
    case "KEYCHAIN_UNAVAILABLE":
      return tr("The system keychain is locked or unavailable on this computer.", "이 컴퓨터의 시스템 키체인이 잠겨 있거나 사용할 수 없습니다.");
    default:
      return userFacingError(err, { lead: tr("The vault request failed.", "보관함 요청을 처리하지 못했습니다.") });
  }
}

export function vaultErrorCode(err: unknown): string {
  return extractVaultError(err).code;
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
  | { kind: "list_items" }
  | { kind: "lease"; item_id: string; purpose: WirePurpose; reason: string }
  | {
      kind: "need";
      title: string;
      item_kind: VaultItemKind;
      reason: string;
      hosts?: string[];
      header?: string | null;
      prefix?: string | null;
      origin?: string | null;
    };

export type WireApproval = {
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

function toApprovalKind(wire: WireApproval): VaultApprovalKind {
  const kind = wire.kind;
  switch (kind.kind) {
    case "lease":
      return {
        kind: "lease",
        itemId: kind.item_id,
        purpose: toPurpose(kind.purpose, wire.exec_details),
        reason: kind.reason,
      };
    case "need":
      return {
        kind: "need",
        title: kind.title,
        itemKind: kind.item_kind,
        reason: kind.reason,
        hosts: kind.hosts ?? [],
        header: kind.header ?? undefined,
        prefix: kind.prefix ?? undefined,
        origin: kind.origin ?? undefined,
      };
    case "register_agent":
      return { kind: "register_agent", name: kind.name };
    case "list_items":
      return { kind: "list_items" };
  }
}

export function toApproval(wire: WireApproval): VaultApproval {
  return {
    id: wire.id,
    kind: toApprovalKind(wire),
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

/** How long and how many times an approval may be reused without asking again. */
export type VaultGrantLimits = { ttlSecs: number; maxUses: number };

export function toWireLimits(limits: VaultGrantLimits) {
  return { ttl_seconds: limits.ttlSecs, max_uses: limits.maxUses };
}

/**
 * Applies a decision. Approval makes the broker run OS user presence itself; this call only
 * asks for it, so a UI that never reached the user cannot approve anything.
 */
export function decideVaultApproval(
  id: string,
  decision: { approve: boolean; ttlSecs?: number; interpreterApproved?: boolean; grant?: VaultGrantLimits },
): Promise<void> {
  const params: Record<string, unknown> = { approval_id: id, approve: decision.approve };
  if (decision.approve && decision.ttlSecs !== undefined) params.ttl_override = decision.ttlSecs;
  if (decision.approve && decision.interpreterApproved) params.interpreter_approved = true;
  if (decision.approve && decision.grant) params.grant = toWireLimits(decision.grant);
  return ownerOp<void>("decide", params);
}

export type VaultDecision = Parameters<typeof decideVaultApproval>[1];
export type VaultProvidedItem = { itemId: string } | { item: VaultSecretDraft };

/** Names of the paired machines that may ask, by the id their requests carry. */
export type VaultMachineNames = Record<string, string>;

export async function listVaultMachines(): Promise<VaultMachineNames> {
  const devices = await listRemoteDevices();
  return Object.fromEntries(devices.map((device) => [device.accountMachineId?.trim() || device.id, device.name]));
}

/** Who asks, in words. The broker's own principal is an id, so callers show it separately. */
export function describeRequester(principal: string, machines: VaultMachineNames): string {
  const [, machineId, claimed] = /^machine:([^/]+)\/(.*)$/.exec(principal) ?? [null, null, principal];
  const name = /^ferryx-supervisor:/.test(claimed)
    ? "The supervisor"
    : /^ferryx:/.test(claimed)
      ? "An agent"
      : claimed;
  return machineId ? `${name} on ${machines[machineId] ?? "a paired machine"}` : name;
}

/** Where the approval card reads requests from and sends answers to. */
export type VaultApprovalSource = {
  list: () => Promise<VaultApproval[]>;
  /** Calls back with the whole pending list on every change. */
  subscribe: (listener: (approvals: VaultApproval[]) => void) => Promise<UnlistenFn>;
  items: () => Promise<Pick<VaultSecretSummary, "id" | "title">[]>;
  machines: () => Promise<VaultMachineNames>;
  decide: (id: string, decision: VaultDecision) => Promise<void>;
  fulfill: (id: string, provided: VaultProvidedItem) => Promise<void>;
};

/** A phone asking to approve this machine's requests; it counts only once accepted. */
export type VaultApproverRequest = { id: string; label: string; code: string };
export type VaultApprover = { id: string; label: string };

export const VAULT_APPROVER_REQUESTS_EVENT = "vault-approver-requests-changed";

export function listVaultApprovers(): Promise<VaultApprover[]> {
  return ownerOp<VaultApprover[]>("approver.list");
}

export function listVaultApproverRequests(): Promise<VaultApproverRequest[]> {
  return ownerOp<VaultApproverRequest[]>("approver.requests");
}

export function onVaultApproverRequests(listener: (requests: VaultApproverRequest[]) => void): Promise<UnlistenFn> {
  if (!hasTauriInternals()) return Promise.resolve(() => undefined);
  return listen<VaultApproverRequest[]>(VAULT_APPROVER_REQUESTS_EVENT, (event) => listener(event.payload ?? []));
}

export async function acceptVaultApprover(id: string): Promise<void> {
  await ownerOp("approver.accept", { id });
}

export async function dismissVaultApprover(id: string): Promise<void> {
  await ownerOp("approver.dismiss", { id });
}

export async function removeVaultApprover(id: string): Promise<void> {
  await ownerOp("approver.remove", { id });
}

/** Answers a `need` with a new item or one the vault already has. */
export async function fulfillVaultNeed(
  approvalId: string,
  provided: VaultProvidedItem,
): Promise<void> {
  await ownerOp<{ id: string }>("need.fulfill", {
    approval_id: approvalId,
    ...("itemId" in provided ? { item_id: provided.itemId } : { item: toWireDraft(provided.item) }),
  });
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

/** Metadata of every item. Values never cross this call. */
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
  /** Sent once. The caller clears its own copy in `finally`. Empty for a linked item. */
  secret: string;
  settings?: VaultItemSettingValues;
};

/** Where a value lives and where it may be sent, by keyferryx field name. `null` removes one. */
export type VaultItemSettingName =
  | "kfx.provider"
  | "kfx.ref"
  | "kfx.ref.field"
  | "kfx.http.hosts"
  | "kfx.http.header"
  | "kfx.http.prefix";
export type VaultItemSettingValues = Partial<Record<VaultItemSettingName, string | null>>;

export function toWireDraft(draft: VaultSecretDraft): Record<string, unknown> {
  const params: Record<string, unknown> = { kind: draft.kind, title: draft.title, secret: draft.secret };
  if (draft.username) params.username = draft.username;
  if (draft.origin) params.origin = draft.origin;
  if (draft.tags?.length) params.tags = draft.tags;
  if (draft.settings) params.settings = draft.settings;
  return params;
}

/** Adds one item. Returns the broker-assigned id. */
export async function addVaultSecret(draft: VaultSecretDraft): Promise<string> {
  const result = await ownerOp<{ id: string }>("item.add", toWireDraft(draft));
  return result?.id ?? "";
}

/** One item as the edit form needs it. The value and the login name are never included. */
export type VaultItemDetails = {
  id: string;
  kind: VaultItemKind;
  title: string;
  origin?: string;
  tags: string[];
  hasUsername: boolean;
  settings: VaultItemSettingValues;
};

export async function getVaultItem(id: string): Promise<VaultItemDetails> {
  const wire = await ownerOp<{
    id: string;
    kind: VaultItemKind;
    title: string;
    origin?: string | null;
    tags?: string[];
    has_username: boolean;
    settings: VaultItemSettingValues;
  }>("item.settings", { id });
  return {
    id: wire.id,
    kind: wire.kind,
    title: wire.title,
    origin: wire.origin ?? undefined,
    tags: wire.tags ?? [],
    hasUsername: wire.has_username,
    settings: wire.settings,
  };
}

/** A partial edit; an absent field keeps its stored value. */
export type VaultItemPatch = {
  title?: string;
  username?: string;
  secret?: string;
  origin?: string;
  tags?: string[];
  settings?: VaultItemSettingValues;
};

export async function patchVaultItem(id: string, patch: VaultItemPatch): Promise<void> {
  await ownerOp<{ ok: boolean }>("item.patch", { id, patch });
}

export function deleteVaultSecret(id: string): Promise<void> {
  return ownerOp<void>("item.delete", { id });
}

/** Presence-gated reveal. The value must never be written to state, storage or a log. */
export async function revealVaultSecret(id: string): Promise<string> {
  const result = await ownerOp<{ secret: string }>("reveal", { id });
  return result?.secret ?? "";
}

/** Lists metadata-only concurrent (or restorable deleted) version heads for one item. */
export async function listVaultItemVersions(id: string): Promise<VaultItemVersionSummary[]> {
  const wire = await ownerOp<VaultItemVersionSummary[]>("item.versions", { id });
  return (wire ?? []).map((entry) => ({
    ...entry,
    tags: entry.tags ?? [],
  }));
}

/**
 * Resolves concurrent versions of a live item after broker-side presence confirmation:
 * - `"one"`: keeps `rev` and moves unchosen heads into causal ancestors.
 * - `"both"`: keeps `rev` on this item and splits every other concurrent head into its own item.
 */
export function resolveVaultItem(
  id: string,
  rev: string,
  mode: VaultResolveMode,
): Promise<VaultResolveOutcome> {
  return ownerOp<VaultResolveOutcome>("item.resolve", { id, rev, mode });
}

/** Restores a deleted item from a locally restorable head after presence confirmation. */
export function restoreVaultItem(id: string, rev: string): Promise<{ ok: true; version: number }> {
  return ownerOp<{ ok: true; version: number }>("item.restore", { id, rev });
}

/** Lists deleted items that retain locally restorable metadata heads (never returns secrets). */
export async function listRestorableVaultItems(): Promise<VaultRestorableItem[]> {
  const wire = await ownerOp<VaultRestorableItem[]>("items.restorable");
  return (wire ?? []).map((entry) => ({
    id: entry.id,
    versions: (entry.versions ?? []).map((v) => ({ ...v, tags: v.tags ?? [] })),
  }));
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

export function getVaultPolicySyncStatus(): Promise<VaultPolicySyncStatus> {
  return ownerOp<VaultPolicySyncStatus>("policy.sync_status");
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

export function removeVaultDevice(deviceId: string): Promise<VaultRemovalResult> {
  return ownerOp<VaultRemovalResult>("devices.remove", { device_id: deviceId });
}

/**
 * Translates typed sync/policy error codes into plain, actionable sentences in the app language.
 * Unknown codes fall back to a plain sentence rather than exposing raw codes.
 */
export function describeSyncErrorCode(code: string): string {
  const trimmed = code.trim();
  switch (trimmed) {
    case "DEVICE_REMOVED":
      return tr(
        "Sync stopped: this vault removed that machine's device.",
        "동기화가 중지되었습니다. 이 보관함에서 그 컴퓨터가 제거되었습니다.",
      );
    case "HOST_VAULT_CHANGED":
      return tr(
        "Sync stopped: that machine has a different vault now.",
        "동기화가 중지되었습니다. 그 컴퓨터가 이제 다른 보관함을 사용합니다.",
      );
    case "HOST_UNAVAILABLE":
      return tr(
        "Machine is unreachable right now. Sync will resume when it reconnects.",
        "지금은 그 컴퓨터에 연결할 수 없습니다. 다시 연결되면 동기화가 재개됩니다.",
      );
    case "HOST_UNSUPPORTED":
      return tr(
        "That machine is running an older Ferryx version that does not support this sync step.",
        "그 컴퓨터의 Ferryx 버전이 오래되어 이 동기화 단계를 지원하지 않습니다. 그 컴퓨터에서 Ferryx를 업데이트하세요.",
      );
    case "REPAIR_REQUIRED":
      return tr(
        "This machine needs to be re-paired before vault sync can continue.",
        "보관함 동기화를 계속하려면 그 컴퓨터를 다시 페어링해야 합니다.",
      );
    case "PAIRED_HOST_STALE_GENERATION":
      return tr(
        "Pairing changed on that machine. Re-pair it to resume sync.",
        "그 컴퓨터의 페어링이 변경되었습니다. 동기화를 재개하려면 다시 페어링하세요.",
      );
    case "TIMEOUT":
      return tr(
        "Sync timed out waiting for that machine to respond.",
        "그 컴퓨터의 응답을 기다리다 동기화 시간이 초과되었습니다.",
      );
    case "UNAUTHORIZED":
    case "POLICY_DENIED":
      return tr(
        "Sync was refused: this machine no longer has permission.",
        "동기화가 거부되었습니다. 이 컴퓨터에 더 이상 권한이 없습니다.",
      );
    case "SYNC_NEEDS_KEY":
    case "SYNC_KEY_CHANGED":
      return tr(
        "Account sync needs your recovery secret to unlock synced data.",
        "동기화된 데이터를 잠금 해제하려면 계정 동기화 복구 비밀 키가 필요합니다.",
      );
    case "SYNC_NOT_SIGNED_IN":
      return tr(
        "Sign in to your Ferryx account to sync through the account mailbox.",
        "계정을 통해 동기화하려면 Ferryx 계정에 로그인하세요.",
      );
    case "SYNC_OFFLINE":
    case "SYNC_NETWORK":
      return tr(
        "Account sync server is temporarily unreachable.",
        "계정 동기화 서버에 일시적으로 연결할 수 없습니다.",
      );
    case "SYNC_QUOTA_EXCEEDED":
      return tr(
        "Account sync storage is full. Free space or turn off account sync.",
        "계정 동기화 저장 공간이 가득 찼습니다. 공간을 확보하거나 계정 동기화를 끄세요.",
      );
    case "POLICY_UNTRUSTED_SIGNER":
      return tr(
        "Refused a policy update signed by a removed or unrecognized device.",
        "제거되었거나 알 수 없는 기기가 서명한 정책 업데이트를 거부했습니다.",
      );
    case "POLICY_BAD_SIGNATURE":
      return tr(
        "Refused a policy update whose device signature could not be verified.",
        "기기 서명을 확인할 수 없는 정책 업데이트를 거부했습니다.",
      );
    case "BROKER_BUSY":
    case "VAULT_LOCKED":
      return tr(
        "Vault is busy with another operation. Try syncing again shortly.",
        "보관함이 다른 작업을 처리하고 있습니다. 잠시 후 다시 동기화하세요.",
      );
    case "KEYCHAIN_UNAVAILABLE":
      return tr(
        "OS keychain is locked or unavailable on this machine.",
        "이 컴퓨터의 시스템 키체인이 잠겨 있거나 사용할 수 없습니다.",
      );
    case "BATCH_TOO_LARGE":
      return tr(
        "A vault item is too large to sync in one batch.",
        "보관함 항목이 너무 커서 한 번에 동기화할 수 없습니다.",
      );
    case "DEVICE_NOT_APPROVED":
    case "SYNC_UNAUTHENTICATED":
      return tr(
        "This device is not approved by that machine's vault.",
        "이 기기는 그 컴퓨터의 보관함에서 승인되지 않았습니다.",
      );
    default:
      return userFacingError(trimmed ? { code: trimmed } : null, {
        lead: tr("Couldn't sync with that computer.", "그 컴퓨터와 동기화하지 못했습니다."),
      });
  }
}

/**
 * Per-machine sync health across direct paired-host sync and the encrypted account mailbox.
 */
export async function getVaultSyncStatus(): Promise<VaultSyncStatus> {
  const wire = await ownerOp<Partial<VaultSyncStatus>>("sync.status");
  return {
    hosts: wire?.hosts ?? [],
    accountSyncEnabled: wire?.accountSyncEnabled,
    rotationPending: wire?.rotationPending,
    pendingRotationDeviceId: wire?.pendingRotationDeviceId,
    accountLastSync: wire?.accountLastSync,
    accountPendingCount: wire?.accountPendingCount,
    policySync: wire?.policySync,
    confirmText: wire?.confirmText,
    devices: wire?.devices,
  };
}

/** Runs one sync round now instead of waiting for the daemon's timer. */
export function syncVaultNow(): Promise<{ ok: true }> {
  return ownerOp<{ ok: true }>("sync.now");
}

/** Enables or disables `vault.accountSync` (syncing encrypted vault items via the account store). */
export async function setVaultAccountSync(enabled: boolean): Promise<{ enabled: boolean; deleted?: number }> {
  if (!hasTauriInternals()) throw { code: "VAULT_UNAVAILABLE", message: "The vault needs the desktop app." };
  const result = await invoke<{
    accountSyncEnabled?: boolean;
    deletedRecords?: number;
    enabled?: boolean;
    deleted?: number;
  } | null>(BROWSER_SYNC_SET_VAULT_ACCOUNT_SYNC_COMMAND, { enabled });
  return {
    enabled: result?.accountSyncEnabled ?? result?.enabled ?? enabled,
    deleted: result?.deletedRecords ?? result?.deleted,
  };
}

/** Removes a synced machine across both browser sync and vault (with resumable key rotation). */
export async function removeSyncedMachine(deviceId: string): Promise<VaultUnifiedRemovalOutcome> {
  if (!hasTauriInternals()) throw { code: "VAULT_UNAVAILABLE", message: "The vault needs the desktop app." };
  return invoke<VaultUnifiedRemovalOutcome>(BROWSER_SYNC_REMOVE_MACHINE_COMMAND, {
    deviceId,
  });
}

/** Fetches the unified remove-machine confirmation warning text from the backend (with safe fallback). */
export async function getRemoveMachineConfirmText(): Promise<string> {
  if (!hasTauriInternals()) return REMOVE_MACHINE_CONFIRM_TEXT;
  try {
    const text = await invoke<string>(BROWSER_SYNC_REMOVE_MACHINE_CONFIRM_COMMAND);
    return text?.trim() || REMOVE_MACHINE_CONFIRM_TEXT;
  } catch {
    return REMOVE_MACHINE_CONFIRM_TEXT;
  }
}

export type VaultMcpInstallDetectedResult = {
  registrations: VaultMcpRegistration[];
  installed: string[];
  alreadyEnabled: string[];
  failed: Array<{ agent: string; code: string; error: string }>;
};

export function getVaultMcpRegistrations(): Promise<VaultMcpRegistration[]> {
  return ownerOp<VaultMcpRegistration[]>("mcp.list");
}

export function setVaultMcpRegistration(agent: VaultMcpAgent, enabled: boolean): Promise<VaultMcpRegistration> {
  return ownerOp<VaultMcpRegistration>("mcp.set", { agent, enabled });
}

export function installDetectedVaultMcpRegistrations(): Promise<VaultMcpInstallDetectedResult> {
  return ownerOp<VaultMcpInstallDetectedResult>("mcp.install_detected");
}

/** An approval that covers later uses until it expires or runs out. */
export type VaultGrant = {
  id: string;
  principal: string;
  itemId: string;
  purpose: VaultPurpose;
  /** Unix seconds. */
  expiresAt: number;
  usesLeft: number;
};

export async function listVaultGrants(): Promise<VaultGrant[]> {
  const wire = await ownerOp<
    { id: string; principal: string; item_id: string; purpose: WirePurpose; expires_at: number; uses_left: number }[]
  >("grant.list");
  return (wire ?? []).map((grant) => ({
    id: grant.id,
    principal: grant.principal,
    itemId: grant.item_id,
    purpose: toPurpose(grant.purpose),
    expiresAt: grant.expires_at,
    usesLeft: grant.uses_left,
  }));
}

/** Approves HTTP use of one item before the work starts, under the item's own delivery rule. */
export async function createVaultGrant(grant: {
  itemId: string;
  principal: string;
  limits: VaultGrantLimits;
}): Promise<void> {
  await ownerOp<{ id: string }>("grant.create", {
    item: grant.itemId,
    principal: grant.principal,
    limits: toWireLimits(grant.limits),
  });
}

export async function revokeVaultGrant(id: string): Promise<void> {
  await ownerOp<{ revoked: number }>("grant.revoke", { grant_id: id });
}

export type VaultProviderKind = "onepassword" | "bitwarden";

export type VaultProvider = {
  kind: VaultProviderKind;
  connected: boolean;
  path?: string;
  /** The manager's command-line program found on this machine. */
  availablePath?: string;
  /** Null for a manager that unlocks itself. */
  unlocked: boolean | null;
};

export async function listVaultProviders(): Promise<VaultProvider[]> {
  const wire = await ownerOp<
    {
      kind: VaultProviderKind;
      connected: boolean;
      path?: string | null;
      available_path?: string | null;
      unlocked: boolean | null;
    }[]
  >("provider.list");
  return (wire ?? []).map((provider) => ({
    kind: provider.kind,
    connected: provider.connected,
    path: provider.path ?? undefined,
    availablePath: provider.available_path ?? undefined,
    unlocked: provider.unlocked,
  }));
}

export async function connectVaultProvider(kind: VaultProviderKind, path?: string): Promise<void> {
  await ownerOp("provider.connect", path ? { provider: kind, path } : { provider: kind });
}

export async function disconnectVaultProvider(kind: VaultProviderKind): Promise<void> {
  await ownerOp("provider.disconnect", { provider: kind });
}

export async function unlockBitwarden(password: string): Promise<void> {
  await ownerOp("provider.unlock", { password });
}

export async function lockBitwarden(): Promise<void> {
  await ownerOp("provider.lock");
}

/** Which machine's vault this machine uses. `hostId` is null when it uses its own. */
export type VaultHolderStatus = {
  hostId: string | null;
  hosts: { hostId: string; displayLabel: string; online: boolean }[];
};

export function getVaultHolder(): Promise<VaultHolderStatus> {
  return ownerOp<VaultHolderStatus>("holder.get");
}

export function setVaultHolder(hostId: string | null): Promise<VaultHolderStatus> {
  return ownerOp<VaultHolderStatus>("holder.set", { host_id: hostId });
}
