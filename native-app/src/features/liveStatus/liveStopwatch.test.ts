import { FakeClock } from "../shared/fakeClock";
import {
  STOPWATCH_TICK_MS,
  createLiveStopwatchController,
  formatDurationCompact,
} from "./liveStopwatch";

describe("formatDurationCompact", () => {
  test("formats negative, sub-second finished, boundary 999.5ms, sub-minute, and minute+ durations", () => {
    expect(formatDurationCompact(-50, false)).toBe("0ms");
    expect(formatDurationCompact(-50, true)).toBe("0.0s");
    expect(formatDurationCompact(340, false)).toBe("340ms");
    expect(formatDurationCompact(999.4, false)).toBe("999ms");
    expect(formatDurationCompact(999.5, false)).toBe("1.0s");
    expect(formatDurationCompact(400, true)).toBe("0.4s");
    expect(formatDurationCompact(12_340, true)).toBe("12.3s");
    expect(formatDurationCompact(59_999, true)).toBe("59.9s");
    expect(formatDurationCompact(125_000, false)).toBe("2m 05s");
  });
});

describe("createLiveStopwatchController", () => {
  test("ticks every 100ms while running, freezes on stop, and clears interval on dispose", () => {
    const clock = new FakeClock(1_000);
    const updates: Array<number | null> = [];
    const stopwatch = createLiveStopwatchController({
      clock,
      scheduler: clock,
      onUpdate: (s) => updates.push(s.elapsedMs),
    });

    expect(stopwatch.getSnapshot().elapsedMs).toBeNull();

    stopwatch.setParams(1_000, true);
    expect(stopwatch.getSnapshot().elapsedMs).toBe(0);

    clock.advanceBy(STOPWATCH_TICK_MS * 3);
    expect(stopwatch.getSnapshot().elapsedMs).toBe(300);

    // Calling setParams with unchanged values does not reset the interval.
    stopwatch.setParams(1_000, true);
    clock.advanceBy(STOPWATCH_TICK_MS);
    expect(stopwatch.getSnapshot().elapsedMs).toBe(400);

    // Stopping freezes at the stop-time snapshot and clears the interval.
    clock.advanceBy(50);
    stopwatch.setParams(1_000, false);
    expect(stopwatch.getSnapshot().elapsedMs).toBe(450);
    expect(clock.activeTimerCount()).toBe(0);

    clock.advanceBy(1_000);
    expect(stopwatch.getSnapshot().elapsedMs).toBe(450);
    expect(updates).toEqual([0, 100, 200, 300, 400, 450]);

    stopwatch.dispose();
  });
});
