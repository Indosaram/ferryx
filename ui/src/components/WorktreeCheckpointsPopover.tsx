import { History, LoaderCircle, Plus, RefreshCw, RotateCcw, ShieldCheck, Trash2, X } from "lucide-react";
import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { createPortal } from "react-dom";
import { toast } from "sonner";

import { cn } from "../lib/cn";
import { floatingSurface } from "../lib/surface";
import {
  createWorktreeCheckpoint,
  deleteWorktreeCheckpoint,
  getWorktreeSettings,
  isTauriRuntime,
  listWorktreeCheckpoints,
  restoreWorktreeCheckpoint,
  setWorktreeSettings,
  type WorktreeCheckpoint,
  type WorktreeCheckpointCreateRequest,
  type WorktreeCheckpointListRequest,
  type WorktreeCheckpointRefRequest,
  type WorktreeCheckpointRestoreResult,
} from "../lib/tauri";
import { toastError } from "../lib/toastError";
import type { WorktreeIdentity } from "../lib/types";
import {
  AUTO_PRE_RESTORE_CHECKPOINT_PREFIX,
  classifyWorktreeCheckpoint,
  formatCheckpointDisplayLabel,
  formatCheckpointTimestamp,
  readAutoTurnCheckpointsEnabled,
  writeAutoTurnCheckpointsEnabled,
  type WorktreeCheckpointKind,
} from "../lib/worktreeCheckpoints";
import { IconButton } from "./ui/IconButton";
import { useModalDialog } from "./useModalDialog";

export type WorktreeCheckpointsApi = {
  readonly list: (request: WorktreeCheckpointListRequest) => Promise<WorktreeCheckpoint[]>;
  readonly create: (request: WorktreeCheckpointCreateRequest) => Promise<WorktreeCheckpoint>;
  readonly restore: (request: WorktreeCheckpointRefRequest) => Promise<WorktreeCheckpointRestoreResult>;
  readonly remove: (request: WorktreeCheckpointRefRequest) => Promise<void>;
  readonly setAutoTurnEnabled?: (workspaceId: string, enabled: boolean) => Promise<void>;
};

const DEFAULT_API: WorktreeCheckpointsApi = {
  list: listWorktreeCheckpoints,
  create: createWorktreeCheckpoint,
  restore: restoreWorktreeCheckpoint,
  remove: deleteWorktreeCheckpoint,
  setAutoTurnEnabled: async (workspaceId, enabled) => {
    if (!isTauriRuntime()) return;
    const current = await getWorktreeSettings(workspaceId);
    await setWorktreeSettings({
      workspaceId,
      branchPrefix: current.configuredPrefix,
      setupCommand: current.setupCommand,
      autoTurnCheckpoints: enabled,
    });
  },
};

type CheckpointFilter = "all" | "manual" | "turn";

const KIND_BADGE: Record<WorktreeCheckpointKind, { readonly label: string; readonly className: string }> = {
  manual: {
    label: "Manual",
    className: "bg-primary/15 text-primary",
  },
  turn: {
    label: "Turn",
    className: "bg-status-working/15 text-status-working",
  },
  safety: {
    label: "Safety",
    className: "bg-status-warning/15 text-status-warning",
  },
};

export type WorktreeCheckpointsPopoverProps = {
  readonly workspaceId: string;
  readonly worktree: WorktreeIdentity;
  readonly worktreeLabel?: string;
  readonly anchorEl?: HTMLElement | null;
  readonly onClose: () => void;
  readonly onRestored?: (result: WorktreeCheckpointRestoreResult) => void;
  readonly onCheckpointsChanged?: (checkpoints: WorktreeCheckpoint[]) => void;
  readonly api?: WorktreeCheckpointsApi;
};

