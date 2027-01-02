import { compileFuzzyQuery, matchCompiledTarget, type FuzzyRange } from "../fuzzy";
import type { PaletteFilteredItem, PaletteItem, PaletteScope, PaletteSection } from "./types";

export const PALETTE_SCOPE_PREFIXES: ReadonlyArray<{
  readonly scope: PaletteScope;
  readonly prefix: string;
  readonly label: string;
}> = [
  { scope: "all", prefix: "", label: "All" },
  { scope: "commands", prefix: ">", label: "Commands" },
  { scope: "settings", prefix: ",", label: "Settings" },
  { scope: "remote", prefix: "@", label: "Web & Remote" },
  { scope: "worktrees", prefix: "#", label: "Worktrees" },
];

const DEFAULT_BROWSE_SECTION_ORDER: readonly string[] = [
  "Needs Attention",
  "Recent",
  "Mail",
  "Worktrees",
  "Projects",
  "Sessions / Tabs",
  "Browser",
  "Remote Machines",
  "Workspace Actions",
  "Commands",
  "Settings",
];

const MAX_RECENT_ITEMS = 5;
const MAX_EMPTY_BROWSER_ITEMS = 6;
const MRU_SEARCH_BOOST = 1.5;
const ATTENTION_SEARCH_BOOST = 2.5;

export function parsePaletteQuery(raw: string): { scope: PaletteScope; query: string } {
  const trimmedStart = raw.trimStart();
  if (trimmedStart.startsWith(">")) return { scope: "commands", query: trimmedStart.slice(1).trim().toLowerCase() };
  if (trimmedStart.startsWith(",")) return { scope: "settings", query: trimmedStart.slice(1).trim().toLowerCase() };
  if (trimmedStart.startsWith("@")) return { scope: "remote", query: trimmedStart.slice(1).trim().toLowerCase() };
  if (trimmedStart.startsWith("#")) return { scope: "worktrees", query: trimmedStart.slice(1).trim().toLowerCase() };
  return { scope: "all", query: trimmedStart.trim().toLowerCase() };
}

export function matchesPaletteScope(item: PaletteItem, scope: PaletteScope): boolean {
  switch (scope) {
    case "all":
      return true;
    case "commands":
      return item.kind === "command" || item.kind === "mailCommand";
    case "settings":
      return item.kind === "setting";
    case "remote":
      return item.kind === "remoteMachine" || item.kind === "browserTab" || item.kind === "browserSpace";
    case "worktrees":
      return item.kind === "worktree" || item.kind === "project" || item.kind === "tab" || item.kind === "attention";
  }
}

export type BuildPaletteSectionsOptions = {
  readonly rawQuery: string;
  readonly mruKeys?: readonly string[];
  /** MRU keys of the targets on screen, excluded from Recent so Enter bounces to the previous target. */
  readonly activeKeys?: ReadonlySet<string>;
  /** When set, overrides the default empty-query section order (e.g. legacy compat or mode bias). */
  readonly browseSectionOrder?: readonly string[];
  /** Suppress Recent section extraction (used by legacy standalone callers with no MRU tracking). */
  readonly includeRecent?: boolean;
};

export function buildPaletteSections(
  items: readonly PaletteItem[],
  options: BuildPaletteSectionsOptions,
): PaletteSection[] {
  const { scope, query } = parsePaletteQuery(options.rawQuery);
  const mruKeys = options.mruKeys ?? [];
  const mruIndexByKey = new Map<string, number>();
  mruKeys.forEach((key, index) => {
    if (!mruIndexByKey.has(key)) mruIndexByKey.set(key, index);
  });

  const scoped = items.filter((item) => matchesPaletteScope(item, scope));

  if (query.length === 0) {
    return buildBrowseSections(scoped, {
      scope,
      mruIndexByKey,
      activeKeys: options.activeKeys,
      browseSectionOrder: options.browseSectionOrder ?? DEFAULT_BROWSE_SECTION_ORDER,
      includeRecent: options.includeRecent ?? mruKeys.length > 0,
    });
  }

  return buildSearchSections(scoped, query, mruIndexByKey);
}

