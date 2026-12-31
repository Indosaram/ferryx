import { useCallback, useEffect, useRef, useState } from "react";

import {
  DEFAULT_WORKSPACE_ID,
  isStructuredIpcError,
  isTauriRuntime,
  listWorktrees,
  onWorktreeChanged,
  toIpcError,
} from "../lib/tauri";
import { ensureTerminalEvents } from "../lib/terminalEvents";
import { switchDebug } from "../lib/switchDebug";
import type { StructuredIpcError, Worktree, WorktreeChangedPayload } from "../lib/types";
import { tr } from "../mail/app/i18n/language";
import { canonicalWorktreeKey } from "./workspaceStore";

export type WorkspaceRuntimeServices = {
  ensureTerminalEvents: () => Promise<void>;
  /** Null when the owner could not say which worktrees exist, as opposed to an answer without any. */
  listWorktrees: (workspaceId: string) => Promise<Worktree[] | null>;
  onWorktreeChanged: (handler: (payload: WorktreeChangedPayload) => void) => Promise<() => void>;
  isTauriRuntime: () => boolean;
};

type UseWorkspaceRuntimeOptions = {
  workspaceId?: string;
  activeWorktreePath: string | null;
  /** Answers with the rows the store holds afterwards. */
  syncWorktrees: (listed: Worktree[] | null, options?: { root?: Worktree | null }) => Promise<Worktree[] | void>;
  ensureTabForWorktree: (worktree: Worktree, options?: { allowCreate?: boolean }) => Promise<string | null>;
  /// Synthesized primary "worktree" for plain (non-Git) workspaces whose root
  /// is the project folder itself. Used when the backend lists no worktrees.
  plainRootWorktree?: Worktree | null;
  /** Direct SSH exposes its root only; never ask the local Git manager to list it. */
  rootOnly?: boolean;
  /// Workspace ID the backend registry has accepted. Listing worktrees before
  /// registration completes fails with WORKSPACE_NOT_FOUND and leaves the
  /// sidebar empty, so syncing waits for this to match `workspaceId`.
  registeredWorkspaceId?: string | null;
  /** Names the owner while it can be asked, null while it cannot; a new name lists again. */
  ownerReadyKey?: string | null;
  /** True while the caller itself decides when to list again, so a window focus must not. */
  isFocusRefreshHeld?: () => boolean;
  /** Fired when the current generation's refresh completes cleanly (after any retries). */
  onRefreshSuccess?: (workspaceId: string, result: { authoritative: boolean }) => void;
  /** Fired when the current generation's refresh fails (after any retries). */
  onRefreshError?: (workspaceId: string, error: unknown) => void;
  services?: WorkspaceRuntimeServices;
};

const defaultServices: WorkspaceRuntimeServices = {
  ensureTerminalEvents,
  listWorktrees,
  onWorktreeChanged,
  isTauriRuntime,
};

const PREVIEW_WORKTREE: Worktree = {
  path: ".",
  head: "main",
  branch: "refs/heads/main",
  bare: false,
  detached: false,
  locked: null,
  prunable: null,
};

/// A host answers CAPACITY_EXCEEDED while its bounded read slots are busy (a startup burst).
/// That refusal is retryable; without a retry the worktree list stays empty until next focus.
const CAPACITY_RETRY_DELAYS_MS = [250, 500, 1000, 2000, 4000];

async function listWithCapacityRetry(
  list: () => Promise<Worktree[] | null>,
  isCurrent: () => boolean,
): Promise<{ listed: Worktree[] | null } | null> {
  for (let attempt = 0; ; attempt += 1) {
    if (!isCurrent()) return null;
    try {
      return { listed: await list() };
    } catch (error) {
      const delay = CAPACITY_RETRY_DELAYS_MS[attempt];
      if (delay === undefined || toIpcError(error).code !== "CAPACITY_EXCEEDED" || !isCurrent()) throw error;
      await new Promise((resolve) => setTimeout(resolve, delay));
    }
  }
}

