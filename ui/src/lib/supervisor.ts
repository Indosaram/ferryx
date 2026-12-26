// The desktop's view of the hub supervisor: one snapshot from the daemon, refetched when the
// daemon emits `supervisor_changed`. Never polls; a short timer only expires the "acting" glow.
import { invoke, isTauri } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { useEffect, useRef, useState, useSyncExternalStore } from "react";
import { EMPTY_SNAPSHOT, nextSupervisionExpiry, normalizeSnapshot, type SupervisorSnapshot } from "./supervisorModel";
import type { PanelSnapshot } from "./supervisorPanel/contract";
import type { SupervisorCallResult, UnifiedSupervisorClient, UnifiedSupervisorView } from "./unifiedSupervisor";

export {
  actingSessionIds,
  EMPTY_SNAPSHOT,
  nextSupervisionExpiry,
  normalizeSnapshot,
  paneSupervision,
  proposalAwaitingApproval,
  SUPERVISOR_ACTING_MS,
  SUPERVISOR_AWAITING_APPROVAL_LABEL,
  SUPERVISOR_HELD_MS,
  SUPERVISOR_STOP_REASON_LABELS,
  SUPERVISOR_STOP_REASONS,
  SUPERVISOR_STOPPED_FALLBACK_LABEL,
  supervisorHandoffs,
  supervisorStopReasonLabel,
  type PaneSupervision,
  type SupervisorAction,
  type SupervisorGoalMode,
  type SupervisorGoalView,
  type SupervisorHandoff,
  type SupervisorLane,
  type SupervisorRequirementStatus,
  type SupervisorSnapshot,
  type SupervisorStopReason,
} from "./supervisorModel";
import type { SupervisorGoalMode } from "./supervisorModel";

export const SUPERVISOR_CHANGED_EVENT = "supervisor_changed";

/**
 * One bot's view of the hub supervisor. The desktop's own store follows the bot this daemon hosts;
 * a surface showing a named bot makes its own, so nothing read of one bot is shown for another.
 */
export type SupervisorStore = {
  readonly supervisorId: string | undefined;
  readonly refresh: () => Promise<void>;
  /** Subscribe before the first fetch so a change racing it is not lost. */
  readonly start: () => Promise<void>;
  /** A surface stopped using this store; the desktop's own keeps following. */
  readonly release: () => void;
  readonly subscribe: (listener: () => void) => () => void;
  readonly getSnapshot: () => SupervisorSnapshot;
  /** The daemon has not answered the first read yet; a failed read is an answer too. */
  readonly awaitingFirst: () => boolean;
  readonly getLastUnified: () => UnifiedSupervisorView | null;
  readonly rememberPanelSnapshot: (holderMachineId: string, snapshot: PanelSnapshot) => void;
  /** The last panel read from `holderMachineId`; null when none was, or it came from another holder. */
  readonly getLastPanelSnapshot: (holderMachineId: string | null | undefined) => PanelSnapshot | null;
  readonly setLanePaused: (laneKey: string, paused: boolean) => Promise<void>;
  readonly adoptArchivedGoals: (goalIds: readonly string[]) => Promise<SupervisorCallResult>;
  readonly unifiedClient: UnifiedSupervisorClient;
  readonly publish: (next: SupervisorSnapshot) => void;
  readonly supported: () => boolean;
  readonly reset: () => void;
};

