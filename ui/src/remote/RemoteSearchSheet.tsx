/**
 * Phone history search across every agent provider on the connected computer.
 *
 * `GET /api/v1/agent-history/search` travels only inside the paired end-to-end channel
 * (`remoteFetchE2E`); without one the sheet says so instead of falling back to plaintext relay
 * HTTP. Matches are rendered as React `<mark>` runs from the host's byte offsets, and no host
 * path is ever shown.
 */
import { ArrowLeft, ChevronDown, Play, Search } from "lucide-react";
import { useCallback, useEffect, useRef, useState } from "react";
import { ErrorNote } from "../components/ui/ErrorNote";
import { Switch } from "../components/ui/switch";
import { cn } from "../lib/cn";
import { plainError, type PlainError } from "../lib/userFacingError";
import { tr } from "../mail/app/i18n/language";
import { MobileChatMessage } from "./chat/MobileChatMessage";
import { MobileSheet } from "./chat/MobileSheet";
import {
  formatHistoryCoverageSummary,
  formatHistoryTimestamp,
  isValidHistoryTag,
  normalizeHistoryQuery,
  normalizeHistoryTag,
} from "../lib/historySearchShared";
import {
  AGENT_HISTORY_PROVIDERS,
  agentHistoryProviderLabel,
  agentHistorySnippetSegments,
  type AgentHistoryProvider,
} from "../lib/agentHistory";
import { remoteFetchE2E } from "./relayE2E";

export const HISTORY_SEARCH_CAPABILITY = "historySearchV1";
export const HISTORY_READ_CAPABILITY = "historyReadV1";
export const REMOTE_HISTORY_SEARCH_PATH = "/api/v1/agent-history/search";
export const REMOTE_HISTORY_READ_PATH = "/api/v1/agent-history/read";

export class HistorySearchError extends Error {
  readonly code: string;
  constructor(code: string, message: string) {
    super(message);
    this.code = code;
  }
}
const PAGE_LIMIT = 30;
const FIELD =
  "h-11 w-full rounded-lg border border-chat-border bg-chat-surface-raised text-phone-input text-chat-foreground placeholder:text-chat-foreground-secondary focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring";

export interface RemoteHistorySearchRequest {
  readonly query: string;
  readonly provider: AgentHistoryProvider | null;
  readonly humanOnly: boolean;
  readonly tags: readonly string[];
  readonly cursor: string | null;
  readonly limit: number;
}

export interface RemoteHistoryHit {
  readonly key: string;
  readonly entryKey: string | null;
  readonly provider: string;
  readonly providerSessionId: string;
  readonly messageId: string;
  readonly role: string;
  readonly snippet: { readonly text: string; readonly matches: ReadonlyArray<readonly [number, number]> };
  readonly timestampMs: number | null;
}

export interface RemoteHistorySearchPage {
  readonly items: readonly RemoteHistoryHit[];
  readonly nextCursor: string | null;
  readonly partial: boolean;
  readonly coverage: { readonly indexedSources: number; readonly excludedRootCount: number; readonly capReached: boolean };
}

export function remoteHistorySearchPath(request: RemoteHistorySearchRequest): string {
  const params = new URLSearchParams();
  params.set("query", request.query);
  params.set("limit", String(request.limit));
  if (request.provider) params.set("provider", request.provider);
  if (request.humanOnly) params.set("humanOnly", "true");
  for (const tag of request.tags) params.append("tags", tag);
  if (request.cursor) params.set("cursor", request.cursor);
  return `${REMOTE_HISTORY_SEARCH_PATH}?${params.toString()}`;
}

function text(value: unknown): string | null {
  return typeof value === "string" && value.length > 0 ? value : null;
}

function count(value: unknown): number {
  return typeof value === "number" && Number.isInteger(value) && value >= 0 ? value : 0;
}

