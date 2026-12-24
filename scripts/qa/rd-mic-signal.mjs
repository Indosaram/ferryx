// Signal generation and analysis for the microphone loopback harness.
export const RATE = 48_000;

const CHIRP_S = 0.08;
const CHIRP = Float32Array.from({ length: CHIRP_S * RATE }, (_, i) => {
  const t = i / RATE;
  const window = Math.sin((Math.PI * t) / CHIRP_S) ** 2;
  return 0.5 * window * Math.sin(2 * Math.PI * (400 * t + (3600 / (2 * CHIRP_S)) * t * t));
});

/** `count` chirps one second apart, after half a second of silence. */
export function chirpTrain(count) {
  const out = new Float32Array((count + 1) * RATE);
  for (let k = 0; k < count; k += 1) out.set(CHIRP, RATE / 2 + k * RATE);
  return out;
}

/** Continuous speech-like noise (syllable-rate envelope), so any silence in its copy is a gap. */
export function babble(seconds) {
  let seed = 1;
  let low = 0;
  return Float32Array.from({ length: seconds * RATE }, (_, i) => {
    seed = (seed * 48271) % 2147483647;
    low += 0.25 * ((seed / 2147483647) * 2 - 1 - low);
    return 0.5 * low * (0.75 + 0.25 * Math.sin((2 * Math.PI * 4 * i) / RATE));
  });
}

export function wav(samples) {
  const data = Buffer.from(samples.buffer, samples.byteOffset, samples.byteLength);
  const header = Buffer.alloc(44);
  header.write("RIFF", 0);
  header.writeUInt32LE(36 + data.length, 4);
  header.write("WAVEfmt ", 8);
  header.writeUInt32LE(16, 16);
  header.writeUInt16LE(3, 20);
  header.writeUInt16LE(1, 22);
  header.writeUInt32LE(RATE, 24);
  header.writeUInt32LE(RATE * 4, 28);
  header.writeUInt16LE(4, 32);
  header.writeUInt16LE(32, 34);
  header.write("data", 36);
  header.writeUInt32LE(data.length, 40);
  return Buffer.concat([header, data]);
}

/** The channels of a float32 WAV file, including one whose writer was stopped before patching sizes. */
/** Splits interleaved 32-bit float samples into one array per channel. */
export function readFloats(bytes, channels) {
  const frames = Math.floor(bytes.length / (4 * channels));
  return Array.from({ length: channels }, (_, c) =>
    Float32Array.from({ length: frames }, (_, i) => bytes.readFloatLE((i * channels + c) * 4)),
  );
}

export function readWav(buffer) {
  let at = 12;
  let channels = 0;
  while (at + 8 <= buffer.length) {
    const id = buffer.toString("ascii", at, at + 4);
    const size = buffer.readUInt32LE(at + 4);
    if (id === "fmt ") channels = buffer.readUInt16LE(at + 10);
    if (id === "data") {
      return readFloats(buffer.subarray(at + 8), channels);
    }
    at += 8 + size + (size % 2);
  }
  throw new Error("WAV file has no data");
}

export function rms(samples, from = 0, to = samples.length) {
  let sum = 0;
  for (let i = from; i < to; i += 1) sum += samples[i] ** 2;
  return Math.sqrt(sum / Math.max(1, to - from));
}

export const db = (ratio) => 20 * Math.log10(Math.max(ratio, 1e-9));

export function percentile(values, p) {
  if (values.length === 0) return null;
  const sorted = [...values].sort((a, b) => a - b);
  return sorted[Math.min(sorted.length - 1, Math.round((sorted.length - 1) * p))];
}

/** Where the chirp best matches `signal` in [from, to): normalized correlation and start sample. */
function findChirp(signal, from, to) {
  let best = { at: -1, score: 0 };
  const end = Math.min(to, signal.length - CHIRP.length);
  let template = 0;
  for (const value of CHIRP) template += value * value;
  for (let start = Math.max(0, from); start < end; start += 1) {
    let dot = 0;
    for (let i = 0; i < CHIRP.length; i += 4) dot += CHIRP[i] * signal[start + i];
    if (dot <= best.dot) continue;
    let energy = 0;
    for (let i = 0; i < CHIRP.length; i += 4) energy += signal[start + i] ** 2;
    const score = (4 * dot) / Math.sqrt(template * 4 * energy || 1);
    best = { at: start, score, dot };
  }
  return best;
}

