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

type PairedProjectAdapter = ReturnType<typeof createPairedDaemonProjectAdapter>;
type HostProjectInventory = {
  adapter: PairedProjectAdapter;
  inventory: Awaited<ReturnType<PairedProjectAdapter["projects"]>>;
};

// Coalesce concurrent host inventory probes (projects) and identical per-project
// worktree reads for the same (hostId, generation) while in flight so parallel
// sidebar/runtime refreshes do not fan out N×(projects+worktrees) against one
// paired daemon. Entries are removed on settle so retries and later reads always
// observe fresh host state.
const inFlightHostInventory = new Map<string, Promise<HostProjectInventory>>();
const inFlightProjectWorktrees = new Map<string, Promise<Worktree[] | null>>();

function loadHostProjectInventory(host: HostEndpoint & { generation: string }): Promise<HostProjectInventory> {
  const key = `${host.hostId}\0${host.generation}`;
  const existing = inFlightHostInventory.get(key);
  if (existing) return existing;
  const promise = (async () => {
    const adapter = createPairedDaemonProjectAdapter({ hostId: host.hostId, generation: host.generation });
    const inventory = await adapter.projects();
    return { adapter, inventory };
  })().finally(() => {
    if (inFlightHostInventory.get(key) === promise) {
      inFlightHostInventory.delete(key);
    }
  });
  inFlightHostInventory.set(key, promise);
  return promise;
}

/** A missing/partial project inventory is not permission to erase cached rows; a complete one without the project is an error. */
export async function listPairedProjectWorktrees(project: RegisteredProject): Promise<Worktree[] | null> {
  if (project.target?.kind !== "pairedDaemon" || !project.remoteWorkspaceId) throw new Error("PAIRED_OWNER_REQUIRED");
  const host = readyPairedHost(remoteHostStore.getState(), project.target.hostId);
  if (!host) return null;
  const remoteWorkspaceId = project.remoteWorkspaceId;
  const requestKey = `${host.hostId}\0${host.generation}\0${project.workspaceId}\0${remoteWorkspaceId}`;
  const existing = inFlightProjectWorktrees.get(requestKey);
  if (existing) return existing;

  // The relay tunnel loses ~1 in 3 body-bearing responses right after a daemon
  // handover (measured 5 OK / 8 FAIL in 13 probes), and older paired daemons can
  // also answer STALE_REVISION when a concurrent catalog revision overlaps GET /projects.
  // Backend spawn carries a bounded resubmit for this exact class; the listing path must
  // too, or one transient refusal disables every sidebar row for the TTL. Do not retry
  // TIMEOUT here: the Rust transport already spent its full 30 s budget across mux
  // reprobe, redial, and legacy fallback, so repeating TIMEOUT freezes the UI.
  const retryable = (error: unknown): boolean =>
    typeof PairedOperationError === "function" &&
    error instanceof PairedOperationError &&
    ["PAIRED_HOST_INVALID_RESPONSE", "PAIRED_HOST_UNAVAILABLE", "STALE_REVISION"].includes(error.code);

  const promise = (async () => {
    let attempts = 0;
    for (;;) {
      const currentHost = readyPairedHost(remoteHostStore.getState(), project.target.hostId);
      if (!currentHost || currentHost.generation !== host.generation) return null;
      try {
        const { adapter, inventory } = await loadHostProjectInventory(currentHost);
        const metadata = inventory.projects.find(row => row.workspaceId === project.workspaceId);
        if (!metadata && inventory.completeness === "complete" && !inventory.unavailableWorkspaceIds.includes(project.workspaceId)) {
          throw Object.assign(new PairedOperationError("PROJECT_NOT_FOUND"),
            { message: `${currentHost.name} has no project "${remoteWorkspaceId}". It may have been removed there.` });
        }
        if (inventory.unavailableWorkspaceIds.includes(project.workspaceId) || !metadata || metadata.availability !== "ready") return null;
        const result = await adapter.worktrees(remoteWorkspaceId);
        if (remoteHostStore.getState().hosts[host.hostId]?.generation !== host.generation) return null;
        return result.worktrees.map(row => {
          if (row.workspaceId !== remoteWorkspaceId) throw new PairedOperationError("CROSS_HOST_RESULT");
          return { ...row, workspaceId: project.workspaceId };
        });
      } catch (error) {
        // A host generation bump mid-flight (or during backoff) supersedes this read cleanly.
        const latestHost = remoteHostStore.getState().hosts[host.hostId];
        if (
          typeof PairedOperationError === "function" &&
          error instanceof PairedOperationError &&
          error.code === "STALE_HOST_GENERATION" &&
          latestHost?.generation !== host.generation
        ) {
          return null;
        }
        attempts += 1;
        if (attempts > 2 || !retryable(error)) throw error;
        await new Promise(resolve => setTimeout(resolve, 300 * attempts));
      }
    }
  })().finally(() => {
    if (inFlightProjectWorktrees.get(requestKey) === promise) {
      inFlightProjectWorktrees.delete(requestKey);
    }
  });
  inFlightProjectWorktrees.set(requestKey, promise);
  return promise;
}
