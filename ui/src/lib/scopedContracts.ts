/** Scoped contracts only: transport adapters must parse untrusted JSON. */
export type Epoch = string;
export interface TargetRef {
  readonly hostId: string;
  readonly ownerId: string;
  /** Canonical decimal u64, never a JavaScript number. */
  readonly epoch: Epoch;
  readonly backendSessionId: string;
}

export type RunTarget = { readonly kind: "local" }
  | { readonly kind: "ssh"; readonly hostId: string }
  | { readonly kind: "pairedDaemon"; readonly hostId: string };
export type ScopeCapability = "scopeControlV1" | "sshHelperV1" | "managedCodexV1" | "captureV1";
export type InventoryCompleteness = "complete" | "partial" | "unknown";
export interface InventorySnapshot<T> {
  readonly revision: number;
  readonly items: readonly T[];
  readonly completeness: InventoryCompleteness;
  readonly unavailableHosts: readonly string[];
}
/** Mirrors `CanonicalProvider` in `crates/ferryx-foundation/src/scoped_contracts.rs` (serde camelCase). */
export type CanonicalProvider =
  | "codex" | "claude" | "omo" | "pi" | "omp" | "gjc" | "antigravity" | "opencode"
  | "copilot" | "cursor" | "kimi" | "cline" | "grok" | "droid" | "crush";
export type TransitionKind = "waiting" | "working" | "idle" | "taskComplete" | "stopped" | "removed";
export type TransitionSource =
  | { readonly kind: "provider"; readonly provider: CanonicalProvider; readonly requestId: string | null }
  | { readonly kind: "terminalDetection"; readonly detector: string }
  | { readonly kind: "lifecycle" };
export interface InventoryTransition {
  readonly revision: number;
  readonly target: TargetRef;
  readonly kind: TransitionKind;
  readonly source: TransitionSource;
}
export interface ConversationClaimKey {
  readonly hostId: string;
  readonly provider: CanonicalProvider;
  readonly conversationId: string;
}
export type ConversationOwner =
  | { readonly kind: "native"; readonly target: TargetRef }
  | { readonly kind: "managed"; readonly target: TargetRef }
  | { readonly kind: "provisional"; readonly requestId: string };
export interface ControlLease {
  readonly target: TargetRef;
  readonly deviceId: string;
  readonly leaseId: string;
  readonly expiresAtMs: number;
}
export interface MutationEnvelope<P> {
  readonly requestId: string;
  readonly target?: TargetRef;
  readonly params: P;
}
export type ScopeErrorCode = "INVALID_REQUEST" | "UNAUTHORIZED" | "FORBIDDEN" | "NOT_FOUND"
  | "TARGET_EXPIRED" | "CONTROL_CONFLICT" | "REQUEST_CONFLICT" | "PROVIDER_OWNED"
  | "UNSUPPORTED" | "TIMEOUT" | "INVENTORY_INCOMPLETE" | "PAYLOAD_TOO_LARGE" | "CAPTURE_UNSUPPORTED"
  /** The mutation may have happened and its outcome cannot be determined. */
  | "OPERATION_OUTCOME_UNKNOWN";
export type JsonValue = null | boolean | number | string | readonly JsonValue[] | { readonly [key: string]: JsonValue };
export interface ScopeError<D = JsonValue> {
  readonly code: ScopeErrorCode;
  readonly message: string;
  readonly retryable: boolean;
  readonly details: D;
}
export type ScopeResult<T, D = JsonValue> =
  | { readonly ok: true; readonly data: T; readonly requestId: string }
  | { readonly ok: false; readonly error: ScopeError<D>; readonly requestId: string };
export interface ScopeEvent<T> {
  readonly sequence: number;
  readonly target: TargetRef;
  readonly revision: number;
  readonly type: string;
  readonly data: T;
}
export type EventReplay<T, S> =
  | { readonly kind: "events"; readonly events: readonly ScopeEvent<T>[]; readonly afterSequence: number }
  | { readonly kind: "gap"; readonly snapshot: InventorySnapshot<S>; readonly afterSequence: number };
