import { agentHistoryProviderLabel, type AgentHistorySearchHit, type AgentHistorySnippet } from "./agentHistory";

export const HISTORY_TAG_PATTERN = /^[A-Za-z0-9][A-Za-z0-9_.-]{0,63}$/;

export function normalizeHistoryQuery(query: string): string {
  return query.trim();
}

export function normalizeHistoryTag(tag: string): string {
  return tag.trim();
}

export function isValidHistoryTag(tag: string): boolean {
  const trimmed = normalizeHistoryTag(tag);
  return trimmed === "" || HISTORY_TAG_PATTERN.test(trimmed);
}

export function formatHistoryTimestamp(timestampMs: number | null | undefined): string | null {
  if (typeof timestampMs !== "number" || !Number.isFinite(timestampMs) || timestampMs <= 0) {
    return null;
  }
  try {
    return new Date(timestampMs).toLocaleString("en-US", {
      month: "short",
      day: "numeric",
      hour: "2-digit",
      minute: "2-digit",
    });
  } catch {
    return null;
  }
}

export interface HistoryCoverageSummaryInput {
  readonly indexedSources: number;
  readonly excludedRootCount: number;
  readonly capReached: boolean;
}

export function formatHistoryCoverageSummary(coverage: HistoryCoverageSummaryInput): string {
  const parts = [`Searched ${coverage.indexedSources} conversations.`];
  if (coverage.capReached) {
    parts.push("The index is full, so the oldest conversations may be missing.");
  }
  if (coverage.excludedRootCount > 0) {
    parts.push(`${coverage.excludedRootCount} history folders were not indexed.`);
  }
  return parts.join(" ");
}

export interface NormalizedHistoryResultRow {
  readonly key: string;
  readonly provider: string;
  readonly providerLabel: string;
  readonly role: string;
  readonly timestampLabel: string | null;
  readonly snippet: AgentHistorySnippet;
  readonly messageId: string;
}

export function normalizeDesktopHistoryHit(hit: AgentHistorySearchHit): NormalizedHistoryResultRow {
  return {
    key: `${hit.entryKey}:${hit.messageId}:${hit.rowid}`,
    provider: hit.provider,
    providerLabel: agentHistoryProviderLabel(hit.provider),
    role: hit.role,
    timestampLabel: formatHistoryTimestamp(hit.timestampMs || hit.modifiedMs),
    snippet: hit.snippet,
    messageId: hit.messageId,
  };
}
