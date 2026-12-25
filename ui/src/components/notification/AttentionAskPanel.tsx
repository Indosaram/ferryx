import { useState } from "react";

import {
  AGENT_HISTORY_PROVIDERS,
  readAgentHistory,
  searchAgentHistory,
  type AgentHistoryEntry,
  type AgentHistoryMessage,
  type AgentHistoryPage,
  type AgentHistoryProvider,
} from "../../lib/agentHistory";
import type {
  PromptAction,
  PromptActionError,
  PromptActionOutcome,
  RespondPromptAction,
} from "../../lib/attentionProjection";

export type PromptActionRespondResult =
  | { readonly ok: true; readonly outcome?: PromptActionOutcome }
  | { readonly ok: false; readonly error: PromptActionError | { readonly reason: string; readonly message?: string } };

function isEpisodeSettledError(error: unknown): boolean {
  if (!error) return false;
  if (typeof error === "object" && "reason" in error && (error as { reason?: unknown }).reason === "episodeSettled") {
    return true;
  }
  const text = error instanceof Error ? error.message : String(error);
  return /episode.?settled|already.?settled/i.test(text);
}

export interface PromptActionControlsProps {
  action: PromptAction;
  episodeId: string;
  sessionId?: string | null;
  onRespond?: (
    request: RespondPromptAction,
    context: { sessionId: string | null },
  ) => Promise<PromptActionRespondResult> | PromptActionRespondResult;
  onReviewPlan?: (planTitle: string) => void;
  onSettled?: (episodeId: string, sessionId: string | null) => void;
  className?: string;
}

/**
 * Structured interactive controls for Task 6's `PromptAction` variants.
 * Dispatches `RespondPromptAction` and handles already-settled episodes with
 * non-crashing inline feedback that notifies the parent to reconcile shelf state.
 */
