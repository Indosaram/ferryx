import { useEffect, useMemo, useRef, useState, useSyncExternalStore } from "react";

import {
  listWorktrees as defaultListWorktrees,
  onWorktreeChanged as defaultOnWorktreeChanged,
  registerProject as defaultRegisterProject,
} from "../lib/tauri";
import { machineLossCount, machineRefusalCount, noteMachineAnswered, noteMachineFailure, onMachineReturned, sshMachineKey } from "../lib/machineContact";
import type { RegisteredProject, Worktree, WorktreeChangedPayload } from "../lib/types";
import { switchDebug } from "../lib/switchDebug";
import { projectRootWorktree as plainRootWorktree, sshProjectWorktrees } from "../lib/projectIdentity";
import { getWorkspaceSnapshot } from "./workspaceSnapshotCache";
import { deletedWorktreeSessions, deletionIds } from "./deletedWorktrees";
import { isRecordedEnded } from "./ownerHeldSessions";
import { canonicalPath, shownPanes } from "./shownPanes";
import { listPairedProjectWorktrees } from "./pairedProjectWorktrees";
import { remoteHostStore } from "./remoteHostStore";
import { updateListingFailures, worktreeListingFailureStore } from "./worktreeListingFailures";
import { isAccountPlaceholderWorkspaceId } from "../lib/effectiveProjects";

/** The root of a project whose git state is not known stands in for a listing, never against one. */
const keepsListedRows = (isRootAlone: boolean, held: readonly unknown[] | undefined): boolean =>
  isRootAlone && (held?.length ?? 0) > 1;

export type WorktreeFreshness = {
  stale: boolean;
  offline: boolean;
  generation?: string | null;
  cachedAt?: number;
};


export type InactiveProjectWorktreeServices = {
  registerProject: (request: { workspaceId: string; repoPath: string; isListed: true }) => Promise<RegisteredProject>;
  listWorktrees: (workspaceId: string) => Promise<Worktree[]>;
  onWorktreeChanged?: (handler: (payload: WorktreeChangedPayload) => void) => Promise<() => void>;
};

const defaultServices: InactiveProjectWorktreeServices = {
  registerProject: defaultRegisterProject,
  listWorktrees: defaultListWorktrees,
  onWorktreeChanged: defaultOnWorktreeChanged,
};

/**
 * A listing plus the rows it leaves out whose panes are not known to have ended. The open project
 * keeps those rows, so they must not vanish when another project is opened; opening this one again
 * asks its machine and settles them.
 */
function withHeldRows(workspaceId: string, listed: readonly Worktree[]): Worktree[] {
  const snapshot = getWorkspaceSnapshot(workspaceId);
  if (!snapshot?.worktrees || !snapshot.sessions) return [...listed];
  const listedPaths = new Set(listed.map((row) => canonicalPath(row.path)));
  const deleted = deletedWorktreeSessions(workspaceId);
  const held = new Set(shownPanes(snapshot)
    .filter(({ session }) => !isRecordedEnded(session, workspaceId) && !deletionIds(session).some((id) => deleted.has(id)))
    .map(({ worktreePath }) => canonicalPath(worktreePath)));
  return [...listed, ...snapshot.worktrees.filter((row) => !listedPaths.has(canonicalPath(row.path)) && held.has(canonicalPath(row.path)))];
}

/** Lists an SSH project and records what the answer, or its absence, says about the machine. */
async function listSshProject(
  services: InactiveProjectWorktreeServices,
  project: RegisteredProject,
  hostId: string,
): Promise<{ worktrees: Worktree[] } | { error: unknown }> {
  const key = sshMachineKey(hostId);
  const lossCount = machineLossCount(key);
  const refusalCount = machineRefusalCount(key);
  try {
    const listed = await services.listWorktrees(project.workspaceId);
    noteMachineAnswered(key, lossCount, refusalCount);
    return { worktrees: sshProjectWorktrees(project, listed) };
  } catch (error) {
    switchDebug("inactive-worktrees.error", { workspaceId: project.workspaceId, error: String(error) });
    noteMachineFailure(key, error, lossCount);
    return { error };
  }
}

function describeListingError(error: unknown): string {
  if (error && typeof error === "object" && typeof (error as { message?: unknown }).message === "string") {
    return (error as { message: string }).message;
  }
  return String(error);
}

/**
 * The workspace store only holds the active project's worktrees, so sidebar rows
 * for every other registered project would render an empty list. This lists them
 * separately, registering each workspace first because listing an unregistered
 * workspace fails with WORKSPACE_NOT_FOUND.
 */