/** Start samples of the chirps in `signal`, one per second from the first. */
export function chirpStarts(signal, count) {
  // The level all but the loudest 0.1% of samples stay under: a click as a recording opens must
  // not set the scale and hide every chirp.
  const magnitudes = Float32Array.from(signal, Math.abs).sort();
  const peak = magnitudes[Math.floor(magnitudes.length * 0.999)] ?? 0;
  const onset = signal.findIndex((value) => Math.abs(value) > peak / 8);
  if (onset < 0 || peak < 1e-3) return [];
  const starts = [];
  // A click may cross that level long before the first chirp, so walk on until one matches.
  let expected = onset - RATE / 20;
  while (expected + CHIRP.length < signal.length) {
    const found = findChirp(signal, expected, expected + RATE / 8);
    if (found.score > 0.5) {
      expected = found.at;
      break;
    }
    expected += RATE / 8;
  }
  for (let k = 0; k < count; k += 1) {
    // A recording can skip audio, moving every later chirp. The sent channel also holds a quieter
    // echo of each chirp, so the window must be wide enough to keep the louder original in it.
    const found = findChirp(signal, expected - RATE / 4, expected + RATE / 4);
    if (found.score > 0.5) starts.push(found.at);
    expected = (found.score > 0.5 ? found.at : expected) + RATE;
  }
  return starts;
}

/** Why delays measured from this sent channel cannot be trusted, or null if they can. */
export function sentFault(sent, count) {
  const levels = chirpStarts(sent, count).map((at) => rms(sent, at, at + CHIRP.length));
  if (levels.length < count) return `located only ${levels.length} of ${count} sent chirps`;
  const typical = percentile(levels, 0.5);
  const quiet = levels.filter((level) => level < 0.7 * typical).length;
  return quiet ? `${quiet} of ${count} located sent chirps are far quieter than the rest (an echo, not the chirp)` : null;
}

/** Delay of each sent chirp's copy in `received` within 700 ms, in milliseconds. */
export function delaysMs(sent, received, count) {
  return chirpStarts(sent, count).flatMap((start) => {
    const found = findChirp(received, start, start + Math.round(0.7 * RATE));
    return found.score > 0.3 ? [((found.at - start) * 1000) / RATE] : [];
  });
}

/** 1 ms of exact zeros: live audio through the codec never holds that; a padded buffer does. */
const HOLE_SAMPLES = RATE / 1000;

/** Stretches of exact silence inside the copies of the sent chirps (a chirp's fade ends excluded). */
export function chirpHoles(sent, received, count) {
  let holes = 0;
  let chirps = 0;
  const edge = RATE / 100;
  for (const start of chirpStarts(sent, count)) {
    const found = findChirp(received, start, start + Math.round(0.7 * RATE));
    if (!(found.score > 0.3)) continue;
    let run = 0;
    let inChirp = 0;
    for (let i = found.at + edge; i < found.at + CHIRP.length - edge; i += 1) {
      run = received[i] === 0 ? run + 1 : 0;
      if (run === HOLE_SAMPLES) inChirp += 1;
    }
    holes += inChirp;
    chirps += inChirp > 0 ? 1 : 0;
  }
  return { holes, chirps };
}

/** Signal-to-noise of the chirps at the received side: chirp windows against the quiet between them. */
export function chirpSnrDb(received, count) {
  const starts = chirpStarts(received, count);
  const signal = starts.map((at) => rms(received, at, at + CHIRP.length));
  const noise = starts.map((at) => rms(received, at + RATE / 2, at + RATE / 2 + CHIRP.length));
  if (starts.length === 0) return null;
  return db(percentile(signal, 0.5) / Math.max(percentile(noise, 0.5), 1e-6));
}

