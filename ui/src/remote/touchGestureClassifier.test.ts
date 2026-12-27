// @vitest-environment node
import { describe, expect, it } from "vitest";
import {
  classifyTwoFingerIntent,
  DECIDE_PX,
  extractSelectionText,
  isStylusPointer,
  isWithinLongPressSlop,
  LONG_PRESS_MOVE_LIMIT_PX,
  LONG_PRESS_MS,
  normalizeSelectionRange,
  PINCH_LEAN,
  PINCH_SCALE,
  wordBoundsAt,
} from "./touchGestureClassifier";

describe("touchGestureClassifier", () => {
  it("exports expected gesture threshold constants", () => {
    expect(DECIDE_PX).toBe(24);
    expect(PINCH_SCALE).toBe(1.15);
    expect(PINCH_LEAN).toBe(2.0);
    expect(LONG_PRESS_MS).toBe(450);
    expect(LONG_PRESS_MOVE_LIMIT_PX).toBe(10);
  });

  it("holds intent undecided until finger travel reaches DECIDE_PX", () => {
    const start = [
      { x: 100, y: 100 },
      { x: 200, y: 100 },
    ] as const;
    // Both fingers moved only 20px (< 24px)
    expect(
      classifyTwoFingerIntent(start, [
        { x: 80, y: 100 },
        { x: 220, y: 100 },
      ]),
    ).toBe("undecided");
    // Parallel 23px vertical movement (< 24px)
    expect(
      classifyTwoFingerIntent(start, [
        { x: 100, y: 77 },
        { x: 200, y: 77 },
      ]),
    ).toBe("undecided");
  });

  it("classifies pure two-finger vertical movement as two_finger_scroll", () => {
    const start = [
      { x: 100, y: 200 },
      { x: 160, y: 200 },
    ] as const;
    // Both fingers translate up 40px with slight jitter (distance 60 -> 63, scale 1.05)
    expect(
      classifyTwoFingerIntent(start, [
        { x: 99, y: 160 },
        { x: 162, y: 160 },
      ]),
    ).toBe("two_finger_scroll");
  });

  it("classifies scale > PINCH_SCALE or <= 1 / PINCH_SCALE as pinch", () => {
    const start = [
      { x: 100, y: 100 },
      { x: 200, y: 100 },
    ] as const;
    // Scale = 1.5 (> 1.15)
    expect(
      classifyTwoFingerIntent(start, [
        { x: 75, y: 100 },
        { x: 225, y: 100 },
      ]),
    ).toBe("pinch");
    // Scale = 0.5 (<= 1 / 1.15)
    expect(
      classifyTwoFingerIntent(start, [
        { x: 125, y: 100 },
        { x: 175, y: 100 },
      ]),
    ).toBe("pinch");
  });

  it("classifies pinch-to-translation ratio > PINCH_LEAN as pinch even with large baseline", () => {
    // Baseline 400px -> scale is 1.075 (below 1.15), but distance delta = 30px vs translation = 10px (ratio 3.0 > 2.0)
    const start = [
      { x: 100, y: 100 },
      { x: 500, y: 100 },
    ] as const;
    expect(
      classifyTwoFingerIntent(start, [
        { x: 95, y: 110 },
        { x: 525, y: 110 },
      ]),
    ).toBe("pinch");
  });

  it("identifies stylus/Apple Pencil pointers", () => {
    expect(isStylusPointer("pen")).toBe(true);
    expect(isStylusPointer("touch")).toBe(false);
    expect(isStylusPointer("mouse")).toBe(false);
    expect(isStylusPointer(undefined)).toBe(false);
  });

  it("checks long-press movement slop strictly below 10px", () => {
    expect(isWithinLongPressSlop({ x: 50, y: 50 }, { x: 55, y: 54 })).toBe(true);
    expect(isWithinLongPressSlop({ x: 50, y: 50 }, { x: 60, y: 50 })).toBe(false);
    expect(isWithinLongPressSlop({ x: 50, y: 50 }, { x: 50, y: 65 })).toBe(false);
  });

  it("finds word bounds and extracts normalized selection text", () => {
    const line = "git commit -m 'hello'";
    expect(wordBoundsAt(line, 5)).toEqual({ start: 4, end: 9 });
    expect(wordBoundsAt(line, 3)).toBeNull();
    expect(wordBoundsAt("", 0)).toBeNull();

    const reversed = normalizeSelectionRange({
      startRow: 1,
      startCol: 4,
      endRow: 0,
      endCol: 2,
    });
    expect(reversed).toEqual({
      startRow: 0,
      startCol: 2,
      endRow: 1,
      endCol: 4,
    });

    expect(extractSelectionText(["hello world", "second line"], reversed)).toBe("llo world\nsecon");
  });
});
