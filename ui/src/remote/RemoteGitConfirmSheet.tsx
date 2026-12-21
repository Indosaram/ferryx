// The phone's confirmation sheet for git writes on the paired computer. It only ever travels the
// paired end-to-end channel (`remoteFetchE2E`), addresses the worktree by `workspaceId` + slug
// (never a path), and follows the request-id, HEAD-fence and held-outcome rules of `lib/gitWriteTypes.ts`.
import { useCallback, useMemo, useState } from "react";

import {
  buildWriteConfirmation,
  confirmBlocker,
  GIT_ACTION_LABEL,
  GIT_HEAD_MOVED,
  isIrreversibleAction,
  isWriteAction,
  writeRepoId,
  type GitHeadState,
  type GitHubPrWriteReceipt,
  type GitLandingAction,
  type GitWriteOutcome,
  type LandResult,
  type WriteAction,
  type WriteConfirmation,
} from "../lib/gitWriteTypes";
import type { GitWriteReceipt } from "../lib/scopedContracts";
import { MobileSheet } from "./chat/MobileSheet";
import { useOverlayHistory } from "./home/usePhoneNavigation";
import { OPERATION_OUTCOME_UNKNOWN } from "../lib/canonicalOutcome";
import { cn } from "../lib/cn";
import type { StructuredIpcError } from "../lib/types";
import { GitWriteOutcomeView, GitWritePhaseNotice, GitWriteSummary, useGitWriteAttempt } from "./gitWriteViews";
import { E2E_CHANNEL_REQUIRED, relayE2EFor, remoteFetchE2E } from "./relayE2E";
import { HOST_UNKNOWN, isHostUnknownError, userFacingError } from "./userFacingError";

/** The host routes; each is E2E-only on the relay (`E2E_ONLY_ROUTES`). */
export const REMOTE_GIT_WRITE_PATH: Record<GitLandingAction, string> = {
  commit: "/api/v1/worktrees/commit",
  push: "/api/v1/worktrees/push",
  land: "/api/v1/worktrees/land",
  prCreate: "/api/v1/github/pr/create",
  prMergeSquash: "/api/v1/github/pr/merge",
};

/** A host that advertises this accepts `stageAll` on a commit; an older host refuses the field. */
export const COMMIT_STAGE_ALL_CAPABILITY = "worktreeCommitStageAllV1";
/** Committing every change needs a newer computer; the phone cannot stage files itself. */
export const COMMIT_STAGE_ALL_UNSUPPORTED = "Update Ferryx on your computer to commit unstaged changes from the phone.";

/** Records the owner's approval of one exact confirmation digest and answers its receipt id. */
export const APPROVAL_ISSUE_PATH = "/api/v1/approvals/issue";
/** The approval could not be obtained; nothing was written, so the person may simply retry. */
export const APPROVAL_ISSUE_FAILED = "APPROVAL_ISSUE_FAILED";

export interface ApprovalIssueRequest {
  /** The write the approval covers (`land`, `prCreate`, `prMergeSquash`). */
  readonly op: WriteAction;
  /** The confirmation digest the person saw; the receipt approves exactly this digest. */
  readonly targetDigest: string;
  readonly worktreePath: string;
}

/**
 * `POST /api/v1/approvals/issue` reply (`ApprovalIssueResponse` in `remote/server.rs`). The host
 * echoes `op` in its own wire spelling (`land`, `pr_create`, `pr_merge`); it accepts the
 * confirmation's spelling (`prCreate`, `prMergeSquash`) on the request.
 */
export interface ApprovalIssueResponse {
  readonly receiptId: string;
  readonly op: "land" | "pr_create" | "pr_merge";
  readonly targetDigest: string;
  readonly expiresAtMs: number;
}

/**
 * Asks the computer for an approval receipt over the paired channel. Every failure is a plain
 * refusal (never an unknown outcome): no write has been sent yet.
 */
