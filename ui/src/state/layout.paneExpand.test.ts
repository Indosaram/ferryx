import { describe, expect, it } from "vitest";

import type { LayoutState, TerminalTab } from "../lib/types";
import { layoutReducer, normalizeLayout } from "./layout";
import { collectLeafIds } from "./paneTree";

function tab(id: string): TerminalTab {
  return { id, label: id, sessionId: `${id}-session` };
}

function splitState(): LayoutState {
  const main = tab("tab-main");
  return normalizeLayout({
    tabs: [main],
    activeTabId: main.id,
    layoutsByTabId: {
      [main.id]: {
        root: {
          type: "split",
          direction: "horizontal",
          first: { type: "leaf", leafId: "leaf-a" },
          second: { type: "leaf", leafId: "leaf-b" },
          ratio: 0.5,
        },
        activeLeafId: "leaf-a",
        expandedLeafId: null,
        sessionIdsByLeafId: { "leaf-a": "s-a", "leaf-b": "s-b" },
        contentsByLeafId: {
          "leaf-a": { kind: "terminal", sessionId: "s-a" },
          "leaf-b": { kind: "terminal", sessionId: "s-b" },
        },
      },
    },
    tabGroupLayout: null,
    tabGroups: {},
    focusedGroupId: null,
  });
}

describe("TOGGLE_PANE_EXPANDED", () => {
  it("maximizes the requested leaf and restores it on a second toggle", () => {
    const initial = splitState();
    const expanded = layoutReducer(initial, {
      type: "TOGGLE_PANE_EXPANDED",
      tabId: "tab-main",
      leafId: "leaf-b",
    });
    expect(expanded.layoutsByTabId["tab-main"].expandedLeafId).toBe("leaf-b");

    const restored = layoutReducer(expanded, {
      type: "TOGGLE_PANE_EXPANDED",
      tabId: "tab-main",
      leafId: "leaf-b",
    });
    expect(restored.layoutsByTabId["tab-main"].expandedLeafId).toBeNull();
  });

  it("keeps every leaf in the tree so sibling panes stay mounted", () => {
    const expanded = layoutReducer(splitState(), {
      type: "TOGGLE_PANE_EXPANDED",
      tabId: "tab-main",
      leafId: "leaf-a",
    });
    const layout = expanded.layoutsByTabId["tab-main"];
    // Maximizing must not prune the tree: unmounting a sibling would destroy its native surface
    // and its PTY-backed session. The view hides the other branch instead.
    expect(collectLeafIds(layout.root)).toEqual(["leaf-a", "leaf-b"]);
    expect(layout.contentsByLeafId?.["leaf-b"]).toMatchObject({ kind: "terminal" });
  });

  it("ignores a leaf that is not in the tab", () => {
    const initial = splitState();
    const next = layoutReducer(initial, {
      type: "TOGGLE_PANE_EXPANDED",
      tabId: "tab-main",
      leafId: "leaf-missing",
    });
    expect(next).toBe(initial);
  });

  it("ignores an unknown tab", () => {
    const initial = splitState();
    const next = layoutReducer(initial, {
      type: "TOGGLE_PANE_EXPANDED",
      tabId: "tab-missing",
      leafId: "leaf-a",
    });
    expect(next).toBe(initial);
  });

  it("never leaves a single leaf expanded, so a later split cannot open hidden", () => {
    // Maximize one pane, then close the other. The survivor now fills the tab on its own, and a
    // stale zoom would hide the pane created by the next split with no divider to restore it.
    const expanded = layoutReducer(splitState(), {
      type: "TOGGLE_PANE_EXPANDED",
      tabId: "tab-main",
      leafId: "leaf-a",
    });
    const closed = layoutReducer(expanded, {
      type: "CLOSE_PANE",
      tabId: "tab-main",
      leafId: "leaf-b",
    });
    const afterClose = closed.layoutsByTabId["tab-main"];
    expect(collectLeafIds(afterClose.root)).toEqual(["leaf-a"]);
    expect(afterClose.expandedLeafId).toBeNull();

    const resplit = layoutReducer(closed, {
      type: "SPLIT_PANE",
      tabId: "tab-main",
      targetLeafId: "leaf-a",
      newLeafId: "leaf-c",
      direction: "horizontal",
      position: "second",
      sessionId: "s-c",
    });
    const afterSplit = resplit.layoutsByTabId["tab-main"];
    expect(collectLeafIds(afterSplit.root)).toEqual(["leaf-a", "leaf-c"]);
    expect(afterSplit.expandedLeafId).toBeNull();
  });

  it("repairs a persisted single-leaf zoom during normalization", () => {
    // Older snapshots can carry a zoom left behind by a closed sibling.
    const initial = splitState();
    const single: LayoutState = {
      ...initial,
      layoutsByTabId: {
        "tab-main": {
          ...initial.layoutsByTabId["tab-main"],
          root: { type: "leaf", leafId: "leaf-a" },
          activeLeafId: "leaf-a",
          expandedLeafId: "leaf-a",
          sessionIdsByLeafId: { "leaf-a": "s-a" },
          contentsByLeafId: { "leaf-a": { kind: "terminal", sessionId: "s-a" } },
        },
      },
    };
    const normalized = normalizeLayout(single);
    expect(normalized.layoutsByTabId["tab-main"].expandedLeafId).toBeNull();
  });
});
