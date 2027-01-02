import type { LaneLifecycleState } from "../../lib/sidebarPersistence";
import type { LaneLifecycleAction } from "../../state/workspaceStore";

export type WorktreeRowActionId =
  | "open"
  | "reveal"
  | "checkpoints"
  | "copy-path"
  | "copy-branch"
  | "reset-agent-state"
  | "lane-pin-toggle"
  | "lane-activate"
  | "lane-settle"
  | "lane-snooze"
  | "lane-archive"
  | "delete";

export type WorktreeRowActionEntry = {
  readonly id: WorktreeRowActionId;
  readonly label: string;
  readonly enabled: boolean;
  readonly destructive?: boolean;
  readonly icon?: "reveal" | "refresh" | "trash";
  readonly separatorBefore?: boolean;
};

export type BuildWorktreeRowActionsInput = {
  readonly isRemote: boolean;
  readonly isPaired: boolean;
  readonly isDisabled: boolean;
  readonly hasBranch: boolean;
  readonly canResetAgentState: boolean;
  readonly canCheckpoints?: boolean;
  readonly canLaneAction: boolean;
  readonly laneState?: LaneLifecycleState | null;
  readonly canDelete: boolean;
  readonly deleteLabel: string;
  /** Desktop-only: file manager reveal is unavailable on remote/phone clients. */
  readonly includeReveal?: boolean;
  readonly revealLabel?: string;
  /** Phone wide-layout menu includes an explicit Open Worktree item. */
  readonly includeOpen?: boolean;
  /** Phone hides Delete entirely when the target cannot be deleted (e.g. main checkout). */
  readonly omitDeleteWhenDisabled?: boolean;
};

export function laneActivateLabel(laneState: LaneLifecycleState | null | undefined): string {
  if (laneState === "settled") return "Unsettle Row";
  if (laneState === "snoozed") return "Wake Row";
  return "Unarchive Row";
}

export function laneActionForRowActionId(
  id: WorktreeRowActionId,
  laneState: LaneLifecycleState | null | undefined,
): LaneLifecycleAction | null {
  switch (id) {
    case "lane-pin-toggle":
      return laneState === "pinned" ? "activate" : "pin";
    case "lane-activate":
      return "activate";
    case "lane-settle":
      return "settle";
    case "lane-snooze":
      return "snooze";
    case "lane-archive":
      return "archive";
    default:
      return null;
  }
}

/**
 * Pure, shared definition of worktree row actions used by both desktop (`WorktreeList`)
 * and phone (`RemoteSidebar`).
 */
export function buildWorktreeRowActions(input: BuildWorktreeRowActionsInput): WorktreeRowActionEntry[] {
  const entries: WorktreeRowActionEntry[] = [];

  if (input.includeOpen) {
    entries.push({
      id: "open",
      label: "Open Worktree",
      enabled: !input.isDisabled,
    });
  }

  if (input.includeReveal) {
    entries.push({
      id: "reveal",
      label: input.revealLabel ?? "Reveal in File Manager",
      enabled: !input.isRemote && !input.isDisabled,
      icon: "reveal",
    });
  }

  if (input.canCheckpoints) {
    entries.push({
      id: "checkpoints",
      label: "Checkpoints…",
      enabled: !input.isRemote && !input.isPaired && !input.isDisabled,
    });
  }

  entries.push({
    id: "copy-path",
    label: input.isRemote ? "Copy Remote Path" : "Copy Worktree Path",
    enabled: true,
  });

  if (input.hasBranch) {
    entries.push({
      id: "copy-branch",
      label: "Copy Branch Name",
      enabled: true,
    });
  }

  if (input.canResetAgentState) {
    entries.push({
      id: "reset-agent-state",
      label: "Reset Agent State",
      enabled: !input.isDisabled,
      icon: "refresh",
    });
  }

  if (input.canLaneAction) {
    const laneState = input.laneState;
    entries.push({
      id: "lane-pin-toggle",
      label: laneState === "pinned" ? "Unpin Row" : "Pin Row",
      enabled: !input.isDisabled,
      separatorBefore: true,
    });
    if (laneState === "settled" || laneState === "snoozed" || laneState === "archived") {
      entries.push({
        id: "lane-activate",
        label: laneActivateLabel(laneState),
        enabled: !input.isDisabled,
      });
    }
    entries.push({
      id: "lane-settle",
      label: "Settle Row",
      enabled: !input.isDisabled && laneState !== "settled",
    });
    entries.push({
      id: "lane-snooze",
      label: "Snooze Row for 24h",
      enabled: !input.isDisabled && laneState !== "snoozed",
    });
    entries.push({
      id: "lane-archive",
      label: "Archive Row",
      enabled: !input.isDisabled && laneState !== "archived",
    });
  }

  if (!input.isPaired && (!input.omitDeleteWhenDisabled || input.canDelete)) {
    entries.push({
      id: "delete",
      label: input.deleteLabel,
      enabled: input.canDelete && !input.isDisabled,
      destructive: true,
      icon: "trash",
      separatorBefore: true,
    });
  }

  return entries;
}
