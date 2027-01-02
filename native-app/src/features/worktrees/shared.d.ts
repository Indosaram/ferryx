// What shared.js passes on, in the types this app reads. Values from a computer were already parsed
// by the shared code when they arrive here.

export type LaneState = "active" | "pinned" | "settled" | "snoozed" | "archived";
export type LaneAction = "pin" | "settle" | "snooze" | "archive" | "activate";

export type WorktreeNode = {
  readonly key: string;
  readonly workspaceId: string;
  readonly path: string;
  /** Null for the main checkout, a plain folder and a worktree that Ferryx did not create. */
  readonly worktreeSlug: string | null;
  readonly lifecycleKey: string;
  readonly lifecycle: LaneState | null;
  readonly lifecycleRevision?: number;
  readonly pullRequest?: { readonly repo: string; readonly prNumber: number; readonly state: "open" | "closed" | "merged"; readonly url: string } | null;
  readonly label: string;
  readonly branch?: string;
  readonly hostLabel: string | null;
  /** The computer could not list it lately. */
  readonly stale: boolean;
  readonly listingFailure: string | null;
  readonly root?: boolean;
};

export type ProjectMember = { readonly workspaceId: string; readonly kind: "local" | "ssh" | "paired"; readonly machineId: string | null };

export type ProjectNode = {
  readonly groupId: string;
  readonly label: string;
  /** What the search finds the project by. */
  readonly filterLabels: readonly string[];
  readonly hostLabel: string | null;
  readonly members: readonly ProjectMember[];
  readonly primaryWorkspaceId: string;
  readonly worktrees: readonly WorktreeNode[];
  readonly worktreesEmptyHint: string | null;
};

export type WorktreeModel = {
  readonly source: "desktop" | "inventory";
  readonly projects: readonly ProjectNode[];
  readonly emptyState: "noProjects" | null;
  /** False once no desktop publishes the list. */
  readonly live?: boolean;
  readonly syncStatus?: unknown;
};

export type SessionEntry = {
  readonly replacedIds?: readonly string[];
  readonly machineId: string;
  readonly workspaceId: string;
  readonly worktreeSlug: string | null;
  readonly worktreeLabel: string | null;
  readonly cwd?: string | null;
  readonly sessionId: string;
  readonly daemonEpoch: string | null;
  readonly title: string | null;
  readonly threadTitle?: string;
  readonly running: boolean;
  readonly agentType: string | null;
  readonly activityState: "working" | "waiting" | "done" | null;
  readonly activityObservedAt?: number;
  readonly activityOutcome?: "done" | "error";
  readonly activityKind?: "permission" | "question" | "auth";
  readonly continuity?: {
    readonly state: "none" | "restoring" | "restored" | "interrupted" | "failed";
    readonly owned: boolean;
    readonly recoveredFrom?: string | null;
    readonly reason?: string | null;
  };
};

export type SessionInventory = {
  readonly machineId: string;
  readonly completeness: "complete" | "partial" | "unknown";
  readonly entries: readonly SessionEntry[];
};

export type ActivityObservation = {
  readonly sessionId: string;
  readonly state: "working" | "waiting" | "done" | "idle";
  readonly explicitIdle?: boolean;
  readonly source: "context_tabs" | "agent_state";
  readonly machineId?: string | null;
  readonly daemonEpoch?: string | null;
  readonly agentType?: string | null;
  readonly observedAt?: number;
  readonly outcome?: "done" | "error" | null;
  readonly kind?: "permission" | "question" | "auth" | null;
};

export type AgentStateFrame = {
  readonly machineId: string | null;
  readonly sessionId: string;
  readonly daemonEpoch: string | null;
  readonly state: ActivityObservation["state"];
  readonly explicitIdle?: boolean;
  readonly agent: string | null;
  readonly outcome?: "done" | "error";
  readonly kind?: "permission" | "question" | "auth";
};

export type Ask = (path: string, init?: { method?: string; headers?: Record<string, string>; body?: string }) => Promise<{ readonly status: number; readonly body: Uint8Array | string }>;

export type RowActionId = "open" | "reveal" | "copy-path" | "copy-branch" | "reset-agent-state" | "lane-pin-toggle" | "lane-activate" | "lane-settle" | "lane-snooze" | "lane-archive" | "delete";
export type RowActionEntry = { readonly id: RowActionId; readonly label: string; readonly enabled: boolean; readonly destructive?: boolean };
export function buildWorktreeRowActions(input: {
  readonly isRemote: boolean;
  readonly isPaired: boolean;
  readonly isDisabled: boolean;
  readonly hasBranch: boolean;
  readonly canResetAgentState: boolean;
  readonly canLaneAction: boolean;
  readonly laneState?: LaneState | null;
  readonly canDelete: boolean;
  readonly deleteLabel: string;
  readonly includeReveal?: boolean;
  readonly includeOpen?: boolean;
  readonly omitDeleteWhenDisabled?: boolean;
}): RowActionEntry[];
export function laneActionForRowActionId(id: RowActionId, state: LaneState | null | undefined): LaneAction | null;