export function createSupervisorStore(supervisorId?: string): SupervisorStore {
  const bot = supervisorId ? { supervisorId } : {};
  const command = (name: string, args?: Record<string, unknown>) =>
    args || supervisorId ? invoke<unknown>(name, { ...args, ...bot }) : invoke<unknown>(name);
  let snapshot: SupervisorSnapshot = EMPTY_SNAPSHOT;
  // The last unified view the daemon reported, kept while it is unreachable.
  let lastUnified: UnifiedSupervisorView | null = null;
  // The last panel read from a holder, kept so a standby shows it while that holder is unreachable.
  let lastPanel: { readonly holderMachineId: string; readonly snapshot: PanelSnapshot } | null = null;
  let supported = true;
  let answered = false;
  const listeners = new Set<() => void>();
  let started: Promise<void> | null = null;
  let unlisten: (() => void) | null = null;
  let users = 0;

  const publish = (next: SupervisorSnapshot) => {
    snapshot = next;
    answered = true;
    if (next.supervisor) lastUnified = next.supervisor;
    for (const listener of listeners) listener();
  };

  const refresh = async () => {
    try {
      const next = normalizeSnapshot(await command("cmd_supervisor_snapshot"));
      supported = true;
      publish(next);
    } catch (error) {
      // Show the off state rather than stale data, and say why: an older daemon reports that it
      // needs an upgrade, which is not the same as no hub.
      supported = false;
      const message = (error as { message?: unknown })?.message;
      publish({ ...EMPTY_SNAPSHOT, hub: { available: false, running: false, error: typeof message === "string" ? message : String(error) } });
    }
  };

  const follow = async () => {
    try {
      const stop = await listen(SUPERVISOR_CHANGED_EVENT, () => void refresh());
      // Released while the listener was being set up: nothing follows it anymore.
      if (supervisorId && users <= 0) stop();
      else unlisten = stop;
    } catch {
      supported = false;
    }
    await refresh();
  };

  const subscribe = (listener: () => void) => {
    listeners.add(listener);
    return () => void listeners.delete(listener);
  };

  return {
    supervisorId,
    refresh,
    start: () => {
      users += 1;
      if (!isTauri()) return Promise.resolve();
      started ??= follow();
      return started;
    },
    release: () => {
      users -= 1;
      if (!supervisorId || users > 0) return;
      unlisten?.();
      unlisten = null;
      started = null;
    },
    subscribe,
    getSnapshot: () => snapshot,
    awaitingFirst: () => !answered && isTauri(),
    getLastUnified: () => lastUnified,
    rememberPanelSnapshot: (holderMachineId, panel) => {
      lastPanel = { holderMachineId, snapshot: panel };
    },
    getLastPanelSnapshot: (holderMachineId) =>
      lastPanel && holderMachineId && lastPanel.holderMachineId === holderMachineId ? lastPanel.snapshot : null,
    setLanePaused: async (laneKey, paused) => {
      await command("cmd_supervisor_set_paused", { laneKey, paused });
      await refresh();
    },
    adoptArchivedGoals: async (goalIds) => {
      try {
        const value = await command("cmd_supervisor_adopt_archived", { goalIds: [...goalIds] });
        await refresh();
        return { kind: "ok", value: value && typeof value === "object" && !Array.isArray(value) ? (value as Record<string, unknown>) : {} };
      } catch (error) {
        const { code, message, status } = ipcRefusal(error);
        return { kind: "error", code, message, status };
      }
    },
    // The unified supervisor through this desktop's daemon, which owns the hub.
    unifiedClient: {
      request: (envelope) => desktopCall(() => command("cmd_supervisor_request", { envelope })),
      conversation: (projectId, after) =>
        desktopCall(() => command("cmd_supervisor_read", { request: { view: "conversation", projectId, after } })),
      memory: () => desktopCall(() => command("cmd_supervisor_read", { request: { view: "memory" } })),
      remember: (envelope) => desktopCall(() => command("cmd_supervisor_request", { envelope })),
      refresh: () => void refresh(),
    },
    publish,
    supported: () => supported,
    reset: () => {
      lastUnified = null;
      lastPanel = null;
    },
  };
}

export const desktopSupervisorStore = createSupervisorStore();

export const refreshSupervisor = desktopSupervisorStore.refresh;

export function startSupervisorFeed(): Promise<void> {
  return desktopSupervisorStore.start();
}

export const setSupervisorLanePaused = desktopSupervisorStore.setLanePaused;

/**
 * Hand a running pane to the supervisor as one observed goal: the supervisor watches the pane the
 * owner already runs and types nothing into it. `instruction` is the owner's own words for the work
 * the goal continues; the daemon refuses a shell and a pane the hub dispatched itself. Answers the
 * id of the goal the pane became, and refetches so the panel shows it.
 */
export async function handToSupervisor(
  hostId: string,
  sessionId: string,
  instruction: string,
): Promise<string> {
  const goalId = await invoke<string>("cmd_supervisor_hand_over", { hostId, sessionId, instruction });
  await refreshSupervisor();
  return goalId;
}

export type SupervisorGoalRequest =
  | { action: "set"; laneKey: string; requirements: unknown[]; mode?: SupervisorGoalMode; turnLimit?: number }
  | { action: "mode"; laneKey: string; mode: SupervisorGoalMode }
  | { action: "approve"; laneKey: string }
  | { action: "discard"; laneKey: string }
  | { action: "acceptRevision"; id: number }
  | { action: "rejectRevision"; id: number };

/** Steer a lane goal through the daemon (cmd_supervisor_goal), then refetch the snapshot. */
export async function supervisorGoal(request: SupervisorGoalRequest): Promise<void> {
  await invoke<unknown>("cmd_supervisor_goal", { request });
  await refreshSupervisor();
}

export function supervisorFeedSupported(): boolean {
  return desktopSupervisorStore.supported();
}

/** A thrown IPC error as `{code, message, status}`; the UI branches on `code` only. */
function ipcRefusal(error: unknown): { code: string; message: string; status: number | null } {
  const raw = (error && typeof error === "object" ? error : {}) as { code?: unknown; message?: unknown; details?: unknown };
  const details = raw.details && typeof raw.details === "object" ? (raw.details as { status?: unknown }) : null;
  return {
    code: typeof raw.code === "string" && raw.code ? raw.code : "INTERNAL_ERROR",
    message: typeof raw.message === "string" ? raw.message : String(error),
    status: typeof details?.status === "number" ? details.status : null,
  };
}

