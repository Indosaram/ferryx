import { expect, test } from "bun:test";

import { RATE, chirpStarts, chirpTrain } from "./rd-mic-signal.mjs";

test("a click as the recording opens does not hide the chirps", () => {
  const signal = chirpTrain(5);
  signal.fill(3, 250, 530);

  const starts = chirpStarts(signal, 5);

  expect(starts.length).toBe(5);
  starts.forEach((start, k) => expect(Math.abs(start - (RATE / 2 + k * RATE))).toBeLessThan(RATE / 1000));
});