export const ATTACHMENT_MAX_FILE_BYTES = 10 * 1024 * 1024;
export const ATTACHMENT_MAX_FILES_PER_TURN = 4;
export const ATTACHMENT_MAX_TURN_BYTES = 20 * 1024 * 1024;
export const ATTACHMENT_UNREFERENCED_TTL_MS = 24 * 60 * 60 * 1000;
export type AttachmentMediaType =
  | "image/png"
  | "image/jpeg"
  | "image/webp"
  | "image/gif"
  | "image/heic"
  | "image/heif"
  | "image/avif"
  | "image/tiff"
  | "image/bmp"
  | "text/plain"
  | "application/pdf";
export interface AttachmentReceipt {
  readonly hostId: string;
  readonly attachmentId: string;
  readonly sha256: string;
  readonly sizeBytes: number;
  readonly mediaType: AttachmentMediaType;
}
export interface ChatDraft {
  readonly text: string;
  readonly attachments: readonly AttachmentReceipt[];
}
export interface ConfirmedDraft {
  readonly target: TargetRef;
  readonly browserGeneration: Epoch;
  readonly attachments: readonly AttachmentReceipt[];
  readonly note: string;
}
export type DeliveryStage = "staged" | "accepted" | "providerRead";
export interface DeliveryReceipt {
  readonly requestId: string;
  readonly target: TargetRef;
  readonly stage: DeliveryStage;
}

/** Mirrors the team-machine capability constants in `src-tauri/src/daemon/protocol.rs`. */
export const TEAM_MACHINE_CAPABILITIES = [
  "agentGuardV1",
  "inboxAskV1",
  "sessionTriageV1",
  "scheduledSendV1",
  "inputAckV1",
  "replaySafeV1",
  "schemaGateV1",
  "deviceLogsV1",
  "historySearchV1",
  "commitAttributionV1",
  "accountProfilesV1",
  "resourcePressureV1",
  "worktreeCustodyV1",
  "worktreeLandV1",
  "previewLoopbackV1",
] as const;
export type TeamMachineCapability = (typeof TEAM_MACHINE_CAPABILITIES)[number];

/** Mirrors `SCHEMA_MAJOR` / `SchemaGate` / `SchemaCompatibility` in `remote/machine_protocol.rs`. */
export const SCHEMA_MAJOR = 1;
export interface SchemaGate {
  readonly schemaMajor?: number;
  readonly schemaFingerprint?: string;
}
export type SchemaCompatibility = "exact" | "compatibleSkew" | "incompatible";

/** Machine event type of a mutation the host acknowledged and then could not apply. */
export const MUTATION_FAILED_EVENT = "mutation.failed";
export interface MutationFailedEvent {
  readonly requestId: string;
  readonly kind: string;
  readonly code: string;
  readonly message: string;
  readonly rollbackRevision?: number;
}

export type GitWriteOp = "commit" | "push" | "land";
export type GitWriteStatus = "applied" | "rejected" | "unknown";
export interface GitWriteReceipt {
  readonly requestId: string;
  readonly op: GitWriteOp;
  readonly repoId: string;
  readonly branch: string;
  readonly expectedHead?: string;
  readonly resultingHead?: string;
  readonly remoteRef?: string;
  readonly status: GitWriteStatus;
  readonly recordedAtMs: number;
}

/** Mirrors `CanonicalDeliveryState` in `src-tauri/src/agent_control/outcome.rs`. */
export interface SentReceipt {
  readonly requestId: string;
  readonly sessionId?: string;
  readonly runId?: string;
}
export type CanonicalDeliveryState =
  | { readonly state: "sent"; readonly receipt: SentReceipt }
  | { readonly state: "queued"; readonly reason: string }
  | { readonly state: "failed"; readonly code: string; readonly message: string }
  /** Bytes may have reached the pane: always held, never retried or discarded automatically. */
  | { readonly state: "unknown"; readonly code: string; readonly message: string; readonly held: true };

