import { describe, expect, it } from "vitest";

import type { FileTab, LayoutState, TerminalTab } from "../lib/types";
import { createLayoutState } from "./layout";
import { moveTabIntoPaneSplit } from "./tabPaneDrop";

const terminal: TerminalTab = { id: "tab-term", label: "shell", sessionId: "session-a" };
const file: FileTab = {
  kind: "file",
  id: "tab-file",
  label: "a.ts",
  path: "/repo/a.ts",
  backendSessionId: "backend-1",
  line: null,
  col: null,
  workspaceId: "workspace-main",
  previewId: "tab-file",
};

function leafOf(state: LayoutState, tabId: string): string {
  const root = state.layoutsByTabId[tabId].root;
  if (root.type !== "leaf") throw new Error("expected a single leaf");
  return root.leafId;
}

describe("moveTabIntoPaneSplit", () => {
  it("lets a terminal split into a file tab's pane", () => {
    const state = createLayoutState([terminal, file], terminal.id);
    const next = moveTabIntoPaneSplit(state, terminal.id, file.id, leafOf(state, file.id), "horizontal");
    expect(next.tabs.map((tab) => tab.id)).toEqual([file.id]);
    expect(next.layoutsByTabId[file.id].root.type).toBe("split");
  });
});
