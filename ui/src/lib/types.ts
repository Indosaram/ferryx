import type { PaneDirection, PaneNode } from "../state/paneTree";
import type { BrowserScrollPosition } from "./browserHistory";
import type { HostPlatform } from "./platform";

export interface SplitIdentity {
  readonly requestId: string;
  readonly originEpoch: string;
  readonly expiresAtUnixMs: number;
}

export interface PreparedLocalSplit {
  readonly identity: SplitIdentity;
  readonly workspaceId: string;
  readonly worktree: WorktreeIdentity | null;
  readonly cwd: string;
  readonly shell: string | null;
  readonly cols: number;
  readonly rows: number;
}

export type SplitOwnership = "created";

export type SplitUnknownReason = "epochChanged" | "publicationUncertain";

export type SplitOperationResult =
  | { readonly state: "absent"; readonly canCreate: boolean }
  | { readonly state: "pending"; readonly cancelRequested: boolean }
  | {
      readonly state: "created";
      readonly sessionId: string;
      readonly daemonEpoch: string;
      readonly session: import("./tauri").TerminalDescribeResult;
      readonly ownership: SplitOwnership;
    }
  | { readonly state: "cancelled" | "exited" }
  | { readonly state: "failed"; readonly error: StructuredIpcError; readonly noChild: true }
  | { readonly state: "unknown"; readonly reason: SplitUnknownReason };

export type SplitOperationRequest =
  | {
      readonly action: "prepare";
      readonly requestId: string;
      readonly request: import("./tauri").SpawnTerminalRequest;
      readonly remainingMs: number;
    }
  | { readonly action: "status" | "cancel"; readonly identity: SplitIdentity; readonly remainingMs: number };

export type SplitOperationResponse =
  | { readonly action: "prepare"; readonly prepared: PreparedLocalSplit }
  | { readonly action: "status" | "cancel"; readonly operation: SplitOperationResult };

export interface SplitAttachAttempt {
  readonly identity: SplitIdentity;
  readonly frontendSessionId: string;
  readonly generation: number;
  readonly remainingMs: number;
  /** The durable 7-field binding. `cmd_terminal_attach` requires it for a split attempt: without it
   *  the command has no pane identity or binding key and refuses with UNSUPPORTED_CAPABILITY. */
  readonly attachTuple?: PaneAttachTuple;
}

export type SplitDelivery = "notSent" | "ambiguous" | "confirmed";
export interface SplitErrorDetails {
  readonly requestId: string;
  readonly originEpoch: string;
  readonly stage: string;
  readonly delivery: SplitDelivery;
  readonly operationState: string;
  readonly preparedLocalSplit?: PreparedLocalSplit;
}

export type SplitErrorCode =
  | "SPAWN_REQUEST_CONFLICT"
  | "SPAWN_REQUEST_EXPIRED"
  | "SPAWN_EPOCH_CHANGED"
  | "SPAWN_ATTEMPT_TIMEOUT"
  | "SPAWN_CANCELLED"
  | "UNSUPPORTED_CAPABILITY";

export interface LocalSplitSpawnOptions {
  readonly createOnly?: boolean;
  readonly preparedLocalSplit?: PreparedLocalSplit;
  readonly remainingMs?: number;
}

export interface LocalSplitSpawnReceipt {
  readonly identity?: SplitIdentity;
  readonly ownership?: "created";
}

/**
 * Authoritative 7-field attach/presentation tuple connecting visual UI state to PTY backend:
 * (backendSessionId, incarnation, daemonEpoch, frontendSessionId, paneIdentity, bindingKey, attemptGeneration)
 */
export interface PaneAttachTuple {
  readonly backendSessionId: string;
  readonly incarnation?: string | null;
  readonly daemonEpoch: string;
  readonly frontendSessionId: string;
  readonly paneIdentity: string;
  readonly bindingKey: string;
  readonly attemptGeneration: number;
}

export interface PanePresentationReceipt {
  readonly attachTuple: PaneAttachTuple;
  readonly presented: boolean;
  readonly presentationTimeUnixMs?: number;
}
export type WorktreeIdentity = {
  wsId: string;
  slug: string;
};

export type HostConnectivity = "online" | "offline" | "checking" | "ssh";

export type Worktree = {
  /** Explicit owner for SSH roots, whose paths can equal paths on other hosts. */
  workspaceId?: string;
  identity?: WorktreeIdentity | null;
  hostLabel?: string;
  hostPlatform?: HostPlatform | null;
  hostConnectivity?: HostConnectivity | null;
  hostSummary?: string;
  /** Cached paired-host rows whose host stopped answering: still listed, but not actionable. */
  stale?: boolean;
  offline?: boolean;
  disabled?: boolean;
  /** Opening this offline row asks its machine again: nothing announces that an SSH machine is back. */
  opensWhileOffline?: boolean;
  freshness?: WorktreeFreshness;
  path: string;
  head: string;
  branch: string | null;
  bare: boolean;
  detached: boolean;
  locked: string | null;
  prunable: string | null;
};

export type WorktreeFreshness = {
  stale: boolean;
  offline: boolean;
  /** Paired-host generation the rows were last authoritatively listed at; null when unknown. */
  generation: string | null;
  /** Epoch milliseconds when the cached rows were first marked stale. */
  cachedAt: number;
};

/** Scroll fields written by older session formats: a nested position and/or flat scrollX/scrollY. */
export type LegacyScrollFields = {
  scrollPosition?: { x?: unknown; y?: unknown } | null;
  scrollX?: unknown;
  scrollY?: unknown;
};

