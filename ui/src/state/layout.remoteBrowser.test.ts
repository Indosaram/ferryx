import { describe, expect, it } from "vitest";

import { createRemoteBrowserPaneContent } from "../lib/types";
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

  /** A terminal tab "Shell" split with the remote browser pane `page`. */
  const splitWithPage = (title?: string) =>
    layoutReducer(createLayoutState([{ id: "shell", label: "Shell", sessionId: "sess" }], "shell"), {
      type: "SPLIT_PANE",
      tabId: "shell",
      direction: "horizontal",
      newLeafId: "page",
      content: createRemoteBrowserPaneContent("h", "b", title),
    });
  const detach = (state: ReturnType<typeof layoutReducer>) =>
    layoutReducer(state, {
      type: "DETACH_PANE_TO_TAB",
      sourceTabId: "shell",
      leafId: "page",
      newTab: { kind: "remoteBrowser", id: "rb", label: "Shell", hostId: "h", browserId: "b", sessionId: "" },
    });

  it("names a pane detached from a split after its page and keeps following it", () => {
    let state = detach(layoutReducer(splitWithPage("One"), titled("Two")));
    expect(label(state)).toBe("Two");
    state = layoutReducer(state, titled("Three"));
    expect(label(state)).toBe("Three");
  });

  it("follows the first page title of a detached pane that had none", () => {
    const state = detach(splitWithPage());
    expect(label(state)).not.toBe("Shell");
    expect(label(layoutReducer(state, titled("One")))).toBe("One");
  });

  it("renames the tab after the page when only the remote browser pane is left", () => {
    let state = splitWithPage("One");
    state = layoutReducer(state, { type: "CLOSE_PANE", tabId: "shell", leafId: "leaf-init" });
    expect(state.tabs).toEqual([expect.objectContaining({ kind: "remoteBrowser", id: "shell", label: "One" })]);
    state = layoutReducer(state, titled("Two"));
    expect(state.tabs[0].label).toBe("Two");
  });
});