/** Canonical deep links: `/?panel=decision&session=<ref>` and `/?panel=session&session=<ref>`. */
export type DeepLinkPanel = "decision" | "session";
export const DEEP_LINK_PANELS: readonly DeepLinkPanel[] = ["decision", "session"];
export const DEEP_LINK_PANEL_PARAM = "panel";
export const DEEP_LINK_SESSION_PARAM = "session";

/** Mirrors the agent-control payloads in `src-tauri/src/agent_control/mod.rs`. */
export interface AskPayload {
  readonly requestId: string;
  readonly sessionId: string;
  readonly question: string;
  readonly options?: readonly string[];
  readonly expiresAtMs?: number;
  readonly deliverToSession?: boolean;
  readonly expectedConversationId?: string;
}
export interface InboxAnswerPayload {
  readonly requestId: string;
  readonly askId: string;
  readonly answer: string;
  readonly optionIndex?: number;
}
export interface InboxCancelPayload {
  readonly requestId: string;
  readonly askId: string;
  readonly reason?: string;
}
export type TriageState = "open" | "snoozed" | "done";
export interface TriagePayload {
  readonly requestId: string;
  readonly sessionId: string;
  readonly state: TriageState;
  readonly snoozeUntilMs?: number;
}
export type SendMode = "interrupt" | "afterTurn" | "nextWake" | { readonly atMs: number };
export interface ScheduledSendPayload {
  readonly requestId: string;
  readonly sessionId: string;
  readonly text: string;
  readonly mode: SendMode;
}
export interface ClearUnknownDraftPayload {
  readonly requestId: string;
  readonly sessionId: string;
  readonly draftRequestId: string;
}
export interface HostResourcesPayload {
  readonly requestId: string;
}

/** Mirrors the team-machine payloads in `src-tauri/src/daemon/protocol.rs`. */
export type AgentGuardAction = "allow" | "ask" | "deny";
export interface AgentGuardRule {
  readonly id: string;
  readonly pattern: string;
  readonly action: AgentGuardAction;
  readonly provider?: string;
}
export interface AgentGuardRulesResp {
  readonly requestId: string;
  readonly revision: number;
  readonly rules: readonly AgentGuardRule[];
}
export interface AgentGuardEvent {
  readonly eventId: string;
  readonly sessionId: string;
  readonly action: AgentGuardAction;
  readonly ruleId?: string;
  readonly summary: string;
  readonly decidedAtMs: number;
  readonly degradedPolicyReason?: string;
}
export type CommitOwnerConfidence = "recorded" | "inferred";
export interface CommitOwner {
  readonly sessionId: string;
  readonly agent?: string;
  readonly providerSessionId?: string;
  readonly confidence: CommitOwnerConfidence;
}
export interface CommitOwnerResolveResp {
  readonly requestId: string;
  readonly commitSha: string;
  readonly owner?: CommitOwner;
}
export interface HistorySearchHit {
  readonly provider: string;
  readonly sessionId: string;
  readonly title?: string;
  readonly snippet: string;
  readonly updatedAtMs: number;
}
export interface HistorySearchCrossProviderResp {
  readonly requestId: string;
  readonly hits: readonly HistorySearchHit[];
  readonly nextCursor?: string;
  readonly partial?: boolean;
}
export interface WorkloadWindowResp {
  readonly requestId: string;
  readonly granted: boolean;
  readonly windowId?: string;
  readonly retryAfterMs?: number;
  readonly reason?: string;
}
export interface AccountProfile {
  readonly id: string;
  readonly provider: string;
  readonly label: string;
  readonly emailHint?: string;
}
export interface AccountProfilesListResp {
  readonly requestId: string;
  readonly profiles: readonly AccountProfile[];
  readonly chain?: readonly string[];
}
export interface TerminalInputAckSnapshot {
  readonly sessionId: string;
  readonly ptyIncarnation: string;
  readonly inputEpoch: number;
  readonly acceptedSeq: number;
  readonly committedSeq: number;
}
