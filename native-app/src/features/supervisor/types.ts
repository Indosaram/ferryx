export type Locale = "en" | "ko";

export const SUPERVISOR_CAPABILITY = "supervisorV1" as const;
export const SUPERVISOR_OFFLINE = "OFFLINE" as const;
// CHECK: Exact string literal values for SUPERVISOR_STANDBY and HOST_UNKNOWN are inferred from constant names.
export const SUPERVISOR_STANDBY = "SUPERVISOR_STANDBY" as const;
export const HOST_UNKNOWN = "HOST_UNKNOWN" as const;
export const SETUP_FORBIDDEN = "FORBIDDEN" as const;

export const RUNNING_PREVIEW = 3 as const;
export const SWIPE_PX = 48 as const;
export const SWIPE_AXIS_RATIO = 1.5 as const;
export const TRANSCRIPT_LIMIT = 200 as const;
export const SUPERVISION_EXPIRY_BUFFER_MS = 16 as const;
export const SUBVIEW_ENTER_DURATION_MS = 200 as const;

export const RESYNC_BOUNDARY_REASONS = [
  "subscribe",
  "lag",
  "restart",
] as const;

export type ResyncBoundaryReason = (typeof RESYNC_BOUNDARY_REASONS)[number];

export const IGNORED_INVALIDATION_REASONS = [
  "registration",
  "filesystem",
  "concurrentCommit",
  "ownerUnavailable",
] as const;

export type IgnoredInvalidationReason =
  (typeof IGNORED_INVALIDATION_REASONS)[number];

// ---------------------------------------------------------------------------
// Injected Clock & Timer Abstraction
// ---------------------------------------------------------------------------

export interface TimerHandle {
  readonly id: number;
}

export interface Clock {
  now(): number;
  setTimeout(callback: () => void, delayMs: number): TimerHandle;
  clearTimeout(handle: TimerHandle): void;
}

// ---------------------------------------------------------------------------
// HTTP Transport & Event Stream Abstractions
// ---------------------------------------------------------------------------

export interface SupervisorHttpRequestInit {
  readonly method?: "GET" | "POST" | "PUT" | "DELETE";
  readonly headers?: Readonly<Record<string, string>>;
  readonly body?: string;
  readonly signal?: AbortSignal;
}

export interface SupervisorHttpResponse {
  readonly status: number;
  readonly ok: boolean;
  readonly text: () => Promise<string>;
}

/**
 * Adapter that binds the machine's device token, so callers pass only the path.
 */
export type SupervisorFetch = (
  path: string,
  init?: SupervisorHttpRequestInit,
) => Promise<SupervisorHttpResponse>;

export type SupervisorEventFrame =
  | { readonly type: "supervisorChanged" }
  | { readonly type: "inventoryInvalidated"; readonly reason: string }
  | { readonly type: string; readonly [key: string]: unknown };

export type Unsubscribe = () => void;

export interface SupervisorEventStream {
  /**
   * Subscribes to `/api/v1/events` for a machine connection.
   * Must be invoked before the initial snapshot fetch.
   */
  subscribe(
    machineId: string,
    connectionId: string | null,
    onFrame: (frame: SupervisorEventFrame) => void,
  ): Unsubscribe;
}

// ---------------------------------------------------------------------------
// Server Error & Result Types
// ---------------------------------------------------------------------------

export type DevicePermission = "control" | "view";

export interface StandbyHolder {
  readonly holderMachineId: string;
  readonly holderLabel: string | null;
}

export interface SupervisorError {
  readonly code: string;
  readonly message: string;
  readonly status: number | null;
  readonly standbyHolder?: StandbyHolder | null;
}

export type SupervisorResult<T> =
  | { readonly kind: "ok"; readonly value: T }
  | { readonly kind: "error"; readonly error: SupervisorError };

export type SnapshotFetchResult<TSnapshot> =
  | { readonly kind: "ok"; readonly snapshot: TSnapshot }
  | { readonly kind: "unsupported" }
  | { readonly kind: "error"; readonly error: SupervisorError };

export interface PauseLaneResponse {
  readonly laneKey: string;
  readonly paused: boolean;
  readonly changed: boolean;
}

export interface StartSupervisorResponse {
  readonly started: boolean;
}

export interface AdoptArchivedResponse {
  readonly adopted: number;
}

export interface SetupRunOptions {
  readonly importMemory: unknown;
  readonly projects: unknown;
}