export function PromptActionControls({
  action,
  episodeId,
  sessionId = null,
  onRespond,
  onReviewPlan,
  onSettled,
  className,
}: PromptActionControlsProps) {
  const [busyChoice, setBusyChoice] = useState<string | null>(null);
  const [settledNotice, setSettledNotice] = useState<string | null>(null);
  const [feedbackError, setFeedbackError] = useState<string | null>(null);
  const [resolvedChoice, setResolvedChoice] = useState<string | null>(null);

  const dispatch = async (actionChoice: string) => {
    if (busyChoice !== null || resolvedChoice !== null) return;
    if (!onRespond) {
      setResolvedChoice(actionChoice);
      return;
    }
    setBusyChoice(actionChoice);
    setFeedbackError(null);
    setSettledNotice(null);
    try {
      const result = await onRespond({ episodeId, actionChoice }, { sessionId });
      if (result.ok) {
        setResolvedChoice(actionChoice);
      } else if (isEpisodeSettledError(result.error)) {
        setSettledNotice("This episode was already settled. Refreshing shelf state.");
        onSettled?.(episodeId, sessionId);
      } else if (result.error.reason === "invalidChoice") {
        setFeedbackError("That choice is not valid for this prompt.");
      } else {
        setFeedbackError(
          "message" in result.error && result.error.message
            ? result.error.message
            : "Could not submit action.",
        );
      }
    } catch (caught) {
      if (isEpisodeSettledError(caught)) {
        setSettledNotice("This episode was already settled. Refreshing shelf state.");
        onSettled?.(episodeId, sessionId);
      } else {
        setFeedbackError(caught instanceof Error ? caught.message : String(caught));
      }
    } finally {
      setBusyChoice(null);
    }
  };

  const disabled = busyChoice !== null || settledNotice !== null || resolvedChoice !== null;

  return (
    <div
      data-testid={`prompt-action-${action.type}`}
      className={className ?? "mt-1.5 flex flex-col gap-1.5 rounded-md border border-border bg-card px-2 py-1.5"}
    >
      {action.type === "toolApproval" ? (
        <>
          <div className="flex min-w-0 items-center gap-1.5 text-[11px]">
            <span className="shrink-0 font-semibold text-status-warning">{action.toolName}</span>
            <span className="min-w-0 truncate text-muted-foreground">{action.summary}</span>
          </div>
          <div className="flex items-center gap-1.5">
            <button
              type="button"
              disabled={disabled}
              onClick={() => void dispatch("approve")}
              className="rounded border border-border bg-muted px-2 py-0.5 text-[11px] font-medium text-status-success transition-colors hover:bg-accent disabled:opacity-40 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
            >
              Approve
            </button>
            <button
              type="button"
              disabled={disabled}
              onClick={() => void dispatch("deny")}
              className="rounded border border-border bg-muted px-2 py-0.5 text-[11px] font-medium text-destructive transition-colors hover:bg-accent disabled:opacity-40 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
            >
              Deny
            </button>
          </div>
        </>
      ) : null}

      {action.type === "permissionOverlay" ? (
        <>
          <div className="text-[11px] text-muted-foreground">
            Permission scope: <span className="font-medium text-foreground">{action.scope}</span>
          </div>
          <div className="flex items-center gap-1.5">
            <button
              type="button"
              disabled={disabled}
              onClick={() => void dispatch("approve")}
              className="rounded border border-border bg-muted px-2 py-0.5 text-[11px] font-medium text-status-success transition-colors hover:bg-accent disabled:opacity-40 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
            >
              Approve
            </button>
            <button
              type="button"
              disabled={disabled}
              onClick={() => void dispatch("deny")}
              className="rounded border border-border bg-muted px-2 py-0.5 text-[11px] font-medium text-destructive transition-colors hover:bg-accent disabled:opacity-40 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
            >
              Deny
            </button>
          </div>
        </>
      ) : null}

      {action.type === "askOverlay" ? (
        <>
          <p className="text-[11px] font-medium text-foreground">{action.question}</p>
          <div className="flex flex-wrap gap-1" role="group" aria-label={action.question}>
            {action.options.map((option) => (
              <button
                key={option}
                type="button"
                disabled={disabled}
                onClick={() => void dispatch(option)}
                className="rounded-full border border-border bg-muted px-2.5 py-0.5 text-[11px] font-medium text-foreground transition-colors hover:bg-accent disabled:opacity-40 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
              >
                {option}
              </button>
            ))}
          </div>
        </>
      ) : null}

      {action.type === "questions" ? (
        <p className="text-[11px] text-status-warning">
          {action.count} question{action.count === 1 ? "" : "s"} waiting for input
        </p>
      ) : null}

      {action.type === "planReview" ? (
        <div className="flex items-center justify-between gap-2">
          <span className="min-w-0 truncate text-[11px] font-medium text-foreground">
            {action.planTitle}
          </span>
          <button
            type="button"
            disabled={disabled}
            onClick={() => {
              onReviewPlan?.(action.planTitle);
              void dispatch("review");
            }}
            className="shrink-0 rounded border border-border bg-muted px-2 py-0.5 text-[11px] font-medium text-status-warning transition-colors hover:bg-accent disabled:opacity-40 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
          >
            Review plan
          </button>
        </div>
      ) : null}

      {settledNotice ? (
        <p role="status" data-testid="prompt-action-settled" className="text-[11px] text-status-warning">
          {settledNotice}
        </p>
      ) : null}

      {feedbackError ? (
        <p role="alert" data-testid="prompt-action-error" className="text-[11px] text-destructive">
          {feedbackError}
        </p>
      ) : null}

      {resolvedChoice && !settledNotice ? (
        <p role="status" data-testid="prompt-action-resolved" className="text-[11px] text-status-success">
          Sent: {resolvedChoice}
        </p>
      ) : null}
    </div>
  );
}

export interface AttentionAskServices {
  search: (request: {
    provider: AgentHistoryProvider;
    cwd: string | null;
    query: string;
    cursor: string | null;
    limit: number;
  }) => Promise<AgentHistoryPage<AgentHistoryEntry>>;
  read: (request: {
    entryKey: string;
    cursor: string | null;
    limit: number;
  }) => Promise<AgentHistoryPage<AgentHistoryMessage>>;
}

export interface AttentionAskRange {
  id: string;
  label: string;
  ms: number | null;
}

export const ATTENTION_ASK_RANGES: AttentionAskRange[] = [
  { id: "15m", label: "15m", ms: 15 * 60 * 1000 },
  { id: "30m", label: "30m", ms: 30 * 60 * 1000 },
  { id: "1h", label: "1h", ms: 60 * 60 * 1000 },
  { id: "3h", label: "3h", ms: 3 * 60 * 60 * 1000 },
  { id: "6h", label: "6h", ms: 6 * 60 * 60 * 1000 },
  { id: "12h", label: "12h", ms: 12 * 60 * 60 * 1000 },
  { id: "24h", label: "24h", ms: 24 * 60 * 60 * 1000 },
  { id: "3d", label: "3d", ms: 3 * 24 * 60 * 60 * 1000 },
  { id: "7d", label: "7d", ms: 7 * 24 * 60 * 60 * 1000 },
  { id: "all", label: "All", ms: null },
];

export const DEFAULT_ASK_RANGE_ID = "3h";

// Every provider with a readable store is scanned; a provider whose CLI is absent simply returns
// an empty page with a ROOT_UNAVAILABLE warning.
const ASK_PROVIDERS: readonly AgentHistoryProvider[] = AGENT_HISTORY_PROVIDERS;
const ASK_ENTRY_LIMIT = 24;
const ASK_EVIDENCE_LIMIT = 6;
const ASK_SNIPPETS_PER_ENTRY = 3;
const ASK_MESSAGE_LIMIT = 200;

