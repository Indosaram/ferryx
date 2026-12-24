import { expect, setDefaultTimeout, test } from "bun:test";

import { RATE, babble, chirpStarts, chirpTrain, gapMs, impairedAudio, recovery, roundTripUplinkMs, sentFault, verdict } from "./rd-mic-signal.mjs";

// The alignment search is pure computation: on a shared CI runner a silent recording, the worst
// case, takes just over bun's 5 s default.
setDefaultTimeout(30_000);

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
  expect(verdict(good)).toMatchObject({ failures: [], target: { p50: 40, p95: 70, met: true } });
});

test("a relay pass has no latency target", () => {
  expect(verdict({ ...good, directPath: false, p50: 90, p95: 120 })).toMatchObject({ failures: [], target: null });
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

/** `sent` as heard `delay(t)` seconds late, t being when each sample was said; `lost` is silent. */
function heard(sent, delay, lost = () => false) {
  const out = new Float32Array(sent.length + 2 * RATE);
  for (let i = 0; i < sent.length; i += 1) {
    const at = i + Math.round(delay(i / RATE) * RATE);
    if (at < out.length && !lost(i / RATE)) out[at] = sent[i];
  }
  return out;
}

const said = babble(10);
const late = () => 0.05;

test("a dropout in the middle is measured", () => {
  expect(gapMs(said, heard(said, late, (t) => t >= 4 && t < 4.5))).toBeGreaterThanOrEqual(480);
  expect(gapMs(said, heard(said, late))).toBeLessThanOrEqual(5);
});

test("audio that stops and never returns is a gap to the end", () => {
  expect(gapMs(said, heard(said, late, (t) => t >= 3))).toBeGreaterThan(6900);
});

test("no audio at all is a gap as long as what was said", () => {
  expect(gapMs(said, new Float32Array(said.length))).toBeGreaterThan(9900);
});

// The spike runs from 3 s to 4 s; the buffer held 20 ms before it.
const spike = { spikeStart: 3 * RATE, spikeEnd: 4 * RATE, bufferedMs: 20 };
const spiked = (backAt) => (t) => (t >= 3 && t < backAt ? 0.25 : 0.05);

test.each([
  [4.6, 600],
  [6.5, 2500],
])("recovery is when the added latency is gone, to a tenth of a second (%s s)", (backAt, expected) => {
  const measured = recovery(said, heard(said, spiked(backAt)), spike);

  expect(Math.abs(measured.recovery_ms - expected)).toBeLessThanOrEqual(200);
  expect(Math.abs(measured.added_latency_ms - 200)).toBeLessThanOrEqual(10);
});

test.each([
  ["the audio dies in the spike", heard(said, late, (t) => t >= 3)],
  ["the latency never comes down", heard(said, spiked(20))],
  ["the spike never touched the audio", heard(said, late)],
  ["nothing was heard", new Float32Array(said.length)],
])("no recovery is claimed when %s", (_, received) => {
  expect(recovery(said, received, spike).recovery_ms).toBeNull();
});

test.each([
  ["a long gap", { gap_ms_max: 35, recovery_ms: 500 }],
  ["a slow recovery", { gap_ms_max: 10, recovery_ms: 2100 }],
  ["an unmeasured gap", { gap_ms_max: null, recovery_ms: 500 }],
  ["an unmeasured recovery", { gap_ms_max: 10, recovery_ms: null }],
])("the impaired pass fails the run on %s", (_, impaired) => {
  expect(judge({ impaired })).toHaveLength(1);
  expect(judge({ impaired: { gap_ms_max: 30, recovery_ms: 2000 } })).toEqual([]);
});

test("the host loopback's own delay is not part of the uplink", () => {
  expect(roundTripUplinkMs([140, 150], 60, 22)).toEqual([58, 68]);
  expect(roundTripUplinkMs([140], Number.NaN, 22)).toEqual([]);
});

test("a repeat at the end of the viewer's recording is not a gap", () => {
  const captured = heard(said, late);
  captured.set(said.subarray(said.length - RATE / 4), said.length + 0.05 * RATE);
  const received = heard(said, () => 0.1);

  const figures = impairedAudio(
    { stimulus: said, sent: captured, received },
    { stimulus: said, sent: captured, received, spikeStart: 3 * RATE, spikeEnd: 4 * RATE, bufferedMs: 20 },
  );

  expect(figures.gap_ms_max).toBeLessThanOrEqual(5);
  // The spike's position is kept, so that recovery can be recomputed from the recordings.
  expect(figures.spike).toEqual({
    recording_start_sample: 3 * RATE, recording_end_sample: 4 * RATE,
    stimulus_start_sample: 2.95 * RATE, stimulus_end_sample: 3.95 * RATE, buffered_ms: 20,
  });
});

test.each([
  [false, "more than 10 ms"],
  [null, "not checked"],
])("the run fails when stats agreement is %s", (agrees, reason) => {
  const passes = good.passes.map((pass) => ({ ...pass, name: "latency", agrees }));

  expect(judge({ passes })).toEqual([expect.stringContaining(reason)]);
});

const unsure = (over) => verdict({
  passes: [{ name: "latency", count: 60, arrived: 60, fault: null, agrees: true, uncertaintyMs: 4 }],
  speech: null, directPath: true, p50: 30, p95: 50, ...over,
});

test.each([
  [{ p50: 37 }],
  [{ p95: 67 }],
])("uncertainty counts against the latency target (%o)", (over) => {
  expect(unsure(over).target.met).toBe(false);
});

test("a figure inside the target with its uncertainty passes", () => {
  expect(unsure({ p50: 36, p95: 66 }).failures).toEqual([]);
});

const separate = (over) => verdict({ ...good, passes: [{ name: "latency", count: 60, arrived: 60, fault: null, holes: null, agrees: null }], ...over });

test("an unverified latency above the target is not called missed, and still fails the run", () => {
  const { target, failures } = separate({ p50: 72, p95: 82 });

  expect(target).toEqual({ p50: 40, p95: 70, met: null, reason: "not verified" });
  expect(failures).toEqual([expect.stringContaining("not checked")]);
});

test("an unverified upper bound inside the target meets it", () => {
  expect(separate({ p50: 39, p95: 69 }).target).toEqual({ p50: 40, p95: 70, met: true });
});

test("each check reads on its own when the latency is unverified", () => {
  expect(separate({ impaired: { gap_ms_max: 31, recovery_ms: null } }).checks).toEqual({
    chirps: "pass", silent_holes: "not measured", loss: "not measured", gaps: "fail", recovery: "not measured", speech_level: "pass",
  });
});

test("each check can pass or fail", () => {
  const passes = [
    { name: "latency", count: 60, arrived: 10, fault: null, holes: { holes: 1, chirps: 1 }, agrees: true },
    { name: "impaired", count: 30, arrived: 30, fault: null, holes: null },
  ];
  const { checks } = verdict({ ...good, passes, speech: { sentDb: -20, receivedDb: -40 }, impaired: { gap_ms_max: 0, recovery_ms: 155 } });

  expect(checks).toEqual({ chirps: "fail", silent_holes: "fail", loss: "pass", gaps: "pass", recovery: "pass", speech_level: "fail" });
});