function parseHit(raw: unknown): RemoteHistoryHit | null {
  if (!raw || typeof raw !== "object") return null;
  const row = raw as Record<string, unknown>;
  const provider = text(row.provider);
  const messageId = text(row.messageId);
  const session = row.providerSession && typeof row.providerSession === "object"
    ? text((row.providerSession as Record<string, unknown>).id)
    : null;
  const snippet = row.snippet && typeof row.snippet === "object" ? row.snippet as Record<string, unknown> : null;
  if (!provider || !messageId || !session || !snippet || typeof snippet.text !== "string") return null;
  const matches = Array.isArray(snippet.matches)
    ? snippet.matches.filter((range): range is [number, number] =>
      Array.isArray(range) && range.length === 2 && Number.isInteger(range[0]) && Number.isInteger(range[1]))
    : [];
  return {
    key: `${provider}\u0000${session}\u0000${messageId}`,
    entryKey: text(row.entryKey),
    provider,
    providerSessionId: session,
    messageId,
    role: text(row.role) ?? "unknown",
    snippet: { text: snippet.text, matches },
    timestampMs: typeof row.timestampMs === "number" && Number.isFinite(row.timestampMs) ? row.timestampMs : null,
  };
}

export function parseRemoteHistorySearchPage(raw: unknown): RemoteHistorySearchPage | null {
  if (!raw || typeof raw !== "object" || !Array.isArray((raw as { items?: unknown }).items)) return null;
  const body = raw as Record<string, unknown>;
  const coverage = body.coverage && typeof body.coverage === "object" ? body.coverage as Record<string, unknown> : {};
  return {
    items: (body.items as unknown[]).map(parseHit).filter((hit): hit is RemoteHistoryHit => hit !== null),
    nextCursor: text(body.nextCursor),
    partial: body.partial === true,
    coverage: {
      indexedSources: count(coverage.indexedSources),
      excludedRootCount: Array.isArray(coverage.excludedRoots) ? coverage.excludedRoots.length : 0,
      capReached: coverage.capReached === true,
    },
  };
}

/** Searches the host's history inside the paired end-to-end channel registered for `baseUrl`. */
export async function searchRemoteHistory(args: {
  readonly baseUrl: string;
  readonly token: string;
  readonly request: RemoteHistorySearchRequest;
  readonly signal?: AbortSignal;
}): Promise<RemoteHistorySearchPage> {
  const response = await remoteFetchE2E(args.baseUrl, remoteHistorySearchPath(args.request), {
    headers: { Authorization: `Bearer ${args.token}` },
    signal: args.signal,
  });
  if (!response.ok) throw new Error(`HISTORY_SEARCH_FAILED: HTTP ${response.status}`);
  const page = parseRemoteHistorySearchPage(await response.json());
  if (page === null) throw new Error("HISTORY_SEARCH_FAILED: malformed page");
  return page;
}

export interface RemoteHistoryReadPage {
  readonly items: readonly RemoteHistoryConversationMessage[];
  readonly nextCursor: string | null;
}

/** Reads one paginated past conversation by `entryKey` inside the paired E2E channel. */
export async function readRemoteHistoryByEntryKey(args: {
  readonly baseUrl: string;
  readonly token: string;
  readonly entryKey: string;
  readonly cursor?: string | null;
  readonly limit?: number;
  readonly signal?: AbortSignal;
}): Promise<RemoteHistoryReadPage> {
  const params = new URLSearchParams();
  params.set("entryKey", args.entryKey);
  params.set("limit", String(args.limit ?? 20));
  if (args.cursor) params.set("cursor", args.cursor);
  const response = await remoteFetchE2E(
    args.baseUrl,
    `${REMOTE_HISTORY_READ_PATH}?${params.toString()}`,
    {
      headers: { Authorization: `Bearer ${args.token}` },
      signal: args.signal,
    },
  );
  if (!response.ok) {
    throw new HistorySearchError(`HTTP_${response.status}`, `Failed to load conversation (HTTP ${response.status}).`);
  }
  const body = (await response.json()) as unknown;
  if (!body || typeof body !== "object" || !Array.isArray((body as { items?: unknown }).items)) {
    throw new HistorySearchError("INVALID_RESPONSE", "Server returned an invalid conversation page.");
  }
  const rawItems = (body as { items: unknown[] }).items;
  const items: RemoteHistoryConversationMessage[] = [];
  for (let index = 0; index < rawItems.length; index += 1) {
    const raw = rawItems[index];
    if (!raw || typeof raw !== "object") {
      throw new HistorySearchError("INVALID_RESPONSE", "Server returned a malformed message row.");
    }
    const row = raw as Record<string, unknown>;
    const content = typeof row.text === "string" ? row.text : typeof row.content === "string" ? row.content : null;
    if (content === null) {
      throw new HistorySearchError("INVALID_RESPONSE", "Server returned a message without text.");
    }
    const rawRole = text(row.role);
    const role: "user" | "assistant" | "system" =
      rawRole === "user" || rawRole === "assistant" || rawRole === "system" ? rawRole : "assistant";
    const id = text(row.id) ?? text(row.messageId) ?? (typeof row.ordinal === "number" ? String(row.ordinal) : `msg-${index}`);
    items.push({ id, role, content });
  }
  return {
    items,
    nextCursor: text((body as Record<string, unknown>).nextCursor),
  };
}

