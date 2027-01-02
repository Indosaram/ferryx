import { fireEvent } from "@testing-library/react-native";
import { layOut, openRow } from "../../testing/phone";
import { render } from "../../testing/render";

import { createMemoryThemeStorage, ThemeProvider } from "../../../ui";
import type { MailSummary } from "../listTypes";
import { buildSearchSuggestions, getSearchWordContext, SearchScreen } from "../SearchScreen";

const SAMPLE_EMAIL: MailSummary = {
  id: "m-1",
  sender: { email: "alice@example.com", name: "Alice" },
  subject: "Quarterly Review",
  snippet: "Notes attached",
  receivedAtLabel: "10:00",
  is_unread: true,
};

describe("SearchScreen", () => {
  it("does not swallow terms following a closed quoted in: folder filter", () => {
    const query = 'in:"Sent Mail" fr';
    expect(getSearchWordContext(query, query.length)).toEqual({
      prefix: 'in:"Sent Mail" ',
      currentWord: "fr",
      rest: "",
    });

    const suggestions = buildSearchSuggestions(query, query.length, [], [], ["Sent Mail"]);
    expect(suggestions.map((s) => s.label)).toContain("from:");
  });

  it("dismisses autocomplete list on blur and when a search result is pressed", async () => {
    const storage = createMemoryThemeStorage();
    const onPressResult = jest.fn();

    const { getByTestId, queryByTestId } = await render(
      <ThemeProvider storage={storage}>
        <SearchScreen
          query=""
          onQueryChange={jest.fn()}
          onSubmitSearch={jest.fn()}
          filters={{}}
          onFiltersChange={jest.fn()}
          recentSearches={["invoice"]}
          contacts={[]}
          results={[SAMPLE_EMAIL]}
          loading={false}
          onPressResult={onPressResult}
        />
      </ThemeProvider>,
    );

    const input = getByTestId("search-query-input");
    await fireEvent(input, "focus");
    expect(getByTestId("search-autocomplete-list")).toBeTruthy();

    await fireEvent(input, "blur");
    expect(queryByTestId("search-autocomplete-list")).toBeNull();

    await fireEvent(input, "focus");
    expect(getByTestId("search-autocomplete-list")).toBeTruthy();

    await layOut("search-results-list");
    await openRow("search-result-m-1");
    expect(onPressResult).toHaveBeenCalledWith(SAMPLE_EMAIL);
    expect(queryByTestId("search-autocomplete-list")).toBeNull();
  });
});
