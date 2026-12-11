// Confirmation-bound git writes on the desktop: commit, push, pull request create, squash merge
// and Land. Every write carries one request id that a double-click, Cmd+Enter or a transient
// retry reuses, is fenced by the HEAD and branch the person saw, and an unknown outcome is held
// for good: the confirm button never comes back, so nothing is sent twice. The confirmation
// digest mirrors `confirmation_digest` in `src-tauri/src/ipc/github_pr_write.rs`; the phone sheet
// (`remote/RemoteGitConfirmSheet.tsx`) shares this state machine and these views.
import { sha256 } from "@noble/hashes/sha2.js";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { GitCommitHorizontal, RefreshCw } from "lucide-react";
import { useCallback, useEffect, useMemo, useRef, useState, type ReactNode } from "react";

import { failedDeliveryState, isHeldDeliveryState } from "../lib/canonicalOutcome";
import { cn } from "../lib/cn";
import { openExternal } from "../lib/externalLinks";
import type { CanonicalDeliveryState } from "../lib/scopedContracts";
import { safeDetailsUrl, shortBranch } from "../lib/supervisorPanel/prLane";
import { commitWorktree, pushWorktree, toIpcError, type ChangesTarget } from "../lib/tauri";
import type { StructuredIpcError, Worktree, WorktreeIdentity } from "../lib/types";
import { normalizeWorktreePath } from "./sidebar/sidebarSupervisor";
import { Dialog, DialogContent, DialogDescription, DialogTitle } from "./ui/dialog";
import { WorktreeDeleteDialog } from "./WorktreeDeleteDialog";

export type GitLandingAction = "commit" | "push" | "prCreate" | "prMergeSquash" | "land";
/** The writes a `WriteConfirmation` authorizes (`WriteAction` in Rust). */
export type WriteAction = "prCreate" | "prMergeSquash" | "land";

export const WRITE_CONFIRMATION_DOMAIN = "ferryx.write-confirmation.v1";
export const WORKTREE_LAND_PROGRESS_EVENT = "worktree_land_progress";
export const GIT_HEAD_MOVED = "GIT_HEAD_MOVED";
export const GIT_BRANCH_MOVED = "GIT_BRANCH_MOVED";
export const REQUEST_IN_PROGRESS = "REQUEST_IN_PROGRESS";

export const GIT_ACTION_LABEL: Record<GitLandingAction, string> = {
  commit: "Commit",
  push: "Push",
  prCreate: "Create pull request",
  prMergeSquash: "Squash merge",
  land: "Land",
};

/** Squash merge and Land rewrite the base branch on the remote; they cannot be taken back here. */
export function isIrreversibleAction(action: GitLandingAction): boolean {
  return action === "prMergeSquash" || action === "land";
}

export function isWriteAction(action: GitLandingAction): action is WriteAction {
  return action === "prCreate" || action === "prMergeSquash" || action === "land";
}

/** What the checkout is on right now. `branch` is short (`main`, never `refs/heads/main`). */
export interface GitHeadState {
  readonly head: string;
  readonly branch: string | null;
}

/** Mirrors `WriteConfirmation` (`deny_unknown_fields`): exactly these keys are sent. */
export interface WriteConfirmation {
  readonly repoId: string;
  readonly headBranch: string;
  readonly baseBranch: string;
  readonly expectedHeadSha: string;
  readonly action: WriteAction;
  readonly requestId: string;
  readonly prNumber: number | null;
  readonly confirmationDigest: string;
}

export type GitWriteStatus = "applied" | "rejected" | "unknown";

/** Mirrors `GitWriteReceipt` in `src-tauri/src/remote/machine_protocol.rs`. */
export interface GitWriteReceipt {
  readonly requestId: string;
  readonly op: "commit" | "push" | "land";
  readonly repoId: string;
  readonly branch: string;
  readonly expectedHead?: string;
  readonly resultingHead?: string;
  readonly remoteRef?: string;
  readonly status: GitWriteStatus;
  readonly recordedAtMs: number;
}

/** Mirrors `GitHubPrWriteReceipt`. */
export interface GitHubPrWriteReceipt {
  readonly requestId: string;
  readonly action: WriteAction;
  readonly repoId: string;
  readonly repository: string;
  readonly prNumber?: number;
  readonly url?: string;
  readonly headBranch: string;
  readonly baseBranch: string;
  readonly expectedHeadSha: string;
  readonly status: GitWriteStatus;
  readonly recordedAtMs: number;
}

