import { toast } from "sonner";

import { isExternalWorktreePromptMuted, setExternalWorktreePromptMuted } from "../lib/externalWorktrees";
import { copyTextToClipboard } from "../lib/clipboard";
import { openContextMenu, type NativeMenuEntry } from "../lib/contextMenu";
import { revealPath, type RegisteredProject, type WorkspaceAction } from "../lib/tauri";
import { toastError } from "../lib/toastError";
import { actionCategoryLabel } from "../lib/workspaceActions";
import { buildProjectRowActions } from "./sidebar/projectRowActions";
import { fileManagerActionLabel } from "./WorktreeList";

const WORKSPACE_ACTION_MENU_PREFIX = "workspace-action:";

export type ProjectMenuActions = {
  readonly onCreateWorktree?: () => void;
  readonly onManageDisk?: () => void;
  readonly onOpenHistory?: () => void;
  readonly onHandOffWorkspaceGroup?: () => void;
  readonly onRemoveProject?: () => void;
  readonly workspaceActions?: readonly WorkspaceAction[];
  readonly onRunWorkspaceAction?: (action: WorkspaceAction) => void;
};

/** Opens the desktop-native project context menu; the returned signal owner aborts a stale one. */
export function openProjectMenu(
  project: RegisteredProject,
  position: { x: number; y: number },
  actions: ProjectMenuActions,
  signal: AbortSignal,
) {
  const paired = project.target?.kind === "pairedDaemon";
  const remote = Boolean(project.target && project.target.kind !== "local");
  const promptMuted = !remote && isExternalWorktreePromptMuted(project.workspaceId);
  const shared = buildProjectRowActions({ copyPath: true, addWorktree: project.gitRoot !== null, remove: Boolean(actions.onRemoveProject) });
  const workspaceActions = !remote && actions.onRunWorkspaceAction ? (actions.workspaceActions ?? []) : [];
  const workspaceActionsEntry: NativeMenuEntry[] =
    workspaceActions.length > 0
      ? [
          {
            kind: "submenu",
            label: "Workspace Actions",
            items: workspaceActions.map((action) => ({
              kind: "item",
              id: `${WORKSPACE_ACTION_MENU_PREFIX}${action.id}`,
              label:
                action.category === "custom"
                  ? action.label
                  : `${action.label} (${actionCategoryLabel(action.category)})`,
            })),
          },
        ]
      : [];
  const items: NativeMenuEntry[] = [
    { kind: "item", ...shared["add-worktree"], icon: "add" },
    ...workspaceActionsEntry,
    { kind: "item", id: "manage-disk", label: "Manage Worktree Disk…", enabled: !remote && project.gitRoot !== null, icon: "disk" },
    ...(actions.onHandOffWorkspaceGroup
      ? [{
          kind: "item" as const,
          id: "handoff-workspace-group",
          label: "Hand Off Workspace Group…",
          enabled: project.gitRoot !== null,
        }]
      : []),
    {
      kind: "item",
      id: "toggle-external-prompt",
      label: promptMuted ? "Ask About Outside Worktrees on Launch" : "Don't Ask About Outside Worktrees",
      enabled: !remote && project.gitRoot !== null,
    },
    { kind: "item", id: "past-conversations", label: "Past Conversations…", enabled: Boolean(actions.onOpenHistory), icon: "history" },
    {
      kind: "item",
      id: "reveal",
      label: paired ? "Local reveal unavailable on paired machine" : remote ? "Local reveal unavailable over SSH" : fileManagerActionLabel(),
      enabled: !remote,
      icon: "reveal",
    },
    { kind: "item", ...shared["copy-path"] },
    { kind: "separator" },
    { kind: "item", ...shared.remove, icon: "trash" },
  ];
  void openContextMenu(
    "cmd_native_sidebar_context_menu",
    items,
    position,
    (id) => {
      if (id === "add-worktree") actions.onCreateWorktree?.();
      else if (id.startsWith(WORKSPACE_ACTION_MENU_PREFIX)) {
        const actionId = id.slice(WORKSPACE_ACTION_MENU_PREFIX.length);
        const target = workspaceActions.find((candidate) => candidate.id === actionId);
        if (target) actions.onRunWorkspaceAction?.(target);
      } else if (id === "manage-disk") actions.onManageDisk?.();
      else if (id === "handoff-workspace-group") actions.onHandOffWorkspaceGroup?.();
      else if (id === "toggle-external-prompt" && !remote) setExternalWorktreePromptMuted(project.workspaceId, !promptMuted);
      else if (id === "past-conversations") actions.onOpenHistory?.();
      else if (id === "reveal" && !remote) {
        revealPath(project.repoRoot).catch((err: unknown) => {
          toastError(err, "Couldn't open that folder.");
        });
      } else if (id === "copy-path") {
        void copyTextToClipboard(project.repoRoot).then((ok) => {
          if (ok) toast.success("Path copied to clipboard");
          else toast.error("Failed to copy to clipboard");
        });
      } else if (id === "remove") actions.onRemoveProject?.();
    },
    { signal, ariaLabel: `Project actions for ${project.workspaceId}` },
  ).catch((error: unknown) => console.warn("Could not open native project menu", error));
}
