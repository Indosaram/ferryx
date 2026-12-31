/** Turns raw device output into numbers. No device access here, so it is unit tested. */

/** A frame of a screen recording and how much it differs from the one before it (0 to 1). */
export type Frame = { seconds: number; change: number };

/** Reads what ffmpeg's `metadata=print` writes for the `select` filter's scene score. */
export function parseFrames(output: string): Frame[] {
  return [...output.matchAll(/pts_time:([\d.]+)\s+lavfi\.scene_score=([\d.]+)/g)].map(match => ({
    seconds: Number(match[1]),
    change: Number(match[2]),
  }));
}

/** Below this a frame only moved a cursor, a spinner or the clock. */
const VISIBLE_CHANGE = 0.004;

/**
 * Milliseconds from the first visible change (the launch animation leaving the home screen) to the
 * last one (the screen stopped changing). Undefined when nothing changed, or when the screen was
 * still changing in the last second of the recording, which makes its end meaningless.
 */
export function settleTime(frames: Frame[], recordedSeconds: number): number | undefined {
  const visible = frames.filter(frame => frame.change >= VISIBLE_CHANGE);
  const first = visible[0], last = visible.at(-1);
  if (!first || !last || first === last || recordedSeconds - last.seconds < 1) return undefined;
  return Math.round((last.seconds - first.seconds) * 1000);
}

/** The nearest-rank percentile, which with few runs reports a run that happened. */
export function percentile(values: number[], rank: number): number | undefined {
  return values.toSorted((a, b) => a - b)[Math.max(0, Math.ceil((rank / 100) * values.length) - 1)];
}

export type FrameStats = { frames: number; janky: number; jankyPercent: number; p50: number; p90: number; p95: number; p99: number };

/** Reads the summary of `dumpsys gfxinfo <package>`; undefined when the app drew nothing. */
export function parseFrameStats(output: string): FrameStats | undefined {
  const number = (pattern: RegExp) => Number(output.match(pattern)?.[1] ?? Number.NaN);
  const frames = number(/Total frames rendered: (\d+)/), janky = number(/Janky frames: (\d+)/);
  if (!frames) return undefined;
  const rank = (n: number) => number(new RegExp(`^${n}th percentile: (\\d+)ms`, "m"));
  return { frames, janky, jankyPercent: Math.round((janky / frames) * 10_000) / 100, p50: rank(50), p90: rank(90), p95: rank(95), p99: rank(99) };
}

/** Total PSS in KB over every process that `dumpsys meminfo` lists for the app. */
export function parseMemory(output: string): number | undefined {
  const totals = [...output.matchAll(/TOTAL PSS:\s+(\d+)/g)].map(match => Number(match[1]));
  return totals.length ? totals.reduce((sum, kb) => sum + kb, 0) : undefined;
}