function buildBrowseSections(
  items: readonly PaletteItem[],
  options: {
    scope: PaletteScope;
    mruIndexByKey: ReadonlyMap<string, number>;
    activeKeys: ReadonlySet<string> | undefined;
    browseSectionOrder: readonly string[];
    includeRecent: boolean;
  },
): PaletteSection[] {
  const { scope, mruIndexByKey, activeKeys, browseSectionOrder, includeRecent } = options;
  const visible = items.filter((item) => {
    if (item.enabled === false) return false;
    if (scope === "all" && item.hideWhenEmpty) return false;
    return true;
  });

  const recentIds = new Set<string>();
  const recentEntries: Array<{ item: PaletteItem; mruIndex: number }> = [];
  if (scope === "all" && includeRecent && mruIndexByKey.size > 0) {
    for (const item of visible) {
      if (!item.mruKey || item.kind === "attention") continue;
      if (activeKeys?.has(item.mruKey)) continue;
      const mruIndex = mruIndexByKey.get(item.mruKey);
      if (mruIndex !== undefined) recentEntries.push({ item, mruIndex });
    }
    recentEntries.sort((a, b) => a.mruIndex - b.mruIndex);
    recentEntries.splice(MAX_RECENT_ITEMS);
    for (const entry of recentEntries) recentIds.add(entry.item.id);
  }

  const buckets = new Map<string, PaletteFilteredItem[]>();
  const pushToBucket = (section: string, item: PaletteItem) => {
    let bucket = buckets.get(section);
    if (!bucket) {
      bucket = [];
      buckets.set(section, bucket);
    }
    bucket.push({ item, ranges: [], subtitleRanges: [], score: 0 });
  };

  for (const entry of recentEntries) {
    pushToBucket("Recent", entry.item);
  }

  let browserCount = 0;
  for (const item of visible) {
    if (recentIds.has(item.id)) continue;
    if (scope === "all" && item.kind === "browserTab") {
      if (browserCount >= MAX_EMPTY_BROWSER_ITEMS) continue;
      browserCount += 1;
    }
    pushToBucket(item.section, item);
  }

  const attentionBucket = buckets.get("Needs Attention");
  if (attentionBucket) {
    attentionBucket.sort((a, b) => (b.item.attentionRank ?? 0) - (a.item.attentionRank ?? 0));
  }

  const orderIndex = new Map<string, number>();
  browseSectionOrder.forEach((label, index) => orderIndex.set(label, index));

  return [...buckets.entries()]
    .filter(([, rows]) => rows.length > 0)
    .sort(([labelA], [labelB]) => {
      const idxA = orderIndex.get(labelA) ?? Number.MAX_SAFE_INTEGER;
      const idxB = orderIndex.get(labelB) ?? Number.MAX_SAFE_INTEGER;
      return idxA - idxB;
    })
    .map(([label, rows]) => ({
      id: sectionIdOf(label),
      label,
      items: rows,
    }));
}

function buildSearchSections(
  items: readonly PaletteItem[],
  query: string,
  mruIndexByKey: ReadonlyMap<string, number>,
): PaletteSection[] {
  const bySection = new Map<
    string,
    { bestEnabledScore: number; bestAnyScore: number; firstOrder: number; rows: Array<PaletteFilteredItem & { index: number }> }
  >();

  const compiledQuery = compileFuzzyQuery(query);
  const ALIAS_FACTOR = 0.8;

  for (let index = 0; index < items.length; index += 1) {
    const item = items[index]!;
    let best = matchCompiledTarget(compiledQuery, item.title);
    let subtitleHit: ReturnType<typeof matchCompiledTarget> = null;
    if (item.subtitle) {
      subtitleHit = matchCompiledTarget(compiledQuery, item.subtitle);
      if (subtitleHit && (!best || subtitleHit.score * ALIAS_FACTOR > best.score)) {
        best = { score: subtitleHit.score * ALIAS_FACTOR, ranges: [] };
      }
    }
    if (item.aliases) {
      for (let a = 0; a < item.aliases.length; a += 1) {
        const hit = matchCompiledTarget(compiledQuery, item.aliases[a]!);
        if (hit && (!best || hit.score * ALIAS_FACTOR > best.score)) {
          best = { score: hit.score * ALIAS_FACTOR, ranges: [] };
        }
      }
    }
    if (!best) continue;

    const subtitleRanges: FuzzyRange[] =
      best.ranges.length === 0 && subtitleHit ? subtitleHit.ranges : [];

    const enabled = item.enabled !== false;
    const mruIndex = item.mruKey ? mruIndexByKey.get(item.mruKey) : undefined;
    const mruBoost = enabled && mruIndex !== undefined
      ? MRU_SEARCH_BOOST * Math.max(0.2, 1 - mruIndex / 25)
      : 0;
    const attentionBoost = enabled && item.kind === "attention" ? ATTENTION_SEARCH_BOOST : 0;
    const score = best.score + mruBoost + attentionBoost;

    let group = bySection.get(item.section);
    if (!group) {
      group = {
        bestEnabledScore: Number.NEGATIVE_INFINITY,
        bestAnyScore: Number.NEGATIVE_INFINITY,
        firstOrder: index,
        rows: [],
      };
      bySection.set(item.section, group);
    }
    if (enabled && score > group.bestEnabledScore) group.bestEnabledScore = score;
    if (score > group.bestAnyScore) group.bestAnyScore = score;
    group.rows.push({ item, ranges: best.ranges, subtitleRanges, score, index });
  }

  return [...bySection.entries()]
    .map(([label, group]) => {
      group.rows.sort((a, b) => {
        const enabledDiff = Number(b.item.enabled !== false) - Number(a.item.enabled !== false);
        if (enabledDiff !== 0) return enabledDiff;
        if (b.score !== a.score) return b.score - a.score;
        return a.index - b.index;
      });
      return {
        label,
        bestEnabledScore: group.bestEnabledScore,
        bestAnyScore: group.bestAnyScore,
        firstOrder: group.firstOrder,
        items: group.rows.map(({ index: _index, ...rest }) => rest),
      };
    })
    .sort((a, b) => {
      const aHasEnabled = a.bestEnabledScore > Number.NEGATIVE_INFINITY;
      const bHasEnabled = b.bestEnabledScore > Number.NEGATIVE_INFINITY;
      if (aHasEnabled !== bHasEnabled) return aHasEnabled ? -1 : 1;
      if (b.bestEnabledScore !== a.bestEnabledScore) return b.bestEnabledScore - a.bestEnabledScore;
      if (b.bestAnyScore !== a.bestAnyScore) return b.bestAnyScore - a.bestAnyScore;
      return a.firstOrder - b.firstOrder;
    })
    .map(({ label, items: rows }) => ({
      id: sectionIdOf(label),
      label,
      items: rows,
    }));
}

function sectionIdOf(label: string): string {
  return label.toLowerCase().replace(/[^a-z0-9]+/g, "-").replace(/^-|-$/g, "") || "section";
}
