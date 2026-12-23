import { describe, expect, it } from "vitest";

import { createLayoutState, layoutReducer } from "./layout";

const label = (state: ReturnType<typeof layoutReducer>) => state.tabs.find((tab) => tab.id === "rb")?.label;
const titled = (title: string) => ({ type: "SET_REMOTE_BROWSER_TITLE", hostId: "h", browserId: "b", title }) as const;

describe("remote browser tab title", () => {
  it("follows the page until the user renames the tab", () => {
    let state = createLayoutState(
      [{ kind: "remoteBrowser", id: "rb", label: "One", title: "One", hostId: "h", browserId: "b", sessionId: "" }],
      "rb",
    );
    state = layoutReducer(state, titled("Two"));
    expect(label(state)).toBe("Two");
    state = layoutReducer(state, { type: "RENAME_TAB", tabId: "rb", label: "Mine" });
    state = layoutReducer(state, titled("Three"));
    expect(label(state)).toBe("Mine");
    expect(layoutReducer(state, { ...titled("Other"), browserId: "other" })).toBe(state);
  });
});
