// The phone's worktree delete confirm: reads what the computer knows about the worktree, then
// sends DELETE /api/v1/workspace/worktrees through the same gateway that created it.
import { useEffect, useRef, useState } from "react";

import { ErrorNote } from "../components/ui/ErrorNote";
import { supervisorWorkBlocksDelete, WORKTREE_SUPERVISOR_WORK } from "../lib/rolePanes";
import { inUseElsewhereCopy } from "../lib/recoveryReasonCopy";
import { MobileSheet } from "./chat/MobileSheet";
import { errorDetail, plainError, type PlainError } from "../lib/userFacingError";
import { localized, tr } from "../mail/app/i18n/language";

export const WORKTREES_ROUTE = "/api/v1/workspace/worktrees";
/** An SSH project's checkouts are deleted permanently on the SSH host, never retired. */
export const SSH_WORKTREES_ROUTE = "/api/v1/workspace/ssh-worktrees";

/** One managed worktree row the phone can delete. The main checkout never becomes one. */
export type WorktreeDeleteTarget = {
  readonly machineId: string | null;
  readonly workspaceId: string;
  readonly wsId: string;
  readonly slug: string;
  readonly label: string;
};

export type WorktreeResponse = { readonly status: number; readonly body: string };

/** One request to the target machine's worktree routes; null when that computer is unreachable. */
export type WorktreeSend = (
  machineId: string | null,
  path: string,
  init: { readonly method: "GET" | "DELETE"; readonly body?: string },
) => Promise<WorktreeResponse | null>;

/** What `GET /worktrees/status` reported. Phone-paired devices are refused it, so it is optional. */
type Preview = {
  readonly revision: unknown;
  readonly dirtyCount: number | null;
  readonly liveSessionIds: readonly string[];
  /** Those of them another device controls, as far as that computer knows; an older one never says. */
  readonly elsewhereCount: number;
  /** The supervisor's work runs there too (its panes are not in `liveSessionIds`). */
  readonly supervisorWork: boolean;
  readonly branchMerged: boolean | null;
};

type PreviewState =
  | { readonly kind: "loading" }
  | { readonly kind: "ready"; readonly preview: Preview }
  | { readonly kind: "unavailable" };

/** Partial removals: the worktree is gone, so the phone treats them as a delete with a note. */
const PARTIAL_NOTES: Record<string, string> = localized({
  en: {
    WORKTREE_REMOVED_BRANCH_RETAINED: "The worktree was deleted, but its branch was kept.",
    WORKTREE_REMOVED_PRUNE_FAILED: "The worktree was deleted. Git will finish cleaning it up later.",
  },
  ko: {
    WORKTREE_REMOVED_BRANCH_RETAINED: "워크트리는 삭제되었지만 브랜치는 유지되었습니다.",
    WORKTREE_REMOVED_PRUNE_FAILED: "워크트리가 삭제되었습니다. 남은 정리는 Git이 나중에 마칩니다.",
  },
});

const REFUSAL_COPY: Record<string, string> = localized({
  en: {
    WORKTREE_BUSY: "A terminal is still open in this worktree. Close its terminals, then try again.",
    WORKTREE_LOCKED: "This worktree is locked on your computer. Unlock it there, then try again.",
    DIRTY_WORKTREE: "This worktree has uncommitted changes. Commit or discard them first.",
    UNMERGED_BRANCH: "Its branch has commits that aren't merged. Keep the branch, or merge it first.",
    WORKTREE_NOT_FOUND: "That worktree no longer exists.",
    STALE_REVISION: "The worktree list changed on your computer. Try again.",
  },
  ko: {
    WORKTREE_BUSY: "이 워크트리에 열려 있는 터미널이 있습니다. 터미널을 닫은 뒤 다시 시도하세요.",
    WORKTREE_LOCKED: "이 워크트리가 컴퓨터에서 잠겨 있습니다. 잠금을 푼 뒤 다시 시도하세요.",
    DIRTY_WORKTREE: "이 워크트리에 커밋하지 않은 변경 사항이 있습니다. 먼저 커밋하거나 취소하세요.",
    UNMERGED_BRANCH: "브랜치에 병합되지 않은 커밋이 있습니다. 브랜치를 유지하거나 먼저 병합하세요.",
    WORKTREE_NOT_FOUND: "그 워크트리는 더 이상 없습니다.",
    STALE_REVISION: "컴퓨터에서 워크트리 목록이 바뀌었습니다. 다시 시도하세요.",
  },
});