export function WorktreeCheckpointsPopover({
  workspaceId,
  worktree,
  worktreeLabel,
  anchorEl = null,
  onClose,
  onRestored,
  onCheckpointsChanged,
  api = DEFAULT_API,
}: WorktreeCheckpointsPopoverProps) {
  const [checkpoints, setCheckpoints] = useState<WorktreeCheckpoint[]>([]);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);
  const [labelInput, setLabelInput] = useState("");
  const [creating, setCreating] = useState(false);
  const [filter, setFilter] = useState<CheckpointFilter>("all");
  const [pendingRestore, setPendingRestore] = useState<WorktreeCheckpoint | null>(null);
  const [restoringRef, setRestoringRef] = useState<string | null>(null);
  const [deletingRef, setDeletingRef] = useState<string | null>(null);
  const [autoTurnEnabled, setAutoTurnEnabled] = useState<boolean>(() => readAutoTurnCheckpointsEnabled());
  const [position, setPosition] = useState<{ readonly left: number; readonly top: number } | null>(null);
  const containerRef = useRef<HTMLDivElement | null>(null);

  const busy = creating || restoringRef !== null || deletingRef !== null;
  const { dialogRef } = useModalDialog({
    onEscape: () => {
      if (pendingRestore) {
        setPendingRestore(null);
      } else {
        onClose();
      }
    },
    dismissible: !busy,
  });

  const attachRef = useCallback(
    (node: HTMLDivElement | null) => {
      containerRef.current = node;
      dialogRef(node);
    },
    [dialogRef],
  );

  const refresh = useCallback(async () => {
    setLoading(true);
    setError(null);
    try {
      const items = await api.list({ workspaceId, worktree });
      setCheckpoints(items);
      onCheckpointsChanged?.(items);
    } catch (reason: unknown) {
      const message = reason instanceof Error ? reason.message : "Could not load checkpoints.";
      setError(message);
    } finally {
      setLoading(false);
    }
  }, [api, onCheckpointsChanged, workspaceId, worktree]);

  useEffect(() => {
    void refresh();
  }, [refresh]);

  useLayoutEffect(() => {
    if (typeof window === "undefined") return;
    const POPOVER_WIDTH = 380;
    const MARGIN = 8;
    if (anchorEl) {
      const rect = anchorEl.getBoundingClientRect();
      const left = Math.max(
        MARGIN,
        Math.min(rect.left, window.innerWidth - POPOVER_WIDTH - MARGIN),
      );
      const top = Math.max(MARGIN, Math.min(rect.bottom + 6, window.innerHeight - 160));
      setPosition({ left, top });
    } else {
      setPosition({
        left: Math.max(MARGIN, window.innerWidth - POPOVER_WIDTH - 16),
        top: 48,
      });
    }
  }, [anchorEl]);

  useEffect(() => {
    if (typeof document === "undefined") return;
    const handlePointerDown = (event: PointerEvent) => {
      if (busy) return;
      const target = event.target as Node | null;
      if (!target) return;
      if (containerRef.current?.contains(target)) return;
      if (anchorEl?.contains(target)) return;
      onClose();
    };
    document.addEventListener("pointerdown", handlePointerDown);
    return () => document.removeEventListener("pointerdown", handlePointerDown);
  }, [anchorEl, busy, onClose]);

  const counts = useMemo(() => {
    let manual = 0;
    let turn = 0;
    for (const cp of checkpoints) {
      const kind = classifyWorktreeCheckpoint(cp);
      if (kind === "turn") turn += 1;
      else manual += 1;
    }
    return { all: checkpoints.length, manual, turn };
  }, [checkpoints]);

  const visibleCheckpoints = useMemo(() => {
    if (filter === "all") return checkpoints;
    return checkpoints.filter((cp) => {
      const kind = classifyWorktreeCheckpoint(cp);
      return filter === "turn" ? kind === "turn" : kind !== "turn";
    });
  }, [checkpoints, filter]);

  const handleCreate = async (event: React.FormEvent) => {
    event.preventDefault();
    if (creating) return;
    setCreating(true);
    setError(null);
    try {
      const trimmed = labelInput.trim();
      const created = await api.create({
        workspaceId,
        worktree,
        label: trimmed.length > 0 ? trimmed : null,
      });
      setLabelInput("");
      const next = [created, ...checkpoints.filter((cp) => cp.refName !== created.refName)];
      setCheckpoints(next);
      onCheckpointsChanged?.(next);
      toast.success(`Saved checkpoint "${created.label}"`);
    } catch (reason: unknown) {
      toastError(reason, "Couldn't create worktree checkpoint.");
      setError(reason instanceof Error ? reason.message : "Couldn't create checkpoint.");
    } finally {
      setCreating(false);
    }
  };

  const handleConfirmRestore = async () => {
    if (!pendingRestore || restoringRef) return;
    const target = pendingRestore;
    setRestoringRef(target.refName);
    setError(null);
    try {
      const result = await api.restore({
        workspaceId,
        worktree,
        refName: target.refName,
      });
      setPendingRestore(null);
      toast.success(
        `Restored "${formatCheckpointDisplayLabel(result)}" (safety snapshot: ${result.safetyCheckpoint.id})`,
      );
      onRestored?.(result);
      await refresh();
    } catch (reason: unknown) {
      toastError(reason, "Couldn't restore worktree checkpoint.");
      setError(reason instanceof Error ? reason.message : "Couldn't restore checkpoint.");
    } finally {
      setRestoringRef(null);
    }
  };

  const handleDelete = async (checkpoint: WorktreeCheckpoint) => {
    if (deletingRef) return;
    setDeletingRef(checkpoint.refName);
    setError(null);
    try {
      await api.remove({
        workspaceId,
        worktree,
        refName: checkpoint.refName,
      });
      if (pendingRestore?.refName === checkpoint.refName) {
        setPendingRestore(null);
      }
      const next = checkpoints.filter((cp) => cp.refName !== checkpoint.refName);
      setCheckpoints(next);
      onCheckpointsChanged?.(next);
      toast.success(`Deleted checkpoint "${formatCheckpointDisplayLabel(checkpoint)}"`);
    } catch (reason: unknown) {
      toastError(reason, "Couldn't delete worktree checkpoint.");
      setError(reason instanceof Error ? reason.message : "Couldn't delete checkpoint.");
    } finally {
      setDeletingRef(null);
    }
  };

  const handleToggleAutoTurn = () => {
    const next = !autoTurnEnabled;
    setAutoTurnEnabled(next);
    writeAutoTurnCheckpointsEnabled(next);
    void api.setAutoTurnEnabled?.(workspaceId, next).catch(() => undefined);
  };

  if (typeof document === "undefined") return null;

  return createPortal(
    <div
      ref={attachRef}
      role="dialog"
      aria-modal="true"
      aria-label="Worktree checkpoints"
      data-testid="worktree-checkpoints-popover"
      style={position ? { left: position.left, top: position.top } : undefined}
      className={floatingSurface(
        "fixed z-50 flex max-h-[72vh] w-[380px] max-w-[calc(100vw-1rem)] flex-col rounded-xl p-0 focus-visible:outline-none",
      )}
    >
      <div className="flex shrink-0 items-center gap-2 border-b border-border px-3 py-2">
        <History aria-hidden="true" className="size-3.5 shrink-0 text-muted-foreground" />
        <div className="min-w-0 flex-1">
          <h2 className="truncate text-[12px] font-semibold text-foreground">Checkpoints</h2>
          {worktreeLabel ? (
            <p className="truncate text-[10px] text-muted-foreground">{worktreeLabel}</p>
          ) : null}
        </div>
        <IconButton
          label="Refresh checkpoints"
          size="sm"
          disabled={loading}
          onClick={() => void refresh()}
        >
          <RefreshCw className={cn("size-3.5", loading && "animate-spin motion-reduce:animate-none")} />
        </IconButton>
        <IconButton label="Close checkpoints" size="sm" disabled={busy} onClick={onClose}>
          <X className="size-3.5" />
        </IconButton>
      </div>

      <form
        onSubmit={(event) => void handleCreate(event)}
        className="flex shrink-0 items-center gap-1.5 border-b border-border px-3 py-2"
      >
        <input
          type="text"
          value={labelInput}
          onChange={(event) => setLabelInput(event.target.value)}
          placeholder="Snapshot label (optional)"
          aria-label="Checkpoint label"
          data-testid="checkpoint-label-input"
          disabled={creating}
          className="h-7 min-w-0 flex-1 rounded-md border border-border bg-background px-2 text-[11px] text-foreground placeholder:text-muted-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
        />
        <button
          type="submit"
          data-testid="checkpoint-create-button"
          disabled={creating}
          className="inline-flex h-7 shrink-0 items-center gap-1 rounded-md bg-primary px-2.5 text-[11px] font-medium text-primary-foreground transition-opacity hover:opacity-90 disabled:opacity-50 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
        >
          {creating ? (
            <LoaderCircle aria-hidden="true" className="size-3 animate-spin motion-reduce:animate-none" />
          ) : (
            <Plus aria-hidden="true" className="size-3" />
          )}
          Snapshot
        </button>
      </form>

      <div className="flex shrink-0 items-center gap-1 border-b border-border/60 px-3 py-1.5 text-[11px]">
        {(
          [
            { id: "all", label: `All (${counts.all})` },
            { id: "manual", label: `Manual (${counts.manual})` },
            { id: "turn", label: `Turn (${counts.turn})` },
          ] as const
        ).map((tab) => (
          <button
            key={tab.id}
            type="button"
            data-testid={`checkpoint-filter-${tab.id}`}
            aria-pressed={filter === tab.id}
            onClick={() => setFilter(tab.id)}
            className={cn(
              "rounded-md px-2 py-0.5 text-[11px] transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
              filter === tab.id
                ? "bg-accent font-medium text-foreground"
                : "text-muted-foreground hover:bg-accent/50 hover:text-foreground",
            )}
          >
            {tab.label}
          </button>
        ))}
      </div>

      {pendingRestore ? (
        <div
          role="alertdialog"
          aria-label="Confirm checkpoint restore"
          data-testid="checkpoint-restore-confirm"
          className="shrink-0 border-b border-border bg-card px-3 py-2.5 text-[11px]"
        >
          <div className="flex items-start gap-2">
            <ShieldCheck aria-hidden="true" className="mt-0.5 size-4 shrink-0 text-status-warning" />
            <div className="min-w-0 flex-1">
              <p className="font-semibold text-foreground">
                Restore "{formatCheckpointDisplayLabel(pendingRestore)}"?
              </p>
              <p className="mt-1 leading-relaxed text-muted-foreground">
                Working tree files will be restored to commit{" "}
                <span className="font-mono">{pendingRestore.commitOid.slice(0, 7)}</span>. A
                pre-restore safety snapshot (
                <span className="font-mono">
                  {AUTO_PRE_RESTORE_CHECKPOINT_PREFIX}
                  {pendingRestore.id}
                </span>
                ) is captured automatically before overwriting files so you can undo this restore.
              </p>
              <div className="mt-2 flex items-center gap-1.5">
                <button
                  type="button"
                  data-testid="checkpoint-restore-confirm-button"
                  disabled={restoringRef !== null}
                  onClick={() => void handleConfirmRestore()}
                  className="inline-flex h-6 items-center gap-1 rounded-md bg-primary px-2.5 text-[11px] font-medium text-primary-foreground hover:opacity-90 disabled:opacity-50 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
                >
                  {restoringRef ? (
                    <LoaderCircle aria-hidden="true" className="size-3 animate-spin motion-reduce:animate-none" />
                  ) : (
                    <RotateCcw aria-hidden="true" className="size-3" />
                  )}
                  Restore files
                </button>
                <button
                  type="button"
                  data-testid="checkpoint-restore-cancel-button"
                  disabled={restoringRef !== null}
                  onClick={() => setPendingRestore(null)}
                  className="h-6 rounded-md border border-border px-2 text-[11px] text-muted-foreground hover:bg-accent hover:text-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
                >
                  Cancel
                </button>
              </div>
            </div>
          </div>
        </div>
      ) : null}

      <div className="min-h-0 flex-1 overflow-y-auto px-2.5 py-2 text-[12px] scrollbar-sleek">
        {error ? (
          <div
            role="alert"
            data-testid="checkpoint-error"
            className="mb-2 flex items-center justify-between gap-2 rounded-lg border border-destructive/40 bg-destructive/10 px-2.5 py-1.5 text-[11px] text-destructive"
          >
            <span className="min-w-0 truncate">{error}</span>
            <button
              type="button"
              onClick={() => void refresh()}
              className="shrink-0 underline hover:no-underline"
            >
              Retry
            </button>
          </div>
        ) : null}

        {loading && checkpoints.length === 0 ? (
          <div data-testid="checkpoint-loading" className="flex items-center justify-center gap-2 py-6 text-[11px] text-muted-foreground">
            <LoaderCircle aria-hidden="true" className="size-3.5 animate-spin motion-reduce:animate-none" />
            Loading checkpoints…
          </div>
        ) : visibleCheckpoints.length === 0 ? (
          <div data-testid="checkpoint-empty" className="px-3 py-6 text-center text-[11px] text-muted-foreground">
            {checkpoints.length === 0
              ? "No checkpoints yet. Create a manual snapshot above or start an agent turn."
              : "No checkpoints match this filter."}
          </div>
        ) : (
          <ul className="flex flex-col gap-1" data-testid="checkpoint-list">
            {visibleCheckpoints.map((cp) => {
              const kind = classifyWorktreeCheckpoint(cp);
              const badge = KIND_BADGE[kind];
              const isRestoring = restoringRef === cp.refName;
              const isDeleting = deletingRef === cp.refName;
              return (
                <li
                  key={cp.refName}
                  data-testid="checkpoint-row"
                  data-checkpoint-kind={kind}
                  data-checkpoint-id={cp.id}
                  className="group flex items-center gap-2 rounded-lg border border-border/60 bg-card/60 px-2.5 py-1.5 transition-colors hover:border-border hover:bg-card"
                >
                  <div className="min-w-0 flex-1">
                    <div className="flex items-center gap-1.5">
                      <span
                        data-testid="checkpoint-kind-badge"
                        className={cn(
                          "shrink-0 rounded px-1.5 py-0.25 text-[10px] font-medium leading-tight",
                          badge.className,
                        )}
                      >
                        {badge.label}
                      </span>
                      <span className="min-w-0 truncate text-[11px] font-medium text-foreground">
                        {formatCheckpointDisplayLabel(cp)}
                      </span>
                    </div>
                    <div className="mt-0.5 flex items-center gap-2 text-[10px] text-muted-foreground">
                      <span>{formatCheckpointTimestamp(cp.createdMs)}</span>
                      <span className="font-mono">{cp.treeOid.slice(0, 7)}</span>
                    </div>
                  </div>
                  <div className="flex shrink-0 items-center gap-1">
                    <button
                      type="button"
                      data-testid="checkpoint-restore-button"
                      disabled={busy}
                      onClick={() => setPendingRestore(cp)}
                      className="inline-flex h-6 items-center gap-1 rounded-md border border-border bg-background px-2 text-[10px] font-medium text-foreground transition-colors hover:bg-accent disabled:opacity-50 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
                    >
                      {isRestoring ? (
                        <LoaderCircle aria-hidden="true" className="size-3 animate-spin motion-reduce:animate-none" />
                      ) : (
                        <RotateCcw aria-hidden="true" className="size-3" />
                      )}
                      Restore
                    </button>
                    <IconButton
                      label={`Delete checkpoint ${formatCheckpointDisplayLabel(cp)}`}
                      data-testid="checkpoint-delete-button"
                      size="sm"
                      disabled={busy}
                      className="size-6 hover:text-destructive"
                      onClick={() => void handleDelete(cp)}
                    >
                      {isDeleting ? (
                        <LoaderCircle aria-hidden="true" className="size-3 animate-spin motion-reduce:animate-none" />
                      ) : (
                        <Trash2 aria-hidden="true" className="size-3" />
                      )}
                    </IconButton>
                  </div>
                </li>
              );
            })}
          </ul>
        )}
      </div>

      <div className="flex shrink-0 items-center justify-between gap-2 border-t border-border px-3 py-2 text-[11px]">
        <span className="text-muted-foreground">Auto-checkpoint on agent turns</span>
        <button
          type="button"
          role="switch"
          aria-checked={autoTurnEnabled}
          aria-label="Auto-checkpoint on agent turns"
          data-testid="checkpoint-auto-turn-toggle"
          onClick={handleToggleAutoTurn}
          className={cn(
            "relative inline-flex h-4 w-7 shrink-0 items-center rounded-full transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
            autoTurnEnabled ? "bg-primary" : "bg-muted-foreground/30",
          )}
        >
          <span
            aria-hidden="true"
            className={cn(
              "inline-block size-3 rounded-full bg-background transition-transform",
              autoTurnEnabled ? "translate-x-3.5" : "translate-x-0.5",
            )}
          />
        </button>
      </div>
    </div>,
    document.body,
  );
}

