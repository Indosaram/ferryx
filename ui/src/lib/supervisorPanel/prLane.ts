// The pull-request lane as the panel draws it (todo 10). The hub decides the lane and its order
// (`pr_lane.rs`, todo 9); this module only renders that order and pairs a PR with the worktree
// that is already checked out on its head branch, so "Hand to agent" never creates one.
import type { PrCheckState, PrLaneKind, PullRequest } from "./contract";

/** The lane order the plan fixes: who acts next first. Declared order is the display order. */
export const PR_LANE_ORDER: readonly PrLaneKind[] = [
  "waits_on_owner",
  "agent_working",
  "failing",
  "pending",
];

/** The one label each lane shows. */
export const PR_LANE_LABEL: Record<PrLaneKind, string> = {
  waits_on_owner: "Waits on you",
  agent_working: "Agent working",
  failing: "Checks failing",
  pending: "Pending",
};

/** Check state in words, so a row never leans on colour alone. */
export const PR_CHECKS_LABEL: Record<PrCheckState, string> = {
  success: "Checks passing",
  failure: "Checks failing",
  pending: "Checks running",
  none: "No checks",
};

export interface PullRequestRowView {
  url: string;
  number: number;
  title: string;
  repo: string;
  lane: PrLaneKind;
  laneLabel: string;
  checks: PrCheckState;
  checksLabel: string;
  draft: boolean;
  reviewRequested: boolean;
  /** `owner/repo#12`; the row's one-line identity. */
  label: string;
  /** The branch the agent's worktree must hold; matched, never created. */
  headRefName: string;
  /** The worktree already on this head branch, when one exists: what "Hand to agent" uses. */
  worktreePath: string | null;
}

export interface PrLaneView {
  rows: PullRequestRowView[];
  /** `gh` failed: the lane is empty for this reason, not because nothing waits. */
  outage: string | null;
  outageLabel: string | null;
  refreshedAtMs: number;
}

/** What a hand-off needs from a worktree: the checkout path and its branch. */
export interface WorktreeOnBranch {
  readonly path: string;
  readonly branch?: string | null;
}

const OUTAGE_LABEL: Record<string, string> = {
  gh_missing: "GitHub's command line tool is not installed here.",
  gh_unauthenticated: "GitHub is not signed in on this computer.",
  graphql_error: "GitHub refused the pull request query.",
  gh_failed: "GitHub could not be read just now.",
};

/** One check on a PR's last commit, as the hub's `prChecks` lists it (`pr_lane.rs`). */
export type PrCheckItemState = "passing" | "failing" | "pending" | "neutral" | "cancelled";

export interface PrCheck {
  readonly name: string;
  readonly state: PrCheckItemState;
  readonly detailsUrl: string | null;
  /** GitHub listed only the first checks; more exist than are shown. */
  readonly truncatedHint: boolean;
}

/**
 * Why the lane holds what it holds. Only `ok` and `no_pull_request` describe GitHub; the others
 * mean the lane could not be read, so an empty list must not read as "nothing waits".
 */
export type PrLaneStatus =
  | { readonly kind: "ok" }
  | { readonly kind: "no_pull_request" }
  | { readonly kind: "tool_missing" }
  | { readonly kind: "unauthenticated" }
  | { readonly kind: "query_error"; readonly code: string };

/** Each PR's individual checks keyed by PR number; a PR without any is left out. */
export function prChecksByNumber(lane: { readonly prs: readonly PullRequest[] }): Record<number, readonly PrCheck[]> {
  const byNumber: Record<number, readonly PrCheck[]> = {};
  for (const pr of lane.prs) if (pr.prChecks && pr.prChecks.length > 0) byNumber[pr.number] = pr.prChecks;
  return byNumber;
}

/** `refs/heads/x` and `x` name the same branch. */
export function shortBranch(branch: string | null | undefined): string | null {
  if (!branch) return null;
  return branch.startsWith("refs/heads/") ? branch.slice("refs/heads/".length) : branch;
}

/**
 * The first worktree checked out exactly on `headRefName`. Matching is on the branch name only
 * and never on a prefix: handing a PR to an agent must land in the checkout that holds its code.
 */
export function worktreeFor(
  headRefName: string,
  worktrees: readonly WorktreeOnBranch[],
): WorktreeOnBranch | null {
  const wanted = shortBranch(headRefName);
  if (!wanted) return null;
  return worktrees.find((worktree) => shortBranch(worktree.branch) === wanted) ?? null;
}

