// A critically damped spring sampled into keyframes: the element leaves at the speed the finger
// had, and the browser plays the motion off the main thread. The same shape as the system's own
// navigation spring, without a runtime animation loop.

/** Stiffness in 1/ms: about 330ms to settle over a screen width. */
const OMEGA = 0.02;
const FRAME_MS = 1000 / 60;
const REST_PX = 0.5;
const MAX_MS = 700;

export type SpringPath = { readonly positions: readonly number[]; readonly durationMs: number };

/** Positions from `from` to `to`, one per frame, starting at `velocity` px/ms; never past `to`. */
export function springPath(from: number, to: number, velocity: number): SpringPath {
  const offset = from - to;
  const slope = velocity + OMEGA * offset;
  const positions = [from];
  for (let t = FRAME_MS; t < MAX_MS; t += FRAME_MS) {
    const x = (offset + slope * t) * Math.exp(-OMEGA * t);
    // A hard fling would carry the screen past its place; it stops there instead.
    if (Math.abs(x) < REST_PX || (offset !== 0 && x * offset < 0)) break;
    positions.push(to + x);
  }
  positions.push(to);
  return { positions, durationMs: (positions.length - 1) * FRAME_MS };
}