const SSH_REFUSAL_COPY: Record<string, string> = localized({
  en: {
    WORKTREE_BUSY: "A terminal of another computer or window still uses this worktree. Close it there, then try again.",
    WORKTREE_LOCKED: "This worktree is locked on the SSH host. Unlock it there, then try again.",
    WORKTREE_PANES_UNKNOWN: "Your computer can't tell where one of this project's terminals runs, so nothing was closed or deleted. Check that the SSH host is reachable, or close that terminal, then try again.",
    WORKTREE_PANES_CHANGED: "The terminals in this worktree changed since you opened this sheet, so it wasn't deleted. Open it again to see them.",
    WORKTREE_PANES_CLOSING: "The SSH host hasn't confirmed yet that this worktree's terminals are closed, so it wasn't deleted. Try again in a moment.",
    WORKTREE_PANE_CLOSE_FAILED: "Some terminals in this worktree couldn't be closed, so it wasn't deleted. Check that the SSH host is reachable, then try again.",
  },
  ko: {
    WORKTREE_BUSY: "다른 컴퓨터나 창의 터미널이 아직 이 워크트리를 사용 중입니다. 그곳에서 닫은 뒤 다시 시도하세요.",
    WORKTREE_LOCKED: "이 워크트리가 SSH 호스트에서 잠겨 있습니다. 잠금을 푼 뒤 다시 시도하세요.",
    WORKTREE_PANES_UNKNOWN: "이 프로젝트의 터미널 중 하나가 어디서 실행 중인지 확인할 수 없어 아무것도 닫거나 삭제하지 않았습니다. SSH 호스트 연결을 확인하거나 그 터미널을 닫은 뒤 다시 시도하세요.",
    WORKTREE_PANES_CHANGED: "이 창을 연 뒤 워크트리의 터미널이 바뀌어 삭제하지 않았습니다. 다시 열어 확인하세요.",
    WORKTREE_PANES_CLOSING: "SSH 호스트에서 이 워크트리의 터미널이 닫혔는지 아직 확인되지 않아 삭제하지 않았습니다. 잠시 후 다시 시도하세요.",
    WORKTREE_PANE_CLOSE_FAILED: "이 워크트리의 일부 터미널을 닫지 못해 삭제하지 않았습니다. SSH 호스트 연결을 확인한 뒤 다시 시도하세요.",
  },
});

function errorCode(body: string): string | null {
  try {
    const parsed = JSON.parse(body) as { error?: { code?: unknown } } | null;
    const code = parsed?.error?.code;
    return typeof code === "string" && code ? code : null;
  } catch (error) {
    if (error instanceof SyntaxError) return null;
    throw error;
  }
}

function parsePreview(body: string): Preview | null {
  try {
    const value = JSON.parse(body) as Record<string, unknown> | null;
    if (!value || typeof value !== "object") return null;
    const branch = value.branchDeletion as { merged?: unknown } | null | undefined;
    return {
      revision: value.revision ?? null,
      dirtyCount: typeof value.dirtyCount === "number" ? value.dirtyCount : null,
      liveSessionIds: Array.isArray(value.liveSessionIds)
        ? value.liveSessionIds.filter((id): id is string => typeof id === "string") : [],
      elsewhereCount: Array.isArray(value.elsewhereSessionIds) ? value.elsewhereSessionIds.length : 0,
      supervisorWork: value.supervisorWork === true,
      branchMerged: typeof branch?.merged === "boolean" ? branch.merged : null,
    };
  } catch (error) {
    if (error instanceof SyntaxError) return null;
    throw error;
  }
}