/** How closely the loudness contour of `received` follows `sent`, at the best lag up to 700 ms. */
export function envelopeMatch(sent, received) {
  const step = RATE / 100;
  const envelope = (samples) =>
    Array.from({ length: Math.floor(samples.length / step) }, (_, i) => rms(samples, i * step, (i + 1) * step));
  const [from, to] = [envelope(sent), envelope(received)];
  let best = null;
  for (let lag = 0; lag <= 70; lag += 1) {
    const n = Math.min(from.length, to.length - lag);
    if (n < 2) break;
    const a = from.slice(0, n);
    const b = to.slice(lag, lag + n);
    const meanA = a.reduce((sum, value) => sum + value, 0) / n;
    const meanB = b.reduce((sum, value) => sum + value, 0) / n;
    let [dot, powerA, powerB] = [0, 0, 0];
    for (let i = 0; i < n; i += 1) {
      dot += (a[i] - meanA) * (b[i] - meanB);
      powerA += (a[i] - meanA) ** 2;
      powerB += (b[i] - meanB) ** 2;
    }
    const correlation = dot / Math.sqrt(powerA * powerB || 1);
    if (!best || correlation > best.correlation) best = { correlation, lagMs: lag * 10 };
  }
  return best;
}

/** The signal at 8 kHz: plenty for finding where one copy of it lies in another. */
const DECIMATE = 6;
const coarse = (samples) =>
  Float32Array.from({ length: Math.floor(samples.length / DECIMATE) }, (_, i) => {
    let sum = 0;
    for (let j = 0; j < DECIMATE; j += 1) sum += samples[i * DECIMATE + j];
    return sum / DECIMATE;
  });

const COARSE_RATE = RATE / DECIMATE;
const WINDOW = COARSE_RATE / 5;
const HOP = COARSE_RATE / 10;
// Below this the window's copy was not found: it was lost, silenced or never sent.
const MATCH = 0.5;

/** The offset in [from, to] at which `window` of `sent` best matches `received`, or null. */
function offsetOf(sent, received, at, from, to, atLeast = MATCH) {
  let template = 0;
  for (let i = 0; i < WINDOW; i += 1) template += sent[at + i] ** 2;
  if (Math.sqrt(template / WINDOW) < 1e-3) return null;
  let best = null;
  let score = atLeast;
  for (let offset = from; offset <= to; offset += 1) {
    const start = at + offset;
    if (start < 0 || start + WINDOW > received.length) continue;
    let dot = 0;
    for (let i = 0; i < WINDOW; i += 1) dot += sent[at + i] * received[start + i];
    if (dot <= 0) continue;
    let energy = 0;
    for (let i = 0; i < WINDOW; i += 1) energy += received[start + i] ** 2;
    const match = dot / Math.sqrt(template * energy || 1);
    if (match > score) [best, score] = [offset, match];
  }
  return best;
}

/**
 * Where each 200 ms of `sent` turns up in `received`, every 100 ms. `offset` is in samples at
 * 48 kHz and includes whatever the two recordings started apart, so only changes of it are a
 * latency; it is null where the audio did not arrive.
 */
export function offsetTrack(sent, received) {
  const [from, to] = [coarse(sent), coarse(received)];
  let near = null;
  // The first windows also find how far apart the two recordings started (up to 10 s). Only the
  // first two seconds are tried: searching that far for every window of a dead stream takes hours.
  for (let at = 0; near === null && at < 2 * COARSE_RATE && at + WINDOW <= from.length; at += HOP) {
    near = offsetOf(from, to, at, -COARSE_RATE / 2, 10 * COARSE_RATE);
  }
  const track = [];
  let last = near;
  for (let at = 0; at + WINDOW <= from.length; at += HOP) {
    // Where the window before lay is nearly always right; only a change costs the whole search.
    const offset = near === null ? null
      : offsetOf(from, to, at, last - 2, last + 2, 0.9) ?? offsetOf(from, to, at, near - COARSE_RATE / 2, near + (3 * COARSE_RATE) / 2);
    last = offset ?? last;
    track.push({ at: at * DECIMATE, end: (at + WINDOW) * DECIMATE, offset: offset === null ? null : offset * DECIMATE, sounding: rms(from, at, at + WINDOW) >= 1e-3 });
  }
  return track;
}

/**
 * The longest silence, in ms, the listener got while `sent` was sounding, the two aligned by the
 * typical offset. Silence at the start, at the end and throughout counts like any other.
 */