export type WorktreeCheckpointsButtonProps = {
  readonly workspaceId: string;
  readonly worktree: WorktreeIdentity;
  readonly worktreeLabel?: string;
  readonly onRestored?: (result: WorktreeCheckpointRestoreResult) => void;
  readonly onCheckpointsChanged?: (checkpoints: WorktreeCheckpoint[]) => void;
  readonly api?: WorktreeCheckpointsApi;
  readonly className?: string;
};

/** Compact header button that toggles [`WorktreeCheckpointsPopover`]. */
export function WorktreeCheckpointsButton({
  workspaceId,
  worktree,
  worktreeLabel,
  onRestored,
  onCheckpointsChanged,
  api,
  className,
}: WorktreeCheckpointsButtonProps) {
  const [open, setOpen] = useState(false);
  const buttonRef = useRef<HTMLButtonElement | null>(null);

  return (
    <>
      <button
        ref={buttonRef}
        type="button"
        data-testid="worktree-checkpoints-trigger"
        aria-label="Worktree checkpoints"
        aria-haspopup="dialog"
        aria-expanded={open}
        title="Worktree checkpoints"
        onClick={() => setOpen((prev) => !prev)}
        className={cn(
          "no-drag inline-flex h-5 shrink-0 items-center gap-1 rounded-md px-1.5 text-[11px] text-muted-foreground transition-colors hover:bg-accent hover:text-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
          open && "bg-accent text-foreground",
          className,
        )}
      >
        <History aria-hidden="true" className="size-3 shrink-0" />
      </button>
      {open ? (
        <WorktreeCheckpointsPopover
          workspaceId={workspaceId}
          worktree={worktree}
          worktreeLabel={worktreeLabel}
          anchorEl={buttonRef.current}
          onClose={() => setOpen(false)}
          onRestored={onRestored}
          onCheckpointsChanged={onCheckpointsChanged}
          api={api}
        />
      ) : null}
    </>
  );
}

