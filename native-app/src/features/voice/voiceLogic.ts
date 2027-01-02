import type { StatusProps } from "../../ui/Status";

import type { DeliveryStateKind, DispatchOutcome, VoiceTargetSession } from "./types";

export const DEFAULT_SCHEDULED_SEND_MINUTES = 10;

/**
 * CHECK: Exact values of `DICTIONARY_HINTS_MAX_ENTRIES`, `DICTIONARY_HINT_MAX_LENGTH`,
 * and `DICTIONARY_HINT_MAP_ARROW` are NOT SHOWN in the contract.
 * Replace these defaults when integrating with the shared constants module.
 */
export const DEFAULT_DICTIONARY_CONFIG = {
  maxEntries: 100,
  maxLength: 80,
  mapArrow: "->",
} as const;

/**
 * Joins a dictation utterance onto committed text.
 * Contract: `return /\s$/.test(base) ? base + next : `${base} ${next}`;`
 * CHECK: The contract snippet does not explicitly show the `base === ""` guard,
 * which would otherwise prepend a leading space to the first utterance.
 */
export function joinUtterance(base: string, next: string): string {
  if (next.length === 0) return base;
  if (base.length === 0) return next;
  return /\s$/.test(base) ? `${base}${next}` : `${base} ${next}`;
}

/**
 * Pre-selects only IDs present in `sessions`, preserving order and deduplicating.
 */
export function filterInitialSessionIds(
  initialSessionIds: readonly string[],
  sessions: readonly VoiceTargetSession[],
): string[] {
  const validIds = new Set(sessions.map((session) => session.sessionId));
  const seen = new Set<string>();
  const filtered: string[] = [];
  for (const id of initialSessionIds) {
    if (validIds.has(id) && !seen.has(id)) {
      seen.add(id);
      filtered.push(id);
    }
  }
  return filtered;
}

/**
 * Toggles a target session ID in selection order.
 */
export function toggleSessionId(current: readonly string[], sessionId: string): string[] {
  return current.includes(sessionId) ? current.filter((id) => id !== sessionId) : [...current, sessionId];
}

/**
 * Returns true only if zero targets failed.
 */
export function allTargetsSucceeded(outcomes: readonly DispatchOutcome[]): boolean {
  return outcomes.length > 0 && outcomes.every((outcome) => outcome.state.state !== "failed");
}

export interface ParsedDictionaryDraft {
  readonly entries: readonly string[];
  readonly overLongCount: number;
  readonly extraSkippedCount: number;
}

/**
 * Splits lines, trims, drops blanks, skips entries exceeding `maxLength`,
 * and caps the total at `maxEntries`.
 */
export function parseDictionaryDraft(draft: string, maxEntries: number, maxLength: number): ParsedDictionaryDraft {
  const rawLines = draft.split(/\r?\n/);
  const kept: string[] = [];
  let overLongCount = 0;
  let extraSkippedCount = 0;

  for (const rawLine of rawLines) {
    const trimmed = rawLine.trim();
    if (trimmed.length === 0) continue;
    if (trimmed.length > maxLength) {
      overLongCount += 1;
      continue;
    }
    if (kept.length >= maxEntries) {
      extraSkippedCount += 1;
      continue;
    }
    kept.push(trimmed);
  }

  return { entries: kept, overLongCount, extraSkippedCount };
}

/**
 * Maps a delivery state to the shared `Status` component's `kind`.
 */
export function defaultMapDeliveryStatusKind(state: DeliveryStateKind): StatusProps["kind"] {
  switch (state) {
    case "failed":
      return "failed";
    case "offline":
      return "offline";
    case "sent":
    case "delivered":
      return "done";
    case "queued":
    case "scheduled":
      return "waiting";
    case "pending":
    case "sending":
      return "working";
  }
}
