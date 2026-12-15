import { GitBranch } from "lucide-react";
import { useSyncExternalStore } from "react";

import { cn } from "../../lib/cn";
import { useSshHosts } from "../../lib/sshHosts";
import type { RegisteredProject } from "../../lib/tauri";
import type { Worktree } from "../../lib/types";
import { remoteHostStore } from "../../state/remoteHostStore";
import { projectDisplayLabel, projectHostLabel, worktreeLabel } from "./sidebarLabels";

type WorkspaceContextChipProps = {
  readonly project: RegisteredProject;
  readonly worktree: Worktree;
  readonly className?: string;
};

/** Names the project and worktree on screen, as the sidebar tree does. A label, never a tab. */
export function WorkspaceContextChip({ project, worktree, className }: WorkspaceContextChipProps) {
  const { hosts } = useSshHosts();
  const remoteState = useSyncExternalStore(remoteHostStore.subscribe, remoteHostStore.getState);
  // Away from the tree's grouping, a remote project always names its host.
  const projectLabel = projectDisplayLabel(project, projectHostLabel(project, { hosts, remoteState }), true);
  return (
    <div
      data-testid="workspace-context-chip"
      title={worktree.path}
      className={cn("flex h-5 min-w-0 max-w-full items-center gap-1.5 rounded-full bg-muted px-2 text-[11px]", className)}
    >
      <span className="max-w-[60%] shrink-0 truncate font-semibold text-foreground">{projectLabel}</span>
      <GitBranch aria-hidden="true" className="size-3 shrink-0 text-muted-foreground" />
      <span className="min-w-0 truncate text-muted-foreground">{worktreeLabel(worktree)}</span>
    </div>
  );
}