export async function issueRemoteApproval(baseUrl: string, token: string, request: ApprovalIssueRequest): Promise<string> {
  if (!relayE2EFor(baseUrl)) {
    throw structured(E2E_CHANNEL_REQUIRED, "Approvals are only requested over the paired end-to-end channel.");
  }
  let response: Response;
  try {
    response = await remoteFetchE2E(baseUrl, APPROVAL_ISSUE_PATH, {
      method: "POST",
      headers: { Authorization: `Bearer ${token}`, "Content-Type": "application/json" },
      body: JSON.stringify({ op: request.op, targetDigest: request.targetDigest, worktreePath: request.worktreePath }),
    });
  } catch {
    throw structured(APPROVAL_ISSUE_FAILED, "The approval could not be requested. Nothing was written; try again.");
  }
  let data: unknown = null;
  try {
    data = await response.json();
  } catch {
    data = null;
  }
  if (!response.ok) {
    const refusal = errorFromBody(data, response.status);
    throw refusal.code === OPERATION_OUTCOME_UNKNOWN
      ? structured(APPROVAL_ISSUE_FAILED, "The approval reply was lost. Nothing was written; try again.")
      : refusal;
  }
  const receiptId = (data as Partial<Record<keyof ApprovalIssueResponse, unknown>> | null)?.receiptId;
  if (typeof receiptId !== "string" || receiptId === "") {
    throw structured(APPROVAL_ISSUE_FAILED, "The computer answered without an approval receipt.");
  }
  return receiptId;
}

export interface RemoteGitWriteInput {
  readonly action: GitLandingAction;
  readonly workspaceId: string;
  /** Null for the repository root checkout: the target then names the workspace alone. */
  readonly slug: string | null;
  readonly requestId: string;
  readonly head: GitHeadState & { readonly branch: string };
  readonly commitMessage: string;
  /** Commit: stage every change first. Sent only when true, so an older host never sees it. */
  readonly stageAll?: boolean;
  readonly title: string;
  readonly body: string;
  readonly confirmation: WriteConfirmation | null;
  readonly approvalReceiptId: string | null;
}

/** The JSON body one write sends: ids, the fence and the confirmation; never a filesystem path. */
export function remoteGitWriteBody(input: RemoteGitWriteInput): Record<string, unknown> {
  const target = input.slug === null ? { workspaceId: input.workspaceId } : { workspaceId: input.workspaceId, slug: input.slug };
  const fence = { requestId: input.requestId, expectedHead: input.head.head, expectedBranch: input.head.branch };
  const approval = input.approvalReceiptId ? { approvalReceiptId: input.approvalReceiptId } : {};
  switch (input.action) {
    case "commit":
      return { ...target, ...fence, message: input.commitMessage, ...(input.stageAll ? { stageAll: true } : {}) };
    case "push":
      return { ...target, ...fence };
    case "prCreate":
      return { ...target, title: input.title.trim(), body: input.body, confirmation: input.confirmation, ...approval };
    case "prMergeSquash":
    case "land":
      return { ...target, confirmation: input.confirmation, ...approval };
  }
}

function structured(code: string, message: string): StructuredIpcError {
  return { code, message, details: {} };
}

function errorFromBody(data: unknown, status: number): StructuredIpcError {
  if (data && typeof data === "object") {
    const record = data as { code?: unknown; message?: unknown; error?: { code?: unknown; message?: unknown } };
    const source = typeof record.code === "string" ? record : record.error && typeof record.error === "object" ? record.error : null;
    if (source && typeof source.code === "string") {
      const message = typeof source.message === "string" ? source.message : source.code;
      if (isHostUnknownError({ code: source.code, message, status })) return structured(HOST_UNKNOWN, userFacingError({ code: HOST_UNKNOWN }));
      return structured(source.code, message);
    }
  }
  // A gateway that dropped the computer's reply cannot say whether the write ran.
  if (status === 502 || status === 504) {
    return structured(OPERATION_OUTCOME_UNKNOWN, "The computer's reply was lost; the write may have happened.");
  }
  return structured(`HTTP_${status}`, "The computer refused the write.");
}

