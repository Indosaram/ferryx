import { useCallback, useEffect, useId, useRef, useState } from "react";

import type {
  ActivitySummary,
  InventoryEntry,
  SessionAttention,
  SidebarLiveDeps,
  SidebarLiveSignals,
  SidebarModel,
  SupervisorLiveState,
  TerminalActivity,
  WorktreeScope,
  WorktreeSelection,
} from "./types";

export const STOPWATCH_TICK_MS = 100;

export function sidebarAttentionByMachine(
  pinnedHostId: string | null,
  pinnedSessions: readonly InventoryEntry[] | null,
  machineIds: readonly string[],
  attentionBySessionIdOf: SidebarLiveDeps["attentionBySessionIdOf"],
): Readonly<Record<string, Readonly<Record<string, SessionAttention>>>> | undefined {
  if (!pinnedHostId || !pinnedSessions) return undefined;
  const attention = attentionBySessionIdOf(pinnedSessions);
  const allMachineIds = [pinnedHostId, ...machineIds];
  return Object.fromEntries(allMachineIds.map((machineId) => [machineId, attention]));
}

export function buildSidebarLiveSignals(
  model: SidebarModel,
  selection: WorktreeSelection | null,
  inventory: readonly InventoryEntry[] | null,
  attentionBySessionId: Readonly<Record<string, SessionAttention>> | undefined,
  supervisor: SupervisorLiveState | undefined,
  deps: SidebarLiveDeps,
): SidebarLiveSignals {
  let activeWorkspaceId: string | undefined;
  let activePath: string | undefined;
  let bestMatchPathLength = -1;

  const publishedByPath = model.signals?.activityByWorktreePath;
  const publishedByKey = model.signals?.activityByWorktreeKey;

  const reconstructedByPath: Record<string, ActivitySummary> = {};
  const reconstructedByKey: Record<string, ActivitySummary> = {};

  for (const project of model.projects) {
    for (const node of project.worktrees) {
      const isNonRootNullSlug =
        node.worktreeSlug === null &&
        project.repoRoot !== undefined &&
        node.path !== project.repoRoot;

      if (selection !== null) {
        const idsMatch =
          node.workspaceId === selection.workspaceId &&
          node.worktreeSlug === selection.worktreeSlug;
        const pathMatches =
          node.worktreeSlug !== null ||
          (selection.worktreePath !== undefined
            ? deps.isPathWithinWorktree(selection.worktreePath, node.path)
            : !isNonRootNullSlug);

        if (idsMatch && pathMatches) {
          // CHECK: Original code had no specificity ranking so the last nested worktree won.
          // Picking the deepest matching path instead.
          if (node.path.length > bestMatchPathLength) {
            bestMatchPathLength = node.path.length;
            activeWorkspaceId = node.workspaceId;
            activePath = node.path;
          }
        }
      }

      const key = deps.worktreeActivityKey(node.workspaceId, node.path);
      const published = publishedByPath?.[node.path] ?? publishedByKey?.[key];
      const pairedMissingPublished =
        node.workspaceId.startsWith("daemon:") && publishedByKey?.[key] === undefined;

      if (published && !pairedMissingPublished) continue;
      if (!inventory) continue;

      const scope: WorktreeScope | undefined = isNonRootNullSlug
        ? { worktreePath: node.path }
        : project.repoRoot !== undefined
          ? { repoRoot: project.repoRoot }
          : undefined;

      const activities: TerminalActivity[] = [];
      for (const entry of inventory) {
        if (!entry.activityState) continue;
        if (!deps.entryMatchesWorktreeScope(entry, node.workspaceId, node.worktreeSlug, scope)) {
          continue;
        }
        activities.push({
          title: entry.title ?? "",
          isAgent: entry.agentType !== null,
          ...(entry.agentType !== null ? { agentType: entry.agentType } : {}),
          ...(entry.outcome !== undefined ? { outcome: entry.outcome } : {}),
          ...(attentionBySessionId?.[entry.sessionId] !== undefined
            ? { attention: attentionBySessionId[entry.sessionId] }
            : {}),
        });
      }

      if (activities.length > 0) {
        const summary = deps.summarizeActivities(activities);
        reconstructedByKey[key] = summary;
        // CHECK: Original code skipped `activityByWorktreePath` when `published` was truthy and
        // `pairedMissingPublished` was true. Updating `reconstructedByPath` only when `!published`
        // to avoid clobbering a desktop-published path entry shared across workspaces; confirm if intended.
        if (!published) {
          reconstructedByPath[node.path] = summary;
        }
      }
    }
  }

  return {
    activityByWorktreePath: {
      ...reconstructedByPath,
      ...(publishedByPath ?? {}),
    },
    activityByWorktreeKey: {
      ...(publishedByKey ?? {}),
      ...reconstructedByKey,
    },
    // CHECK: Original code spread `...(model.signals ?? {})` AFTER `activeWorkspaceId`/`activePath`,
    // letting desktop signals overwrite the phone's own selection. Phone selection takes precedence here.
    activeWorkspaceId: activeWorkspaceId ?? model.signals?.activeWorkspaceId,
    activePath: activePath ?? model.signals?.activePath,
    ...(supervisor
      ? {
          isSupervisorTyping: (path: string) =>
            deps.supervisorTypingIn(supervisor.snapshot, supervisor.now, path),
        }
      : {}),
  };
}

