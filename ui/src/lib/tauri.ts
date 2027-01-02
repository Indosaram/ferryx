import { isDesktopShell } from "./clientRuntime";
import type { SidebarModel } from "../components/sidebar/sidebarModel";
import type { DagRunSnapshot } from "./dagTypes";
import type { AgentGuardSettings, DeliveryReceipt, RunTarget } from "./scopedContracts";
import type { PanelEvent, PanelSnapshot, PrLane } from "./supervisorPanel/contract";
import { emptyPanelSnapshot } from "./supervisorPanel/emptySnapshot";
export const DEFAULT_TERMINAL_FONT_STACK = 'MesloLGS NF, "Noto Sans KR", monospace';
import { defaultRemoteClient, getRemoteAuthToken, RemoteClient, type RemotePreferenceTarget } from "./remoteClient";
import { invoke, isTauri as isTauriShell } from "@tauri-apps/api/core";
import { listen, type EventCallback, type UnlistenFn } from "@tauri-apps/api/event";
import { switchDebug } from "./switchDebug";
import { shortcutContext, traceShortcutAction } from "./shortcutDiagnostics";
import { getDurableNativeBinding } from "./nativeTerminalLifecycle";
import { currentWindowLabel } from "./windowIdentity";
import { decodeSharedLayout, toRevision, type SharedLayout, type SharedTab } from "../state/layoutSync";
import { decodeWorkspaceView, type PaneMarkRead, type WorkspaceView } from "./workspaceView";
import {
  EMPTY_ATTENTION_SNAPSHOT,
  type AttentionAction,
  type AttentionSnapshot,
  type LocalAttentionInput,
  type NavigationTarget,
  type NotificationDiagnostics,
  type NotificationSettings as RustNotificationSettings,
  type ObserveAttentionArgs,
} from "./attentionTypes";

/**
 * Listens for an event the backend routes to one window with `emit_to(label)` (session-owner and
 * focused-window events). A plain `listen()` registers with target `Any`, and Tauri delivers every
 * `emit_to` to all `Any` listeners in every webview, so each window would act on the others'
 * events. Scoping the listener to this window's label keeps `emit_to` targeted while a broadcast
 * `emit` still reaches it.
 */
export function listenToThisWindow<T>(event: string, handler: EventCallback<T>): Promise<UnlistenFn> {
  return listen<T>(event, handler, { target: currentWindowLabel() });
}

export type {
  AttachTerminalRequest,
  AttachTerminalResponse,
  CliLauncherStatus,
  DiskScanSnapshot,
  DiskScanStatus,
  NativeTerminalAgentStatePayload,
  NativeTerminalScrollbarPayload,
  NotificationBadgeResult,
  PreparedLocalSplit,
  PairedRecoveryStatus,
  SetBadgeCountResult,
  SplitAttachAttempt,
  SplitOperationRequest,
  SplitOperationResponse,
  TerminalLifecyclePayload,
  TerminalReplayGap,
  TerminalSessionList,
  TerminalSessionSummary,
  TerminalSignal,
  WorkspaceDiskProgress,
  WorktreeChangedPayload,
  WorktreeDiskRow,
};

import type {
  AgentProviderSession,
  AttachTerminalRequest,
  AttachTerminalResponse,
  BranchDeletionPreview,
  CliLauncherStatus,
  DirtyState,
  DiskScanSnapshot,
  DiskScanStatus,
  NativeTerminalAgentStatePayload,
  NativeTerminalBellPayload,
  NativeTerminalScrollbarPayload,
  NativeTerminalTitlePayload,
  NotificationBadgeResult,
  PreparedLocalSplit,
  PairedRecoveryStatus,
  PairedSessionRetryResult,
  PaneContinuity,
  PersistedWorkspaceSession,
  SetBadgeCountResult,
  SplitAttachAttempt,
  SplitOperationRequest,
  SplitOperationResponse,
  StructuredIpcError,
  TerminalLifecyclePayload,
  TerminalReplayGap,
  TerminalSessionList,
  TerminalSessionSummary,
  TerminalSignal,
  WorkspaceDiskProgress,
  Worktree,
  WorktreeChangedPayload,
  WorktreeDiskRow,
  WorktreeIdentity,
} from "./types";

export const DEFAULT_WORKSPACE_ID = "default";

export type RegisteredProject = {
  workspaceId: string;
  repoRoot: string;
  gitRoot?: string | null;
  gitRemote?: string | null;
  gitCommonDir?: string | null;
  gitBranch?: string | null;
  gitHead?: string | null;
  hostLabel?: string;
  /**
   * `remoteHash` of the account sidebar document (SHA-256 of the normalized git remote). Set only
   * on the account-derived list, where it groups one repository across machines even when this
   * desktop does not know the other machine's remote URL. Never persisted.
   */
  gitRemoteHash?: string;
} & (
  | { target?: Exclude<RunTarget, { kind: "pairedDaemon" }>; remoteWorkspaceId?: never }
  | { target: Extract<RunTarget, { kind: "pairedDaemon" }>; remoteWorkspaceId: string }
);

export type LocalBranch = {
  name: string;
  isCurrent: boolean;
};

export type ProjectRefs = {
  branches: LocalBranch[];
  tags: string[];
};

export type GitHubIssuePreview = {
  number: number;
  title: string;
  url: string;
  body: string;
  bodyTruncated: boolean;
  repository: string;
  suggestedSlug: string;
};

export type IssueTrackerProviderKind = "github" | "linear" | "gitlab" | "jira";

export type TrackerIssuePreview = {
  provider: IssueTrackerProviderKind;
  id: string;
  key: string;
  title: string;
  body: string;
  bodyTruncated: boolean;
  url: string;
  state: string;
  labels: string[];
  assignee: string | null;
  suggestedBranchSlug: string;
};

/**
 * Whether the signed-in GitHub CLI account has starred Ferryx.
 * `starred: null` means the question could not be answered (no CLI, no login, network); the star
 * prompt treats that as "not verified" rather than guessing either way.
 */
export type GitHubStarStatus = {
  starred: boolean | null;
  reason?: string;
};

export type TerminalThemeColors = {
  background: string;
  foreground: string;
  cursor: string;
  cursorAccent: string;
  selectionBackground: string;
  selectionForeground?: string;
  black: string;
  red: string;
  green: string;
  yellow: string;
  blue: string;
  magenta: string;
  cyan: string;
  white: string;
  brightBlack: string;
  brightRed: string;
  brightGreen: string;
  brightYellow: string;
  brightBlue: string;
  brightMagenta: string;
  brightCyan: string;
  brightWhite: string;
  extendedAnsi?: string[];
};

export type TerminalPreferences = {
  fontFamily: string;
  fontSize: number;
  macosOptionAsAlt: boolean;
  cursorStyle: string;
  theme: TerminalThemeColors;
  source: "defaults" | "ghostty";
  status: "imported" | "absent" | "malformed";
  sourcePath: string | null;
  defaultShell?: string | null;
  scrollback?: number;
  scrollbackCompression?: boolean;
  persistScrollbackAcrossReboots?: boolean;
};

type WorktreeStatusRequest = {
  workspaceId: string;
  worktree: WorktreeIdentity;
};

type DeleteWorktreeRequest = WorktreeStatusRequest & {
  deleteBranch?: boolean | null;
};

/** Host-built continuation. The client names a mode; it never names argv. */
export type AgentContinueMode = "fork" | "resume";

/** The only continuation startup DTO. Reference-chat aliases this type; it does not redefine it. */
export type AgentContinueStartup = {
  readonly kind: "agentContinue";
  readonly agentType: string;
  readonly providerSession: AgentProviderSession;
  readonly mode: AgentContinueMode;
};

/** An agent pane's launch profile (`agentLaunchProfileV1`); only the local daemon and hub set it. */
export type LaunchProfile = {
  role: "supervisor" | "channel" | "worker" | "job";
  instructionsFile?: string;
  mcpServers?: Array<{ name: string; command: string; args?: string[]; env?: Record<string, string> }>;
  permission?: "supervised" | "auto-accept-edits" | "auto" | "full-access" | "readOnly";
  env?: Record<string, string>;
  vault?: boolean;
};

export type SpawnTerminalRequest = {
  workspaceId: string;
  worktree: WorktreeIdentity | null;
  cwd?: string | null;
  clientRequestId?: string | null;
  shell?: string | null;
  /** Inherit the live CWD of this backend session when `cwd` is not pinned. */
  inheritFromSessionId?: string | null;
  cols?: number | null;
  rows?: number | null;
  startup?: {
    kind: "agentResume";
    agentType: string;
    providerSession: AgentProviderSession;
    profile?: LaunchProfile;
  } | AgentContinueStartup | {
    kind: "pairedDaemon";
    hostId: string;
    remoteWorkspaceId: string;
  } | {
    kind: "agentLaunch";
    command: string;
    args: string[];
    /** The account profile picked for this launch; absent, the agent's default account. */
    accountId?: string | null;
    profile?: LaunchProfile;
  } | {
    kind: "setupCommand";
    command: string;
  } | null;
  createOnly?: boolean | null;
  preparedLocalSplit?: import("./types").PreparedLocalSplit | null;
  remainingMs?: number | null;
};

export type SpawnTerminalResult = {
  sessionId: string;
  daemonEpoch: string;
  session: {
    sessionId: string;
    workspaceId?: string | null;
    worktree?: WorktreeIdentity | null;
    cwd?: string | null;
    cols: number;
    rows: number;
    running: boolean;
    incarnation?: string | null;
  };
};

export type RecoveryAuthorityEvidence = {
  status: "running" | "affirmative_exit" | "owner_unavailable" | "unconfirmed" | string;
  exitCode?: number | null;
  exitReason?: string | null;
  incarnation?: string | null;
  daemonEpoch?: string | null;
  isPairedProxy?: boolean | null;
};

export type TerminalDescribeResult = {
  sessionId: string;
  incarnation?: string | null;
  workspaceId?: string | null;
  worktree?: WorktreeIdentity | null;
  cwd?: string | null;
  cols: number;
  rows: number;
  running: boolean;
  startSequence?: number | null;
  endSequence?: number | null;
  /** Milliseconds since the daemon last read PTY output. Null/absent = unknown. */
  lastOutputAgeMs?: number | null;
  /** Daemon-observed process suspension (kernel stop state). Absent on older daemons. */
  suspended?: boolean;
  readerPaused?: boolean | null;
  kernelStopped?: boolean | null;
  registrySuspended?: boolean | null;
  suspensionSource?: string | null;
  /** Affirmative process exit or recovery authority evidence (INV-2, INV-4). */
  recoveryAuthority?: RecoveryAuthorityEvidence | null;
  daemonEpoch?: string | null;
  /** The paired machine's daemon epoch, which a proxy pane is bound to. Absent for other sessions. */
  targetEpoch?: string | null;
  /** Whether this describes a paired proxy actor whose running=false is connection loss (INV-4). */
  isPairedProxy?: boolean | null;
  /** See `Session.continuity`; absent from older daemons. */
  continuity?: PaneContinuity | null;
  /** Canonical agent running in this session, when the daemon knows one. Absent on older daemons. */
  agentType?: string | null;
  /** Conversation identity the daemon knows for this session. Absent on older daemons. */
  providerSession?: AgentProviderSession | null;
  /** True when the daemon explicitly observed the foreground agent exit back to a plain shell. */
  agentReleased?: boolean | null;
};

function isTauri() {
  return isDesktopShell(isTauriShell());
}

export function isTauriRuntime() {
  return isTauri();
}

export async function isDemoMode(): Promise<boolean> {
  if (!isTauri()) {
    if (typeof window === "undefined") return false;
    const params = new URLSearchParams(window.location.search);
    const raw = params.get("demo")?.trim().toLowerCase();
    return raw === "1" || raw === "true";
  }
  try {
    return await invokeCommand<boolean>("cmd_app_is_demo_mode");
  } catch {
    return false;
  }
}

/** `isListed`: a window repeats what it lists, so the daemon adds no project that was removed. */
export async function registerProject(request: { workspaceId: string; repoPath: string; isListed?: boolean }) {
  return invokeCommand<RegisteredProject>("cmd_project_register", { request });
}

export const BROWSER_SESSION_WORKSPACE_ID = "app.ferryx-browser";

export interface BrowserWorkspaceInfo {
  workspaceId: string;
  cwd: string;
}

/** Ensures Ferryx's dedicated browser-session workspace exists without adding it to Projects. */
export async function ensureBrowserWorkspace(): Promise<BrowserWorkspaceInfo> {
  return invokeCommand<BrowserWorkspaceInfo>("cmd_browser_workspace_ensure");
}

export async function syncDesktopLocalProjects(projects: readonly { workspaceId: string; repoRoot: string }[]): Promise<void> {
  return invokeCommand<void>("cmd_sync_desktop_local_projects", { projects });
}

/** Every workspace in this machine's daemon catalog with its root; an older daemon rejects it. */
export async function listCatalogProjects(): Promise<{ workspaceId: string; repoRoot: string }[]> {
  return invokeCommand<{ workspaceId: string; repoRoot: string }[]>("cmd_project_catalog");
}

/** The `daemon:` id this desktop gives a paired host's workspace; only Rust mints it. */
export async function pairedDesktopWorkspaceId(hostId: string, remoteWorkspaceId: string): Promise<string> {
  return invokeCommand<string>("cmd_paired_desktop_workspace_id", { hostId, remoteWorkspaceId });
}

/** Publishes the desktop sidebar model; resolves with the revision the daemon assigned. */
export async function syncDesktopSidebar(model: SidebarModel): Promise<number> {
  return invokeCommand<number>("cmd_sync_desktop_sidebar", { model });
}

/** Desktop removal only detaches paired references; remote unregister is an explicit typed mutation. */
export async function unregisterProject(request: { workspaceId: string }) {
  if (request.workspaceId.startsWith("daemon:")) return;
  if (!isTauri()) return;
  return invokeCommand<void>("cmd_project_unregister", { request });
}

/**
 * Ends every session this machine's daemon runs for a workspace and keeps its catalog row: an
 * account removal takes the project off every sidebar without unregistering it anywhere.
 */
export async function closeProjectSessions(request: { workspaceId: string }) {
  if (!isTauri()) return;
  return invokeCommand<void>("cmd_project_close_sessions", { request });
}

/** Whether this desktop's daemon can end a removed project's sessions (an older one cannot). */
export async function projectCloseSessionsSupported(): Promise<boolean> {
  if (!isTauri()) return true;
  return invokeCommand<boolean>("cmd_project_close_sessions_supported");
}

export async function revealPath(path: string) {
  return invokeCommand<void>("cmd_path_reveal", { path });
}