function outcomeFromReceipt(action: "commit" | "push", receipt: GitWriteReceipt): GitWriteOutcome {
  if (receipt.status === "unknown") throw structured(OPERATION_OUTCOME_UNKNOWN, "The outcome of this write is unknown.");
  if (receipt.status === "rejected") {
    throw action === "push"
      ? structured("GIT_PUSH_REJECTED", "The remote rejected the push.")
      : structured(GIT_HEAD_MOVED, "HEAD moved since the write was confirmed.");
  }
  if (action === "commit") {
    return { kind: "commit", requestId: receipt.requestId, branch: receipt.branch, sha: receipt.resultingHead ?? "" };
  }
  const remote = receipt.remoteRef?.split(":")[0] ?? "";
  return { kind: "push", requestId: receipt.requestId, remote, branch: receipt.branch, setUpstream: false };
}

/**
 * Sends one write over the paired channel. No channel: refused before anything is sent. Once the
 * request may have left, a transport failure is an unknown outcome, never a retryable error.
 */
export async function sendRemoteGitWrite(baseUrl: string, token: string, input: RemoteGitWriteInput): Promise<GitWriteOutcome> {
  if (!relayE2EFor(baseUrl)) {
    throw structured(E2E_CHANNEL_REQUIRED, "Git writes are only sent over the paired end-to-end channel.");
  }
  let response: Response;
  try {
    response = await remoteFetchE2E(baseUrl, REMOTE_GIT_WRITE_PATH[input.action], {
      method: "POST",
      headers: { Authorization: `Bearer ${token}`, "Content-Type": "application/json" },
      body: JSON.stringify(remoteGitWriteBody(input)),
    });
  } catch {
    throw structured(OPERATION_OUTCOME_UNKNOWN, "The connection dropped while the write was sent; it may have happened.");
  }
  let data: unknown = null;
  try {
    data = await response.json();
  } catch {
    data = null;
  }
  if (!response.ok) throw errorFromBody(data, response.status);
  if (data === null) throw structured(OPERATION_OUTCOME_UNKNOWN, "The computer answered without a receipt.");
  switch (input.action) {
    case "commit":
    case "push":
      return outcomeFromReceipt(input.action, data as GitWriteReceipt);
    case "prCreate":
    case "prMergeSquash":
      return { kind: "pr", receipt: data as GitHubPrWriteReceipt };
    case "land":
      return { kind: "land", requestId: input.requestId, result: data as LandResult };
  }
}

export interface RemoteGitConfirmSheetProps {
  /** The paired computer's transport base; it must have a registered end-to-end channel. */
  baseUrl: string;
  token: string;
  workspaceId: string;
  slug: string | null;
  action: GitLandingAction;
  /** HEAD and branch as the phone last read them. */
  head: GitHeadState;
  baseBranch?: string;
  commitMessage?: string;
  /** The computer advertises `COMMIT_STAGE_ALL_CAPABILITY`, so a commit may include all changes. */
  commitStageAllSupported?: boolean;
  prNumber?: number | null;
  /** The owner approval of this exact confirmation that a phone PR write, merge or Land needs. */
  approvalReceiptId?: string | null;
  /**
   * The worktree's checkout path as the computer listed it. With it and no preset receipt, each
   * PR write, merge or Land first asks the computer for an approval of its confirmation digest.
   */
  worktreePath?: string | null;
  /** Re-reads HEAD and branch on the computer. */
  refreshGitState: () => Promise<GitHeadState>;
  onClose: () => void;
  onCompleted?: (outcome: GitWriteOutcome) => void;
}

const INPUT_CLASS =
  "min-h-11 w-full rounded-md border border-input bg-transparent px-3 text-phone-input outline-none placeholder:text-muted-foreground focus-visible:ring-1 focus-visible:ring-ring";

