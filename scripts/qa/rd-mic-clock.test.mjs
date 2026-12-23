import { expect, test } from "bun:test";

import { clockOffset, measureOffset, oneWay } from "./rd-mic-clock.mjs";
import { CLOCK_ECHO } from "./rd-mic-host.mjs";
import { verdict } from "./rd-mic-signal.mjs";

const MS = 1e6;
// Their clock is 1000 ms ahead; a request takes `out` ms and the answer `back` ms.
const exchange = (sent, out, back) => ({ sent: sent * MS, theirs: (sent + out + 1000) * MS, received: (sent + out + back) * MS });

test("the offset is bounded by the tightest exchanges, however lopsided", () => {
  const measured = clockOffset([exchange(0, 30, 2), exchange(100, 1, 40), exchange(200, 9, 9)]);

  expect(measured.offset).toBe(999.5 * MS);
  expect(measured.half).toBe(1.5 * MS);
});

test("this side of an exchange is on the same clock as the stampers", async () => {
  const measured = await measureOffset(["python3", "-u", "-c", CLOCK_ECHO], 50);

  // One machine, one monotonic clock: whatever offset is found lies within its own bounds.
  expect(Math.abs(measured.offset)).toBeLessThanOrEqual(measured.half + 1);
  // And the bounds are those of a local pipe, not the distance between two unrelated clocks.
  expect(measured.half).toBeLessThan(50 * MS);
});

test("exchanges whose bounds cross give no offset", () => {
  expect(clockOffset([exchange(0, 1, 1), { sent: 100 * MS, theirs: 1200 * MS, received: 102 * MS }])).toBeNull();
});

// Host clock 1000 ms ahead and gaining 1 ms a second; each chirp is heard 40 ms after it was said.
const clocks = ({ period = 2, half = 0.5 } = {}) => {
  const ahead = (at) => (1000 + at / 1000) * MS;
  const said = [1, 2, 3].map((second) => second * 48_000);
  return {
    said,
    heard: said.map((index) => index + 0.04 * 48_000),
    viewer: [{ frames: 1e9, start: (period / 2) * MS, period: period * MS }],
    host: [{ frames: 1e9, start: ahead(0) + (period / 2) * MS, period: period * MS }],
    before: { at: 0, offset: ahead(0), half: half * MS },
    // The host's sample clock stays on its own monotonic clock, so the drift is in the offset only.
    after: { at: 10_000 * MS, offset: ahead(10_000), half: half * MS },
  };
};

test("one-way latency corrects the drift and adds up its uncertainty", () => {
  const measured = oneWay(clocks());

  // 40 ms in samples, less what the offset moved by the time each chirp was said.
  expect(measured.values.map((ms) => Math.round(ms))).toEqual([39, 38, 37]);
  expect(measured.uncertainty_ms).toBeCloseTo(2.5);
  expect(measured.verified).toBe(true);
});

test("a long recorder period leaves the figure unverified", () => {
  expect(oneWay(clocks({ period: 10 })).verified).toBe(false);
});

test("a recording that lost a chirp measures nothing", () => {
  const input = clocks();
  expect(oneWay({ ...input, heard: input.heard.slice(1) })).toBeNull();
});

const run = (over) => verdict({
  passes: [{ name: "latency", count: 60, arrived: 60, fault: null, agrees: true, uncertaintyMs: 4 }],
  speech: null, directPath: true, p50: 30, p95: 50, ...over,
});

test.each([
  [{ p50: 37 }],
  [{ p95: 67 }],
])("uncertainty counts against the latency target (%o)", (over) => {
  expect(run(over).target.met).toBe(false);
});

test("a figure inside the target with its uncertainty passes", () => {
  expect(run({ p50: 36, p95: 66 }).failures).toEqual([]);
});
