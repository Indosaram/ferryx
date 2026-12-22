import { expect, test } from "bun:test";

import { RATE, chirpStarts, chirpTrain, sentFault } from "./rd-mic-signal.mjs";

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