export type LandStage = "cloning" | "replaying" | "checking" | "pushing" | "raceRetry" | "landed" | "conflict" | "failed";

/** One `worktree_land_progress` event (flattened `LandProgress` plus its worktree). */
export interface LandProgress {
  readonly requestId: string;
  readonly workspaceId?: string;
  readonly slug?: string;
  readonly stage: LandStage;
  readonly attempt: number;
  readonly completed?: number;
  readonly total?: number;
}

/** Mirrors `LandResult` (`tag = "kind"`). */
export type LandResult =
  | {
      readonly kind: "landed";
      readonly receipt: GitWriteReceipt;
      readonly replayedShas: readonly string[];
      readonly skippedDuplicateShas: readonly string[];
      readonly skippedMergeShas: readonly string[];
      readonly pushAttempts: number;
    }
  | { readonly kind: "upToDate"; readonly upstreamHead: string }
  | {
      readonly kind: "conflict";
      readonly offendingSha: string;
      readonly conflictingPaths: readonly string[];
      readonly remainingShas: readonly string[];
      readonly upstreamHead: string;
    }
  | { readonly kind: "checkFailed"; readonly exitCode: number | null; readonly outputTail: string }
  | { readonly kind: "pushRaceExhausted"; readonly pushAttempts: number; readonly upstreamHead: string };

/** What a finished write shows. */
export type GitWriteOutcome =
  | { readonly kind: "commit"; readonly requestId: string; readonly branch: string; readonly sha: string }
  | { readonly kind: "push"; readonly requestId: string; readonly remote: string; readonly branch: string; readonly setUpstream: boolean }
  | { readonly kind: "pr"; readonly receipt: GitHubPrWriteReceipt }
  | { readonly kind: "land"; readonly requestId: string; readonly result: LandResult };

export type GitWritePhase =
  | { readonly kind: "ready" }
  | { readonly kind: "submitting" }
  /** Refused or failed before anything was written: a retry reuses the same request id. */
  | { readonly kind: "retryable"; readonly error: StructuredIpcError }
  /** HEAD or the branch moved: the git state was re-read and the person must confirm again. */
  | { readonly kind: "moved"; readonly error: StructuredIpcError }
  /** The write may have happened. Terminal: it is never sent again from this confirmation. */
  | { readonly kind: "held"; readonly state: CanonicalDeliveryState }
  | { readonly kind: "done"; readonly outcome: GitWriteOutcome };

/** The opaque checkout id receipts are fenced to (`write_repo_id` in Rust). Never a path. */
export function writeRepoId(workspaceId: string, slug: string): string {
  return `${workspaceId}/${workspaceId}/${slug}`;
}

export function isFullObjectId(value: string): boolean {
  return /^(?:[0-9a-f]{40}|[0-9a-f]{64})$/.test(value);
}

export function shortSha(sha: string): string {
  return sha.slice(0, 8);
}

function hex(bytes: Uint8Array): string {
  return Array.from(bytes, (byte) => byte.toString(16).padStart(2, "0")).join("");
}

/**
 * SHA-256 (lowercase hex) of the canonical JSON array the backend hashes. `JSON.stringify` of an
 * array of strings, one number or null writes the same compact bytes as `serde_json::to_string`.
 */
export function confirmationDigest(fields: Omit<WriteConfirmation, "confirmationDigest">): string {
  const canonical = JSON.stringify([
    WRITE_CONFIRMATION_DOMAIN,
    fields.action,
    fields.repoId,
    fields.headBranch,
    fields.baseBranch,
    fields.expectedHeadSha,
    fields.requestId,
    fields.prNumber,
  ]);
  return hex(sha256(new TextEncoder().encode(canonical)));
}

export function buildWriteConfirmation(fields: Omit<WriteConfirmation, "confirmationDigest">): WriteConfirmation {
  return { ...fields, confirmationDigest: confirmationDigest(fields) };
}

export function isHeadMovedCode(code: string): boolean {
  return code === GIT_HEAD_MOVED || code === GIT_BRANCH_MOVED;
}

/** Friendly inline text for the structured git write refusals; anything else keeps its message. */
export function gitWriteErrorText(error: StructuredIpcError): string {
  switch (error.code) {
    case "GIT_NOTHING_TO_COMMIT":
      return "Nothing is staged. Tick files under Working tree to stage them, then commit.";
    case "GIT_NO_REMOTE":
      return "This branch has no upstream and the repository has no 'origin' remote to push to.";
    case "GIT_PUSH_REJECTED":
      return "The remote rejected the push. Pull or rebase onto the remote branch, then push again.";
    case REQUEST_IN_PROGRESS:
      return "This write is still running. Retrying sends the same request, so it is never applied twice.";
    default:
      return error.message;
  }
}

