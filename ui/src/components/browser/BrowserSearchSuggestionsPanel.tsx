import { useEffect, useId, useRef, useState } from "react";
import { Search as SearchIcon } from "lucide-react";

import { focusAppWebview } from "../../lib/browserTauri";
import type { HostHistoryEntry, OmniboxSuggestion } from "../../lib/browserLibrary";
import { requestSwitchToBrowserTab } from "../../lib/browserLibrarySync";
import { normalizeBrowserAddress, useBrowserSettings } from "../../lib/browserSettings";
import { BrowserOmniboxList, omniboxSuggestionTarget, useOmniboxSuggestions, type OpenBrowserTabSummary } from "./BrowserOmniboxSuggestions";

type BrowserSearchSuggestionsPanelProps = {
  browserId: string;
  recentHistory: HostHistoryEntry[];
  openTabs: OpenBrowserTabSummary[];
  onNavigate: (url: string) => void;
  onClose: () => void;
};

/**
 * Ferryx's address field with its suggestions (history, bookmarks, open tabs, search engine)
 * for a Chromium tab, whose engine address bar does not know Ferryx's stores.
 */
export function BrowserSearchSuggestionsPanel({ browserId, recentHistory, openTabs, onNavigate, onClose }: BrowserSearchSuggestionsPanelProps) {
  const inputRef = useRef<HTMLInputElement>(null);
  const listId = `${useId()}-suggestions`;
  const [query, setQuery] = useState("");
  const [selectedIndex, setSelectedIndex] = useState(-1);
  const { settings } = useBrowserSettings();
  const entries = useOmniboxSuggestions({ query, browserId, recentHistory, openTabs });
  const optionId = (index: number) => `${listId}-option-${index}`;

  // The engine's page holds OS keyboard focus, so the app webview takes it back before the
  // field is focused, and the field is focused again once the native focus moved.
  useEffect(() => {
    inputRef.current?.focus();
    void focusAppWebview()
      .catch(() => undefined)
      .then(() => inputRef.current?.focus());
  }, []);

  const accept = (address: string) => {
    onClose();
    onNavigate(normalizeBrowserAddress(address, settings));
  };
  const submit = () => {
    const chosen = entries[selectedIndex];
    if (chosen) choose(chosen);
    else if (query.trim()) accept(query);
  };
  function choose(entry: OmniboxSuggestion) {
    const target = omniboxSuggestionTarget(entry, settings.searchEngine);
    if (target.kind === "address") {
      accept(target.address);
      return;
    }
    onClose();
    requestSwitchToBrowserTab(target.browserId);
  }

  return (
    <div data-testid="browser-search-suggestions-panel" className="pb-1.5">
      <form
        onSubmit={(event) => {
          event.preventDefault();
          submit();
        }}
        className="flex items-center gap-1.5"
      >
        <SearchIcon className="size-3.5 shrink-0 text-muted-foreground" aria-hidden="true" />
        <input
          ref={inputRef}
          type="text"
          value={query}
          placeholder="Search or enter URL"
          aria-label="Search with suggestions"
          role="combobox"
          aria-autocomplete="list"
          aria-expanded={entries.length > 0}
          aria-controls={entries.length > 0 ? listId : undefined}
          aria-activedescendant={selectedIndex >= 0 && selectedIndex < entries.length ? optionId(selectedIndex) : undefined}
          onChange={(event) => {
            setQuery(event.target.value);
            setSelectedIndex(-1);
          }}
          onKeyDown={(event) => {
            if (event.key === "Escape") {
              event.preventDefault();
              onClose();
            } else if (event.key === "ArrowDown" && entries.length > 0) {
              event.preventDefault();
              setSelectedIndex((current) => Math.min(current + 1, entries.length - 1));
            } else if (event.key === "ArrowUp" && entries.length > 0) {
              event.preventDefault();
              setSelectedIndex((current) => (current <= 0 ? entries.length - 1 : current - 1));
            }
          }}
          className="h-7 w-full min-w-0 rounded border border-border bg-background px-2.5 font-mono text-xs text-foreground focus:border-primary focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
        />
      </form>
      {entries.length > 0 ? (
        <BrowserOmniboxList
          id={listId}
          entries={entries}
          selectedIndex={selectedIndex}
          optionId={optionId}
          onAccept={choose}
        />
      ) : null}
    </div>
  );
}