/** Reads one live session's conversation inside the paired end-to-end channel. */
export async function readRemoteHistoryConversation(args: {
  readonly baseUrl: string;
  readonly token: string;
  readonly sessionId: string;
  readonly signal?: AbortSignal;
}): Promise<readonly RemoteHistoryConversationMessage[]> {
  const response = await remoteFetchE2E(
    args.baseUrl,
    `/api/v1/agent-history/${encodeURIComponent(args.sessionId)}`,
    {
      headers: { Authorization: `Bearer ${args.token}` },
      signal: args.signal,
    },
  );
  if (!response.ok) throw new Error(`HISTORY_READ_FAILED: HTTP ${response.status}`);
  const body = (await response.json()) as { items?: unknown[] };
  const items = Array.isArray(body?.items) ? body.items : [];
  return items
    .map((raw, index): RemoteHistoryConversationMessage | null => {
      if (!raw || typeof raw !== "object") return null;
      const row = raw as Record<string, unknown>;
      const content = typeof row.text === "string" ? row.text : typeof row.content === "string" ? row.content : null;
      if (content === null) return null;
      const rawRole = text(row.role);
      const role: "user" | "assistant" | "system" =
        rawRole === "user" || rawRole === "assistant" || rawRole === "system" ? rawRole : "assistant";
      const id = text(row.id) ?? text(row.messageId) ?? `msg-${index}`;
      return { id, role, content };
    })
    .filter((msg): msg is RemoteHistoryConversationMessage => msg !== null);
}

/** The one Ferryx session whose rows publish `providerSessionId`; ambiguous or absent is `null`. */
export function sessionIdForProviderSession(rows: readonly unknown[], providerSessionId: string): string | null {
  const found = new Set<string>();
  for (const raw of rows) {
    if (!raw || typeof raw !== "object") continue;
    const row = raw as Record<string, unknown>;
    const provider = row.providerSession && typeof row.providerSession === "object"
      ? (row.providerSession as Record<string, unknown>).id
      : null;
    if (provider !== providerSessionId) continue;
    const target = row.target && typeof row.target === "object" ? row.target as Record<string, unknown> : null;
    const sessionId = text(row.sessionId) ?? (target ? text(target.sessionId) : null);
    if (sessionId) found.add(sessionId);
  }
  return found.size === 1 ? [...found][0] : null;
}

export interface RemoteHistoryConversationMessage {
  readonly id: string;
  readonly role: "user" | "assistant" | "system";
  readonly content: string;
}

export interface RemoteSearchSheetProps {
  readonly open: boolean;
  /** False when the host lacks `historySearchV1` or no end-to-end channel is up. */
  readonly available: boolean;
  readonly search: (request: RemoteHistorySearchRequest, signal: AbortSignal) => Promise<RemoteHistorySearchPage>;
  readonly resolveSessionId?: (hit: RemoteHistoryHit) => string | null;
  readonly readByEntryKey?: (entryKey: string, cursor: string | null, signal: AbortSignal) => Promise<RemoteHistoryReadPage>;
  readonly readConversation?: (sessionId: string, signal: AbortSignal) => Promise<readonly RemoteHistoryConversationMessage[]>;
  readonly onOpenHit: (hit: RemoteHistoryHit) => void;
  readonly onClose: () => void;
}