export function useInactiveProjectWorktrees(
  projects: RegisteredProject[],
  activeProjectId: string,
  activeWorktrees: Worktree[] = [],
  services: InactiveProjectWorktreeServices = defaultServices,
  onRegistered?: (project: RegisteredProject) => void,
): Record<string, Worktree[]> {
  const [worktreesByProject, setWorktreesByProject] = useState<Record<string, Worktree[]>>(() => {
    const initial: Record<string, Worktree[]> = {};
    for (const project of projects) {
      if (project.workspaceId === activeProjectId && activeWorktrees.length > 0) {
        initial[project.workspaceId] = activeWorktrees;
        continue;
      }
      const snapshot = getWorkspaceSnapshot(project.workspaceId);
      if (snapshot && snapshot.worktrees && snapshot.worktrees.length > 0) {
        initial[project.workspaceId] = snapshot.worktrees;
      }
    }
    return initial;
  });

  useEffect(() => {
    if (activeProjectId && activeWorktrees.length > 0) {
      setWorktreesByProject((current) => {
        if (current[activeProjectId] === activeWorktrees) return current;
        return { ...current, [activeProjectId]: activeWorktrees };
      });
    }
  }, [activeProjectId, activeWorktrees]);

  const remoteState = useSyncExternalStore(remoteHostStore.subscribe, remoteHostStore.getState);
  const pairedRefreshKey = useMemo(
    () =>
      JSON.stringify(
        projects
          .filter((project) => project.target?.kind === "pairedDaemon")
          .map((project) => {
            const host = project.target?.kind === "pairedDaemon" ? remoteState.hosts[project.target.hostId] : undefined;
            return [
              project.workspaceId,
              host?.generation,
              host?.online,
              host?.authStatus,
              remoteState.nativeStatus,
              remoteState.machineFeaturesEnabled,
            ];
          }),
      ),
    [projects, remoteState.hosts, remoteState.machineFeaturesEnabled, remoteState.nativeStatus],
  );
  const inactiveTargets = useMemo(
    () => projects.filter((project) => project.workspaceId !== activeProjectId || project.target?.kind === "pairedDaemon"),
    [projects, activeProjectId],
  );
  const inactiveKey = useMemo(
    () =>
      JSON.stringify(
        inactiveTargets.map(({ workspaceId, repoRoot, gitRoot, target }) => ({
          workspaceId,
          repoRoot,
          gitRoot,
          target,
        })),
      ),
    [inactiveTargets],
  );
  const onRegisteredRef = useRef(onRegistered);
  onRegisteredRef.current = onRegistered;

  const lastAuthoritativeGenRef = useRef<Record<string, string | null>>({});
  // Deletions of an inactive project's worktree (sidebar trash icon, another
  // desktop, remote client) arrive as backend `worktree_changed` events. The
  // active workspace refreshes itself, so this hook only needs to re-list the
  // affected inactive project — otherwise its deleted row lingers in the
  // sidebar as stale and still actionable.
  const inactiveTargetsRef = useRef<RegisteredProject[]>([]);
  inactiveTargetsRef.current = inactiveTargets;
  const servicesRef = useRef(services);
  servicesRef.current = services;

  useEffect(() => {
    const subscribe = servicesRef.current.onWorktreeChanged;
    if (!subscribe) return;
    let cancelled = false;
    const unlistenPromise = subscribe((payload: WorktreeChangedPayload) => {
      const workspaceId = payload.workspaceId;
      const target = inactiveTargetsRef.current.find((project) => project.workspaceId === workspaceId);
      if (!target) return;

      if (target.target?.kind === "pairedDaemon") {
        const pairedTarget = target.target;
        const handleRelistStaleTransition = () => {
          setWorktreesByProject((current) => {
            const existing = current[workspaceId];
            if (!existing || existing.length === 0) return current;
            const host = remoteHostStore.getState().hosts[pairedTarget.hostId];
            const isOffline = host ? !host.online : true;
            const cachedGen = lastAuthoritativeGenRef.current[workspaceId] ?? host?.generation ?? existing[0]?.freshness?.generation ?? null;
            const cachedAt = existing[0]?.freshness?.cachedAt ?? Date.now();
            const staleRows: Worktree[] = existing.map((row) => ({
              ...row,
              stale: true,
              offline: isOffline,
              disabled: true,
              hostSummary: isOffline ? "Offline (stale)" : "Stale",
              freshness: {
                stale: true,
                offline: isOffline,
                generation: cachedGen,
                cachedAt,
              },
            }));

            return { ...current, [workspaceId]: staleRows };
          });
        };

        void listPairedProjectWorktrees(target).then((listed) => {
          if (cancelled) return;
          if (listed !== null) {
            const host = remoteHostStore.getState().hosts[pairedTarget.hostId];
            lastAuthoritativeGenRef.current[workspaceId] = host?.generation ?? null;
            setWorktreesByProject((current) => ({ ...current, [workspaceId]: withHeldRows(workspaceId, listed) }));
          } else {
            handleRelistStaleTransition();
          }
        }).catch((error) => {
          switchDebug("inactive-worktrees.relist.error", { workspaceId, error: String(error) });
          if (!cancelled) {
            handleRelistStaleTransition();
          }
        });
        return;
      }
      const isSsh = target.target?.kind === "ssh";
      if (!isSsh) {
        // Rescan-emitted `created`/`updated` events carry worktrees the sidebar
        // does not know about yet, so they must trigger a re-list too; only
        // dirty-state noise is ignored.
        if (
          payload.kind !== "created" &&
          payload.kind !== "updated" &&
          payload.kind !== "deleted" &&
          payload.kind !== "destructivelyDeleted" &&
          payload.kind !== "pruned"
        ) {
          return;
        }
      }
      switchDebug("inactive-worktrees.relist", { workspaceId, kind: payload.kind });
      void servicesRef.current
        .listWorktrees(workspaceId)
        .then((listed) => {
          if (cancelled) return;
          const worktrees = target?.target?.kind === "ssh"
            ? sshProjectWorktrees(target, listed)
            : !target || listed.length > 0 || target.gitRoot !== null ? listed : [plainRootWorktree(target)];
          const isRootAlone = listed.length === 0 && target.gitRoot === null;
          setWorktreesByProject((current) => keepsListedRows(isRootAlone, current[workspaceId])
            ? current
            : { ...current, [workspaceId]: withHeldRows(workspaceId, worktrees) });
        })
        .catch((error: unknown) => {
          switchDebug("inactive-worktrees.relist.error", {
            workspaceId,
            error: String(error),
          });
        });
    });
    return () => {
      cancelled = true;
      void Promise.resolve(unlistenPromise)
        .then((unlisten) => unlisten?.())
        .catch(() => undefined);
    };
  }, []);

  useEffect(() => {
    if (inactiveTargetsRef.current.length === 0) {
      switchDebug("inactive-worktrees.cleared", {
        activeProjectId,
      });
      return;
    }

    let cancelled = false;
    const targets = inactiveTargetsRef.current;
    switchDebug("inactive-worktrees.load.start", {
      activeProjectId,
      targetWorkspaceIds: targets.map((project) => project.workspaceId),
    });

    void (async () => {
      const listingFailures: Array<{ project: RegisteredProject; error: unknown }> = [];
      const listedIds: string[] = [];
      const unlistedIds = new Set<string>();
      const resolved = await Promise.all(
        targets.map(async (project) => {
          // An account entry this desktop cannot open has nothing to list; its row carries the reason.
          if (isAccountPlaceholderWorkspaceId(project.workspaceId)) return [project.workspaceId, null] as const;
          if (project.target?.kind === "pairedDaemon") {
            try {
              const listed = await listPairedProjectWorktrees(project);
              return [project.workspaceId, listed] as const;
            } catch (error) {
              switchDebug("inactive-worktrees.error", { workspaceId: project.workspaceId, error: String(error) });
              return [project.workspaceId, null] as const;
            }
          }
          // Inactive SSH targets skip local project registration, but git-backed
          // SSH projects still list their remote worktrees on initial load.
          if (project.target?.kind === "ssh") {
            if (project.gitRoot === null) {
              unlistedIds.add(project.workspaceId);
              return [project.workspaceId, [plainRootWorktree(project)]] as const;
            }
            const outcome = await listSshProject(services, project, project.target.hostId);
            if ("error" in outcome) {
              listingFailures.push({ project, error: outcome.error });
              return [project.workspaceId, null] as const;
            }
            listedIds.push(project.workspaceId);
            return [project.workspaceId, outcome.worktrees] as const;
          }
          let registrationSucceeded = false;
          try {
            // A rejection means this ID is bound to a different root, so listing
            // would report another repository's worktrees under this project.
            const registered = await services.registerProject({
              workspaceId: project.workspaceId,
              repoPath: project.repoRoot,
              isListed: true,
            });
            registrationSucceeded = true;
            if (!cancelled) onRegisteredRef.current?.(registered);
            switchDebug("inactive-worktrees.registered", {
              requestedWorkspaceId: project.workspaceId,
              registeredWorkspaceId: registered.workspaceId,
            });
            const listed = await services.listWorktrees(project.workspaceId);
            const isListed = listed.length > 0 || project.gitRoot !== null;
            if (!isListed) unlistedIds.add(project.workspaceId);
            const worktrees = isListed ? listed : [plainRootWorktree(project)];
            switchDebug("inactive-worktrees.listed", {
              workspaceId: project.workspaceId,
              listedCount: listed.length,
              resolvedCount: worktrees.length,
              paths: worktrees.map((worktree) => worktree.path),
            });
            listedIds.push(project.workspaceId);
            return [project.workspaceId, worktrees] as const;
          } catch (error) {
            switchDebug("inactive-worktrees.error", {
              workspaceId: project.workspaceId,
              error: String(error),
            });
            if (registrationSucceeded) listingFailures.push({ project, error });
            return [project.workspaceId, null] as const;
          }
        }),
      );
      if (cancelled) {
        switchDebug("inactive-worktrees.load.ignored", {
          activeProjectId,
        });
        return;
      }
      // Projects that left the inactive set (now active, or removed) are no
      // longer listed here, so their failure badge must not linger.
      const targetIds = new Set(targets.map((project) => project.workspaceId));
      updateListingFailures((current) => {
        const next: Record<string, string> = {};
        for (const [id, message] of Object.entries(current)) {
          // Placeholder reasons belong to the account list, which keeps them current itself.
          if ((targetIds.has(id) && !listedIds.includes(id)) || isAccountPlaceholderWorkspaceId(id)) next[id] = message;
        }
        for (const { project, error } of listingFailures) next[project.workspaceId] = describeListingError(error);
        const unchanged = Object.keys(next).length === Object.keys(current).length &&
          Object.entries(next).every(([id, message]) => current[id] === message);
        return unchanged ? current : next;
      });
      switchDebug("inactive-worktrees.load.complete", {
        activeProjectId,
        workspaceIds: resolved.map(([workspaceId]) => workspaceId),
      });
      setWorktreesByProject((current) => ({
        ...current,
        ...Object.fromEntries(resolved.flatMap(([id, rows]) => {
          const project = targets.find(target => target.workspaceId === id);
          if (keepsListedRows(unlistedIds.has(id), current[id])) return [];
          if (rows !== null) {
            if (project?.target?.kind === "pairedDaemon") {
              const host = remoteHostStore.getState().hosts[project.target.hostId];
              lastAuthoritativeGenRef.current[id] = host?.generation ?? null;
            }
            return [[id, withHeldRows(id, rows)]];
          }
          if (project?.target?.kind === "pairedDaemon") {
            const existing = current[id];
            if (existing && existing.length > 0) {
              const host = remoteHostStore.getState().hosts[project.target.hostId];
              const isOffline = host ? !host.online : true;
              const cachedGen = lastAuthoritativeGenRef.current[id] ?? host?.generation ?? existing[0]?.freshness?.generation ?? null;
              const cachedAt = existing[0]?.freshness?.cachedAt ?? Date.now();
              const staleRows: Worktree[] = existing.map(row => ({
                ...row,
                stale: true,
                offline: isOffline,
                disabled: true,
                hostSummary: isOffline ? "Offline (stale)" : "Stale",
                freshness: {
                  stale: true,
                  offline: isOffline,
                  generation: cachedGen,
                  cachedAt,
                },
              }));

              return [[id, staleRows]];
            }
          }
          // Preserve existing data on error. Keep the legacy local empty-cache
          // shape only when this workspace has never produced any rows.
          return !current[id] && (!project?.target || project.target.kind === "local") ? [[id, []]] : [];
        })),
      }));
    })();

    return () => {
      cancelled = true;
      switchDebug("inactive-worktrees.load.cancel", {
        activeProjectId,
      });
    };
  }, [activeProjectId, inactiveKey, pairedRefreshKey, services]);

  // A failed SSH listing is asked again when its machine answers something else, or when the user
  // comes back to the window: nothing announces that a machine or its git is back.
  useEffect(() => {
    let stopped = false;
    const asking = new Set<string>();
    const askAgain = (returnedKey: string | null) => {
      for (const project of inactiveTargetsRef.current) {
        const { workspaceId, target } = project;
        if (target?.kind !== "ssh" || asking.has(workspaceId)) continue;
        const key = sshMachineKey(target.hostId);
        if ((returnedKey !== null && key !== returnedKey) || !worktreeListingFailureStore.getState()[workspaceId]) continue;
        asking.add(workspaceId);
        void listSshProject(servicesRef.current, project, target.hostId).then((outcome) => {
          if (stopped) return;
          if ("error" in outcome) {
            const message = describeListingError(outcome.error);
            updateListingFailures((current) => current[workspaceId] === message ? current : { ...current, [workspaceId]: message });
            return;
          }
          updateListingFailures((current) => Object.fromEntries(Object.entries(current).filter(([id]) => id !== workspaceId)));
          setWorktreesByProject((current) => ({ ...current, [workspaceId]: withHeldRows(workspaceId, outcome.worktrees) }));
        }).finally(() => asking.delete(workspaceId));
      }
    };
    const onFocus = () => askAgain(null);
    const stopReturned = onMachineReturned(askAgain);
    window.addEventListener("focus", onFocus);
    return () => {
      stopped = true;
      stopReturned();
      window.removeEventListener("focus", onFocus);
    };
  }, []);

  return worktreesByProject;
}
