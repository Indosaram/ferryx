import {
  advancedSearchReducer,
  computeSearchSuggestions,
  countActiveSearchFilters,
  createAdvancedSearchState,
  createSearchAutocompleteState,
  isAutocompleteShown,
  searchAutocompleteReducer,
} from "../search";

const SOURCES = {
  recentSearches: ["r1", "r2", "r3", "r4", "r5", "r6"],
  contacts: [
    "alice@a.com",
    "alan@a.com",
    "albert@a.com",
    "alex@a.com",
    "alicia@a.com",
    "alfred@a.com",
    "alina@a.com",
  ],
  folderNames: ["Inbox", "Sent Mail", "Work Archive", "Drafts"],
};

describe("searchAutocomplete", () => {
  test("empty query returns up to 5 recent searches followed by 8 operators", () => {
    const suggestions = computeSearchSuggestions("", 0, SOURCES);
    expect(suggestions).toHaveLength(13);
    expect(suggestions.slice(0, 5).map((s) => s.label)).toEqual(["r1", "r2", "r3", "r4", "r5"]);
    expect(suggestions.slice(5).map((s) => s.label)).toEqual([
      "from:",
      "to:",
      "has:",
      "is:",
      "before:",
      "after:",
      "subject:",
      "in:",
    ]);
  });

  test("caps contact matches at 6 and completes caret-aware words", () => {
    const query = "is:unread from:al before:2027-01-01";
    const cursorPos = "is:unread from:al".length;
    const suggestions = computeSearchSuggestions(query, cursorPos, SOURCES);
    expect(suggestions).toHaveLength(6);
    expect(suggestions[0]?.insertText).toBe("is:unread from:alice@a.com before:2027-01-01");
  });

  test("handles folder names with spaces in `in:` without splitting at the space", () => {
    const query = "in:Sent M";
    const suggestions = computeSearchSuggestions(query, query.length, SOURCES);
    expect(suggestions).toHaveLength(1);
    expect(suggestions[0]?.label).toBe("Sent Mail");
    expect(suggestions[0]?.insertText).toBe('in:"Sent Mail"');
  });

  test("before:, after:, subject: return no value completions", () => {
    expect(computeSearchSuggestions("before:2027", 11, SOURCES)).toEqual([]);
    expect(computeSearchSuggestions("after:2027", 10, SOURCES)).toEqual([]);
    expect(computeSearchSuggestions("subject:hi", 10, SOURCES)).toEqual([]);
  });

  test("Korean IME composition prevents Enter from prematurely selecting a suggestion", () => {
    let state = createSearchAutocompleteState("", SOURCES);
    state = searchAutocompleteReducer(state, {
      type: "SET_VISIBLE",
      visible: true,
      sources: SOURCES,
    }).state;
    state = searchAutocompleteReducer(state, {
      type: "KEY_DOWN",
      key: "ArrowDown",
      isComposing: false,
      sources: SOURCES,
    }).state;
    expect(state.activeIndex).toBe(0);

    const imeEnter = searchAutocompleteReducer(state, {
      type: "KEY_DOWN",
      key: "Enter",
      isComposing: true,
      sources: SOURCES,
    });
    expect(imeEnter.handled).toBe(false);
    expect(imeEnter.selected).toBeNull();
    expect(imeEnter.state.query).toBe("");
  });

  test("selecting an operator with value completions keeps dropdown open", () => {
    let state = createSearchAutocompleteState("", SOURCES);
    state = searchAutocompleteReducer(state, {
      type: "SET_VISIBLE",
      visible: true,
      sources: SOURCES,
    }).state;

    // Index 5 is "from:"
    const res = searchAutocompleteReducer(state, {
      type: "SELECT_INDEX",
      index: 5,
      sources: SOURCES,
    });
    expect(res.state.query).toBe("from:");
    expect(isAutocompleteShown(res.state)).toBe(true);
    expect(res.state.suggestions).toHaveLength(6);
  });

  test("ArrowUp/ArrowDown wrap around and Escape dismisses", () => {
    let state = createSearchAutocompleteState("is:", SOURCES);
    state = searchAutocompleteReducer(state, {
      type: "SET_VISIBLE",
      visible: true,
      sources: SOURCES,
    }).state;

    // 3 suggestions: unread, read, starred
    state = searchAutocompleteReducer(state, {
      type: "KEY_DOWN",
      key: "ArrowUp",
      isComposing: false,
      sources: SOURCES,
    }).state;
    expect(state.activeIndex).toBe(2);

    state = searchAutocompleteReducer(state, {
      type: "KEY_DOWN",
      key: "ArrowDown",
      isComposing: false,
      sources: SOURCES,
    }).state;
    expect(state.activeIndex).toBe(0);

    state = searchAutocompleteReducer(state, {
      type: "KEY_DOWN",
      key: "Escape",
      isComposing: false,
      sources: SOURCES,
    }).state;
    expect(state.visible).toBe(false);
  });
});

describe("advancedSearchPanel", () => {
  test("counts truthy filters, validates dateFrom <= dateTo, dismisses, and clears all", () => {
    let state = createAdvancedSearchState();
    state = advancedSearchReducer(state, { type: "TOGGLE_OPEN" });
    expect(state.isOpen).toBe(true);

    state = advancedSearchReducer(state, { type: "SET_FILTER", key: "from", value: "alice@a.com" });
    state = advancedSearchReducer(state, { type: "SET_FILTER", key: "hasAttachment", value: true });
    state = advancedSearchReducer(state, { type: "SET_FILTER", key: "dateFrom", value: "2027-01-10" });
    state = advancedSearchReducer(state, { type: "SET_FILTER", key: "dateTo", value: "2027-01-05" });

    expect(countActiveSearchFilters(state.filters)).toBe(4);
    expect(state.dateRangeError).toBe(true);

    state = advancedSearchReducer(state, { type: "DISMISS" });
    expect(state.isOpen).toBe(false);

    state = advancedSearchReducer(state, { type: "CLEAR_ALL" });
    expect(countActiveSearchFilters(state.filters)).toBe(0);
    expect(state.dateRangeError).toBe(false);
  });
});