export type TurnRewindButtonProps = {
  readonly workspaceId: string;
  readonly worktree: WorktreeIdentity;
  readonly checkpoint: WorktreeCheckpoint;
  readonly onRestored?: (result: WorktreeCheckpointRestoreResult) => void;
  readonly restoreCheckpoint?: (
    request: WorktreeCheckpointRefRequest,
  ) => Promise<WorktreeCheckpointRestoreResult>;
};

/** Compact "Rewind files" button rendered on a chat turn header when a checkpoint matches. */
export function TurnRewindButton({
  workspaceId,
  worktree,
  checkpoint,
  onRestored,
  restoreCheckpoint = restoreWorktreeCheckpoint,
}: TurnRewindButtonProps) {
  const [confirming, setConfirming] = useState(false);
  const [restoring, setRestoring] = useState(false);

  const handleRestore = async () => {
    if (restoring) return;
    setRestoring(true);
    try {
      const result = await restoreCheckpoint({
        workspaceId,
        worktree,
        refName: checkpoint.refName,
      });
      setConfirming(false);
      toast.success(
        `Rewound files to "${formatCheckpointDisplayLabel(checkpoint)}" (safety snapshot: ${result.safetyCheckpoint.id})`,
      );
      onRestored?.(result);
    } catch (reason: unknown) {
      toastError(reason, "Couldn't rewind files to this turn.");
    } finally {
      setRestoring(false);
    }
  };

  if (confirming) {
    return (
      <div
        role="group"
        aria-label="Confirm rewind files"
        data-testid="turn-rewind-confirm"
        className="inline-flex flex-wrap items-center gap-1.5 rounded-md border border-border bg-card px-2 py-0.5 text-[11px] text-foreground"
      >
        <span className="text-muted-foreground">
          Rewind to {formatCheckpointDisplayLabel(checkpoint)}? Pre-restore safety snapshot saved
          automatically.
        </span>
        <button
          type="button"
          data-testid="turn-rewind-confirm-button"
          disabled={restoring}
          onClick={() => void handleRestore()}
          className="inline-flex h-5 items-center gap-1 rounded bg-primary px-2 text-[10px] font-medium text-primary-foreground hover:opacity-90 disabled:opacity-50 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
        >
          {restoring ? (
            <LoaderCircle aria-hidden="true" className="size-2.5 animate-spin motion-reduce:animate-none" />
          ) : (
            <RotateCcw aria-hidden="true" className="size-2.5" />
          )}
          Confirm
        </button>
        <button
          type="button"
          data-testid="turn-rewind-cancel-button"
          disabled={restoring}
          onClick={() => setConfirming(false)}
          className="h-5 rounded border border-border px-1.5 text-[10px] text-muted-foreground hover:bg-accent hover:text-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
        >
          Cancel
        </button>
      </div>
    );
  }

  return (
    <button
      type="button"
      data-testid="turn-rewind-files-button"
      data-checkpoint-id={checkpoint.id}
      title={`Rewind files to ${formatCheckpointDisplayLabel(checkpoint)} (auto-pre-restore safety snapshot will be created)`}
      onClick={() => setConfirming(true)}
      className="inline-flex h-5 items-center gap-1 rounded-md border border-border/70 bg-background/80 px-1.5 text-[10px] font-medium text-muted-foreground transition-colors hover:border-border hover:bg-accent hover:text-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
    >
      <RotateCcw aria-hidden="true" className="size-2.5 shrink-0" />
      <span>Rewind files</span>
    </button>
  );
}