export async function getInitialProject() {
  return invokeCommand<RegisteredProject>("cmd_project_initial");
}

/** Host boot wall-clock in ms since UNIX epoch; null when unknown or outside the desktop shell. */
export async function getHostBootTimeMs(): Promise<number | null> {
  if (!isTauri()) return null;
  try {
    const value = await invokeCommand<number | null>("cmd_host_boot_time_ms");
    return typeof value === "number" && Number.isFinite(value) ? value : null;
  } catch {
    return null;
  }
}

export function describeRejection(reason: unknown): string {
  if (reason instanceof Error) return `${reason.name}: ${reason.message}`;
  try {
    return JSON.stringify(reason) ?? String(reason);
  } catch {
    return String(reason);
  }
}

export async function bootTrace(
  stage: string,
  details?: Record<string, unknown>,
) {
  if (!isTauri()) return;
  await invokeCommand("cmd_boot_trace", {
    request: { stage, details: details ?? {} },
  }).catch(() => {});
}

/// Local branches and tags usable as a worktree base ref (no remote branches).
export async function listProjectRefs(workspaceId: string) {
  return invokeCommand<ProjectRefs>("cmd_project_refs", { request: { workspaceId } });
}

/// Reads one GitHub issue through the already authenticated `gh` executable.
/// The result is inert preview data: Ferryx never runs or submits issue text.
export async function previewGitHubIssue(request: {
  workspaceId: string;
  issueRef: string;
}) {
  return invokeCommand<GitHubIssuePreview>("cmd_github_issue_preview", {
    request: { workspaceId: request.workspaceId, issueRef: request.issueRef },
  });
}

/// Reads one issue from any configured issue tracker provider (GitHub, Linear, GitLab, Jira).
/// Credentials are resolved strictly via ferryx-vault or Ferryx's owner-only secret store on the
/// host. The result is inert preview data: Ferryx never executes or submits issue text.
export async function previewTrackerIssue(request: {
  workspaceId: string;
  provider: IssueTrackerProviderKind;
  issueRef: string;
  connectionId?: string | null;
}) {
  const payload: {
    workspaceId: string;
    provider: IssueTrackerProviderKind;
    issueRef: string;
    connectionId?: string;
  } = {
    workspaceId: request.workspaceId,
    provider: request.provider,
    issueRef: request.issueRef,
  };
  if (request.connectionId) {
    payload.connectionId = request.connectionId;
  }
  return invokeCommand<TrackerIssuePreview>("cmd_tracker_issue_preview", {
    request: payload,
  });
}

/// Asks the authenticated GitHub CLI whether this account already starred Ferryx.
/// A `starred: null` answer means "could not tell", never "not starred".
export async function getGitHubStarStatus(): Promise<GitHubStarStatus> {
  return invokeCommand<GitHubStarStatus>("cmd_github_star_status");
}

/// Stars Ferryx on the signed-in GitHub CLI account. Only ever called from an explicit click.
export async function starFerryxRepository(): Promise<void> {
  await invokeCommand<void>("cmd_github_star_repository");
}

export async function getTerminalPreferences(remote?: RemotePreferenceTarget): Promise<TerminalPreferences> {
  if (!isTauri()) {
    if (remote || getRemoteAuthToken()) {
      try {
        const client = remote ? new RemoteClient(remote.baseUrl, remote.token) : defaultRemoteClient;
        return await client.fetchJson<TerminalPreferences>("/api/v1/terminal/preferences");
      } catch {
        // Fallback below
      }
    }
    return {
      fontFamily: DEFAULT_TERMINAL_FONT_STACK,
      fontSize: 13,
      macosOptionAsAlt: false,
      cursorStyle: "block",
      theme: {
        background: "#0a0a0a",
        foreground: "#d4d4d4",
        cursor: "#e5e5e5",
        cursorAccent: "#0a0a0a",
        selectionBackground: "#52525299",
        black: "#171717",
        red: "#f87171",
        green: "#86efac",
        yellow: "#fde68a",
        blue: "#93c5fd",
        magenta: "#d8b4fe",
        cyan: "#67e8f9",
        white: "#e5e5e5",
        brightBlack: "#737373",
        brightRed: "#fca5a5",
        brightGreen: "#bbf7d0",
        brightYellow: "#fef08a",
        brightBlue: "#bfdbfe",
        brightMagenta: "#e9d5ff",
        brightCyan: "#a5f3fc",
        brightWhite: "#fafafa",
        extendedAnsi: [],
      },
      source: "defaults",
      status: "absent",
      sourcePath: null,
      defaultShell: null,
      scrollback: 50_000,
      scrollbackCompression: true,
      persistScrollbackAcrossReboots: true,
    };
  }
  return invokeCommand<TerminalPreferences>("cmd_terminal_preferences");
}

export type TerminalOverrides = {
  fontFamily: string | null;
  fontSize: number | null;
  macosOptionAsAlt: boolean | null;
  shell?: string | null;
  scrollback?: number | null;
  scrollbackCompression?: boolean | null;
  persistScrollbackAcrossReboots?: boolean | null;
};

export type TerminalOverridesRequest = TerminalOverrides;

export async function applyTerminalOverrides(
  overrides: TerminalOverrides,
): Promise<TerminalPreferences | null> {
  if (!isTauri()) return null;
  return invokeCommand<TerminalPreferences>("cmd_terminal_apply_overrides", {
    overrides: {
      ...overrides,
      shell: overrides.shell ?? null,
      scrollback: overrides.scrollback ?? null,
      scrollbackCompression: overrides.scrollbackCompression ?? null,
      persistScrollbackAcrossReboots: overrides.persistScrollbackAcrossReboots ?? null,
    },
  });
}

/** Pushes the resolved app appearance so the native terminal follows it; returns the effective preferences. */
export async function setTerminalAppearance(
  appearance: "light" | "dark",
): Promise<TerminalPreferences | null> {
  if (!isTauri()) return null;
  return invokeCommand<TerminalPreferences>("cmd_terminal_set_appearance", { appearance });
}

export type TerminalThemePaletteOverride = {
  background?: string | null;
  foreground?: string | null;
  cursor?: string | null;
  selectionBackground?: string | null;
};

export async function setTerminalThemePalette(
  palette: TerminalThemePaletteOverride | null,
): Promise<TerminalPreferences | null> {
  if (!isTauri()) return null;
  return invokeCommand<TerminalPreferences>("cmd_terminal_set_theme_palette", { palette });
}

export type EnvironmentThemeEntryWire = {
  id: string;
  name: string;
  appearance: "light" | "dark";
  hasCss: boolean;
  hasBackground: boolean;
  backgroundRevision?: string;
  document: unknown;
};

export type EnvironmentThemesSnapshotWire = {
  themesDir: string;
  defaultThemeId?: string | null;
  defaultAppearance?: "light" | "dark" | "system" | null;
  revision: number;
  themes: EnvironmentThemeEntryWire[];
};

export type ThemeBackgroundDataWire = {
  dataUrl: string;
  mimeType: string;
  revision: string;
};

export async function listEnvironmentThemes(): Promise<EnvironmentThemesSnapshotWire | null> {
  if (!isTauri()) return null;
  return invokeCommand<EnvironmentThemesSnapshotWire>("cmd_theme_list_environment");
}

export async function readEnvironmentThemeBackground(
  themeId: string,
): Promise<ThemeBackgroundDataWire | null> {
  if (!isTauri()) return null;
  return invokeCommand<ThemeBackgroundDataWire>("cmd_theme_read_background", { themeId });
}

export type PlatformAccent = {
  hex: string | null;
  source: string;
};

export async function getPlatformAccent(): Promise<PlatformAccent> {
  if (!isTauri()) return { hex: null, source: "web" };
  return invokeCommand<PlatformAccent>("cmd_platform_get_accent");
}

export async function listWorktrees(workspaceId: string) {
  if (!isTauri()) {
    if (getRemoteAuthToken()) {
      return defaultRemoteClient.listWorktrees(workspaceId);
    }
    return [] as Worktree[];
  }
  return invokeCommand<Worktree[]>("cmd_worktree_list", { workspaceId });
}

/** A worktree Git records for the project that lives outside its folder (e.g. Orca's). */
export type ExternalWorktree = Worktree & { createdByOrca: boolean };

export async function listExternalWorktrees(workspaceId: string) {
  if (!isTauri()) return [] as ExternalWorktree[];
  return invokeCommand<ExternalWorktree[]>("cmd_worktree_list_external", { workspaceId });
}

/** Worktree naming of a local repository, stored backend-side in `worktree-settings.json`. */
export type WorktreeSettings = {
  workspaceId: string;
  branchPrefix: string;
  worktreeDir: string;
  configuredPrefix: string | null;
  /** Typed into the first shell of every new worktree of this repository. */
  setupCommand: string | null;
  /** Whether automatic turn-boundary checkpoints are enabled (`ferryx.worktree.autoTurnCheckpoints`). */
  autoTurnCheckpoints?: boolean;
};

export async function getWorktreeSettings(workspaceId: string) {
  return invokeCommand<WorktreeSettings>("cmd_worktree_settings_get", { workspaceId });
}

/**
 * Stores the branch prefix (`^[a-z0-9][a-z0-9._-]{0,30}$`) and the single-line setup command;
 * `null` clears either. An invalid command fails with `WORKTREE_SETUP_COMMAND_INVALID`.
 */
export async function setWorktreeSettings(request: {
  workspaceId: string;
  branchPrefix: string | null;
  setupCommand: string | null;
  autoTurnCheckpoints?: boolean | null;
}) {
  return invokeCommand<WorktreeSettings>("cmd_worktree_settings_set", { request });
}

/** One GC-safe anchored worktree checkpoint under `refs/ferryx/checkpoints/`. */
export type WorktreeCheckpoint = {
  id: string;
  refName: string;
  commitOid: string;
  treeOid: string;
  parentOid: string | null;
  label: string;
  createdMs: number;
  worktreePath: string;
};

/** Result of restoring a checkpoint, including the pre-restore safety snapshot (`auto-pre-restore:<id>`). */
export type WorktreeCheckpointRestoreResult = WorktreeCheckpoint & {
  safetyCheckpoint: WorktreeCheckpoint;
};

export type WorktreeCheckpointCreateRequest = {
  workspaceId: string;
  worktree: WorktreeIdentity;
  label?: string | null;
};

export type WorktreeCheckpointListRequest = {
  workspaceId: string;
  worktree: WorktreeIdentity;
};

export type WorktreeCheckpointRefRequest = {
  workspaceId: string;
  worktree: WorktreeIdentity;
  refName: string;
};

export async function createWorktreeCheckpoint(
  request: WorktreeCheckpointCreateRequest,
): Promise<WorktreeCheckpoint> {
  return invokeCommand<WorktreeCheckpoint>("cmd_worktree_checkpoint_create", {
    request: {
      workspaceId: request.workspaceId,
      worktree: request.worktree,
      label: request.label ?? null,
    },
  });
}

export async function listWorktreeCheckpoints(
  request: WorktreeCheckpointListRequest,
): Promise<WorktreeCheckpoint[]> {
  if (!isTauri()) return [];
  return invokeCommand<WorktreeCheckpoint[]>("cmd_worktree_checkpoint_list", { request });
}

export async function restoreWorktreeCheckpoint(
  request: WorktreeCheckpointRefRequest,
): Promise<WorktreeCheckpointRestoreResult> {
  return invokeCommand<WorktreeCheckpointRestoreResult>("cmd_worktree_checkpoint_restore", {
    request,
  });
}

export async function deleteWorktreeCheckpoint(
  request: WorktreeCheckpointRefRequest,
): Promise<void> {
  await invokeCommand<void>("cmd_worktree_checkpoint_delete", { request });
}

export type WorkspaceActionCategory = "setup" | "dev" | "test" | "lint" | "custom";

export type WorkspaceAction = {
  readonly id: string;
  readonly label: string;
  readonly description?: string | null;
  readonly command: string;
  readonly args: readonly string[];
  readonly cwdRelative?: string | null;
  readonly confirm: boolean;
  readonly category: WorkspaceActionCategory;
};

export type WorkspaceActionsManifest = {
  readonly version: number;
  readonly actions: readonly WorkspaceAction[];
  readonly sourcePath?: string | null;
  readonly rootPath: string;
  readonly digest?: string | null;
};

/**
 * Reads validated declarative workspace actions from `.ferryx/actions.json` via the backend
 * `cmd_workspace_actions_list` command. Read-only: actions are never executed here.
 */
export async function listWorkspaceActions(
  workspaceId: string,
  worktreePath?: string | null,
): Promise<WorkspaceActionsManifest> {
  if (!isTauri()) {
    return { version: 1, actions: [], rootPath: "", sourcePath: null, digest: null };
  }
  return invokeCommand<WorkspaceActionsManifest>("cmd_workspace_actions_list", {
    workspaceId,
    worktreePath: worktreePath ?? null,
  });
}

export async function createWorktree(request: {
  workspaceId: string;
  worktree: WorktreeIdentity;
  baseRef?: string | null;
}) {
  return invokeCommand<Worktree>("cmd_worktree_create", {
    request: {
      workspaceId: request.workspaceId,
      worktree: request.worktree,
      baseRef: request.baseRef ?? null,
    },
  });
}

export async function getWorktreeStatus(request: WorktreeStatusRequest) {
  return invokeCommand<DirtyState>("cmd_worktree_status", { request });
}

/** `attribution::WhyReport`; the Rust DTO serializes its field names unchanged (snake_case). */
export type AttributionWhy = {
  sha: string;
  committed_at_ms: number;
  files: string[];
  candidates: AttributionCandidate[];
};
export type AttributionCandidate = {
  session_id: string | null;
  token: string | null;
  agent: string | null;
  confidence: number;
  source: "trailer" | "note" | "file_overlap";
  evidence: {
    matched_files: string[];
    delta_ms: number | null;
    session_alive: boolean | null;
    public_model: string | null;
  };
};
/** `tray::TrayStatus`: whether this platform shows a tray, why not, and the attention count. */
export type TrayStatus = { supported: boolean; reason: string | null; count: number };
/** `tray::hotkey::HotkeyRegistrationStatus`. */
export type HotkeyRegistrationStatus =
  | { status: "registered"; accelerator: string }
  | { status: "unbound" }
  | { status: "unavailable"; code: string; message: string }
  | { status: "conflict"; accelerator: string };
/** `ferryx_scope::history::index::IndexStatus`. */
export type AgentHistoryIndexStatus = {
  coverage: { indexedSources: number; evictedSources: number; excludedRoots: string[]; capReached: boolean };
  scanComplete: boolean;
  scanEpoch: number;
};

