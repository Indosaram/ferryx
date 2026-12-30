// Maho Command Bar (`Cmd+L` / `Cmd+T` / address click).
//
// One centered palette that searches and ranks every place a page can come from:
// the open tabs of the global `browserStore` (highest boost - they are already
// live, so switching costs nothing), the Favorites grid (a favorite is a store tab
// in the `favorite` section, so it carries the same boost plus a bonus), host
// bookmarks, the host's browsing history, and finally a synthesized address / web-search
// row driven by `normalizeBrowserAddress` + `searchUrlFor`.
//
// NATIVE OCCLUSION. `lib/nativeTerminalVisibility.tsx` has no imperative
// push/pop API: a surface occludes native terminal/browser views by *being* an
// input-owning overlay in the DOM (`[role="dialog"]`, `[role="alertdialog"]` or
// `[role="search"]`, not `aria-hidden`, not opted out). `getOverlayState()` walks
// that selector, so rendering this palette as `role="dialog"` while `open` is what
// hides the native page underneath on macOS, and returning `null` when it closes
// (or on unmount) removes the surface again - the observed mutation is what
// releases occlusion, immediately, with no state to leak.
//
// Geometry maps to maho_command_overlay_view.cc and maho_command_result_row_view.cc.

import { Bookmark as BookmarkIcon, ChevronRight, Globe, History, Search, Sparkles, Terminal } from "lucide-react";
import {
  useCallback,
  useEffect,
  useId,
  useMemo,
  useRef,
  useState,
  type KeyboardEvent as ReactKeyboardEvent,
} from "react";

import "./surfaces/overlays.css";

import {
  fuzzyMatchPrepared,
  matchesStrongUrlParts,
  normalizeFuzzyText,
  normalizeNfcFast,
  prepareFuzzyQuery,
  prepareStrongUrlQuery,
  splitUrlParts,
  type PreparedFuzzyQuery,
  type PreparedStrongUrlQuery,
  type SplitUrlParts,
} from "../../../lib/browserHistory";
import { activeMentionQuery, applyMention, filterMentionCandidates, resolveMentions } from "../../../lib/browserAgentAttach";
import { focusAppWebview, focusBrowser } from "../../../lib/browserTauri";
import {
  listHostHistory,
  normalizeSuggestionUrl,
  useBookmarks,
  type Bookmark,
  type HostHistoryEntry,
} from "../../../lib/browserLibrary";
import {
  normalizeBrowserAddress,
  PRIVATE_BROWSER_PROFILE,
  searchUrlFor,
  useBrowserSettings,
  type BrowserSearchEngine,
  type BrowserSettingsState,
} from "../../../lib/browserSettings";
import {
  browserStore,
  type BrowserStore,
  DEFAULT_SPACE_COLOR,
  DEFAULT_SPACE_NAME,
  useBrowserStore,
  type BrowserSpace,
  type BrowserStoreTab,
} from "../../../state/browserStore";

/** Where a chosen result lands. `mini` is the transient Mini Pane slot. */
export type MahoCommandBarTarget = "current" | "new-tab" | "mini";

/** `navigate` is the `Cmd+L` face; `new-tab` is the `Cmd+T` face; `ask` attaches the page agent. */
export type MahoCommandBarMode = "navigate" | "new-tab" | "all-tabs" | "commands" | "ask";

/**
 * `movesFocus`: the command puts the keyboard somewhere itself (closing the tab, opening a panel
 * that focuses its field), so the bar's close hands no focus back over it.
 */
export type MahoBrowserCommand = { id: string; title: string; run: () => void; disabled?: boolean; movesFocus?: boolean };
export type MahoSiteSearch = { keyword: string; name: string; urlTemplate: string };

// MahoCommandModel::ExpandSiteSearchTemplate accepts all three template tokens.
export const MAHO_SITE_SEARCHES: readonly MahoSiteSearch[] = [
  { keyword: "google.com", name: "Google", urlTemplate: "https://www.google.com/search?q={query}" },
  { keyword: "duckduckgo.com", name: "DuckDuckGo", urlTemplate: "https://duckduckgo.com/?q={query}" },
  { keyword: "bing.com", name: "Bing", urlTemplate: "https://www.bing.com/search?q={query}" },
  { keyword: "search.brave.com", name: "Brave", urlTemplate: "https://search.brave.com/search?q={query}" },
  { keyword: "youtube.com", name: "YouTube", urlTemplate: "https://www.youtube.com/results?search_query={query}" },
  { keyword: "github.com", name: "GitHub", urlTemplate: "https://github.com/search?q={query}" },
  { keyword: "wikipedia.org", name: "Wikipedia", urlTemplate: "https://en.wikipedia.org/w/index.php?search={query}" },
];

export function expandMahoSiteSearch(template: string, query: string): string | null {
  if (!query.trim() || !/\{query\}|\{searchTerms\}|%s/.test(template)) return null;
  const expanded = template.replace(/\{query\}|\{searchTerms\}|%s/g, encodeURIComponent(query.trim()).replace(/%20/g, "+"));
  try {
    const url = new URL(expanded);
    return url.protocol === "https:" || url.protocol === "http:" ? url.href : null;
  } catch { return null; }
}

export function matchMahoSiteSearch(query: string, engines: readonly MahoSiteSearch[]) {
  const match = /^@?(\S+)\s+(.+)$/.exec(query.trim());
  if (!match) return null;
  const keyword = match[1].toLowerCase().replace(/^www\./, "");
  const engine = engines.find((entry) => entry.keyword === keyword || entry.name.toLowerCase() === keyword);
  if (!engine) return null;
  const url = expandMahoSiteSearch(engine.urlTemplate, match[2]);
  return url ? { engine, url, query: match[2] } : null;
}

export type MahoCommandBarSource = "tab" | "bookmark" | "history" | "action";

export type MahoCommandBarResult = {
  id: string;
  source: MahoCommandBarSource;
  title: string;
  url: string;
  /** Secondary line: the compact address, or the search engine for a web search. */
  subtitle: string;
  /** Present for open tabs: choosing the row switches instead of navigating. */
  browserId?: string;
  /** Present for a private open tab: opening the row anywhere else keeps it in this profile. */
  profileId?: string;
  /** Present for open tabs: the Space badge. */
  spaceName?: string;
  spaceColor?: string;
  favorite: boolean;
  faviconUrl?: string;
  commandId?: string;
  /** The action row would run a web search rather than navigate to an address. */
  isSearch: boolean;
  /** True when the row is a strong URL/host prefix or exact/prefix command match eligible for default selection. */
  strong?: boolean;
  score: number;
  /** Tie-break only: last visit/creation time. */
  recency: number;
};

