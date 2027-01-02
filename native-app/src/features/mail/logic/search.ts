export type SearchOperatorPrefix =
  | "from:"
  | "to:"
  | "has:"
  | "is:"
  | "before:"
  | "after:"
  | "subject:"
  | "in:";

export interface SearchOperatorDef {
  readonly prefix: SearchOperatorPrefix;
  readonly supportsValueCompletion: boolean;
}

export const SEARCH_OPERATORS: readonly SearchOperatorDef[] = [
  { prefix: "from:", supportsValueCompletion: true },
  { prefix: "to:", supportsValueCompletion: true },
  { prefix: "has:", supportsValueCompletion: true },
  { prefix: "is:", supportsValueCompletion: true },
  { prefix: "before:", supportsValueCompletion: false },
  { prefix: "after:", supportsValueCompletion: false },
  { prefix: "subject:", supportsValueCompletion: false },
  { prefix: "in:", supportsValueCompletion: true },
];

export const HAS_OPERATOR_VALUES = ["attachment"] as const;
export const IS_OPERATOR_VALUES = ["unread", "read", "starred"] as const;

export const RECENT_SEARCH_CAP = 5;
export const CONTACT_SUGGESTION_CAP = 6;
export const FOLDER_SUGGESTION_CAP = 6;

export type SearchSuggestionKind = "recent" | "operator" | "value";

export interface SearchSuggestion {
  readonly kind: SearchSuggestionKind;
  readonly label: string;
  readonly insertText: string;
  readonly nextCursorPos: number;
  /** True when selecting this suggestion should keep the dropdown open for value completions. */
  readonly keepOpen: boolean;
  readonly operator?: SearchOperatorPrefix;
}

export interface WordContext {
  readonly prefix: string;
  readonly currentWord: string;
  readonly rest: string;
}

const OPERATOR_TOKEN_RE = /(?:^|\s)(from:|to:|has:|is:|before:|after:|subject:|in:)/gi;

/**
 * Caret-aware token extraction.
 * Fixes contract defect: space-delimited parsing broke multi-word `in:` folder names
 * such as `in:Sent Mail` or `in:"Sent Mail"`.
 */
export function getWordContext(query: string, cursorPos: number): WordContext {
  const safeCursor = Math.max(0, Math.min(cursorPos, query.length));
  const before = query.slice(0, safeCursor);
  const rest = query.slice(safeCursor);

  // Check if the cursor is inside an `in:` token that may contain spaces, provided
  // no other operator begins after `in:`.
  let lastOpMatch: { index: number; op: string; startOfOp: number } | null = null;
  OPERATOR_TOKEN_RE.lastIndex = 0;
  let match: RegExpExecArray | null;
  while ((match = OPERATOR_TOKEN_RE.exec(before)) !== null) {
    const full = match[0];
    const op = match[1];
    if (op === undefined) continue;
    const startOfOp = match.index + (full.length - op.length);
    lastOpMatch = { index: match.index, op: op.toLowerCase(), startOfOp };
  }

  if (lastOpMatch && lastOpMatch.op === "in:") {
    const afterOp = before.slice(lastOpMatch.startOfOp + 3);
    // If the user closed a quoted folder name and typed a trailing space, start a new token.
    const closedQuoteFollowedBySpace = /^"[^"]*"\s+/.test(afterOp);
    if (!closedQuoteFollowedBySpace) {
      return {
        prefix: before.slice(0, lastOpMatch.startOfOp),
        currentWord: before.slice(lastOpMatch.startOfOp),
        rest,
      };
    }
  }

  const lastSpace = before.lastIndexOf(" ");
  if (lastSpace === -1) {
    return { prefix: "", currentWord: before, rest };
  }
  return {
    prefix: before.slice(0, lastSpace + 1),
    currentWord: before.slice(lastSpace + 1),
    rest,
  };
}

export interface SearchSuggestionSources {
  readonly recentSearches?: readonly string[];
  readonly contacts?: readonly string[];
  readonly folderNames?: readonly string[];
}