/** Mirrors `DryRunEstimate` (`ferryx-hub` `sessions/summary.rs`): what a live pass would do and cost. */
export type SummaryDryRunEstimate = {
  eligible: boolean;
  newMessages: number;
  estimatedInputTokens: number;
  estimatedOutputTokens: number;
  modelId: string | null;
  estimatedCostMicrousd: number | null;
  dailyRemainingMicrousd: number;
};

/** Mirrors `SessionDryRunEstimate` (`src-tauri/src/ipc/summary.rs`): one session's estimate. */
export type SummarySessionDryRunEstimate = {
  sessionId: string;
  estimate: SummaryDryRunEstimate;
};

/** Mirrors `SummaryDryRunResult` (`src-tauri/src/ipc/summary.rs`), what `cmd_summary_dry_run_estimate` returns. */
export type SummaryDryRunResult = {
  enabled: boolean;
  dryRunCompleted: boolean;
  /** Upper bound of one day's summary spend for the estimated sessions, never above the cap. */
  estimatedDailyUsd: number;
  dailyCapUsd: number;
  sessionCount: number;
  reason: "no_sessions" | "model_unavailable" | "unknown_pricing" | "disabled" | "ready";
  sessions: SummarySessionDryRunEstimate[];
};

/** Mirrors `SummaryOptInState` (`src-tauri/src/ipc/summary.rs`), what `cmd_summary_set_enabled` returns. */
export type SummaryOptInState = {
  enabled: boolean;
  dryRunCompleted: boolean;
  /** Today's (UTC) summary spend so far. */
  estimatedDailyUsd: number;
  dailyCapUsd: number;
  /** Sessions with a written summary. */
  sessionCount: number;
  reason: "hub_unavailable" | "disabled" | "dry_run_required" | "enabled";
};

/** The rolling summary's dry run: counts and cost without a model call. */
export async function summaryDryRunEstimate(sessionId?: string | null): Promise<SummaryDryRunResult> {
  return invokeCommand<SummaryDryRunResult>("cmd_summary_dry_run_estimate", { sessionId: sessionId ?? null });
}

/** Turns the rolling session summary on or off; it is off until the owner turns it on. */
export async function summarySetEnabled(enabled: boolean): Promise<SummaryOptInState> {
  return invokeCommand<SummaryOptInState>("cmd_summary_set_enabled", { enabled });
}

/**
 * One agent-control team operation on this machine's daemon (`triage`, `inboxAnswer`,
 * `clearUnknownDraft`), with the same camelCase body `POST /api/v1/agent-control/team/{op}`
 * takes. A build without the command rejects, so the caller shows the failure.
 */
export async function agentControlTeam(op: string, body: unknown, supervisorId?: string): Promise<unknown> {
  if (!isTauri()) throw toIpcError(new Error("Agent control is reachable only in the desktop app"));
  return invokeCommand<unknown>("cmd_agent_control_team", { op, body, ...botArg(supervisorId) });
}

/** Why a commit in `repo` is attributed to the sessions it is attributed to. */
export async function getAttributionWhy(request: { repo: string; sha: string }) {
  return invokeCommand<AttributionWhy>("cmd_attribution_why", { repo: request.repo, sha: request.sha });
}

/**
 * Shows the hidden main window once startup painted meaningful content. Resolves `false` when
 * the window was already shown (deadline, tray) or this is a secondary window.
 */
export async function revealWindow() {
  return invokeCommand<boolean>("cmd_window_reveal");
}

export async function getTrayStatus() {
  return invokeCommand<TrayStatus>("cmd_tray_status");
}

/** Registers the global hotkey; `null` unregisters it. */
export async function setGlobalHotkey(accelerator: string | null) {
  return invokeCommand<HotkeyRegistrationStatus>("cmd_global_hotkey_set", { accelerator });
}

export async function getAgentHistoryIndexStatus() {
  return invokeCommand<AgentHistoryIndexStatus>("cmd_agent_history_index_status");
}

export async function rebuildAgentHistoryIndex() {
  return invokeCommand<AgentHistoryIndexStatus>("cmd_agent_history_index_rebuild");
}

export async function previewWorktreeDelete(request: WorktreeStatusRequest) {
  return invokeCommand<BranchDeletionPreview>("cmd_worktree_delete_preview", { request });
}

export async function deleteWorktree(request: DeleteWorktreeRequest) {
  await invokeCommand<void>("cmd_worktree_delete", {
    request: {
      workspaceId: request.workspaceId,
      worktree: request.worktree,
      deleteBranch: request.deleteBranch ?? null,
    },
  });
}

export async function deleteWorktreeDestructive(request: DeleteWorktreeRequest) {
  await invokeCommand<void>("cmd_worktree_delete_destructive", {
    request: {
      workspaceId: request.workspaceId,
      worktree: request.worktree,
      deleteBranch: request.deleteBranch ?? null,
    },
  });
}

export async function startWorktreeDiskScan(request: {
  workspaceId: string;
  refresh?: boolean;
}): Promise<DiskScanSnapshot> {
  return invokeCommand<DiskScanSnapshot>("cmd_worktree_disk_scan_start", {
    workspaceId: request.workspaceId,
    refresh: request.refresh ?? false,
  });
}

export async function cancelWorktreeDiskScan(request: {
  workspaceId: string;
  scanId: string;
}): Promise<boolean> {
  return invokeCommand<boolean>("cmd_worktree_disk_scan_cancel", {
    workspaceId: request.workspaceId,
    scanId: request.scanId,
  });
}

export async function getWorktreeDiskScanResult(workspaceId: string): Promise<DiskScanSnapshot | null> {
  return invokeCommand<DiskScanSnapshot | null>("cmd_worktree_disk_scan_result", {
    workspaceId,
  });
}

/** Names the bot a supervisor command is for; absent, the daemon uses the one it hosts. */
function botArg(supervisorId: string | undefined): { supervisorId?: string } {
  return supervisorId ? { supervisorId } : {};
}

/** The Supervisor panel snapshot; outside the desktop shell there is no hub, so setup is shown. */
export async function getSupervisorPanel(supervisorId?: string): Promise<PanelSnapshot> {
  if (!isTauri()) return emptyPanelSnapshot();
  return invokeCommand<PanelSnapshot>("cmd_supervisor_panel", botArg(supervisorId));
}

/**
 * The pull-request lane (`GET supervisor/prs`). The hub orders it; this only carries it. A build
 * without the command rejects and the panel shows no PR section, rather than an empty one.
 */
export async function getSupervisorPrs(supervisorId?: string): Promise<PrLane> {
  if (!isTauri()) throw toIpcError(new Error("The supervisor is reachable only in the desktop app"));
  return invokeCommand<PrLane>("cmd_supervisor_prs", botArg(supervisorId));
}

/**
 * Open an agent pane (todo 6's `Spawn`). `requestId` makes the daemon deduplicate a retry, so a
 * hand-off is never applied twice.
 */
export async function spawnAgent(request: {
  agent: string;
  cwd: string;
  prompt?: string;
  requestId: string;
  /** Required by the daemon when the pane has no parent session. */
  workspaceId?: string;
  name?: string;
}): Promise<unknown> {
  if (!isTauri()) throw toIpcError(new Error("The supervisor is reachable only in the desktop app"));
  // `cmd_agent_spawn` takes one struct parameter named `args`; Tauri keys it by that name.
  return invokeCommand<unknown>("cmd_agent_spawn", { args: request });
}

/**
 * What a delivery learned (`DeliveryReport` in `src-tauri/src/agent_control/delivery.rs`).
 * `started`: the pane started a turn only this request can have caused. `accepted`: the text
 * was typed but no start attributable to it was seen; never resend it. `notReady`: nothing was
 * typed because the pane was busy, so the same send can be tried again.
 */
export type AgentDeliveryReport =
  | { stage: "started"; requestId: string; sessionId: string; runId: string }
  | { stage: "accepted"; requestId: string; sessionId: string; code: string }
  | { stage: "notReady"; requestId: string; sessionId: string; code: string };

/**
 * Type text into a live agent pane (agent control `Deliver`). `requestId` makes the daemon
 * deduplicate a retry, so the same send is never delivered twice.
 */
export async function deliverToAgent(request: {
  sessionId: string;
  text: string;
  requestId: string;
}): Promise<{ delivery: AgentDeliveryReport }> {
  if (!isTauri()) throw toIpcError(new Error("The supervisor is reachable only in the desktop app"));
  return invokeCommand<{ delivery: AgentDeliveryReport }>("cmd_agent_deliver", request);
}

/**
 * Panel writes. Each names the Tauri command `docs/plans/SUPERVISOR_PANEL_CONTRACT.md` fixes for
 * it; none of them is registered in `src-tauri` on every build, and a missing command rejects
 * (never resolves), so the caller shows the failure instead of a success that did not happen.
 */
export async function converseSupervisor(
  request: { text: string; mentions: string[]; requestId: string },
  supervisorId?: string,
): Promise<unknown> {
  if (!isTauri()) throw toIpcError(new Error("The supervisor is reachable only in the desktop app"));
  return invokeCommand<unknown>("cmd_supervisor_converse", { ...request, ...botArg(supervisorId) });
}

export async function setSupervisorPanelPaused(paused: boolean, supervisorId?: string): Promise<void> {
  if (!isTauri()) throw toIpcError(new Error("The supervisor is reachable only in the desktop app"));
  await invokeCommand<unknown>("cmd_supervisor_pause", { paused, ...botArg(supervisorId) });
}

/** One page of the supervisor's app transcript after `cursor` (a message id; 0 is the start). */
export async function readSupervisorTranscriptPage(cursor: number, supervisorId?: string): Promise<unknown> {
  if (!isTauri()) throw toIpcError(new Error("The supervisor is reachable only in the desktop app"));
  return invokeCommand<unknown>("cmd_supervisor_read", { request: { view: "transcript", cursor }, ...botArg(supervisorId) });
}

/** Saves the exported transcript into the Downloads folder; resolves to the saved path. */
export async function saveSupervisorTranscriptFile(fileName: string, text: string): Promise<string> {
  return invokeCommand<string>("cmd_supervisor_transcript_export", { fileName, text });
}

/**
 * The native mobile companion's export (`share_text_file` in `mobile/src-tauri`): on iPhone/iPad it
 * stages the transcript as a file and opens the system share sheet; on Android it opens the system
 * save dialog and writes the file where the user chose. Resolves true when the user completed a
 * share or save, false when the sheet was dismissed or the dialog cancelled; rejects when the file
 * could not be staged or written.
 */
export async function shareSupervisorTranscriptFile(fileName: string, text: string): Promise<boolean> {
  return invokeCommand<boolean>("share_text_file", { fileName, text });
}

/** What the native iPhone/iPad shell returns from `request_push_permission`. */
export type NativePushRegistration = { token: string; sandbox: boolean };

/**
 * The native iPhone/iPad companion: asks for alert permission and registers with APNs
 * (`request_push_permission` in `mobile/src-tauri`). Resolves to the device token and the APNs
 * environment it belongs to, or null when the platform registers no token. A denied prompt
 * rejects with the reason.
 */
export async function requestNativePushPermission(): Promise<NativePushRegistration | null> {
  return invokeCommand<NativePushRegistration | null>("request_push_permission", {});
}

/** Stops one session straight through agent control, not via the engine. */
export async function stopSupervisedSession(sessionRef: string, supervisorId?: string): Promise<void> {
  if (!isTauri()) throw toIpcError(new Error("The supervisor is reachable only in the desktop app"));
  await invokeCommand<unknown>("cmd_session_stop", supervisorId ? { sessionRef, supervisorId } : { sessionRef });
}

/**
 * Marks one session's current attention episode read on the computer that owns it. A paired
 * computer's session is forwarded there, so the read survives a reload and reaches every client.
 */
export async function acknowledgeSession(sessionRef: string, expectedEpisode?: string | null): Promise<void> {
  if (!isTauri()) return;
  await invokeCommand<void>("cmd_session_acknowledge", {
    sessionRef,
    ...(expectedEpisode != null ? { expectedEpisode } : {}),
  });
}

export async function undoSupervisorAction(actionId: number, supervisorId?: string): Promise<void> {
  if (!isTauri()) throw toIpcError(new Error("The supervisor is reachable only in the desktop app"));
  await invokeCommand<unknown>("cmd_supervisor_action_undo", { id: actionId, ...botArg(supervisorId) });
}

export async function supervisorAnswer(
  request: { sessionRef: string; promptId: string; screenRevision: string } & (
    | { optionIndex: number }
    | { customText: string }
  ),
  supervisorId?: string,
): Promise<Record<string, unknown> | null> {
  if (!isTauri()) throw toIpcError(new Error("The supervisor is reachable only in the desktop app"));
  return invokeCommand<Record<string, unknown> | null>("cmd_supervisor_answer", {
    sessionRef: request.sessionRef,
    promptId: request.promptId,
    screenRevision: request.screenRevision,
    ...("optionIndex" in request ? { optionIndex: request.optionIndex } : { customText: request.customText }),
    ...botArg(supervisorId),
  });
}

export async function startSupervisor(supervisorId?: string): Promise<boolean> {
  if (!isTauri()) throw toIpcError(new Error("The supervisor hub starts only in the desktop app"));
  return invokeCommand<boolean>("cmd_supervisor_start", botArg(supervisorId));
}

/** This machine's daemon settled a restore or retry of one of its own panes. */
export async function onLocalPanesChanged(handler: () => void): Promise<UnlistenFn> {
  if (!isTauri()) return () => undefined;
  return listen("local_panes_changed", () => handler());
}

/** A paired host announced that its panes changed, for example after restoring one. */
export async function onPairedHostPanesChanged(handler: (hostId: string) => void): Promise<UnlistenFn> {
  if (!isTauri()) return () => undefined;
  return listen<{ hostId: string }>("paired_host_panes_changed", (event) => handler(event.payload.hostId));
}

/**
 * A changed layout document. A null `workspaceId` means that any document of that machine may have
 * changed; with a null `hostId` too, those of paired hosts as well, since the stream that carries
 * both may have lost events.
 */
export interface WorkspaceLayoutChange {
  /** The paired host that owns the document; null for this machine's daemon. */
  hostId: string | null;
  /** The owner's id of the workspace. */
  workspaceId: string | null;
  worktreeKey: string | null;
  /** 0 once the document is gone. */
  revision: number | null;
}