export type MahoCommandBarInput = {
  query: string;
  tabs: readonly BrowserStoreTab[];
  spaces: Readonly<Record<string, BrowserSpace>>;
  bookmarks: readonly Bookmark[];
  history: readonly HostHistoryEntry[];
  settings: BrowserSettingsState;
  mode?: MahoCommandBarMode;
  /**
   * The bar is shown over a private tab: only then does a search offer private tabs. "Show all
   * tabs" lists them from any tab, and their rows carry the private `profileId`.
   */
  privateContext?: boolean;
};

export type MahoCommandBarProps = {
  open: boolean;
  /** Prefills the field (`Cmd+L` seeds the current address). */
  initialQuery?: string;
  mode?: MahoCommandBarMode;
  commands?: readonly MahoBrowserCommand[];
  siteSearches?: readonly MahoSiteSearch[];
  store?: BrowserStore;
  onClose: () => void;
  /** An open tab was chosen: switch to it rather than navigate. */
  onSelectOpenTab: (browserId: string) => void;
  /**
   * `profileId` is set for a private tab's row, and for any non-tab row chosen over a private tab,
   * so the address never opens outside that profile.
   */
  onNavigate: (url: string, target: MahoCommandBarTarget, profileId?: string) => void;
  /**
   * Dispatches an Ask Agent prompt attached to the active browser page, with the browser ids of
   * the tabs `@`-mentioned in it.
   */
  onAskPage?: (prompt: string, mentions?: string[]) => void;
  activePageTitle?: string | null;
  activePageUrl?: string | null;
  /** The tab shown behind the bar: a close that navigates nowhere gives its page the keyboard back. */
  activeBrowserId?: string | null;
};

/** Open tabs outrank every other source inside the same tier. */
const SOURCE_WEIGHT: Readonly<Record<MahoCommandBarSource, number>> = {
  tab: 400,
  bookmark: 300,
  history: 200,
  action: 0,
};

/** Strong URL/host prefix matches sit in a higher tier than loose title/substring/subsequence hits. */
const STRONG_MATCH_BONUS = 1000;

/** A favorite is a pinned open tab: same tier, one step ahead of a plain tab. */
const FAVORITE_BONUS = 25;
const MAX_RESULTS = 5;

const ENGINE_LABELS: Readonly<Record<BrowserSearchEngine, string>> = {
  duckduckgo: "DuckDuckGo",
  google: "Google",
  bing: "Bing",
  brave: "Brave",
};

function decodeUriSafe(value: string): string {
  if (!value.includes("%")) return value;
  try {
    return decodeURI(value);
  } catch {
    return value;
  }
}

function canonicalHref(raw: string): string {
  try {
    return new URL(raw.trim()).href;
  } catch {
    return raw.trim();
  }
}

function resultFallbackIcon(row: MahoCommandBarResult) {
  if (row.id === "action:ask-agent") return <Sparkles />;
  if (row.source === "bookmark") return <BookmarkIcon />;
  if (row.source === "history") return <History />;
  if (row.source === "action") {
    if (row.commandId) return <Terminal />;
    if (row.isSearch) return <Search />;
  }
  return <Globe />;
}

