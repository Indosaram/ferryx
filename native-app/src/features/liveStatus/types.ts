import type { StatusProps } from "../../ui/Status";

export interface WorktreeNode {
  readonly workspaceId: string;
  readonly worktreeSlug: string | null;
  readonly path: string;
  readonly label: string;
}

export interface ProjectNode {
  readonly id: string;
  readonly name: string;
  readonly repoRoot?: string;
  readonly worktrees: readonly WorktreeNode[];
}

export interface WorktreeSelection {
  readonly workspaceId: string;
  readonly worktreeSlug: string | null;
  readonly worktreePath?: string;
}

export interface InventoryEntry {
  readonly sessionId: string;
  readonly title?: string;
  readonly agentType: string | null;
  readonly activityState: string | null;
  readonly outcome?: string;
}

export interface TerminalActivity {
  readonly title: string;
  readonly isAgent: boolean;
  readonly agentType?: string;
  readonly outcome?: string;
  readonly attention?: SessionAttention;
}

export interface SessionAttention {
  readonly level: "none" | "info" | "waiting" | "error";
  readonly message?: string;
}

export interface ActivitySummary {
  readonly status: StatusProps;
  readonly detail?: string;
  readonly startedAt: number | null;
  readonly running: boolean;
}

export interface SidebarPublishedSignals {
  readonly activeWorkspaceId?: string;
  readonly activePath?: string;
  readonly activityByWorktreePath?: Readonly<Record<string, ActivitySummary>>;
  readonly activityByWorktreeKey?: Readonly<Record<string, ActivitySummary>>;
}

export interface SidebarModel {
  readonly projects: readonly ProjectNode[];
  readonly signals?: SidebarPublishedSignals;
}

export interface SupervisorLiveState {
  readonly snapshot: unknown;
  readonly now: number;
}

export interface SidebarLiveSignals {
  readonly activeWorkspaceId?: string;
  readonly activePath?: string;
  readonly activityByWorktreePath: Readonly<Record<string, ActivitySummary>>;
  readonly activityByWorktreeKey: Readonly<Record<string, ActivitySummary>>;
  readonly isSupervisorTyping?: (path: string) => boolean;
}

export interface WorktreeScope {
  readonly worktreePath?: string;
  readonly repoRoot?: string;
}

/**
 * External/domain functions referenced by the contract whose source is not shown.
 */
export interface SidebarLiveDeps {
  readonly worktreeActivityKey: (workspaceId: string, path: string) => string;
  readonly isPathWithinWorktree: (candidatePath: string, worktreePath: string) => boolean;
  readonly entryMatchesWorktreeScope: (
    entry: InventoryEntry,
    workspaceId: string,
    worktreeSlug: string | null,
    scope: WorktreeScope | undefined,
  ) => boolean;
  readonly summarizeActivities: (activities: readonly TerminalActivity[]) => ActivitySummary;
  readonly attentionBySessionIdOf: (
    pinnedSessions: readonly InventoryEntry[],
  ) => Readonly<Record<string, SessionAttention>>;
  readonly supervisorTypingIn: (snapshot: unknown, now: number, path: string) => boolean;
  /** Clock used by live stopwatch; must match the time base of `startedAt`. */
  readonly now?: () => number;
}

export interface ChatPaneStatusItem {
  readonly id: string;
  readonly title: string;
  readonly visible: boolean;
  readonly startedAt: number | null;
  readonly running: boolean;
}

export interface LiveStatusScreenProps {
  readonly status: "loading" | "ready" | "error";
  readonly errorMessage?: string;
  readonly slowLoadingMessage?: string;
  readonly online: boolean;
  readonly model: SidebarModel;
  readonly selection: WorktreeSelection | null;
  readonly inventory: readonly InventoryEntry[] | null;
  readonly pinnedHostId: string | null;
  readonly pinnedSessions: readonly InventoryEntry[] | null;
  readonly machineIds: readonly string[];
  readonly supervisor?: SupervisorLiveState;
  readonly panes: readonly ChatPaneStatusItem[];
  readonly deps: SidebarLiveDeps;
  readonly onRetry: () => void;
  readonly onSelectWorktree: (workspaceId: string, path: string) => void;
  readonly onSelectPane?: (paneId: string) => void;
}