/**
 * Branch prefixes of managed worktrees: `ferryx` for new worktrees and the legacy `orca`.
 * Mirrors `crates/ferryx-foundation/src/worktree_naming.rs`; a custom per-repo prefix is identified through the
 * backend-provided `identity` instead.
 */
export const MANAGED_BRANCH_PREFIXES: readonly string[] = ["ferryx", "orca"];

/** True when a short branch name's first segment is a managed worktree prefix. */
export function isManagedBranchPrefix(segment: string | undefined): boolean {
  return segment !== undefined && MANAGED_BRANCH_PREFIXES.includes(segment);
}

export function worktreeIdentity(worktree: Worktree): WorktreeIdentity | null {
  if (worktree.identity?.wsId && worktree.identity?.slug) {
    return worktree.identity;
  }
  // An explicit `null` is the host's verdict that this checkout is not a live managed worktree
  // (a retired trash/archive checkout, or a managed-looking branch checked out elsewhere). Only a
  // row that carries no identity at all, like the desktop's own listing, is read from its branch.
  if (worktree.identity === null) return null;
  const branch = worktree.branch?.replace(/^refs\/heads\//, "");
  const parts = branch?.split("/");
  if (!parts || parts.length < 3 || !isManagedBranchPrefix(parts[0])) return null;

  return { wsId: parts[1], slug: parts.slice(2).join("/") };
}

export type DirtyFile = {
  statusCode: string;
  path: string;
};

export type DirtyState = {
  isDirty: boolean;
  files: DirtyFile[];
};

export type BranchDeletionPreview = {
  dirtyState: DirtyState;
  missing: boolean;
  branch: string;
  head: string;
  upstream: string | null;
  merged: boolean;
  ahead: number | null;
  behind: number | null;
};

export type DiskScanStatus = "running" | "completed" | "cancelled" | "failed";

export type WorkspaceDiskProgress = {
  completedWorktrees: number;
  totalWorktrees: number;
  currentPath: string | null;
  scannedBytes: number;
  scannedFiles: number;
  scannedEntries: number;
};

export type WorktreeDiskRow = {
  worktree: Worktree;
  sizeBytes: number | null;
  lastCommitAt: number | null;
  isDirty: boolean | null;
  dirtyFiles: DirtyFile[];
  error: StructuredIpcError | null;
};

export type DiskScanSnapshot = {
  workspaceId: string;
  scanId: string;
  status: DiskScanStatus;
  progress: WorkspaceDiskProgress;
  rows: WorktreeDiskRow[];
  error: StructuredIpcError | null;
};

export type TerminalSignal = "interrupt" | "terminate" | "kill";

export type SessionProcessState = "standby" | "running" | "suspended" | "hibernated";

/** Capability of a host that restores its own panes after an abnormal loss. */
export const PANE_CONTINUITY_CAPABILITY = "paneContinuityV1";

/** The owning daemon's continuity record of one pane. Absent from older hosts. */
export type PaneContinuity = {
  state: "none" | "restoring" | "restored" | "interrupted" | "failed";
  /** The owning daemon restores this pane itself, so a client must not resume it. */
  owned: boolean;
  /** The lost session this one replaces. */
  recoveredFrom?: string | null;
  reason?: string | null;
  /** The workspace whose layouts have to show this running pane, which no layout ever named. */
  awaitsTabIn?: string | null;
  /** With `awaitsTabIn`: no desktop opened the pane, or the one that did had its time, so any may show it. */
  unclaimed?: boolean;
  /** A supervisor started this pane for its own work. */
  background?: boolean;
  /** For a session that exited: a later start of its owner can offer the pane again. */
  mayReturn?: boolean;
};

export type TerminalSessionSummary = {
  sessionId: string;
  incarnation?: string | null;
  worktreePath: string | null;
  daemonEpoch?: string | null;
  /** The paired machine's daemon epoch, which a proxy pane is bound to. Absent for other sessions. */
  targetEpoch?: string | null;
  running?: boolean;
  processState?: SessionProcessState;
  continuity?: PaneContinuity | null;
};

/** A session list; one that says it is partial left sessions out, so an absent row proves nothing. */
export interface TerminalSessionList extends Array<TerminalSessionSummary> {
  completeness?: "complete" | "partial";
}

export type AgentProviderSessionKey = "session_id" | "conversation_id";

export type AgentProviderSession = {
  readonly key: AgentProviderSessionKey;
  readonly id: string;
  readonly transcriptPath?: string;
  readonly launcher?: "mhc";
};

export type TerminalLifecycle = "starting" | "working" | "waiting" | "exited" | "failed" | "running";

export type ReconnectLifecycle = "idle" | "validating" | "spawning" | "binding" | "failed";

export type RemoteConnectionState = "connected" | "reconnecting" | "disconnected" | "expired";
export type SessionRecoveryState =
  | { phase: "recovering"; reason: string }
  | { phase: "blocked"; reason: string }
  | { phase: "exited"; reason: string | null }
  /** The pane's process never started, so nothing exited and there is nothing to recover. */
  | { phase: "startFailed"; reason: string };
export type RemoteFailure = {
  kind: "network" | "transport" | "authentication" | "missing" | "expired" | "protocol" | "busy" | "staleGeneration" | "disconnected";
  message: string;
  /** Who controls the pane, when a paired host refused it with CONTROL_CONFLICT. */
  holder?: string | null;
  /** The host lets the user take the pane over from its holder. */
  takeover?: boolean;
  /** When the holder's user took the pane: 0 when it attached by itself, absent when the owner is too old to say. */
  takenGeneration?: number | null;
};
export type RemoteReplayGap = { requestedAfterCursor: string; availableFromCursor: string };
export type PairedTerminalStatusDescriptor = {
  backendSessionId: string;
  hostId: string;
  target: { machineId: string; daemonEpoch: string; sessionId: string } | import("./scopedContracts").TargetRef;
  incarnation: string;
  daemonEpoch: string;
};
export type PairedRuntimeStatusTarget = { machineId: string; daemonEpoch: string; sessionId: string };
export type TerminalRemoteStatus = {
  sessionId: string;
  daemonEpoch?: string | null;
  incarnation?: string | null;
  target?: { kind: "local" } | { kind: "ssh" | "pairedDaemon"; hostId: string } | import("./scopedContracts").TargetRef | PairedRuntimeStatusTarget | null;
  state: RemoteConnectionState;
  generation: number;
  failure: RemoteFailure | null;
  replayGap: RemoteReplayGap | null;
  descriptor?: RemoteSessionDetails["descriptor"] | PairedTerminalStatusDescriptor | null;
};
export type PairedSessionActorIdentity = {
  backendSessionId: string;
  daemonEpoch: string;
  incarnation: string;
  generation: number | null;
};
export type PairedSessionRetryResult = {
  admitted: boolean;
  ownerUnavailable: boolean;
  staleTuple: boolean;
  blocked: boolean;
  affirmativeExit: boolean;
  /** The owner's own block reason, when it blocked. Older daemons omit it. */
  blockedCode?: string | null;
  actorIdentity: PairedSessionActorIdentity | null;
};
export type PairedRecoveryStatus = {
  backendSessionId: string;
  daemonEpoch: string;
  incarnation: string;
  generation: number | null;
  state: "proxy_attached" | "blocked" | "affirmative_exit" | "owner_unavailable";
  blockedReason: string | null;
  exitCode: number | null;
};
export type RemoteSessionDetails = Omit<TerminalRemoteStatus, "sessionId" | "descriptor"> & {
  descriptor: {
    backendSessionId: string;
    target: import("./scopedContracts").TargetRef;
    config: Record<string, unknown>;
    clientRequestId: string;
    remoteCursor: string;
    cols: number;
    rows: number;
  };
  attempts: number;
  pid: number | null;
};
export type RemoteSessionStatusResponse = {
  type: "remoteSessionDetailsOk";
  details: RemoteSessionDetails | null;
  legacyDirectSsh: boolean;
  /** Set instead of `details` for a pane on its SSH target's own daemon. Older daemons omit it. */
  paired?: PairedSessionStatus | null;
};
/** Connection of a paired proxy; generation 0 means it holds no controller right now. */
export type PairedSessionStatus = Pick<TerminalRemoteStatus, "state" | "generation" | "failure"> & {
  /**
   * Set when the target owns the pane and runs nothing for it: it ended there, so nothing here
   * resumes it. `continuity.mayReturn` then says whether the target's next start can offer it again.
   */
  endedOnTarget?: "ended" | "closed";
  /** Set when the target still lists the pane but could not restore it, with the reason. */
  continuity?: PaneContinuity | null;
  /** Set when the target restored the pane under a new session: the pane moves there. */
  replacement?: {
    sessionId: string;
    daemonEpoch: string;
    incarnation: string;
    continuity?: PaneContinuity | null;
  } | null;
};
export type SshRecoveryStatus = Omit<TerminalRemoteStatus, "state"> & {
  state: RemoteConnectionState | "missing" | "legacyLost";
  /** Why the owner could not restore the pane; only with `expired`. */
  continuity?: PaneContinuity | null;
};

export type TerminalSession = {
  /** Frontend-local stable identity used by pane leaves and terminal renderer ownership. */
  id: string;
  /** Best known process CWD. It may be nested below the worktree root after `cd`. */
  cwd: string;
  /** Stable worktree/repository root. Optional only for v1/test-state compatibility. */
  worktreePath?: string;
  workspaceId: string;
  worktree: WorktreeIdentity | null;
  /** Native PTY identity. This is intentionally distinct from `id`. */
  backendSessionId: string | null;
  /**
   * Last real backend id, kept only so an exited pane can be published for resume.
   * Never a standby id, and not a liveness signal: attach and transport still use `backendSessionId`.
   */
  lastBackendSessionId?: string | null;
  /** Backing-process resource state, independent from agent activity. */
  processState?: SessionProcessState;
  lifecycle: TerminalLifecycle;
  exitCode?: number | null;
  ownerId?: string | null;
  daemonEpoch?: string | null;
  lastOutputSequence?: string | null;
  incarnation?: string | null;
  spawnIntent?: import("./localSplitLifecycle").LocalSplitIntent;
  attachTuple?: PaneAttachTuple;
  /** Agent type detected for this pane, e.g. "claude". Never minted by Ferryx. */
  agentType?: string | null;
  /** Session id the AGENT ITSELF generated. Ferryx never mints this. */
  agentSessionId?: string | null;
  /** Authoritative provider session reference. Never minted by Ferryx. */
  providerSession?: AgentProviderSession | null;
  /** Transient reconnect lifecycle state (idle | validating | spawning | binding | failed). Never persisted. */
  reconnectLifecycle?: ReconnectLifecycle;
  /** Transient structured error when reconnect fails. Never persisted. */
  reconnectError?: StructuredIpcError | null;
  /** Transient reason the backing PTY went away (spawn or attach failure). Never persisted. */
  backendUnavailableReason?: string | null;
  recoveryState?: SessionRecoveryState | null;
  reconnectRequestId?: string | null;
  /** Transient SSH transport state, separate from process lifecycle. Never persisted. */
  remoteConnectionState?: SshRecoveryStatus["state"];
  remoteGeneration?: number | null;
  /** Transient: highest positive remote generation observed on this backend binding. Never persisted. */
  remoteHighWaterGeneration?: number | null;
  /**
   * Transient: generation floor recorded when this binding was refused or disconnected.
   * A later `connected` write must carry a generation strictly above this floor unless it came
   * from a fresh daemon status read made after the refusal/disconnect. Never persisted.
   */
  remoteDisconnectedAfterGeneration?: number | null;
  remoteFailure?: RemoteFailure | null;
  remoteReplayGap?: RemoteReplayGap | null;
  /** Transient: SSH auto recovery stopped after its attempt limit; Reconnect resumes it. Never persisted. */
  remoteAutoRetryPaused?: boolean;
  /** Monotonic recovery attempt key fencing unavailable dispatches (INV-7). */
  recoveryKey?: string | null;
  /** Monotonic recovery attempt token fencing unavailable dispatches (INV-7). */
  recoveryToken?: number | null;
  /** Transient: the worktree setup command this new pane was started with. Never persisted. */
  setupCommand?: string;
  /** Transient: the owning daemon's continuity record of this pane, from its session row. Never persisted. */
  continuity?: PaneContinuity | null;
  /**
   * The owner's session id behind a paired proxy, kept so a pane lost across a restart can be found.
   * `daemonEpoch` is that session's epoch: whoever writes one of the two writes the other.
   */
  ownerSessionId?: string | null;
};

/** A session of a paired owner. Its id means nothing under another session's epoch; null is unknown. */
export type OwnerSessionRef = { sessionId: string; daemonEpoch: string | null };

export type TerminalTab = {
  kind?: "terminal";
  id: string;
  label: string;
  /** Compatibility primary session; every real pane leaf is authoritative in TabPaneLayout. */
  sessionId: string;
  pinned?: boolean;
  /** Set only by an explicit user rename; wins over live terminal/agent titles. */
  customLabel?: string;
};

export type BrowserProfileId = string;

export type LogicalRect = {
  x: number;
  y: number;
  width: number;
  height: number;
};

export type BrowserState = {
  browserId: string;
  webviewLabel: string;
  workspaceId?: string | null;
  worktreePath?: string | null;
  profileId: BrowserProfileId;
  generation: number;
  url: string;
  title?: string | null;
  loading: boolean;
  canGoBack: boolean;
  canGoForward: boolean;
  zoomFactor: number;
  loadError?: string | null;
  /** Machine-readable reason for `loadError`; branch on this, never on the message. */
  loadErrorCode?: BrowserLoadErrorCode | null;
  /** A private tab that had to share the default data store. */
  privateProfileDegraded?: boolean;
  visible: boolean;
  /** "chromium" tabs draw their own toolbar, menus and extension buttons. */
  engine?: BrowserEngine;
  /** The engine loads this page past an untrusted certificate the user accepted. */
  certificateOverridden?: boolean;
  /** Grows with every session the host registers, so a re-created id has a larger value. */
  sessionSequence?: number;
};

/** Load failure codes the host reports; unknown future codes still arrive as strings. */
export type BrowserLoadErrorCode =
  | "dns"
  | "connection-refused"
  | "timeout"
  | "offline"
  | "tls"
  | "ats"
  | "not-found"
  | "network"
  | (string & {});

export type BrowserEngine = "system" | "chromium";

export type BrowserTab = {
  kind: "browser";
  id: string;
  label: string;
  browserId: string;
  url: string;
  title?: string | null;
  loading?: boolean;
  canGoBack?: boolean;
  canGoForward?: boolean;
  engine?: BrowserEngine;
  zoomFactor?: number;
  loadError?: string | null;
  profileId?: string;
  worktreePath?: string;
  worktreeLabel?: string;
  pinned?: boolean;
  scrollPosition?: BrowserScrollPosition;
  scrollX?: number;
  scrollY?: number;
};

export type FileTab = {
  remote?: import("./filePreviewTypes").RemotePreviewOrigin;
  kind: "file";
  id: string;
  label: string;
  customLabel?: string;
  path: string;
  backendSessionId: string;
  line: number | null;
  col: number | null;
  workspaceId: string | null;
  /** Stable preview owner. Survives moving the pane into another tab. */
  previewId: string;
  pinned?: boolean;
};

/** Remote desktop viewer of one paired host (`HostView.host_id`). Holds no PTY session. */
export type RemoteDesktopTab = {
  kind: "remoteDesktop";
  id: string;
  label: string;
  hostId: string;
  /**
   * Always "": the viewer owns no frontend terminal session (the same "no PTY" marker that
   * non-terminal leaves use in `sessionIdsByLeafId`). Typed as the literal so code that narrows
   * away browser/file tabs can still read `sessionId` as a string.
   */
  sessionId: "";
  pinned?: boolean;
};

/** A browser tab that runs on a paired machine; this tab only shows and drives it. */
export type RemoteBrowserTab = {
  kind: "remoteBrowser";
  id: string;
  label: string;
  hostId: string;
  /** The tab's id on its host. */
  browserId: string;
  /** The page title last seen. The label follows it until the user renames the tab. */
  title?: string;
  /** Always "", like `RemoteDesktopTab.sessionId`. */
  sessionId: "";
  pinned?: boolean;
};

/** The mail client (one per window: every account, one daemon-owned store). Holds no PTY session. */
export type MailTab = {
  kind: "mail";
  id: string;
  label: string;
  /** Always "", like `RemoteDesktopTab.sessionId`. */
  sessionId: "";
  pinned?: boolean;
};

export type WorkspaceTab = TerminalTab | BrowserTab | FileTab | RemoteDesktopTab | RemoteBrowserTab | MailTab;

export function isTerminalTab(tab: WorkspaceTab): tab is TerminalTab {
  return (
    tab.kind !== "browser" &&
    tab.kind !== "file" &&
    tab.kind !== "remoteDesktop" &&
    tab.kind !== "remoteBrowser" &&
    tab.kind !== "mail"
  );
}

export type CreateBrowserRequest = {
  browserId?: string | null;
  workspaceId?: string | null;
  worktreePath?: string | null;
  url: string;
  profile?: BrowserProfileId;
  zoomFactor?: number;
  bounds?: LogicalRect;
  visible?: boolean;
};

export type BrowserSessionSummary = {
  browserId: string;
  webviewLabel: string;
  workspaceId?: string | null;
  profileId?: string | null;
  url: string;
  title?: string | null;
  visible: boolean;
  engine?: BrowserEngine;
  zoomFactor?: number;
  /** A tab the UI holds without a session; a controller's lease recreates it. */
  suspended?: boolean;
};

export type BrowserAutomationElement = {
  reference: string;
  role: string;
  name: string;
  tagName: string;
  disabled?: boolean;
  checked?: boolean | null;
};

/** An embedded frame the observe did not enter. */
export type BrowserAutomationFrame = { kind: string; title: string; src: string };

export type BrowserAutomationSnapshot = {
  browserId: string;
  generation: number;
  url: string;
  title: string;
  elements: BrowserAutomationElement[];
  truncated?: boolean;
  frames?: BrowserAutomationFrame[];
  isolated?: boolean;
};

/** `applied` is present only when the request carried a postcondition. */
export type BrowserActOutcome = { dispatched: boolean; applied?: boolean };

export type BrowserAutomationClickAction = {
  type: "click";
  reference: string;
};

export type BrowserAutomationFillAction = {
  type: "fill";
  reference: string;
  value: string;
};

export type BrowserAutomationKeypressAction = {
  type: "keypress";
  key: string;
};

export type BrowserAutomationAction =
  | BrowserAutomationClickAction
  | BrowserAutomationFillAction
  | BrowserAutomationKeypressAction;

export type BrowserAutomationRequest = {
  browserId: string;
  generation: number;
  action: BrowserAutomationAction;
  /** Same shape as a wait condition: text, selector, url or load state (scripts are refused). */
  postcondition?: Record<string, unknown>;
};

export type Pane = {
  id: string;
  tabId: string;
};

export type SplitMode = "none" | "horizontal" | "vertical";

export type NestedSplit = {
  orientation: Exclude<SplitMode, "none">;
  tabId: string;
};

export type TerminalPaneContent = {
  readonly kind: "terminal";
  readonly sessionId: string;
};

export type BrowserPaneState = {
  readonly browserId: string;
  readonly url: string;
  readonly title?: string | null;
  readonly loading?: boolean;
  readonly canGoBack?: boolean;
  readonly canGoForward?: boolean;
  readonly zoomFactor?: number;
  readonly loadError?: string | null;
  readonly profileId?: string;
  readonly worktreePath?: string;
  readonly worktreeLabel?: string;
  readonly scrollPosition?: BrowserScrollPosition;
  readonly scrollX?: number;
  readonly scrollY?: number;
};

export type BrowserPaneContent = {
  readonly kind: "browser";
  readonly browser?: BrowserPaneState;
  readonly browserId?: string;
  readonly url?: string;
  readonly title?: string | null;
  readonly loading?: boolean;
  readonly canGoBack?: boolean;
  readonly canGoForward?: boolean;
  readonly zoomFactor?: number;
  readonly loadError?: string | null;
  readonly profileId?: string;
  readonly worktreePath?: string;
  readonly worktreeLabel?: string;
};

export type DagPaneState = {
  readonly runId?: string | null;
};

export type DagPaneContent = {
  readonly kind: "dag";
  readonly dag?: DagPaneState;
  readonly runId?: string | null;
};

export type FilePaneContent = {
  readonly remote?: import("./filePreviewTypes").RemotePreviewOrigin;
  readonly kind: "file";
  readonly customLabel?: string;
  readonly path: string;
  readonly backendSessionId: string;
  readonly line: number | null;
  readonly col: number | null;
  readonly workspaceId: string | null;
  readonly previewId: string;
};

export type RemoteDesktopPaneContent = {
  readonly kind: "remoteDesktop";
  readonly hostId: string;
};

export type RemoteBrowserPaneContent = {
  readonly kind: "remoteBrowser";
  readonly hostId: string;
  readonly browserId: string;
  /** The last page title, so the pane can name a tab of its own. */
  readonly title?: string;
};

export type MailPaneContent = {
  readonly kind: "mail";
};

export type PaneContent =
  | TerminalPaneContent
  | BrowserPaneContent
  | DagPaneContent
  | FilePaneContent
  | RemoteDesktopPaneContent
  | RemoteBrowserPaneContent
  | MailPaneContent;

export function createMailPaneContent(): MailPaneContent {
  return { kind: "mail" };
}

export function createRemoteDesktopPaneContent(hostId: string): RemoteDesktopPaneContent {
  return { kind: "remoteDesktop", hostId };
}

export function createRemoteBrowserPaneContent(hostId: string, browserId: string, title?: string): RemoteBrowserPaneContent {
  return { kind: "remoteBrowser", hostId, browserId, ...(title !== undefined ? { title } : {}) };
}

export function createFilePaneContent(file: Omit<FilePaneContent, "kind">): FilePaneContent {
  return { kind: "file", ...file };
}

export function createDagPaneContent(dag?: DagPaneState | { runId?: string | null }): DagPaneContent {
  const content: DagPaneContent = {
    kind: "dag",
    dag: dag ? { ...dag } : {},
  };
  Object.defineProperties(content, {
    runId: {
      get() {
        return this.dag?.runId ?? null;
      },
      enumerable: false,
    },
  });
  return content;
}

export function createBrowserPaneContent(browser: BrowserPaneState): BrowserPaneContent {
  const content: BrowserPaneContent = {
    kind: "browser",
    browser: { ...browser },
  };
  Object.defineProperties(content, {
    browserId: { get() { return this.browser.browserId; }, enumerable: false },
    url: { get() { return this.browser.url; }, enumerable: false },
    title: { get() { return this.browser.title; }, enumerable: false },
    loading: { get() { return this.browser.loading; }, enumerable: false },
    canGoBack: { get() { return this.browser.canGoBack; }, enumerable: false },
    canGoForward: { get() { return this.browser.canGoForward; }, enumerable: false },
    zoomFactor: { get() { return this.browser.zoomFactor; }, enumerable: false },
    loadError: { get() { return this.browser.loadError; }, enumerable: false },
    profileId: { get() { return this.browser.profileId; }, enumerable: false },
    worktreePath: { get() { return this.browser.worktreePath; }, enumerable: false },
    worktreeLabel: { get() { return this.browser.worktreeLabel; }, enumerable: false },
  });
  return content;
}

export function createTerminalPaneContent(sessionId: string): TerminalPaneContent {
  return {
    kind: "terminal",
    sessionId,
  };
}

/**
 * The split arrangement inside a single terminal tab. This is intentionally separate
 * from TabGroupLayoutNode: Orca keeps terminal panes inside a tab and split tab groups
 * as two different layout layers.
 */
export type TabPaneLayout = {
  root: PaneNode;
  /** Leaf that receives keyboard focus inside this tab. */
  activeLeafId: string | null;
  /** Leaf temporarily zoomed to fill the tab, or `null` when every pane is visible. */
  expandedLeafId: string | null;
  /** Frontend-local terminal session rendered by each leaf of `root`. */
  sessionIdsByLeafId: Record<string, string>;
  /** Authoritative content map for each leaf of `root`. */
  contentsByLeafId?: Record<string, PaneContent>;
};

export type TabGroup = {
  id: string;
  tabIds: string[];
  activeTabId: string | null;
};

export type TabGroupLayoutNode =
  | { type: "group"; groupId: string }
  | {
      type: "split";
      direction: PaneDirection;
      first: TabGroupLayoutNode;
      second: TabGroupLayoutNode;
      ratio: number;
    };

export type LayoutState = {
  tabs: WorkspaceTab[];
  primaryTabId?: string | null;
  secondaryTabId?: string | null;
  split?: SplitMode;
  nestedSplit?: NestedSplit | null;
  /** Active tab in the currently focused tab group. */
  activeTabId: string | null;
  returnTabIdByTabId?: Record<string, string>;
  /** Terminal-pane tree owned independently by each tab. */
  layoutsByTabId: Record<string, TabPaneLayout>;
  /** Orca-style tab groups. Optional only for backwards-compatible persisted/test state. */
  tabGroups?: Record<string, TabGroup>;
  /** Split tree whose leaves are tab groups, not terminal panes. */
  tabGroupLayout?: TabGroupLayoutNode | null;
  focusedGroupId?: string | null;
};

export type AgentState = "starting" | "working" | "waiting" | "exited" | "failed";

/** How a reported turn ended (daemon `outcome`, set on `idle` frames only). */
export type AgentOutcome = "done" | "error";

/** What a blocked session needs from the user (daemon `kind`, set on `blocked` frames only). */
export type AgentBlockedKind = "permission" | "question" | "auth";

/**
 * Producer marker the daemon adds when `origin` cannot name it: `protocol` is an OSC 7501 report,
 * `launchArgv` a `providerSession` read only from the arguments the agent was started with, which
 * the agent may have left since.
 */
export type AgentStateSource = "protocol" | "launchArgv";

export type ActiveAgent = {
  id: string;
  name: string;
  task: string;
  state: AgentState;
  worktree: WorktreeIdentity | null;
  worktreePath: string;
  sessionId: string;
};

export type TerminalReplayGap = {
  requestedAfterSequence: string;
  availableFromSequence: string;
};

export type AttachTerminalRequest = {
  sessionId: string;
  afterSequence?: string | null;
  splitAttempt?: SplitAttachAttempt | null;
  /** The seven-field pane binding; required by `cmd_terminal_attach` for a backend the native host has not bound yet. */
  attachTuple?: PaneAttachTuple | null;
};

export type AttachTerminalResponse = {
  sessionId: string;
  daemonEpoch?: string | null;
  historyStartSequence?: string | null;
  historyEndSequence?: string | null;
  history: string;
  gap?: TerminalReplayGap | null;
  incarnation?: string | null;
  attachTuple?: PaneAttachTuple | null;
};

export type TerminalLifecyclePayload = {
  sessionId: string;
  state: "started" | "exited" | "failed";
  exitCode: number | null;
  reason: string | null;
  /** Stable lifetime PTY incarnation string separate from owner daemonEpoch (INV-2, INV-5). */
  incarnation?: string | null;
  /** Owner daemon epoch of the process emitting this lifecycle event. */
  daemonEpoch?: string | null;
};

/** Emitted per attached session by the native daemon stream pump, independent of pane mounting. */
export type NativeTerminalTitlePayload = {
  sessionId: string;
  title: string;
};

export type NativeTerminalAgentStatePayload = {
  sessionId: string;
  state: "working" | "blocked" | "idle";
  ruleId: string;
  manifestId: string;
  /** The resolved agent identity on the same report; identity can change while activity does not. */
  agent?: string | null;
  providerSession?: AgentProviderSession | null;
  detail?: string | null;
  isSnapshot?: boolean;
  stateSource?: AgentStateSource | null;
  outcome?: AgentOutcome | null;
  kind?: AgentBlockedKind | null;
  /**
   * `agent` is the program the daemon's process walk proved runs in the pane now. Only such a
   * report may replace an identity the pane already latched (a pane can run claude, then codex).
   */
  authoritativeIdentity?: boolean;
};

export type NativeTerminalBellPayload = {
  sessionId: string;
  count: number;
};

export type NativeTerminalScrollbarPayload = {
  sessionId: string;
  total: number;
  offset: number;
  len: number;
};

export type WorktreeChangedPayload = {
  workspaceId: string;
  /** `null` for a checkout addressed by path (the main checkout or an unmanaged worktree). */
  worktree: WorktreeIdentity | null;
  kind:
    | "created"
    | "deleted"
    | "destructivelyDeleted"
    | "dirtyChanged"
    | "pruned"
    | "updated";
};

export type NotificationSource =
  | "agent-task-complete"
  | "terminal-bell"
  | "system"
  | "agentTaskComplete"
  | "terminalBell"
  | "mailArrival"
  | "mailReminder"
  | "mailSnooze"
  | "remoteMicrophone"
  | "test";
export type NotificationAuthorization = "not-determined" | "denied" | "authorized" | "provisional" | "unknown";
export type NotificationPlatform = "macos" | "windows" | "linux" | "unknown";

export interface NotificationPermissionStatus {
  platform?: NotificationPlatform;
  supported?: boolean;
  authorization: NotificationAuthorization;
  alertsEnabled?: boolean | null;
  soundsEnabled?: boolean | null;
  badgesEnabled?: boolean | null;
  requested?: boolean;
  authoritative?: boolean;
  canOpenSettings?: boolean;
  status?: string;
}

export interface NotificationPermissionRequest {
  granted: boolean;
  status?: NotificationPermissionStatus;
  error?: string | null;
}

export interface MailNotificationTarget {
  accountId: string;
  emailId: string;
}

/**
 * Where an OS notification click should navigate. `sessionId` is the FRONTEND-local
 * session id (the pane/tab identity), never a backend/leaf PTY id. When `mail` is
 * set, clicking opens that email in Mail mode.
 */
export interface NotificationTarget {
  workspaceId: string;
  sessionId: string;
  mail?: MailNotificationTarget;
}

export interface DispatchNotificationArgs {
  source?: NotificationSource | string;
  /** Navigation target stored with the native request and replayed on click. */
  target?: NotificationTarget;
  sound?: "system" | "silent";
  attentionReason?: "waiting" | "done";
  title?: string;
  body?: string;
  notificationId?: string;
  workspaceLabel?: string;
  worktreeLabel?: string;
  terminalTitle?: string;
  agentLabel?: string;
  mailSender?: string;
  mailSubject?: string;
  mailSnippet?: string;
  mailPreview?: "full" | "sender_subject" | "sender_only" | "none";
}

export interface DispatchNotificationResult {
  submitted?: boolean;
  delivered?: boolean;
  reason?: "permission-required" | "blocked-by-system" | "unsupported" | "backend-error" | string;
}

export interface NotificationProbeResult {
  outcome?: "submitted" | "ready" | "permission-required" | "blocked-by-system" | "unsupported" | "failed" | string;
  status?: NotificationPermissionStatus;
  testSubmitted?: boolean;
  success?: boolean;
}

export interface OpenSystemSettingsResult {
  opened: boolean;
  reason?: string | null;
}

export interface PlaySoundResult {
  played: boolean;
  reason?: string | null;
}

export interface NotificationBadgeResult {
  readonly supported: boolean;
  readonly count: number;
  readonly badgeLabel?: string;
}

export type SetBadgeCountResult = NotificationBadgeResult;

export interface PickedAudioFile {
  path: string;
  displayName?: string;
  extension?: string;
  sizeBytes?: number;
}

export type StructuredIpcError = {
  code: string;
  message: string;
  details?: Record<string, unknown>;
};

export interface PersistedWorktree {
  path: string;
  branch: string;
  head: string;
  isMain: boolean;
  isLocked: boolean;
}

/** Version-2 terminal tab payload. All IDs in pane mappings are frontend-local session IDs. */
export interface PersistedTerminalTabState {
  primarySessionId: string;
  paneTree: PaneNode;
  sessionIdsByLeafId: Record<string, string>;
  contentsByLeafId?: Record<string, PersistedPaneContent>;
  activeLeafId: string | null;
  expandedLeafId: string | null;
}

/**
 * Compat: a leaf of the retired Changes pane, still found in sessions saved before it was
 * removed. Restore drops it; nothing writes it.
 */
export type RetiredChangesLeaf = { readonly kind: "changes" };

/** A persisted leaf: any live pane, or a retired kind that restore drops. */
export type PersistedPaneContent = PaneContent | RetiredChangesLeaf;

export interface PersistedBrowserTabState {
  browserId: string;
  url: string;
  title?: string | null;
  loading?: boolean;
  canGoBack?: boolean;
  canGoForward?: boolean;
  zoomFactor?: number;
  profileId?: string;
  worktreePath?: string;
  worktreeLabel?: string;
  scrollPosition?: BrowserScrollPosition;
  scrollX?: number;
  scrollY?: number;
}

/**
 * Version-2 tab record. Legacy v1 fields remain optional so persisted sessions can be
 * migrated in place without unsafe casts or a second DTO hierarchy.
 */
export interface PersistedTab {
  id: string;
  label: string;
  /** Compat: `changes` is the retired Changes tab; restore drops it and nothing writes it. */
  kind?: "terminal" | "browser" | "file" | "changes" | "remoteDesktop" | "remoteBrowser" | "mail";
  remoteDesktop?: {
    hostId: string;
  };
  remoteBrowser?: {
    hostId: string;
    browserId: string;
    title?: string;
  };
  /** Compat: the retired Changes tab's target. Read only to recognise and drop that tab. */
  changes?: {
    workspaceId: string;
    worktreePath: string;
    worktree: WorktreeIdentity | null;
  };
  file?: {
    remote?: import("./filePreviewTypes").RemotePreviewOrigin;
    path: string;
    backendSessionId: string;
    line: number | null;
    col: number | null;
    workspaceId: string | null;
    previewId: string;
  };
  pinned?: boolean;
  terminal?: PersistedTerminalTabState;
  browser?: PersistedBrowserTabState;
  customTitle?: string;

  // v1 compatibility fields
  sessionId?: string;
  worktreePath?: string;
  paneTree?: PaneNode;
  sessionIdsByLeafId?: Record<string, string>;
  contentsByLeafId?: Record<string, PersistedPaneContent>;
  activeLeafId?: string | null;
  expandedLeafId?: string | null;
}

export interface PersistedTabGroup {
  id: string;
  tabIds: string[];
  activeTabId: string | null;
}

export interface PersistedLayout {
  splitMode: string;
  primaryTabId: string | null;
  secondaryTabId: string | null;
  activeTabId: string | null;
  tabs: PersistedTab[];
  tabGroups?: PersistedTabGroup[];
  tabGroupLayout?: TabGroupLayoutNode | null;
  focusedGroupId?: string | null;
  layoutsByTabId?: Record<string, TabPaneLayout>;
}

export interface PersistedTerminalSession {
  attachTuple?: PaneAttachTuple;
  incarnation?: string | null;
  spawnIntent?: import("./localSplitLifecycle").LocalSplitIntent;
  /** v2 stable frontend identity; map key remains authoritative. */
  localSessionId?: string;
  /** v2 native PTY identity. `null` means it must be respawned on restore. */
  backendSessionId?: string | null;
  /** Real backend id retained for publication after the pane exits. Never a standby id. */
  lastBackendSessionId?: string | null;
  /** v1 compatibility field (v1 accidentally stored the local id here). */
  sessionId?: string;
  /** Persisted backing-process resource state. */
  processState?: SessionProcessState;
  worktreePath: string;
  cwd: string;
  lastCommand?: string;
  recentScrollback?: string;
  createdAt: number;
  daemonEpoch?: string | null;
  lastOutputSequence?: string | null;
  /** Agent type detected for this pane, e.g. "claude". Never minted by Ferryx. */
  agentType?: string | null;
  /** Session id the AGENT ITSELF generated. Ferryx never mints this. */
  agentSessionId?: string | null;
  /** Authoritative provider session reference. Never minted by Ferryx. */
  providerSession?: AgentProviderSession | null;
  /** Saved by builds that adopted the supervisor's panes; such a pane is dropped on restore (`isHubPane`). */
  rolePane?: unknown;
  /** The owner's session id behind a paired proxy. */
  ownerSessionId?: string | null;
  /** Why the pane has no terminal: its first start failed with this. */
  startFailure?: string;
  /** Saved only for a pane its owner saw end. */
  continuity?: PaneContinuity | null;
}

export interface PersistedWorkspace {
  workspaceId: string;
  repoRoot: string;
  target?: import("./scopedContracts").RunTarget;
  /** Required by the paired decoder; schema migration/writes belong to A17. */
  remoteWorkspaceId?: string;
  gitRoot?: string | null;
  gitRemote?: string | null;
  gitCommonDir?: string | null;
  gitBranch?: string | null;
  gitHead?: string | null;
  hostLabel?: string;
  worktrees: PersistedWorktree[];
  activeWorktreePath: string | null;
  layout: PersistedLayout;
  worktreeLayouts?: Record<string, PersistedLayout>;
  terminalSessions: Record<string, PersistedTerminalSession>;
  activityBySessionId?: Record<string, import("./activity").TerminalActivity>;
  /** Per worktree key, what the last shared document held; read by `recallPublished`. */
  sharedContent?: unknown;
  /** Per worktree key, what tells unsent layout edits from the document; read by `recallLayoutRecords`. */
  layoutMemory?: unknown;
}

export interface PersistedWorkspaceSession {
  version: number;
  timestamp: number;
  activeWorkspaceId: string;
  workspaces: Record<string, PersistedWorkspace>;
  /** Set by the backend in a window's file when the person closed the window. */
  closedByUser?: boolean;
}

export type CliLauncherStatus = {
  launcherPath: string;
  isInstalled: boolean;
  isSymlink: boolean;
  currentTarget: string | null;
  activeExecutable: string | null;
  isSupported: boolean;
};

export type { RegisteredProject } from "./tauri";

export type PermissionStatus = "granted" | "denied" | "not_determined" | "unsupported" | "unknown";

export interface PermissionItemStatus {
  status: PermissionStatus;
  granted: boolean;
  canRequest: boolean;
  canOpenSettings: boolean;
  description: string;
}

export interface SystemPermissionsStatus {
  platform: string;
  fullDiskAccess: PermissionItemStatus;
  accessibility: PermissionItemStatus;
  screenRecording?: PermissionItemStatus;
  notifications: PermissionItemStatus;
  allGranted: boolean;
  daemonTccSource?: "daemon" | "daemon_unavailable" | "not_applicable" | string;
  daemonBundleName?: string | null;
}

export interface OpenPermissionsSettingsResult {
  opened: boolean;
  target: string;
  reason?: string | null;
}

