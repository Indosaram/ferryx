// Stable row order for the supervisor panel's session lists. Rows sit in blocking-first rank
// bands (blocking > failed > unread > working > seen, the panel's GLYPH_RANK); inside a band a
// row keeps the position it was committed at, so activity and timestamp changes recolour its
// badge and rewrite its preview without moving it. Only a deliberate user action (panel open,
// filter switch, "Sort by latest", releasing an interaction hold) calls `commitReorder` and
// re-sorts to the natural priority order. Pure: no clocks, no I/O.

export type RankBand = "blocking" | "failed" | "unread" | "working" | "seen";

/** Top to bottom. */
export const RANK_BANDS: readonly RankBand[] = ["blocking", "failed", "unread", "working", "seen"];

export interface HoldItem {
  readonly key: string;
  readonly band: RankBand;
}

/** The committed order of every band. */
export type HoldOrder = Readonly<Record<RankBand, readonly string[]>>;

function emptyBands(): Record<RankBand, string[]> {
  return { blocking: [], failed: [], unread: [], working: [], seen: [] };
}

export const EMPTY_HOLD_ORDER: HoldOrder = emptyBands();

/**
 * The natural order: each band takes its items in the order given (the caller passes them in
 * natural priority order, most urgent and most recent first).
 */
export function commitReorder(items: readonly HoldItem[]): HoldOrder {
  const bands = emptyBands();
  const seen = new Set<string>();
  for (const item of items) {
    if (seen.has(item.key)) continue;
    seen.add(item.key);
    bands[item.band].push(item.key);
  }
  return bands;
}

/**
 * Folds fresh items into a committed order without moving any row inside its band: a key that
 * stays in its band keeps its slot, a key that left the list drops out, and a key that is new
 * to a band (new arrival, or a band change) goes to that band's tail. Returns `order` itself
 * when nothing changed, so callers can compare by reference.
 */
export function reconcileHoldOrder(order: HoldOrder, items: readonly HoldItem[]): HoldOrder {
  const bandOf = new Map<string, RankBand>();
  for (const item of items) if (!bandOf.has(item.key)) bandOf.set(item.key, item.band);
  const next = emptyBands();
  const placed = new Set<string>();
  for (const band of RANK_BANDS) {
    for (const key of order[band]) {
      if (bandOf.get(key) === band) {
        next[band].push(key);
        placed.add(key);
      }
    }
  }
  for (const item of items) {
    if (placed.has(item.key)) continue;
    placed.add(item.key);
    next[item.band].push(item.key);
  }
  const same = RANK_BANDS.every(
    (band) => next[band].length === order[band].length && next[band].every((key, index) => order[band][index] === key),
  );
  return same ? order : next;
}

/** Every committed key, top to bottom. */
export function orderedKeys(order: HoldOrder): string[] {
  return RANK_BANDS.flatMap((band) => order[band]);
}

export interface HoldSnapshot {
  /** The rows on screen when the hold began, top to bottom. */
  readonly frozen: readonly string[];
  /** What the list would show now (hold order, every band). */
  readonly live: readonly HoldItem[];
  /** A deep-link target that must be on screen even while the list is held. */
  readonly revealKey?: string | null;
}

export interface FrozenList {
  /** The rows to render, top to bottom. */
  readonly keys: readonly string[];
  /** New blocking arrivals the hold keeps off the list; shown in a pinned, non-shifting banner. */
  readonly pendingUrgentCount: number;
  /** The deep-link target to scroll into view, when it is on the list. */
  readonly revealKey: string | null;
}

/**
 * While `held` (pointer over the list, or a finger touching or scrolling it) both row order and
 * row membership stay exactly as they were: no row vanishes or jumps under the cursor or finger.
 * New blocking items are counted in `pendingUrgentCount` instead of being inserted. The one
 * exception is a deep-link target: it bypasses the hold and is appended below the frozen rows,
 * so a tapped alert always has a row to land on. Releasing the hold shows `live` as is.
 */
export function freezeListMembership(snapshot: HoldSnapshot, held: boolean): FrozenList {
  const reveal = snapshot.revealKey ?? null;
  const liveKeys = snapshot.live.map((item) => item.key);
  if (!held) {
    return { keys: liveKeys, pendingUrgentCount: 0, revealKey: reveal !== null && liveKeys.includes(reveal) ? reveal : null };
  }
  const frozen = new Set(snapshot.frozen);
  const pendingUrgentCount = snapshot.live.filter(
    (item) => item.band === "blocking" && !frozen.has(item.key) && item.key !== reveal,
  ).length;
  const keys = [...snapshot.frozen];
  const revealable = reveal !== null && (frozen.has(reveal) || liveKeys.includes(reveal));
  if (reveal !== null && revealable && !frozen.has(reveal)) keys.push(reveal);
  return { keys, pendingUrgentCount, revealKey: revealable ? reveal : null };
}
