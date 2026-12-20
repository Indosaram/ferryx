/**
 * Phone history search across every agent provider on the connected computer.
 *
 * `GET /api/v1/agent-history/search` travels only inside the paired end-to-end channel
 * (`remoteFetchE2E`); without one the sheet says so instead of falling back to plaintext relay
 * HTTP. Matches are rendered as React `<mark>` runs from the host's byte offsets, and no host
 * path is ever shown.
 */
import { useCallback, useEffect, useId, useRef, useState } from "react";
import { useOverlayHistory } from "./home/usePhoneNavigation";
import {
  AGENT_HISTORY_PROVIDERS,
  agentHistoryProviderLabel,
  agentHistorySnippetSegments,
  type AgentHistoryProvider,
} from "../lib/agentHistory";
import { remoteFetchE2E } from "./relayE2E";

export const HISTORY_SEARCH_CAPABILITY = "historySearchV1";
export const REMOTE_HISTORY_SEARCH_PATH = "/api/v1/agent-history/search";
const PAGE_LIMIT = 30;
const TAG_PATTERN = /^[A-Za-z0-9][A-Za-z0-9_.-]{0,63}$/;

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

export interface RemoteSearchSheetProps {
  readonly open: boolean;
  /** False when the host lacks `historySearchV1` or no end-to-end channel is up. */
  readonly available: boolean;
  readonly search: (request: RemoteHistorySearchRequest, signal: AbortSignal) => Promise<RemoteHistorySearchPage>;
  readonly onOpenHit: (hit: RemoteHistoryHit) => void;
  readonly onClose: () => void;
}

type SearchState =
  | { readonly kind: "idle" }
  | { readonly kind: "loading" }
  | { readonly kind: "failed" }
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