/** Control characters (C0, DEL, C1 incl. NEL), line separators and bidi overrides/isolates. */
function isUnsafeTextChar(char: string): boolean {
  const code = char.charCodeAt(0);
  return (
    code <= 0x1f ||
    (code >= 0x7f && code <= 0x9f) ||
    code === 0x2028 ||
    code === 0x2029 ||
    (code >= 0x202a && code <= 0x202e) ||
    (code >= 0x2066 && code <= 0x2069)
  );
}

/** A check name as one line: unsafe characters become spaces and whitespace runs collapse. */
export function singleLineCheckName(name: string): string {
  return Array.from(name, (char) => (isUnsafeTextChar(char) ? " " : char))
    .join("")
    .replace(/\s+/g, " ")
    .trim();
}

/** Only an `https://` link with no whitespace or unsafe characters is interpolated. */
export function safeDetailsUrl(url: string | null | undefined): string | null {
  if (!url || !url.startsWith("https://")) return null;
  return /\s/.test(url) || Array.from(url).some(isUnsafeTextChar) ? null : url;
}

/** The prompt a hand-off delivers; the plan fixes its wording. */
export function handOffPrompt(pr: Pick<PullRequest, "number">): string {
  return `Address PR #${pr.number}: review comments and failing checks`;
}

/** The prompt that hands one failing check to an agent, with the check's log link when known. */
export function handOffCheckPrompt(prNumber: number, check: Pick<PrCheck, "name" | "detailsUrl">): string {
  const url = safeDetailsUrl(check.detailsUrl);
  const details = url ? ` (details: ${url})` : "";
  return `Fix the failing check "${singleLineCheckName(check.name)}" on PR #${prNumber}${details}`;
}

/** The agent a hand-off starts. PR work lands in the branch that already exists, so the default
 *  launch is enough; the daemon refuses an agent it does not know. */
export const HAND_OFF_AGENT = "claude";

function laneRank(lane: PrLaneKind): number {
  const index = PR_LANE_ORDER.indexOf(lane);
  return index < 0 ? PR_LANE_ORDER.length : index;
}

/**
 * The lane as rows: waits-on-owner first, then the rest in the plan's order, newest first inside
 * a lane. A PR the hub ordered stays put when two share a lane and an update time.
 */
export function buildPrLaneView(
  lane: { prs: readonly PullRequest[]; outage: string | null; refreshedAtMs: number },
  worktrees: readonly WorktreeOnBranch[] = [],
): PrLaneView {
  const rows = lane.prs
    .map((pr) => {
      const worktree = worktreeFor(pr.headRefName, worktrees);
      return {
        url: pr.url,
        number: pr.number,
        title: pr.title,
        repo: pr.repo,
        lane: pr.lane,
        laneLabel: PR_LANE_LABEL[pr.lane] ?? PR_LANE_LABEL.pending,
        checks: pr.checks,
        checksLabel: PR_CHECKS_LABEL[pr.checks] ?? PR_CHECKS_LABEL.none,
        draft: pr.isDraft,
        reviewRequested: pr.reviewRequested,
        label: `${pr.repo}#${pr.number}`,
        headRefName: pr.headRefName,
        worktreePath: worktree ? worktree.path : null,
      } satisfies PullRequestRowView;
    })
    .sort((a, b) => laneRank(a.lane) - laneRank(b.lane));
  return {
    rows,
    outage: lane.outage,
    outageLabel: lane.outage ? (OUTAGE_LABEL[lane.outage] ?? OUTAGE_LABEL.gh_failed) : null,
    refreshedAtMs: lane.refreshedAtMs,
  };
}

/** The refusal a hand-off shows when no worktree holds the PR's branch; nothing is spawned. */
export function noWorktreeMessage(pr: Pick<PullRequest, "headRefName" | "number">): string {
  return `No worktree is on ${pr.headRefName}, so PR #${pr.number} has nowhere to go. Check that branch out first.`;
}

/** Per-PR auto-wake watch state displayed by `PrSection`. */
export interface PrWatchState {
  readonly watched: boolean;
  readonly lastEventContext?: string | null;
}

/** Canonical watch key for one PR (`owner/repo#number`). */
export function prWatchKey(pr: Pick<PullRequestRowView, "repo" | "number">): string {
  return `${pr.repo}#${pr.number}`;
}

/** Resolves a PR's watch state from a map keyed by `owner/repo#number` or stringified PR number. */
export function resolvePrWatchState(
  row: Pick<PullRequestRowView, "repo" | "number">,
  watchedPrs?: Readonly<Record<string, boolean | PrWatchState>>,
): PrWatchState | null {
  if (!watchedPrs) return null;
  const entry = watchedPrs[prWatchKey(row)] ?? watchedPrs[String(row.number)];
  if (entry === undefined) return null;
  return typeof entry === "boolean" ? { watched: entry } : entry;
}
