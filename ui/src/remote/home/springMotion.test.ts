import { describe, expect, it } from "vitest";

import { springPath } from "./springMotion";

describe("springPath", () => {
  it("starts where the finger let go and ends exactly at the target", () => {
    const { positions } = springPath(120, 390, 0.4);
    expect(positions[0]).toBe(120);
    expect(positions.at(-1)).toBe(390);
  });

  it("carries the release speed on and gets there sooner", () => {
    const slow = springPath(120, 390, 0);
    const fast = springPath(120, 390, 2);
    expect(fast.positions[1]! - 120).toBeGreaterThan(slow.positions[1]! - 120);
    expect(fast.durationMs).toBeLessThan(slow.durationMs);
  });

  it("never runs past the target", () => {
    expect(Math.max(...springPath(300, 390, 8).positions)).toBe(390);
    expect(Math.min(...springPath(60, 0, -8).positions)).toBe(0);
  });
});