export function gapMs(sent, received) {
  const step = RATE / 200;
  const levels = (samples) => Array.from({ length: Math.floor(samples.length / step) }, (_, i) => rms(samples, i * step, (i + 1) * step));
  const said = levels(sent).map((level) => level > 1e-3);
  const [first, last] = [said.indexOf(true), said.lastIndexOf(true)];
  if (first < 0) return null;
  const offsets = offsetTrack(sent, received).flatMap(({ offset }) => (offset === null ? [] : [offset]));
  if (offsets.length === 0) return (last - first + 1) * 5;
  const shift = Math.round(percentile(offsets, 0.5) / step);
  const heard = levels(received);
  const typical = percentile(heard.filter((level) => level > 1e-4), 0.5);
  if (typical === null) return (last - first + 1) * 5;
  let longest = 0;
  let run = 0;
  // Two windows are left off each end: the alignment is only that exact.
  for (let i = first + 2; i <= last - 2; i += 1) {
    run = said[i] && !((heard[i + shift] ?? 0) > typical / 10) ? run + 1 : 0;
    longest = Math.max(longest, run);
  }
  return longest * 5;
}

/**
 * The impaired pass's audio figures, measured against the stimulus that was played rather than
 * against the viewer's recording of it: that recording can repeat the last quarter second of a
 * playback, which the microphone path never gets and which would then count as lost. The spike's
 * marks are positions in the viewer's recording, `spike.sent`.
 */
export function impairedAudio(loss, spike) {
  let lead = 0;
  while (lead + RATE / 200 <= spike.sent.length && rms(spike.sent, lead, lead + RATE / 200) < 1e-3) lead += RATE / 200;
  const marks = { spikeStart: spike.spikeStart - lead, spikeEnd: spike.spikeEnd - lead, bufferedMs: spike.bufferedMs };
  return {
    gap_ms_max: gapMs(loss.stimulus, loss.received),
    ...recovery(spike.stimulus, spike.received, marks),
    // Everything a later recomputation from the saved recordings needs.
    spike: {
      recording_start_sample: spike.spikeStart,
      recording_end_sample: spike.spikeEnd,
      stimulus_start_sample: marks.spikeStart,
      stimulus_end_sample: marks.spikeEnd,
      buffered_ms: spike.bufferedMs ?? null,
    },
  };
}

const BUFFERED_LIMIT_MS = 60;

/**
 * How long after a jitter spike the latency is really back: the end of the first 200 ms window
 * from which, to the end of the recording, the audio arrives with the jitter buffer (its depth
 * before the spike plus the latency still added) under 60 ms. `spikeStart` and `spikeEnd` are
 * sample positions in `sent`. Null when that never happens or cannot be told.
 */
export function recovery(sent, received, { spikeStart, spikeEnd, bufferedMs }) {
  const track = offsetTrack(sent, received).filter(({ sounding }) => sounding);
  const before = track.filter(({ end, offset }) => end <= spikeStart && offset !== null);
  const unmeasured = { recovery_ms: null, added_latency_ms: null };
  if (before.length < 5 || !Number.isFinite(bufferedMs)) return unmeasured;
  const base = percentile(before.map(({ offset }) => offset), 0.5);
  const added = ({ offset }) => (offset === null ? null : ((offset - base) * 1000) / RATE);
  const hit = track.filter(({ end }) => end > spikeStart);
  // Infinite where audio was cut outright.
  const worst = Math.max(...hit.map((window) => added(window) ?? Number.POSITIVE_INFINITY));
  const heard = hit.map(added).filter((ms) => ms !== null);
  // A spike that neither delayed nor cut the audio did not happen, and nothing recovered from it.
  if (!(worst >= 50)) return unmeasured;
  const back = (window) => added(window) !== null && bufferedMs + added(window) < BUFFERED_LIMIT_MS;
  const after = track.filter(({ end }) => end > spikeEnd);
  let first = after.length;
  while (first > 0 && back(after[first - 1])) first -= 1;
  // Three windows at least: one lucky window at the very end shows nothing.
  return {
    recovery_ms: after.length - first >= 3 ? Math.round(((after[first].end - spikeEnd) * 1000) / RATE) : null,
    added_latency_ms: heard.length ? Math.round(Math.max(...heard)) : null,
  };
}

/**
 * The uplink from a round trip, when the two ends share no clock: what the round trip took, less
 * the downlink the product reports and the delay of the harness's own loopback on the host.
 * Without that delay the figure is only an upper bound.
 */
export function roundTripUplinkMs(roundTripMs, downstreamMs, hostLoopbackMs) {
  if (!Number.isFinite(downstreamMs)) return [];
  return roundTripMs.map((ms) => ms - downstreamMs - (hostLoopbackMs ?? 0));
}

