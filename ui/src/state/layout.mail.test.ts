import { describe, expect, it } from "vitest";

import { isTerminalTab, type MailTab, type TerminalTab } from "../lib/types";
import { createLayoutState, defaultContentForTab, layoutReducer, normalizeLayout, toPaneContent } from "./layout";
import { moveTabIntoPaneSplit } from "./tabPaneDrop";

const mailTab: MailTab = { kind: "mail", id: "mail", label: "Mail", sessionId: "" };
const terminal: TerminalTab = { id: "term", label: "shell", sessionId: "sess-1" };

describe("mail pane content", () => {
  it("is not a terminal tab and owns no session", () => {
    expect(isTerminalTab(mailTab)).toBe(false);
    const layout = layoutReducer(createLayoutState([terminal], terminal.id), { type: "ADD_TAB", tab: mailTab });
    const paneLayout = layout.layoutsByTabId[mailTab.id];
    const leafId = paneLayout.activeLeafId!;
    expect(paneLayout.contentsByLeafId?.[leafId]).toEqual({ kind: "mail" });
    expect(paneLayout.sessionIdsByLeafId[leafId]).toBe("");
    expect(layout.activeTabId).toBe(mailTab.id);
    expect(layout.returnTabIdByTabId?.[mailTab.id]).toBe(terminal.id);
  });

  it("restores from raw persisted content and survives normalization", () => {
    expect(toPaneContent({ kind: "mail" })).toEqual({ kind: "mail" });
    expect(defaultContentForTab(mailTab)).toEqual({ kind: "mail" });
    const normalized = normalizeLayout(JSON.parse(JSON.stringify(createLayoutState([mailTab], mailTab.id))));
    const paneLayout = normalized.layoutsByTabId[mailTab.id];
    expect(paneLayout.contentsByLeafId?.[paneLayout.activeLeafId!]).toEqual({ kind: "mail" });
  });

  it("splits beside a terminal without dropping the terminal's session", () => {
    const layout = createLayoutState([terminal, mailTab], terminal.id);
    const terminalLeaf = layout.layoutsByTabId[terminal.id].activeLeafId!;
    const merged = moveTabIntoPaneSplit(layout, mailTab.id, terminal.id, terminalLeaf, "horizontal");
    expect(merged.tabs.map((tab) => tab.id)).toEqual([terminal.id]);
    const paneLayout = merged.layoutsByTabId[terminal.id];
    expect(paneLayout.root.type).toBe("split");
    expect(Object.values(paneLayout.contentsByLeafId ?? {})).toEqual(
      expect.arrayContaining([{ kind: "mail" }, { kind: "terminal", sessionId: "sess-1" }]),
    );
    expect(Object.values(paneLayout.sessionIdsByLeafId)).toEqual(expect.arrayContaining(["sess-1"]));
  });
});
