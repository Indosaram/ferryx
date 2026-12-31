import { rowText, type Row } from "./transcript";
import {
  advance,
  latestWindow,
  LIMIT,
  LIMIT_CHARS,
  newer,
  newestAt,
  older,
  SEED,
  textAt,
  TICKS_PER_ROW,
} from "./transcriptWindow";

const ids = (rows: Row[]) => rows.map(row => Number(row.id));
const expectContiguous = (rows: Row[]) => expect(ids(rows)).toEqual(ids(rows).map((_, i) => Number(rows[0]!.id) + i));

/** Feeds `count` new rows, as the screen does at every row boundary. */
function feed(rows: Row[], from: number, count: number, following: boolean) {
  let ticks = from;
  for (let i = 0; i < count; i++) {
    ticks += TICKS_PER_ROW;
    rows = advance(rows, ticks, following);
  }
  return { rows, ticks };
}

/** Pages forward to the newest row, failing instead of looping forever when a page adds nothing. */
function catchUp(rows: Row[], ticks: number, check: (rows: Row[]) => void = () => {}) {
  while (Number(rows.at(-1)!.id) < newestAt(ticks)) {
    const next = newer(rows, ticks);
    expect(Number(next.at(-1)!.id)).toBeGreaterThan(Number(rows.at(-1)!.id));
    rows = next;
    check(rows);
  }
  return rows;
}

test("following the end keeps the newest rows and a bounded window", () => {
  const { rows, ticks } = feed(latestWindow(0), 0, 500, true);
  expect(rows.length).toBeLessThanOrEqual(LIMIT);
  expect(Number(rows.at(-1)!.id)).toBe(newestAt(ticks));
  expectContiguous(rows);
});

test("new rows never drop what a reader of older rows is looking at", () => {
  let held = latestWindow(0);
  for (let i = 0; i < 4; i++) held = older(held, 0, "top");
  expect(held).toHaveLength(LIMIT);
  const first = held[0]!.id;
  const { rows, ticks } = feed(held, 0, 500, false);
  expect(rows[0]!.id).toBe(first);
  expect(rows.length).toBeLessThanOrEqual(LIMIT);
  expect(older(rows, ticks, "elsewhere")).toBe(rows);
  expectContiguous(rows);
});

test("older pages past the window load in order and newer pages lead back to the newest row", () => {
  let rows = latestWindow(0);
  while (Number(rows[0]!.id) > SEED - 5000) {
    rows = older(rows, 0, "top");
    expect(rows.length).toBeLessThanOrEqual(LIMIT);
    expectContiguous(rows);
  }
  const { ticks } = feed(rows, 0, 30, false);
  rows = catchUp(rows, ticks, next => {
    expect(next.length).toBeLessThanOrEqual(LIMIT);
    expectContiguous(next);
  });
  expect(rows.at(-1)!.text).toBe(textAt(newestAt(ticks), ticks));
});

test("a row dropped from the window comes back with what was streamed into it", () => {
  const { rows, ticks } = feed(latestWindow(0), 0, 3, true);
  const streamed = rows.at(-2)!;
  expect(streamed.text).toBe(rowText(Number(streamed.id)));
  let paged = rows;
  for (let i = 0; i < 60; i++) paged = older(paged, ticks, "top");
  expect(paged.some(row => row.id === streamed.id)).toBe(false);
  paged = catchUp(paged, ticks);
  expect(paged.find(row => row.id === streamed.id)).toEqual(streamed);
});

test("the row being streamed is finished in place when a full window cannot take the next one", () => {
  let rows = latestWindow(0);
  while (rows.length + 50 <= LIMIT) rows = older(rows, 0, "elsewhere");
  const next = advance(rows, TICKS_PER_ROW, false);
  expect(next).toHaveLength(rows.length);
  expect(next.at(-1)!.text).toBe(textAt(SEED - 1, TICKS_PER_ROW));
});

test("a streamed row ends up as long as the same row read from history", () => {
  const n = newestAt(TICKS_PER_ROW);
  expect(textAt(n, TICKS_PER_ROW).length).toBeLessThan(textAt(n, 2 * TICKS_PER_ROW - 1).length);
  expect(textAt(n, 2 * TICKS_PER_ROW - 1)).toBe(rowText(n));
  expect(textAt(n, 2 * TICKS_PER_ROW)).toBe(rowText(n));
});

test("long rows are bounded by the text they hold, at whichever end the reader is not", () => {
  const long = latestWindow(0).map(row => ({ ...row, text: "x".repeat(2_000) }));
  const chars = (rows: Row[]) => rows.reduce((sum, row) => sum + row.text.length, 0);

  const followed = advance(long, TICKS_PER_ROW, true);
  expect(chars(followed)).toBeLessThanOrEqual(LIMIT_CHARS);
  expect(Number(followed.at(-1)!.id)).toBe(newestAt(TICKS_PER_ROW));
  expectContiguous(followed);

  const readingUp = older(long, 0, "top");
  expect(chars(readingUp)).toBeLessThanOrEqual(LIMIT_CHARS);
  expect(Number(readingUp[0]!.id)).toBe(Number(long[0]!.id) - 50);
  expectContiguous(readingUp);

  expect(older(long, 0, "elsewhere")).toBe(long);
  expect(advance(long, TICKS_PER_ROW, false)).toHaveLength(long.length);
});
