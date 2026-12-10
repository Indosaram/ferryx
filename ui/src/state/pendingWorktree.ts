import { useCallback, useRef, useState } from "react";
import type { RegisteredProject } from "../lib/tauri";
import type { Worktree } from "../lib/types";

/** A worktree just created in a non-active project: its owner (for the setup step) and agent. */
export interface PendingWorktreeAgent {
  path: string;
  agentId: string | null;
  owner: RegisteredProject;
}

/**
 * The worktree to open once a project switch lands, plus the owner and agent chosen for it in
 * the Add Worktree dialog. Clearing the pending path also drops them, so a later selection of
 * the same path cannot run a stale setup step or launch a stale choice.
 */
export function usePendingWorktree() {
  const [pendingWorktree, setPendingWorktree] = useState<Worktree | null>(null);
  const pendingWorktreeAgentRef = useRef<PendingWorktreeAgent | null>(null);
  const setPendingWorktreePath = useCallback((path: string | null) => {
    if (path === null) {
      pendingWorktreeAgentRef.current = null;
      setPendingWorktree(null);
    } else {
      setPendingWorktree((current) =>
        current?.path === path
          ? current
          : { path, head: "", branch: null, bare: false, detached: false, locked: null, prunable: null },
      );
    }
  }, []);
  return { pendingWorktree, setPendingWorktree, pendingWorktreeAgentRef, setPendingWorktreePath };
}
