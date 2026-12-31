import { CaseSensitive, ChevronDown, ChevronUp, Regex, Search, X } from "lucide-react";
import React, { useCallback, useEffect, useRef, useState } from "react";
import { invoke, isTauri } from "@tauri-apps/api/core";

import { cn } from "../lib/cn";
import { loadPairedHistory, onNativeTerminalHistoryRebuilt, scrollNativeTerminal, toIpcError } from "../lib/tauri";
import { TERMINAL_SEARCH_DOCK_HEIGHT } from "../lib/terminalSearchLayout";
import { IconButton } from "./ui/IconButton";

export type NativeTerminalSearchMatch = {
  row: number;
  startCol: number;
  endCol: number;
};

export type NativeTerminalSearchResult = {
  matches: NativeTerminalSearchMatch[];
  totalMatches: number;
};

export type TerminalSearchOverlayProps = {
  /** Search occupies its own 48px strip outside native surface bounds. */
  docked?: boolean;
  sessionId?: string;
  onClose: () => void;
  onFocusTerminal?: () => void;
};

function parseSearchResponse(raw: unknown): NativeTerminalSearchMatch[] {
  if (!raw) return [];
  if (Array.isArray(raw)) {
    return raw.map((item) => {
      if (Array.isArray(item)) {
        return {
          row: Number(item[0] ?? 0),
          startCol: Number(item[1] ?? 0),
          endCol: Number(item[2] ?? 0),
        };
      }
      if (item && typeof item === "object") {
        const obj = item as Record<string, unknown>;
        return {
          row: Number(obj.row ?? 0),
          startCol: Number(obj.startCol ?? obj.start_col ?? 0),
          endCol: Number(obj.endCol ?? obj.end_col ?? 0),
        };
      }
      return { row: 0, startCol: 0, endCol: 0 };
    });
  }
  if (typeof raw === "object") {
    const obj = raw as Record<string, unknown>;
    if (Array.isArray(obj.matches)) {
      return parseSearchResponse(obj.matches);
    }
  }
  return [];
}

const toggleClass = (pressed: boolean) =>
  cn("size-5 rounded p-0", pressed ? "bg-accent text-foreground" : "text-muted-foreground hover:text-foreground");