function layoutChangeOf(payload: unknown, isPaired: boolean): WorkspaceLayoutChange | null {
  if (typeof payload !== "object" || payload === null) return null;
  const { hostId, workspaceId, worktreeKey, revision: rawRevision } = payload as Record<string, unknown>;
  if (isPaired && typeof hostId !== "string") return null;
  const host = isPaired ? (hostId as string) : null;
  if (workspaceId === null) return { hostId: host, workspaceId: null, worktreeKey: null, revision: null };
  const revision = toRevision(rawRevision);
  if (typeof workspaceId !== "string" || revision === null) return null;
  if (worktreeKey !== null && typeof worktreeKey !== "string") return null;
  return { hostId: host, workspaceId, worktreeKey, revision };
}

/** A layout document of this machine or of a paired host changed, or may have. */
export async function onWorkspaceLayoutChanged(handler: (change: WorkspaceLayoutChange) => void): Promise<UnlistenFn> {
  if (!isTauri()) return () => undefined;
  const relay = (isPaired: boolean) => (event: { payload: unknown }) => {
    const change = layoutChangeOf(event.payload, isPaired);
    if (change) handler(change);
  };
  const stopOwn = await listen<unknown>("workspace_layout_changed", relay(false));
  try {
    const stopPaired = await listen<unknown>("paired_workspace_layout_changed", relay(true));
    return () => {
      stopOwn();
      stopPaired();
    };
  } catch (error) {
    stopOwn();
    throw error;
  }
}

/**
 * `panel.*` owner frames forwarded by the desktop shell as `supervisor_panel_event`.
 *
 * A machine that does not let this one control its agents, or not yet, names a changed session
 * without its entry. That says the panel moved and is no row to show.
 */
export async function onSupervisorPanelEvent(handler: (event: PanelEvent) => void): Promise<UnlistenFn> {
  if (!isTauri()) return () => undefined;
  return listen<PanelEvent | { type: "panel.session"; sessionRef: string; session?: undefined }>("supervisor_panel_event", ({ payload }) => {
    if (payload.type === "panel.session" && !payload.session) {
      handler({ type: "panel.resync", reason: "sessionUnavailable", sessionRef: "sessionRef" in payload ? payload.sessionRef : null });
    } else handler(payload as PanelEvent);
  });
}

export async function onWorktreeDiskScanProgress(
  handler: (payload: DiskScanSnapshot) => void,
): Promise<UnlistenFn> {
  if (!isTauri()) return () => undefined;
  return listen<DiskScanSnapshot>("worktree_disk_scan_progress", (event) => handler(event.payload));
}

function describeNonSerializablePaths(
  value: unknown,
  path: string,
  out: string[],
  depth = 0,
): void {
  if (depth > 6 || out.length >= 12) return;
  if (
    value === null
    || typeof value === "string"
    || typeof value === "number"
    || typeof value === "boolean"
    || typeof value === "undefined"
  ) {
    return;
  }
  if (typeof value !== "object" && typeof value !== "function") return;
  const ctor = (value as { constructor?: { name?: string } }).constructor?.name ?? typeof value;
  try {
    JSON.stringify(value);
  } catch (error) {
    out.push(`${path}: ${ctor} (${(error as Error).message.slice(0, 80)})`);
    return;
  }
  for (const [key, entry] of Object.entries(value as Record<string, unknown>)) {
    if (key.startsWith("__reactFiber") || key.startsWith("__reactProps")) {
      out.push(`${path}.${key}: ${ctor} (react internal)`);
      continue;
    }
    describeNonSerializablePaths(entry, `${path}.${key}`, out, depth + 1);
  }
}

function sanitizeSpawnStartup(startup: SpawnTerminalRequest["startup"]): SpawnTerminalRequest["startup"] {
  if (!startup) return null;
  if (startup.kind === "pairedDaemon") {
    return {
      kind: "pairedDaemon",
      hostId: String(startup.hostId ?? ""),
      remoteWorkspaceId: String(startup.remoteWorkspaceId ?? ""),
    };
  }
  if (startup.kind === "agentLaunch") {
    return {
      kind: "agentLaunch",
      command: String(startup.command ?? ""),
      args: Array.isArray(startup.args) ? startup.args.map(String) : [],
      ...(typeof startup.accountId === "string" && startup.accountId ? { accountId: startup.accountId } : {}),
      ...(startup.profile ? { profile: startup.profile as LaunchProfile } : {}),
    };
  }
  if (startup.kind === "setupCommand") {
    return { kind: "setupCommand", command: String(startup.command ?? "") };
  }
  if (startup.kind === "agentContinue") {
    if (startup.mode !== "fork" && startup.mode !== "resume") return null;
    const providerSession = startup.providerSession as
      | { key?: unknown; id?: unknown; transcriptPath?: unknown; launcher?: "mhc" }
      | null
      | undefined;
    if (!providerSession || typeof providerSession.id !== "string") return null;
    const key = providerSession.key === "conversation_id" ? "conversation_id" : "session_id";
    const transcriptPath = typeof providerSession.transcriptPath === "string" ? providerSession.transcriptPath : undefined;
    return {
      kind: "agentContinue",
      agentType: String(startup.agentType ?? ""),
      mode: startup.mode,
      providerSession: {
        key,
        id: providerSession.id,
        ...(providerSession.launcher !== undefined ? { launcher: providerSession.launcher } : {}),
        ...(transcriptPath !== undefined ? { transcriptPath } : {}),
      },
    };
  }
  if (startup.kind !== "agentResume") return null;
  const providerSession = startup.providerSession as
    | { key?: unknown; id?: unknown; transcriptPath?: unknown; launcher?: "mhc" }
    | null
    | undefined;
  if (!providerSession || typeof providerSession.id !== "string") return null;
  const key = providerSession.key === "conversation_id" ? "conversation_id" : "session_id";
  const transcriptPath = typeof providerSession.transcriptPath === "string" ? providerSession.transcriptPath : undefined;
  return {
    kind: "agentResume",
    agentType: String(startup.agentType ?? ""),
    providerSession: {
      key,
      id: providerSession.id,
      ...(providerSession.launcher !== undefined ? { launcher: providerSession.launcher } : {}),
      ...(transcriptPath !== undefined ? { transcriptPath } : {}),
    },
    ...(startup.profile ? { profile: startup.profile as LaunchProfile } : {}),
  };
}

function sanitizeSpawnRequest(request: SpawnTerminalRequest) {
  const cols = sanitizeSpawnDimension(request.cols);
  const rows = sanitizeSpawnDimension(request.rows);
  return {
    workspaceId: String(request.workspaceId ?? ""),
    worktree: request.worktree
      ? {
          wsId: String(request.worktree.wsId ?? ""),
          slug: String(request.worktree.slug ?? ""),
        }
      : null,
    cwd: typeof request.cwd === "string" ? request.cwd : null,
    clientRequestId:
      typeof request.clientRequestId === "string" ? request.clientRequestId : null,
    shell: typeof request.shell === "string" ? request.shell : null,
    startup: sanitizeSpawnStartup(request.startup),
    inheritFromSessionId:
      typeof request.inheritFromSessionId === "string" ? request.inheritFromSessionId : null,
    ...(cols !== null ? { cols } : {}),
    ...(rows !== null ? { rows } : {}),
  };
}

const MAX_SPAWN_DIMENSION = 1000;

function sanitizeSpawnDimension(value: unknown): number | null {
  return typeof value === "number" && Number.isInteger(value) && value > 0 && value <= MAX_SPAWN_DIMENSION
    ? value
    : null;
}

function reportUnserializableSpawnRequest(request: SpawnTerminalRequest): void {
  try {
    JSON.stringify({ request });
  } catch (error) {
    const paths: string[] = [];
    describeNonSerializablePaths({ request }, "", paths);
    switchDebug("ipc.spawn.requestSerialization.warning", {
      command: "cmd_terminal_spawn",
      reason: (error as Error).message.slice(0, 120),
      paths,
    });
  }
}

export type LocalSplitCreateOptions = {
  createOnly?: boolean;
  preparedLocalSplit?: PreparedLocalSplit | null;
  remainingMs?: number;
};

export async function spawnTerminalDetailed(
  request: SpawnTerminalRequest,
  options?: LocalSplitCreateOptions,
): Promise<SpawnTerminalResult> {
  if (!isTauri()) {
    throw {
      code: "INTERNAL_ERROR",
      message: "Terminal spawning is available only in the Ferryx desktop runtime",
      details: { runtime: "web" },
    } satisfies StructuredIpcError;
  }
  reportUnserializableSpawnRequest(request);
  const payload = { request: {
    ...sanitizeSpawnRequest(request),
    createOnly: options?.createOnly ?? request.createOnly ?? null,
    preparedLocalSplit: options?.preparedLocalSplit ?? request.preparedLocalSplit ?? null,
    remainingMs: options?.remainingMs ?? request.remainingMs ?? null,
  } };
  return invokeCommand<SpawnTerminalResult>("cmd_terminal_spawn", payload);
}
export async function spawnTerminalSplitOperation(
  request: SplitOperationRequest,
): Promise<SplitOperationResponse> {
  return invokeCommand<SplitOperationResponse>("cmd_terminal_spawn_operation", { request });
}

export type SpawnTerminalBatchEntry = {
  index: number;
  sessionId: string | null;
  error: string | null;
};

export async function spawnTerminalsBatch(
  spawns: SpawnTerminalRequest[],
): Promise<SpawnTerminalBatchEntry[]> {
  if (!isTauri()) {
    throw {
      code: "INTERNAL_ERROR",
      message: "Terminal spawning is available only in the Ferryx desktop runtime",
      details: { runtime: "web" },
    } satisfies StructuredIpcError;
  }
  return invokeCommand<SpawnTerminalBatchEntry[]>("cmd_terminal_spawn_batch", {
    request: {
      spawns: spawns.map((request) => sanitizeSpawnRequest(request)),
    },
  });
}

export async function spawnTerminal(request: SpawnTerminalRequest): Promise<string> {
  return (await spawnTerminalDetailed(request)).sessionId;
}

export async function attachTerminal(
  requestOrSessionId: string | AttachTerminalRequest,
  afterSequence?: string | null,
  splitAttempt?: SplitAttachAttempt | null,
): Promise<AttachTerminalResponse> {
  const req: AttachTerminalRequest =
    typeof requestOrSessionId === "string"
      ? { sessionId: requestOrSessionId, afterSequence: afterSequence ?? null }
      : { sessionId: requestOrSessionId.sessionId, afterSequence: requestOrSessionId.afterSequence ?? null, attachTuple: requestOrSessionId.attachTuple ?? null };

  if (!isTauri()) {
    return {
      sessionId: req.sessionId,
      daemonEpoch: null,
      historyStartSequence: null,
      historyEndSequence: null,
      history: "",
      gap: null,
    };
  }
  const payload: Record<string, unknown> = {
    sessionId: req.sessionId,
    afterSequence: req.afterSequence ?? null,
  };
  if (splitAttempt) {
    payload.splitAttempt = splitAttempt;
    if (splitAttempt.attachTuple) payload.attachTuple = splitAttempt.attachTuple;
  } else if (req.attachTuple) {
    payload.attachTuple = req.attachTuple;
  }
  return invokeCommand<AttachTerminalResponse>("cmd_terminal_attach", payload);
}

export async function getTerminalHistorySnapshot(sessionId: string): Promise<string> {
  if (!isTauri()) return "";
  return invokeCommand<string>("cmd_terminal_history_snapshot", { sessionId });
}

export async function describeTerminal(sessionId: string): Promise<TerminalDescribeResult | null> {
  if (!isTauri()) return null;
  return invokeCommand<TerminalDescribeResult>("cmd_terminal_describe", { sessionId });
}

export async function getTerminalCwd(sessionId: string): Promise<string | null> {
  if (!isTauri()) return null;
  const response = await invokeCommand<{ cwd: string }>("cmd_terminal_get_cwd", { sessionId });
  return response.cwd || null;
}

export async function writeTerminal(request: { sessionId: string; data: string }) {
  if (!isTauri()) return;
  await invokeCommand<void>("cmd_terminal_write", request);
}

export async function resizeTerminal(request: { sessionId: string; cols: number; rows: number }) {
  if (!isTauri()) return;
  await invokeCommand<void>("cmd_terminal_resize", request);
}

export async function signalTerminal(request: { sessionId: string; signal: TerminalSignal }) {
  if (!isTauri()) return;
  await invokeCommand<void>("cmd_terminal_signal", request);
}

/** A close the daemon held for an unreachable owner, which that owner then refused. */
export async function onPairedCloseRefused(handler: (reason: string) => void) {
  if (!isTauri()) return () => {};
  return listen<{ reason: string }>("paired-close-refused", (event) => handler(event.payload.reason));
}

/** `removePanes` marks a user close: the daemon removes the session from every layout. */
export async function closeTerminal(sessionId: string, options?: { removePanes?: boolean }) {
  if (!isTauri()) return;
  const attachTuple = getDurableNativeBinding(sessionId);
  if (attachTuple) {
    try {
      await invokeCommand<void>("cmd_native_terminal_close", { sessionId, attachTuple });
    } catch (error) {
      // A lost or never-attached surface has nothing left to release; the PTY still must close.
      if (toIpcError(error).code !== "SESSION_NOT_FOUND") throw error;
    }
  }
  await invokeCommand<void>("cmd_terminal_close", { sessionId, ...options });
}

export async function hibernateTerminal(sessionId: string) {
  if (!isTauri()) return;
  const attachTuple = getDurableNativeBinding(sessionId);
  if (attachTuple) await invokeCommand<void>("cmd_native_terminal_close", { sessionId, attachTuple });
  await invokeCommand<void>("cmd_terminal_hibernate", { sessionId });
}

export async function resumeTerminal(sessionId: string) {
  if (!isTauri()) return;
  await invokeCommand<void>("cmd_terminal_resume", { sessionId });
}

export async function waitForTerminalExit(_sessionId: string, _timeoutMs = 5000) {
  return;
}

let terminalListInFlight: Promise<TerminalSessionSummary[]> | null = null;
let terminalListQueued: Promise<TerminalSessionSummary[]> | null = null;

/**
 * `cmd_terminal_list` describes every daemon session in turn, so one call takes hundreds of
 * milliseconds. Remote status events request it far faster than that; without coalescing the
 * unresolved calls pile up without bound (each pins a WebKit URL scheme task) until the webview
 * exceeds its memory limit and freezes. At most one call runs, and every caller that arrives while
 * it runs shares a single follow-up call that starts after them, so no caller sees a list older
 * than its own request.
 */
