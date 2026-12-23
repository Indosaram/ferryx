import { expect, test } from "bun:test";

import { RATE, chirpStarts, chirpTrain, sentFault, verdict } from "./rd-mic-signal.mjs";

test("a click as the recording opens does not hide the chirps", () => {
  const signal = chirpTrain(5);
  signal.fill(3, 250, 530);

  const starts = chirpStarts(signal, 5);

  expect(starts.length).toBe(5);
  starts.forEach((start, k) => expect(Math.abs(start - (RATE / 2 + k * RATE))).toBeLessThan(RATE / 1000));
});

/** The sent channel as the testbed records it: each chirp, then its echo 180 ms later at half level. */
function withEcho(train) {
  const out = Float32Array.from(train);
  for (let i = 0.18 * RATE; i < out.length; i += 1) out[i] += 0.5 * train[i - 0.18 * RATE];
  return out;
}

test("audio skipped by the recording does not move the measurement onto the echo", () => {
  const train = chirpTrain(5);
  const cut = 0.128 * RATE;
  const skipped = Float32Array.from([...train.subarray(0, RATE), ...train.subarray(RATE + cut)]);
  const signal = withEcho(skipped);

  const starts = chirpStarts(signal, 5);

  expect(starts.length).toBe(5);
  starts.forEach((start, k) => expect(Math.abs(start - (RATE / 2 + k * RATE - (k ? cut : 0)))).toBeLessThan(RATE / 1000));
  expect(sentFault(signal, 5)).toBeNull();
});

test("a sent chirp replaced by its echo is reported as a testbed fault", () => {
  const signal = withEcho(chirpTrain(5));
  signal.fill(0, 2.5 * RATE, 2.6 * RATE);

  expect(sentFault(signal, 5)).toContain("1 of 5");
});

const clean = { name: "latency", count: 60, arrived: 60, fault: null, holes: { holes: 0, chirps: 0 } };
const good = { passes: [clean], speech: { sentDb: -21, receivedDb: -22 }, directPath: true, p50: 39, p95: 69 };
const judge = (change) => verdict({ ...good, ...change }).failures;

test("a good direct pass succeeds", () => {
  expect(verdict(good)).toEqual({ failures: [], target: { p50: 40, p95: 70, met: true } });
});

test("a relay pass has no latency target", () => {
  expect(verdict({ ...good, directPath: false, p50: 90, p95: 120 })).toEqual({ failures: [], target: null });
});

test("speech more than 10 dB low fails the run", () => {
  expect(judge({ speech: { sentDb: -21, receivedDb: -31.5 } })).toHaveLength(1);
  expect(judge({ speech: { sentDb: -21, receivedDb: -31 } })).toEqual([]);
});

test.each([
  ["p50", { p50: 41 }],
  ["p95", { p95: 71 }],
  ["an unmeasured figure", { p50: null, p95: null }],
])("a missed direct-path target fails the run: %s", (_, change) => {
  expect(judge(change)).toHaveLength(1);
});

test("a testbed fault fails the run", () => {
  expect(judge({ passes: [{ ...clean, fault: "an echo" }] })).toHaveLength(1);
});

test.each([
  ["latency", 60, 57],
  ["impaired", 30, 27],
])("too few chirps fail the %s pass", (name, count, least) => {
  const pass = { ...clean, name, count };
  expect(judge({ passes: [{ ...pass, arrived: least }] })).toEqual([]);
  expect(judge({ passes: [{ ...pass, arrived: least - 1 }] })).toEqual([`${name}: only ${least - 1} of ${count} chirps arrived`]);
});

test("a silent hole fails a clean pass but not the netem pass", () => {
  const holed = { ...clean, holes: { holes: 2, chirps: 2 } };
  expect(judge({ passes: [holed] })).toHaveLength(1);
  expect(judge({ passes: [clean, { ...holed, name: "impaired" }] })).toEqual([]);
});