/** Why a write cannot be confirmed yet, or `null` when every fenced field is usable. */
export function confirmBlocker(input: {
  readonly action: GitLandingAction;
  readonly head: GitHeadState | null;
  readonly slug: string | null;
  readonly baseBranch: string;
  readonly prNumber: number | null;
  readonly title: string;
  readonly message: string;
}): string | null {
  const { action, head } = input;
  if (!head) return "Reading the git state...";
  if (!isFullObjectId(head.head)) return "HEAD is not a full commit id; refresh the git state.";
  if (!head.branch) return "HEAD is detached. Check a branch out before writing.";
  if (action === "commit" && input.message.trim().length === 0) return "The commit message is empty.";
  if (isWriteAction(action)) {
    if (!input.slug) return "Only a managed worktree can open, merge or land a pull request.";
    const base = input.baseBranch.trim();
    if (!base) return "Name the base branch.";
    if (base === head.branch) return "The base branch must differ from the head branch.";
  }
  if (action === "prCreate" && input.title.trim().length === 0) return "The pull request needs a title.";
  if (action === "prMergeSquash" && !(input.prNumber !== null && Number.isInteger(input.prNumber) && input.prNumber > 0)) {
    return "Name the pull request number to squash merge.";
  }
  return null;
}

/**
 * The request id and phase of one confirmed write. The id is stable for as long as the confirmed
 * fields (`key`) are: a double-click is dropped while one is in flight, and a retry after a
 * transient refusal sends the same id. A moved HEAD renews the id; an unknown outcome and a
 * finished write lock the attempt for good.
 */
export function useGitWriteAttempt(key: string) {
  const [generation, setGeneration] = useState(0);
  const fullKey = `${generation}\u0000${key}`;
  const [attempt, setAttempt] = useState(() => ({ key: fullKey, requestId: crypto.randomUUID() }));
  let current = attempt;
  if (attempt.key !== fullKey) {
    current = { key: fullKey, requestId: crypto.randomUUID() };
    setAttempt(current);
  }
  const requestId = current.requestId;
  const [phase, setPhase] = useState<GitWritePhase>({ kind: "ready" });
  const inFlight = useRef(false);
  const locked = useRef(false);

  const submit = useCallback(
    async (
      perform: (requestId: string) => Promise<GitWriteOutcome>,
      onMoved: () => Promise<void> | void,
    ): Promise<GitWriteOutcome | null> => {
      if (inFlight.current || locked.current) return null;
      inFlight.current = true;
      setPhase({ kind: "submitting" });
      try {
        const outcome = await perform(requestId);
        locked.current = true;
        setPhase({ kind: "done", outcome });
        return outcome;
      } catch (raw) {
        const error = toIpcError(raw);
        const state = failedDeliveryState(error.code, error.message);
        if (isHeldDeliveryState(state)) {
          locked.current = true;
          setPhase({ kind: "held", state });
        } else if (isHeadMovedCode(error.code)) {
          setGeneration((value) => value + 1);
          setPhase({ kind: "moved", error });
          await onMoved();
        } else {
          setPhase({ kind: "retryable", error });
        }
        return null;
      } finally {
        inFlight.current = false;
      }
    },
    [requestId],
  );

  const canSubmit = phase.kind !== "submitting" && phase.kind !== "held" && phase.kind !== "done";
  return { requestId, phase, submit, canSubmit };
}

const FIELD_LABEL = "text-[11px] text-muted-foreground";
const FIELD_VALUE = "min-w-0 truncate font-mono text-[12px] text-foreground";

