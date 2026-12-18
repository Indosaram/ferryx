import { useEffect, useRef, useState } from "react";
import { History as HistoryIcon, MousePointer2, Search as SearchIcon } from "lucide-react";

import {
  BROWSER_SHORTCUT_EVENT,
  onBrowserShortcutRequested,
  type BrowserShortcutAction,
  type BrowserShortcutDomEvent,
  type DesignFeedbackTarget,
} from "../../lib/browserTauri";
import { normalizeBrowserAddress, useBrowserSettings } from "../../lib/browserSettings";
import type { BrowserTab } from "../../lib/types";
import { BrowserHistoryMenu } from "./BrowserHistoryMenu";
import type { OpenBrowserTabSummary } from "./BrowserOmniboxSuggestions";
import { BrowserPaneOverflow, type BrowserPaneOverflowItem } from "./BrowserPaneOverflow";
import { BrowserSearchSuggestionsPanel } from "./BrowserSearchSuggestionsPanel";
import { useBrowserElementPick, type ElementPickFailure } from "./useBrowserElementPick";
import { useRecentBrowserHistory } from "./useRecentBrowserHistory";

type EnginePanel = "history" | "search";

type BrowserEngineChromeToolsProps = {
  tab: BrowserTab;
  onNavigate: (url: string) => void;
  onFailure: (failure: ElementPickFailure) => void;
  designFeedbackTargets?: DesignFeedbackTarget[];
  openTabs?: OpenBrowserTabSummary[];
  /** Further pane actions (reader mode, translation, engine switch) appended to the overflow. */
  extraItems?: readonly BrowserPaneOverflowItem[];
  /** Whether the pane overflow is drawn. Maho's minimal chrome has none: it keeps only the
   * chords' panels, so the shortcuts still answer there. */
  showOverflow?: boolean;
  /** Whether this pane answers the tab's chords now (it owns the tab's surface): another pane
   * showing the same tab must not open a second panel or pick in a page nobody sees. */
  ownsChords?: () => boolean;
};

const ALWAYS_OWNS_CHORDS = () => true;

/**
 * The Ferryx-toolbar features a pane without that toolbar would otherwise lose: a Chromium tab's
 * engine draws its own toolbar, and Maho's minimal chrome draws none, so the history menu, element
 * pick and Ferryx's search suggestions are offered from a pane overflow menu (Chromium tabs) and
 * their shortcuts (`browser.showHistory`, `browser.pickElement`, `browser.searchSuggestions`).
 */
export function BrowserEngineChromeTools({ tab, onNavigate, onFailure, designFeedbackTargets = [], openTabs = [], extraItems = [], showOverflow = true, ownsChords = ALWAYS_OWNS_CHORDS }: BrowserEngineChromeToolsProps) {
  const [panel, setPanel] = useState<EnginePanel | null>(null);
  const { settings } = useBrowserSettings();
  const recentHistory = useRecentBrowserHistory(settings.rememberBrowsingHistory);
  const pick = useBrowserElementPick({
    browserId: tab.browserId,
    designFeedbackTargets,
    onFailure,
    focusPageOnArm: tab.engine === "chromium",
  });
  const navigate = (address: string) => onNavigate(normalizeBrowserAddress(address, settings));

  const togglePanel = (next: EnginePanel) => {
    if (next === "history") recentHistory.refresh();
    setPanel((current) => (current === next ? null : next));
  };
  const runPick = () => {
    if (pick.supported) pick.toggle();
  };

  const shortcutRef = useRef<(action: BrowserShortcutAction) => void>(() => undefined);
  const onFailureRef = useRef(onFailure);
  onFailureRef.current = onFailure;
  shortcutRef.current = (action) => {
    if (!ownsChords()) return;
    if (action === "show-history") togglePanel("history");
    else if (action === "pick-element") runPick();
    else if (action === "search-suggestions") setPanel("search");
  };
  useEffect(() => {
    const handleDomShortcut = (event: Event) => {
      const detail = (event as BrowserShortcutDomEvent).detail;
      if (detail?.browserId === tab.browserId) shortcutRef.current(detail.action);
    };
    window.addEventListener(BROWSER_SHORTCUT_EVENT, handleDomShortcut);
    let disposed = false;
    let unlisten: (() => void) | undefined;
    void onBrowserShortcutRequested((payload) => {
      if (payload.browserId === tab.browserId) shortcutRef.current(payload.action);
    }).then((cleanup) => {
      if (disposed) cleanup();
      else unlisten = cleanup;
    }).catch((error: unknown) => {
      if (!disposed) onFailureRef.current({ action: "Shortcut listener", error });
    });
    return () => {
      disposed = true;
      unlisten?.();
      window.removeEventListener(BROWSER_SHORTCUT_EVENT, handleDomShortcut);
    };
  }, [tab.browserId]);

  const items: readonly BrowserPaneOverflowItem[] = [
    { id: "history", label: "History", icon: HistoryIcon, shortcut: "browser.showHistory", pressed: panel === "history", onSelect: () => togglePanel("history") },
    { id: "pick-element", label: "Select element", icon: MousePointer2, shortcut: "browser.pickElement", disabled: !pick.supported, pressed: pick.picking, onSelect: runPick },
    { id: "search-suggestions", label: "Search with suggestions", icon: SearchIcon, shortcut: "browser.searchSuggestions", pressed: panel === "search", onSelect: () => togglePanel("search") },
    ...extraItems,
  ];

  return (
    <div data-testid="browser-engine-chrome-tools" className="border-b border-border bg-card px-2 text-xs empty:hidden">
      {showOverflow ? (
        <div className="flex justify-end py-0.5">
          <BrowserPaneOverflow items={items} />
        </div>
      ) : null}
      {panel === "history" ? (
        <div className="flex justify-end pb-1.5">
          <BrowserHistoryMenu
            browserId={tab.browserId}
            entries={recentHistory.entries}
            onNavigate={navigate}
            onClose={() => setPanel(null)}
            onError={(action, error) => onFailure({ action, error })}
          />
        </div>
      ) : null}
      {panel === "search" ? (
        <BrowserSearchSuggestionsPanel
          browserId={tab.browserId}
          recentHistory={recentHistory.entries}
          openTabs={openTabs}
          onNavigate={onNavigate}
          onClose={() => setPanel(null)}
        />
      ) : null}
      {pick.popover}
    </div>
  );
}
