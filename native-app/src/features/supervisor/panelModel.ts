import {
  QUALIFIED_LANE_KEY_FORMAT,
  REMOTE_LANE_RANK_TIER,
  type ApplyLaneLifecycleResult,
  type DecisionOption,
  type LaneLifecycleModel,
  type LaneLifecycleRow,
  type PanelSections,
  type PanelSession,
  type PanelSnapshot,
  type SessionGroup,
  type SessionStatusBadge,
  type SidebarLaneNode,
  type SidebarProject,
} from "./types";

export type GroupOfFn = (input: {
  readonly state: string;
  readonly attention?: boolean;
  readonly failed?: boolean;
}) => SessionGroup;

export function partitionPanelSections(snapshot: PanelSnapshot): PanelSections {
  const decisions = [...snapshot.decisions].sort((a, b) => a.createdAtMs - b.createdAtMs);
  const decided = new Set(decisions.map((d) => d.sessionRef));
  const handled = new Set(snapshot.handling.map((h) => h.sessionRef));

  const sessions = snapshot.sessions.filter(
    (session) => !decided.has(session.sessionRef) && !handled.has(session.sessionRef),
  );

  return {
    decisions,
    handling: snapshot.handling,
    sessions,
    log: snapshot.log,
  };
}

export function orderDecisionOptions(options: readonly DecisionOption[]): readonly DecisionOption[] {
  return [
    ...options.filter((option) => option.recommended === true),
    ...options.filter((option) => option.recommended !== true),
  ];
}

export function statusLine(snapshot: PanelSnapshot, groupOf: GroupOfFn): string {
  if (snapshot.paused) {
    return "Paused · the supervisor is not acting";
  }

  const decisionsCount = snapshot.decisions.length;
  if (decisionsCount > 0) {
    return decisionsCount === 1
      ? "1 decision needs you"
      : `${decisionsCount} decisions need you`;
  }

  const decided = new Set(snapshot.decisions.map((d) => d.sessionRef));
  // CHECK: Contract specifies waiting lanes as "non-decided, non-stale" (not excluding `handling`).
  // Verify whether sessions currently in `snapshot.handling` should also be excluded here.
  const activeNonDecided = snapshot.sessions.filter(
    (session) => !decided.has(session.sessionRef) && session.stale !== true,
  );

  const waiting = activeNonDecided.filter(
    (session) =>
      groupOf({
        state: session.state,
        attention: session.attention,
        failed: session.health?.type === "failed",
      }) === "needsYou",
  ).length;

  if (waiting > 0) {
    const base =
      waiting === 1
        ? "1 lane is waiting for you."
        : `${waiting} lanes are waiting for you.`;
    // Fixed Defect #20: use `!= null` so `undefined` does not falsely trigger.
    const deciding = activeNonDecided.some((session) => session.pendingPrompt != null);
    return deciding ? `${base} The supervisor is still deciding.` : base;
  }

  const handlingCount = snapshot.handling.length;
  if (handlingCount > 0) {
    return handlingCount === 1
      ? "Handling 1 problem"
      : `Handling ${handlingCount} problems`;
  }

  const working = snapshot.sessions.filter(
    (session) =>
      session.stale !== true &&
      groupOf({
        state: session.state,
        attention: session.attention,
        failed: session.health?.type === "failed",
      }) === "working",
  ).length;

  if (working > 0) {
    return `All good · ${working} working`;
  }

  return "All quiet";
}

export function sessionStatus(session: PanelSession, groupOf: GroupOfFn): SessionStatusBadge {
  if (session.stale === true) {
    return { kind: "idle", label: "Offline" };
  }

  // Fixed Defect #19: pass `failed: session.health?.type === "failed"` to match statusLine.
  const group = groupOf({
    state: session.state,
    attention: session.attention,
    failed: session.health?.type === "failed",
  });

  if (group === "working") {
    return { kind: "working", label: "Working" };
  }
  if (group === "needsYou") {
    return { kind: "needsYou", label: "Waiting" };
  }
  const label = session.state === "unknown" && !session.attention ? "Idle · status unknown" : "Idle";
  return { kind: "idle", label };
}

export function rulesLine(count: number): string {
  return count === 1 ? "1 standing rule" : `${count} standing rules`;
}

export function extractMachineIdFromKey(machineKey?: string): string | null {
  if (machineKey !== undefined && machineKey.startsWith("machine:")) {
    return machineKey.slice("machine:".length);
  }
  return null;
}

function isQualifiedMember(node: SidebarLaneNode): boolean {
  return (
    node.machineId !== null ||
    node.lifecycleKey.includes("~") ||
    (node.machineKey !== undefined && node.machineKey.startsWith("machine:"))
  );
}

export function applyLaneLifecycleModel(
  projects: readonly SidebarProject[],
  model: LaneLifecycleModel,
): ApplyLaneLifecycleResult {
  const isFormat2 = model.keyFormat === QUALIFIED_LANE_KEY_FORMAT;
  let regressed = false;

  const nextProjects = projects.map((project): SidebarProject => {
    const useQualifiedSections = isFormat2 && project.nodes.some(isQualifiedMember);

    let matchedSections: readonly { readonly sectionId: string; readonly rows: readonly LaneLifecycleRow[] }[];
    if (useQualifiedSections) {
      matchedSections = [...model.sections]
        .filter((s) => s.sectionId.includes("~"))
        .sort((a, b) => (a.sectionId < b.sectionId ? -1 : a.sectionId > b.sectionId ? 1 : 0));
    } else {
      // CHECK: Under keyFormat === 2 with no qualified members, falls back to primaryWorkspaceId/groupId
      // matching legacy behavior; verify if such projects should instead be left untouched.
      const targetId = project.primaryWorkspaceId ?? project.groupId;
      matchedSections =
        targetId === undefined
          ? []
          : model.sections.filter((s) => s.sectionId === targetId);
    }

    const rowMap = new Map<string, { readonly row: LaneLifecycleRow; readonly rank: number }>();
    matchedSections.forEach((section, tier) => {
      section.rows.forEach((row, idx) => {
        if (!rowMap.has(row.lifecycleKey)) {
          rowMap.set(row.lifecycleKey, {
            row,
            rank: tier * REMOTE_LANE_RANK_TIER + idx,
          });
        }
      });
    });

    let projectRegressed = false;
    const updatedNodes = project.nodes.map((node): SidebarLaneNode => {
      const entry = rowMap.get(node.lifecycleKey);
      if (!entry) {
        return { ...node, rank: Number.MAX_SAFE_INTEGER };
      }
      const { row, rank } = entry;
      const incomingRev = row.revision ?? -Infinity;
      const currentRev = node.lifecycleRevision ?? -Infinity;
      if (incomingRev < currentRev) {
        regressed = true;
        projectRegressed = true;
        return node;
      }
      const machineId = isFormat2
        ? extractMachineIdFromKey(row.machineKey) ?? node.machineId
        : node.machineId;

      return {
        ...node,
        machineId,
        machineKey: row.machineKey ?? node.machineKey,
        lifecycleRevision: row.revision ?? node.lifecycleRevision,
        status: row.status ?? node.status,
        rank,
      };
    });

    if (projectRegressed) {
      return { ...project, nodes: updatedNodes };
    }

    const sortedNodes = [...updatedNodes].sort(
      (a, b) => (a.rank ?? Number.MAX_SAFE_INTEGER) - (b.rank ?? Number.MAX_SAFE_INTEGER),
    );

    return { ...project, nodes: sortedNodes };
  });

  return { projects: nextProjects, regressed };
}