/** The fenced fields the person confirms: branch, base, expected head, request id and digest. */
export function GitWriteSummary({
  action,
  head,
  baseBranch,
  requestId,
  confirmation,
  touch,
}: {
  action: GitLandingAction;
  head: GitHeadState | null;
  baseBranch: string | null;
  requestId: string;
  confirmation: WriteConfirmation | null;
  touch?: boolean;
}) {
  return (
    <div data-testid="git-write-summary" className={cn("flex flex-col gap-1.5 rounded-md border border-border bg-muted/30 p-2.5", touch && "text-sm")}>
      <div className="flex items-center gap-2">
        <span className="flex-1 text-[12px] font-medium text-foreground">{GIT_ACTION_LABEL[action]}</span>
        {isIrreversibleAction(action) ? (
          <span data-testid="git-write-irreversible" className="rounded-full border border-destructive/50 px-2 py-0.5 text-[10px] font-medium uppercase tracking-wide text-destructive">
            Irreversible
          </span>
        ) : null}
      </div>
      <dl className="grid grid-cols-[auto_1fr] items-baseline gap-x-3 gap-y-1">
        <dt className={FIELD_LABEL}>Head branch</dt>
        <dd data-testid="git-write-head-branch" className={FIELD_VALUE}>{head?.branch ?? "-"}</dd>
        {baseBranch !== null ? (
          <>
            <dt className={FIELD_LABEL}>Base branch</dt>
            <dd data-testid="git-write-base-branch" className={FIELD_VALUE}>{baseBranch || "-"}</dd>
          </>
        ) : null}
        <dt className={FIELD_LABEL}>Expected head</dt>
        <dd data-testid="git-write-expected-head" title={head?.head} className={FIELD_VALUE}>{head ? shortSha(head.head) : "-"}</dd>
        <dt className={FIELD_LABEL}>Request</dt>
        <dd data-testid="git-write-request-id" title={requestId} className={FIELD_VALUE}>{requestId.slice(0, 8)}</dd>
        {confirmation ? (
          <>
            <dt className={FIELD_LABEL}>Digest</dt>
            <dd data-testid="git-write-digest" title={confirmation.confirmationDigest} className={FIELD_VALUE}>
              {confirmation.confirmationDigest.slice(0, 16)}
            </dd>
          </>
        ) : null}
      </dl>
    </div>
  );
}

/** The phase as a notice: refusal, moved HEAD, held unknown outcome or progress. */
export function GitWritePhaseNotice({
  phase,
  refreshing,
  onRefresh,
}: {
  phase: GitWritePhase;
  refreshing: boolean;
  onRefresh: () => void;
}) {
  if (phase.kind === "held") {
    const code = phase.state.state === "unknown" ? phase.state.code : "";
    return (
      <div role="alert" data-testid="git-write-held" data-state="unknown" data-error-code={code} className="flex flex-col gap-2 rounded-md border border-status-warning/50 bg-status-warning/10 px-2.5 py-2 text-[12px] text-status-warning">
        <span>Outcome unknown (held) - do not resend. The write may have happened; re-read the git state before deciding anything.</span>
        <button
          type="button"
          onClick={onRefresh}
          disabled={refreshing}
          className="inline-flex h-7 w-fit items-center gap-1 rounded-md border border-border px-2.5 text-foreground hover:bg-accent disabled:pointer-events-none disabled:opacity-50"
        >
          <RefreshCw className="size-3.5" />
          Refresh git state
        </button>
      </div>
    );
  }
  if (phase.kind === "moved") {
    return (
      <div role="alert" data-testid="git-write-moved" data-error-code={phase.error.code} className="rounded-md border border-status-warning/50 bg-status-warning/10 px-2.5 py-2 text-[12px] text-status-warning">
        {phase.error.code === GIT_BRANCH_MOVED ? "The branch changed" : "HEAD moved"} since you confirmed. The git state was re-read;
        check the branch and head above and confirm again.
      </div>
    );
  }
  if (phase.kind === "retryable") {
    return (
      <div role="alert" data-testid="git-write-error" data-error-code={phase.error.code} className="rounded-md border border-destructive/40 bg-destructive/10 px-2.5 py-2 text-[12px] text-destructive">
        {gitWriteErrorText(phase.error)}
      </div>
    );
  }
  return null;
}

function ReceiptRow({ label, children }: { label: string; children: ReactNode }) {
  return (
    <>
      <dt className={FIELD_LABEL}>{label}</dt>
      <dd className={FIELD_VALUE}>{children}</dd>
    </>
  );
}

function ShaList({ label, shas }: { label: string; shas: readonly string[] }) {
  if (shas.length === 0) return null;
  return (
    <ReceiptRow label={label}>
      <span title={shas.join("\n")}>{shas.map(shortSha).join(", ")}</span>
    </ReceiptRow>
  );
}

