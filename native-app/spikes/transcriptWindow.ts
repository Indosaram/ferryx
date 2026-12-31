import { rowText, type Row } from "./transcript";

export const SEED = 10_000;
const PAGE = 50;
/** Rows held in memory; the rest is paged in again when it is wanted. */
export const RETAINED = 2_000;
/** Rows are dropped about this many at a time, so that most appends only append. */
export const LIMIT = RETAINED + 200;
/** The same two bounds on the text held, for rows longer than usual: a real agent row can be very long. */
export const RETAINED_CHARS = 400_000;
export const LIMIT_CHARS = RETAINED_CHARS + 40_000;
/** However long they are, this many rows stay, so that a page just loaded and the one being read are both held. */
const MIN_ROWS = 2 * PAGE;
/** Feed ticks between one new row and the next; every other tick shows more of the newest row. */
export const TICKS_PER_ROW = 40;

export const newestAt = (ticks: number) => SEED - 1 + Math.floor(ticks / TICKS_PER_ROW);

/**
 * The text of any row after `ticks`, so that a dropped row comes back as it was. A streamed row ends up as long
 * as any other row, so the text held does not grow just because streamed rows replace older ones.
 */
export function textAt(n: number, ticks: number): string {
  const text = rowText(n);
  if (n < newestAt(ticks)) return text;
  return text.slice(0, Math.ceil((text.length * ((ticks % TICKS_PER_ROW) + 1)) / TICKS_PER_ROW));
}

const page = (from: number, to: number, ticks: number): Row[] =>
  Array.from({ length: to - from + 1 }, (_, i) => ({ id: String(from + i), text: textAt(from + i, ticks) }));

const charsIn = (rows: Row[]) => rows.reduce((sum, row) => sum + row.text.length, 0);
const full = (rows: Row[]) => rows.length >= LIMIT || charsIn(rows) >= LIMIT_CHARS;
const over = (rows: Row[]) => rows.length > LIMIT || charsIn(rows) > LIMIT_CHARS;

/** The rows next to one end of the window that fit within both bounds. */
function keep(rows: Row[], end: "oldest" | "newest"): Row[] {
  let count = 0;
  let chars = 0;
  while (count < Math.min(rows.length, RETAINED)) {
    chars += rows[end === "oldest" ? count : rows.length - 1 - count]!.text.length;
    if (chars > RETAINED_CHARS && count >= MIN_ROWS) break;
    count++;
  }
  return end === "oldest" ? rows.slice(0, count) : rows.slice(-count);
}

export const latestWindow = (ticks: number) => page(newestAt(ticks) - RETAINED + 1, newestAt(ticks), ticks);

/**
 * A new row arrived. A reader following the end gets it and loses the oldest rows. A reader elsewhere loses
 * nothing: once the window is full it stays as it is, and `newer` pages the missed rows in.
 */
export function advance(rows: Row[], ticks: number, following: boolean): Row[] {
  const newest = newestAt(ticks);
  if (Number(rows.at(-1)!.id) !== newest - 1) return rows;
  const finished = [...rows.slice(0, -1), ...page(newest - 1, newest - 1, ticks)];
  if (!following && full(rows)) return finished;
  const next = [...finished, ...page(newest, newest, ticks)];
  return following && over(next) ? keep(next, "newest") : next;
}

/**
 * A page of older rows. A reader at the top loses the far end of a full window; a page nobody asked for is
 * refused by a full window unless the reader follows the end, where the next new row drops it again.
 */
export function older(rows: Row[], ticks: number, reader: "top" | "following" | "elsewhere"): Row[] {
  const first = Number(rows[0]!.id);
  const next = [...page(first - PAGE, first - 1, ticks), ...rows];
  if (!over(next) || reader === "following") return next;
  return reader === "top" ? keep(next, "oldest") : rows;
}

/** The page after the window, for a reader who reached its end while newer rows exist. */
export function newer(rows: Row[], ticks: number): Row[] {
  const last = Number(rows.at(-1)!.id);
  const newest = newestAt(ticks);
  if (last >= newest) return rows;
  const next = [...rows, ...page(last + 1, Math.min(newest, last + PAGE), ticks)];
  return over(next) ? keep(next, "newest") : next;
}
