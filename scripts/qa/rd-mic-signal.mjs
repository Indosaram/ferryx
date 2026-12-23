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

/** Longest stretch of 5 ms windows far below the typical level, between the first and last sound. */
export function longestGapMs(samples) {
  const step = RATE / 200;
  const levels = [];
  for (let at = 0; at + step <= samples.length; at += step) levels.push(rms(samples, at, at + step));
  const typical = percentile(levels.filter((level) => level > 1e-4), 0.5);
  if (typical === null) return null;
  const loud = levels.map((level) => level > typical / 10);
  // Skip the onset and tail of the recording: neither is a gap in the stream.
  const first = loud.indexOf(true) + 40;
  const last = loud.lastIndexOf(true) - 40;
  let longest = 0;
  let run = 0;
  for (let i = first; i <= last; i += 1) {
    run = loud[i] ? 0 : run + 1;
    longest = Math.max(longest, run);
  }
  return longest * 5;
}

const TARGET_MS = { p50: 40, p95: 70 };
const SPEECH_MAX_DROP_DB = 10;
// The share of sent chirps that must arrive: on a clean link, and through netem loss.
const MIN_ARRIVED_PERCENT = { clean: 95, impaired: 90 };

/** Why a run fails, from what its passes measured. The latency target binds the direct path only. */
export function verdict({ passes, speech, directPath, p50, p95 }) {
  const failures = [];
  for (const { name, count, arrived, fault, holes } of passes) {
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
  const met = p50 != null && p95 != null && p50 <= TARGET_MS.p50 && p95 <= TARGET_MS.p95;
  const target = directPath ? { ...TARGET_MS, met } : null;
  if (target && !target.met) failures.push(`latency target missed: p50 ${p50} ms, p95 ${p95} ms`);
  return { failures, target };
}