function extractErrorMessage(error: unknown): string {
  if (typeof error === "string") return error;
  if (error instanceof Error) return error.message;
  if (isStructuredIpcError(error)) return error.message;
  if (error && typeof error === "object") {
    if ("message" in error && typeof (error as { message?: unknown }).message === "string") {
      return (error as { message: string }).message;
    }
    try {
      return JSON.stringify(error);
    } catch {
      return String(error);
    }
  }
  return String(error);
}

function sanitizeDebugDetails(details: Record<string, unknown>): Record<string, unknown> {
  const sanitized: Record<string, unknown> = {};
  for (const [key, value] of Object.entries(details)) {
    if (typeof value === "string") {
      sanitized[key] = value.length > 500 ? `${value.slice(0, 500)}...` : value;
    } else {
      try {
        JSON.stringify(value);
        sanitized[key] = value;
      } catch {
        const str = String(value);
        sanitized[key] = str.length > 500 ? `${str.slice(0, 500)}...` : str;
      }
    }
  }
  return sanitized;
}

export function useWorkspaceRuntime({
  workspaceId = DEFAULT_WORKSPACE_ID,
  activeWorktreePath,
  syncWorktrees,
  ensureTabForWorktree,
  plainRootWorktree = null,
  rootOnly = false,
  registeredWorkspaceId,
  ownerReadyKey = null,
  isFocusRefreshHeld,
  onRefreshSuccess,
  onRefreshError,
  services = defaultServices,
}: UseWorkspaceRuntimeOptions) {
  const [runtimeError, setRuntimeError] = useState<StructuredIpcError | null>(null);
  const activeWorktreePathRef = useRef(activeWorktreePath);
  const refreshInFlightRef = useRef<{ workspaceId: string; promise: Promise<void> } | null>(null);
  // A->B->A can leave an older refresh for the same workspace still pending;
  // only the newest generation per workspace may sync its result.
  const refreshGenerationRef = useRef(new Map<string, number>());
  const currentWorkspaceIdRef = useRef(workspaceId);
  currentWorkspaceIdRef.current = workspaceId;
  activeWorktreePathRef.current = activeWorktreePath;
  const registrationHandoffWorkspaceRef = useRef<string | null>(null);
  useEffect(() => {
    return () => {
      registrationHandoffWorkspaceRef.current = null;
    };
  }, [workspaceId]);

  const syncWorktreesRef = useRef(syncWorktrees);
  syncWorktreesRef.current = syncWorktrees;
  const ensureTabForWorktreeRef = useRef(ensureTabForWorktree);
  ensureTabForWorktreeRef.current = ensureTabForWorktree;
  const onRefreshSuccessRef = useRef(onRefreshSuccess);
  onRefreshSuccessRef.current = onRefreshSuccess;
  const onRefreshErrorRef = useRef(onRefreshError);
  onRefreshErrorRef.current = onRefreshError;
  const servicesRef = useRef(services);
  servicesRef.current = services;

  const reportRuntimeError = useCallback((error: unknown) => {
    const ipcError = toIpcError(error);
    const sanitizedDetails = sanitizeDebugDetails(ipcError.details ?? {});
    switchDebug("workspace.runtime.error", {
      workspaceId: currentWorkspaceIdRef.current,
      error: extractErrorMessage(error),
      code: ipcError.code,
      ...sanitizedDetails,
    });
    const finalError =
      ipcError.code === "AGENT_SESSION_CONFLICT"
        ? {
            ...ipcError,
            message: tr(
              "This conversation is already open in another terminal — switch to that tab or close it to resume here.",
              "이 대화가 다른 터미널에서 이미 열려 있습니다. 여기서 이어가려면 그 탭으로 전환하거나 닫으세요.",
            ),
          }
        : { ...ipcError };
    setRuntimeError(finalError);
  }, []);
  const reportRuntimeErrorRef = useRef(reportRuntimeError);
  reportRuntimeErrorRef.current = reportRuntimeError;

  // Callers may build this per render; depending on the object identity would
  // re-run the initialize effect (listener re-registration + refresh) forever.
  const plainRootRef = useRef(plainRootWorktree);
  plainRootRef.current = plainRootWorktree;
  const rootOnlyRef = useRef(rootOnly);
  rootOnlyRef.current = rootOnly;

  const refreshWorktrees = useCallback(
    (options?: { allowCreate?: boolean; registrationHandoff?: boolean }) => {
      if (options?.registrationHandoff) {
        registrationHandoffWorkspaceRef.current = workspaceId;
      }
      // Dedupe only within one workspace: a refresh started for the previous
      // project must never be handed to its replacement, and its result must
      // never be synced into the workspace that replaced it.
      const inFlight = refreshInFlightRef.current;
      if (inFlight && inFlight.workspaceId === workspaceId) {
        switchDebug("worktree.refresh.deduped", { workspaceId });
        return inFlight.promise;
      }

      const generation = (refreshGenerationRef.current.get(workspaceId) ?? 0) + 1;
      refreshGenerationRef.current.set(workspaceId, generation);
      const isCurrent = () =>
        currentWorkspaceIdRef.current === workspaceId &&
        refreshGenerationRef.current.get(workspaceId) === generation;

      const listForWorkspace = servicesRef.current.listWorktrees;

      const refreshPromise = (async () => {
        let stage = "list";
        try {
          switchDebug("worktree.refresh.start", {
            workspaceId,
            generation,
            allowCreate: options?.allowCreate ?? true,
            activeWorktreePath: activeWorktreePathRef.current,
          });
          const outcome = rootOnlyRef.current
            ? { listed: [] as Worktree[] }
            : await listWithCapacityRetry(() => listForWorkspace(workspaceId), isCurrent);
          if (outcome === null || !isCurrent()) return;
          const listed = outcome.listed;
          switchDebug("worktree.refresh.listed", {
            workspaceId,
            generation,
            listedCount: listed?.length ?? null,
            listedPaths: listed?.map((worktree) => worktree.path) ?? null,
            current: isCurrent(),
          });
          stage = "sync";
          const root = plainRootRef.current;
          const rows = listed?.length === 0 && !root && !servicesRef.current.isTauriRuntime() ? [PREVIEW_WORKTREE] : listed;
          switchDebug("worktree.refresh.sync.start", {
            workspaceId,
            generation,
            worktreeCount: rows?.length ?? null,
          });
          // The root of a plain folder is not a listing: the store keeps what it holds beside it.
          const held = await (rows?.length ? syncWorktreesRef.current(rows) : syncWorktreesRef.current(rows, { root }));
          const worktrees = Array.isArray(held) ? held : rows?.length ? rows : root ? [root] : [];
          switchDebug("worktree.refresh.sync.complete", {
            workspaceId,
            generation,
            current: isCurrent(),
          });
          if (!isCurrent()) return;
          stage = "ensure";
          const preferred = worktrees.find((worktree) => canonicalWorktreeKey(worktree.path) === canonicalWorktreeKey(activeWorktreePathRef.current ?? "")) ?? worktrees[0];
          if (preferred) {
            switchDebug("worktree.refresh.ensure.start", {
              workspaceId,
              generation,
              preferredPath: preferred.path,
              allowCreate: options?.allowCreate ?? true,
            });
            if (options && options.allowCreate !== undefined) {
              await ensureTabForWorktreeRef.current(preferred, options);
            } else {
              await ensureTabForWorktreeRef.current(preferred);
            }
          }
          if (!isCurrent()) return;
          switchDebug("worktree.refresh.complete", {
            workspaceId,
            generation,
            preferredPath: preferred?.path ?? null,
          });
          setRuntimeError(null);
          onRefreshSuccessRef.current?.(workspaceId, { authoritative: listed !== null });
        } catch (error) {
          const ipcError = toIpcError(error);
          switchDebug("worktree.refresh.error", {
            workspaceId,
            generation,
            stage,
            code: ipcError.code,
            message: ipcError.message,
            current: isCurrent(),
          });
          if (!isCurrent()) return;
          onRefreshErrorRef.current?.(workspaceId, error);
          reportRuntimeErrorRef.current(error);
        }
      })().finally(() => {
        if (refreshInFlightRef.current?.promise === refreshPromise) {
          refreshInFlightRef.current = null;
        }
      });

      refreshInFlightRef.current = { workspaceId, promise: refreshPromise };
      return refreshPromise;
    },
    [workspaceId],
  );

  const isFocusRefreshHeldRef = useRef(isFocusRefreshHeld);
  isFocusRefreshHeldRef.current = isFocusRefreshHeld;
  const refreshWorktreesRef = useRef(refreshWorktrees);
  refreshWorktreesRef.current = refreshWorktrees;

  // An owner that comes back is asked again: a listing it could not answer changed nothing.
  const ownerReadyRef = useRef({ workspaceId, ownerReadyKey });
  useEffect(() => {
    const previous = ownerReadyRef.current;
    ownerReadyRef.current = { workspaceId, ownerReadyKey };
    if (!ownerReadyKey || previous.workspaceId !== workspaceId || previous.ownerReadyKey === ownerReadyKey) return;
    const refresh = () => {
      if (currentWorkspaceIdRef.current === workspaceId) void refreshWorktreesRef.current({ allowCreate: false });
    };
    // A refresh under way may have asked before the owner was ready.
    const inFlight = refreshInFlightRef.current;
    if (inFlight?.workspaceId === workspaceId) void inFlight.promise.then(refresh);
    else refresh();
  }, [ownerReadyKey, workspaceId]);

  useEffect(() => {
    if (registeredWorkspaceId !== undefined && registeredWorkspaceId !== workspaceId) {
      switchDebug("workspace.runtime.gated", {
        workspaceId,
        registeredWorkspaceId: registeredWorkspaceId ?? null,
      });
      return;
    }

    let disposed = false;
    let unlistenWorktreeChanged: (() => void) | undefined;

    const initialize = async () => {
      // Consume the handoff marker synchronously before any await so early disposal
      // never leaks a skip flag onto a future mount.
      const skipInitialRefresh = registrationHandoffWorkspaceRef.current === workspaceId;
      registrationHandoffWorkspaceRef.current = null;
      switchDebug("workspace.runtime.initialize.start", { workspaceId });
      await servicesRef.current.ensureTerminalEvents();
      if (disposed) return;
      unlistenWorktreeChanged = await servicesRef.current.onWorktreeChanged((payload) => {
        // The rescan sweep emits events for every registered workspace; only
        // this workspace's events concern this runtime.
        if (payload.workspaceId !== workspaceId) return;
        switchDebug("worktree.changed.event", { workspaceId });
        void refreshWorktreesRef.current({ allowCreate: false });
      });
      if (disposed) {
        unlistenWorktreeChanged();
        return;
      }
      if (!skipInitialRefresh) {
        const initialAllowCreate = registeredWorkspaceId === undefined;
        await refreshWorktreesRef.current(initialAllowCreate ? undefined : { allowCreate: false });
      }
      switchDebug("workspace.runtime.initialize.complete", { workspaceId });
    };

    const handleFocus = () => {
      if (isFocusRefreshHeldRef.current?.()) return;
      void refreshWorktreesRef.current({ allowCreate: false });
    };

    window.addEventListener("focus", handleFocus);
    void initialize().catch((err) => reportRuntimeErrorRef.current(err));

    return () => {
      disposed = true;
      switchDebug("workspace.runtime.dispose", { workspaceId });
      window.removeEventListener("focus", handleFocus);
      unlistenWorktreeChanged?.();
    };
  }, [registeredWorkspaceId, workspaceId]);

  return { runtimeError, refreshWorktrees, reportRuntimeError };
}