/** The receipt of a finished write; Land also reports skipped duplicates and conflicts. */
export function GitWriteOutcomeView({ outcome, onRetire }: { outcome: GitWriteOutcome; onRetire?: () => void }) {
  let rows: ReactNode = null;
  let headline = "";
  let landed = false;
  switch (outcome.kind) {
    case "commit":
      headline = `Committed ${shortSha(outcome.sha)} on ${outcome.branch}`;
      rows = (
        <>
          <ReceiptRow label="Request">{outcome.requestId.slice(0, 8)}</ReceiptRow>
          <ReceiptRow label="Resulting head"><span title={outcome.sha}>{shortSha(outcome.sha)}</span></ReceiptRow>
        </>
      );
      break;
    case "push":
      headline = `Pushed ${outcome.branch} to ${outcome.remote || "its upstream"}`;
      rows = (
        <>
          <ReceiptRow label="Request">{outcome.requestId.slice(0, 8)}</ReceiptRow>
          <ReceiptRow label="Upstream">{outcome.setUpstream ? "set by this push" : "unchanged"}</ReceiptRow>
        </>
      );
      break;
    case "pr": {
      const { receipt } = outcome;
      const url = safeDetailsUrl(receipt.url);
      headline = receipt.action === "prCreate"
        ? `Opened ${receipt.repository}${receipt.prNumber ? `#${receipt.prNumber}` : ""}`
        : `Squash merged ${receipt.repository}${receipt.prNumber ? `#${receipt.prNumber}` : ""}`;
      rows = (
        <>
          <ReceiptRow label="Request">{receipt.requestId.slice(0, 8)}</ReceiptRow>
          <ReceiptRow label="Branches">{`${receipt.headBranch} -> ${receipt.baseBranch}`}</ReceiptRow>
          <ReceiptRow label="Head"><span title={receipt.expectedHeadSha}>{shortSha(receipt.expectedHeadSha)}</span></ReceiptRow>
          <ReceiptRow label="Status">{receipt.status}</ReceiptRow>
          {url ? (
            <ReceiptRow label="Link">
              <button type="button" onClick={() => void openExternal(url)} className="truncate text-left underline underline-offset-2 hover:text-foreground">
                {url}
              </button>
            </ReceiptRow>
          ) : null}
        </>
      );
      break;
    }
    case "land": {
      const { result } = outcome;
      switch (result.kind) {
        case "landed":
          landed = true;
          headline = `Landed ${result.replayedShas.length} commit${result.replayedShas.length === 1 ? "" : "s"} on ${result.receipt.remoteRef ?? result.receipt.branch}`;
          rows = (
            <>
              <ReceiptRow label="Request">{result.receipt.requestId.slice(0, 8)}</ReceiptRow>
              {result.receipt.resultingHead ? (
                <ReceiptRow label="Upstream head"><span title={result.receipt.resultingHead}>{shortSha(result.receipt.resultingHead)}</span></ReceiptRow>
              ) : null}
              <ReceiptRow label="Push attempts">{result.pushAttempts}</ReceiptRow>
              <ShaList label="Skipped duplicates" shas={result.skippedDuplicateShas} />
              <ShaList label="Skipped merges" shas={result.skippedMergeShas} />
            </>
          );
          break;
        case "upToDate":
          landed = true;
          headline = "Already upstream; nothing was pushed.";
          rows = <ReceiptRow label="Upstream head"><span title={result.upstreamHead}>{shortSha(result.upstreamHead)}</span></ReceiptRow>;
          break;
        case "conflict":
          headline = `Conflict replaying ${shortSha(result.offendingSha)}; nothing was pushed.`;
          rows = (
            <>
              <ReceiptRow label="Conflicting paths"><span title={result.conflictingPaths.join("\n")}>{result.conflictingPaths.join(", ")}</span></ReceiptRow>
              <ShaList label="Not replayed" shas={result.remainingShas} />
              <ReceiptRow label="Upstream head"><span title={result.upstreamHead}>{shortSha(result.upstreamHead)}</span></ReceiptRow>
            </>
          );
          break;
        case "checkFailed":
          headline = `The landing check failed${result.exitCode === null ? "" : ` (exit ${result.exitCode})`}; nothing was pushed.`;
          rows = <ReceiptRow label="Output"><span className="whitespace-pre-wrap">{result.outputTail}</span></ReceiptRow>;
          break;
        case "pushRaceExhausted":
          headline = `Upstream kept moving through ${result.pushAttempts} attempts; nothing was pushed.`;
          rows = <ReceiptRow label="Upstream head"><span title={result.upstreamHead}>{shortSha(result.upstreamHead)}</span></ReceiptRow>;
          break;
      }
      break;
    }
  }
  return (
    <div role="status" data-testid="git-write-receipt" data-outcome={outcome.kind === "land" ? outcome.result.kind : outcome.kind} className="flex flex-col gap-1.5 rounded-md border border-border bg-muted/30 p-2.5">
      <span className="text-[12px] font-medium text-foreground">{headline}</span>
      <dl className="grid grid-cols-[auto_1fr] items-baseline gap-x-3 gap-y-1">{rows}</dl>
      {landed && onRetire ? (
        <button type="button" onClick={onRetire} className="inline-flex h-7 w-fit items-center rounded-md border border-border px-2.5 text-[12px] hover:bg-accent">
          Retire worktree...
        </button>
      ) : null}
    </div>
  );
}

