import { useEffect, useRef } from "react";
import { Download as DownloadIcon, History as HistoryIcon, Library as LibraryIcon } from "lucide-react";

import { clearAllBrowserHistory, openBrowserLibrary, type HostHistoryEntry } from "../../lib/browserLibrary";
import { useBrowserSettings } from "../../lib/browserSettings";
import { focusAppWebview } from "../../lib/browserTauri";
import { openBrowserLibraryView } from "../BrowserLibraryPanel";

type BrowserHistoryMenuProps = {
  browserId: string;
  entries: readonly HostHistoryEntry[];
  onNavigate: (url: string) => void;
  onClose: () => void;
  onError: (action: string, error: unknown) => void;
};

/**
 * The recent-history menu the Ferryx toolbar opens; a Chromium tab opens it from the pane. It
 * floats over the page below the toolbar (positioned against the nearest positioned ancestor)
 * instead of pushing the page down. A page view is a native surface drawn above the app, so the
 * popover is an anchored occluder: the page view yields while the two boxes meet, as under any
 * other popover. Escape closes it; it takes the keyboard back from the page view on open, which
 * otherwise keeps every key (Escape included) when the menu was opened by a chord on the page.
 */
export function BrowserHistoryMenu({ browserId, entries, onNavigate, onClose, onError }: BrowserHistoryMenuProps) {
  const { settings, updateSettings } = useBrowserSettings();
  const popoverRef = useRef<HTMLDivElement>(null);
  const onCloseRef = useRef(onClose);
  onCloseRef.current = onClose;
  useEffect(() => {
    popoverRef.current?.focus();
    void focusAppWebview()
      .catch(() => undefined)
      .then(() => popoverRef.current?.focus());
    const closeOnEscape = (event: KeyboardEvent) => {
      if (event.key !== "Escape" || event.defaultPrevented) return;
      event.preventDefault();
      onCloseRef.current();
    };
    document.addEventListener("keydown", closeOnEscape);
    return () => document.removeEventListener("keydown", closeOnEscape);
  }, []);
  const setRememberHistory = (remember: boolean) => {
    if (!remember) void clearAllBrowserHistory().catch((error: unknown) => onError("Clear history", error));
    updateSettings({ rememberBrowsingHistory: remember });
  };
  return (
    <div
      ref={popoverRef}
      role="dialog"
      aria-label="Browsing history"
      tabIndex={-1}
      data-testid="browser-history-popover"
      data-native-terminal-occlusion="rect"
      className="absolute right-3 top-full z-30 mt-1 w-80 max-w-[calc(100%-1.5rem)] outline-none"
    >
    <div role="menu" aria-label="Recent browsing history" className="w-full overflow-hidden rounded-md border border-border bg-popover shadow-lg">
      <div className="border-b border-border px-3 py-2 text-[10px] font-semibold uppercase tracking-wide text-muted-foreground">Recent History</div>
      <div className="max-h-64 overflow-y-auto py-1">
        {entries.length === 0 ? (
          <div className="px-3 py-4 text-center text-[11px] text-muted-foreground">No browsing history yet.</div>
        ) : entries.slice(0, 20).map((entry) => (
          <button key={entry.url} type="button" role="menuitem" onClick={() => { onClose(); onNavigate(entry.url); }} className="block w-full px-3 py-2 text-left hover:bg-accent">
            <div className="truncate text-xs font-medium text-foreground">{entry.title || entry.url}</div>
            <div className="mt-0.5 truncate font-mono text-[10px] text-muted-foreground">{entry.url}</div>
          </button>
        ))}
      </div>
      <div className="flex border-t border-border">
        <button type="button" role="menuitem" onClick={() => { onClose(); openBrowserLibrary({ browserId, view: "history" }); }} className="flex flex-1 items-center gap-1.5 px-3 py-2 text-left text-[11px] hover:bg-accent">
          <HistoryIcon className="size-3" aria-hidden="true" /> Show all history
        </button>
        <button type="button" role="menuitem" onClick={() => { onClose(); openBrowserLibrary({ browserId, view: "bookmarks" }); }} className="flex flex-1 items-center gap-1.5 px-3 py-2 text-left text-[11px] hover:bg-accent">
          <LibraryIcon className="size-3" aria-hidden="true" /> Bookmarks manager
        </button>
        <button type="button" role="menuitem" onClick={() => { onClose(); openBrowserLibraryView({ browserId, view: "downloads" }); }} className="flex flex-1 items-center gap-1.5 px-3 py-2 text-left text-[11px] hover:bg-accent">
          <DownloadIcon className="size-3" aria-hidden="true" /> Downloads
        </button>
      </div>
      <label className="flex items-center justify-between gap-3 border-t border-border px-3 py-2 text-[11px] text-muted-foreground">
        <span>Remember browsing history</span>
        <input type="checkbox" aria-label="Remember browsing history" checked={settings.rememberBrowsingHistory} onChange={(event) => setRememberHistory(event.target.checked)} className="size-3.5 accent-foreground" />
      </label>
    </div>
    </div>
  );
}