export function listTerminalSessions(): Promise<TerminalSessionSummary[]> {
  if (!isTauri()) return Promise.resolve([] as TerminalSessionSummary[]);
  if (!terminalListInFlight) {
    terminalListInFlight = runTerminalList();
    return terminalListInFlight;
  }
  if (!terminalListQueued) {
    terminalListQueued = terminalListInFlight
      .catch(() => undefined)
      .then(() => {
        terminalListQueued = null;
        terminalListInFlight = runTerminalList();
        return terminalListInFlight;
      });
  }
  return terminalListQueued;
}

/**
 * The daemon's sessions, and whether they are all of them. Anything decided from a session that is
 * missing reads this instead of `listTerminalSessions`; a shell without the command rejects.
 */
export async function listTerminalInventory(): Promise<TerminalSessionList> {
  if (!isTauri()) return [];
  const { completeness, sessions } = await invokeCommand<{ completeness: "complete" | "partial"; sessions: TerminalSessionSummary[] }>("cmd_terminal_inventory");
  return Object.assign([...sessions], { completeness });
}

function runTerminalList(): Promise<TerminalSessionSummary[]> {
  const call = invokeCommand<TerminalSessionSummary[]>("cmd_terminal_list");
  const clear = () => {
    if (terminalListInFlight === call) terminalListInFlight = null;
  };
  call.then(clear, clear);
  return call;
}

export async function getTerminalRemoteStatus(sessionId: string): Promise<import("./types").RemoteSessionStatusResponse> {
  return invokeCommand("cmd_terminal_remote_status", { sessionId });
}

/** Asks the local daemon to reopen a failed or interrupted pane that has no process. */
export async function retryPaneRestore(sessionId: string): Promise<void> {
  await invokeCommand<void>("cmd_terminal_retry_pane_restore", { sessionId });
}

export async function retryTerminalRemoteSession(sessionId: string): Promise<
  { type: "retryRemoteSessionOk" } | { type: "remoteSessionError"; failure: import("./types").RemoteFailure }
> {
  return invokeCommand("cmd_terminal_remote_retry", { sessionId });
}

/**
 * Adopts an existing host PTY as a local paired proxy; returns the proxy session id. Never spawns.
 * `workspaceId` is the SSH project the terminal is shown in, which then lists it among its panes.
 */
export async function pairedTerminalReattach(descriptor: {
  hostId: string;
  generation: string;
  target: { machineId: string; daemonEpoch: string; sessionId: string };
}, workspaceId?: string): Promise<string> {
  return invokeCommand<string>("cmd_paired_terminal_reattach", { descriptor, ...(workspaceId ? { workspaceId } : {}) });
}

/**
 * Fetches the older history a paired host held back at attach. Other sessions have nothing held
 * back, so nothing is sent for them.
 */
export async function loadPairedHistory(backendSessionId: string): Promise<void> {
  if (!backendSessionId.startsWith("daemon-session:")) return;
  await invokeCommand<void>("cmd_paired_load_history", { backendSessionId });
}

export async function retryPairedSession(request: {
  backendSessionId: string;
  daemonEpoch: string;
  incarnation: string;
  /** Displaces the device that controls the pane, on the one attach this retry starts. */
  takeover?: boolean;
}): Promise<PairedSessionRetryResult> {
  return invokeCommand<PairedSessionRetryResult>("cmd_retry_paired_session", request);
}

export async function writeTerminalRemote(request: { sessionId: string; generation: number; data: string }): Promise<void> {
  return invokeCommand("cmd_terminal_remote_write", request);
}

export async function resizeTerminalRemote(request: { sessionId: string; generation: number; cols: number; rows: number }): Promise<void> {
  return invokeCommand("cmd_terminal_remote_resize", request);
}

export async function onTerminalRemoteStatus(handler: (status: import("./types").TerminalRemoteStatus) => void): Promise<UnlistenFn> {
  if (!isTauri()) return () => undefined;
  return listenToThisWindow<import("./types").TerminalRemoteStatus>("terminal_remote_status", event => handler(event.payload));
}

export async function onPairedSessionNotSent(handler: (payload: { sessionId: string }) => void): Promise<UnlistenFn> {
  if (!isTauri()) return () => undefined;
  return listenToThisWindow<{ sessionId: string }>("paired_session_not_sent", event => handler(event.payload));
}

/**
 * Tells the backend whether a JS listener consumes this session's output bytes. Only listened
 * sessions get a byte-carrying managed pump; the rest stream exit, status and gap events only.
 */
export async function setTerminalOutputListening(sessionId: string, listening: boolean): Promise<void> {
  if (!isTauri()) return;
  await invokeCommand<void>("cmd_terminal_output_listen", { sessionId, listening });
}

export async function onTerminalLifecycle(handler: (payload: TerminalLifecyclePayload) => void): Promise<UnlistenFn> {
  if (!isTauri()) return () => undefined;
  return listen<TerminalLifecyclePayload>("terminal_lifecycle", (event) => handler(event.payload));
}

export async function onPairedRecoveryStatus(handler: (status: PairedRecoveryStatus) => void): Promise<UnlistenFn> {
  if (!isTauri()) return () => undefined;
  return listen<PairedRecoveryStatus>("paired_session_recovery_status", (event) => handler(event.payload));
}

/**
 * Native title and bell events are emitted from the daemon stream pump task, one per attached
 * session, so they arrive for background tabs whose panes are unmounted. Subscribe once at the
 * store rather than per pane: `TerminalSplitView` only mounts the active tab's panes, and a
 * per-pane listener would therefore observe only the foreground session.
 */
export async function onNativeTerminalTitle(
  handler: (payload: NativeTerminalTitlePayload) => void,
): Promise<UnlistenFn> {
  if (!isTauri()) return () => undefined;
  return listenToThisWindow<NativeTerminalTitlePayload>("native_terminal_title", (event) => handler(event.payload));
}

export async function onNativeTerminalBell(
  handler: (payload: NativeTerminalBellPayload) => void,
): Promise<UnlistenFn> {
  if (!isTauri()) return () => undefined;
  return listenToThisWindow<NativeTerminalBellPayload>("native_terminal_bell", (event) => handler(event.payload));
}

export async function onNativeTerminalAgentState(
  handler: (payload: NativeTerminalAgentStatePayload) => void,
): Promise<UnlistenFn> {
  if (!isTauri()) return () => undefined;
  return listenToThisWindow<NativeTerminalAgentStatePayload>("native_terminal_agent_state", (event) => handler(event.payload));
}

export interface NativeTerminalInputReceiptPayload {
  readonly sessionId: string;
  readonly presented: boolean;
  readonly cursorCol: number;
  readonly cursorRow: number;
  readonly cellWidthPx: number;
  readonly cellHeightPx: number;
  readonly effectiveScaleFactor?: number | null;
}

/**
 * Input receipts arrive out of band so a keystroke never waits for the main-thread rendezvous.
 * They carry only the IME candidate-window anchor.
 */
export async function onNativeTerminalInputReceipt(
  handler: (payload: NativeTerminalInputReceiptPayload) => void,
): Promise<UnlistenFn> {
  if (!isTauri()) return () => undefined;
  return listenToThisWindow<NativeTerminalInputReceiptPayload>("native_terminal_input_receipt", (event) =>
    handler(event.payload),
  );
}

export async function onNativeTerminalScrollbar(
  handler: (payload: NativeTerminalScrollbarPayload) => void,
): Promise<UnlistenFn> {
  if (!isTauri()) return () => undefined;
  return listenToThisWindow<NativeTerminalScrollbarPayload>("native_terminal_scrollbar", (event) => handler(event.payload));
}

/** Older history landed above the rows a terminal held, so row offsets read before it are stale. */
export async function onNativeTerminalHistoryRebuilt(
  handler: (payload: { sessionId: string }) => void,
): Promise<UnlistenFn> {
  if (!isTauri()) return () => undefined;
  return listenToThisWindow<{ sessionId: string }>("native_terminal_history_rebuilt", (event) => handler(event.payload));
}

export async function setNativeTerminalScrollbarOverlay(
  sessionId: string,
  visible: boolean,
): Promise<void> {
  if (!isTauri()) return;
  return invokeCommand<void>("cmd_native_terminal_set_scrollbar_overlay", {
    sessionId,
    visible,
  });
}

export async function setNativeTerminalAttentionFrame(
  sessionId: string,
  attention: boolean,
): Promise<void> {
  if (!isTauri()) return;
  return invokeCommand<void>("cmd_native_terminal_set_attention_frame", {
    sessionId,
    attention,
  });
}

/**
 * Last ownership state reported to the host. Every pane observes the same
 * document-wide overlay, so the window has exactly one owner at a time and a
 * repeat report is a no-op rather than another IPC round trip.
 */
let domOverlayInputOwner: boolean | null = null;

/**
 * Declares whether a DOM overlay (dialog or search surface) currently owns input
 * over the terminal area. macOS keeps native terminal surfaces attached under
 * such overlays, so the host's AppKit wheel monitor would otherwise claim every
 * scroll event for the terminal behind the overlay, leaving that overlay
 * scrollable only by dragging its scrollbar.
 */
export async function setNativeTerminalDomOverlayInput(active: boolean): Promise<void> {
  if (domOverlayInputOwner === active) return;
  domOverlayInputOwner = active;
  if (!isTauri()) return;
  try {
    await invokeCommand<void>("cmd_native_terminal_set_dom_overlay_input", { active });
  } catch (error) {
    // The host never recorded this state; let the next transition retry it.
    domOverlayInputOwner = null;
    throw error;
  }
}

export type NativeTerminalScrollBehavior =
  | { type: "top" }
  | { type: "bottom" }
  | { type: "delta"; rows: number }
  | { type: "row"; offset: number };

export async function scrollNativeTerminal(
  sessionId: string,
  behavior: NativeTerminalScrollBehavior,
  options?: {
    wheel?: unknown;
    generation?: number | null;
  },
): Promise<void> {
  if (!isTauri()) return;
  return invokeCommand<void>("cmd_native_terminal_scroll", {
    sessionId,
    behavior,
    ...(options?.wheel !== undefined ? { wheel: options.wheel } : {}),
    ...(options?.generation != null ? { generation: options.generation } : {}),
  });
}

export async function scrollNativeTerminalViewport(
  sessionId: string,
  row: number,
): Promise<void> {
  return scrollNativeTerminal(sessionId, { type: "row", offset: row });
}

export async function onNativeTerminalFocus(
  handler: (sessionId: string) => void,
): Promise<UnlistenFn> {
  if (!isTauri()) return () => undefined;
  return listenToThisWindow<string>("native_terminal_focus", (event) => handler(event.payload));
}

/**
 * AppKit can consume Cmd+V before Korean IME/WebKit emits either `keydown` or `paste`.
 * The native key monitor forwards that physical shortcut here.
 */
// TEMPORARY-DIAGNOSTIC: shared menu/monitor path, no payload/text logging.
let nativeShortcutRegistration = 0;
async function listenShortcut<T>(action: string, handler: (payload: T) => void): Promise<UnlistenFn> {
  const registration = ++nativeShortcutRegistration;
  switchDebug("shortcut.native.register.start", { action, registration });
  try {
    const dispose = await listenToThisWindow<T>(action, (event) => {
      const details = { action, registration, ...shortcutContext() };
      switchDebug("shortcut.native.receipt", details);
      return traceShortcutAction(action, () => handler(event.payload), { registration, source: "native-event" });
    });
    switchDebug("shortcut.native.register.ready", { action, registration });
    return () => {
      dispose();
      switchDebug("shortcut.native.unregister", { action, registration });
    };
  } catch (error) {
    switchDebug("shortcut.native.register.error", { action, registration, errorType: error instanceof Error ? error.name : typeof error });
    throw error;
  }
}

export async function onNativeTerminalPaste(handler: () => void): Promise<UnlistenFn> {
  if (!isTauri()) return () => undefined;
  return listenShortcut<void>("native_terminal_paste", () => handler());
}

/**
 * AppKit consumes Cmd+C via the native Edit menu before WebKit emits `keydown`.
 * The native key monitor forwards that physical shortcut here so the terminal pane
 * can copy any active selection or interrupt (clear the input line) when empty.
 */
export async function onNativeTerminalCopyOrInterrupt(handler: () => void): Promise<UnlistenFn> {
  if (!isTauri()) return () => undefined;
  return listenShortcut<void>("native_terminal_copy_or_interrupt", () => handler());
}

export async function onNewTerminalTabMenu(handler: () => void): Promise<UnlistenFn> {
  if (!isTauri()) return () => undefined;
  return listenShortcut<void>("menu_new_terminal_tab", () => handler());
}

export async function onNewWindowMenu(handler: () => void): Promise<UnlistenFn> {
  if (!isTauri()) return () => undefined;
  return listenShortcut<void>("menu_new_window", () => handler());
}

export async function onCloseTabMenu(handler: () => void): Promise<UnlistenFn> {
  if (!isTauri()) return () => undefined;
  return listenShortcut<void>("menu_close_tab", () => handler());
}

/**
 * The macOS Window menu owns Cmd+1..9, so AppKit consumes those events before the
 * webview receives a keydown. The native key monitor forwards the pressed digit
 * here instead.
 */
export async function onSelectWorktreeMenu(handler: (digit: number) => void): Promise<UnlistenFn> {
  if (!isTauri()) return () => undefined;
  return listenShortcut<number>("menu_select_worktree", handler);
}

export async function onSelectTabMenu(handler: (digit: number) => void): Promise<UnlistenFn> {
  if (!isTauri()) return () => undefined;
  return listenShortcut<number>("menu_select_tab", handler);
}

export async function onNextTabMenu(handler: () => void): Promise<UnlistenFn> {
  if (!isTauri()) return () => undefined;
  return listenShortcut<void>("menu_next_tab", () => handler());
}

export async function onPrevTabMenu(handler: () => void): Promise<UnlistenFn> {
  if (!isTauri()) return () => undefined;
  return listenShortcut<void>("menu_prev_tab", () => handler());
}

/** Cmd+Shift+] from the macOS monitor: step to the next tab directly. Ctrl+Tab stays
 * `menu_next_tab`, which Browser mode answers with the tab switcher. */
export async function onCycleNextTabMenu(handler: () => void): Promise<UnlistenFn> {
  if (!isTauri()) return () => undefined;
  return listenShortcut<void>("menu_cycle_next_tab", () => handler());
}

/** Cmd+Shift+[ from the macOS monitor: step to the previous tab directly. */
export async function onCyclePrevTabMenu(handler: () => void): Promise<UnlistenFn> {
  if (!isTauri()) return () => undefined;
  return listenShortcut<void>("menu_cycle_prev_tab", () => handler());
}

export async function onSplitRightMenu(handler: () => void): Promise<UnlistenFn> {
  if (!isTauri()) return () => undefined;
  return listenShortcut<void>("menu_split_right", () => handler());
}

