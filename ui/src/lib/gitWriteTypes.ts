// Confirmation-bound git writes: commit, push, pull request create, squash merge and Land. Every
// write carries one request id that a double-click or a transient retry reuses, is fenced by the
// HEAD and branch the person saw, and an unknown outcome is held for good. The confirmation digest
// mirrors `confirmation_digest` in `src-tauri/src/ipc/github_pr_write.rs`. The phone sheet
// (`remote/RemoteGitConfirmSheet.tsx`) is the only client that writes.
import { sha256 } from "@noble/hashes/sha2.js";

import type { CanonicalDeliveryState, GitWriteReceipt, GitWriteStatus } from "./scopedContracts";
import type { StructuredIpcError } from "./types";

export type GitLandingAction = "commit" | "push" | "prCreate" | "prMergeSquash" | "land";
/** The writes a `WriteConfirmation` authorizes (`WriteAction` in Rust). */
export type WriteAction = "prCreate" | "prMergeSquash" | "land";

const WRITE_CONFIRMATION_DOMAIN = "ferryx.write-confirmation.v1";
export const GIT_HEAD_MOVED = "GIT_HEAD_MOVED";
export const GIT_BRANCH_MOVED = "GIT_BRANCH_MOVED";
const REQUEST_IN_PROGRESS = "REQUEST_IN_PROGRESS";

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

/** The opaque checkout id receipts are fenced to (`write_repo_id` in Rust). Never a path. The
 * repository root checkout has no slug and is `<ws>/<ws>` (hosts advertising `gitRootCheckout`). */
export function writeRepoId(workspaceId: string, slug: string | null): string {
  return slug === null ? `${workspaceId}/${workspaceId}` : `${workspaceId}/${workspaceId}/${slug}`;
}

function isFullObjectId(value: string): boolean {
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
      return "Nothing is staged to commit.";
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
