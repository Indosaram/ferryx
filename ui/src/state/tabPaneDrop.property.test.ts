import * as fc from "fast-check";
import { describe, expect, it } from "vitest";

import {
  createTerminalPaneContent,
  type LayoutState,
  type PaneContent,
  type TabPaneLayout,
  type TerminalTab,
} from "../lib/types";
import { collectLeafIds, createLeafNode, splitLeaf, type PaneDirection, type PaneNode } from "./paneTree";
import { moveTabIntoPaneSplit } from "./tabPaneDrop";

const fcSeed = process.env.FC_SEED ? Number(process.env.FC_SEED) : undefined;
const fcOptions = (numRuns: number): fc.Parameters<unknown> =>
  fcSeed !== undefined && Number.isFinite(fcSeed) ? { seed: fcSeed, numRuns } : { numRuns };

function buildTabLayout(leafIds: string[], sessionPrefix: string): TabPaneLayout {
  let root: PaneNode = createLeafNode(leafIds[0]);
  for (let i = 1; i < leafIds.length; i += 1) {
    const dir: PaneDirection = i % 2 === 0 ? "horizontal" : "vertical";
    root = splitLeaf(root, leafIds[0], leafIds[i], dir, "second", 0.5);
  }
  const sessionIdsByLeafId: Record<string, string> = {};
  const contentsByLeafId: Record<string, PaneContent> = {};
  for (let i = 0; i < leafIds.length; i += 1) {
    const leafId = leafIds[i];
    const sessionId = `${sessionPrefix}:s${i}`;
    sessionIdsByLeafId[leafId] = sessionId;
    contentsByLeafId[leafId] = createTerminalPaneContent(sessionId);
  }
  return {
    root,
    activeLeafId: leafIds[0],
    expandedLeafId: null,
    sessionIdsByLeafId,
    contentsByLeafId,
  };
}

const collidingLeafPoolArb = fc.uniqueArray(
  fc.constantFrom("leaf-init", "leaf-a", "leaf-b", "leaf-c", "leaf-d", "leaf-e"),
  { minLength: 1, maxLength: 5 },
);

const directionArb = fc.constantFrom<PaneDirection>("horizontal", "vertical");
const positionArb = fc.constantFrom<"first" | "second">("first", "second");
const ratioArb = fc.oneof(
  fc.double({ min: -5, max: 5, noNaN: false, noDefaultInfinity: false }),
  fc.constant(Number.NaN),
  fc.constant(Number.POSITIVE_INFINITY),
);

describe("tabPaneDrop property tests", () => {
  it("preserves 1:1 session mapping and loses zero leaves even when source and target leafIds collide", () => {
    return fc.assert(
      fc.property(
        collidingLeafPoolArb,
        collidingLeafPoolArb,
        fc.nat(16),
        directionArb,
        positionArb,
        ratioArb,
        (sourceLeafIds, targetLeafIds, targetLeafIdx, direction, position, ratio) => {
          const sourceLayout = buildTabLayout(sourceLeafIds, "src");
          const targetLayout = buildTabLayout(targetLeafIds, "tgt");
          const targetLeafId = targetLeafIds[targetLeafIdx % targetLeafIds.length];

          const sourceTab: TerminalTab = { id: "tab-src", label: "Source", sessionId: "src:s0" };
          const targetTab: TerminalTab = { id: "tab-tgt", label: "Target", sessionId: "tgt:s0" };

          const input: LayoutState = {
            tabs: [sourceTab, targetTab],
            activeTabId: "tab-src",
            focusedGroupId: "group-1",
            tabGroups: {
              "group-1": { id: "group-1", tabIds: ["tab-src", "tab-tgt"], activeTabId: "tab-src" },
            },
            tabGroupLayout: { type: "group", groupId: "group-1" },
            layoutsByTabId: {
              "tab-src": sourceLayout,
              "tab-tgt": targetLayout,
            },
          };

          const expectedSessions = [
            ...Object.values(sourceLayout.sessionIdsByLeafId),
            ...Object.values(targetLayout.sessionIdsByLeafId),
          ];

          const next = moveTabIntoPaneSplit(
            input,
            "tab-src",
            "tab-tgt",
            targetLeafId,
            direction,
            position,
            ratio,
          );

          // Source tab is merged away into target tab.
          expect(next.tabs.map((t) => t.id)).toEqual(["tab-tgt"]);
          expect(next.layoutsByTabId["tab-src"]).toBeUndefined();

          const merged = next.layoutsByTabId["tab-tgt"];
          expect(merged).toBeDefined();

          // Zero lost leaves and every leafId is unique.
          const mergedLeafIds = collectLeafIds(merged.root);
          expect(mergedLeafIds.length).toBe(sourceLeafIds.length + targetLeafIds.length);
          expect(new Set(mergedLeafIds).size).toBe(mergedLeafIds.length);

          // 1:1 leaf -> session mapping preservation.
          const actualSessions = mergedLeafIds.map((id) => merged.sessionIdsByLeafId[id]);
          expect(actualSessions.every((s) => typeof s === "string" && s.length > 0)).toBe(true);
          expect(new Set(actualSessions).size).toBe(expectedSessions.length);
          expect(actualSessions.sort()).toEqual([...expectedSessions].sort());

          // Every merged leaf keeps its corresponding content object.
          for (const leafId of mergedLeafIds) {
            const content = merged.contentsByLeafId?.[leafId];
            expect(content).toBeDefined();
            expect(content?.kind).toBe("terminal");
            if (content?.kind === "terminal") {
              expect(content.sessionId).toBe(merged.sessionIdsByLeafId[leafId]);
            }
          }
        },
      ),
      fcOptions(200),
    );
  });

  it("treats self-drop as a no-op preserving every leaf and session", () => {
    return fc.assert(
      fc.property(collidingLeafPoolArb, directionArb, positionArb, (leafIds, direction, position) => {
        const layout = buildTabLayout(leafIds, "self");
        const tab: TerminalTab = { id: "tab-only", label: "Only", sessionId: "self:s0" };
        const input: LayoutState = {
          tabs: [tab],
          activeTabId: "tab-only",
          focusedGroupId: "group-1",
          tabGroups: {
            "group-1": { id: "group-1", tabIds: ["tab-only"], activeTabId: "tab-only" },
          },
          tabGroupLayout: { type: "group", groupId: "group-1" },
          layoutsByTabId: { "tab-only": layout },
        };

        const next = moveTabIntoPaneSplit(input, "tab-only", "tab-only", leafIds[0], direction, position);
        expect(next).toEqual(input);
      }),
      fcOptions(100),
    );
  });
});
