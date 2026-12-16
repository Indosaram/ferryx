// What the phone panel renders, derived from one PanelSnapshot: each session appears in exactly
// one section (decisions, handling, sessions), and `panel.*` owner frames fold into the snapshot.
import { groupOf } from "../../lib/attentionGroup";
import { isLaneLifecycleModel, laneLifecycleKey, QUALIFIED_LANE_KEY_FORMAT, type LaneLifecycleModel } from "../../lib/sidebarPersistence";
import type { SidebarModel } from "../../components/sidebar/sidebarModel";
import type {
  ActionEntry,
  Escalation,
  FleetSession,
  PanelEvent,
  PanelSnapshot,
  PendingPrompt,
  SessionRef,
} from "../../lib/supervisorPanel/contract";

import {
  deliveryPill,
  heldDraftOf,
  sessionDeliveryOf,
  type DeliveryPillView,
  type HeldDraftView,
} from "../../lib/supervisorPanel/model";
import { clockTime } from "../../lib/supervisorPanel/timeFormat";

// The phone folds frames with the same reducer the desktop does.
export { applyPanelEvent } from "../../lib/supervisorPanel/model";

/** The machine a row names (`machine:<id>`), which qualifies its key under key format 2. */
function nodeMachineId(machineKey: string | undefined): string | null {
  return machineKey?.startsWith("machine:") ? machineKey.slice("machine:".length) : null;
}

/**
 * Applies complete lifecycle rows to the remote's existing sidebar, with no network read.
 *
 * A row keeps the key its desktop published. One from an older snapshot without a key gets one
 * here: machine-qualified when the frame says the holder stores key format 2 and the row names its
 * machine, the legacy key otherwise.
 */
export function applyLaneLifecycleModel(sidebar: SidebarModel, model: LaneLifecycleModel): SidebarModel {
  const rows = new Map(model.sections.flatMap((section) => section.rows.map((row) => [row.worktreeKey, row] as const)));
  const qualified = model.keyFormat === QUALIFIED_LANE_KEY_FORMAT;
  return {
    ...sidebar,
    projects: sidebar.projects.map((project) => ({
      ...project,
      worktrees: project.worktrees.map((node) => {
        const key = node.lifecycleKey ?? laneLifecycleKey({
          workspaceId: node.workspaceId, path: node.path, worktreeSlug: node.worktreeSlug,
          machineId: qualified ? nodeMachineId(node.machineKey) : null,
        });
        const row = rows.get(key);
        if (!row || (row.revision ?? -Infinity) < (node.lifecycleRevision ?? -Infinity)) return node;
        return { ...node, lifecycleKey: key, lifecycleRevision: row.revision, lifecycle: row.effectiveState, pinnedTabs: row.pinnedTabs, pullRequest: row.pullRequest ?? null };
      }),
    })),
  };
}

export type PanelSections = {
  readonly decisions: readonly Escalation[];
  readonly handling: readonly ActionEntry[];
  /** Sessions that are neither waiting on a decision nor under live handling. */
  readonly sessions: readonly FleetSession[];
  readonly log: readonly ActionEntry[];
};

export function panelSections(snapshot: PanelSnapshot): PanelSections {
  const decided = new Set(snapshot.decisions.map((decision) => decision.sessionRef));
  const handled = new Set<SessionRef>();
  for (const entry of snapshot.handling) if (entry.sessionRef) handled.add(entry.sessionRef);
  return {
    decisions: [...snapshot.decisions].sort((a, b) => a.createdAtMs - b.createdAtMs),
    handling: snapshot.handling,
    sessions: snapshot.sessions.filter((session) => !decided.has(session.sessionRef) && !handled.has(session.sessionRef)),
    log: snapshot.log,
  };
}

export type SessionTriageChips = {
  /** "Snoozed until 14:05" while a session snooze is active. */
  readonly snoozedLabel: string | null;
  readonly delivery: DeliveryPillView | null;
  readonly heldDraft: HeldDraftView | null;
};

/**
 * What a phone session row shows beside its status: the session snooze, the canonical delivery
 * state of its last send, and a held draft (with whether only the owner can clear it).
 */