function plural(count: number, one: string, many: string): string {
  return `${count} ${count === 1 ? one : many}`;
}

export type WorktreeRetirementReceipt = {
  readonly id: string;
  readonly tier: "Archive" | "Trash";
  readonly autoPurgeAtMs: number | null;
};

export type RemoteWorktreeDeleteSheetProps = {
  readonly target: WorktreeDeleteTarget | null;
  readonly send: WorktreeSend;
  readonly retireCapable?: boolean;
  /** The computer accepts the SSH delete's named panes and ends them. */
  readonly sshPanesCapable?: boolean;
  readonly onClose: () => void;
  /** The worktree is gone; `note` names what was left behind by a partial removal. */
  readonly onDeleted: (
    target: WorktreeDeleteTarget,
    note: string | null,
    receipt?: WorktreeRetirementReceipt | null,
  ) => void;
  /** A refusal that means the list is out of date (the row is already gone, or it moved). */
  readonly onListStale?: (target: WorktreeDeleteTarget) => void;
};

function parseReceipt(body: string): WorktreeRetirementReceipt | null {
  try {
    const parsed = JSON.parse(body) as { receipt?: { id?: unknown; tier?: unknown; autoPurgeAtMs?: unknown } } | null;
    const r = parsed?.receipt;
    if (!r || typeof r.id !== "string" || !r.id) return null;
    const tier = r.tier === "Archive" || r.tier === "Trash" ? r.tier : "Trash";
    const autoPurgeAtMs = typeof r.autoPurgeAtMs === "number" ? r.autoPurgeAtMs : null;
    return { id: r.id, tier, autoPurgeAtMs };
  } catch (error) {
    if (error instanceof SyntaxError) return null;
    throw error;
  }
}