export function RemoteSearchSheet({ open, available, search, onOpenHit, onClose }: RemoteSearchSheetProps) {
  useOverlayHistory(open, onClose);
  const titleId = useId();
  const [query, setQuery] = useState("");
  const [provider, setProvider] = useState<AgentHistoryProvider | null>(null);
  const [humanOnly, setHumanOnly] = useState(false);
  const [tag, setTag] = useState("");
  const [state, setState] = useState<SearchState>({ kind: "idle" });
  const abortRef = useRef<AbortController | null>(null);

  useEffect(() => () => abortRef.current?.abort(), []);
  useEffect(() => {
    if (!open) {
      abortRef.current?.abort();
      return;
    }
    const onKey = (event: KeyboardEvent) => {
      if (event.key === "Escape") onClose();
    };
    window.addEventListener("keydown", onKey, true);
    return () => window.removeEventListener("keydown", onKey, true);
  }, [open, onClose]);

  const trimmedTag = tag.trim();
  const tagValid = trimmedTag === "" || TAG_PATTERN.test(trimmedTag);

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
        query: query.trim(),
        provider,
        humanOnly,
        tags: trimmedTag ? [trimmedTag] : [],
        cursor: null,
        limit: PAGE_LIMIT,
      }, controller.signal);
      if (!controller.signal.aborted) setState({ kind: "ready", page });
    } catch {
      if (!controller.signal.aborted) setState({ kind: "failed" });
    }
  }, [available, humanOnly, provider, query, search, tagValid, trimmedTag]);

  const loadMore = useCallback(async () => {
    if (!available || !tagValid || loadingMore || state.kind !== "ready" || !state.page.nextCursor) return;
    const controller = new AbortController();
    abortRef.current = controller;
    setLoadingMore(true);
    try {
      const nextPage = await search({
        query: query.trim(),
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

  if (!open) return null;

  return (
    <>
      <button
        type="button"
        aria-label="Close search history"
        data-testid="remote-search-backdrop"
        onClick={onClose}
        className="fixed inset-0 z-40 bg-black/50"
      />
      <div
        role="dialog"
        aria-modal="true"
        aria-labelledby={titleId}
        data-testid="remote-search-sheet"
        className="fixed inset-x-0 bottom-0 z-50 flex max-h-[85dvh] flex-col rounded-t-2xl border-t border-chat-border bg-chat-surface pb-safe text-chat-foreground shadow-lg"
      >
      <div className="flex items-center gap-2 px-4 pt-3 pb-2">
        <h2 id={titleId} className="min-w-0 flex-1 text-base font-semibold">Search history</h2>
        <button
          type="button"
          onClick={onClose}
          className="flex h-11 items-center rounded-lg px-3 text-sm font-medium hover:bg-chat-surface-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
        >
          Close
        </button>
      </div>
      {!available ? (
        <p role="status" data-testid="remote-search-unavailable" className="px-4 pb-[calc(env(safe-area-inset-bottom,0px)+24px)] text-sm text-chat-foreground-secondary">
          History search needs an end-to-end encrypted connection to a computer whose Ferryx supports it.
        </p>
      ) : (
        <>
          <form
            role="search"
            className="space-y-2 px-4 pb-2"
            onSubmit={(event) => {
              event.preventDefault();
              void run();
            }}
          >
            <input
              type="search"
              aria-label="Search messages"
              value={query}
              onChange={(event) => setQuery(event.target.value)}
              placeholder="Search messages"
              className="h-11 w-full rounded-lg border border-chat-border bg-chat-surface-raised px-3 text-phone-input text-chat-foreground placeholder:text-chat-foreground-secondary focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
            />
            <div className="flex flex-wrap items-center gap-2">
              <select
                aria-label="Provider"
                value={provider ?? ""}
                onChange={(event) => setProvider(event.target.value === "" ? null : event.target.value as AgentHistoryProvider)}
                className="h-11 rounded-lg border border-chat-border bg-chat-surface-raised px-2 text-phone-input text-chat-foreground"
              >
                <option value="">All providers</option>
                {AGENT_HISTORY_PROVIDERS.map((id) => (
                  <option key={id} value={id}>{agentHistoryProviderLabel(id)}</option>
                ))}
              </select>
              <label className="flex h-11 items-center gap-2 px-1 text-sm">
                <input type="checkbox" checked={humanOnly} onChange={(event) => setHumanOnly(event.target.checked)} />
                Human only
              </label>
              <input
                type="text"
                aria-label="Tag"
                aria-invalid={!tagValid}
                value={tag}
                onChange={(event) => setTag(event.target.value)}
                placeholder="Tag"
                className="h-11 w-28 rounded-lg border border-chat-border bg-chat-surface-raised px-2 text-phone-input text-chat-foreground placeholder:text-chat-foreground-secondary"
              />
              <button
                type="submit"
                disabled={!tagValid}
                className="flex h-11 items-center rounded-lg bg-chat-surface-raised px-3 text-sm font-medium hover:bg-chat-surface-hover disabled:opacity-50 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
              >
                Search
              </button>
            </div>
            {!tagValid ? (
              <p role="alert" data-testid="remote-search-tag-error" className="text-xs text-chat-danger">
                Tags can only contain letters, numbers, dots, underscores, or hyphens.
              </p>
            ) : null}
          </form>
          <div className="min-h-0 flex-1 overflow-y-auto px-2 pb-[calc(env(safe-area-inset-bottom,0px)+16px)]">
            {state.kind === "loading" ? <p role="status" className="px-2 py-3 text-sm text-chat-foreground-secondary">Searching...</p> : null}
            {state.kind === "failed" ? <p role="alert" className="px-2 py-3 text-sm text-chat-foreground">Couldn't search right now. Try again.</p> : null}
            {state.kind === "ready" ? (
              <>
                <p data-testid="remote-search-coverage" className="px-2 py-1 text-xs text-chat-foreground-secondary">
                  {`Searched ${state.page.coverage.indexedSources} conversations.`}
                  {state.page.coverage.capReached ? " The index is full, so the oldest conversations may be missing." : ""}
                  {state.page.coverage.excludedRootCount > 0 ? ` ${state.page.coverage.excludedRootCount} history folders were not indexed.` : ""}
                </p>
                {state.page.items.length === 0 ? (
                  <p className="px-2 py-6 text-center text-sm text-chat-foreground-secondary">No matching messages.</p>
                ) : (
                  <ul className="space-y-1">
                    {state.page.items.map((hit) => (
                      <li key={hit.key}>
                        <button
                          type="button"
                          data-testid="remote-search-hit"
                          data-message-id={hit.messageId}
                          onClick={() => onOpenHit(hit)}
                          className="flex min-h-11 w-full flex-col items-start gap-1 rounded-lg px-2 py-2 text-left hover:bg-chat-surface-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
                        >
                          <span className="text-xs text-chat-foreground-secondary">
                            {`${agentHistoryProviderLabel(hit.provider)} · ${hit.role}`}
                          </span>
                          <Snippet hit={hit} />
                        </button>
                      </li>
                    ))}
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
      </div>
    </>
  );
}
