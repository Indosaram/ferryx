// @vitest-environment node
import { describe, expect, it } from "vitest";

import { filterFuzzy, fuzzyScore } from "./fuzzy";

describe("fuzzyScore", () => {
  it("matches camelCase humps with merged non-overlapping ranges and outranks scattered hits", () => {
    const strong = fuzzyScore("cplt", "CommandPalette");
    expect(strong).not.toBeNull();
    expect(strong!.ranges).toEqual([[0, 1], [7, 8], [9, 10], [11, 12]]);
    for (const weak of ["accomplishment", "occupational thought", "acceptlist"]) {
      expect(fuzzyScore("cplt", weak)!.score).toBeLessThan(strong!.score);
    }
  });

  it("merges a consecutive run into one span and prefers prefix and word-boundary hits", () => {
    expect(fuzzyScore("shell", "feature shell")).toEqual({ score: expect.any(Number), ranges: [[8, 13]] });
    expect(fuzzyScore("theme", "Theme: Ocean")!.score).toBeGreaterThan(fuzzyScore("theme", "Cycle theme")!.score);
    expect(fuzzyScore("tab", "tab")!.score).toBeGreaterThan(fuzzyScore("tab", "xtxaxb")!.score);
  });

  it("is case-insensitive, ignores query whitespace and rejects out-of-order characters", () => {
    expect(fuzzyScore("CLOSE TAB", "Close active tab")!.ranges[0]).toEqual([0, 5]);
    expect(fuzzyScore("ba", "ab")).toBeNull();
    expect(fuzzyScore("abc", "ab")).toBeNull();
  });

  it("accepts alias hits with empty target ranges below an equal primary hit", () => {
    const alias = fuzzyScore("search", "feature", ["orca/ws/feature-search"]);
    expect(alias).toEqual({ score: expect.any(Number), ranges: [] });
    expect(alias!.score).toBeLessThan(fuzzyScore("search", "orca/ws/feature-search")!.score);
    expect(fuzzyScore("feat", "feature", ["feature"])!.ranges).toEqual([[0, 4]]);
  });

  it("treats a blank query as a match with no ranges", () => {
    expect(fuzzyScore("", "anything")).toEqual({ score: 0, ranges: [] });
    expect(fuzzyScore("   ", "anything")).toEqual({ score: 0, ranges: [] });
  });
});

describe("filterFuzzy", () => {
  it("returns every item in input order with empty ranges for an empty query", () => {
    const items = ["b", "a", "c"];
    expect(filterFuzzy(items, "", (item) => item)).toEqual([
      { item: "b", index: 0, score: 0, ranges: [] },
      { item: "a", index: 1, score: 0, ranges: [] },
      { item: "c", index: 2, score: 0, ranges: [] },
    ]);
  });

  it("ranks by score and breaks ties by original order", () => {
    const items = ["Cycle theme", "Change appearance", "Theme: Ocean", "Theme: Ocean"];
    expect(filterFuzzy(items, "theme", (item) => item).map((result) => result.index)).toEqual([2, 3, 0]);
  });

  it("filters through aliases", () => {
    const items = [{ name: "main", branch: "ws/main" }, { name: "feature", branch: "ws/feature-search" }];
    const results = filterFuzzy(items, "search", (item) => item.name, (item) => [item.branch]);
    expect(results.map((result) => result.item.name)).toEqual(["feature"]);
  });
});
