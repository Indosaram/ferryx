import {
  AlertCircle,
  AlertTriangle,
  History,
  Loader2,
  MessageSquare,
  Play,
  RefreshCw,
  Search,
  ShieldCheck,
  X,
} from "lucide-react";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";

import { AttentionAskPanel } from "./notification/AttentionAskPanel";

import {
  AGENT_HISTORY_PROVIDERS,
  agentHistoryEntryOfHit,
  agentHistoryHitMatchesMessage,
  agentHistoryMessageDomId,
  agentHistoryProviderLabel,
  agentHistorySnippetSegments,
  isAgentHistorySourceChanged,
  readAgentHistory,
  rebuildAgentHistorySearchIndex,
  searchAgentHistory,
  type AgentHistoryCoverage,
  type AgentHistoryEntry,
  type AgentHistoryMessage,
  type AgentHistoryProvider,
  type AgentHistorySearchHit,
  type AgentHistorySnippet,
} from "../lib/agentHistory";
import { cn } from "../lib/cn";
import { normalizeDesktopHistoryHit, normalizeHistoryQuery } from "../lib/historySearchShared";
import { toIpcError } from "../lib/tauri";
import { type StructuredIpcError } from "../lib/types";
import { errorDetail, plainError } from "../lib/userFacingError";
import { tr } from "../mail/app/i18n/language";
import { ErrorNote } from "./ui/ErrorNote";

export type AgentHistoryServices = {
  search: typeof searchAgentHistory;
  read: typeof readAgentHistory;
  rebuild?: typeof rebuildAgentHistorySearchIndex;
};

export interface AgentHistoryDialogProps {
  workspaceId: string;
  projectName: string;
  cwd: string | null;
  onClose: () => void;
  onResume: (entry: AgentHistoryEntry) => void;
  services?: AgentHistoryServices;
}

const DEFAULT_PAGE_LIMIT = 20;
/** How many message pages a jump reads while looking for the hit's message. */
const MAX_JUMP_PAGES = 25;

function createDefaultServices(): AgentHistoryServices {
  return {
    search: searchAgentHistory,
    read: readAgentHistory,
    rebuild: rebuildAgentHistorySearchIndex,
  };
}

function hitKey(hit: AgentHistorySearchHit): string {
  return normalizeDesktopHistoryHit(hit).key;
}

function HighlightedSnippet({ snippet }: { snippet: AgentHistorySnippet }) {
  return (
    <span data-testid="agent-history-snippet" className="whitespace-pre-wrap break-words">
      {agentHistorySnippetSegments(snippet).map((segment, index) =>
        segment.match ? (
          <mark key={index} className="rounded-sm bg-primary/25 px-0.5 text-foreground">
            {segment.text}
          </mark>
        ) : (
          <span key={index}>{segment.text}</span>
        ),
      )}
    </span>
  );
}

/** Placeholder with a search result row's geometry, so the real rows fade in without shifting. */
function EntrySkeleton() {
  return (
    <div className="flex flex-col gap-1.5 rounded-lg border border-border bg-background/40 p-3">
      <div className="flex h-6 items-center justify-between gap-2">
        <div className="flex items-center gap-2">
          <div className="h-4 w-12 rounded bg-muted" />
          <div className="h-3.5 w-40 rounded bg-muted" />
        </div>
        <div className="h-6 w-16 rounded-md bg-muted" />
      </div>
      <div className="flex h-4 items-center">
        <div className="h-3 w-2/3 rounded bg-muted/70" />
      </div>
    </div>
  );
}

/** Placeholder with a preview message's geometry: role header, then `lines` body lines. */
function MessageSkeleton({ lines }: { lines: number }) {
  return (
    <div className="rounded-lg border border-border/60 bg-background/50 p-2.5">
      <div className="mb-1 flex h-4 items-center justify-between">
        <div className="h-2.5 w-14 rounded bg-muted" />
        <div className="h-2.5 w-6 rounded bg-muted" />
      </div>
      {Array.from({ length: lines }, (_, line) => (
        <div key={line} className="flex h-[18px] items-center">
          <div className={cn("h-3 rounded bg-muted/70", line === lines - 1 ? "w-3/5" : "w-full")} />
        </div>
      ))}
    </div>
  );
}

const SKELETON_REVEAL = "animate-in fade-in-0 duration-200 motion-reduce:animate-none";

