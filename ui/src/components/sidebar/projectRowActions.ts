export type ProjectRowActionId = "copy-path" | "add-worktree" | "remove";

export type ProjectRowActionEntry = {
  readonly id: ProjectRowActionId;
  readonly label: string;
  readonly enabled: boolean;
  readonly destructive?: boolean;
};

/** The project actions every sidebar offers; each client decides which of them it can carry out. */
export function buildProjectRowActions(can: {
  readonly copyPath: boolean;
  readonly addWorktree: boolean;
  readonly remove: boolean;
}): Readonly<Record<ProjectRowActionId, ProjectRowActionEntry>> {
  return {
    "copy-path": { id: "copy-path", label: "Copy Project Path", enabled: can.copyPath },
    "add-worktree": { id: "add-worktree", label: "Add Worktree", enabled: can.addWorktree },
    remove: { id: "remove", label: "Remove Project", enabled: can.remove, destructive: true },
  };
}
