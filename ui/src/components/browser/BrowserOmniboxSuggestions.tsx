import { useEffect, useMemo, useRef, useState } from "react";
import { AppWindow, Bookmark as BookmarkIcon, History as HistoryIcon, Search as SearchIcon } from "lucide-react";

import {
  fetchSearchSuggestions,
  listHostHistory,
  rankOmniboxSuggestions,
  useBookmarks,
  type HostHistoryEntry,
  type OmniboxSuggestion,
} from "../../lib/browserLibrary";
import { searchUrlFor, useBrowserSettings, type BrowserSearchEngine } from "../../lib/browserSettings";

export type OpenBrowserTabSummary = { browserId: string; url: string; title: string | null };

type OmniboxSources = {
  query: string;
  browserId: string;
  recentHistory: HostHistoryEntry[];
  openTabs: OpenBrowserTabSummary[];
};

/**
 * Ranked address-bar suggestions for `query`: recent history before typing; host history
 * matches, bookmarks, open tabs and (opt-in) search-engine suggestions once typed. The latest
 * query wins; a failed or offline suggest call leaves local suggestions only.
 */
export function useOmniboxSuggestions({ query, browserId, recentHistory, openTabs }: OmniboxSources): OmniboxSuggestion[] {
  const { settings } = useBrowserSettings();
  const { tree: bookmarkTree } = useBookmarks();
  const [historyMatches, setHistoryMatches] = useState<HostHistoryEntry[]>([]);
  const [searchSuggestions, setSearchSuggestions] = useState<string[]>([]);

  useEffect(() => {
    const typed = query.trim();
    if (!typed) {
      setHistoryMatches([]);
      setSearchSuggestions([]);
      return;
    }
    let stale = false;
    if (settings.rememberBrowsingHistory) {
      void Promise.resolve()
        .then(() => listHostHistory(typed, undefined, 50))
        .then((entries) => { if (!stale) setHistoryMatches(entries ?? []); })
        .catch(() => { if (!stale) setHistoryMatches([]); });
    }
    if (settings.searchSuggestions) {
      void Promise.resolve()
        .then(() => fetchSearchSuggestions(settings.searchEngine, typed))
        .then((items) => { if (!stale) setSearchSuggestions(items ?? []); })
        .catch(() => { if (!stale) setSearchSuggestions([]); });
    }
    return () => {
      stale = true;
    };
  }, [query, settings.rememberBrowsingHistory, settings.searchEngine, settings.searchSuggestions]);

  return useMemo(() => {
    const typed = query.trim();
    const history = settings.rememberBrowsingHistory ? (typed ? historyMatches : recentHistory) : [];
    if (!typed && history.length === 0) return [];
    return rankOmniboxSuggestions(query, {
      history,
      bookmarks: bookmarkTree.bookmarks,
      tabs: openTabs,
      searchSuggestions: typed && settings.searchSuggestions ? searchSuggestions : [],
      currentBrowserId: browserId,
    }, 8);
  }, [bookmarkTree.bookmarks, browserId, historyMatches, openTabs, query, recentHistory, searchSuggestions, settings.rememberBrowsingHistory, settings.searchSuggestions]);
}

/** What accepting a suggestion does: switch to an open tab, or load an address. */
export type OmniboxTarget = { kind: "tab"; browserId: string } | { kind: "address"; address: string };

export function omniboxSuggestionTarget(suggestion: OmniboxSuggestion, searchEngine: BrowserSearchEngine): OmniboxTarget {
  if (suggestion.kind === "tab" && suggestion.browserId) return { kind: "tab", browserId: suggestion.browserId };
  if (suggestion.kind === "search" && suggestion.query) return { kind: "address", address: searchUrlFor(searchEngine, suggestion.query) };
  return { kind: "address", address: suggestion.url };
}

type BrowserOmniboxListProps = {
  id: string;
  entries: OmniboxSuggestion[];
  selectedIndex: number;
  optionId: (index: number) => string;
  onAccept: (entry: OmniboxSuggestion) => void;
};

/** The suggestion listbox under an address field; rows keep focus in the field on mousedown. */
export function BrowserOmniboxList({ id, entries, selectedIndex, optionId, onAccept }: BrowserOmniboxListProps) {
  const selectedRowRef = useRef<HTMLButtonElement | null>(null);

  useEffect(() => {
    selectedRowRef.current?.scrollIntoView?.({ block: "nearest" });
  }, [selectedIndex, entries.length]);

  return (
    <div id={id} role="listbox" aria-label="Address bar suggestions" className="max-h-48 overflow-y-auto border-t border-border/70 bg-popover px-3 py-1">
      {entries.map((entry, index) => (
        <button
          key={entry.id}
          ref={selectedIndex === index ? selectedRowRef : undefined}
          id={optionId(index)}
          type="button"
          role="option"
          aria-selected={selectedIndex === index}
          data-suggestion-kind={entry.kind}
          onMouseDown={(event) => event.preventDefault()}
          onClick={() => onAccept(entry)}
          className={`flex w-full items-center gap-3 rounded px-2 py-1.5 text-left ${selectedIndex === index ? "bg-accent" : "hover:bg-accent/60"}`}
        >
          {entry.kind === "search" ? (
            <SearchIcon className="size-3 shrink-0 text-muted-foreground" aria-hidden="true" />
          ) : entry.kind === "tab" ? (
            <AppWindow className="size-3 shrink-0 text-muted-foreground" aria-hidden="true" />
          ) : entry.bookmarked ? (
            <BookmarkIcon className="size-3 shrink-0 text-status-warning" aria-hidden="true" />
          ) : (
            <HistoryIcon className="size-3 shrink-0 text-muted-foreground" aria-hidden="true" />
          )}
          <span className="min-w-0 flex-1 truncate text-xs">{entry.title || entry.url}</span>
          <span className="max-w-[45%] truncate font-mono text-[10px] text-muted-foreground">
            {entry.kind === "tab" ? `Switch to tab · ${entry.url}` : entry.url}
          </span>
        </button>
      ))}
    </div>
  );
}