const TARGET_MS = { p50: 40, p95: 70 };
const SPEECH_MAX_DROP_DB = 10;
const IMPAIRED_LIMITS_MS = { gap_ms_max: 30, recovery_ms: 2000 };
// The share of sent chirps that must arrive: on a clean link, and through netem loss.
const MIN_ARRIVED_PERCENT = { clean: 95, impaired: 90 };

/** Why a run fails, from what its passes measured. The latency target binds the direct path only. */
const result = (measured, ok) => (!measured ? "not measured" : ok ? "pass" : "fail");

/** Each check on its own, so that it can be read when another one failed the run. */
function checkResults({ passes, speech, impaired }) {
  const clean = passes.find(({ name }) => name === "latency");
  const lossy = passes.find(({ name }) => name === "impaired");
  const arrived = (pass, percent) => result(pass, pass && !pass.fault && pass.arrived * 100 >= pass.count * percent);
  const within = (name) => result(Number.isFinite(impaired?.[name]), impaired?.[name] <= IMPAIRED_LIMITS_MS[name]);
  return {
    chirps: arrived(clean, MIN_ARRIVED_PERCENT.clean),
    silent_holes: result(clean?.holes, clean?.holes?.holes === 0),
    // What arrived through the link with packet loss on it.
    loss: arrived(lossy, MIN_ARRIVED_PERCENT.impaired),
    gaps: within("gap_ms_max"),
    recovery: within("recovery_ms"),
    speech_level: result(speech, speech && speech.receivedDb >= speech.sentDb - SPEECH_MAX_DROP_DB),
  };
}

export function verdict({ passes, speech, directPath, p50, p95, impaired }) {
  const failures = [];
  // Present only when the impaired pass was asked for: then both figures must exist and hold.
  if (impaired) {
    for (const [name, limit] of Object.entries(IMPAIRED_LIMITS_MS)) {
      if (!Number.isFinite(impaired[name])) failures.push(`impaired: ${name} was not measured`);
      else if (impaired[name] > limit) failures.push(`impaired: ${name} ${impaired[name]} is over ${limit}`);
    }
  }
  for (const { name, count, arrived, fault, holes, agrees, uncertaintyMs = 0 } of passes) {
    // false: the report is off. null: no shared clock, so it could not be checked at all.
    if (name === "latency" && agrees === false) failures.push(`${name}: stats latency is more than 10 ms from the measurement, its uncertainty of ${uncertaintyMs} ms counted`);
    if (name === "latency" && agrees === null) failures.push(`${name}: stats latency was not checked, the two ends share no clock`);
    if (fault) failures.push(`${name}: testbed fault, ${fault}`);
    const percent = MIN_ARRIVED_PERCENT[name === "impaired" ? "impaired" : "clean"];
    if (arrived * 100 < count * percent) failures.push(`${name}: only ${arrived} of ${count} chirps arrived`);
    // Only the latency pass runs on a clean link; the impaired pass reports its holes.
    if (name === "latency" && holes?.holes > 0) failures.push(`${name}: ${holes.holes} silent holes in ${holes.chirps} chirps`);
  }
  // Speech that arrives this much quieter than it was said is a user who is barely heard.
  if (speech && speech.receivedDb < speech.sentDb - SPEECH_MAX_DROP_DB) {
    failures.push(`speech arrived ${Math.round((speech.sentDb - speech.receivedDb) * 10) / 10} dB low`);
  }
  // A figure that was never measured meets nothing.
  // A measurement's uncertainty counts against the targets.
  const unsure = passes.find(({ name }) => name === "latency")?.uncertaintyMs ?? 0;
  const within = p50 != null && p95 != null && p50 + unsure <= TARGET_MS.p50 && p95 + unsure <= TARGET_MS.p95;
  // Without a verified latency the figures are upper bounds: one inside the target meets it, one
  // above it proves nothing. The run still fails, on the unchecked stats latency above.
  const unverified = passes.find(({ name }) => name === "latency")?.agrees === null;
  const met = unverified && !within ? null : within;
  const target = directPath ? { ...TARGET_MS, met, ...(met === null && { reason: "not verified" }) } : null;
  if (target && target.met === false) failures.push(`latency target missed: p50 ${p50} ms, p95 ${p95} ms${unsure ? `, uncertainty ${unsure} ms` : ""}`);
  return { failures, target, checks: checkResults({ passes, speech, impaired }) };
}