export function TerminalSearchOverlay({
  docked = false,
  sessionId,
  onClose,
  onFocusTerminal,
}: TerminalSearchOverlayProps) {
  const [query, setQuery] = useState("");
  const [caseSensitive, setCaseSensitive] = useState(false);
  const [regex, setRegex] = useState(false);
  const [invalidRegex, setInvalidRegex] = useState(false);
  const [resultIndex, setResultIndex] = useState<number | null>(null);
  const [resultCount, setResultCount] = useState<number | null>(null);
  const [nativeMatches, setNativeMatches] = useState<NativeTerminalSearchMatch[]>([]);
  const inputRef = useRef<HTMLInputElement>(null);
  // Monotonic id of the most recent search request. Any in-flight promise whose
  // captured id no longer matches is stale (superseded by a newer request, a
  // cleared query, a session change, or unmount) and must not touch state.
  const requestSeq = useRef(0);
  const queryRef = useRef(query);
  queryRef.current = query;
  // The search whose matches are on display, so a refresh can keep its selection.
  const shownRef = useRef<{ query: string; count: number } | null>(null);

  useEffect(() => {
    inputRef.current?.focus();
    inputRef.current?.select();
  }, []);

  // Search covers only rows this pane holds, so ask a paired host for the ones it held back.
  useEffect(() => {
    if (!sessionId || !isTauri()) return;
    loadPairedHistory(sessionId).catch((error: unknown) => {
      console.warn("Older terminal history could not be requested", error);
    });
  }, [sessionId]);

  // `refresh` reruns the query after rows were added at the top: the selected match keeps its
  // distance from the last one and the terminal does not scroll.
  const performNativeSearch = useCallback((searchQuery: string, refresh = false) => {
    const seq = ++requestSeq.current;
    setInvalidRegex(false);
    if (!sessionId || !isTauri() || !searchQuery) {
      setResultIndex(null);
      setResultCount(searchQuery ? 0 : null);
      setNativeMatches([]);
      return;
    }

    void invoke<NativeTerminalSearchResult | Array<[number, number, number]>>("cmd_native_terminal_search", {
      sessionId,
      query: searchQuery,
      caseSensitive,
      regex,
    })
      .then((response) => {
        if (seq !== requestSeq.current) return;
        const matches = parseSearchResponse(response);
        const shown = shownRef.current;
        shownRef.current = { query: searchQuery, count: matches.length };
        if (matches.length > 0) {
          setNativeMatches(matches);
          setResultCount(matches.length);
          if (refresh && shown?.query === searchQuery && shown.count > 0) {
            const added = matches.length - shown.count;
            setResultIndex((prev) => Math.max(0, (prev ?? 0) + added));
            return;
          }
          setResultIndex(0);
          const first = matches[0];
          if (first) {
            void scrollNativeTerminal(sessionId, { type: "row", offset: first.row }).catch(() => {});
          }
        } else {
          setNativeMatches([]);
          setResultCount(0);
          setResultIndex(null);
        }
      })
      .catch((error: unknown) => {
        if (seq !== requestSeq.current) return;
        setInvalidRegex(regex && toIpcError(error).code === "INVALID_ARGUMENT");
        shownRef.current = null;
        setNativeMatches([]);
        setResultCount(0);
        setResultIndex(null);
      });
  }, [caseSensitive, regex, sessionId]);

  // On session or toggle change (and initial mount) drop any counts/matches tied to
  // the previous search, invalidate its in-flight request, and re-run the current
  // query so the counter never shows stale results.
  useEffect(() => {
    requestSeq.current += 1;
    shownRef.current = null;
    setResultIndex(null);
    setResultCount(null);
    setNativeMatches([]);
    const currentQuery = queryRef.current;
    if (currentQuery) {
      performNativeSearch(currentQuery);
    }
  }, [sessionId, performNativeSearch]);

  // Matches are rows counted from the top, which older history arriving later pushes down.
  useEffect(() => {
    if (!sessionId || !isTauri()) return;
    let disposed = false;
    let unlisten: (() => void) | undefined;
    onNativeTerminalHistoryRebuilt((payload) => {
      if (disposed || payload.sessionId !== sessionId || !queryRef.current) return;
      performNativeSearch(queryRef.current, true);
    }).then((stop) => {
      if (disposed) stop();
      else unlisten = stop;
    }).catch((error: unknown) => {
      console.warn("Terminal history updates could not be watched", error);
    });
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, [sessionId, performNativeSearch]);

  // Invalidate any pending search on unmount so a late resolution cannot set
  // state on an unmounted component.
  useEffect(() => () => {
    requestSeq.current += 1;
  }, []);

  const handleFindNext = useCallback(() => {
    if (!query) return;
    if (sessionId) {
      if (nativeMatches.length > 0) {
        setResultIndex((prev) => {
          const current = prev ?? 0;
          const next = (current + 1) % nativeMatches.length;
          const target = nativeMatches[next];
          if (target) {
            void scrollNativeTerminal(sessionId, { type: "row", offset: target.row }).catch(() => {});
          }
          return next;
        });
      } else {
        performNativeSearch(query);
      }
    }
  }, [nativeMatches, performNativeSearch, query, sessionId]);

  const handleFindPrevious = useCallback(() => {
    if (!query) return;
    if (sessionId) {
      if (nativeMatches.length > 0) {
        setResultIndex((prev) => {
          const current = prev ?? 0;
          const prevIndex = (current - 1 + nativeMatches.length) % nativeMatches.length;
          const target = nativeMatches[prevIndex];
          if (target) {
            void scrollNativeTerminal(sessionId, { type: "row", offset: target.row }).catch(() => {});
          }
          return prevIndex;
        });
      } else {
        performNativeSearch(query);
      }
    }
  }, [nativeMatches, performNativeSearch, query, sessionId]);

  const handleQueryChange = (newQuery: string) => {
    setQuery(newQuery);
    if (!newQuery) {
      // Clearing the query supersedes any in-flight search so its late result
      // cannot repopulate counts/matches.
      requestSeq.current += 1;
      shownRef.current = null;
      setInvalidRegex(false);
      setResultIndex(null);
      setResultCount(null);
      setNativeMatches([]);
    } else if (sessionId) {
      performNativeSearch(newQuery);
    }
  };

  const handleClose = useCallback(() => {
    onClose();
    onFocusTerminal?.();
  }, [onClose, onFocusTerminal]);

  const handleKeyDown = (e: React.KeyboardEvent<HTMLInputElement>) => {
    if (e.key === "Enter") {
      e.preventDefault();
      e.stopPropagation();
      if (e.shiftKey) {
        handleFindPrevious();
      } else {
        handleFindNext();
      }
    } else if (e.key === "Escape") {
      e.preventDefault();
      e.stopPropagation();
      handleClose();
    }
  };

  return (
    <div
      role="search"
      aria-label="Terminal search"
      data-native-terminal-keep-visible={docked ? "true" : undefined}
      data-native-terminal-search-layout={docked ? "docked" : "floating"}
      style={docked ? { height: TERMINAL_SEARCH_DOCK_HEIGHT } : undefined}
      className={`no-drag absolute z-40 flex items-center gap-1 border border-border bg-card/95 p-1 text-foreground shadow-lg backdrop-blur-sm ${docked
        ? "inset-x-0 top-0 justify-end border-x-0 border-t-0 px-4"
        : "top-2 right-4 rounded"}`}
      onKeyDown={(e) => {
        if (e.key === "Escape") {
          e.stopPropagation();
          handleClose();
        }
      }}
    >
      <div className="relative flex min-w-0 items-center">
        <Search className="pointer-events-none absolute left-2 size-3 text-muted-foreground" />
        <input
          ref={inputRef}
          type="text"
          aria-label="Find in terminal"
          data-testid="terminal-search-input"
          placeholder="Find..."
          value={query}
          onChange={(e) => handleQueryChange(e.target.value)}
          onKeyDown={handleKeyDown}
          className="h-6 w-44 min-w-0 rounded border border-border bg-background pl-6 pr-2 text-xs text-foreground placeholder:text-muted-foreground/60 focus:border-primary focus:outline-none"
        />
      </div>
      <IconButton
        label="Match case"
        aria-pressed={caseSensitive}
        size="sm"
        className={toggleClass(caseSensitive)}
        onClick={() => {
          setCaseSensitive((on) => !on);
          inputRef.current?.focus();
        }}
      >
        <CaseSensitive className="size-3" />
      </IconButton>
      <IconButton
        label="Use regular expression"
        aria-pressed={regex}
        size="sm"
        className={toggleClass(regex)}
        onClick={() => {
          setRegex((on) => !on);
          inputRef.current?.focus();
        }}
      >
        <Regex className="size-3" />
      </IconButton>
      {resultCount !== null && query.length > 0 ? (
        <span
          className={cn(
            "whitespace-nowrap px-1 font-mono text-[10px]",
            invalidRegex ? "text-destructive" : "text-muted-foreground",
          )}
        >
          {invalidRegex
            ? "Invalid regex"
            : resultCount === 0
              ? "0/0"
              : `${(resultIndex ?? 0) + 1}/${resultCount}`}
        </span>
      ) : null}
      <IconButton
        label="Previous match"
        aria-label="Previous match"
        size="sm"
        className="size-5 rounded p-0 text-muted-foreground hover:text-foreground"
        onClick={handleFindPrevious}
      >
        <ChevronUp className="size-3" />
      </IconButton>
      <IconButton
        label="Next match"
        aria-label="Next match"
        size="sm"
        className="size-5 rounded p-0 text-muted-foreground hover:text-foreground"
        onClick={handleFindNext}
      >
        <ChevronDown className="size-3" />
      </IconButton>
      <IconButton
        label="Close search"
        aria-label="Close search"
        size="sm"
        className="size-5 rounded p-0 text-muted-foreground hover:text-foreground"
        onClick={handleClose}
      >
        <X className="size-3" />
      </IconButton>
    </div>
  );
}
