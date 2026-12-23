// One-way latency between two machines that share no clock.

import { RATE, percentile } from "./rd-mic-signal.mjs";

/** Above this the figure cannot decide anything, and the latency stays unverified. */
export const MAX_UNCERTAINTY_MS = 5;

/**
 * The other clock minus this one, from exchanges `{ sent, theirs, received }` in nanoseconds.
 * The answer was made between sending and receiving, so each exchange bounds the offset on both
 * sides, whatever the split between the two directions; the tightest bounds win.
 */
export function clockOffset(exchanges) {
  if (exchanges.length === 0) return null;
  const low = Math.max(...exchanges.map(({ theirs, received }) => theirs - received));
  const high = Math.min(...exchanges.map(({ sent, theirs }) => theirs - sent));
  // Crossed bounds: a clock drifted measurably within the batch, which this does not model.
  if (low > high) return null;
  const at = exchanges.reduce((sum, { sent }) => sum + sent / exchanges.length, 0);
  return { at, offset: (low + high) / 2, half: (high - low) / 2 };
}

/** When the sample at `index` was captured, and how far that can be off either way. */
function capturedAt(windows, index) {
  const window = windows.find(({ frames }) => frames > index) ?? windows.at(-1);
  // Late by at most one period: take the middle and carry half a period as the uncertainty.
  return window.start + (index * 1e9) / RATE - window.period / 2;
}

/**
 * The latency of each chirp from its sample position in the viewer's and the host's recording,
 * each tied to its own machine's clock, with the two clock measurements that bracket the pass.
 * Null when any part is missing or the recordings do not hold the same chirps.
 */
export function oneWay({ said, heard, viewer, host, before, after }) {
  if (!before || !after || !viewer.length || !host.length || said.length === 0 || said.length !== heard.length) return null;
  const drift = (after.offset - before.offset) / (after.at - before.at);
  const values = said.map((index, k) => {
    const sent = capturedAt(viewer, index);
    return (capturedAt(host, heard[k]) - sent - (before.offset + drift * (sent - before.at))) / 1e6;
  });
  const clock = Math.max(before.half, after.half) / 1e6;
  const half = (windows) => Math.max(...windows.map(({ period }) => period)) / 2e6;
  const uncertainty = clock + half(viewer) + half(host);
  return {
    p50: percentile(values, 0.5),
    p95: percentile(values, 0.95),
    uncertainty_ms: uncertainty,
    clock_ms: clock,
    viewer_recorder_ms: half(viewer),
    host_recorder_ms: half(host),
    drift_ppm: drift * 1e6,
    verified: uncertainty <= MAX_UNCERTAINTY_MS,
    values,
  };
}
