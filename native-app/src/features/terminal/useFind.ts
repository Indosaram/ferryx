import { type RefObject, useCallback, useEffect, useMemo, useRef, useState } from "react";

import type { TerminalMatch, TerminalRef, TerminalViewProps } from "../../../modules/ferryx-terminal";
import { strings } from "../../strings";
import type { TerminalSession } from "./session";
import type { SearchResult, SearchView } from "./shared";

/** After the last letter, so that a word is searched for and not each of its beginnings. */
export const SEARCH_DELAY_MS = 200;

type Found = { readonly matches: readonly TerminalMatch[]; readonly truncated: boolean };

export type Find = ReturnType<typeof useFind>;

/**
 * Finds text in the terminal: in all of the host's history where it can search, otherwise on the screen.
 * `changes` counts screens, which the second kind has to look at again.
 */
export function useFind(session: TerminalSession | null, terminal: RefObject<TerminalRef | null>, hostSearches: boolean, changes: number) {
  const [open, setOpen] = useState(false);
  const [query, setQuery] = useState("");
  const [found, setFound] = useState<Found | null>(null);
  const [index, setIndex] = useState(0);
  const [shown, setShown] = useState<SearchView | null>(null);
  const asked = useRef(0);
  const [socket, setSocket] = useState(0);
  const searching = open && query !== "";

  useEffect(() => {
    asked.current += 1;
    setFound(null);
    setShown(null);
    if (!searching || !hostSearches) return;
    const id = asked.current;
    const timer = setTimeout(() => session?.search(id, query), SEARCH_DELAY_MS);
    return () => clearTimeout(timer);
  }, [session, searching, hostSearches, query, socket]);

  useEffect(() => {
    if (!searching || hostSearches) return;
    let over = false;
    void terminal.current?.find(query).then((matches) => {
      if (over) return;
      setFound({ matches, truncated: false });
      setIndex((before) => Math.min(before, Math.max(0, matches.length - 1)));
    });
    return () => void (over = true);
  }, [terminal, searching, hostSearches, query, changes]);

  const match = found?.matches[index];
  useEffect(() => {
    if (!searching || !hostSearches || !match) return;
    setShown(null);
    session?.jump(match);
  }, [session, searching, hostSearches, match]);

  const onMessage = useCallback((message: SearchResult | SearchView) => {
    if (message.type === "searchView") return setShown(message);
    if (message.id !== asked.current) return;
    setFound(message);
    // The newest one, nearest to what was on screen.
    setIndex(Math.max(0, message.matches.length - 1));
  }, []);

  const count = found?.matches.length ?? 0;
  const gone = hostSearches && match !== undefined && shown !== null && shown.row === null;
  const marks = useMemo((): TerminalViewProps["found"] => {
    if (!searching || !found) return undefined;
    const row = hostSearches ? (shown && shown.row === match?.row ? (shown.viewportRow ?? undefined) : undefined) : match?.row;
    return { matches: [...found.matches], row, startCol: match?.startCol };
  }, [searching, found, hostSearches, shown, match]);

  const say = strings.terminal.find;
  return {
    open,
    query,
    setQuery,
    count,
    marks,
    onMessage,
    /** Another socket does not know what was asked before it. */
    onReady: useCallback(() => setSocket((before) => before + 1), []),
    status: !searching ? "" : !found ? say.searching : gone ? say.gone : count === 0 ? say.none : say.position(index + 1, count),
    scope: !hostSearches ? say.loaded : found?.truncated ? say.recent : say.everything,
    step: (by: 1 | -1) => setIndex((before) => (count === 0 ? 0 : (before + by + count) % count)),
    show: () => setOpen(true),
    close() {
      asked.current += 1;
      setOpen(false);
      setQuery("");
      setFound(null);
      if (hostSearches) session?.jump(null);
    },
  };
}