export async function onSplitDownMenu(handler: () => void): Promise<UnlistenFn> {
  if (!isTauri()) return () => undefined;
  return listenShortcut<void>("menu_split_down", () => handler());
}

export async function onCommandPaletteMenu(handler: () => void): Promise<UnlistenFn> {
  if (!isTauri()) return () => undefined;
  return listenShortcut<void>("menu_command_palette", () => handler());
}

export async function onToggleSidebarMenu(handler: () => void): Promise<UnlistenFn> {
  if (!isTauri()) return () => undefined;
  return listenShortcut<void>("menu_toggle_sidebar", () => handler());
}

export async function onOpenSettingsMenu(handler: () => void): Promise<UnlistenFn> {
  if (!isTauri()) return () => undefined;
  return listenShortcut<void>("menu_open_settings", () => handler());
}

export async function onSelectActivityModeMenu(handler: (modeIndex: number) => void): Promise<UnlistenFn> {
  if (!isTauri()) return () => undefined;
  return listenShortcut<number>("menu_select_activity_mode", handler);
}

export async function onWorktreeChanged(handler: (payload: WorktreeChangedPayload) => void): Promise<UnlistenFn> {
  if (!isTauri()) return () => undefined;
  return listen<WorktreeChangedPayload>("worktree_changed", (event) => handler(event.payload));
}

export async function onSessionCorrupted(handler: (backupPath: string) => void): Promise<UnlistenFn> {
  if (!isTauri()) return () => undefined;
  // emit_to(window.label()) is addressed to ONE window, but plain listen() is a target-Any
  // listener: every open window would show a toast naming another window backup path.
  return listenToThisWindow<string>("session_corrupted", (event) => handler(event.payload));
}

export function toIpcError(error: unknown): StructuredIpcError {
  if (isStructuredIpcError(error)) {
    return { code: error.code, message: error.message, details: error.details ?? {} };
  }
  return {
    code: "UNKNOWN",
    message: error instanceof Error ? error.message : "Unknown IPC error",
    details: {},
  };
}

/** The session that replaced the one a not-found answer names, if the owner recorded one. */
export function replacementSessionId(error: unknown): string | null {
  const id = toIpcError(error).details?.replacementSessionId;
  return typeof id === "string" && id ? id : null;
}

export function isStructuredIpcError(error: unknown): error is StructuredIpcError {
  if (!error || typeof error !== "object") return false;
  const candidate = error as Partial<StructuredIpcError>;
  return (
    typeof candidate.code === "string" &&
    typeof candidate.message === "string" &&
    (candidate.details === undefined ||
      (typeof candidate.details === "object" && candidate.details !== null && !Array.isArray(candidate.details)))
  );
}

function safeStringify(value: unknown): string {
  let raw: string;
  try {
    if (typeof value === "string") {
      raw = value;
    } else if (value instanceof Error) {
      // Never the stack: it carries file paths and is not a stable diagnostic.
      raw = value.message || String(value);
    } else {
      raw = JSON.stringify(value, (key, entry) => (key === "stack" ? undefined : entry)) ?? String(value);
    }
  } catch {
    raw = String(value);
  }
  return raw.length > 500 ? `${raw.slice(0, 500)}...` : raw;
}

async function invokeCommand<T>(command: string, args?: Record<string, unknown>): Promise<T> {
  try {
    return await invoke<T>(command, args);
  } catch (error) {
    const ipcError = toIpcError(error);
    ipcError.details = {
      ...ipcError.details,
      command,
      raw: safeStringify(error),
    };
    throw ipcError;
  }
}


export type AgentDetection = {
  name: string;
  available: boolean;
  path?: string;
};

export async function detectAgents(names: string[]): Promise<AgentDetection[]> {
  if (!isTauri()) return names.map((name) => ({ name, available: false }));
  return invokeCommand<AgentDetection[]>("cmd_agents_detect", { names });
}

export async function discoverAgentProviderSession(sessionId: string, agentType: string): Promise<string | null> {
  if (!isTauri()) return null;
  return invokeCommand<string | null>("cmd_agent_session_discover", {
    sessionId,
    agentType,
  });
}

export async function resetAgentState(sessionId: string): Promise<void> {
  if (!isTauri()) return;
  await invokeCommand<void>("cmd_agent_state_reset", {
    sessionId,
  });
}

/**
 * Tells the daemon the user has looked at this session, so it drops the program's done/error
 * outcome (daemon request `acknowledgeAgentOutcome`). `sessionId` is the backend PTY id.
 */
export async function acknowledgeAgentOutcome(sessionId: string, expectedEpisode?: string | null): Promise<void> {
  if (!isTauri()) return;
  await invokeCommand<void>("cmd_agent_acknowledge_outcome", {
    sessionId,
    ...(expectedEpisode !== undefined ? { expectedEpisode } : {}),
  });
}

export type AgentPromptKind = "choice" | "approval" | "freeText";

/** The prompt an agent pane is asking now, read from its screen at `screenRevision`. */
export interface AgentPrompt {
  promptId: string;
  screenRevision: string;
  question: string;
  /** `key` is the option's index on the card, as an answer names it. */
  options: { key: string; label: string }[];
  kind: AgentPromptKind;
  /** An option answer goes out only after a confirm. Absent from older daemons: treat as true. */
  needsConfirmation?: boolean;
  /** `terminalOnly`: a dialog is open but cannot be read; it is answered in the terminal. */
  answerStatus?: "outcomeUnknown" | "terminalOnly";
}

/** Exactly one of an option's key or free text. */
export type AgentPromptAnswer = { key: string } | { text: string };

/** The daemon's push that a session's prompt card appeared, moved or went away. */
export const AGENT_PROMPT_CHANGED_EVENT = "agentPromptChanged";

export async function onAgentPromptChanged(handler: (sessionId: string) => void): Promise<UnlistenFn> {
  if (!isTauri()) return () => undefined;
  return listen<{ sessionId?: unknown }>(AGENT_PROMPT_CHANGED_EVENT, (event) => {
    if (typeof event.payload?.sessionId === "string") handler(event.payload.sessionId);
  });
}

/** Null when the pane holds no prompt a reader knows. `sessionId` is the daemon's session id. */
export async function getAgentPrompt(sessionId: string): Promise<AgentPrompt | null> {
  if (!isTauri()) return null;
  return invokeCommand<AgentPrompt | null>("cmd_agent_prompt_get", { sessionId });
}

/** Refused with REQUEST_CONFLICT, nothing typed, when the screen moved since the prompt was read. */
export async function answerAgentPrompt(request: {
  sessionId: string;
  promptId: string;
  screenRevision: string;
  answer: AgentPromptAnswer;
}): Promise<DeliveryReceipt> {
  if (!isTauri()) throw toIpcError(new Error("Agent prompts are answered only in the desktop app"));
  return invokeCommand<DeliveryReceipt>("cmd_agent_prompt_answer", request);
}

export async function resolveAmbiguousAgentPrompt(request: {
  sessionId: string;
  promptId: string;
  screenRevision: string;
  dismiss: true;
}): Promise<void> {
  if (!isTauri()) throw toIpcError(new Error("Agent prompts are resolved only in the desktop app"));
  return invokeCommand<void>("cmd_agent_prompt_resolve_ambiguous", request);
}

export interface AgentIntegrationStatus {
  enabled: boolean;
}

export interface LocalRemovalReport {
  removed: string[];
  keptModified: string[];
  failed: { path: string; error: string }[];
}

export interface DaemonBootStart {
  state: "afterReboot" | "afterLogin" | "never";
  summary: string;
  reason: string | null;
  fix: string | null;
}

export interface DaemonSupervisorStatus {
  supported: boolean;
  enabled: boolean;
  boot?: DaemonBootStart;
}

export async function getAgentIntegration(): Promise<AgentIntegrationStatus> {
  return invokeCommand<AgentIntegrationStatus>("cmd_agent_integration_get");
}

export async function setAgentIntegration(enabled: boolean): Promise<AgentIntegrationStatus> {
  return invokeCommand<AgentIntegrationStatus>("cmd_agent_integration_set", { enabled });
}

export async function getAgentGuard(): Promise<AgentGuardSettings> {
  return invokeCommand<AgentGuardSettings>("cmd_agent_guard_get");
}

export async function setAgentGuard(settings: AgentGuardSettings): Promise<AgentGuardSettings> {
  return invokeCommand<AgentGuardSettings>("cmd_agent_guard_set", { settings });
}

export async function removeLocalAgentIntegration(): Promise<LocalRemovalReport> {
  return invokeCommand<LocalRemovalReport>("cmd_agent_integration_remove_local");
}

export async function getDaemonSupervisor(): Promise<DaemonSupervisorStatus> {
  return invokeCommand<DaemonSupervisorStatus>("cmd_daemon_supervisor_get");
}

export async function setDaemonSupervisor(enabled: boolean): Promise<DaemonSupervisorStatus> {
  return invokeCommand<DaemonSupervisorStatus>("cmd_daemon_supervisor_set", { enabled });
}

export type RemoteNetworkMode = "off" | "localNetwork" | "tailscale" | "relay";

export type RemoteGatewayGateStatus =
  | "loopbackOnly"
  | { overlaySecure: { address: string } }
  | { insecureLanAllowed: { address: string } }
  | { insecureLanGated: { address: string; reason: string } };

export type RemoteGatewayStatus = {
  enabled: boolean;
  mode: RemoteNetworkMode;
  port: number;
  boundAddress: string | null;
  localIp: string | null;
  relayUrl: string | null;
  /** This machine's account machine id; absent until the machine identity exists. */
  machineId?: string;
  // N5 (round 2): direct-gateway gate projection — lets the UI distinguish a
  // gated LAN listener from ordinary running status.
  gateStatus?: RemoteGatewayGateStatus | null;
  gateReason?: string | null;
  /** Insecure transport modes in effect (`direct`, `relay`); non-empty shows the red banner. */
  insecureModes?: string[];
  relayConnected?: boolean;
  controlChannelConnected?: boolean;
  /** A static relay machine token is set in the gateway process. */
  tokenConfigured?: boolean;
  /** Who can reach the listener. */
  bindScope?: RemoteBindScope;
  /** True while the relay is connected or an insecure transport mode is in effect. */
  publicExposure?: boolean;
};

export type RemoteBindScope = "loopback" | "lan" | "relay";

export type DevicePermission = "view" | "control";

export type DeviceInfo = {
  id: string;
  name: string;
  permission: DevicePermission;
  /** "machine" devices drive this computer as a paired host and must keep Control. */
  accessScope?: "mirror" | "machine";
  /** Set when another machine of this account holds the credential. */
  accountMachineId?: string;
  createdAt: number;
  lastSeenAt: number;
  revoked: boolean;
};

export async function getRemoteStatus(): Promise<RemoteGatewayStatus> {
  if (!isTauri()) {
    return {
      enabled: false,
      mode: "off",
      port: 43821,
      boundAddress: null,
      localIp: null,
      relayUrl: null,
    };
  }
  return invokeCommand<RemoteGatewayStatus>("cmd_remote_status");
}

export async function enableRemoteGateway(request: {
  mode: RemoteNetworkMode;
  port?: number;
  allowControl?: boolean;
  relayUrl?: string;
}): Promise<RemoteGatewayStatus> {
  return invokeCommand<RemoteGatewayStatus>("cmd_remote_enable", { request });
}

export async function disableRemoteGateway(): Promise<RemoteGatewayStatus> {
  return invokeCommand<RemoteGatewayStatus>("cmd_remote_disable");
}

export async function listRemoteDevices(): Promise<DeviceInfo[]> {
  if (!isTauri()) return [];
  return invokeCommand<DeviceInfo[]>("cmd_remote_devices");
}

export async function revokeRemoteDevice(deviceId: string): Promise<boolean> {
  return invokeCommand<boolean>("cmd_remote_device_revoke", { deviceId });
}

/** Owner-only role change for a paired device (desktop IPC). */
export async function setRemoteDevicePermission(deviceId: string, permission: DevicePermission): Promise<DeviceInfo> {
  return invokeCommand<DeviceInfo>("cmd_remote_device_set_permission", { deviceId, permission });
}

/** One agent-control call a paired device or the owner made, as the daemon audited it. */
export type AgentControlAuditRecord = {
  deviceId: string;
  op: string;
  sessionId: string | null;
  requestId: string | null;
  code: string;
  atMs: number;
  text: string | null;
};

export type AgentControlSettings = {
  enabled: boolean;
  excludedDeviceIds: string[];
  /** Newest first, at most 50. */
  audit: AgentControlAuditRecord[];
};

/** Null outside the desktop shell, where there is no gateway to configure. */
export async function getAgentControlSettings(): Promise<AgentControlSettings | null> {
  if (!isTauri()) return null;
  return invokeCommand<AgentControlSettings>("cmd_agent_control_get");
}

export async function setAgentControlSettings(request: {
  enabled: boolean;
  excludedDeviceIds: string[];
}): Promise<AgentControlSettings> {
  return invokeCommand<AgentControlSettings>("cmd_agent_control_set", request);
}

export async function enableAgentControlOwner(): Promise<AgentControlSettings> {
  if (!isTauri()) throw toIpcError(new Error("Agent control is configured only in the desktop app"));
  return invokeCommand<AgentControlSettings>("cmd_agent_control_enable_owner");
}

export type DirectAutoTrustStatus = {
  /** Automatic account-attested direct trust is in effect. */
  enabled: boolean;
  /** The user's persisted "disable auto-trust" choice. */
  disabledBySetting: boolean;
  /** `FERRYX_DIRECT_AUTO_TRUST` turns it off regardless of the toggle. */
  disabledByEnv: boolean;
  /** The account signing key this machine pins, if any. */
  pinnedAccountKey: string | null;
};

export async function getDirectAutoTrustStatus(): Promise<DirectAutoTrustStatus | null> {
  if (!isTauri()) return null;
  return invokeCommand<DirectAutoTrustStatus>("cmd_remote_auto_trust_status");
}

export async function setDirectAutoTrustDisabled(disabled: boolean): Promise<DirectAutoTrustStatus> {
  return invokeCommand<DirectAutoTrustStatus>("cmd_remote_set_auto_trust_disabled", { disabled });
}


export async function getAttentionSnapshot(): Promise<AttentionSnapshot> {
  if (!isTauri()) return EMPTY_ATTENTION_SNAPSHOT;
  return invokeCommand<AttentionSnapshot>("cmd_attention_get_snapshot");
}