/**
 * Opaque request envelope for `/api/v1/supervisor/request` and `/api/v1/supervisor/memory`.
 * CHECK: Full SupervisorEnvelope schema was not shown in the contract.
 */
export interface SupervisorEnvelope {
  readonly requestId?: string;
  readonly type?: string;
  readonly [key: string]: unknown;
}

export type JsonObject = Readonly<Record<string, unknown>>;

// ---------------------------------------------------------------------------
// Secret Request / Port Types
// ---------------------------------------------------------------------------

/**
 * Opaque sealed secret envelope; cryptography implementation is outside this module.
 */
export interface SealedSecretEnvelope {
  readonly [key: string]: unknown;
}

export interface InboxAnswerRequestPayload {
  readonly body: Readonly<Record<string, unknown>>;
  readonly [key: string]: unknown;
}

export interface SecretPortResult {
  readonly ok: boolean;
  readonly code?: string;
}

export interface SecretSharePort {
  send(request: InboxAnswerRequestPayload): Promise<SecretPortResult>;
}

export interface SecretMeta {
  readonly askId: string;
  readonly requestId: string;
  readonly [key: string]: unknown;
}

// ---------------------------------------------------------------------------
// Domain Models (Snapshots, Decisions, Sessions, Notices, View)
// ---------------------------------------------------------------------------

export interface SupervisorLane {
  readonly laneKey: string;
  readonly paused?: boolean;
  readonly [key: string]: unknown;
}

export interface SessionSummary {
  readonly sessionRef: string;
  readonly title: string;
  readonly bucket: "waiting" | "running" | "finished";
  readonly stateSinceMs?: number | null;
  readonly snoozeUntilMs?: number | null;
  readonly draftRequestId?: string | null;
  readonly [key: string]: unknown;
}

export interface SupervisorSnapshot {
  readonly setupRequired: boolean;
  readonly paused?: boolean;
  readonly lanes: readonly SupervisorLane[];
  readonly sessions: readonly SessionSummary[];
  readonly [key: string]: unknown;
}

export interface DecisionOption {
  readonly index: number;
  readonly label: string;
}

export type DecisionOrigin = "inboxAsk" | "inboxSecret" | (string & {});

export interface SupervisorDecision {
  readonly promptId: string;
  readonly sessionRef: string;
  readonly sessionTitle?: string | null;
  readonly hostLabel?: string | null;
  readonly origin: DecisionOrigin;
  readonly blocking: boolean;
  readonly options?: readonly DecisionOption[];
  readonly [key: string]: unknown;
}

export interface WaitingRow {
  readonly sessionRef: string;
  readonly title: string;
  readonly glyph?: "failed" | "waiting" | string;
  readonly stateSinceMs?: number | null;
  readonly draftRequestId?: string | null;
}

export interface HandlingEntry {
  readonly id: string;
  readonly title: string;
  readonly sessionRef?: string | null;
  readonly createdAtMs?: number;
}

export interface ActionLogEntry {
  readonly id: string;
  readonly summary: string;
  readonly createdAtMs: number;
  readonly basis: string;
  readonly unverified: boolean;
  readonly undoable: boolean;
}

export interface SupervisorView {
  readonly setupRequired: boolean;
  readonly paused: boolean;
  readonly unsupervisedHostsCount: number;
  readonly rulesOnCount: number;
  readonly decisions: readonly SupervisorDecision[];
  readonly waitingRows: readonly WaitingRow[];
  readonly handling: readonly HandlingEntry[];
  readonly log: {
    readonly all: readonly ActionLogEntry[];
  };
  readonly sessions: readonly SessionSummary[];
  readonly hasPrView: boolean;
}

export type PanelState =
  | { readonly kind: "loading" }
  | { readonly kind: "unhosted"; readonly message: string }
  | { readonly kind: "unsupported" }
  | { readonly kind: "reconnecting"; readonly error: string | null }
  | { readonly kind: "ready" };

export type PhoneSupervisorSubview =
  | "home"
  | "sessions"
  | "activity"
  | "conversation"
  | "rules"
  | "agents";

export type SessionsFilterTab = "all" | "waiting" | "running";

export type TriageAction = "done" | "snooze1h" | "snoozeUntil0900";

export interface LeaseNoticeInput {
  readonly key: string;
  readonly text: string;
  readonly tone?: "info" | "warning" | "danger";
}

export interface FeedbackState {
  readonly error: string | null;
  readonly notice: string | null;
}