export function sessionTriageChips(session: FleetSession, nowMs: number): SessionTriageChips {
  const snoozed = session.snoozeUntilMs !== undefined && session.snoozeUntilMs > nowMs;
  const delivery = sessionDeliveryOf(session);
  return {
    snoozedLabel: snoozed ? `Snoozed until ${clockTime(session.snoozeUntilMs!)}` : null,
    delivery: delivery ? deliveryPill(delivery.state) : null,
    heldDraft: heldDraftOf(session, delivery),
  };
}

/** The recommended option first, then the rest in their own order. */
export function orderedOptions(prompt: PendingPrompt, recommendedIndex: number): Array<{ index: number; label: string; recommended: boolean }> {
  const all = prompt.options.map((label, index) => ({ index, label, recommended: index === recommendedIndex }));
  return [...all.filter((option) => option.recommended), ...all.filter((option) => !option.recommended)];
}

export type SessionStatus = { readonly kind: "working" | "waiting" | "idle"; readonly label: string };

/** Unknown state is Idle, said plainly; never a guess of Working. */
export function sessionStatus(session: FleetSession): SessionStatus {
  if (session.stale) return { kind: "idle", label: "Offline" };
  switch (groupOf({ attention: session.attention, state: session.state })) {
    case "working":
      return { kind: "working", label: "Working" };
    case "needsYou":
      return { kind: "waiting", label: "Waiting" };
    default:
      return { kind: "idle", label: session.state === "unknown" && !session.attention ? "Idle · status unknown" : "Idle" };
  }
}

export function statusLine(snapshot: PanelSnapshot): string {
  if (snapshot.paused) return "Paused · the supervisor is not acting";
  const decided = new Set(snapshot.decisions.map((decision) => decision.sessionRef));
  const decisions = snapshot.decisions.length;
  if (decisions > 0) return decisions === 1 ? "1 decision needs you" : `${decisions} decisions need you`;
  // A blocked session no card covers is still the owner's work: never report all-clear for it.
  const waiting = snapshot.sessions.filter(
    (session) => !decided.has(session.sessionRef) && !session.stale &&
      groupOf({ attention: session.attention, state: session.state, failed: session.health?.type === "failed" }) === "needsYou",
  ).length;
  if (waiting > 0) {
    // A prompt the hub holds but has not escalated means the supervisor is still deciding, not
    // that the lane is stuck; say so instead of reporting a silent wait.
    const judging = snapshot.sessions.filter(
      (session) => !decided.has(session.sessionRef) && !session.stale && session.pendingPrompt !== null,
    ).length;
    const tail = judging > 0 ? " The supervisor is still deciding." : "";
    return (waiting === 1 ? "1 lane is waiting for you" : `${waiting} lanes are waiting for you`) + "." + tail;
  }
  const handling = snapshot.handling.length;
  if (handling > 0) return handling === 1 ? "Handling 1 problem" : `Handling ${handling} problems`;
  const working = snapshot.sessions.filter((session) => !session.stale && groupOf({ attention: session.attention, state: session.state }) === "working").length;
  if (working > 0) return `All good · ${working} working`;
  return "All quiet";
}

export function rulesLine(count: number): string {
  return count === 1 ? "1 standing rule" : `${count} standing rules`;
}

function objectOf(value: unknown): Record<string, unknown> | null {
  return value && typeof value === "object" && !Array.isArray(value) ? (value as Record<string, unknown>) : null;
}

/** A `panel.*` frame from the events socket (raw text or parsed), or null for any other frame. */
export function parsePanelFrame(frame: unknown): PanelEvent | null {
  let value: unknown = frame;
  if (typeof frame === "string") {
    try {
      value = JSON.parse(frame);
    } catch {
      return null;
    }
  }
  const object = objectOf(value);
  const type = object?.type;
  if (typeof type !== "string" || !type.startsWith("panel.")) return null;
  switch (type) {
    case "panel.decision":
      return typeof object?.sessionRef === "string" ? (object as unknown as PanelEvent) : null;
    case "panel.action":
      return objectOf(object?.action) ? (object as unknown as PanelEvent) : null;
    case "panel.session":
      return objectOf(object?.session) ? (object as unknown as PanelEvent) : null;
    case "panel.rules":
      return Array.isArray(object?.rules) ? (object as unknown as PanelEvent) : null;
    case "panel.prs":
      return objectOf(object?.lane) ? (object as unknown as PanelEvent) : null;
    case "panel.lanes":
      return isLaneLifecycleModel(object?.model) ? (object as unknown as PanelEvent) : null;
    default:
      return null;
  }
}
