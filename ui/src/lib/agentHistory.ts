import { invoke } from "@tauri-apps/api/core";

// Mirrors `CanonicalProvider` in `crates/ferryx-foundation/src/scoped_contracts.rs`; every entry has a history
// root in `provider_history_roots` and a reader in `ferryx_scope/history/`.
export const AGENT_HISTORY_PROVIDERS = [
  "claude",
  "codex",
  "omo",
  "pi",
  "omp",
  "gjc",
  "antigravity",
  "opencode",
  "copilot",
  "cursor",
  "kimi",
  "cline",
  "grok",
  "droid",
  "crush",
] as const;

export type AgentHistoryProvider = (typeof AGENT_HISTORY_PROVIDERS)[number];

const AGENT_HISTORY_PROVIDER_LABELS: Readonly<Record<AgentHistoryProvider, string>> = {
  claude: "Claude",
  codex: "Codex",
  omo: "omo",
  pi: "pi",
  omp: "omp",
  gjc: "gjc",
  antigravity: "Antigravity",
  opencode: "OpenCode",
  copilot: "Copilot",
  cursor: "Cursor",
  kimi: "Kimi",
  cline: "Cline",
  grok: "Grok",
  droid: "Droid",
  crush: "Crush",
};

export function agentHistoryProviderLabel(provider: string): string {
  return AGENT_HISTORY_PROVIDER_LABELS[provider as AgentHistoryProvider] ?? provider;
}

export type AgentHistoryEntry = {
  entryKey: string;
  provider: AgentHistoryProvider;
  providerSession: { key: "session_id" | "conversation_id"; id: string; transcriptPath?: string | null };
  cwd: string;
  version?: string | null;
  parentId?: string | null;
  modifiedMs?: number | null;
};

export type AgentHistoryMessage = {
  ordinal: number;
  role: string;
  text: string;
  id?: string | null;
  parentId?: string | null;
};

export type AgentHistoryPage<T> = {
  items: T[];
  nextCursor: string | null;
  partial: boolean;
  warnings: string[];
};

/** `matches` are `[start, end)` UTF-8 byte offsets into `text` (`make_snippet` in the index). */
export type AgentHistorySnippet = { text: string; matches: Array<[number, number]> };

export type AgentHistoryCoverage = {
  indexedSources: number;
  evictedSources: number;
  excludedRoots: string[];
  capReached: boolean;
};

/** One matching message (`IndexedHit`): its conversation's entry fields plus the message. */
export type AgentHistorySearchHit = AgentHistoryEntry & {
  accountId: string;
  messageId: string;
  ordinal: number;
  role: string;
  snippet: AgentHistorySnippet;
  score: number;
  timestampMs: number;
  rankBucket: number;
  rowid: number;
};

export type AgentHistorySearchPage = AgentHistoryPage<AgentHistorySearchHit> & {
  coverage: AgentHistoryCoverage;
};

/** `cmd_agent_history_index_status` / `_rebuild` reply (`IndexStatus`). */
export type AgentHistoryIndexState = {
  coverage: AgentHistoryCoverage;
  scanComplete: boolean;
  scanEpoch: number;
};

/**
 * An omitted `provider` searches every provider and an empty `query` browses the newest
 * messages; `humanOnly`, `tags` and `accountId` narrow the hits.
 */
export type AgentHistorySearchRequest = {
  provider?: AgentHistoryProvider;
  cwd: string | null;
  query: string;
  cursor: string | null;
  limit: number;
  humanOnly?: boolean;
  tags?: string[];
  accountId?: string;
};

export async function searchAgentHistory(request: AgentHistorySearchRequest): Promise<AgentHistorySearchPage> {
  return await invoke<AgentHistorySearchPage>("cmd_agent_history_search", request);
}

/** Purges the local search index and rebuilds it from the history stores. */
export async function rebuildAgentHistorySearchIndex(): Promise<AgentHistoryIndexState> {
  return await invoke<AgentHistoryIndexState>("cmd_agent_history_index_rebuild");
}