export async function observeAttention(args: ObserveAttentionArgs): Promise<void> {
  if (!isTauri()) return;
  await invokeCommand<void>("cmd_attention_observe", { args });
}

export async function dispatchAttentionAction(action: AttentionAction): Promise<void> {
  if (!isTauri()) return;
  await invokeCommand<void>("cmd_attention_action", { action });
}

export async function submitLocalAttention(input: LocalAttentionInput): Promise<void> {
  if (!isTauri()) return;
  await invokeCommand<void>("cmd_attention_submit_local", { input });
}

export async function markAttentionNavigationReady(): Promise<void> {
  if (!isTauri()) return;
  await invokeCommand<void>("cmd_attention_navigation_ready");
}

export async function onAttentionSnapshotUpdated(
  handler: (snapshot: AttentionSnapshot) => void,
): Promise<UnlistenFn> {
  if (!isTauri()) return () => undefined;
  return listen<AttentionSnapshot>("attention_snapshot_updated", (event) => handler(event.payload));
}

export async function onAttentionNavigate(
  handler: (target: NavigationTarget) => void,
): Promise<UnlistenFn> {
  if (!isTauri()) return () => undefined;
  return listenToThisWindow<NavigationTarget>("attention_navigate", (event) => handler(event.payload));
}

export async function getNotificationSettings(): Promise<RustNotificationSettings> {
  return invokeCommand<RustNotificationSettings>("cmd_notification_settings_get");
}

export async function setNotificationSettings(
  settings: RustNotificationSettings,
): Promise<RustNotificationSettings> {
  return invokeCommand<RustNotificationSettings>("cmd_notification_settings_set", { settings });
}

export async function onNotificationSettingsChanged(
  handler: (settings: RustNotificationSettings) => void,
): Promise<UnlistenFn> {
  if (!isTauri()) return () => undefined;
  return listen<RustNotificationSettings>("notification_settings_changed", (event) => handler(event.payload));
}

export async function getNotificationPermissionStatus(): Promise<import('./types').NotificationPermissionStatus> {
  return invokeCommand<import('./types').NotificationPermissionStatus>('cmd_notification_get_permission_status');
}

export async function requestNotificationPermission(): Promise<import('./types').NotificationPermissionRequest> {
  return invokeCommand<import('./types').NotificationPermissionRequest>('cmd_notification_request_permission');
}

export async function probeNotificationDelivery(sendTest?: boolean, sound: "system" | "silent" = "system"): Promise<import('./types').NotificationProbeResult> {
  return invokeCommand<import('./types').NotificationProbeResult>('cmd_notification_probe_delivery', { sendTest, sound });
}

export async function openNotificationSystemSettings(): Promise<import('./types').OpenSystemSettingsResult> {
  return invokeCommand<import('./types').OpenSystemSettingsResult>('cmd_notification_open_system_settings');
}

export async function getHostPlatformFromBackend(): Promise<string> {
  if (!isTauri()) {
    return 'web';
  }
  return invokeCommand<string>('cmd_permissions_get_platform');
}

export async function getSystemPermissionsStatus(): Promise<import('./types').SystemPermissionsStatus> {
  if (!isTauri()) {
    return {
      platform: 'web',
      fullDiskAccess: {
        status: 'unsupported',
        granted: false,
        canRequest: false,
        canOpenSettings: false,
        description: 'Permissions are managed by the host desktop application.',
      },
      accessibility: {
        status: 'unsupported',
        granted: false,
        canRequest: false,
        canOpenSettings: false,
        description: 'Permissions are managed by the host desktop application.',
      },
      screenRecording: {
        status: 'unsupported',
        granted: false,
        canRequest: false,
        canOpenSettings: false,
        description: 'Permissions are managed by the host desktop application.',
      },
      notifications: {
        status: 'unsupported',
        granted: false,
        canRequest: false,
        canOpenSettings: false,
        description: 'Permissions are managed by the host desktop application.',
      },
      allGranted: true,
      daemonTccSource: 'not_applicable',
      daemonBundleName: null,
    };
  }
  return invokeCommand<import('./types').SystemPermissionsStatus>('cmd_permissions_get_status');
}

export async function openPermissionsSystemSettings(
  target: 'full_disk_access' | 'accessibility' | 'screen_recording' | 'notifications' | 'calendars' | 'microphone' | 'camera' | 'local_network' | string
): Promise<import('./types').OpenPermissionsSettingsResult> {
  if (!isTauri()) {
    return { opened: false, target, reason: 'unsupported outside desktop environment' };
  }
  return invokeCommand<import('./types').OpenPermissionsSettingsResult>('cmd_permissions_open_settings', { target });
}

export async function requestAccessibilityPermission(): Promise<boolean> {
  if (!isTauri()) {
    return false;
  }
  return invokeCommand<boolean>('cmd_permissions_request_accessibility');
}

export async function requestScreenRecordingPermission(): Promise<boolean> {
  if (!isTauri()) {
    return false;
  }
  return invokeCommand<boolean>('cmd_permissions_request_screen_recording');
}

export async function playNotificationSound(args: {
  soundId: string;
  customSoundPath?: string | null;
  volume?: number;
  force?: boolean;
}): Promise<import('./types').PlaySoundResult> {
  // The backend player resolves a file path. The built-in "system" sound rides the
  // OS banner and "none" is muted, so without a custom file there is nothing to play
  // and invoking would only fail the required `path` argument.
  if (args.soundId === "none" || args.soundId === "system" || !args.customSoundPath) {
    return { played: false };
  }
  return invokeCommand<import('./types').PlaySoundResult>('cmd_notification_play_sound', {
    path: args.customSoundPath,
    volume: Math.round((args.volume ?? 1) * 100),
    force: args.force ?? false,
  });
}

export async function pickNotificationAudio(): Promise<import('./types').PickedAudioFile | null> {
  return invokeCommand<import('./types').PickedAudioFile | null>('cmd_notification_pick_audio');
}

export async function getNotificationDiagnostics(): Promise<NotificationDiagnostics> {
  return invokeCommand<NotificationDiagnostics>('cmd_notification_diagnostics');
}

export async function saveSession(session: import('./types').PersistedWorkspaceSession): Promise<void> {
  if (!isTauri()) return;
  return invokeCommand<void>('cmd_session_save', { session });
}

export async function loadSession(): Promise<import('./types').PersistedWorkspaceSession | null> {
  if (!isTauri()) return null;
  return invokeCommand<import('./types').PersistedWorkspaceSession | null>('cmd_session_load');
}

/**
 * Reads one workspace's shared layout document. `afterRevision` turns the call into a
 * long poll: the daemon answers as soon as the document is newer than that revision.
 * `worktreeKey` selects one worktree bucket of the workspace (`main`, `wt:<slug>`, `ext:<hex>`);
 * omitting it reads the workspace-level document a legacy client publishes.
 */
export async function layoutGet(
  workspaceId: string,
  afterRevision?: number | null,
  worktreeKey?: string,
  pendingLeaves: string[] = [],
): Promise<SharedLayout> {
  const raw = await invokeCommand<unknown>('cmd_layout_get', {
    ...(pendingLeaves.length === 0 ? {} : { pendingLeaves }),
    workspaceId,
    ...(worktreeKey === undefined ? {} : { worktreeKey }),
    ...(afterRevision == null ? {} : { afterRevision }),
  });
  return decodeSharedLayout(raw);
}

/**
 * Reads one layout document only if it is the current one: an SSH target that does not answer is an
 * error, never the copy kept of its document. `null` when the local daemon has no shared layouts.
 */
export async function layoutGetCurrent(workspaceId: string, worktreeKey?: string): Promise<SharedLayout | null> {
  const raw = await invokeCommand<unknown>('cmd_layout_get_current', {
    workspaceId,
    ...(worktreeKey === undefined ? {} : { worktreeKey }),
  });
  return raw === null ? null : decodeSharedLayout(raw);
}

/**
 * Publishes a layout document against `baseRevision` of the document started as `baseStartId`. A stale base is not an error: the
 * daemon answers with the current document and `conflict: true` so the caller can adopt it.
 */
export async function layoutPut(
  workspaceId: string,
  baseRevision: number,
  tabs: SharedTab[],
  worktreeKey?: string,
  baseStartId?: string,
): Promise<{ layout: SharedLayout; conflict: boolean }> {
  const raw = await invokeCommand<unknown>('cmd_layout_put', {
    workspaceId,
    ...(worktreeKey === undefined ? {} : { worktreeKey }),
    baseRevision,
    ...(baseStartId === undefined ? {} : { baseStartId }),
    tabs,
  });
  const envelope = raw && typeof raw === 'object' ? (raw as Record<string, unknown>) : null;
  const conflict = envelope?.conflict === true;
  return { layout: decodeSharedLayout(envelope && 'layout' in envelope ? envelope.layout : raw), conflict };
}

/** One workspace's view document; `null` when the local daemon predates `workspaceViewV1`. */
export async function workspaceViewGet(workspaceId: string, afterRevision?: number): Promise<WorkspaceView | null> {
  const raw = await invokeCommand<unknown>('cmd_workspace_view_get', {
    workspaceId,
    ...(afterRevision === undefined ? {} : { afterRevision }),
  });
  if (raw === null || raw === undefined) return null;
  const view = decodeWorkspaceView(raw);
  if (!view) throw new Error('Malformed workspace view');
  return view;
}

/** Writes order and reads against `baseRevision`; a stale base answers the stored document. */
export async function workspaceViewPut(
  workspaceId: string,
  baseRevision: number,
  change: { worktreeOrder?: string[]; read: PaneMarkRead[] },
): Promise<{ view: WorkspaceView; conflict: boolean }> {
  const raw = await invokeCommand<{ view?: unknown; conflict?: unknown }>('cmd_workspace_view_put', {
    workspaceId,
    baseRevision,
    ...change,
  });
  const view = decodeWorkspaceView(raw?.view);
  if (!view) throw new Error('Malformed workspace view');
  return { view, conflict: raw.conflict === true };
}

export async function clearSession(): Promise<void> {
  if (!isTauri()) return;
  return invokeCommand<void>('cmd_session_clear');
}

/** A secondary window that left a session file and will not be reopened as a window. */
export type ClosedWindowSession = {
  label: string;
  /** The person closed it while this app ran. */
  closedNow: boolean;
  /** Not the first look since the close: its panes may have been closed elsewhere meanwhile. */
  askOwners: boolean;
  /** Where its file was kept when it could not be read. */
  keptAt?: string | null;
};

/** The closed windows' files this window is to take over; no other window is given them meanwhile. */
export async function claimClosedWindowSessions(): Promise<ClosedWindowSession[]> {
  if (!isTauri()) return [];
  return invokeCommand<ClosedWindowSession[]>('cmd_session_claim_closed_windows');
}

/** Reads a closed secondary window's session file, so that its panes can move to this window. */
export async function loadClosedWindowSession(label: string): Promise<PersistedWorkspaceSession | null> {
  if (!isTauri()) return null;
  return invokeCommand<PersistedWorkspaceSession | null>('cmd_session_load_closed_window', { label });
}

/**
 * Deletes a closed secondary window's session file once its panes moved elsewhere, except for the
 * workspaces in `keep`, which still wait.
 * Session save/load/clear above are already window-scoped: Tauri injects the calling window.
 */
export async function discardWindowSession(label: string, keep: string[] = []): Promise<void> {
  if (!isTauri()) return;
  return invokeCommand<void>('cmd_session_discard_window', { label, keep });
}

/**
 * Opens a new desktop window (label `ws-<id>`) and returns its label. With `cloneFrom`, the new
 * window boots from a copy of that window's session file, so it starts on the same projects,
 * workspace, tabs and split layout instead of an empty picker.
 */
export async function openNewWindow(cloneFrom?: string): Promise<string | null> {
  if (!isTauri()) return null;
  return invokeCommand<string>('cmd_window_new', { cloneFrom: cloneFrom ?? null });
}

export const WINDOW_SESSIONS_ORPHANED_EVENT = 'window_sessions_orphaned';

export type WindowSessionsOrphanedPayload = { fromLabel: string; sessionIds: string[] };

/** Event telling this window to adopt backend sessions another window moved to it. */
export const WINDOW_SESSIONS_ADOPT_EVENT = 'window_sessions_adopt';

/**
 * Mirrors `WindowSessionsAdoptPayload` in `src-tauri/src/ipc/window.rs` (serde camelCase). The
 * backend omits `workspaceId` and `attemptGenerations` when empty, so both are optional on the
 * wire; `attemptGenerations` is always present here (possibly empty).
 */
export type WindowSessionsAdoptPayload = {
  backendSessionIds: string[];
  activate: boolean;
  workspaceId?: string;
  /** Native attach generation each session last had; a new attach must use a higher one. */
  attemptGenerations: Record<string, number>;
};

/** Mirrors `WindowMoveOutcome` in `src-tauri/src/ipc/window.rs`. */
export type WindowMoveOutcome = {
  targetLabel: string;
  moved: string[];
  skipped: string[];
  queued: boolean;
};

/** Returns null for anything that is not a well-formed adopt payload. */
export function parseWindowSessionsAdopt(raw: unknown): WindowSessionsAdoptPayload | null {
  if (!raw || typeof raw !== 'object') return null;
  const payload = raw as Record<string, unknown>;
  if (!Array.isArray(payload.backendSessionIds)) return null;
  const backendSessionIds = payload.backendSessionIds.filter(
    (id): id is string => typeof id === 'string' && id.length > 0,
  );
  if (backendSessionIds.length === 0) return null;
  const attemptGenerations: Record<string, number> = {};
  if (payload.attemptGenerations && typeof payload.attemptGenerations === 'object') {
    for (const [id, generation] of Object.entries(payload.attemptGenerations)) {
      if (typeof generation === 'number' && Number.isInteger(generation) && generation >= 0) {
        attemptGenerations[id] = generation;
      }
    }
  }
  return {
    backendSessionIds,
    activate: payload.activate === true,
    ...(typeof payload.workspaceId === 'string' && payload.workspaceId.length > 0
      ? { workspaceId: payload.workspaceId }
      : {}),
    attemptGenerations,
  };
}

export async function onWindowSessionsAdopt(
  listener: (payload: WindowSessionsAdoptPayload) => void,
): Promise<UnlistenFn> {
  if (!isTauri()) return () => undefined;
  return listenToThisWindow<unknown>(WINDOW_SESSIONS_ADOPT_EVENT, (event) => {
    const payload = parseWindowSessionsAdopt(event.payload);
    if (payload) listener(payload);
  });
}

/**
 * Adoption requests queued for this window while it booted. Call once, after the
 * `window_sessions_adopt` listener is registered; later requests arrive as events.
 */
