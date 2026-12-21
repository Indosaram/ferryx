/** Hold two-finger gesture intent undecided until at least one finger travels this far (px). */
export const DECIDE_PX = 24;
/** Scale ratio threshold to classify a two-finger gesture as `pinch` (`>= 1.15` or `<= 1/1.15`). */
export const PINCH_SCALE = 1.15;
/** Pinch-to-translation distance ratio above which a two-finger gesture classifies as `pinch`. */
export const PINCH_LEAN = 2.0;
/** Long-press duration before word selection activates (ms). */
export const LONG_PRESS_MS = 450;
/** Maximum movement allowed during a long-press before cancelling selection (px). */
export const LONG_PRESS_MOVE_LIMIT_PX = 10;

export type TouchPoint = {
  readonly x: number;
  readonly y: number;
};

export type TwoFingerPair = readonly [TouchPoint, TouchPoint];

export type TwoFingerIntent = "undecided" | "pinch" | "two_finger_scroll";

export type TwoFingerMetrics = {
  readonly travelPx: number;
  readonly scale: number;
  readonly distanceDeltaPx: number;
  readonly translationPx: number;
  readonly pinchToTranslationRatio: number;
};

export function midpoint(pair: TwoFingerPair): TouchPoint {
  return {
    x: (pair[0].x + pair[1].x) / 2,
    y: (pair[0].y + pair[1].y) / 2,
  };
}

export function pairDistance(pair: TwoFingerPair): number {
  return Math.hypot(pair[0].x - pair[1].x, pair[0].y - pair[1].y);
}

export function pointDistance(a: TouchPoint, b: TouchPoint): number {
  return Math.hypot(a.x - b.x, a.y - b.y);
}

/**
 * Returns true for stylus / Apple Pencil input (`pointerType === "pen"`), which is ignored
 * by touch pinch/scroll disambiguation so Pencil taps and selections stay crisp.
 */
export function isStylusPointer(pointerType?: string | null): boolean {
  return pointerType === "pen";
}

export function computeTwoFingerMetrics(
  start: TwoFingerPair,
  current: TwoFingerPair,
): TwoFingerMetrics {
  const startDist = pairDistance(start);
  const currentDist = pairDistance(current);
  const startMid = midpoint(start);
  const currentMid = midpoint(current);
  const translationPx = pointDistance(startMid, currentMid);
  const distanceDeltaPx = Math.abs(currentDist - startDist);
  const travelPx = Math.max(
    pointDistance(start[0], current[0]),
    pointDistance(start[1], current[1]),
  );
  const scale = startDist > 0 ? currentDist / startDist : 1;
  const pinchToTranslationRatio =
    translationPx > 0
      ? distanceDeltaPx / translationPx
      : distanceDeltaPx > 0
        ? Number.POSITIVE_INFINITY
        : 0;

  return {
    travelPx,
    scale,
    distanceDeltaPx,
    translationPx,
    pinchToTranslationRatio,
  };
}

/**
 * Classifies a two-finger gesture into `undecided`, `pinch`, or `two_finger_scroll`.
 *
 * - Stays `undecided` until at least one finger moves `>= DECIDE_PX` (24px).
 * - Classifies as `pinch` only when scale delta exceeds `PINCH_SCALE` (1.15) or its reciprocal
 *   (`<= 1 / 1.15`), or when the pinch-to-translation ratio exceeds `PINCH_LEAN` (2.0).
 * - Otherwise classifies as `two_finger_scroll`, preventing accidental font-size jitter.
 */
export function classifyTwoFingerIntent(
  start: TwoFingerPair,
  current: TwoFingerPair,
): TwoFingerIntent {
  const metrics = computeTwoFingerMetrics(start, current);
  if (metrics.travelPx < DECIDE_PX) return "undecided";
  const scaleExceeded = metrics.scale > PINCH_SCALE || metrics.scale <= 1 / PINCH_SCALE;
  const leanExceeded = metrics.pinchToTranslationRatio > PINCH_LEAN;
  return scaleExceeded || leanExceeded ? "pinch" : "two_finger_scroll";
}

/** True while touch movement stays strictly below `LONG_PRESS_MOVE_LIMIT_PX` (10px). */
export function isWithinLongPressSlop(start: TouchPoint, current: TouchPoint): boolean {
  return pointDistance(start, current) < LONG_PRESS_MOVE_LIMIT_PX;
}

const WORD_CHAR_RE = /[\p{L}\p{N}_./:~-]/u;

/**
 * Finds the inclusive `[start, end]` character span of the word around `col` in a line of text.
 * Returns `null` for empty lines or whitespace cells.
 */
export function wordBoundsAt(
  text: string,
  col: number,
): { readonly start: number; readonly end: number } | null {
  if (text.length === 0) return null;
  const clamped = Math.max(0, Math.min(text.length - 1, Math.floor(col)));
  const ch = text[clamped];
  if (!WORD_CHAR_RE.test(ch)) {
    if (/\s/u.test(ch)) return null;
    return { start: clamped, end: clamped };
  }
  let start = clamped;
  while (start > 0 && WORD_CHAR_RE.test(text[start - 1])) start -= 1;
  let end = clamped;
  while (end + 1 < text.length && WORD_CHAR_RE.test(text[end + 1])) end += 1;
  return { start, end };
}

export type GridSelectionRange = {
  readonly startRow: number;
  readonly startCol: number;
  readonly endRow: number;
  readonly endCol: number;
};

/** Orders selection endpoints so `start` always precedes or equals `end` in reading order. */
export function normalizeSelectionRange(range: GridSelectionRange): GridSelectionRange {
  if (
    range.startRow < range.endRow ||
    (range.startRow === range.endRow && range.startCol <= range.endCol)
  ) {
    return range;
  }
  return {
    startRow: range.endRow,
    startCol: range.endCol,
    endRow: range.startRow,
    endCol: range.startCol,
  };
}

/** Extracts text from grid line strings covered by the normalized selection range. */
export function extractSelectionText(
  lines: readonly string[],
  range: GridSelectionRange,
): string {
  const norm = normalizeSelectionRange(range);
  const parts: string[] = [];
  for (let row = norm.startRow; row <= norm.endRow; row += 1) {
    const line = lines[row] ?? "";
    const from = row === norm.startRow ? Math.max(0, norm.startCol) : 0;
    const to = row === norm.endRow ? Math.min(line.length, norm.endCol + 1) : line.length;
    parts.push(line.slice(from, Math.max(from, to)));
  }
  return parts.join("\n").trimEnd();
}