/** Adopts open goals of this computer's archived supervisor into the account supervisor. */
export const adoptArchivedGoals = desktopSupervisorStore.adoptArchivedGoals;

/** The last unified supervisor view this desktop saw, or null before the first one. */
export function getLastUnifiedSupervisor(): UnifiedSupervisorView | null {
  return desktopSupervisorStore.getLastUnified();
}

export const rememberPanelSnapshot = desktopSupervisorStore.rememberPanelSnapshot;
export const getLastPanelSnapshot = desktopSupervisorStore.getLastPanelSnapshot;

/** A refusal keeps its wire code; the UI branches on `code`, never on the message. */
async function desktopCall(call: () => Promise<unknown>): Promise<SupervisorCallResult> {
  try {
    const value = await call();
    if (!value || typeof value !== "object" || Array.isArray(value)) {
      return { kind: "error", code: "INVALID_RESPONSE", message: "Supervisor response is not a JSON object", status: null };
    }
    return { kind: "ok", value: value as Record<string, unknown> };
  } catch (error) {
    const raw = (error && typeof error === "object" ? error : {}) as { code?: unknown; message?: unknown; details?: unknown };
    const details = raw.details && typeof raw.details === "object" ? (raw.details as { status?: unknown }) : null;
    return {
      kind: "error",
      code: typeof raw.code === "string" && raw.code ? raw.code : "INTERNAL_ERROR",
      message: typeof raw.message === "string" ? raw.message : String(error),
      status: typeof details?.status === "number" ? details.status : null,
    };
  }
}

export const desktopUnifiedClient: UnifiedSupervisorClient = desktopSupervisorStore.unifiedClient;

/** Snapshot access for non-React consumers (the Inbox hand-off recorder). */
export function getSupervisorSnapshot(): SupervisorSnapshot {
  return desktopSupervisorStore.getSnapshot();
}

export function subscribeSupervisorSnapshot(listener: () => void): () => void {
  return desktopSupervisorStore.subscribe(listener);
}

/** For tests and previews: replace the snapshot without the daemon. */
export function setSupervisorSnapshotForTest(next: SupervisorSnapshot) {
  desktopSupervisorStore.publish(next);
}

/** For tests: forget the last unified view and the last panel. */
export function resetLastUnifiedSupervisorForTest() {
  desktopSupervisorStore.reset();
}

/**
 * Whether a snapshot change needs to advance the rendered clock `now`: either an action is
 * currently active, the previous snapshot had an active window to clear, or the rendered clock is
 * stale enough that an already-expired action still looks active under `renderedNow`.
 */
export function shouldRefreshSupervisorClock(
  current: SupervisorSnapshot,
  renderedNow: number,
  currentNow: number,
  hadActiveExpiry: boolean,
): boolean {
  const hasActiveExpiry = nextSupervisionExpiry(current, currentNow) !== null;
  const staleClockShowsActive =
    nextSupervisionExpiry(current, renderedNow) !== null ||
    (renderedNow < currentNow && nextSupervisionExpiry(current, renderedNow - 1) !== null);
  return hasActiveExpiry || hadActiveExpiry || staleClockShowsActive;
}

/** The live snapshot, the last unified view seen, and a clock that ticks only when a derived state expires. */
export function useSupervisor(
  store: SupervisorStore = desktopSupervisorStore,
): { snapshot: SupervisorSnapshot; now: number; lastUnified: UnifiedSupervisorView | null } {
  const current = useSyncExternalStore(store.subscribe, store.getSnapshot, store.getSnapshot);
  const [now, setNow] = useState(() => Date.now());
  const nowRef = useRef(now);
  nowRef.current = now;
  const hadActiveExpiryRef = useRef(false);
  useEffect(() => {
    void store.start();
    return () => store.release();
  }, [store]);
  useEffect(() => {
    const currentNow = Date.now();
    const hasActiveExpiry = nextSupervisionExpiry(current, currentNow) !== null;
    if (shouldRefreshSupervisorClock(current, nowRef.current, currentNow, hadActiveExpiryRef.current)) {
      setNow(currentNow);
    }
    hadActiveExpiryRef.current = hasActiveExpiry;
  }, [current]);
  useEffect(() => {
    const currentNow = Date.now();
    const expiry = nextSupervisionExpiry(current, currentNow);
    if (expiry === null) return;
    const timer = setTimeout(() => {
      const expiredNow = Date.now();
      hadActiveExpiryRef.current = nextSupervisionExpiry(current, expiredNow) !== null;
      setNow(expiredNow);
    }, expiry - currentNow + 16);
    return () => clearTimeout(timer);
  }, [current, now]);
  return { snapshot: current, now, lastUnified: store.getLastUnified() };
}