function formatFolderValue(folderName: string): string {
  // CHECK: Contract does not show how the backend parses folder names with spaces.
  // Quoting values with spaces prevents downstream tokenization from splitting them.
  return /\s/.test(folderName) ? `"${folderName}"` : folderName;
}

export function computeSearchSuggestions(
  query: string,
  cursorPos: number,
  sources: SearchSuggestionSources,
): readonly SearchSuggestion[] {
  const recentSearches = sources.recentSearches ?? [];
  const contacts = sources.contacts ?? [];
  const folderNames = sources.folderNames ?? [];

  if (query.length === 0) {
    const items: SearchSuggestion[] = [];
    for (const recent of recentSearches.slice(0, RECENT_SEARCH_CAP)) {
      items.push({
        kind: "recent",
        label: recent,
        insertText: recent,
        nextCursorPos: recent.length,
        keepOpen: false,
      });
    }
    for (const op of SEARCH_OPERATORS) {
      items.push({
        kind: "operator",
        label: op.prefix,
        insertText: op.prefix,
        nextCursorPos: op.prefix.length,
        keepOpen: op.supportsValueCompletion,
        operator: op.prefix,
      });
    }
    return items;
  }

  const { prefix, currentWord, rest } = getWordContext(query, cursorPos);
  const lowerWord = currentWord.toLowerCase();

  for (const op of SEARCH_OPERATORS) {
    if (lowerWord.startsWith(op.prefix)) {
      const rawValue = currentWord.slice(op.prefix.length);
      const valuePart = rawValue.replace(/^"/, "").toLowerCase();

      if (op.prefix === "from:" || op.prefix === "to:") {
        return contacts
          .filter((c) => c.toLowerCase().includes(valuePart))
          .slice(0, CONTACT_SUGGESTION_CAP)
          .map((c) => {
            const inserted = `${prefix}${op.prefix}${c}`;
            return {
              kind: "value" as const,
              label: c,
              insertText: `${inserted}${rest}`,
              nextCursorPos: inserted.length,
              keepOpen: false,
              operator: op.prefix,
            };
          });
      }

      if (op.prefix === "has:") {
        return HAS_OPERATOR_VALUES.filter((v) => v.startsWith(valuePart)).map((v) => {
          const inserted = `${prefix}${op.prefix}${v}`;
          return {
            kind: "value" as const,
            label: v,
            insertText: `${inserted}${rest}`,
            nextCursorPos: inserted.length,
            keepOpen: false,
            operator: op.prefix,
          };
        });
      }

      if (op.prefix === "is:") {
        return IS_OPERATOR_VALUES.filter((v) => v.startsWith(valuePart)).map((v) => {
          const inserted = `${prefix}${op.prefix}${v}`;
          return {
            kind: "value" as const,
            label: v,
            insertText: `${inserted}${rest}`,
            nextCursorPos: inserted.length,
            keepOpen: false,
            operator: op.prefix,
          };
        });
      }

      if (op.prefix === "in:") {
        return folderNames
          .filter((f) => f.toLowerCase().includes(valuePart))
          .slice(0, FOLDER_SUGGESTION_CAP)
          .map((f) => {
            const formatted = formatFolderValue(f);
            const inserted = `${prefix}${op.prefix}${formatted}`;
            return {
              kind: "value" as const,
              label: f,
              insertText: `${inserted}${rest}`,
              nextCursorPos: inserted.length,
              keepOpen: false,
              operator: op.prefix,
            };
          });
      }

      // before:, after:, subject: have no value completions.
      return [];
    }
  }

  // CHECK: Contract does not explicitly state whether partial operator typing (e.g. "fr")
  // should suggest matching operators; prefix-matching operators when no colon is present.
  if (lowerWord.length > 0 && !lowerWord.includes(":")) {
    return SEARCH_OPERATORS.filter((op) => op.prefix.startsWith(lowerWord)).map((op) => {
      const inserted = `${prefix}${op.prefix}`;
      return {
        kind: "operator" as const,
        label: op.prefix,
        insertText: `${inserted}${rest}`,
        nextCursorPos: inserted.length,
        keepOpen: op.supportsValueCompletion,
        operator: op.prefix,
      };
    });
  }

  return [];
}

export interface SearchAutocompleteState {
  readonly query: string;
  readonly cursorPos: number;
  readonly visible: boolean;
  readonly activeIndex: number;
  readonly suggestions: readonly SearchSuggestion[];
}

export type SearchAutocompleteAction =
  | { readonly type: "SET_VISIBLE"; readonly visible: boolean; readonly sources: SearchSuggestionSources }
  | { readonly type: "SET_QUERY"; readonly query: string; readonly cursorPos: number; readonly sources: SearchSuggestionSources }
  | { readonly type: "KEY_DOWN"; readonly key: string; readonly isComposing: boolean; readonly sources: SearchSuggestionSources }
  | { readonly type: "SELECT_INDEX"; readonly index: number; readonly sources: SearchSuggestionSources }
  | { readonly type: "DISMISS" };

export function createSearchAutocompleteState(
  query: string = "",
  sources: SearchSuggestionSources = {},
): SearchAutocompleteState {
  const cursorPos = query.length;
  return {
    query,
    cursorPos,
    visible: false,
    activeIndex: -1,
    suggestions: computeSearchSuggestions(query, cursorPos, sources),
  };
}

export function isAutocompleteShown(state: SearchAutocompleteState): boolean {
  return state.visible && state.suggestions.length > 0;
}

function applySelection(
  state: SearchAutocompleteState,
  suggestion: SearchSuggestion,
  sources: SearchSuggestionSources,
): SearchAutocompleteState {
  const nextSuggestions = computeSearchSuggestions(
    suggestion.insertText,
    suggestion.nextCursorPos,
    sources,
  );
  // Fixes contract defect: selecting an operator that supports value completions keeps
  // the dropdown open so the user can immediately pick a contact/folder/value.
  const nextVisible = suggestion.keepOpen && nextSuggestions.length > 0;
  return {
    query: suggestion.insertText,
    cursorPos: suggestion.nextCursorPos,
    visible: nextVisible,
    activeIndex: -1,
    suggestions: nextSuggestions,
  };
}

export interface SearchAutocompleteResult {
  readonly state: SearchAutocompleteState;
  readonly handled: boolean;
  readonly selected: SearchSuggestion | null;
}

export function searchAutocompleteReducer(
  state: SearchAutocompleteState,
  action: SearchAutocompleteAction,
): SearchAutocompleteResult {
  switch (action.type) {
    case "SET_VISIBLE": {
      const suggestions = computeSearchSuggestions(state.query, state.cursorPos, action.sources);
      return {
        state: {
          ...state,
          visible: action.visible,
          activeIndex: -1,
          suggestions,
        },
        handled: false,
        selected: null,
      };
    }

    case "SET_QUERY": {
      const suggestions = computeSearchSuggestions(action.query, action.cursorPos, action.sources);
      return {
        state: {
          ...state,
          query: action.query,
          cursorPos: action.cursorPos,
          activeIndex: -1,
          suggestions,
        },
        handled: false,
        selected: null,
      };
    }

    case "DISMISS": {
      return {
        state: { ...state, visible: false, activeIndex: -1 },
        handled: true,
        selected: null,
      };
    }

    case "SELECT_INDEX": {
      const suggestion = state.suggestions[action.index];
      if (!suggestion) {
        return { state, handled: false, selected: null };
      }
      return {
        state: applySelection(state, suggestion, action.sources),
        handled: true,
        selected: suggestion,
      };
    }

    case "KEY_DOWN": {
      if (!isAutocompleteShown(state)) {
        return { state, handled: false, selected: null };
      }

      // Fixes contract defect: Korean IME composition commit on Enter must not select a suggestion.
      if (action.isComposing) {
        return { state, handled: false, selected: null };
      }

      const count = state.suggestions.length;
      if (action.key === "ArrowDown") {
        const nextIndex = state.activeIndex < 0 ? 0 : (state.activeIndex + 1) % count;
        return {
          state: { ...state, activeIndex: nextIndex },
          handled: true,
          selected: null,
        };
      }

      if (action.key === "ArrowUp") {
        const nextIndex = state.activeIndex <= 0 ? count - 1 : state.activeIndex - 1;
        return {
          state: { ...state, activeIndex: nextIndex },
          handled: true,
          selected: null,
        };
      }

      if (action.key === "Enter" && state.activeIndex >= 0) {
        const suggestion = state.suggestions[state.activeIndex];
        if (!suggestion) {
          return { state, handled: false, selected: null };
        }
        return {
          state: applySelection(state, suggestion, action.sources),
          handled: true,
          selected: suggestion,
        };
      }

      if (action.key === "Escape") {
        return {
          state: { ...state, visible: false, activeIndex: -1 },
          handled: true,
          selected: null,
        };
      }

      return { state, handled: false, selected: null };
    }
  }
}

/* ---------- Advanced Search Panel ---------- */

export interface SearchFilters {
  readonly from?: string;
  readonly to?: string;
  readonly hasAttachment?: boolean;
  readonly isUnread?: boolean;
  readonly isStarred?: boolean;
  readonly dateFrom?: string;
  readonly dateTo?: string;
}

export type SearchFilterKey = keyof SearchFilters;

export interface AdvancedSearchState {
  readonly isOpen: boolean;
  readonly filters: SearchFilters;
  readonly dateRangeError: boolean;
}

export type AdvancedSearchAction =
  | { readonly type: "TOGGLE_OPEN" }
  | { readonly type: "SET_OPEN"; readonly isOpen: boolean }
  | { readonly type: "DISMISS" }
  | { readonly type: "SET_FILTER"; readonly key: "from" | "to" | "dateFrom" | "dateTo"; readonly value: string }
  | { readonly type: "SET_FILTER"; readonly key: "hasAttachment" | "isUnread" | "isStarred"; readonly value: boolean }
  | { readonly type: "CLEAR_ALL" };

const ISO_DATE_RE = /^\d{4}-\d{2}-\d{2}$/;

export function isDateRangeInvalid(dateFrom?: string, dateTo?: string): boolean {
  if (!dateFrom || !dateTo) return false;
  if (!ISO_DATE_RE.test(dateFrom) || !ISO_DATE_RE.test(dateTo)) return false;
  return dateFrom > dateTo;
}

export function countActiveSearchFilters(filters: SearchFilters): number {
  return Object.values(filters).filter(Boolean).length;
}

export function createAdvancedSearchState(filters: SearchFilters = {}): AdvancedSearchState {
  return {
    isOpen: false,
    filters,
    dateRangeError: isDateRangeInvalid(filters.dateFrom, filters.dateTo),
  };
}

export function advancedSearchReducer(
  state: AdvancedSearchState,
  action: AdvancedSearchAction,
): AdvancedSearchState {
  switch (action.type) {
    case "TOGGLE_OPEN":
      return { ...state, isOpen: !state.isOpen };
    case "SET_OPEN":
      return { ...state, isOpen: action.isOpen };
    case "DISMISS":
      // Fixes contract defect: supports outside tap and Escape dismissal.
      return state.isOpen ? { ...state, isOpen: false } : state;
    case "CLEAR_ALL":
      return { ...state, filters: {}, dateRangeError: false };
    case "SET_FILTER": {
      const nextFilters: Record<string, string | boolean | undefined> = { ...state.filters };
      if (action.value) {
        nextFilters[action.key] = action.value;
      } else {
        delete nextFilters[action.key];
      }
      const typed = nextFilters as SearchFilters;
      return {
        ...state,
        filters: typed,
        // Fixes contract defect: validates dateFrom <= dateTo.
        dateRangeError: isDateRangeInvalid(typed.dateFrom, typed.dateTo),
      };
    }
  }
}