/** HEAD and branch of the checkout at `worktreePath`, read from the worktree list. */
async function readGitHead(workspaceId: string, worktreePath: string): Promise<GitHeadState> {
  let worktrees: Worktree[];
  try {
    worktrees = await invoke<Worktree[]>("cmd_worktree_list", { workspaceId });
  } catch (error) {
    throw toIpcError(error);
  }
  const wanted = normalizeWorktreePath(worktreePath);
  const match = worktrees.find((worktree) => normalizeWorktreePath(worktree.path) === wanted);
  if (!match) {
    throw { code: "GIT_STATE_UNAVAILABLE", message: "This checkout is not in the worktree list.", details: {} } satisfies StructuredIpcError;
  }
  return { head: match.head, branch: match.detached ? null : shortBranch(match.branch) };
}

const LAND_STAGE_LABEL: Record<LandStage, string> = {
  cloning: "Cloning",
  replaying: "Replaying commits",
  checking: "Running the landing check",
  pushing: "Pushing",
  raceRetry: "Upstream moved; retrying",
  landed: "Landed",
  conflict: "Conflict",
  failed: "Failed",
};

export function landProgressText(progress: LandProgress): string {
  const count = progress.completed !== undefined && progress.total !== undefined ? ` ${progress.completed}/${progress.total}` : "";
  const attempt = progress.attempt > 1 ? ` (attempt ${progress.attempt})` : "";
  return `${LAND_STAGE_LABEL[progress.stage] ?? progress.stage}${count}${attempt}`;
}

export interface GitLandingConfirmModalProps {
  action: GitLandingAction;
  workspaceId: string;
  /** The managed worktree; PR create, squash merge and Land address it by `workspaceId` + slug. */
  worktree: WorktreeIdentity | null;
  worktreePath: string;
  /** Commit and push target, as the Changes panel addresses it. */
  target: ChangesTarget;
  baseBranch: string;
  commitMessage?: string;
  prNumber?: number | null;
  /** The live agent a commit may be attributed to; the checkbox is opt-in and off by default. */
  attributionCandidate?: { readonly backendSessionId: string; readonly title: string } | null;
  onClose: () => void;
  onCompleted?: (outcome: GitWriteOutcome) => void;
}

const INPUT_CLASS =
  "h-7 w-full rounded-md border border-input bg-transparent px-2 text-[12px] outline-none placeholder:text-muted-foreground focus-visible:ring-1 focus-visible:ring-ring";