export async function takePendingWindowAdoptions(): Promise<WindowSessionsAdoptPayload[]> {
  if (!isTauri()) return [];
  const raw = await invokeCommand<unknown>('cmd_window_take_pending_adoptions');
  if (!Array.isArray(raw)) return [];
  return raw.flatMap((entry) => {
    const payload = parseWindowSessionsAdopt(entry);
    return payload ? [payload] : [];
  });
}

/** Labels of the open desktop windows (`main` and `ws-*`). */
export async function listAppWindows(): Promise<string[]> {
  if (!isTauri()) return [];
  return invokeCommand<string[]>('cmd_window_list');
}

/**
 * Moves live backend sessions to another window (`null` opens a new one). The sessions are never
 * closed; the caller drops its own tabs after this resolves.
 */
export async function moveSessionsToWindow(request: {
  targetLabel: string | null;
  backendSessionIds: string[];
  workspaceId: string | null;
}): Promise<WindowMoveOutcome> {
  return invokeCommand<WindowMoveOutcome>('cmd_window_move_sessions', {
    targetLabel: request.targetLabel,
    backendSessionIds: request.backendSessionIds,
    workspaceId: request.workspaceId,
  });
}

/** A closed secondary window left live backend sessions for this window to adopt. */
export async function onWindowSessionsOrphaned(
  listener: (payload: WindowSessionsOrphanedPayload) => void,
): Promise<UnlistenFn> {
  if (!isTauri()) return () => undefined;
  return listenToThisWindow<unknown>(WINDOW_SESSIONS_ORPHANED_EVENT, (event) => {
    // The backend payload is `{ label, sessionIds }` (WindowSessionsOrphanedPayload in lib.rs).
    const payload = event.payload as { label?: unknown; sessionIds?: unknown } | null;
    if (!payload || typeof payload.label !== 'string' || !Array.isArray(payload.sessionIds)) return;
    listener({
      fromLabel: payload.label,
      sessionIds: payload.sessionIds.filter((id): id is string => typeof id === 'string' && id.length > 0),
    });
  });
}

export type RemoteTerminalTabInfo = {
  id: string;
  label: string;
  activityState?: "working" | "waiting" | "done";
  agentType?: string;
  worktreeSlug?: string;
  worktreeLabel?: string;
  sessionId?: string;
  /** Absent for a live pane. False only when the desktop pane has exited and has no live backend. */
  running?: boolean;
  /** Normalized provider session, same shape as a sessions-list row. Only an exited agent pane publishes one. */
  providerSession?: {
    key: "session_id" | "conversation_id";
    id: string;
    transcriptPath?: string;
    launcher?: "mhc";
  };
};

export type FocusedTerminalPayload = {
  attentionInventory?: Array<{
    workspaceId: string;
    worktreeSlug: string | null;
    worktreeLabel: string | null;
    state: "waiting" | "done" | "working" | null;
  }>;
  /** Every waiting or unseen-done session of every project, keyed by its backend session. */
  sessionAttention?: Array<{
    backendSessionId: string;
    workspaceId: string;
    worktreeSlug: string | null;
    state: "waiting" | "done";
    agentType?: string;
  }>;
  workspaceId: string;
  worktreeSlug?: string | null;
  worktreeLabel?: string | null;
  backendSessionId?: string | null;
  activeTabId?: string | null;
  tabId?: string | null;
  tabs?: RemoteTerminalTabInfo[];
  terminalTabs?: RemoteTerminalTabInfo[];
};

export async function reportDesktopWindowFocus(focused: boolean): Promise<void> {
  if (!isTauri()) return;
  return invokeCommand<void>("cmd_remote_set_window_focused", { focused });
}

/** Mutes or unmutes phone push for one session (`<hostId>:<sessionId>`); the panel still lists it. */
export async function setSessionPushMuted(sessionRef: string, muted: boolean): Promise<void> {
  if (!isTauri()) return;
  return invokeCommand<void>("cmd_session_mute", { sessionRef, muted });
}

export async function publishFocusedTerminal(payload: FocusedTerminalPayload | null): Promise<void> {
  if (!isTauri()) return;
  const terminalTabs = payload?.terminalTabs ?? payload?.tabs ?? [];
  const tabId = payload?.tabId ?? payload?.activeTabId ?? null;
  return invokeCommand<void>("cmd_remote_set_active_selection", {
    request: {
      workspaceId: payload?.workspaceId ?? null,
      worktreeSlug: payload?.worktreeSlug ?? null,
      worktreeLabel: payload?.worktreeLabel ?? null,
      sessionId: payload?.backendSessionId ?? null,
      tabId,
      terminalTabs,
      attentionInventory: payload?.attentionInventory ?? [],
      ...(payload?.sessionAttention?.length ? { sessionAttention: payload.sessionAttention } : {}),
    },
  });
}

export type RemoteSelectionRequestedPayload = {
  workspaceId: string;
  createTerminal?: boolean;
  worktreeSlug?: string | null;
  worktreeLabel?: string | null;
  worktreePath?: string | null;
  sessionId?: string | null;
  tabId?: string | null;
  activeTabId?: string | null;
};

export async function onRemoteSelectionRequested(
  handler: (payload: RemoteSelectionRequestedPayload) => void,
): Promise<UnlistenFn> {
  if (!isTauri()) return () => undefined;
  return listen<RemoteSelectionRequestedPayload>("remote_selection_requested", (event) => handler(event.payload));
}

export async function getCliLauncherStatus(): Promise<CliLauncherStatus> {
  if (!isTauri()) {
    return {
      launcherPath: "~/.local/bin/ferryx",
      isInstalled: false,
      isSymlink: false,
      currentTarget: null,
      activeExecutable: null,
      isSupported: false,
    };
  }
  return invokeCommand<CliLauncherStatus>("cmd_cli_launcher_status");
}

export async function installCliLauncher(): Promise<CliLauncherStatus> {
  if (!isTauri()) {
    throw new Error("Ferryx CLI installation is available only in the desktop app");
  }
  return invokeCommand<CliLauncherStatus>("cmd_cli_launcher_install");
}

export type AccountEnrollmentStatus = {
  enrolled: boolean;
  accountOrigin: string | null;
  enrolledAt: number | null;
  /** The account record this machine is enrolled as; absent from older daemons. */
  machineRecordId?: string | null;
};

export async function getAccountEnrollmentStatus(): Promise<AccountEnrollmentStatus> {
  if (!isTauri()) {
    return { enrolled: false, accountOrigin: null, enrolledAt: null };
  }
  return invokeCommand<AccountEnrollmentStatus>("cmd_account_enrollment_status");
}

export async function enrollThisMachine(
  origin: string,
  enrollmentCode: string,
  sessionToken?: string,
): Promise<AccountEnrollmentStatus> {
  if (!isTauri()) {
    throw new Error("Linking this computer is available only in the desktop app");
  }
  return invokeCommand<AccountEnrollmentStatus>("cmd_account_enroll_this_machine", {
    origin,
    enrollmentCode,
    // Saved owner-only by the daemon so it can pair to the supervisor lease holder itself.
    sessionToken: sessionToken ?? null,
  });
}

export type DagRunUpdatedEvent = {
  projectPath: string;
  generation?: number;
  snapshot: DagRunSnapshot;
};

export type DagWatchFailureCode =
  | "helper_missing"
  | "capability_missing"
  | "authentication"
  | "unavailable";

/** Terminal DAG-watch outcome pushed by the backend when retrying stopped for good. */
export type DagWatchStatusEvent = {
  projectPath: string;
  hostId: string;
  code: DagWatchFailureCode | (string & {});
  message: string;
  generation?: number | null;
};

export async function listenDagRunUpdated(
  handler: (event: DagRunUpdatedEvent) => void,
): Promise<UnlistenFn> {
  if (!isTauri()) return () => undefined;
  return listen<DagRunUpdatedEvent>("dag-run-updated", (event) => handler(event.payload));
}

export async function listenDagWatchStatus(
  handler: (event: DagWatchStatusEvent) => void,
): Promise<UnlistenFn> {
  if (!isTauri()) return () => undefined;
  return listen<DagWatchStatusEvent>("dag-watch-status", (event) => handler(event.payload));
}

export type DagWatchProjectResult = {
  projectPath: string;
  generation?: number | null;
  runs: DagRunSnapshot[];
  failure?: DagWatchStatusEvent | null;
};

export async function watchDagProject(projectPath: string): Promise<DagWatchProjectResult> {
  if (!isTauri()) return { projectPath, runs: [] };
  return invokeCommand<DagWatchProjectResult>("dag_watch_project", { projectPath });
}

export async function watchDagPairedProject(
  workspaceId: string,
  remotePath: string,
): Promise<DagWatchProjectResult> {
  if (!isTauri()) return { projectPath: `paired:${workspaceId}:${remotePath}`, runs: [] };
  return invokeCommand<DagWatchProjectResult>("dag_watch_paired_project", {
    workspaceId,
    remotePath,
  });
}

export async function watchDagSshProject(
  workspaceId: string,
  remotePath: string,
): Promise<DagWatchProjectResult> {
  if (!isTauri()) return { projectPath: `ssh:${workspaceId}:${remotePath}`, runs: [] };
  return invokeCommand<DagWatchProjectResult>("dag_watch_ssh_project", {
    workspaceId,
    remotePath,
  });
}

export async function unwatchDagProject(projectPath: string): Promise<void> {
  if (!isTauri()) return;
  return invokeCommand<void>("dag_unwatch_project", { projectPath });
}

export type McpStatus = {
  enabled: boolean;
  running: boolean;
  port: number;
  endpointUrl: string | null;
  tokenMasked: string;
  hasToken: boolean;
  lastError: string | null;
};

export type McpRotateTokenResult = {
  token: string;
  endpointUrl: string;
};

export type McpClientSnippets = {
  endpointUrl: string;
  claudeCode: string;
  codex: string;
  cursor: string;
};

export type McpAuditOutcome = "success" | "error" | "rejected";

export type McpAuditEntry = {
  id: string;
  timestampMs: number;
  clientName: string;
  toolName: string;
  argumentsRedacted: unknown;
  outcome: McpAuditOutcome;
  durationMs: number;
  errorCode?: string;
};

const WEB_MCP_DEFAULT_STATUS: McpStatus = {
  enabled: false,
  running: false,
  port: 3847,
  endpointUrl: null,
  tokenMasked: "",
  hasToken: false,
  lastError: null,
};

export async function getMcpStatus(): Promise<McpStatus> {
  if (!isTauri()) return { ...WEB_MCP_DEFAULT_STATUS };
  return invokeCommand<McpStatus>("cmd_mcp_status");
}

export async function setMcpEnabled(enabled: boolean): Promise<McpStatus> {
  if (!isTauri()) {
    throw new Error("The built-in MCP server is available only in the desktop app.");
  }
  return invokeCommand<McpStatus>("cmd_mcp_set_enabled", { enabled });
}

export async function rotateMcpToken(): Promise<McpRotateTokenResult> {
  if (!isTauri()) {
    throw new Error("MCP token rotation is available only in the desktop app.");
  }
  return invokeCommand<McpRotateTokenResult>("cmd_mcp_rotate_token");
}

export async function getMcpClientSnippets(): Promise<McpClientSnippets> {
  if (!isTauri()) {
    return {
      endpointUrl: "http://127.0.0.1:3847/mcp",
      claudeCode: "",
      codex: "",
      cursor: "",
    };
  }
  return invokeCommand<McpClientSnippets>("cmd_mcp_get_client_snippets");
}

export async function listMcpAudit(limit?: number): Promise<McpAuditEntry[]> {
  if (!isTauri()) return [];
  return invokeCommand<McpAuditEntry[]>("cmd_mcp_audit_list", {
    limit: limit ?? null,
  });
}

export async function clearMcpAudit(): Promise<void> {
  if (!isTauri()) return;
  return invokeCommand<void>("cmd_mcp_audit_clear");
}

export async function discoverDagWatchRoots(projectRoots: readonly string[]): Promise<string[]> {
  if (!isTauri()) return [];
  return invokeCommand<string[]>("dag_discover_watch_roots", { projectRoots: [...projectRoots] });
}

export async function dagReadNodeArtifact(
  projectPath: string,
  relativePath: string,
): Promise<string> {
  if (!isTauri()) {
    throw new Error("DAG artifact reading is available only in the desktop app");
  }
  return invokeCommand<string>("dag_read_node_artifact", { projectPath, relativePath });
}

export async function browserRemoteReclaim(): Promise<number> {
  if (!isTauri()) return 0;
  return invokeCommand<number>("cmd_browser_remote_reclaim");
}

export async function browserRemoteRevoke(): Promise<number> {
  if (!isTauri()) return 0;
  return invokeCommand<number>("cmd_browser_remote_revoke");
}

export type RemoteForwardHostKind = "ssh" | "paired";

export interface RemoteLocalhostForwardOpenRequest {
  hostKind?: RemoteForwardHostKind;
  hostId?: string | null;
  workspaceId?: string | null;
  url: string;
  sessionId: string;
}

export interface RemoteLocalhostForwardInfo {
  forwardId: string;
  hostKind: RemoteForwardHostKind;
  hostId: string;
  remoteHost: string;
  remotePort: number;
  localHost: string;
  localPort: number;
  localUrl: string;
  originalUrl?: string | null;
  state: "listening" | "reconnecting" | "failed" | "stopped" | string;
  ephemeral: boolean;
  ownerSessionIds: string[];
  reused: boolean;
}

export async function openRemoteLocalhostForward(
  request: RemoteLocalhostForwardOpenRequest,
): Promise<RemoteLocalhostForwardInfo> {
  if (!isTauri()) {
    throw new Error("Remote localhost port forwarding is available only in the desktop app.");
  }
  return invokeCommand<RemoteLocalhostForwardInfo>("cmd_remote_localhost_forward_open", {
    request,
  });
}

export async function listRemoteLocalhostForwards(options?: {
  hostId?: string | null;
  sessionId?: string | null;
}): Promise<RemoteLocalhostForwardInfo[]> {
  if (!isTauri()) return [];
  return invokeCommand<RemoteLocalhostForwardInfo[]>("cmd_remote_localhost_forward_list", {
    hostId: options?.hostId ?? null,
    sessionId: options?.sessionId ?? null,
  });
}

export async function stopRemoteLocalhostForward(
  forwardId: string,
  hostKind?: RemoteForwardHostKind | null,
): Promise<boolean> {
  if (!isTauri()) return false;
  return invokeCommand<boolean>("cmd_remote_localhost_forward_stop", {
    forwardId,
    hostKind: hostKind ?? null,
  });
}