export interface DecisionShelfItem {
  readonly id: string;
  readonly promptId: string;
  readonly sessionRef: string;
  readonly label: string;
  readonly tone: "danger" | "warning";
  readonly kind: "question" | "approval";
  readonly focused: boolean;
}

export type SupervisorEventKind =
  | "waiting"
  | "handling"
  | "log"
  | "notice";

export interface SupervisorFeedEvent {
  readonly key: string;
  readonly kind: SupervisorEventKind;
  readonly label: string;
  readonly text: string;
  readonly tone: "info" | "warning" | "danger";
  readonly role?: "alert" | "status";
  readonly atMs: number;
  readonly sessionRef?: string;
  readonly entryId?: string;
  readonly undoable?: boolean;
  readonly unverified?: boolean;
  readonly canResume?: boolean;
}

// ---------------------------------------------------------------------------
// Multi-Machine Remote Supervisor Types
// ---------------------------------------------------------------------------

export interface RemoteMachineDescriptor {
  readonly machineId: string;
  readonly connectionId: string | null;
  readonly capabilities: readonly string[] | null;
  readonly fetch: SupervisorFetch;
}

export type MachineConnectionStatus =
  | "loading"
  | "ready"
  | "offline"
  | "error"
  | "unsupported";

export interface MachineSettledState<TSnapshot extends SupervisorSnapshot = SupervisorSnapshot> {
  readonly state: MachineConnectionStatus;
  readonly snapshot: TSnapshot | null;
  readonly error: SupervisorError | null;
  readonly isStale: boolean;
  readonly isResyncing: boolean;
}

export interface RemoteLaneEntry {
  readonly machineId: string;
  readonly lane: SupervisorLane;
}

// ---------------------------------------------------------------------------
// External Dependencies (Sources Not Shown in Contract)
// ---------------------------------------------------------------------------

export interface SupervisorApiExternalDeps<
  TSnapshot extends SupervisorSnapshot = SupervisorSnapshot,
  TSetupStatus = JsonObject,
  TAdoptAll = JsonObject,
> {
  /** Normalizes raw `/api/v1/supervisor` JSON into a typed snapshot. */
  normalizeSnapshot(raw: JsonObject): TSnapshot;
  /** Formats a user-facing error message for a given error code (e.g., HOST_UNKNOWN). */
  userFacingError(input: { readonly code: string }): string;
  /** Detects relay unknown-host errors from status, code, message, or thrown error. */
  isHostUnknownError(input: {
    readonly status?: number | null;
    readonly code?: string | null;
    readonly message?: string | null;
    readonly error?: unknown;
  }): boolean;
  /** Parses `/api/v1/supervisor/setup` GET/POST response body. */
  setupStatusResult(body: unknown): TSetupStatus;
  /** Parses `/api/v1/supervisor/adopt-all` POST response body. */
  parseAdoptAll(body: unknown): TAdoptAll;
  /** Builds the base inbox answer request for secret sharing. */
  inboxAnswerRequest(
    askId: string,
    answer: string,
    requestId: string,
  ): InboxAnswerRequestPayload;
}

export interface SupervisorStoreExternalDeps<
  TSnapshot extends SupervisorSnapshot = SupervisorSnapshot,
> {
  /** Returns the earliest supervision glow expiry epoch ms in a snapshot, or null. */
  nextSupervisionExpiry(snapshot: TSnapshot, nowMs: number): number | null;
}

export interface SupervisorHomeExternalDeps {
  /** Extracts secret metadata from an `inboxSecret` decision, or null if invalid/absent. */
  secretMetaFor(decision: SupervisorDecision): SecretMeta | null;
  /** Computes the count of items needing the user's attention. */
  needsYouCount(view: SupervisorView): number;
  /** Formats an epoch ms timestamp as localized clock time (e.g., "09:45"). */
  clockTime(epochMs: number): string;
  /** Formats the notice text shown after undoing a log entry. */
  undoneNotice(summary: string): string;
  /** Returns the next snooze expiry epoch ms across sessions, or null if none active. */
  nextSnoozeExpiry(
    sessions: readonly SessionSummary[],
    nowMs: number,
  ): number | null;
  /** Reports decision and handling counts to the mood store. */
  setSupervisorDecisions(
    moodId: string,
    decisionCount: number,
    handlingCount: number,
  ): void;
  /**
   * Optional server notification when a user denies a secret request.
   * CHECK: Defect #11 notes that web deniedSecrets was local-only and never notified the server.
   */
  notifySecretDenied?(promptId: string): Promise<void>;
}