// --- 3B. Active Pane Claim (LIFO stack) ---

let paneClaims: readonly string[] = [];
const paneListeners = new Set<() => void>();

function notifyPaneListeners(): void {
  for (const listener of paneListeners) {
    listener();
  }
}

export function claimPaneActivity(claimId: string): void {
  if (paneClaims[paneClaims.length - 1] === claimId) return;
  paneClaims = [...paneClaims.filter((existing) => existing !== claimId), claimId];
  notifyPaneListeners();
}

export function releasePaneActivity(claimId: string): void {
  if (!paneClaims.includes(claimId)) return;
  paneClaims = paneClaims.filter((existing) => existing !== claimId);
  notifyPaneListeners();
}

export function isActivePaneClaim(claimId: string): boolean {
  return paneClaims.length > 0 && paneClaims[paneClaims.length - 1] === claimId;
}

export function resetPaneClaimsForTests(): void {
  paneClaims = [];
  notifyPaneListeners();
}

export function usePaneActivityClaim(visible: boolean): {
  readonly active: boolean;
  readonly claimNow: () => void;
} {
  // CHECK: Original code mutated a module-level `nextClaimId` during React render, violating
  // StrictMode render purity. Using `useId()` instead.
  const claimId = useId();
  const [, setVersion] = useState(0);

  useEffect(() => {
    const onChange = () => setVersion((v) => v + 1);
    paneListeners.add(onChange);
    return () => {
      paneListeners.delete(onChange);
    };
  }, []);

  useEffect(() => {
    // CHECK: Web relied on `display: none` + `onPointerDownCapture`/`onFocusCapture`.
    // On native, visibility and explicit press/focus callbacks drive the LIFO stack.
    if (!visible) {
      releasePaneActivity(claimId);
      return;
    }
    claimPaneActivity(claimId);
    return () => {
      releasePaneActivity(claimId);
    };
  }, [visible, claimId]);

  const claimNow = useCallback(() => {
    if (visible) claimPaneActivity(claimId);
  }, [visible, claimId]);

  return {
    active: visible && isActivePaneClaim(claimId),
    claimNow,
  };
}

// --- 3C. Live Stopwatch ---

function defaultClock(): number {
  // CHECK: Contract notes `Date.now` is vulnerable to wall-clock jumps, while server/store
  // `startedAt` timestamps are often epoch ms. Defaulting to `Date.now` for epoch compatibility
  // unless caller injects a monotonic `now` paired with monotonic `startedAt`.
  return Date.now();
}

export function useLiveStopwatch(
  startedAt: number | null,
  running: boolean,
  now: () => number = defaultClock,
): number | null {
  // CHECK: Original code put `now` in `useEffect` dependencies, resetting the 100ms interval on
  // every render when callers passed an inline function. Storing `now` in a ref avoids resets.
  const nowRef = useRef(now);
  nowRef.current = now;

  const [tick, setTick] = useState<number | null>(() =>
    startedAt === null ? null : nowRef.current(),
  );

  useEffect(() => {
    if (startedAt === null) {
      setTick(null);
      return;
    }
    setTick(nowRef.current());
    if (!running) return;
    const id = setInterval(() => {
      setTick(nowRef.current());
    }, STOPWATCH_TICK_MS);
    return () => clearInterval(id);
  }, [startedAt, running]);

  if (startedAt === null || tick === null) return null;
  return Math.max(0, tick - startedAt);
}

export function formatDurationCompact(ms: number, live: boolean): string {
  const safe = Math.max(0, ms);
  // CHECK: Original code checked `safe < 1000` before `Math.round(safe)`, formatting 999.5..999.9ms
  // as `"1000ms"` instead of `"1.0s"`. Checking `rounded < 1000` fixes that boundary.
  const rounded = Math.round(safe);
  if (!live && rounded < 1000) {
    return `${rounded}ms`;
  }
  if (safe < 60_000) {
    return `${(Math.floor(safe / 100) / 10).toFixed(1)}s`;
  }
  const totalSeconds = Math.floor(safe / 1000);
  const minutes = Math.floor(totalSeconds / 60);
  const seconds = totalSeconds % 60;
  return `${minutes}m ${String(seconds).padStart(2, "0")}s`;
}
