// The desktop's live-only session signals (activity summaries, bell marks and bare agent states)
// as the sidebar uses them. The desktop Sidebar feeds exactly these into sidebarLiveState, and the
// publisher sends the same object inside the snapshot, so the remote derives its rows, project
// slots and footer from the identical inputs instead of reconstructing them.
import type { ActivitySummary } from "../../lib/activity";
import { sessionPreview, type SessionPreviewSource } from "../../lib/sessionPreview";
import type { AgentState } from "../../lib/types";
import type { SidebarModel } from "./sidebarModel";
import { worktreeActivityKey } from "./sidebarModel";

export type AttentionState = "needs-you" | "done";
export type AttentionBlockedKind = "permission" | "question" | "auth";

export type AttentionRow = {
  id: string;
  revision: number;
  workspaceId: string;
  sessionId: string;
  state: AttentionState;
  who: string;
  location?: string;
  text?: string;
  at?: number;
  supervisorLabel?: string;
  unavailable?: string;
  kind?: AttentionBlockedKind;
};

export function withSessionPreview(
  row: AttentionRow,
  activity?: SessionPreviewSource | null,
  summariesEnabled = false,
): AttentionRow {
  const preview = sessionPreview({
    title: row.who,
    activity: { ...activity, lastAction: activity?.lastAction ?? row.text },
    summariesEnabled,
  });
  if (preview) return { ...row, text: preview.text };
  const withoutText = { ...row };
  delete withoutText.text;
  return withoutText;
}

/** At most this many Inbox rows an older desktop put in one snapshot (its first, most urgent rows). */
export const PUBLISHED_ATTENTION_ROWS_CAP = 50;

/**
 * A desktop Inbox row as older desktops published it. The Inbox and its store are gone, so a
 * current desktop publishes none; the remote still validates rows from an older desktop.
 */
export type PublishedAttentionRow = AttentionRow & {
  readonly backendSessionId?: string;
  readonly worktreeSlug?: string | null;
};

export type SidebarSessionSignals = {
  /**
   * The desktop's own seen-aware activity per worktree path (every project, parked ones included):
   * the summaries its dots, project slots and footer are drawn from. Optional on the wire only for
   * snapshots published before this field existed; the publisher always sets it.
   */
  readonly activityByWorktreePath?: Readonly<Record<string, ActivitySummary>>;
  /** Workspace-scoped activity per `<workspaceId>\0<path>`, preserving multi-machine and paired rows. */
  readonly activityByWorktreeKey?: Readonly<Record<string, ActivitySummary>>;
  /** Worktree paths whose row carries a bell or unseen mark (activity's own or the store's). */
  readonly unreadWorktreePaths: Readonly<Record<string, boolean>>;
  /** Workspace-scoped unread flags keyed by `<workspaceId>\0<path>`. */
  readonly unreadWorktreeKeys?: Readonly<Record<string, boolean>>;
  /** Bare agent state for rows the desktop has no activity summary for (the slot's fallback). */
  readonly agentStateByPath: Readonly<Record<string, AgentState>>;
  /** Inbox rows from an older desktop (capped). A current desktop has no Inbox and sends none. */
  readonly attentionRows?: readonly PublishedAttentionRow[];
};

export const AGENT_STATES: readonly AgentState[] = ["starting", "working", "waiting", "exited", "failed"];

/**
 * Reduces the desktop's raw signals to what the shared row rule reads, for the model's rows only.
 * Paired rows ignore path-only local signals, but keep their own workspace-scoped signals.
 */
export function sidebarSessionSignals(model: SidebarModel, raw: {
  readonly activityByWorktreePath?: Readonly<Record<string, ActivitySummary | undefined>>;
  readonly activityByWorktreeKey?: Readonly<Record<string, ActivitySummary | undefined>>;
  readonly unreadWorktreePaths?: Readonly<Record<string, boolean>>;
  readonly unreadWorktreeKeys?: Readonly<Record<string, boolean>>;
  readonly agentStateByPath?: Readonly<Record<string, AgentState | undefined>>;
  readonly attentionRows?: readonly PublishedAttentionRow[];
}): SidebarSessionSignals {
  const activityByWorktreePath: Record<string, ActivitySummary> = {};
  const activityByWorktreeKey: Record<string, ActivitySummary> = {};
  const unreadWorktreePaths: Record<string, boolean> = {};
  const unreadWorktreeKeys: Record<string, boolean> = {};
  const agentStateByPath: Record<string, AgentState> = {};
  for (const node of model.projects.flatMap((project) => project.worktrees)) {
    const key = worktreeActivityKey(node.workspaceId, node.path);
    const scopedSummary = raw.activityByWorktreeKey?.[key];
    if (scopedSummary !== undefined) activityByWorktreeKey[key] = scopedSummary;
    if (scopedSummary?.hasUnread || raw.unreadWorktreeKeys?.[key]) unreadWorktreeKeys[key] = true;
    if (node.workspaceId.startsWith("daemon:")) continue;
    const summary = scopedSummary ?? raw.activityByWorktreePath?.[node.path];
    if (summary !== undefined) activityByWorktreePath[node.path] = summary;
    if (summary?.hasUnread || raw.unreadWorktreePaths?.[node.path]) unreadWorktreePaths[node.path] = true;
    const agentState = raw.agentStateByPath?.[node.path];
    if (summary === undefined && agentState) agentStateByPath[node.path] = agentState;
  }
  return {
    activityByWorktreePath,
    ...(Object.keys(activityByWorktreeKey).length > 0 ? { activityByWorktreeKey } : {}),
    unreadWorktreePaths,
    ...(Object.keys(unreadWorktreeKeys).length > 0 ? { unreadWorktreeKeys } : {}),
    agentStateByPath,
    ...(raw.attentionRows === undefined ? {} : { attentionRows: raw.attentionRows.slice(0, PUBLISHED_ATTENTION_ROWS_CAP) }),
  };
}
