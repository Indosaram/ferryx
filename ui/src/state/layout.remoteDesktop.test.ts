import { describe, expect, it } from "vitest";

import { isTerminalTab, type RemoteDesktopTab, type TerminalTab } from "../lib/types";
import { createLayoutState, defaultContentForTab, layoutReducer, normalizeLayout, toPaneContent } from "./layout";
import { moveTabIntoPaneSplit } from "./tabPaneDrop";

const rdTab: RemoteDesktopTab = { kind: "remoteDesktop", id: "rd", label: "Studio Mac", hostId: "host-1", sessionId: "" };
const terminal: TerminalTab = { id: "term", label: "shell", sessionId: "sess-1" };

describe("remoteDesktop pane content", () => {
  it("is not a terminal tab and owns no session", () => {
    expect(isTerminalTab(rdTab)).toBe(false);
    const layout = layoutReducer(createLayoutState([terminal], terminal.id), { type: "ADD_TAB", tab: rdTab });
    const paneLayout = layout.layoutsByTabId[rdTab.id];
    const leafId = paneLayout.activeLeafId!;
    expect(paneLayout.contentsByLeafId?.[leafId]).toEqual({ kind: "remoteDesktop", hostId: "host-1" });
    expect(paneLayout.sessionIdsByLeafId[leafId]).toBe("");
    expect(layout.activeTabId).toBe(rdTab.id);
    expect(layout.returnTabIdByTabId?.[rdTab.id]).toBe(terminal.id);
  });

  it("restores from raw persisted content and survives normalization", () => {
    expect(toPaneContent({ kind: "remoteDesktop", hostId: "host-2" })).toEqual({ kind: "remoteDesktop", hostId: "host-2" });
    expect(toPaneContent({ kind: "remoteDesktop" }, "fallback")).toEqual({ kind: "terminal", sessionId: "fallback" });
    expect(defaultContentForTab(rdTab)).toEqual({ kind: "remoteDesktop", hostId: "host-1" });
    const normalized = normalizeLayout(JSON.parse(JSON.stringify(createLayoutState([rdTab], rdTab.id))));
    const paneLayout = normalized.layoutsByTabId[rdTab.id];
    expect(paneLayout.contentsByLeafId?.[paneLayout.activeLeafId!]).toEqual({ kind: "remoteDesktop", hostId: "host-1" });
  });

  it("moves a remote desktop tab into a terminal pane and a terminal tab into a remote desktop pane", () => {
    const layout = createLayoutState([terminal, rdTab], terminal.id);
    const terminalLeaf = layout.layoutsByTabId[terminal.id].activeLeafId!;
    const rdLeaf = layout.layoutsByTabId[rdTab.id].activeLeafId!;

    // Remote desktop beside a terminal: the terminal tab keeps the merged split and the source
    // remote desktop tab is absorbed, so both panels stay alive under one tab.
    const rdBesideTerminal = moveTabIntoPaneSplit(layout, rdTab.id, terminal.id, terminalLeaf, "horizontal");
    expect(rdBesideTerminal.tabs.map((tab) => tab.id)).toEqual([terminal.id]);
    expect(rdBesideTerminal.activeTabId).toBe(terminal.id);
    const mergedTerminal = rdBesideTerminal.layoutsByTabId[terminal.id];
    expect(mergedTerminal.root.type).toBe("split");
    expect(Object.values(mergedTerminal.contentsByLeafId ?? {})).toEqual(
      expect.arrayContaining([
        { kind: "remoteDesktop", hostId: "host-1" },
        { kind: "terminal", sessionId: "sess-1" },
      ]),
    );
    expect(Object.values(mergedTerminal.sessionIdsByLeafId)).toEqual(expect.arrayContaining(["sess-1"]));

    // Terminal beside a remote desktop: the reverse direction lands the terminal leaf in the
    // remote desktop tab without dropping its session binding.
    const terminalBesideRd = moveTabIntoPaneSplit(layout, terminal.id, rdTab.id, rdLeaf, "horizontal");
    expect(terminalBesideRd.tabs.map((tab) => tab.id)).toEqual([rdTab.id]);
    expect(terminalBesideRd.activeTabId).toBe(rdTab.id);
    const mergedRd = terminalBesideRd.layoutsByTabId[rdTab.id];
    expect(mergedRd.root.type).toBe("split");
    expect(Object.values(mergedRd.contentsByLeafId ?? {})).toEqual(
      expect.arrayContaining([
        { kind: "remoteDesktop", hostId: "host-1" },
        { kind: "terminal", sessionId: "sess-1" },
      ]),
    );
    expect(Object.values(mergedRd.sessionIdsByLeafId)).toEqual(expect.arrayContaining(["sess-1"]));
  });
});