/** Without a query, rows that were put away are left out; a search finds them too. */
export function filterSidebarModel(model: WorktreeModel, query: string): { readonly group: ProjectNode; readonly rows: readonly WorktreeNode[]; readonly forceExpanded: boolean }[];
export type RowLive = { readonly active: boolean; readonly slot: "waiting" | "working" | "failed" | "unread" | "done" | "stale" | null; readonly supervisorTyping: boolean };
export type LiveSignals = { readonly unreadWorktreeKeys?: Readonly<Record<string, boolean>> };
export function sidebarLiveState(model: WorktreeModel, signals: LiveSignals, query: string): { readonly rows: Readonly<Record<string, RowLive>> };
export function remoteSidebarSignals(model: WorktreeModel, inventory: SessionInventory | null, selection: null): LiveSignals;

export const LANE_LIFECYCLE_UNDO_MS: number;

export type AgentLaunch = { readonly kind: "agentLaunch"; readonly agentType: string };
export function buildSessionAgentLaunchStartup(input: { readonly agentType: string }): AgentLaunch | null;
export const LAUNCHABLE_CHAT_AGENTS: ReadonlySet<string>;
export function agentDisplayNameForType(agentType: string | undefined): string | undefined;
export function buildRemoteSessionCreateRequest(args: {
  readonly requestId: string;
  readonly workspaceId: string;
  readonly worktreeSlug?: string | null;
  readonly worktreePath?: string | null;
  readonly startup?: AgentLaunch | { readonly kind: "shell" };
  readonly capabilities?: readonly string[];
}): object;

export type ListSection = { readonly machineId: string; readonly state: string; readonly model: WorktreeModel | null };
export type WorktreeTarget = { readonly machineId: string; readonly project: ProjectNode; readonly node: WorktreeNode };
/** Leaves out what another computer of the phone lists itself. */
export function dropMembersShownElsewhere(model: WorktreeModel, machineId: string, listed: ReadonlySet<string>): WorktreeModel;
/** The same checkout on the computer that hosts an SSH project, when this phone reaches it. */
export function sshOwnerTarget(sections: readonly ListSection[], machineId: string, workspaceId: string, slug: string | null, path?: string | null): WorktreeTarget | null;

export function sessionLabels(sessions: readonly SessionEntry[], context?: string | null): string[];
export function isListedPane(entry: Pick<SessionEntry, "running" | "continuity">): boolean;
export function parseSessionsPayload(machineId: string, payload: unknown, now?: number): { readonly ok: true; readonly inventory: SessionInventory } | { readonly ok: false; readonly error: string };
export function mergeSessionInventory(previous: SessionInventory | null, incoming: SessionInventory): SessionInventory;
export function applySessionActivity(inventory: SessionInventory | null, heard: readonly ActivityObservation[], now?: number): SessionInventory | null;
export function acknowledgeSessionOutcome(inventory: SessionInventory | null, sessionId: string): SessionInventory | null;
export function observationsFromContextTabs(tabs: unknown, now?: number): ActivityObservation[];
export function parseMachineAgentStateFrame(frame: unknown): AgentStateFrame | null;
export function parseInventoryEvent(
  machineId: string,
  frame: unknown,
  now?: number,
): { readonly kind: "inventory"; readonly inventory: SessionInventory } | { readonly kind: "partial" } | { readonly kind: "ignored" };

/** The computer asks for everything to be read again: events may have been missed. */
export function isResyncBoundaryFrame(frame: unknown): boolean;

export type PaneMark = { readonly leafId: string; readonly episodeId: string; readonly state: "unread" | "needsInput"; readonly readAt?: number };
export type WorkspaceView = { readonly workspaceId: string; readonly revision: number; readonly marks: readonly PaneMark[] };
export function loadRemoteSidebar(ask: Ask, onSaved?: (model: WorktreeModel) => void): Promise<{ readonly kind: "ok"; readonly model: WorktreeModel } | { readonly kind: "error"; readonly code: string; readonly message: string }>;
export function readRemoteView(ask: Ask, workspaceId: string): Promise<WorkspaceView | null>;
export function writeRemoteViewReads(ask: Ask, workspaceId: string, baseRevision: number, read: readonly Pick<PaneMark, "leafId" | "episodeId">[]): Promise<{ readonly view: WorkspaceView; readonly conflict: boolean }>;
/** The panes that show a session, as the computer saved them; null when that could not be read. */
export function sessionLeafIds(ask: Ask, place: { readonly workspaceId: string; readonly worktreeSlug: string | null; readonly worktreePath?: string | null }, sessionId: string): Promise<ReadonlySet<string> | null>;

export type LaneModel = { readonly revision: number };
export function applyLaneLifecycleModel(model: WorktreeModel, lanes: LaneModel): WorktreeModel;
export function parsePanelFrame(frame: unknown): { readonly type: "panel.lanes"; readonly model: LaneModel } | { readonly type: "panel.decision" | "panel.action" | "panel.session" | "panel.rules" | "panel.prs" } | null;

export function assignSessionsToWorktrees(sessions: readonly SessionEntry[] | undefined, nodes: readonly WorktreeNode[]): Map<string, SessionEntry[]>;
export function isAgentSession(entry: SessionEntry): boolean;
export function phoneProjectLabel(project: ProjectNode): { readonly name: string; readonly host: string | null };
export function phoneWorktreeLabel(node: WorktreeNode): string;