// The backend names a source that changed mid-read only by these exact messages
// (`map_history_error` / `map_search_error` in `src-tauri/src/ipc/agent_history.rs`).
const SOURCE_CHANGED_MESSAGES: ReadonlySet<string> = new Set([
  "history source modified during scan",
  "history source changed",
]);

/** A read or search hit a transcript that changed on disk; reloading fixes it. */
export function isAgentHistorySourceChanged(error: { code: string; message: string } | null): boolean {
  return error !== null && error.code === "INTERNAL_ERROR" && SOURCE_CHANGED_MESSAGES.has(error.message);
}

/** The conversation a hit belongs to, without the per-message fields. */
export function agentHistoryEntryOfHit(hit: AgentHistorySearchHit): AgentHistoryEntry {
  return {
    entryKey: hit.entryKey,
    provider: hit.provider,
    providerSession: hit.providerSession,
    cwd: hit.cwd,
    version: hit.version,
    parentId: hit.parentId,
    modifiedMs: hit.modifiedMs,
  };
}

/** The `data-message-id` of a read message: its id, else its ordinal. */
export function agentHistoryMessageDomId(message: Pick<AgentHistoryMessage, "id" | "ordinal">): string {
  return message.id ?? String(message.ordinal);
}

export function agentHistoryHitMatchesMessage(
  hit: Pick<AgentHistorySearchHit, "messageId" | "ordinal">,
  message: Pick<AgentHistoryMessage, "id" | "ordinal">,
): boolean {
  return (message.id != null && message.id === hit.messageId) || message.ordinal === hit.ordinal;
}

export type AgentHistorySnippetSegment = { text: string; match: boolean };

function utf8Length(codePoint: number): number {
  if (codePoint < 0x80) return 1;
  if (codePoint < 0x800) return 2;
  if (codePoint < 0x10000) return 3;
  return 4;
}

/**
 * Splits a snippet into plain and matched runs for React `<mark>` rendering. Byte offsets are
 * mapped to string indices; an offset that is out of range or inside a character is dropped,
 * and overlapping ranges are merged, so the runs always rejoin to exactly `snippet.text`.
 */
export function agentHistorySnippetSegments(snippet: AgentHistorySnippet): AgentHistorySnippetSegment[] {
  const text = typeof snippet.text === "string" ? snippet.text : "";
  const indexOfByte = new Map<number, number>();
  let byte = 0;
  for (let index = 0; index < text.length; ) {
    indexOfByte.set(byte, index);
    const codePoint = text.codePointAt(index) ?? 0;
    byte += utf8Length(codePoint);
    index += codePoint > 0xffff ? 2 : 1;
  }
  indexOfByte.set(byte, text.length);

  const ranges: Array<[number, number]> = [];
  for (const range of Array.isArray(snippet.matches) ? snippet.matches : []) {
    if (!Array.isArray(range)) continue;
    const start = indexOfByte.get(range[0]);
    const end = indexOfByte.get(range[1]);
    if (start === undefined || end === undefined || start >= end) continue;
    ranges.push([start, end]);
  }
  ranges.sort((a, b) => a[0] - b[0]);
  const merged: Array<[number, number]> = [];
  for (const range of ranges) {
    const last = merged[merged.length - 1];
    if (last && range[0] <= last[1]) last[1] = Math.max(last[1], range[1]);
    else merged.push([range[0], range[1]]);
  }

  const segments: AgentHistorySnippetSegment[] = [];
  let cursor = 0;
  for (const [start, end] of merged) {
    if (start > cursor) segments.push({ text: text.slice(cursor, start), match: false });
    segments.push({ text: text.slice(start, end), match: true });
    cursor = end;
  }
  if (cursor < text.length) segments.push({ text: text.slice(cursor), match: false });
  return segments;
}

export async function readAgentHistory(request: {
  entryKey: string;
  cursor: string | null;
  limit: number;
}): Promise<AgentHistoryPage<AgentHistoryMessage>> {
  return await invoke<AgentHistoryPage<AgentHistoryMessage>>("cmd_agent_history_read", request);
}