export function RemoteGitConfirmSheet({
  baseUrl,
  token,
  workspaceId,
  slug,
  action,
  head: initialHead,
  baseBranch: initialBase = "main",
  commitMessage = "",
  commitStageAllSupported = false,
  prNumber: initialPrNumber = null,
  approvalReceiptId = null,
  worktreePath = null,
  refreshGitState,
  onClose,
  onCompleted,
}: RemoteGitConfirmSheetProps) {
  const [head, setHead] = useState<GitHeadState>(initialHead);
  const [refreshing, setRefreshing] = useState(false);
  const [refreshError, setRefreshError] = useState<string | null>(null);
  const [baseBranch, setBaseBranch] = useState(initialBase);
  const [title, setTitle] = useState("");
  const [body, setBody] = useState("");
  const [message, setMessage] = useState(commitMessage);
  const [includeAll, setIncludeAll] = useState(true);
  const [prNumberText, setPrNumberText] = useState(initialPrNumber ? String(initialPrNumber) : "");
  const prNumber = /^\d+$/.test(prNumberText.trim()) ? Number(prNumberText.trim()) : null;
  const e2eReady = relayE2EFor(baseUrl) !== null;

  const refresh = useCallback(async () => {
    setRefreshing(true);
    try {
      setHead(await refreshGitState());
      setRefreshError(null);
    } catch (error) {
      console.warn("git sheet: the git state could not be read", error);
      setRefreshError(userFacingError(error, { action: "read the git state" }));
    } finally {
      setRefreshing(false);
    }
  }, [refreshGitState]);

  const key = JSON.stringify([
    action,
    head.head,
    head.branch,
    isWriteAction(action) ? baseBranch.trim() : null,
    action === "prMergeSquash" ? prNumber : null,
    action === "prCreate" ? [title, body] : null,
    action === "commit" ? [message, includeAll] : null,
  ]);
  const { requestId, phase, submit, canSubmit } = useGitWriteAttempt(key);
  const blocker = !e2eReady
    ? "Git writes need the paired end-to-end channel."
    : action === "commit" && includeAll && !commitStageAllSupported
      ? COMMIT_STAGE_ALL_UNSUPPORTED
      : confirmBlocker({ action, head, slug, baseBranch, prNumber, title, message });

  const confirmation = useMemo<WriteConfirmation | null>(() => {
    if (!isWriteAction(action) || !head.branch || blocker) return null;
    return buildWriteConfirmation({
      repoId: writeRepoId(workspaceId, slug),
      headBranch: head.branch,
      baseBranch: baseBranch.trim(),
      expectedHeadSha: head.head,
      action,
      requestId,
      prNumber: action === "prMergeSquash" ? prNumber : null,
    });
  }, [action, baseBranch, blocker, head, prNumber, requestId, slug, workspaceId]);

  const confirm = () => {
    const branch = head.branch;
    if (blocker || !canSubmit || !branch) return;
    void submit(
      async (id) => {
        const receiptId =
          approvalReceiptId ??
          (isWriteAction(action) && worktreePath && confirmation
            ? await issueRemoteApproval(baseUrl, token, {
                op: action,
                targetDigest: confirmation.confirmationDigest,
                worktreePath,
              })
            : null);
        return sendRemoteGitWrite(baseUrl, token, {
          action,
          workspaceId,
          slug,
          requestId: id,
          head: { head: head.head, branch },
          commitMessage: message,
          stageAll: action === "commit" && includeAll,
          title,
          body,
          confirmation,
          approvalReceiptId: receiptId,
        });
      },
      refresh,
    ).then((outcome) => {
      if (outcome) onCompleted?.(outcome);
    });
  };

  const label = GIT_ACTION_LABEL[action];
  const submitting = phase.kind === "submitting";
  useOverlayHistory(true, () => {
    if (!submitting) onClose();
  });
  return (
    <MobileSheet
      open
      onOpenChange={(open) => (!open && !submitting ? onClose() : undefined)}
      title={label}
      ariaLabel={label}
      testId="remote-git-confirm"
      fullHeight
    >
      <div data-action={action} className="flex flex-1 flex-col gap-3 px-2 pb-3">
        <p className="text-sm text-chat-foreground-secondary">
          {isIrreversibleAction(action)
            ? "This rewrites the base branch on the remote and cannot be undone from here."
            : "This runs once on your computer, only at the head shown here."}
        </p>

        {!e2eReady ? (
          <div role="alert" data-testid="remote-git-e2e-required" data-error-code={E2E_CHANNEL_REQUIRED} className="rounded-md border border-status-warning/50 bg-status-warning/10 px-3 py-2 text-sm text-status-warning">
            Git writes are only sent over the paired end-to-end channel. Reconnect to your computer and try again.
          </div>
        ) : null}

        <GitWriteSummary
          action={action}
          head={head}
          baseBranch={isWriteAction(action) ? baseBranch.trim() : null}
          requestId={requestId}
          confirmation={confirmation}
          touch
        />

        {action === "commit" ? (
          <label className="flex flex-col gap-1 text-sm text-muted-foreground">
            Commit message
            <textarea
              aria-label="Commit message"
              value={message}
              rows={3}
              disabled={submitting}
              onChange={(event) => setMessage(event.target.value)}
              className="w-full resize-y rounded-md border border-input bg-transparent px-3 py-2 font-mono text-phone-input outline-none focus-visible:ring-1 focus-visible:ring-ring"
            />
          </label>
        ) : null}
        {action === "commit" ? (
          <label className="flex min-h-11 items-center gap-2 text-sm">
            <input
              type="checkbox"
              aria-label="Include all changes"
              checked={includeAll}
              disabled={submitting}
              onChange={(event) => setIncludeAll(event.target.checked)}
              className="size-4"
            />
            Include all changes
          </label>
        ) : null}
        {isWriteAction(action) ? (
          <label className="flex flex-col gap-1 text-sm text-muted-foreground">
            Base branch
            <input aria-label="Base branch" value={baseBranch} disabled={submitting} onChange={(event) => setBaseBranch(event.target.value)} className={INPUT_CLASS} />
          </label>
        ) : null}
        {action === "prCreate" ? (
          <>
            <label className="flex flex-col gap-1 text-sm text-muted-foreground">
              Title
              <input aria-label="Pull request title" value={title} disabled={submitting} onChange={(event) => setTitle(event.target.value)} className={INPUT_CLASS} />
            </label>
            <label className="flex flex-col gap-1 text-sm text-muted-foreground">
              Description
              <textarea
                aria-label="Pull request description"
                value={body}
                rows={3}
                disabled={submitting}
                onChange={(event) => setBody(event.target.value)}
                className="w-full resize-y rounded-md border border-input bg-transparent px-3 py-2 text-phone-input outline-none focus-visible:ring-1 focus-visible:ring-ring"
              />
            </label>
          </>
        ) : null}
        {action === "prMergeSquash" ? (
          <label className="flex flex-col gap-1 text-sm text-muted-foreground">
            Pull request number
            <input aria-label="Pull request number" inputMode="numeric" value={prNumberText} disabled={submitting} onChange={(event) => setPrNumberText(event.target.value)} className={INPUT_CLASS} />
          </label>
        ) : null}

        {refreshError ? <p role="alert" className="text-sm text-destructive">{refreshError}</p> : null}
        <GitWritePhaseNotice phase={phase} refreshing={refreshing} onRefresh={() => void refresh()} />
        {phase.kind === "done" ? <GitWriteOutcomeView outcome={phase.outcome} /> : null}
        {blocker && e2eReady ? <p data-testid="git-write-blocker" className="text-sm text-muted-foreground">{blocker}</p> : null}

        <div className="mt-auto flex flex-col gap-2">
          {phase.kind === "done" ? null : (
            <button
              type="button"
              onClick={confirm}
              disabled={Boolean(blocker) || !canSubmit}
              className={cn(
                "min-h-11 rounded-md px-4 text-sm font-medium disabled:pointer-events-none disabled:opacity-50",
                isIrreversibleAction(action) ? "bg-destructive text-destructive-foreground" : "bg-primary text-primary-foreground",
              )}
            >
              {submitting ? "Working..." : phase.kind === "retryable" ? `Retry ${label.toLowerCase()}` : `Confirm ${label.toLowerCase()}`}
            </button>
          )}
          <button type="button" onClick={onClose} disabled={submitting} className="min-h-11 rounded-md border border-border px-4 text-sm disabled:pointer-events-none disabled:opacity-50">
            {phase.kind === "done" ? "Close" : "Cancel"}
          </button>
        </div>
      </div>
    </MobileSheet>
  );
}
