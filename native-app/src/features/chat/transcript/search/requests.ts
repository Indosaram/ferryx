// Searches what was said to every agent of a computer, and reads a conversation that was found.
import type { Requests } from "../../../worktrees/requests";
import { parseTimestamp } from "../shared";

export const SEARCH_CAPABILITY = "historySearchV1";
export const READ_CAPABILITY = "historyReadV1";
const ROUTE = "/api/v1/agent-history";
const HITS = 30;
const MESSAGES = 20;
const TAG = /^[A-Za-z0-9][A-Za-z0-9_.-]{0,63}$/;
export const isTag = (text: string): boolean => TAG.test(text);
export const PROVIDERS = ["claude", "codex", "omo", "pi", "omp", "gjc", "antigravity", "opencode", "copilot", "cursor", "kimi", "cline", "grok", "droid", "crush"] as const;

export type Query = { readonly text: string; readonly provider: string | null; readonly mine: boolean; readonly tag: string };
export type Segment = { readonly text: string; readonly match: boolean };
export type Hit = {
  readonly key: string;
  readonly entryKey: string | null;
  readonly provider: string;
  readonly conversation: string;
  readonly message: string;
  readonly role: string;
  readonly snippet: readonly Segment[];
  readonly at: number | null;
};
export type Coverage = { readonly searched: number; readonly left: number; readonly full: boolean };
export type HitPage = { readonly hits: readonly Hit[]; readonly next: string | null; readonly coverage: Coverage };
export type Message = { readonly id: string; readonly role: string; readonly text: string };
export type MessagePage = { readonly messages: readonly Message[]; readonly next: string | null };

type Fields = Record<string, unknown>;
const fields = (value: unknown): Fields => (typeof value === "object" && value !== null ? (value as Fields) : {});
const word = (value: unknown): string | null => (typeof value === "string" && value ? value : null);
const count = (value: unknown): number => (typeof value === "number" && Number.isInteger(value) && value >= 0 ? value : 0);

/** The computer counts the matches in bytes of UTF-8. */
export function segmentsOf(text: string, matches: unknown): readonly Segment[] {
  const bytes = new TextEncoder().encode(text);
  const read = (from: number, to: number) => new TextDecoder().decode(bytes.subarray(from, to));
  const segments: Segment[] = [];
  let at = 0;
  for (const range of Array.isArray(matches) ? matches : []) {
    const [start, end] = Array.isArray(range) ? (range as unknown[]) : [];
    if (!Number.isInteger(start) || !Number.isInteger(end) || (start as number) < at || (end as number) <= (start as number) || (end as number) > bytes.length) continue;
    if ((start as number) > at) segments.push({ text: read(at, start as number), match: false });
    segments.push({ text: read(start as number, end as number), match: true });
    at = end as number;
  }
  if (at < bytes.length) segments.push({ text: read(at, bytes.length), match: false });
  return segments;
}

function hitOf(value: unknown): Hit[] {
  const row = fields(value);
  const snippet = fields(row.snippet);
  const [provider, message, conversation] = [word(row.provider), word(row.messageId), word(fields(row.providerSession).id)];
  if (!provider || !message || !conversation || typeof snippet.text !== "string") return [];
  return [{ key: [provider, conversation, message].join(" "), entryKey: word(row.entryKey), provider, conversation, message, role: word(row.role) ?? "", snippet: segmentsOf(snippet.text, snippet.matches), at: parseTimestamp(row.timestampMs) }];
}

const listOf = (items: unknown): readonly unknown[] => {
  if (!Array.isArray(items)) throw new Error("The computer's answer holds no list");
  return items;
};

export async function searchHistory({ call }: Requests, { text, provider, mine, tag }: Query, cursor: string | null): Promise<HitPage> {
  const query = new URLSearchParams({ query: text, limit: String(HITS), ...(provider && { provider }), ...(mine && { humanOnly: "true" }), ...(tag && { tags: tag }), ...(cursor && { cursor }) });
  const body = await call(`${ROUTE}/search?${query.toString()}`);
  const coverage = fields(body.coverage);
  return {
    hits: listOf(body.items).flatMap(hitOf),
    next: word(body.nextCursor),
    coverage: { searched: count(coverage.indexedSources), left: Array.isArray(coverage.excludedRoots) ? coverage.excludedRoots.length : 0, full: coverage.capReached === true },
  };
}

export async function readConversation({ call }: Requests, entryKey: string, cursor: string | null): Promise<MessagePage> {
  const query = new URLSearchParams({ entryKey, limit: String(MESSAGES), ...(cursor && { cursor }) });
  const body = await call(`${ROUTE}/read?${query.toString()}`);
  const messages = listOf(body.items).map((value, index) => {
    const row = fields(value);
    const text = typeof row.text === "string" ? row.text : row.content;
    if (typeof text !== "string") throw new Error("The computer sent a message without text");
    return { id: word(row.id) ?? word(row.messageId) ?? String(typeof row.ordinal === "number" ? row.ordinal : index), role: word(row.role) ?? "assistant", text };
  });
  return { messages, next: word(body.nextCursor) };
}

/** The one session in which a conversation is open. Null where none is, or more than one says so. */
export async function sessionOf({ call }: Requests, conversation: string): Promise<{ readonly sessionId: string; readonly daemonEpoch: string | null } | null> {
  const found = new Map<string, string | null>();
  for (const value of listOf((await call("/api/v1/sessions")).sessions)) {
    const row = fields(value);
    const target = fields(row.target);
    const id = word(row.sessionId) ?? word(target.sessionId);
    if (id && word(fields(row.providerSession).id) === conversation) found.set(id, word(row.daemonEpoch) ?? word(target.daemonEpoch));
  }
  const [only] = found;
  return found.size === 1 && only ? { sessionId: only[0], daemonEpoch: only[1] } : null;
}