export function AgentHistoryDialog({
  projectName,
  cwd,
  onClose,
  onResume,
  services: injectedServices,
}: AgentHistoryDialogProps) {
  const servicesRef = useRef<AgentHistoryServices>(injectedServices ?? createDefaultServices());
  useEffect(() => {
    if (injectedServices) servicesRef.current = injectedServices;
  }, [injectedServices]);

  const searchGeneration = useRef(0);
  const readGeneration = useRef(0);
  const messagesContainerRef = useRef<HTMLDivElement | null>(null);

  const [provider, setProvider] = useState<AgentHistoryProvider | undefined>(undefined);
  const [accountId, setAccountId] = useState<string | undefined>(undefined);
  const [humanOnly, setHumanOnly] = useState(false);
  const [tags, setTags] = useState<string[]>([]);
  const [tagDraft, setTagDraft] = useState("");
  const [query, setQuery] = useState("");
  const [isSearching, setIsSearching] = useState(false);
  const [isLoadingMoreEntries, setIsLoadingMoreEntries] = useState(false);
  const [searchError, setSearchError] = useState<StructuredIpcError | null>(null);
  const [hasSearched, setHasSearched] = useState(false);

  const [hits, setHits] = useState<AgentHistorySearchHit[]>([]);
  const [nextEntryCursor, setNextEntryCursor] = useState<string | null>(null);
  const [entriesPartial, setEntriesPartial] = useState(false);
  const [entriesWarnings, setEntriesWarnings] = useState<string[]>([]);
  const [coverage, setCoverage] = useState<AgentHistoryCoverage | null>(null);
  const [knownAccounts, setKnownAccounts] = useState<string[]>([]);
  const [isRebuilding, setIsRebuilding] = useState(false);
  const [rebuildError, setRebuildError] = useState<StructuredIpcError | null>(null);

  const [selectedEntry, setSelectedEntry] = useState<AgentHistoryEntry | null>(null);
  const [selectedHitKey, setSelectedHitKey] = useState<string | null>(null);
  const [messages, setMessages] = useState<AgentHistoryMessage[]>([]);
  const [nextMessageCursor, setNextMessageCursor] = useState<string | null>(null);
  const [isLoadingMessages, setIsLoadingMessages] = useState(false);
  const [isLoadingMoreMessages, setIsLoadingMoreMessages] = useState(false);
  const [messageError, setMessageError] = useState<StructuredIpcError | null>(null);
  const [messagesPartial, setMessagesPartial] = useState(false);
  const [messagesWarnings, setMessagesWarnings] = useState<string[]>([]);
  const [jumpTarget, setJumpTarget] = useState<string | null>(null);
  const [highlightedMessageId, setHighlightedMessageId] = useState<string | null>(null);
  const [jumpMissed, setJumpMissed] = useState(false);
  const lastReadRef = useRef<{ entry: AgentHistoryEntry; hit: AgentHistorySearchHit | null } | null>(null);

  const filterKey = useMemo(
    () => JSON.stringify([provider ?? null, accountId ?? null, humanOnly, tags]),
    [accountId, humanOnly, provider, tags],
  );

  useEffect(() => {
    const handleKeyDown = (event: KeyboardEvent) => {
      if (event.key === "Escape") {
        event.preventDefault();
        onClose();
      }
    };
    window.addEventListener("keydown", handleKeyDown);
    return () => window.removeEventListener("keydown", handleKeyDown);
  }, [onClose]);

  const clearSelection = useCallback(() => {
    readGeneration.current += 1;
    lastReadRef.current = null;
    setSelectedEntry(null);
    setSelectedHitKey(null);
    setMessages([]);
    setNextMessageCursor(null);
    setMessagesWarnings([]);
    setMessageError(null);
    setIsLoadingMessages(false);
    // Abandoning an in-flight read also drops its pagination spinner: the stale handler cannot
    // clear it (its generation is gone), and a stuck flag would disable all later pagination.
    setIsLoadingMoreMessages(false);
    setJumpTarget(null);
    setHighlightedMessageId(null);
    setJumpMissed(false);
  }, []);

  useEffect(() => {
    searchGeneration.current += 1;
    setHits([]);
    setNextEntryCursor(null);
    setEntriesWarnings([]);
    setSearchError(null);
    setIsSearching(false);
    setIsLoadingMoreEntries(false);
    setHasSearched(false);
    clearSelection();
  }, [clearSelection, filterKey]);

  useEffect(() => {
    if (!jumpTarget) return;
    const container = messagesContainerRef.current;
    if (!container) return;
    const node = Array.from(container.querySelectorAll<HTMLElement>("[data-message-id]")).find(
      (element) => element.getAttribute("data-message-id") === jumpTarget,
    );
    if (!node) return;
    if (typeof node.scrollIntoView === "function") node.scrollIntoView({ block: "center", behavior: "smooth" });
    setHighlightedMessageId(jumpTarget);
    setJumpTarget(null);
  }, [jumpTarget, messages]);

  const handleSearch = useCallback(
    async (resetCursor = true) => {
      const gen = ++searchGeneration.current;
      setIsSearching(true);
      setSearchError(null);
      setHasSearched(true);
      if (resetCursor) {
        setHits([]);
        setNextEntryCursor(null);
        setEntriesWarnings([]);
        clearSelection();
      }

      try {
        const page = await servicesRef.current.search({
          provider,
          cwd,
          query: normalizeHistoryQuery(query),
          cursor: resetCursor ? null : nextEntryCursor,
          limit: DEFAULT_PAGE_LIMIT,
          humanOnly,
          tags,
          accountId,
        });

        if (searchGeneration.current !== gen) return;

        if (resetCursor) {
          setHits(page.items);
        } else {
          setHits((prev) => [...prev, ...page.items]);
        }
        setNextEntryCursor(page.nextCursor);
        setEntriesPartial(page.partial);
        setEntriesWarnings(page.warnings ?? []);
        setCoverage(page.coverage ?? null);
        setKnownAccounts((prev) => {
          const next = new Set(prev);
          for (const hit of page.items) if (hit.accountId) next.add(hit.accountId);
          return next.size === prev.length ? prev : [...next].sort();
        });
      } catch (err: unknown) {
        if (searchGeneration.current !== gen) return;
        setSearchError(toIpcError(err));
      } finally {
        if (searchGeneration.current === gen) {
          setIsSearching(false);
          setIsLoadingMoreEntries(false);
        }
      }
    },
    [accountId, clearSelection, cwd, humanOnly, nextEntryCursor, provider, query, tags],
  );

  const handleLoadMoreEntries = () => {
    if (!nextEntryCursor || isSearching || isLoadingMoreEntries) return;
    setIsLoadingMoreEntries(true);
    void handleSearch(false);
  };

  /**
   * Opens a conversation. With a hit, keeps reading pages (bounded by MAX_JUMP_PAGES) until the
   * hit's message is loaded, then scrolls to it.
   */
  const openConversation = async (entry: AgentHistoryEntry, hit: AgentHistorySearchHit | null) => {
    const gen = ++readGeneration.current;
    lastReadRef.current = { entry, hit };
    setSelectedEntry(entry);
    setSelectedHitKey(hit ? hitKey(hit) : null);
    setMessages([]);
    setNextMessageCursor(null);
    setMessagesWarnings([]);
    setMessageError(null);
    setIsLoadingMessages(true);
    setIsLoadingMoreMessages(false);
    setJumpTarget(null);
    setHighlightedMessageId(null);
    setJumpMissed(false);

    try {
      let loaded: AgentHistoryMessage[] = [];
      let cursor: string | null = null;
      for (let pages = 0; pages < MAX_JUMP_PAGES; pages += 1) {
        const page = await servicesRef.current.read({
          entryKey: entry.entryKey,
          cursor,
          limit: DEFAULT_PAGE_LIMIT,
        });
        if (readGeneration.current !== gen) return;
        loaded = [...loaded, ...page.items];
        cursor = page.nextCursor;
        setMessages(loaded);
        setNextMessageCursor(cursor);
        setMessagesPartial(page.partial);
        setMessagesWarnings(page.warnings ?? []);
        if (!hit) return;
        const target = loaded.find((message) => agentHistoryHitMatchesMessage(hit, message));
        if (target) {
          setJumpTarget(agentHistoryMessageDomId(target));
          return;
        }
        if (!cursor) break;
      }
      setJumpMissed(true);
    } catch (err: unknown) {
      if (readGeneration.current !== gen) return;
      setMessageError(toIpcError(err));
    } finally {
      if (readGeneration.current === gen) {
        setIsLoadingMessages(false);
      }
    }
  };

  const handleSelectHit = (hit: AgentHistorySearchHit) => {
    if (selectedEntry?.entryKey === hit.entryKey) {
      const loaded = messages.find((message) => agentHistoryHitMatchesMessage(hit, message));
      if (loaded) {
        setSelectedHitKey(hitKey(hit));
        setJumpTarget(agentHistoryMessageDomId(loaded));
        return;
      }
      if (isLoadingMessages && selectedHitKey === hitKey(hit)) return;
    }
    void openConversation(agentHistoryEntryOfHit(hit), hit);
  };

  const handleReloadConversation = () => {
    const last = lastReadRef.current;
    if (last) void openConversation(last.entry, last.hit);
  };

  const handleLoadMoreMessages = async () => {
    if (!selectedEntry || !nextMessageCursor || isLoadingMessages || isLoadingMoreMessages) return;
    const gen = ++readGeneration.current;
    setIsLoadingMoreMessages(true);
    try {
      const page = await servicesRef.current.read({
        entryKey: selectedEntry.entryKey,
        cursor: nextMessageCursor,
        limit: DEFAULT_PAGE_LIMIT,
      });
      if (readGeneration.current !== gen) return;
      setMessages((prev) => [...prev, ...page.items]);
      setNextMessageCursor(page.nextCursor);
      setMessagesPartial(page.partial);
      setMessagesWarnings(page.warnings ?? []);
    } catch (err: unknown) {
      if (readGeneration.current !== gen) return;
      setMessageError(toIpcError(err));
    } finally {
      if (readGeneration.current === gen) {
        setIsLoadingMoreMessages(false);
      }
    }
  };

  const handleRebuild = async () => {
    if (isRebuilding) return;
    setIsRebuilding(true);
    setRebuildError(null);
    try {
      const rebuild = servicesRef.current.rebuild ?? rebuildAgentHistorySearchIndex;
      const status = await rebuild();
      setCoverage(status.coverage);
      if (hasSearched) await handleSearch(true);
    } catch (err: unknown) {
      setRebuildError(toIpcError(err));
    } finally {
      setIsRebuilding(false);
    }
  };

  const addTag = () => {
    const tag = tagDraft.trim();
    setTagDraft("");
    if (!tag || tags.includes(tag)) return;
    setTags((prev) => [...prev, tag]);
  };

  const accountOptions = accountId && !knownAccounts.includes(accountId) ? [...knownAccounts, accountId] : knownAccounts;
  const searchSourceChanged = isAgentHistorySourceChanged(searchError);
  const messageSourceChanged = isAgentHistorySourceChanged(messageError);

  return (
    <div
      className="fixed inset-0 z-50 flex items-center justify-center bg-black/60 p-4 backdrop-blur-sm"
      onMouseDown={onClose}
    >
      <div
        role="dialog"
        aria-label="Past conversations"
        aria-modal="true"
        className="flex max-h-[85vh] w-full max-w-5xl flex-col animate-enter overflow-hidden rounded-xl border border-border bg-popover shadow-elevation-4"
        onMouseDown={(event) => event.stopPropagation()}
      >
        <header className="flex items-center justify-between border-b border-border px-5 py-3.5">
          <div className="flex items-center gap-2.5 text-sm font-semibold text-foreground">
            <History className="size-4 text-primary" />
            <span>Past Conversations</span>
            {projectName ? (
              <span className="rounded-md bg-muted px-2 py-0.5 text-xs font-normal text-muted-foreground">
                {projectName}
              </span>
            ) : null}
            {cwd ? (
              <span className="max-w-xs truncate font-mono text-[11px] text-muted-foreground" title={cwd}>
                {cwd}
              </span>
            ) : null}
          </div>
          <div className="flex items-center gap-2">
            <button
              type="button"
              onClick={onClose}
              aria-label="Close dialog"
              className="rounded-md p-1 text-muted-foreground hover:bg-accent hover:text-foreground"
            >
              <X className="size-4" />
            </button>
          </div>
        </header>

        <section className="border-b border-border/80 bg-muted/10" aria-label="Ask past conversations">
          <AttentionAskPanel className="flex min-h-0 flex-col" />
        </section>

        <div className="border-b border-border/80 bg-muted/20 px-5 py-3">
          <form
            onSubmit={(e) => {
              e.preventDefault();
              void handleSearch(true);
            }}
            className="flex flex-col gap-2 text-xs"
          >
            <div className="flex flex-wrap items-center gap-2.5">
              <div className="flex items-center gap-1.5">
                <label htmlFor="agent-history-provider" className="text-[11px] font-medium text-muted-foreground">
                  Provider:
                </label>
                <select
                  id="agent-history-provider"
                  value={provider ?? ""}
                  onChange={(e) => setProvider(e.target.value ? (e.target.value as AgentHistoryProvider) : undefined)}
                  className="h-8 rounded-md border border-input bg-background px-2.5 text-xs text-foreground outline-none focus:border-ring"
                >
                  <option value="">All providers</option>
                  {AGENT_HISTORY_PROVIDERS.map((candidate) => (
                    <option key={candidate} value={candidate}>
                      {agentHistoryProviderLabel(candidate)}
                    </option>
                  ))}
                </select>
              </div>

              <div className="flex items-center gap-1.5">
                <label htmlFor="agent-history-account" className="text-[11px] font-medium text-muted-foreground">
                  Account:
                </label>
                <select
                  id="agent-history-account"
                  value={accountId ?? ""}
                  onChange={(e) => setAccountId(e.target.value || undefined)}
                  className="h-8 rounded-md border border-input bg-background px-2.5 text-xs text-foreground outline-none focus:border-ring"
                >
                  <option value="">All accounts</option>
                  {accountOptions.map((candidate) => (
                    <option key={candidate} value={candidate}>
                      {candidate}
                    </option>
                  ))}
                </select>
              </div>

              <label className="flex items-center gap-1.5 text-[11px] font-medium text-muted-foreground">
                <input
                  type="checkbox"
                  checked={humanOnly}
                  onChange={(e) => setHumanOnly(e.target.checked)}
                  className="size-3.5 accent-primary"
                />
                <span>Human messages only</span>
              </label>
            </div>

            <div className="flex flex-wrap items-center gap-2.5">
              <div className="relative flex-1 min-w-[200px]">
                <Search className="pointer-events-none absolute left-2.5 top-1/2 size-3.5 -translate-y-1/2 text-muted-foreground" />
                <input
                  type="text"
                  value={query}
                  onChange={(e) => setQuery(e.target.value)}
                  placeholder="Search past conversations..."
                  aria-label="Search past conversations"
                  className="h-8 w-full rounded-md border border-input bg-background pl-8 pr-3 text-xs text-foreground placeholder:text-muted-foreground outline-none focus:border-ring"
                />
              </div>

              <button
                type="submit"
                disabled={isSearching}
                className="inline-flex h-8 items-center gap-1.5 rounded-md bg-primary px-3.5 text-xs font-medium text-primary-foreground hover:bg-primary/90 disabled:opacity-50"
              >
                {isSearching ? <Loader2 className="size-3.5 animate-spin" /> : <Search className="size-3.5" />}
                <span>Search</span>
              </button>
            </div>

            <div className="flex flex-wrap items-center gap-1.5" aria-label="Tag filters">
              {tags.map((tag) => (
                <span
                  key={tag}
                  data-testid="agent-history-tag-chip"
                  className="inline-flex items-center gap-1 rounded-full border border-border bg-background px-2 py-0.5 text-[11px] text-foreground"
                >
                  <span>{tag}</span>
                  <button
                    type="button"
                    aria-label={`Remove tag ${tag}`}
                    onClick={() => setTags((prev) => prev.filter((candidate) => candidate !== tag))}
                    className="rounded-full text-muted-foreground hover:text-foreground"
                  >
                    <X className="size-3" />
                  </button>
                </span>
              ))}
              <input
                type="text"
                value={tagDraft}
                onChange={(e) => setTagDraft(e.target.value)}
                onKeyDown={(e) => {
                  if (e.key === "Enter") {
                    e.preventDefault();
                    addTag();
                  }
                }}
                placeholder="Add tag filter"
                aria-label="Add tag filter"
                className="h-6 w-32 rounded-md border border-input bg-background px-2 text-[11px] text-foreground placeholder:text-muted-foreground outline-none focus:border-ring"
              />
              <button
                type="button"
                onClick={addTag}
                disabled={!tagDraft.trim()}
                className="rounded-md border border-border px-2 py-0.5 text-[11px] text-muted-foreground hover:bg-accent hover:text-foreground disabled:opacity-50"
              >
                Add tag
              </button>
            </div>
          </form>
        </div>

        <div
          role="note"
          aria-label="Search index coverage"
          className="flex flex-wrap items-center gap-2 border-b border-border/80 bg-muted/10 px-5 py-2 text-[11px] text-muted-foreground"
        >
          <ShieldCheck className="size-3.5 shrink-0 text-primary" />
          <div className="flex-1 min-w-[240px]">
            Search uses an index kept only on this computer. It holds the text of agent transcripts,
            including any shell output an agent captured; nothing is uploaded.
            {coverage ? (
              <>
                {" "}
                <span data-testid="agent-history-coverage">
                  {coverage.indexedSources} sources indexed
                  {coverage.excludedRoots.length > 0 ? `, ${coverage.excludedRoots.length} excluded` : ""}.
                </span>
                {coverage.capReached || coverage.evictedSources > 0 ? (
                  <span data-testid="agent-history-cap" className="text-status-warning">
                    {" "}
                    Size cap reached: {coverage.evictedSources} older sources were evicted and are not searchable.
                  </span>
                ) : null}
              </>
            ) : null}
            {rebuildError ? (
              <ErrorNote
                error={plainError(rebuildError, tr("Couldn't rebuild the search index.", "검색 인덱스를 다시 만들지 못했습니다."))}
                className="mt-1 text-[11px]"
              />
            ) : null}
          </div>
          <button
            type="button"
            onClick={() => void handleRebuild()}
            disabled={isRebuilding}
            className="inline-flex items-center gap-1 rounded-md border border-border px-2 py-1 text-[11px] text-foreground hover:bg-accent disabled:opacity-50"
          >
            <RefreshCw className={cn("size-3", isRebuilding && "animate-spin")} />
            <span>Rebuild index</span>
          </button>
        </div>

        <div className="selectable flex min-h-0 flex-1 overflow-hidden text-xs">
          <div className="flex w-1/2 flex-col border-r border-border overflow-y-auto p-4">
            {searchError ? (
              <div className="mb-4 rounded-lg border border-destructive/35 bg-destructive/10 p-3 text-destructive">
                <div className="flex items-start gap-2">
                  <AlertCircle className="mt-0.5 size-4 shrink-0" />
                  <div className="flex-1">
                    <div className="font-semibold">
                      {searchSourceChanged
                        ? tr("History changed during the search", "검색하는 동안 기록이 바뀌었습니다")
                        : tr("Search failed", "검색에 실패했습니다")}
                    </div>
                    <ErrorNote
                      error={
                        searchSourceChanged
                          ? {
                              text: tr(
                                "History changed while searching. Try searching again.",
                                "검색하는 동안 기록이 바뀌었습니다. 다시 검색하세요.",
                              ),
                              detail: errorDetail(searchError),
                            }
                          : plainError(
                              searchError,
                              tr("Couldn't search past conversations.", "이전 대화를 검색하지 못했습니다."),
                            )
                      }
                      className="text-[11px] leading-relaxed text-destructive/90"
                    />
                    {searchSourceChanged ? (
                      <button
                        type="button"
                        onClick={() => void handleSearch(true)}
                        className="mt-1.5 rounded-md border border-destructive/40 px-2 py-0.5 text-[11px] hover:bg-destructive/10"
                      >
                        {tr("Search again", "다시 검색")}
                      </button>
                    ) : null}
                  </div>
                </div>
              </div>
            ) : null}

            {entriesPartial ? (
              <div className="mb-3 flex items-center gap-1.5 rounded-md border border-status-warning-border bg-status-warning-container px-2.5 py-1.5 text-[11px] text-status-warning-on">
                <AlertTriangle className="size-3.5 shrink-0" />
                <span>Partial results returned</span>
              </div>
            ) : null}

            {entriesWarnings.length > 0 ? (
              <div className="mb-3 space-y-1 rounded-md border border-status-warning-border bg-status-warning-container p-2.5 text-[11px] text-status-warning-on">
                {entriesWarnings.map((warn, i) => (
                  <div key={i} className="flex items-center gap-1.5">
                    <AlertTriangle className="size-3.5 shrink-0" />
                    <span>{warn}</span>
                  </div>
                ))}
              </div>
            ) : null}

            {hasSearched && !isSearching && hits.length === 0 && !searchError ? (
              <div className="flex flex-1 flex-col items-center justify-center rounded-lg border border-dashed border-border py-12 text-center text-muted-foreground">
                <MessageSquare className="mb-2 size-8 text-muted-foreground/40" />
                <div className="text-sm font-medium text-foreground">No conversations found</div>
                <p className="mt-1 text-xs">Try adjusting your search query or filters.</p>
              </div>
            ) : !hasSearched && hits.length === 0 ? (
              <div className="flex flex-1 flex-col items-center justify-center py-12 text-center text-muted-foreground">
                <Search className="mb-2 size-8 text-muted-foreground/30" />
                <p className="text-xs">Enter a search query or press Search to browse past conversations.</p>
              </div>
            ) : null}

            {isSearching && hits.length === 0 && !searchError ? (
              <div
                role="status"
                data-testid="agent-history-search-skeleton"
                className="space-y-2 animate-pulse motion-reduce:animate-none"
              >
                <span className="sr-only">Searching conversations…</span>
                {[0, 1, 2, 3].map((row) => (
                  <EntrySkeleton key={row} />
                ))}
              </div>
            ) : null}

                        {hits.length > 0 ? (
              <div className={cn("space-y-2", SKELETON_REVEAL)}>
                {hits.map((hit) => {
                  const key = hitKey(hit);
                  const isSelected = selectedHitKey === key;
                  return (
                    <div
                      key={key}
                      data-testid="agent-history-hit"
                      onClick={() => handleSelectHit(hit)}
                      className={cn(
                        "group flex cursor-pointer flex-col gap-1.5 rounded-lg border p-3 transition-colors",
                        isSelected
                          ? "border-primary bg-primary/5 text-foreground"
                          : "border-border bg-background/40 hover:bg-accent/40",
                      )}
                    >
                      <div className="flex items-center justify-between gap-2">
                        <div className="flex items-center gap-2 min-w-0">
                          <span className="rounded bg-muted px-1.5 py-0.5 font-mono text-[10px] uppercase text-muted-foreground">
                            {agentHistoryProviderLabel(hit.provider)}
                          </span>
                          <span
                            className="truncate font-mono text-xs font-semibold text-foreground"
                            title={hit.providerSession.id}
                          >
                            {hit.providerSession.id}
                          </span>
                        </div>
                        <button
                          type="button"
                          onClick={(e) => {
                            e.stopPropagation();
                            onResume(agentHistoryEntryOfHit(hit));
                          }}
                          className="inline-flex shrink-0 items-center gap-1 rounded-md bg-primary/10 px-2 py-1 text-[11px] font-medium text-primary hover:bg-primary hover:text-primary-foreground transition-colors"
                        >
                          <Play className="size-3" />
                          <span>Resume</span>
                        </button>
                      </div>

                      {hit.snippet?.text ? (
                        <div className="text-[11px] leading-relaxed text-foreground/90">
                          <span className="mr-1.5 rounded bg-muted px-1 py-px text-[9px] uppercase tracking-wider text-muted-foreground">
                            {hit.role}
                          </span>
                          <HighlightedSnippet snippet={hit.snippet} />
                        </div>
                      ) : null}

                      <div className="flex flex-col gap-0.5 text-[11px] text-muted-foreground">
                        <div className="truncate font-mono" title={hit.cwd}>
                          {hit.cwd}
                        </div>
                        {hit.version ? <div>Version: {hit.version}</div> : null}
                      </div>
                    </div>
                  );
                })}

                {nextEntryCursor ? (
                  <div className="pt-2 text-center">
                    <button
                      type="button"
                      disabled={isLoadingMoreEntries}
                      onClick={handleLoadMoreEntries}
                      className="inline-flex items-center gap-1.5 rounded-md border border-border px-3 py-1.5 text-xs text-muted-foreground hover:bg-accent hover:text-foreground disabled:opacity-50"
                    >
                      {isLoadingMoreEntries ? <Loader2 className="size-3.5 animate-spin" /> : null}
                      <span>Load more</span>
                    </button>
                  </div>
                ) : null}
              </div>
            ) : null}
          </div>

          <div className="flex w-1/2 flex-col overflow-y-auto p-4 bg-muted/10">
            {selectedEntry ? (
              <div className="flex flex-col h-full">
                <div className="mb-3 border-b border-border/60 pb-2">
                  <div className="flex items-center justify-between">
                    <span className="font-semibold text-foreground">Conversation Preview</span>
                    <span className="font-mono text-[10px] text-muted-foreground">{selectedEntry.entryKey}</span>
                  </div>
                </div>

                {messageError ? (
                  <div className="mb-3 rounded-lg border border-destructive/35 bg-destructive/10 p-2.5 text-destructive">
                    <div className="flex items-start gap-2 text-xs">
                      <AlertCircle className="mt-0.5 size-3.5 shrink-0" />
                      <div className="flex-1">
                        <ErrorNote
                          error={
                            messageSourceChanged
                              ? {
                                  text: tr(
                                    "This conversation changed on disk while it was being read.",
                                    "읽는 동안 디스크에서 이 대화가 바뀌었습니다.",
                                  ),
                                  detail: errorDetail(messageError),
                                }
                              : plainError(
                                  messageError,
                                  tr("Couldn't load this conversation.", "이 대화를 불러오지 못했습니다."),
                                )
                          }
                          className="text-xs"
                        />
                        {messageSourceChanged ? (
                          <button
                            type="button"
                            onClick={handleReloadConversation}
                            className="mt-1.5 rounded-md border border-destructive/40 px-2 py-0.5 text-[11px] hover:bg-destructive/10"
                          >
                            {tr("Reload conversation", "대화 다시 불러오기")}
                          </button>
                        ) : null}
                      </div>
                    </div>
                  </div>
                ) : null}

                {jumpMissed ? (
                  <div className="mb-2 flex items-center gap-1.5 text-[11px] text-status-warning">
                    <AlertTriangle className="size-3.5 shrink-0" />
                    <span>The matching message was not found in the loaded pages.</span>
                  </div>
                ) : null}
                {messagesPartial ? (
                  <div className="mb-2 flex items-center gap-1.5 text-[11px] text-status-warning">
                    <AlertTriangle className="size-3.5 shrink-0" />
                    <span>Partial messages</span>
                  </div>
                ) : null}
                {messagesWarnings.length > 0 ? (
                  <div className="mb-2 space-y-1 text-[11px] text-status-warning">
                    {messagesWarnings.map((warn, i) => (
                      <div key={i} className="flex items-center gap-1.5">
                        <AlertTriangle className="size-3.5 shrink-0" />
                        <span>{warn}</span>
                      </div>
                    ))}
                  </div>
                ) : null}

                {isLoadingMessages && messages.length === 0 ? (
                  <div
                    role="status"
                    data-testid="agent-history-messages-skeleton"
                    className="flex-1 space-y-3 overflow-hidden pr-1 animate-pulse motion-reduce:animate-none"
                  >
                    <span className="sr-only">Loading messages…</span>
                    {[2, 3, 1].map((lines, index) => (
                      <MessageSkeleton key={index} lines={lines} />
                    ))}
                  </div>
                ) : messages.length === 0 && !messageError ? (
                  <div className="flex flex-1 items-center justify-center text-muted-foreground">
                    <span>No messages found in this conversation.</span>
                  </div>
                ) : (
                  <div ref={messagesContainerRef} className={cn("flex-1 space-y-3 overflow-y-auto pr-1", SKELETON_REVEAL)}>
                    {messages.map((msg, index) => {
                      const domId = agentHistoryMessageDomId(msg);
                      const highlighted = highlightedMessageId === domId;
                      return (
                        <div
                          key={msg.id ?? `${msg.ordinal}-${index}`}
                          data-message-id={domId}
                          data-highlighted={highlighted ? "true" : undefined}
                          className={cn(
                            "rounded-lg border bg-background/50 p-2.5 transition-colors",
                            highlighted ? "border-primary ring-2 ring-primary/40" : "border-border/60",
                          )}
                        >
                          <div className="mb-1 flex items-center justify-between text-[10px] text-muted-foreground">
                            <span className="font-semibold uppercase tracking-wider text-foreground/80">
                              {msg.role}
                            </span>
                            <span>#{msg.ordinal}</span>
                          </div>
                          <div className="whitespace-pre-wrap font-mono text-[11px] leading-relaxed text-foreground/90">
                            {msg.text}
                          </div>
                        </div>
                      );
                    })}

                    {nextMessageCursor ? (
                      <div className="pt-2 text-center">
                        <button
                          type="button"
                          disabled={isLoadingMoreMessages || isLoadingMessages}
                          onClick={() => void handleLoadMoreMessages()}
                          className="inline-flex items-center gap-1.5 rounded-md border border-border px-3 py-1 text-xs text-muted-foreground hover:bg-accent hover:text-foreground disabled:opacity-50"
                        >
                          {isLoadingMoreMessages ? <Loader2 className="size-3.5 animate-spin" /> : null}
                          <span>Load more</span>
                        </button>
                      </div>
                    ) : null}
                  </div>
                )}
              </div>
            ) : (
              <div className="flex flex-1 flex-col items-center justify-center text-center text-muted-foreground">
                <MessageSquare className="mb-2 size-8 text-muted-foreground/30" />
                <p className="text-xs">Select a conversation to view its messages.</p>
              </div>
            )}
          </div>
        </div>

        <footer className="flex items-center justify-end border-t border-border px-5 py-3">
          <button
            type="button"
            onClick={onClose}
            className="rounded-md border border-border bg-background px-4 py-2 text-xs font-medium text-foreground hover:bg-accent"
          >
            Close
          </button>
        </footer>
      </div>
    </div>
  );
}