/** Address as a reader thinks of it: no scheme, no `www.`, no trailing slash. */
function compactUrl(url: string): string {
  return decodeUriSafe(url)
    .replace(/^[a-z][a-z0-9+.-]*:\/\//i, "")
    .replace(/^www\./i, "")
    .replace(/\/$/, "");
}

type PreparedCommandBarCandidate = {
  url: string;
  rawTitle: string;
  title: string;
  subtitle: string;
  urlNorm: string;
  decodedUrlNorm: string | null;
  compactNorm: string;
  titleNorm: string;
  rawParts: SplitUrlParts;
  decodedParts: SplitUrlParts | null;
  normalizedUrl: string | null;
};

const preparedCommandBarCache = new WeakMap<object, PreparedCommandBarCandidate>();

function getPreparedCandidate(item: object, url: string, rawTitle: string): PreparedCommandBarCandidate {
  const cached = preparedCommandBarCache.get(item);
  if (cached && cached.url === url && cached.rawTitle === rawTitle) return cached;
  const decodedUrl = decodeUriSafe(url);
  const subtitle = decodedUrl
    .replace(/^[a-z][a-z0-9+.-]*:\/\//i, "")
    .replace(/^www\./i, "")
    .replace(/\/$/, "");
  const title = rawTitle.trim() || subtitle;
  const urlNorm = normalizeFuzzyText(url);
  const decodedUrlNorm = decodedUrl === url ? null : normalizeFuzzyText(decodedUrl);
  const compactNorm = normalizeFuzzyText(subtitle);
  const titleNorm = title ? normalizeFuzzyText(title) : "";
  const rawNfc = normalizeNfcFast(url.trim());
  const rawParts = splitUrlParts(rawNfc);
  const decodedNfc = decodedUrl === url ? rawNfc : normalizeNfcFast(decodedUrl.trim());
  const decodedParts = decodedNfc === rawNfc ? null : splitUrlParts(decodedNfc);
  const prepared: PreparedCommandBarCandidate = {
    url,
    rawTitle,
    title,
    subtitle,
    urlNorm,
    decodedUrlNorm,
    compactNorm,
    titleNorm,
    rawParts,
    decodedParts,
    normalizedUrl: null,
  };
  preparedCommandBarCache.set(item, prepared);
  return prepared;
}

function isStrongCandidateMatch(preparedStrongQuery: PreparedStrongUrlQuery, candidate: PreparedCommandBarCandidate): boolean {
  if (!preparedStrongQuery) return false;
  if (matchesStrongUrlParts(preparedStrongQuery, candidate.rawParts)) return true;
  return candidate.decodedParts !== null && matchesStrongUrlParts(preparedStrongQuery, candidate.decodedParts);
}

function getNormalizedUrl(prepared: PreparedCommandBarCandidate): string {
  if (prepared.normalizedUrl === null) {
    prepared.normalizedUrl = normalizeSuggestionUrl(prepared.url);
  }
  return prepared.normalizedUrl;
}

function candidateScorePrepared(preparedQuery: PreparedFuzzyQuery, candidate: PreparedCommandBarCandidate): number {
  let best = fuzzyMatchPrepared(preparedQuery, candidate.urlNorm);
  if (best < 100 && candidate.decodedUrlNorm !== null) {
    best = Math.max(best, fuzzyMatchPrepared(preparedQuery, candidate.decodedUrlNorm));
  }
  if (best < 100) {
    best = Math.max(best, fuzzyMatchPrepared(preparedQuery, candidate.compactNorm));
  }
  if (best < 100 && candidate.titleNorm) {
    best = Math.max(best, fuzzyMatchPrepared(preparedQuery, candidate.titleNorm));
  }
  return best;
}

/**
 * Best fuzzy score over the page title, the full URL and the compact URL - the same
 * three ways `rankOmniboxSuggestions` reads a page, so both launchers agree.
 */
function candidateScore(query: string, url: string, title: string): number {
  const preparedQuery = prepareFuzzyQuery(query);
  const decodedUrl = decodeUriSafe(url);
  return Math.max(
    fuzzyMatchPrepared(preparedQuery, normalizeFuzzyText(url)),
    decodedUrl === url ? 0 : fuzzyMatchPrepared(preparedQuery, normalizeFuzzyText(decodedUrl)),
    fuzzyMatchPrepared(preparedQuery, normalizeFuzzyText(compactUrl(url))),
    title ? fuzzyMatchPrepared(preparedQuery, normalizeFuzzyText(title)) : 0,
  );
}

function isStrongCommandTitleMatch(filter: string, title: string): boolean {
  const q = normalizeFuzzyText(filter.trim());
  if (!q) return true;
  return normalizeFuzzyText(title.trim()).startsWith(q);
}

function actionRow(query: string, settings: BrowserSettingsState): MahoCommandBarResult | null {
  if (!query) return null;
  const url = normalizeBrowserAddress(query, settings);
  if (!url || url === "about:blank") return null;
  // `normalizeBrowserAddress` returns exactly this string for anything it does not
  // recognise as an address, so an equality check is the URL-vs-search decision.
  const isSearch = url === searchUrlFor(settings.searchEngine, query);
  return {
    id: isSearch ? "action:search" : "action:navigate",
    source: "action",
    title: isSearch ? `Search for "${query}"` : `Open ${compactUrl(url)}`,
    url,
    subtitle: isSearch ? ENGINE_LABELS[settings.searchEngine] : "Address",
    favorite: false,
    isSearch,
    strong: true,
    score: SOURCE_WEIGHT.action,
    recency: 0,
  };
}

/**
 * Pure ranking. One row per page (normalized URL), best source wins the row. Strong host/URL
 * prefix matches (after stripping scheme and `www.`) outrank the literal navigate/search action
 * row; loose title/substring/subsequence matches stay listed below the action row so Enter never
 * hijacks a search or address. In `new-tab` mode, existing tabs are never promoted above the
 * action row so Enter never switches to an existing tab by default.
 */
export function buildMahoCommandBarResults(input: MahoCommandBarInput): MahoCommandBarResult[] {
  const query = input.query.trim();
  const preparedQuery = query ? prepareFuzzyQuery(query) : null;
  const preparedStrongQuery = query && input.mode !== "all-tabs" ? prepareStrongUrlQuery(query) : null;
  const allTabs = input.mode === "all-tabs";
  const newTabMode = input.mode === "new-tab";
  const action = allTabs ? null : actionRow(query, input.settings);
  const actionParts = action && !action.isSearch ? splitUrlParts(normalizeNfcFast(action.url.trim())) : null;
  const isPotentialActionDuplicate = (parts: SplitUrlParts): boolean => {
    if (!actionParts) return false;
    if (parts.auth !== actionParts.auth) return false;
    if (parts.rest === actionParts.rest) return true;
    return (actionParts.rest === "/" && parts.rest === "") || (actionParts.rest === "" && parts.rest === "/");
  };

  const byUrl = new Map<string, MahoCommandBarResult>();
  const compareRows = (left: MahoCommandBarResult, right: MahoCommandBarResult) =>
    right.score - left.score || right.recency - left.recency || left.title.localeCompare(right.title);

  let cutoffScore = -Infinity;
  let cutoffRecency = -Infinity;
  let cutoffTitle = "";
  const actionDuplicate: { entry: { key: string; row: MahoCommandBarResult } | null } = { entry: null };
  const compactTopK = () => {
    if (byUrl.size <= MAX_RESULTS) return;
    const sorted = [...byUrl.entries()].sort((a, b) => compareRows(a[1], b[1]));
    byUrl.clear();
    for (let i = 0; i < MAX_RESULTS; i += 1) {
      byUrl.set(sorted[i][0], sorted[i][1]);
    }
    const nth = sorted[MAX_RESULTS - 1][1];
    cutoffScore = nth.score;
    cutoffRecency = nth.recency;
    cutoffTitle = nth.title;
  };
  const canSkipCandidate = (score: number, recency: number, prepared: PreparedCommandBarCandidate): boolean => {
    if (allTabs || cutoffScore === -Infinity) return false;
    if (isPotentialActionDuplicate(prepared.rawParts)) return false;
    if (score > cutoffScore) return false;
    if (score < cutoffScore) return true;
    if (recency > cutoffRecency) return false;
    if (recency < cutoffRecency) return true;
    return prepared.title.localeCompare(cutoffTitle) >= 0;
  };
  const consider = (candidate: MahoCommandBarResult, prepared: PreparedCommandBarCandidate) => {
    const key = allTabs ? candidate.id : getNormalizedUrl(prepared);
    const existing = byUrl.get(key);
    if (!existing || candidate.score > existing.score) {
      byUrl.set(key, candidate);
      if (!allTabs && isPotentialActionDuplicate(prepared.rawParts)) {
        if (!actionDuplicate.entry || compareRows(candidate, actionDuplicate.entry.row) < 0) {
          actionDuplicate.entry = { key, row: candidate };
        }
      }
      if (!allTabs && byUrl.size >= MAX_RESULTS * 4) {
        compactTopK();
      }
    }
  };

  for (const tab of input.tabs) {
    // "Show all tabs" lists every tab of the window, as the Ctrl+Tab switcher it is opened from does.
    if (tab.private && !input.privateContext && !allTabs) continue;
    const prepared = getPreparedCandidate(tab, tab.url, tab.title);
    const match = preparedQuery ? candidateScorePrepared(preparedQuery, prepared) : 1;
    if (match <= 0) continue;
    const strong = preparedStrongQuery !== null && !newTabMode && isStrongCandidateMatch(preparedStrongQuery, prepared);
    const favorite = tab.section === "favorite";
    const score = SOURCE_WEIGHT.tab + match + (favorite ? FAVORITE_BONUS : 0) + (strong ? STRONG_MATCH_BONUS : 0);
    if (canSkipCandidate(score, tab.lastActiveAt, prepared)) continue;
    const space = input.spaces[tab.spaceId];
    consider({
      id: `tab:${tab.browserId}`,
      source: "tab",
      title: prepared.title,
      url: tab.url,
      subtitle: prepared.subtitle,
      browserId: tab.browserId,
      ...(tab.private ? { profileId: PRIVATE_BROWSER_PROFILE.id } : {}),
      spaceName: space?.name ?? DEFAULT_SPACE_NAME,
      spaceColor: space?.color ?? DEFAULT_SPACE_COLOR,
      favorite,
      faviconUrl: tab.faviconUrl,
      isSearch: false,
      strong,
      score,
      recency: tab.lastActiveAt,
    }, prepared);
  }

  if (preparedQuery && !allTabs) {
    if (byUrl.size >= MAX_RESULTS) compactTopK();
    for (const bookmark of input.bookmarks) {
      const prepared = getPreparedCandidate(bookmark, bookmark.url, bookmark.title);
      const match = candidateScorePrepared(preparedQuery, prepared);
      if (match <= 0) continue;
      const strong = isStrongCandidateMatch(preparedStrongQuery, prepared);
      const score = SOURCE_WEIGHT.bookmark + match + (strong ? STRONG_MATCH_BONUS : 0);
      if (canSkipCandidate(score, bookmark.createdAt, prepared)) continue;
      consider({
        id: `bookmark:${bookmark.id}`,
        source: "bookmark",
        title: prepared.title,
        url: bookmark.url,
        subtitle: prepared.subtitle,
        favorite: false,
        isSearch: false,
        strong,
        score,
        recency: bookmark.createdAt,
      }, prepared);
    }
    if (byUrl.size >= MAX_RESULTS) compactTopK();
    for (const entry of input.history) {
      const prepared = getPreparedCandidate(entry, entry.url, entry.title ?? "");
      const match = candidateScorePrepared(preparedQuery, prepared);
      if (match <= 0) continue;
      const strong = isStrongCandidateMatch(preparedStrongQuery, prepared);
      const score = SOURCE_WEIGHT.history + match + (strong ? STRONG_MATCH_BONUS : 0);
      if (canSkipCandidate(score, entry.lastVisitedAt, prepared)) continue;
      consider({
        id: `history:${entry.url}`,
        source: "history",
        title: prepared.title,
        url: entry.url,
        subtitle: prepared.subtitle,
        favorite: false,
        isSearch: false,
        strong,
        score,
        recency: entry.lastVisitedAt,
      }, prepared);
    }
  }

  if (actionDuplicate.entry && !byUrl.has(actionDuplicate.entry.key)) {
    byUrl.set(actionDuplicate.entry.key, actionDuplicate.entry.row);
  }
  const ranked = [...byUrl.values()].sort(compareRows);

  if (allTabs) return ranked;
  if (!action) return ranked.slice(0, MAX_RESULTS);
  // Only drop the literal action row when an existing candidate opens the exact same URL (preserving
  // hash, non-root trailing slash, scheme, www, query, and path case). In new-tab mode, never let an
  // existing tab replace the action row so Enter opens a new tab instead of switching.
  const actionHref = canonicalHref(action.url);
  const duplicateIndex = ranked.findIndex((row) =>
    canonicalHref(row.url) === actionHref && (!newTabMode || row.source !== "tab"));
  if (duplicateIndex >= 0) {
    const matched = ranked[duplicateIndex];
    const promoted: MahoCommandBarResult = matched.strong
      ? matched
      : { ...matched, strong: true, score: matched.score + STRONG_MATCH_BONUS };
    const updated = matched.strong
      ? ranked
      : ranked
        .map((row, index) => (index === duplicateIndex ? promoted : row))
        .sort((left, right) => right.score - left.score
          || right.recency - left.recency
          || left.title.localeCompare(right.title));
    return updated.slice(0, MAX_RESULTS);
  }
  const strongRows = ranked.filter((row) => row.strong);
  const looseRows = ranked.filter((row) => !row.strong);
  const strongSlice = strongRows.slice(0, MAX_RESULTS - 1);
  const remaining = MAX_RESULTS - 1 - strongSlice.length;
  return [...strongSlice, action, ...looseRows.slice(0, remaining)];
}

type SelectionState = {
  scope: string;
  id: string | null;
  actionHref: string | null;
};

const EMPTY_RESULTS: MahoCommandBarResult[] = [];
const EMPTY_SELECTION: SelectionState = { scope: "", id: null, actionHref: null };

function selectionFromRow(scope: string, row: MahoCommandBarResult | undefined): SelectionState {
  if (!row) return { scope, id: null, actionHref: null };
  return {
    scope,
    id: row.id,
    actionHref: row.source === "action" && row.url ? canonicalHref(row.url) : null,
  };
}

function defaultSelectedId(
  results: readonly MahoCommandBarResult[],
  mode: MahoCommandBarMode,
  commandsMode: boolean,
  askMode: boolean,
  activeSite: boolean,
  trimmed: string,
): string | null {
  if (results.length === 0) return null;
  // Nothing here competes with a typed address or search, so the best row is what Enter runs.
  if (askMode || activeSite || commandsMode) return results[0].id;
  if (mode === "all-tabs") return results[0].id;
  if (mode === "new-tab") {
    if (!trimmed) return null;
    return results.find((row) => row.source !== "tab" && row.strong)?.id
      ?? results.find((row) => row.source === "action")?.id
      ?? null;
  }
  if (!trimmed) return results[0].id;
  return results.find((row) => row.strong)?.id
    ?? results.find((row) => row.source === "action")?.id
    ?? null;
}

function isImeKeyEvent(
  event: KeyboardEvent | ReactKeyboardEvent<HTMLInputElement>,
  composingState: boolean,
): boolean {
  const native = "nativeEvent" in event ? event.nativeEvent : event;
  return (
    composingState
    || native.isComposing
    || native.keyCode === 229
    || native.key === "Process"
  );
}

export function MahoCommandBar({
  open,
  initialQuery,
  mode = "navigate",
  commands = [],
  siteSearches = MAHO_SITE_SEARCHES,
  store = browserStore,
  onClose,
  onSelectOpenTab,
  onNavigate,
  onAskPage,
  activePageTitle,
  activePageUrl,
  activeBrowserId,
}: MahoCommandBarProps) {
  const [query, setQuery] = useState(initialQuery ?? "");
  const [selection, setSelection] = useState<SelectionState>(EMPTY_SELECTION);
  const [history, setHistory] = useState<HostHistoryEntry[]>([]);
  const inputRef = useRef<HTMLInputElement>(null);
  const isComposingRef = useRef(false);
  const openerRef = useRef<HTMLElement | null>(null);
  const activeBrowserIdRef = useRef(activeBrowserId ?? null);
  activeBrowserIdRef.current = activeBrowserId ?? null;
  // Set when the bar closes because a row navigated, switched tabs or asked the agent, so no
  // focus goes back. A command row (Reload, Copy URL) moves no focus and is closed like Esc.
  const navigatedRef = useRef(false);
  // Set when the bar closes for a command that moves focus itself: the close hands nothing back.
  const commandMovesFocusRef = useRef(false);
  // Set while the bar unmounts (Browser mode left): the page is being hidden then, so it gets
  // no keyboard. Declared before the open effect so its cleanup runs first.
  const unmountingRef = useRef(false);
  useEffect(() => () => { unmountingRef.current = true; }, []);
  const listboxId = useId();
  const { settings } = useBrowserSettings();
  const { tree } = useBookmarks();
  const tabs = useBrowserStore((state) => state.tabs, store);
  const spaces = useBrowserStore((state) => state.spaces, store);
  const [siteSearch, setSiteSearch] = useState<MahoSiteSearch | null>(null);
  const [askSubmode, setAskSubmode] = useState(false);
  const [pickerOpen, setPickerOpen] = useState(false);
  const [askMentions, setAskMentions] = useState<BrowserStoreTab[]>([]);
  const askMode = Boolean(onAskPage) && (mode === "ask" || askSubmode || query.startsWith("?"));
  const commandsMode = !askMode && (mode === "commands" || query.startsWith(">"));
  const matchedSite = askMode || siteSearch || mode === "all-tabs" ? null : matchMahoSiteSearch(query, siteSearches);
  const siteUrl = siteSearch ? expandMahoSiteSearch(siteSearch.urlTemplate, query) : matchedSite?.url;
  const activeSite = siteSearch ?? matchedSite?.engine;
  const enterSiteSearch = useCallback((engine: MahoSiteSearch) => {
    setAskSubmode(false);
    setSiteSearch(engine);
    setQuery("");
    setSelection(EMPTY_SELECTION);
    setPickerOpen(false);
    inputRef.current?.focus();
  }, []);
  const enterAskMode = useCallback(() => {
    setSiteSearch(null);
    setAskSubmode(true);
    setQuery((current) => current.replace(/^[?>]\s*/, ""));
    setSelection(EMPTY_SELECTION);
    setPickerOpen(false);
    inputRef.current?.focus();
  }, []);

  const privateContext = Boolean(activeBrowserId && tabs[activeBrowserId]?.private);

  const results = useMemo(
    (): MahoCommandBarResult[] => {
      if (!open) return EMPTY_RESULTS;
      if (askMode) {
        const prompt = query.replace(/^\?\s*/, "").trim();
        if (!prompt) return [];
        const pageLabel = activePageTitle?.trim() || (activePageUrl ? compactUrl(activePageUrl) : "Active page");
        // `@` opens a picker of open tabs; choosing one mentions it instead of sending.
        const mentionQuery = activeMentionQuery(query);
        const mentionRows: MahoCommandBarResult[] = mentionQuery === null
          ? []
          : filterMentionCandidates(Object.values(tabs).filter((tab) => tab.browserId !== store.getState().miniBrowserId), mentionQuery, activeBrowserId ?? null, MAX_RESULTS)
            .map((tab) => ({
              id: `mention:${tab.browserId}`,
              source: "tab" as const,
              title: tab.title.trim() || compactUrl(tab.url),
              subtitle: `Mention ${compactUrl(tab.url)}`,
              url: tab.url,
              browserId: tab.browserId,
              favorite: false,
              faviconUrl: tab.faviconUrl,
              isSearch: false,
              score: 0,
              recency: 0,
            }));
        return [...mentionRows, {
          id: "action:ask-agent",
          source: "action",
          title: prompt,
          subtitle: `Ask Agent on ${pageLabel}`,
          url: "",
          favorite: false,
          isSearch: false,
          score: 0,
          recency: 0,
        }];
      }
      if (commandsMode) {
        const filter = query.replace(/^>\s*/, "").trim();
        const scored = commands
          .filter((command) => !command.disabled)
          .map((command) => {
            if (!filter) return { command, strong: true, score: 1 };
            const strong = isStrongCommandTitleMatch(filter, command.title);
            const fuzzy = candidateScore(filter, command.id, command.title);
            const score = fuzzy + (strong ? STRONG_MATCH_BONUS : 0);
            return { command, strong, score };
          })
          .filter((item) => item.score > 0)
          .sort((left, right) => right.score - left.score);
        return scored.map(({ command, strong, score }) => ({
          id: `command:${command.id}`,
          commandId: command.id,
          source: "action" as const,
          title: command.title,
          url: "",
          subtitle: "",
          favorite: false,
          isSearch: false,
          strong,
          score,
          recency: 0,
        }));
      }
      if (activeSite) return siteUrl ? [{ id: "action:site-search", source: "action", title: siteSearch ? query : matchedSite?.query ?? query,
        url: siteUrl, subtitle: activeSite.name, favorite: false, isSearch: true, score: 0, recency: 0 }] : [];
      return buildMahoCommandBarResults({
        query,
        // The mini page has its own card; opening it as a tab would show one page twice.
        tabs: Object.values(tabs).filter((tab) => tab.browserId !== store.getState().miniBrowserId),
        spaces,
        bookmarks: tree.bookmarks,
        history: settings.rememberBrowsingHistory ? history : [],
        settings,
        mode,
        privateContext,
      });
    },
    [activeBrowserId, activePageTitle, activePageUrl, activeSite, askMode, commands, commandsMode, history, matchedSite?.query, mode, open, privateContext, query, settings, siteSearch, siteUrl, spaces, store, tabs, tree.bookmarks],
  );

  // Opening remembers who had focus and takes it. Kept on `open` alone so a second face
  // (`Cmd+T` while already open) does not capture the palette's own input as the opener;
  // the cleanup runs on close and on unmount, which is exactly when focus goes back.
  // A page-focused Cmd/Ctrl+L opens the bar while the native page view still holds OS keyboard
  // focus, so the DOM focus alone would leave typed keys in the page: the app webview takes the
  // keyboard back first, and the field is focused again once that native move landed.
  useEffect(() => {
    if (!open) return;
    openerRef.current = document.activeElement instanceof HTMLElement ? document.activeElement : null;
    // While the native page view holds OS keyboard focus the app document has none.
    const pageHadFocus = !document.hasFocus();
    const pageBrowserId = activeBrowserIdRef.current;
    let closed = false;
    const focusField = () => {
      inputRef.current?.focus();
      inputRef.current?.select();
    };
    const nativeFocus = focusAppWebview();
    focusField();
    void nativeFocus.catch(() => undefined).then(() => {
      if (!closed) focusField();
    });
    return () => {
      closed = true;
      const opener = openerRef.current;
      openerRef.current = null;
      // An opener inside a hidden surface (the worktree layout behind Browser mode) gets no focus
      // back: focusing it would wake that layout and activate its tab behind the Maho canvas.
      // Closing without going anywhere (Esc, backdrop) hands the keyboard back to the page that
      // had it, as a browser's address bar does; a navigation focuses the page on its own.
      if (unmountingRef.current) return;
      if (commandMovesFocusRef.current) {
        commandMovesFocusRef.current = false;
        navigatedRef.current = false;
        return;
      }
      if (pageHadFocus && pageBrowserId && !navigatedRef.current) void focusBrowser(pageBrowserId).catch(() => undefined);
      else if (opener?.isConnected && !opener.closest('[hidden], [aria-hidden="true"]')) opener.focus();
      navigatedRef.current = false;
    };
  }, [open]);

  // Each face seeds its own starting text; re-seeding never steals focus.
  useEffect(() => {
    if (!open) {
      isComposingRef.current = false;
      setSelection(EMPTY_SELECTION);
      return;
    }
    setQuery(initialQuery ?? "");
    setSiteSearch(null);
    setAskSubmode(mode === "ask");
    setAskMentions([]);
    setPickerOpen(false);
    setSelection(EMPTY_SELECTION);
  }, [initialQuery, mode, open]);

  // History lives in the host store (the same source as the classic omnibox); the latest query wins.
  const historyQuery = query.trim();
  useEffect(() => {
    if (!open || !historyQuery || !settings.rememberBrowsingHistory) {
      setHistory([]);
      return;
    }
    let stale = false;
    void Promise.resolve()
      .then(() => listHostHistory(historyQuery, undefined, 50))
      .then((entries) => { if (!stale) setHistory(entries ?? []); })
      .catch(() => { if (!stale) setHistory([]); });
    return () => {
      stale = true;
    };
  }, [historyQuery, open, settings.rememberBrowsingHistory]);

  // Escape is handled on the window so it works wherever focus sits inside the
  // palette; the input's own handler leaves it to this listener.
  useEffect(() => {
    if (!open) return;
    const handleEscape = (event: KeyboardEvent) => {
      if (event.key !== "Escape" || isImeKeyEvent(event, isComposingRef.current)) return;
      event.preventDefault();
      if (pickerOpen) { setPickerOpen(false); inputRef.current?.focus(); return; }
      if (siteSearch || askSubmode || query.startsWith(">") || query.startsWith("?")) {
        setSiteSearch(null);
        setAskSubmode(false);
        setQuery("");
        return;
      }
      onClose();
    };
    window.addEventListener("keydown", handleEscape);
    return () => window.removeEventListener("keydown", handleEscape);
  }, [askSubmode, onClose, open, pickerOpen, query, siteSearch]);

  const trimmedQuery = query.trim();
  const hasActiveSite = Boolean(activeSite);
  const effectiveModeKey = askMode
    ? "ask"
    : commandsMode
      ? "commands"
      : activeSite
        ? `site:${activeSite.keyword}`
        : mode;
  const selectionScope = `${open ? 1 : 0}:${effectiveModeKey}:${trimmedQuery}`;

  // Pin selection by row id (and canonical actionHref when the pinned row was the literal action)
  // for the current `(open, mode, query)` scope so async arrivals never change the Enter target.
  useEffect(() => {
    if (!open) return;
    setSelection((current) => {
      if (current.scope === selectionScope) return current;
      const defaultId = defaultSelectedId(results, mode, commandsMode, askMode, hasActiveSite, trimmedQuery);
      const defaultRow = defaultId ? results.find((row) => row.id === defaultId) : undefined;
      return selectionFromRow(selectionScope, defaultRow);
    });
  }, [askMode, commandsMode, hasActiveSite, mode, open, results, selectionScope, trimmedQuery]);

  const activeSelection = useMemo((): SelectionState => {
    if (selection.scope === selectionScope) return selection;
    const defaultId = defaultSelectedId(results, mode, commandsMode, askMode, hasActiveSite, trimmedQuery);
    const defaultRow = defaultId ? results.find((row) => row.id === defaultId) : undefined;
    return selectionFromRow(selectionScope, defaultRow);
  }, [askMode, commandsMode, hasActiveSite, mode, results, selection, selectionScope, trimmedQuery]);

  const selectedIndex = useMemo(() => {
    if (results.length === 0) return -1;
    if (activeSelection.id === null) return mode === "all-tabs" ? 0 : -1;
    const index = results.findIndex((row) => row.id === activeSelection.id);
    if (index >= 0) return index;
    if (activeSelection.actionHref) {
      const dedupedIndex = results.findIndex(
        (row) => row.url && canonicalHref(row.url) === activeSelection.actionHref
          && (mode !== "new-tab" || row.source !== "tab"),
      );
      if (dedupedIndex >= 0) return dedupedIndex;
    }
    const fallbackId = defaultSelectedId(results, mode, commandsMode, askMode, hasActiveSite, trimmedQuery);
    return fallbackId ? results.findIndex((row) => row.id === fallbackId) : -1;
  }, [activeSelection, askMode, commandsMode, hasActiveSite, mode, results, trimmedQuery]);

  // `Cmd+T` opened this palette to land somewhere new. An existing tab/bookmark/history row
  // for the typed address is the same page as the typed address, so it must not silently
  // replace the page the user is looking at either.
  const typedAddressKey = useMemo(() => {
    if (mode !== "new-tab") return null;
    if (!query.trim()) return null;
    const url = normalizeBrowserAddress(query, settings);
    if (!url || url === "about:blank") return null;
    return normalizeSuggestionUrl(url);
  }, [mode, query, settings]);

  const commit = useCallback((row: MahoCommandBarResult | undefined, target: MahoCommandBarTarget) => {
    if (!row) return;
    if (row.id.startsWith("mention:") && row.browserId) {
      const tab = tabs[row.browserId];
      if (!tab) return;
      setQuery((current) => applyMention(current, tab));
      setAskMentions((current) => [...current, tab]);
      setSelection(EMPTY_SELECTION);
      inputRef.current?.focus();
      return;
    }
    if (row.id === "action:ask-agent") {
      const prompt = row.title.trim();
      if (!prompt || !onAskPage) return;
      navigatedRef.current = true;
      const mentions = resolveMentions(prompt, askMentions).map((tab) => tab.browserId);
      onClose();
      if (mentions.length > 0) onAskPage(prompt, mentions);
      else onAskPage(prompt);
      return;
    }
    if (row.commandId) {
      const command = commands.find((candidate) => candidate.id === row.commandId);
      commandMovesFocusRef.current = command?.movesFocus === true;
      onClose();
      command?.run();
      return;
    }
    const matchesTypedAddress = typedAddressKey !== null
      && normalizeSuggestionUrl(row.url) === typedAddressKey;
    const resolved = target === "current"
      && (matchesTypedAddress || (row.source !== "tab" && mode === "new-tab"))
      ? "new-tab"
      : target;
    navigatedRef.current = true;
    // Entering the shown page's own address loads it again, as in any address bar.
    const reentersPage = mode === "navigate" && row.browserId === activeBrowserId && query.trim() !== ""
      && normalizeSuggestionUrl(normalizeBrowserAddress(query, settings)) === normalizeSuggestionUrl(row.url);
    if (row.source === "tab" && row.browserId && resolved === "current" && !reentersPage) {
      onSelectOpenTab(row.browserId);
      onClose();
      return;
    }
    // A private tab's row names its profile. Over a private tab, a typed address, a search and a
    // bookmark or history row stay private too, so the address never reaches the default profile.
    // A normal open tab's row keeps the profile it already lives in.
    const profileId = row.profileId
      ?? (privateContext && row.source !== "tab" ? PRIVATE_BROWSER_PROFILE.id : undefined);
    if (profileId) onNavigate(row.url, resolved, profileId);
    else onNavigate(row.url, resolved);
    onClose();
  }, [askMentions, commands, mode, onAskPage, onClose, onNavigate, onSelectOpenTab, privateContext, query, activeBrowserId, settings, tabs, typedAddressKey]);

  const handleKeyDown = useCallback((event: ReactKeyboardEvent<HTMLInputElement>) => {
    if (isImeKeyEvent(event, isComposingRef.current)) return;
    if (event.key === "Tab" && !event.shiftKey && !commandsMode && !askMode && mode !== "all-tabs") {
      const keyword = query.trim().replace(/^@/, "").toLowerCase();
      const engine = siteSearches.find((entry) => entry.keyword === keyword || entry.name.toLowerCase() === keyword);
      if (engine) { event.preventDefault(); enterSiteSearch(engine); return; }
    }
    if (event.key === "Backspace" && !query && (siteSearch || askSubmode)) {
      setSiteSearch(null);
      setAskSubmode(false);
      return;
    }
    if (event.key === "ArrowDown") {
      event.preventDefault();
      if (results.length === 0) return;
      const nextIndex = selectedIndex < 0 ? 0 : (selectedIndex + 1) % results.length;
      setSelection(selectionFromRow(selectionScope, results[nextIndex]));
      return;
    }
    if (event.key === "ArrowUp") {
      event.preventDefault();
      if (results.length === 0) return;
      const nextIndex = selectedIndex < 0
        ? results.length - 1
        : (selectedIndex - 1 + results.length) % results.length;
      setSelection(selectionFromRow(selectionScope, results[nextIndex]));
      return;
    }
    if (event.key !== "Enter") return;
    event.preventDefault();
    if (selectedIndex < 0 || !results[selectedIndex]) return;
    // Shift wins over Cmd: "Mini Pane" is the more specific request.
    const target: MahoCommandBarTarget = event.shiftKey
      ? "mini"
      : event.metaKey || event.ctrlKey
        ? "new-tab"
        : "current";
    commit(results[selectedIndex], target);
  }, [askMode, askSubmode, commandsMode, commit, enterSiteSearch, mode, query, results, selectedIndex, selectionScope, siteSearch, siteSearches]);

  if (!open) return null;

  const activeOptionId = selectedIndex >= 0 && results[selectedIndex]
    ? `${listboxId}-option-${selectedIndex}`
    : undefined;
  const contextFavicon = results.find((row) => row.url === query)?.faviconUrl;

  return (
    <div
      className="maho-command-backdrop"
      onMouseDown={onClose}
    >
      <div
        role="dialog"
        aria-modal="true"
        aria-label="Maho command bar"
        data-slot="dialog-popup"
        data-maho-command-bar="true"
        data-maho-tab-chords=""
        className="maho-command-panel"
        onMouseDown={(event) => event.stopPropagation()}
      >
        <div className="maho-command-search-row">
          <span
            className="maho-command-glyph"
            data-mode={askMode ? "ask" : commandsMode ? "commands" : undefined}
            aria-hidden="true"
          >
            {askMode
              ? <Sparkles />
              : commandsMode
                ? <Terminal />
                : query
                  ? contextFavicon ? <img src={contextFavicon} alt="" /> : <Globe />
                  : <Search />}
          </span>
          <input
            ref={inputRef}
            role="combobox"
            aria-label="Maho command bar search"
            aria-expanded={results.length > 0}
            aria-controls={listboxId}
            aria-autocomplete="list"
            aria-activedescendant={activeOptionId}
            data-testid="maho-command-bar-input"
            // An address or search term is not prose: the OS must not correct it. A macOS correction
            // bubble would also take the first Escape, leaving the bar open.
            spellCheck={false}
            autoCorrect="off"
            autoCapitalize="off"
            value={query}
            placeholder={askMode ? "Ask agent to work on this page…" : commandsMode ? "Search commands…" : activeSite ? "Search…" : mode === "all-tabs" ? "Search tabs…" : "Search or Enter URL…"}
            onChange={(event) => {
              setQuery(event.target.value);
            }}
            onCompositionStart={() => { isComposingRef.current = true; }}
            onCompositionEnd={() => { isComposingRef.current = false; }}
            onKeyDown={handleKeyDown}
            className="maho-command-input"
          />
          {askMode || commandsMode || activeSite || mode === "all-tabs" ? (
            <span
              className="maho-command-mode-chip"
              data-mode={askMode ? "ask" : commandsMode ? "commands" : activeSite ? "site" : "tabs"}
            >
              <i />
              {askMode ? "Ask Agent" : commandsMode ? "Commands" : activeSite?.name ?? "Tabs"}
            </span>
          ) : null}
          <button type="button" className="maho-command-picker-button" aria-label="Choose search mode or engine"
            aria-expanded={pickerOpen} onClick={() => setPickerOpen((current) => !current)}>{askMode ? "Ask" : "Search"}</button>
        </div>
        {pickerOpen ? (
          <div className="maho-command-picker" role="group" aria-label="Search modes and engines">
            {onAskPage ? (
              <button type="button" data-active={askMode ? "true" : undefined} onClick={enterAskMode}>Ask Agent</button>
            ) : null}
            <button
              type="button"
              data-active={commandsMode ? "true" : undefined}
              onClick={() => { setAskSubmode(false); setSiteSearch(null); setQuery(">"); setPickerOpen(false); inputRef.current?.focus(); }}
            >
              Commands
            </button>
            {siteSearches.map((engine) => (
              <button
                type="button"
                key={engine.keyword}
                data-active={activeSite?.keyword === engine.keyword ? "true" : undefined}
                onClick={() => enterSiteSearch(engine)}
              >
                {engine.name}
              </button>
            ))}
          </div>
        ) : null}

        <div
          id={listboxId}
          role="listbox"
          aria-label="Command bar results"
          data-testid="maho-command-bar-results"
          className="maho-command-results scrollbar-sleek"
        >
          {results.map((row, index) => {
            const selected = index === selectedIndex;
            const showMetadata = Boolean(row.subtitle && row.subtitle !== row.title);
            return (
              <div
                key={row.id}
                id={`${listboxId}-option-${index}`}
                role="option"
                aria-selected={selected}
                data-testid={`maho-command-bar-option-${index}`}
                data-source={row.source}
                data-action={row.id === "action:ask-agent" ? "ask" : undefined}
                data-browser-id={row.browserId}
                onMouseEnter={() => setSelection(selectionFromRow(selectionScope, row))}
                onClick={() => commit(row, "current")}
                className="maho-command-result"
              >
                <span className="maho-command-result-content">
                  <span className="maho-command-glyph" aria-hidden="true">
                    {row.faviconUrl ? <img src={row.faviconUrl} alt="" /> : resultFallbackIcon(row)}
                  </span>
                  <span className="maho-command-result-text">
                    <span className="maho-command-result-title">{row.title}</span>
                    {showMetadata ? (
                      <span className="maho-command-result-metadata">— {row.subtitle}</span>
                    ) : null}
                  </span>
                  {row.source === "tab" ? (
                    <span className="maho-command-switch-tab">
                      {row.spaceName ? (
                        <span className="maho-command-space-pill" title={row.spaceName}>
                          <span
                            className="maho-command-space-dot"
                            style={row.spaceColor ? { backgroundColor: row.spaceColor } : undefined}
                            aria-hidden="true"
                          />
                          <span className="maho-command-space-name">{row.spaceName}</span>
                        </span>
                      ) : null}
                      <span className="maho-command-switch-label">Switch to Tab</span>
                      <span className="maho-command-chevron"><ChevronRight aria-hidden="true" /></span>
                    </span>
                  ) : null}
                </span>
              </div>
            );
          })}
        </div>

        {results.length === 0 ? (
          <div className="maho-command-empty" data-compact={Boolean(query.trim())}>
            {askMode
              ? "Type what the agent should do on this page and press Enter"
              : query.trim()
                ? `No results for “${query.trim()}”`
                : "Type to search tabs, history, and URLs"}
          </div>
        ) : null}

        <div className="maho-command-hints" aria-hidden="true">
          <span className="maho-command-hint"><kbd>↑↓</kbd> Navigate</span>
          <span className="maho-command-hint"><kbd>↵</kbd> Open</span>
          <span className="maho-command-hint"><kbd>⇧↵</kbd> Peek</span>
          <span className="maho-command-hint"><kbd>&gt;</kbd> Commands</span>
          {onAskPage ? <span className="maho-command-hint"><kbd>?</kbd> Ask</span> : null}
          <span className="maho-command-hint maho-command-hint--end"><kbd>Esc</kbd> Close</span>
        </div>

      </div>
    </div>
  );
}