export function GitLandingConfirmModal({
  action,
  workspaceId,
  worktree,
  worktreePath,
  target,
  baseBranch: initialBase,
  commitMessage = "",
  prNumber: initialPrNumber = null,
  attributionCandidate = null,
  onClose,
  onCompleted,
}: GitLandingConfirmModalProps) {
  const slug = worktree?.slug ?? null;
  const [head, setHead] = useState<GitHeadState | null>(null);
  const [readError, setReadError] = useState<StructuredIpcError | null>(null);
  const [refreshing, setRefreshing] = useState(false);
  const [baseBranch, setBaseBranch] = useState(initialBase);
  const [title, setTitle] = useState("");
  const [body, setBody] = useState("");
  const [prNumberText, setPrNumberText] = useState(initialPrNumber ? String(initialPrNumber) : "");
  const [attribute, setAttribute] = useState(false);
  const [progress, setProgress] = useState<LandProgress | null>(null);
  const [retiring, setRetiring] = useState(false);
  const prNumber = /^\d+$/.test(prNumberText.trim()) ? Number(prNumberText.trim()) : null;
  const attributeSessionId = action === "commit" && attribute && attributionCandidate ? attributionCandidate.backendSessionId : null;

  const refresh = useCallback(async () => {
    setRefreshing(true);
    try {
      setHead(await readGitHead(workspaceId, worktreePath));
      setReadError(null);
    } catch (error) {
      setHead(null);
      setReadError(toIpcError(error));
    } finally {
      setRefreshing(false);
    }
  }, [workspaceId, worktreePath]);

  useEffect(() => {
    void refresh();
  }, [refresh]);

  const key = JSON.stringify([
    action,
    head?.head ?? null,
    head?.branch ?? null,
    isWriteAction(action) ? baseBranch.trim() : null,
    action === "prMergeSquash" ? prNumber : null,
    action === "prCreate" ? [title, body] : null,
    action === "commit" ? [commitMessage, attributeSessionId] : null,
  ]);
  const { requestId, phase, submit, canSubmit } = useGitWriteAttempt(key);
  const blocker = confirmBlocker({ action, head, slug, baseBranch, prNumber, title, message: commitMessage });

  const confirmation = useMemo<WriteConfirmation | null>(() => {
    if (!isWriteAction(action) || !slug || !head?.branch || blocker) return null;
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

  const perform = useCallback(
    async (id: string): Promise<GitWriteOutcome> => {
      if (!head?.branch) throw { code: "GIT_STATE_UNAVAILABLE", message: "The git state is unknown.", details: {} } satisfies StructuredIpcError;
      const fence = { requestId: id, expectedHead: head.head, expectedBranch: head.branch };
      switch (action) {
        case "commit": {
          const sha = await commitWorktree({
            ...target,
            ...fence,
            message: commitMessage,
            ...(attributeSessionId ? { attributeSessionId } : {}),
          });
          return { kind: "commit", requestId: id, branch: head.branch, sha };
        }
        case "push": {
          const result = await pushWorktree({ ...target, ...fence });
          return { kind: "push", requestId: id, remote: result.remote, branch: result.branch, setUpstream: result.setUpstream };
        }
        case "prCreate":
        case "prMergeSquash": {
          if (!confirmation || !slug) throw { code: "INVALID_REQUEST", message: blocker ?? "Not confirmable.", details: {} } satisfies StructuredIpcError;
          try {
            const receipt = action === "prCreate"
              ? await invoke<GitHubPrWriteReceipt>("cmd_github_pr_create", { request: { workspaceId, slug, title: title.trim(), body, confirmation } })
              : await invoke<GitHubPrWriteReceipt>("cmd_github_pr_merge", { request: { workspaceId, slug, confirmation } });
            return { kind: "pr", receipt };
          } catch (error) {
            throw toIpcError(error);
          }
        }
        case "land": {
          if (!confirmation || !slug) throw { code: "INVALID_REQUEST", message: blocker ?? "Not confirmable.", details: {} } satisfies StructuredIpcError;
          // Subscribe before the Land starts so its first progress step is never missed.
          const unlisten = await listen<LandProgress>(WORKTREE_LAND_PROGRESS_EVENT, (event) => {
            const payload = event.payload;
            if (payload.requestId !== id) return;
            if (payload.workspaceId !== undefined && payload.workspaceId !== workspaceId) return;
            if (payload.slug !== undefined && payload.slug !== slug) return;
            setProgress(payload);
          });
          try {
            const result = await invoke<LandResult>("cmd_worktree_land", { request: { workspaceId, slug, confirmation } });
            return { kind: "land", requestId: id, result };
          } catch (error) {
            throw toIpcError(error);
          } finally {
            unlisten();
          }
        }
      }
    },
    [action, attributeSessionId, blocker, body, commitMessage, confirmation, head, slug, target, title, workspaceId],
  );

  const confirm = () => {
    if (blocker || !canSubmit) return;
    setProgress(null);
    void submit(perform, refresh).then((outcome) => {
      if (outcome) onCompleted?.(outcome);
    });
  };

  if (retiring && worktree && head) {
    const retired: Worktree = {
      workspaceId,
      identity: worktree,
      path: worktreePath,
      head: head.head,
      branch: head.branch,
      bare: false,
      detached: head.branch === null,
      locked: null,
      prunable: null,
    };
    return <WorktreeDeleteDialog workspaceId={workspaceId} worktree={retired} onClose={onClose} onDeleted={onClose} />;
  }

  const label = GIT_ACTION_LABEL[action];
  const submitting = phase.kind === "submitting";
  return (
    <Dialog open onOpenChange={(open) => (!open && !submitting ? onClose() : undefined)}>
      <DialogContent
        closeDisabled={submitting}
        data-testid="git-landing-confirm"
        data-action={action}
        onKeyDown={(event) => {
          if (event.key === "Enter" && (event.metaKey || event.ctrlKey)) {
            event.preventDefault();
            confirm();
          }
        }}
      >
        <DialogTitle>{label}</DialogTitle>
        <DialogDescription>
          {isIrreversibleAction(action)
            ? "This rewrites the base branch on the remote. It runs once, only at the head shown here."
            : "This runs once, only at the head shown here. A retry never applies it twice."}
        </DialogDescription>

        <GitWriteSummary
          action={action}
          head={head}
          baseBranch={isWriteAction(action) ? baseBranch.trim() : null}
          requestId={requestId}
          confirmation={confirmation}
        />

        {readError ? (
          <div role="alert" data-testid="git-state-error" data-error-code={readError.code} className="text-[12px] text-destructive">
            {readError.message}
          </div>
        ) : null}

        <div className="flex flex-col gap-2">
          {action === "commit" ? (
            <>
              <div className="rounded-md border border-border px-2 py-1.5 font-mono text-[12px] whitespace-pre-wrap break-words">{commitMessage}</div>
              {attributionCandidate ? (
                <label className="flex items-center gap-2 text-[12px]">
                  <input
                    type="checkbox"
                    checked={attribute}
                    disabled={submitting}
                    onChange={(event) => setAttribute(event.target.checked)}
                    className="size-3 accent-primary"
                  />
                  Attribute commit to active session ({attributionCandidate.title})
                </label>
              ) : null}
            </>
          ) : null}
          {isWriteAction(action) ? (
            <label className="flex flex-col gap-1 text-[11px] text-muted-foreground">
              Base branch
              <input aria-label="Base branch" value={baseBranch} disabled={submitting} onChange={(event) => setBaseBranch(event.target.value)} className={INPUT_CLASS} />
            </label>
          ) : null}
          {action === "prCreate" ? (
            <>
              <label className="flex flex-col gap-1 text-[11px] text-muted-foreground">
                Title
                <input aria-label="Pull request title" value={title} disabled={submitting} onChange={(event) => setTitle(event.target.value)} className={INPUT_CLASS} />
              </label>
              <label className="flex flex-col gap-1 text-[11px] text-muted-foreground">
                Description
                <textarea
                  aria-label="Pull request description"
                  value={body}
                  disabled={submitting}
                  rows={3}
                  onChange={(event) => setBody(event.target.value)}
                  className="w-full resize-y rounded-md border border-input bg-transparent px-2 py-1 text-[12px] outline-none focus-visible:ring-1 focus-visible:ring-ring"
                />
              </label>
            </>
          ) : null}
          {action === "prMergeSquash" ? (
            <label className="flex flex-col gap-1 text-[11px] text-muted-foreground">
              Pull request number
              <input aria-label="Pull request number" inputMode="numeric" value={prNumberText} disabled={submitting} onChange={(event) => setPrNumberText(event.target.value)} className={INPUT_CLASS} />
            </label>
          ) : null}
        </div>

        {action === "land" && submitting && progress ? (
          <div role="status" data-testid="land-progress" data-stage={progress.stage} className="text-[12px] text-muted-foreground">
            {landProgressText(progress)}
          </div>
        ) : null}

        <GitWritePhaseNotice phase={phase} refreshing={refreshing} onRefresh={() => void refresh()} />
        {phase.kind === "done" ? (
          <GitWriteOutcomeView outcome={phase.outcome} onRetire={worktree && action === "land" ? () => setRetiring(true) : undefined} />
        ) : null}

        <div className="flex items-center justify-end gap-2">
          {blocker && head ? <span data-testid="git-write-blocker" className="mr-auto text-[11px] text-muted-foreground">{blocker}</span> : null}
          <button type="button" onClick={onClose} disabled={submitting} className="h-7 rounded-md border border-input px-3 text-[12px] hover:bg-accent disabled:pointer-events-none disabled:opacity-50">
            {phase.kind === "done" ? "Close" : "Cancel"}
          </button>
          {phase.kind === "done" ? null : (
            <button
              type="button"
              onClick={confirm}
              disabled={Boolean(blocker) || !canSubmit}
              className={cn(
                "inline-flex h-7 items-center gap-1 rounded-md px-3 text-[12px] font-medium disabled:pointer-events-none disabled:opacity-50",
                isIrreversibleAction(action) ? "bg-destructive text-destructive-foreground hover:bg-destructive/90" : "bg-primary text-primary-foreground hover:bg-primary/90",
              )}
            >
              <GitCommitHorizontal className="size-3.5" />
              {submitting ? "Working..." : phase.kind === "retryable" ? `Retry ${label.toLowerCase()}` : `Confirm ${label.toLowerCase()}`}
            </button>
          )}
        </div>
      </DialogContent>
    </Dialog>
  );
}
