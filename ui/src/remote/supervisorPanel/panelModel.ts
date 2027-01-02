// What the phone panel renders, derived from one PanelSnapshot: each session appears in exactly
// one section (decisions, handling, sessions), and `panel.*` owner frames fold into the snapshot.
import { groupOf } from "../../lib/supervisorPanel/sessionAttention";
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

export { applyPanelEvent } from "../../lib/supervisorPanel/model";
export { sessionTriageChips, type SessionTriageChips } from "../../lib/supervisorPanel/triageChips";

/** The machine a row names (`machine:<id>`), which qualifies its key under key format 2. */
function nodeMachineId(machineKey: string | undefined): string | null {
  return machineKey?.startsWith("machine:") ? machineKey.slice("machine:".length) : null;
}

const REMOTE_LANE_RANK_TIER = 2 ** 24;

/**
 * Applies complete lifecycle rows to the remote's existing sidebar, with no network read, and
 * re-sorts each project's rows using the same section-tier rules desktop `laneOrderScope` uses
 * (unless any matched row in the project regressed in revision).
 *
 * A row keeps the key its desktop published. One from an older snapshot without a key gets one
 * here: machine-qualified when the frame says the holder stores key format 2 and the row names its
 * machine, the legacy key otherwise.
 */
export function applyLaneLifecycleModel(sidebar: SidebarModel, model: LaneLifecycleModel): SidebarModel {
  const rows = new Map([...model.sections.flatMap((section) => section.rows), ...(model.archived ?? [])]
    .map((row) => [row.worktreeKey, row] as const));
  const qualified = model.keyFormat === QUALIFIED_LANE_KEY_FORMAT;
  const sectionKeyIndex = new Map<string, Map<string, number>>();
  for (const section of model.sections) {
    sectionKeyIndex.set(
      section.workspaceId,
      new Map(section.rows.map((row, index) => [row.worktreeKey, index] as const)),
    );
  }
  return {
    ...sidebar,
    projects: sidebar.projects.map((project) => {
      let regressed = false;
      const patched = project.worktrees.map((node) => {
        const key = node.lifecycleKey ?? laneLifecycleKey({
          workspaceId: node.workspaceId, path: node.path, worktreeSlug: node.worktreeSlug,
          machineId: qualified ? nodeMachineId(node.machineKey) : null,
        });
        const row = rows.get(key);
        if (!row) return node;
        if ((row.revision ?? -Infinity) < (node.lifecycleRevision ?? -Infinity)) {
          regressed = true;
          return node;
        }
        return { ...node, lifecycleKey: key, lifecycleRevision: row.revision, lifecycle: row.effectiveState, pinnedTabs: row.pinnedTabs, pullRequest: row.pullRequest ?? null };
      });
      if (regressed || patched.length < 2) {
        return { ...project, worktrees: patched };
      }
      const projectKeys = new Set(patched.map((node) => node.lifecycleKey));
      const isPrimary = (id: string) => id === project.primaryWorkspaceId || id === project.groupId;
      const hasQualifiedMember = qualified && (
        project.members.some((member) => member.machineId !== null) ||
        patched.some((node) => node.lifecycleKey.includes("~") || node.machineKey?.startsWith("machine:"))
      );
      // Match desktop `laneOrderScope`:
      // - under key format 2, groups with any qualified member read ONLY qualified `<machine>~<ws>`
      //   sections (ordered lexicographically), never falling back to stray unqualified `ssh:` sections;
      // - under legacy format, groups read ONLY their primary/group section.
      const matchingSectionIds = model.sections
        .filter((section) => {
          if (hasQualifiedMember && !section.workspaceId.includes("~")) return false;
          if (!qualified && !isPrimary(section.workspaceId)) return false;
          return section.rows.some((row) => projectKeys.has(row.worktreeKey));
        })
        .map((section) => section.workspaceId);
      if (matchingSectionIds.length === 0) {
        return { ...project, worktrees: patched };
      }
      matchingSectionIds.sort((left, right) => {
        if (qualified) {
          const leftQual = left.includes("~");
          const rightQual = right.includes("~");
          if (leftQual !== rightQual) return leftQual ? -1 : 1;
          if (!leftQual && !rightQual) {
            const leftPrimary = isPrimary(left);
            const rightPrimary = isPrimary(right);
            if (leftPrimary !== rightPrimary) return leftPrimary ? -1 : 1;
          }
        } else {
          const leftPrimary = isPrimary(left);
          const rightPrimary = isPrimary(right);
          if (leftPrimary !== rightPrimary) return leftPrimary ? -1 : 1;
        }
        return left < right ? -1 : left > right ? 1 : 0;
      });
      const rankByKey = new Map<string, number>();
      for (let tier = 0; tier < matchingSectionIds.length; tier += 1) {
        const indexMap = sectionKeyIndex.get(matchingSectionIds[tier]!);
        if (!indexMap) continue;
        for (const [worktreeKey, idx] of indexMap) {
          if (!rankByKey.has(worktreeKey)) {
            rankByKey.set(worktreeKey, tier * REMOTE_LANE_RANK_TIER + idx);
          }
        }
      }
      let alreadyOrdered = true;
      let prevRank = -1;
      for (const node of patched) {
        const rank = rankByKey.get(node.lifecycleKey) ?? Number.MAX_SAFE_INTEGER;
        if (rank < prevRank) {
          alreadyOrdered = false;
          break;
        }
        prevRank = rank;
      }
      const worktrees = alreadyOrdered
        ? patched
        : [...patched].sort(
            (left, right) =>
              (rankByKey.get(left.lifecycleKey) ?? Number.MAX_SAFE_INTEGER) -
              (rankByKey.get(right.lifecycleKey) ?? Number.MAX_SAFE_INTEGER),
          );
      return { ...project, worktrees };
    }),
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

/** The recommended option first, then the rest in their own order. */
export function orderedOptions(prompt: PendingPrompt, recommendedIndex: number | undefined): Array<{ index: number; label: string; recommended: boolean }> {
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
