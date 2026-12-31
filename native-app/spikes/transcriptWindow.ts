import { rowText, type Row } from "./transcript";

export const SEED = 10_000;
const PAGE = 50;
/** Rows held in memory; the rest is paged in again when it is wanted. */
export const RETAINED = 2_000;
/** Rows are dropped about this many at a time, so that most appends only append. */
export const LIMIT = RETAINED + 200;
/** Feed ticks between one new row and the next; every other tick adds a token to the newest row. */
export const TICKS_PER_ROW = 40;

export const newestAt = (ticks: number) => SEED - 1 + Math.floor(ticks / TICKS_PER_ROW);

/** The text of any row after `ticks`, so that a dropped row comes back as it was. */
export function textAt(n: number, ticks: number): string {
  const tokens = n < SEED - 1 ? 0 : n < newestAt(ticks) ? TICKS_PER_ROW - 1 : ticks % TICKS_PER_ROW;
  return rowText(n) + Array.from({ length: tokens }, (_, i) => ` token${i + 1}`).join("");
}

const page = (from: number, to: number, ticks: number): Row[] =>
  Array.from({ length: to - from + 1 }, (_, i) => ({ id: String(from + i), text: textAt(from + i, ticks) }));

export const latestWindow = (ticks: number) => page(newestAt(ticks) - RETAINED + 1, newestAt(ticks), ticks);

/**
 * A new row arrived. A reader following the end gets it and loses the oldest rows. A reader elsewhere loses
 * nothing: once the window is full it stays as it is, and `newer` pages the missed rows in.
 */
export function advance(rows: Row[], ticks: number, following: boolean): Row[] {
  const newest = newestAt(ticks);
  if (Number(rows.at(-1)!.id) !== newest - 1) return rows;
  const finished = [...rows.slice(0, -1), ...page(newest - 1, newest - 1, ticks)];
  if (!following && rows.length >= LIMIT) return finished;
  const next = [...finished, ...page(newest, newest, ticks)];
  return following && next.length > LIMIT ? next.slice(-RETAINED) : next;
}

/**
 * A page of older rows. A reader at the top loses the far end of a full window; a page nobody asked for is
 * refused by a full window unless the reader follows the end, where the next new row drops it again.
 */
export function older(rows: Row[], ticks: number, reader: "top" | "following" | "elsewhere"): Row[] {
  if (reader === "elsewhere" && rows.length + PAGE > LIMIT) return rows;
  const first = Number(rows[0]!.id);
  const next = [...page(first - PAGE, first - 1, ticks), ...rows];
  return reader === "top" && next.length > LIMIT ? next.slice(0, RETAINED) : next;
}

/** The page after the window, for a reader who reached its end while newer rows exist. */
export function newer(rows: Row[], ticks: number): Row[] {
  const last = Number(rows.at(-1)!.id);
  const newest = newestAt(ticks);
  if (last >= newest) return rows;
  const next = [...rows, ...page(last + 1, Math.min(newest, last + PAGE), ticks)];
  return next.length > LIMIT ? next.slice(-RETAINED) : next;
}
