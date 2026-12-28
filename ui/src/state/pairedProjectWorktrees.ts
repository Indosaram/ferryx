import { createPairedDaemonProjectAdapter, PairedOperationError } from "../lib/pairedDaemonProject";
import type { RegisteredProject, Worktree } from "../lib/types";
import { remoteHostStore, type HostEndpoint, type RemoteHostState } from "./remoteHostStore";

export type PairedWorktreeFreshness = {
  stale: boolean;
  offline: boolean;
  generation?: string | null;
  cachedAt?: number;
};

/** The host when this desktop can ask it for its project inventory right now, else null. */
export function readyPairedHost(state: RemoteHostState, hostId: string): HostEndpoint & { generation: string } | null {
  const host = state.hosts[hostId];
  if (state.machineFeaturesEnabled !== true || state.nativeStatus !== "ready" || !host?.online ||
      host.authStatus !== "paired" || host.grantScope !== "machine" || !host.generation) return null;
  return { ...host, generation: host.generation };
}

/** A missing/partial project inventory is not permission to erase cached rows; a complete one without the project is an error. */
export async function listPairedProjectWorktrees(project: RegisteredProject): Promise<Worktree[] | null> {
  if (project.target?.kind !== "pairedDaemon" || !project.remoteWorkspaceId) throw new Error("PAIRED_OWNER_REQUIRED");
  const host = readyPairedHost(remoteHostStore.getState(), project.target.hostId);
  if (!host) return null;
  const adapter = createPairedDaemonProjectAdapter({ hostId: host.hostId, generation: host.generation });
  // The relay tunnel loses ~1 in 3 body-bearing responses right after a daemon
  // handover (measured 5 OK / 8 FAIL in 13 probes). Backend spawn carries a
  // bounded resubmit for this exact class; the listing path must too, or one
  // lost response disables every sidebar row for the TTL. Do not retry TIMEOUT
  // here: the Rust transport already spent its full 30 s budget across mux
  // reprobe, redial, and legacy fallback, so repeating TIMEOUT freezes the UI.
  const retryable = (error: unknown): boolean =>
    error instanceof PairedOperationError &&
    ["PAIRED_HOST_INVALID_RESPONSE", "PAIRED_HOST_UNAVAILABLE"].includes(error.code);
  let attempts = 0;
  for (;;) {
    try {
      await adapter.capabilities();
      const inventory = await adapter.projects();
      const metadata = inventory.projects.find(row => row.workspaceId === project.workspaceId);
      if (!metadata && inventory.completeness === "complete" && !inventory.unavailableWorkspaceIds.includes(project.workspaceId)) {
        throw Object.assign(new PairedOperationError("PROJECT_NOT_FOUND"),
          { message: `${host.name} has no project "${project.remoteWorkspaceId}". It may have been removed there.` });
      }
      if (inventory.unavailableWorkspaceIds.includes(project.workspaceId) || !metadata || metadata.availability !== "ready") return null;
      const result = await adapter.worktrees(project.remoteWorkspaceId);
      if (remoteHostStore.getState().hosts[host.hostId]?.generation !== host.generation) return null;
      return result.worktrees.map(row => {
        if (row.workspaceId !== project.remoteWorkspaceId) throw new PairedOperationError("CROSS_HOST_RESULT");
        return { ...row, workspaceId: project.workspaceId };
      });
    } catch (error) {
      attempts += 1;
      if (attempts > 2 || !retryable(error)) throw error;
      await new Promise(resolve => setTimeout(resolve, 300 * attempts));
    }
  }
}