export interface AttentionAskEvidence {
  entry: AgentHistoryEntry;
  snippets: string[];
}

export interface AttentionAskResult {
  evidence: AttentionAskEvidence[];
  scanned: number;
  partial: boolean;
  warnings: string[];
}

function rangeOf(id: string): AttentionAskRange {
  return ATTENTION_ASK_RANGES.find((range) => range.id === id) ?? ATTENTION_ASK_RANGES[3];
}

export function isWithinRange(entry: AgentHistoryEntry, range: AttentionAskRange, now: number): boolean {
  if (range.ms === null) return true;
  if (typeof entry.modifiedMs !== "number") return true;
  return now - entry.modifiedMs <= range.ms;
}

function matchingSnippets(messages: readonly AgentHistoryMessage[], query: string): string[] {
  const needle = query.trim().toLowerCase();
  if (!needle) return [];
  const snippets: string[] = [];
  for (const message of messages) {
    for (const line of message.text.split("\n")) {
      if (line.toLowerCase().includes(needle) && line.trim()) {
        snippets.push(line.trim().slice(0, 240));
        if (snippets.length >= ASK_SNIPPETS_PER_ENTRY) return snippets;
      }
    }
  }
  return snippets;
}

export async function collectAskEvidence(
  query: string,
  range: AttentionAskRange,
  services: AttentionAskServices,
  now = Date.now(),
): Promise<AttentionAskResult> {
  const warnings: string[] = [];
  let partial = false;
  const candidates: AgentHistoryEntry[] = [];

  const failures: unknown[] = [];
  const pages = await Promise.all(
    ASK_PROVIDERS.map(async (provider) => {
      try {
        return await services.search({
          provider,
          cwd: null,
          query,
          cursor: null,
          limit: ASK_ENTRY_LIMIT,
        });
      } catch (caught) {
        // One unreadable store must not silence the other providers; report it and keep scanning.
        failures.push(caught);
        return { items: [], nextCursor: null, partial: true, warnings: [`SEARCH_FAILED:${provider}`] };
      }
    }),
  );
  // When no store could be searched at all, an empty answer would read as "nothing found";
  // surface the failure instead.
  if (failures.length === ASK_PROVIDERS.length) throw failures[0];
  for (const page of pages) {
    if (page.partial) partial = true;
    warnings.push(...(page.warnings ?? []));
    candidates.push(...page.items.filter((entry) => isWithinRange(entry, range, now)));
  }

  const scanned = candidates.length;
  candidates.sort((a, b) => (b.modifiedMs ?? 0) - (a.modifiedMs ?? 0));

  const evidence: AttentionAskEvidence[] = [];
  for (const entry of candidates) {
    if (evidence.length >= ASK_EVIDENCE_LIMIT) break;
    const page = await services.read({ entryKey: entry.entryKey, cursor: null, limit: ASK_MESSAGE_LIMIT });
    if (page.partial) partial = true;
    warnings.push(...(page.warnings ?? []));
    const snippets = matchingSnippets(page.items, query);
    if (snippets.length > 0) evidence.push({ entry, snippets });
  }

  // Sixteen providers report the same warning (an absent store, a scan limit) over and over;
  // the panel only needs to say it once.
  return { evidence, scanned, partial, warnings: [...new Set(warnings)] };
}

export interface AttentionAskPanelProps {
  services?: AttentionAskServices;
  className?: string;
  promptAction?: PromptAction | null;
  episodeId?: string | null;
  sessionId?: string | null;
  onRespondPromptAction?: PromptActionControlsProps["onRespond"];
  onReviewPlan?: PromptActionControlsProps["onReviewPlan"];
  onPromptActionSettled?: PromptActionControlsProps["onSettled"];
}

const defaultServices: AttentionAskServices = {
  search: searchAgentHistory,
  read: readAgentHistory,
};