type SearchState =
  | { readonly kind: "idle" }
  | { readonly kind: "loading" }
  | { readonly kind: "failed"; readonly error: PlainError }
  | { readonly kind: "ready"; readonly page: RemoteHistorySearchPage };

function Snippet({ hit }: { readonly hit: RemoteHistoryHit }) {
  const segments = agentHistorySnippetSegments({
    text: hit.snippet.text,
    matches: hit.snippet.matches.map(([start, end]) => [start, end]),
  });
  return (
    <span className="line-clamp-3 break-words text-sm text-chat-foreground">
      {segments.map((segment, index) => segment.match
        ? <mark key={index} className="rounded-sm bg-chat-primary/25 px-0.5 text-chat-foreground">{segment.text}</mark>
        : <span key={index}>{segment.text}</span>)}
    </span>
  );
}

export function RemoteSearchSheet({
  open,
  available,
  search,
  resolveSessionId,
  readByEntryKey,
  readConversation,
  onOpenHit,
  onClose,
}: RemoteSearchSheetProps) {
  const onOpenChange = useCallback((next: boolean) => {
    if (!next) onClose();
  }, [onClose]);
  const [query, setQuery] = useState("");
  const [provider, setProvider] = useState<AgentHistoryProvider | null>(null);
  const [humanOnly, setHumanOnly] = useState(false);
  const [tag, setTag] = useState("");
  const [state, setState] = useState<SearchState>({ kind: "idle" });
  const [selectedHit, setSelectedHit] = useState<RemoteHistoryHit | null>(null);
  const [detailState, setDetailState] = useState<
    | { readonly kind: "idle" }
    | { readonly kind: "loading" }
    | { readonly kind: "unavailable" }
    | { readonly kind: "failed"; readonly code: string; readonly error: PlainError }
    | {
        readonly kind: "ready";
        readonly messages: readonly RemoteHistoryConversationMessage[];
        readonly nextCursor: string | null;
        readonly loadingMore: boolean;
      }
  >({ kind: "idle" });
  const abortRef = useRef<AbortController | null>(null);
  const detailAbortRef = useRef<AbortController | null>(null);
  const detailMessagesRef = useRef<HTMLDivElement | null>(null);

  useEffect(() => () => {
    abortRef.current?.abort();
    detailAbortRef.current?.abort();
  }, []);
  useEffect(() => {
    if (!open) {
      abortRef.current?.abort();
      detailAbortRef.current?.abort();
      setSelectedHit(null);
      setDetailState({ kind: "idle" });
    }
  }, [open]);

  const trimmedTag = normalizeHistoryTag(tag);
  const tagValid = isValidHistoryTag(tag);

  const [loadingMore, setLoadingMore] = useState(false);

  const run = useCallback(async () => {
    if (!available || !tagValid) return;
    abortRef.current?.abort();
    const controller = new AbortController();
    abortRef.current = controller;
    setLoadingMore(false);
    setState({ kind: "loading" });
    try {
      const page = await search({
        query: normalizeHistoryQuery(query),
        provider,
        humanOnly,
        tags: trimmedTag ? [trimmedTag] : [],
        cursor: null,
        limit: PAGE_LIMIT,
      }, controller.signal);
      if (!controller.signal.aborted) setState({ kind: "ready", page });
    } catch (err: unknown) {
      if (!controller.signal.aborted) {
        setState({
          kind: "failed",
          error: plainError(err, tr("Couldn't search right now.", "지금은 검색할 수 없습니다.")),
        });
      }
    }
  }, [available, humanOnly, provider, query, search, tagValid, trimmedTag]);

  const loadMore = useCallback(async () => {
    if (!available || !tagValid || loadingMore || state.kind !== "ready" || !state.page.nextCursor) return;
    const controller = new AbortController();
    abortRef.current = controller;
    setLoadingMore(true);
    try {
      const nextPage = await search({
        query: normalizeHistoryQuery(query),
        provider,
        humanOnly,
        tags: trimmedTag ? [trimmedTag] : [],
        cursor: state.page.nextCursor,
        limit: PAGE_LIMIT,
      }, controller.signal);
      if (!controller.signal.aborted) {
        setState((current) =>
          current.kind !== "ready"
            ? { kind: "ready", page: nextPage }
            : {
                kind: "ready",
                page: {
                  ...nextPage,
                  items: [...current.page.items, ...nextPage.items],
                },
              },
        );
      }
    } catch {
      // Keep existing results on load-more error.
    } finally {
      if (!controller.signal.aborted) setLoadingMore(false);
    }
  }, [available, humanOnly, loadingMore, provider, query, search, state, tagValid, trimmedTag]);

  useEffect(() => {
    if (!selectedHit || detailState.kind !== "ready") return;
    const container = detailMessagesRef.current;
    if (!container) return;
    const target = Array.from(container.querySelectorAll<HTMLElement>("[data-message-id]")).find(
      (el) => el.getAttribute("data-message-id") === selectedHit.messageId,
    );
    if (target && typeof target.scrollIntoView === "function") {
      target.scrollIntoView({ block: "center", behavior: "smooth" });
    }
  }, [detailState, selectedHit]);

  const openHit = useCallback(async (hit: RemoteHistoryHit) => {
    if (!readByEntryKey && (!readConversation || !resolveSessionId)) {
      onOpenHit(hit);
      return;
    }
    setSelectedHit(hit);
    detailAbortRef.current?.abort();
    const controller = new AbortController();
    detailAbortRef.current = controller;

    if (readByEntryKey && hit.entryKey) {
      setDetailState({ kind: "loading" });
      try {
        const page = await readByEntryKey(hit.entryKey, null, controller.signal);
        if (!controller.signal.aborted) {
          setDetailState({ kind: "ready", messages: page.items, nextCursor: page.nextCursor, loadingMore: false });
        }
      } catch (err: unknown) {
        if (!controller.signal.aborted) {
          const code = err instanceof HistorySearchError ? err.code : "HISTORY_READ_FAILED";
          setDetailState({
            kind: "failed",
            code,
            error: plainError(err, tr("Couldn't load that conversation.", "대화를 불러오지 못했습니다.")),
          });
        }
      }
      return;
    }

    const sessionId = resolveSessionId?.(hit) ?? null;
    if (!sessionId || !readConversation) {
      setDetailState({ kind: "unavailable" });
      return;
    }
    setDetailState({ kind: "loading" });
    try {
      const messages = await readConversation(sessionId, controller.signal);
      if (!controller.signal.aborted) {
        setDetailState({ kind: "ready", messages, nextCursor: null, loadingMore: false });
      }
    } catch (err: unknown) {
      if (!controller.signal.aborted) {
        const code = err instanceof HistorySearchError ? err.code : "HISTORY_READ_FAILED";
        setDetailState({
          kind: "failed",
          code,
          error: plainError(err, tr("Couldn't load that conversation.", "대화를 불러오지 못했습니다.")),
        });
      }
    }
  }, [onOpenHit, readByEntryKey, readConversation, resolveSessionId]);

  const loadMoreDetail = useCallback(async () => {
    if (!selectedHit?.entryKey || !readByEntryKey || detailState.kind !== "ready" || !detailState.nextCursor || detailState.loadingMore) {
      return;
    }
    const controller = new AbortController();
    detailAbortRef.current = controller;
    setDetailState({ ...detailState, loadingMore: true });
    try {
      const page = await readByEntryKey(selectedHit.entryKey, detailState.nextCursor, controller.signal);
      if (!controller.signal.aborted) {
        setDetailState((prev) =>
          prev.kind !== "ready"
            ? prev
            : { kind: "ready", messages: [...prev.messages, ...page.items], nextCursor: page.nextCursor, loadingMore: false },
        );
      }
    } catch (err: unknown) {
      if (!controller.signal.aborted) {
        const code = err instanceof HistorySearchError ? err.code : "HISTORY_READ_FAILED";
        setDetailState({
          kind: "failed",
          code,
          error: plainError(err, tr("Couldn't load more messages.", "메시지를 더 불러오지 못했습니다.")),
        });
      }
    }
  }, [detailState, readByEntryKey, selectedHit]);

  const closeDetail = useCallback(() => {
    detailAbortRef.current?.abort();
    setSelectedHit(null);
    setDetailState({ kind: "idle" });
  }, []);

  return (
    <MobileSheet open={open} onOpenChange={onOpenChange} title="Search history" ariaLabel="Search history" testId="remote-search-sheet">
      {!available ? (
        <p role="status" data-testid="remote-search-unavailable" className="px-2 pb-3 text-sm text-chat-foreground-secondary">
          History search needs an end-to-end encrypted connection to a computer whose Ferryx supports it.
        </p>
      ) : selectedHit ? (
        <div className="flex flex-col gap-2 px-2 pb-3" data-testid="remote-search-detail">
          <div className="flex items-center justify-between gap-2">
            <button
              type="button"
              data-testid="remote-search-back"
              onClick={closeDetail}
              className="flex min-h-11 items-center gap-1.5 rounded-lg px-2 text-sm font-medium text-chat-foreground hover:bg-chat-surface-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
            >
              <ArrowLeft aria-hidden="true" className="size-4" />
              Back
            </button>
            {resolveSessionId?.(selectedHit) ? (
              <button
                type="button"
                data-testid="remote-search-open-session"
                onClick={() => onOpenHit(selectedHit)}
                className="flex min-h-11 items-center gap-1.5 rounded-lg bg-chat-foreground px-3 text-sm font-medium text-chat-screen hover:opacity-90 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
              >
                <Play aria-hidden="true" className="size-4" />
                Open session
              </button>
            ) : null}
          </div>
          {!resolveSessionId?.(selectedHit) ? (
            <p className="text-xs text-chat-foreground-secondary" data-testid="remote-search-resume-unavailable">
              Resuming a closed past conversation from the phone is not available yet (no remote resume route).
            </p>
          ) : null}
          {detailState.kind === "loading" ? (
            <p role="status" className="py-4 text-sm text-chat-foreground-secondary">Loading conversation…</p>
          ) : null}
          {detailState.kind === "unavailable" ? (
            <p role="status" data-testid="remote-search-detail-unavailable" className="py-4 text-sm text-chat-foreground-secondary">
              This past conversation isn&apos;t open in a session on this computer, and this host doesn&apos;t support reading closed conversations yet.
            </p>
          ) : null}
          {detailState.kind === "failed" ? (
            <div data-error-code={detailState.code} className="py-4">
              <ErrorNote
                error={detailState.error}
                data-testid="remote-search-detail-error"
                className="text-sm text-chat-foreground"
              />
            </div>
          ) : null}
          {detailState.kind === "ready" ? (
            <div ref={detailMessagesRef} className="space-y-2">
              {detailState.messages.length === 0 ? (
                <p className="py-4 text-sm text-chat-foreground-secondary">No messages in this conversation.</p>
              ) : (
                detailState.messages.map((msg) => (
                  <div
                    key={msg.id}
                    data-message-id={msg.id}
                    className={cn(
                      "rounded-lg",
                      msg.id === selectedHit.messageId && "ring-2 ring-chat-primary",
                    )}
                  >
                    <MobileChatMessage id={msg.id} role={msg.role} content={msg.content} />
                  </div>
                ))
              )}
              {detailState.nextCursor ? (
                <button
                  type="button"
                  data-testid="remote-search-detail-load-more"
                  disabled={detailState.loadingMore}
                  onClick={() => void loadMoreDetail()}
                  className="flex min-h-11 w-full items-center justify-center rounded-lg border border-chat-border bg-chat-surface-raised px-3 text-sm font-medium text-chat-foreground hover:bg-chat-surface-hover disabled:opacity-50"
                >
                  {detailState.loadingMore ? "Loading…" : "Load more"}
                </button>
              ) : null}
            </div>
          ) : null}
        </div>
      ) : (
        <>
          <form
            role="search"
            className="flex flex-col gap-2 px-2 pb-2"
            onSubmit={(event) => {
              event.preventDefault();
              void run();
            }}
          >
            <div className="relative">
              <Search aria-hidden="true" className="pointer-events-none absolute left-3 top-1/2 size-4 -translate-y-1/2 text-chat-foreground-secondary" />
              <input
                type="search"
                enterKeyHint="search"
                aria-label="Search messages"
                value={query}
                onChange={(event) => setQuery(event.target.value)}
                placeholder="Search messages"
                className={cn(FIELD, "pl-9 pr-3")}
              />
            </div>
            <div className="grid grid-cols-2 gap-2">
              <div className="relative">
                <select
                  aria-label="Provider"
                  value={provider ?? ""}
                  onChange={(event) => setProvider(event.target.value === "" ? null : event.target.value as AgentHistoryProvider)}
                  className={cn(FIELD, "appearance-none truncate pl-3 pr-8")}
                >
                  <option value="">All agents</option>
                  {AGENT_HISTORY_PROVIDERS.map((id) => (
                    <option key={id} value={id}>{agentHistoryProviderLabel(id)}</option>
                  ))}
                </select>
                <ChevronDown aria-hidden="true" className="pointer-events-none absolute right-3 top-1/2 size-4 -translate-y-1/2 text-chat-foreground-secondary" />
              </div>
              <input
                type="text"
                aria-label="Tag"
                aria-invalid={!tagValid}
                value={tag}
                onChange={(event) => setTag(event.target.value)}
                placeholder="Tag"
                autoCapitalize="none"
                className={cn(FIELD, "px-3")}
              />
            </div>
            <label className="flex min-h-11 items-center justify-between gap-3 px-1 text-sm text-chat-foreground">
              Only messages I wrote
              <Switch aria-label="Only messages I wrote" checked={humanOnly} onCheckedChange={setHumanOnly} />
            </label>
            <button
              type="submit"
              disabled={!tagValid}
              className="flex h-11 w-full items-center justify-center rounded-lg bg-chat-foreground px-3 text-sm font-medium text-chat-screen hover:opacity-90 disabled:opacity-50 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
            >
              Search
            </button>
            {!tagValid ? (
              <p role="alert" data-testid="remote-search-tag-error" className="text-xs text-chat-danger">
                Tags can only contain letters, numbers, dots, underscores, or hyphens.
              </p>
            ) : null}
          </form>
          <div className="pb-2">
            {state.kind === "loading" ? <p role="status" className="px-2 py-3 text-sm text-chat-foreground-secondary">Searching…</p> : null}
            {state.kind === "failed" ? <ErrorNote error={state.error} className="px-2 py-3 text-sm text-chat-foreground" /> : null}
            {state.kind === "ready" ? (
              <>
                <p data-testid="remote-search-coverage" className="px-2 py-1 text-xs text-chat-foreground-secondary">
                  {formatHistoryCoverageSummary(state.page.coverage)}
                </p>
                {state.page.items.length === 0 ? (
                  <p className="px-2 py-6 text-center text-sm text-chat-foreground-secondary">No matching messages.</p>
                ) : (
                  <ul className="space-y-1">
                    {state.page.items.map((hit) => {
                      const timestampLabel = formatHistoryTimestamp(hit.timestampMs);
                      return (
                        <li key={hit.key}>
                          <button
                            type="button"
                            data-testid="remote-search-hit"
                            data-message-id={hit.messageId}
                            onClick={() => void openHit(hit)}
                            className="flex min-h-11 w-full flex-col items-start gap-1 rounded-lg px-2 py-2 text-left hover:bg-chat-surface-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
                          >
                            <span className="text-xs text-chat-foreground-secondary">
                              {`${agentHistoryProviderLabel(hit.provider)} · ${hit.role}${timestampLabel ? ` · ${timestampLabel}` : ""}`}
                            </span>
                            <Snippet hit={hit} />
                          </button>
                        </li>
                      );
                    })}
                  </ul>
                )}
                {state.page.nextCursor ? (
                  <div className="px-2 pt-2">
                    <button
                      type="button"
                      data-testid="remote-search-load-more"
                      disabled={loadingMore}
                      onClick={() => void loadMore()}
                      className="flex min-h-11 w-full items-center justify-center rounded-lg border border-chat-border bg-chat-surface-raised px-3 text-sm font-medium text-chat-foreground hover:bg-chat-surface-hover disabled:opacity-50"
                    >
                      {loadingMore ? "Loading…" : "Load more"}
                    </button>
                  </div>
                ) : null}
              </>
            ) : null}
          </div>
        </>
      )}
    </MobileSheet>
  );
}
