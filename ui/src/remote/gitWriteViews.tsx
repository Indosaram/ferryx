// The phone's git write state machine and views: the request-id attempt hook, the fenced summary,
// the phase notice and the receipt. Types and pure rules live in `lib/gitWriteTypes.ts`.
import { RefreshCw } from "lucide-react";
import { useCallback, useRef, useState, type ReactNode } from "react";

import { failedDeliveryState, isHeldDeliveryState } from "../lib/canonicalOutcome";
import { cn } from "../lib/cn";
import { openExternal } from "../lib/externalLinks";
import {
  GIT_ACTION_LABEL,
  GIT_BRANCH_MOVED,
  gitWriteErrorText,
  isHeadMovedCode,
  isIrreversibleAction,
  shortSha,
  type GitHeadState,
  type GitLandingAction,
  type GitWriteOutcome,
  type GitWritePhase,
  type WriteConfirmation,
} from "../lib/gitWriteTypes";
import { safeDetailsUrl } from "../lib/supervisorPanel/prLane";
import { toIpcError } from "../lib/tauri";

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
          className="inline-flex h-7 [@media(pointer:coarse)]:min-h-11 [@media(pointer:coarse)]:px-3 w-fit items-center gap-1 rounded-md border border-border px-2.5 text-foreground hover:bg-accent disabled:pointer-events-none disabled:opacity-50"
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
              <button type="button" onClick={() => void openExternal(url)} className="inline-flex [@media(pointer:coarse)]:min-h-11 items-center truncate text-left underline underline-offset-2 hover:text-foreground">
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
        <button type="button" onClick={onRetire} className="inline-flex h-7 [@media(pointer:coarse)]:min-h-11 [@media(pointer:coarse)]:px-3 w-fit items-center rounded-md border border-border px-2.5 text-[12px] hover:bg-accent">
          Retire worktree...
        </button>
      ) : null}
    </div>
  );
}