export function AttentionAskPanel({
  services = defaultServices,
  className,
  promptAction,
  episodeId,
  sessionId = null,
  onRespondPromptAction,
  onReviewPlan,
  onPromptActionSettled,
}: AttentionAskPanelProps) {
  const [rangeId, setRangeId] = useState(DEFAULT_ASK_RANGE_ID);
  const [question, setQuestion] = useState("");
  const [result, setResult] = useState<AttentionAskResult | null>(null);
  const [asked, setAsked] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const range = rangeOf(rangeId);

  const submit = async () => {
    const query = question.trim();
    if (!query || busy) return;
    setBusy(true);
    setError(null);
    try {
      const next = await collectAskEvidence(query, range, services);
      setResult(next);
      setAsked(query);
    } catch (caught) {
      setResult(null);
      setError(caught instanceof Error ? caught.message : String(caught));
    } finally {
      setBusy(false);
    }
  };

  const formatTime = (ms: number | null | undefined) =>
    typeof ms === "number" ? new Date(ms).toLocaleString() : "No time information";

  return (
    <div className={className} data-testid="attention-ask">
      {promptAction && episodeId ? (
        <div className="px-3 pt-2">
          <PromptActionControls
            action={promptAction}
            episodeId={episodeId}
            sessionId={sessionId}
            onRespond={onRespondPromptAction}
            onReviewPlan={onReviewPlan}
            onSettled={onPromptActionSettled}
          />
        </div>
      ) : null}
      <div className="flex flex-wrap gap-1 px-3 py-2" role="group" aria-label="Time range">
        {ATTENTION_ASK_RANGES.map((candidate) => (
          <button
            key={candidate.id}
            type="button"
            data-testid={`ask-range-${candidate.id}`}
            aria-pressed={candidate.id === rangeId}
            onClick={() => setRangeId(candidate.id)}
            className={
              candidate.id === rangeId
                ? "rounded px-2 py-0.5 text-[11px] bg-primary/15 text-primary"
                : "rounded px-2 py-0.5 text-[11px] text-muted-foreground hover:bg-accent hover:text-foreground"
            }
          >
            {candidate.label}
          </button>
        ))}
      </div>

      <form
        className="flex items-center gap-1.5 px-3 pb-2"
        onSubmit={(event) => {
          event.preventDefault();
          void submit();
        }}
      >
        <input
          value={question}
          onChange={(event) => setQuestion(event.target.value)}
          aria-label="Ask past conversations"
          placeholder="What are you looking for?"
          className="min-w-0 flex-1 rounded border border-input bg-background px-2 py-1 text-xs outline-none focus:border-ring"
        />
        <button
          type="submit"
          disabled={busy || question.trim().length === 0}
          className="rounded bg-primary px-2.5 py-1 text-[11px] font-medium text-primary-foreground disabled:opacity-40"
        >
          {busy ? "Searching…" : "Ask"}
        </button>
      </form>

      {error ? (
        <p role="alert" className="px-3 pb-2 text-[11px] text-destructive">
          {error}
        </p>
      ) : null}

      {result && result.evidence.length === 0 ? (
        <p role="status" className="px-3 pb-3 text-[11px] text-muted-foreground">
          {range.ms === null
            ? `No messages matching “${asked}” were found across all conversations, so there is nothing to base an answer on.`
            : `No messages matching “${asked}” were found in the last ${range.label}, so there is nothing to base an answer on.`}
        </p>
      ) : null}

      {result && result.evidence.length > 0 ? (
        <div className="min-h-0 flex-1 overflow-y-auto px-3 pb-3">
          <p className="pb-1.5 text-[11px] text-muted-foreground">
            {range.ms === null ? "All" : `Last ${range.label}`} · {result.evidence.length}{" "}
            {result.evidence.length === 1 ? "match" : "matches"} from {result.scanned}{" "}
            {result.scanned === 1 ? "conversation" : "conversations"}
            {result.partial ? " · Partial search" : ""}
          </p>
          <ul className="flex flex-col gap-2">
            {result.evidence.map((item) => (
              <li
                key={item.entry.entryKey}
                data-testid={`ask-evidence-${item.entry.entryKey}`}
                className="rounded border border-border px-2 py-1.5"
              >
                <div className="flex items-center justify-between gap-2">
                  <span className="truncate text-[11px] font-medium">
                    {item.entry.providerSession.id}
                  </span>
                  <span className="shrink-0 text-[10px] text-muted-foreground">
                    {formatTime(item.entry.modifiedMs)}
                  </span>
                </div>
                <span className="block truncate text-[10px] text-muted-foreground">{item.entry.cwd}</span>
                <ul className="pt-1">
                  {item.snippets.map((snippet, index) => (
                    <li key={index} className="text-[11px] leading-snug">
                      {snippet}
                    </li>
                  ))}
                </ul>
              </li>
            ))}
          </ul>
          {result.warnings.length > 0 ? (
            <p className="pt-2 text-[10px] text-muted-foreground">
              {result.warnings.length} {result.warnings.length === 1 ? "warning" : "warnings"}
            </p>
          ) : null}
        </div>
      ) : null}

      {!result && !error ? (
        <p className="px-3 pb-3 text-[11px] text-muted-foreground">
          Pick a time range and ask a question to find supporting messages from conversations in that range. Results are not summarized.
        </p>
      ) : null}
    </div>
  );
}