export function RemoteWorktreeDeleteSheet({
  target,
  send,
  retireCapable = false,
  sshPanesCapable = false,
  onClose,
  onDeleted,
  onListStale,
}: RemoteWorktreeDeleteSheetProps) {
  const [preview, setPreview] = useState<PreviewState>({ kind: "loading" });
  const [deleteBranch, setDeleteBranch] = useState(retireCapable);
  const [archiveConfirm, setArchiveConfirm] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<PlainError | string | null>(null);
  const sendRef = useRef(send);
  sendRef.current = send;

  useEffect(() => {
    setDeleteBranch(retireCapable);
    setArchiveConfirm(false);
    setBusy(false);
    setError(null);
    if (!target) return;
    setPreview({ kind: "loading" });
    let alive = true;
    const query = new URLSearchParams({ workspaceId: target.workspaceId, wsId: target.wsId, slug: target.slug });
    const route = target.workspaceId.startsWith("ssh:") ? SSH_WORKTREES_ROUTE : WORKTREES_ROUTE;
    sendRef.current(target.machineId, `${route}/status?${query.toString()}`, { method: "GET" })
      .then((response) => {
        if (!alive) return;
        const parsed = response && response.status === 200 ? parsePreview(response.body) : null;
        setPreview(parsed ? { kind: "ready", preview: parsed } : { kind: "unavailable" });
        // An SSH delete stays blocked without this answer, so the reason is shown.
        const code = parsed || !response || !target.workspaceId.startsWith("ssh:") ? null : errorCode(response.body);
        if (code) {
          const rawError = { status: response?.status, code };
          const specific = SSH_REFUSAL_COPY[code] ?? REFUSAL_COPY[code];
          setError(
            specific
              ? { text: specific, detail: errorDetail(rawError) }
              : plainError(rawError, tr("Couldn't check the worktree.", "워크트리를 확인하지 못했습니다.")),
          );
        }
      })
      .catch((reason: unknown) => {
        console.warn("Worktree status read failed", reason);
        if (alive) setPreview({ kind: "unavailable" });
      });
    return () => {
      alive = false;
    };
  }, [target, retireCapable]);

  const ready = preview.kind === "ready" ? preview.preview : null;
  const dirty = ready?.dirtyCount ?? 0;
  const live = ready?.liveSessionIds.length ?? 0;
  const elsewhere = inUseElsewhereCopy(live, ready?.elsewhereCount ?? 0);
  const branchUnmerged = ready?.branchMerged === false;
  const ssh = target?.workspaceId.startsWith("ssh:") ?? false;
  const needsArchive = ssh ? dirty > 0 : retireCapable && (dirty > 0 || (deleteBranch && branchUnmerged));
  // Like the desktop, an SSH delete waits for the host's report of what would be lost.
  const supervisorWork = ready?.supervisorWork === true;
  const blocked = supervisorWork
    || (ssh ? preview.kind !== "ready" : live > 0 || (!retireCapable && dirty > 0));

  const submit = async () => {
    if (!target || busy || blocked) return;
    if (needsArchive && !archiveConfirm) {
      setArchiveConfirm(true);
      return;
    }
    setBusy(true);
    setError(null);
    try {
      const response = await send(target.machineId, ssh ? SSH_WORKTREES_ROUTE : WORKTREES_ROUTE, {
        method: "DELETE",
        body: JSON.stringify(ssh ? {
          workspaceId: target.workspaceId,
          wsId: target.wsId,
          slug: target.slug,
          destructive: archiveConfirm,
          // Old computers refuse unknown fields.
          ...(sshPanesCapable ? { sessionIds: ready?.liveSessionIds ?? [] } : {}),
        } : {
          requestId: crypto.randomUUID(),
          workspaceId: target.workspaceId,
          worktree: { wsId: target.wsId, slug: target.slug },
          deleteBranch,
          ...(archiveConfirm ? { destructive: true } : {}),
          // Old computers refuse unknown fields, so both flags need the advertised capability.
          ...(retireCapable ? { receipt: true } : {}),
          ...(ready && ready.revision !== null ? { expectedRevision: ready.revision } : {}),
        }),
      });
      if (!response) {
        setError(tr("Couldn't reach that computer. Check that Ferryx is running on it.", "그 컴퓨터에 연결하지 못했습니다. Ferryx가 실행 중인지 확인하세요."));
        return;
      }
      if (response.status >= 200 && response.status < 300) {
        onDeleted(target, null, parseReceipt(response.body));
        return;
      }
      const code = errorCode(response.body);
      if ((ssh || retireCapable) && (code === "DIRTY_WORKTREE" || code === "UNMERGED_BRANCH") && !archiveConfirm) {
        setArchiveConfirm(true);
        return;
      }
      const partial = code ? PARTIAL_NOTES[code] : undefined;
      if (partial) {
        onDeleted(target, partial, parseReceipt(response.body));
        return;
      }
      console.warn("Worktree delete refused", response.status, code);
      if (code === "WORKTREE_NOT_FOUND" || code === "STALE_REVISION") onListStale?.(target);
      const rawError = { status: response.status, ...(code ? { code } : {}) };
      const specific =
        (code === WORKTREE_SUPERVISOR_WORK ? supervisorWorkBlocksDelete() : null) ??
        (code ? ((ssh && SSH_REFUSAL_COPY[code]) || REFUSAL_COPY[code]) : undefined);
      setError(
        specific
          ? { text: specific, detail: errorDetail(rawError) }
          : plainError(rawError, tr("Couldn't delete the worktree.", "워크트리를 삭제하지 못했습니다.")),
      );
    } catch (reason) {
      console.warn("Worktree delete failed", reason);
      setError(plainError(reason, tr("Couldn't delete the worktree.", "워크트리를 삭제하지 못했습니다.")));
    } finally {
      setBusy(false);
    }
  };

  return (
    <MobileSheet
      open={target !== null}
      onOpenChange={(open) => {
        if (!open && !busy) onClose();
      }}
      title="Delete worktree"
      ariaLabel="Delete worktree"
      testId="delete-worktree-sheet"
    >
      <div className="space-y-3 px-2 pb-3">
        <p className="text-sm text-chat-foreground">
          Delete <span className="font-medium">{target?.label}</span> from {ssh ? "the SSH host" : "your computer"}? Its files are removed.
          {ssh ? " This removes the worktree directory on the SSH host. The Git branch is kept." : ""}
        </p>
        {preview.kind === "loading" ? (
          <p role="status" className="text-sm text-chat-foreground-secondary">Checking for uncommitted changes…</p>
        ) : null}
        {dirty > 0 ? (
          <p data-testid="delete-worktree-dirty" className="rounded-lg bg-destructive/10 p-3 text-sm text-chat-foreground">
            {ssh
              ? `${plural(dirty, "file has", "files have")} uncommitted changes. Deletion discards uncommitted changes on the SSH host.`
              : retireCapable
              ? `${plural(dirty, "file has", "files have")} uncommitted changes. Archiving keeps them until you explicitly purge the retired worktree.`
              : `${plural(dirty, "file has", "files have")} uncommitted changes. Commit or discard them before deleting this worktree.`}
          </p>
        ) : null}
        {archiveConfirm && !ssh ? (
          <p data-testid="delete-worktree-archive-confirm" className="rounded-lg bg-destructive/10 p-3 text-sm text-chat-foreground">
            Confirm archive: this will move the worktree and its uncommitted or unmerged changes to Archive.
          </p>
        ) : null}
        {supervisorWork ? (
          <p data-testid="delete-worktree-supervisor-work" className="rounded-lg bg-destructive/10 p-3 text-sm text-chat-foreground">
            {supervisorWorkBlocksDelete()}
          </p>
        ) : live > 0 ? (
          <p data-testid="delete-worktree-live" className="rounded-lg bg-destructive/10 p-3 text-sm text-chat-foreground">
            {plural(live, "terminal is", "terminals are")} still open in this worktree. {ssh ? "Deleting it ends them." : "Close them before deleting it."}{elsewhere ? ` ${elsewhere}` : null}
          </p>
        ) : null}
        {ssh ? null : <label className="flex min-h-11 items-center gap-3 text-sm text-chat-foreground">
          <input
            type="checkbox"
            checked={deleteBranch}
            onChange={(event) => {
              setDeleteBranch(event.target.checked);
              setArchiveConfirm(false);
            }}
            disabled={busy || (branchUnmerged && !retireCapable)}
            className="size-5 shrink-0 accent-chat-danger"
          />
          <span>
            Also delete its branch
            {branchUnmerged ? (
              <span className="block text-chat-foreground-secondary">
                {retireCapable ? "The branch has unmerged commits; they are archived with the worktree." : "The branch has unmerged commits, so it is kept."}
              </span>
            ) : null}
          </span>
        </label>}
        {error ? (
          <ErrorNote error={error} className="rounded-lg bg-destructive/10 p-3 text-sm text-chat-foreground" />
        ) : null}
        <button
          type="button"
          data-testid="delete-worktree-confirm"
          disabled={busy || blocked || preview.kind === "loading"}
          onClick={() => void submit()}
          className="flex h-11 w-full items-center justify-center rounded-lg bg-chat-danger px-4 text-sm font-medium text-chat-screen transition-colors hover:bg-chat-danger/90 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:pointer-events-none disabled:opacity-50"
        >
          {busy
            ? "Deleting..."
            : ssh
              ? archiveConfirm ? "Delete worktree and discard changes permanently" : "Delete remote worktree"
              : archiveConfirm
              ? "Confirm Archive"
              : needsArchive
                ? "Archive worktree"
                : "Delete worktree"}
        </button>
      </div>
    </MobileSheet>
  );
}
