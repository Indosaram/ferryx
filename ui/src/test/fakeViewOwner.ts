import type { WorkspaceView } from "../lib/workspaceView";
import type { ViewChange, ViewOwner, WorkspaceViewStore, WorkspaceViewTransport } from "../state/workspaceViewSync";

/** One owner daemon's view document with the real compare-and-set and long-poll rules. */
export function createFakeViewOwner(workspaceId: string, initial: Partial<WorkspaceView> = {}) {
  let view: WorkspaceView = { workspaceId, revision: 0, worktreeOrder: [], marks: [], ...initial };
  const waiters = new Set<() => void>();
  const writes: ViewChange[] = [];
  const commit = (next: Omit<WorkspaceView, "revision">) => {
    view = { ...next, revision: view.revision + 1 };
    for (const wake of [...waiters]) wake();
    waiters.clear();
  };
  const transport: WorkspaceViewTransport = {
    read: (afterRevision) => new Promise((resolve) => {
      if (afterRevision !== view.revision) resolve(view);
      else waiters.add(() => resolve(view));
    }),
    write: async (baseRevision, change) => {
      if (baseRevision !== view.revision) return { view, conflict: true };
      writes.push(change);
      commit({
        ...view,
        ...(change.worktreeOrder ? { worktreeOrder: change.worktreeOrder } : {}),
        marks: view.marks.map((mark) =>
          change.read.some((read) => read.leafId === mark.leafId && read.episodeId === mark.episodeId)
            ? { ...mark, readAt: 1 }
            : mark),
      });
      return { view, conflict: false };
    },
  };
  return {
    writes,
    get view() {
      return view;
    },
    /** A change made by the owner itself, such as a new mark. */
    change: (patch: Partial<WorkspaceView>) => commit({ ...view, ...patch }),
    owner: { workspaceId, ownerKey: "fake", connect: () => transport } satisfies ViewOwner,
  };
}

/** Resolves on the first store snapshot that satisfies `predicate`. */
export function whenViews(store: WorkspaceViewStore, predicate: () => boolean): Promise<void> {
  return new Promise((resolve, reject) => {
    if (predicate()) return resolve();
    const timeout = setTimeout(() => {
      unsubscribe();
      reject(new Error("workspace view did not reach the expected state"));
    }, 2_000);
    const unsubscribe = store.subscribe(() => {
      if (!predicate()) return;
      clearTimeout(timeout);
      unsubscribe();
      resolve();
    });
  });
}
