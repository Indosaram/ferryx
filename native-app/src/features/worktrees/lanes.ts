// Pinning a worktree and putting it away. The list changes at once; the computer hears of it when the
// time to undo is over or the app leaves the screen, and then its answer is what counts.
import type { AppStatePort, Clock } from "../../connection/types";
import { LANE_LIFECYCLE_UNDO_MS, type LaneAction, type LaneState, type WorktreeModel, type WorktreeNode } from "./shared";

export type LaneTarget = { readonly machineId: string; readonly node: WorktreeNode };
export type Written = { readonly state: LaneState; readonly revision: number };
/** What the undo bar shows. */
export type LaneNotice = { readonly key: string; readonly label: string; readonly action: LaneAction };

const STATE_AFTER: Readonly<Record<LaneAction, LaneState>> = { pin: "pinned", settle: "settled", snooze: "snoozed", archive: "archived", activate: "active" };

export type LanePorts = {
  readonly clock: Clock;
  readonly app: AppStatePort;
  /** Tells the computer, and resolves with what it stored; null when it refused. The caller reports a refusal. */
  write(target: LaneTarget, action: LaneAction, expectedRevision: number | undefined): Promise<Written | null>;
  onChange(machineId: string): void;
};

const keyOf = ({ machineId, node }: LaneTarget) => `${machineId}\0${node.lifecycleKey}`;

export function createLanes({ clock, app, write, onChange }: LanePorts) {
  const pending = new Map<string, { target: LaneTarget; state: LaneState; commit: () => void; cancel: () => void }>();
  const written = new Map<string, Written>();
  const queue = new Map<string, Promise<number | undefined>>();
  let notice: LaneNotice | null = null;

  function drop(key: string): void {
    const entry = pending.get(key);
    if (!entry) return;
    entry.cancel();
    pending.delete(key);
    if (notice?.key === key) notice = null;
    onChange(entry.target.machineId);
  }

  async function send(target: LaneTarget, action: LaneAction, revision: number | undefined): Promise<number | undefined> {
    const stored = await write(target, action, revision);
    if (!stored) return undefined;
    written.set(keyOf(target), stored);
    onChange(target.machineId);
    return stored.revision;
  }

  const flush = () => {
    for (const { commit } of [...pending.values()]) commit();
  };
  const stop = app.subscribe((visible) => void (visible || flush()));

  return {
    notice: () => notice,
    act(target: LaneTarget, action: LaneAction, label: string): void {
      const key = keyOf(target);
      pending.get(key)?.commit();
      let committed = false;
      const commit = () => {
        if (committed) return;
        committed = true;
        // The stored answer takes over from the change that waited, so the row does not flicker.
        const before = queue.get(key) ?? Promise.resolve(undefined);
        const known = target.node.lifecycleRevision;
        const sent = before.then((last) => send(target, action, last !== undefined && last > (known ?? -Infinity) ? last : known));
        queue.set(key, sent);
        const entry = pending.get(key);
        entry?.cancel();
        if (notice?.key === key) notice = null;
        onChange(target.machineId);
        void sent.finally(() => {
          if (pending.get(key) === entry) drop(key);
        });
      };
      pending.set(key, { target, state: STATE_AFTER[action], commit, cancel: clock.after(LANE_LIFECYCLE_UNDO_MS, commit) });
      notice = { key, label, action };
      onChange(target.machineId);
    },
    /** Too late once the computer was told. */
    undo: (key: string) => void (notice?.key === key && drop(key)),
    /** The list with what the person just did. */
    applied(machineId: string, model: WorktreeModel): WorktreeModel {
      if (pending.size === 0 && written.size === 0) return model;
      let changed = false;
      const projects = model.projects.map((project) => {
        const worktrees = project.worktrees.map((node) => {
          const key = keyOf({ machineId, node });
          const stored = written.get(key);
          const newer = stored && stored.revision >= (node.lifecycleRevision ?? -Infinity) ? stored : null;
          const state = pending.get(key)?.state ?? newer?.state;
          if (!state) return node;
          changed = true;
          return { ...node, lifecycle: state, ...(newer ? { lifecycleRevision: newer.revision } : {}) };
        });
        return worktrees.some((node, index) => node !== project.worktrees[index]) ? { ...project, worktrees } : project;
      });
      return changed ? { ...model, projects } : model;
    },
    /** Sends what still waits; resolves once every computer has answered. */
    async dispose(): Promise<void> {
      stop();
      flush();
      await Promise.allSettled(queue.values());
    },
  };
}
