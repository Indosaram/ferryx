import { useEffect, useState } from "react";

/** How often a running stopwatch repaints: tenths of a second are the finest unit it shows. */
const TICK_MS = 100;

/**
 * Milliseconds since `startedAt`, repainted every 100ms while `running` and frozen otherwise.
 * The interval exists only while the clock runs, so a settled tool row costs nothing.
 */
export function useLiveStopwatch(startedAt: number | null | undefined, running: boolean, now: () => number = Date.now): number | null {
  const [tick, setTick] = useState(() => (startedAt == null ? null : now()));
  useEffect(() => {
    if (startedAt == null) {
      setTick(null);
      return;
    }
    setTick(now());
    if (!running) return;
    const id = setInterval(() => setTick(now()), TICK_MS);
    return () => clearInterval(id);
  }, [now, running, startedAt]);
  if (startedAt == null || tick == null) return null;
  return Math.max(0, tick - startedAt);
}

/**
 * A duration the way a work row shows it: `0.4s` / `12.3s` / `2m 05s`, and a finished call under
 * a second keeps its milliseconds (`340ms`) because a tenth would round it away.
 */
export function formatDurationCompact(ms: number, live: boolean): string {
  const safe = Math.max(0, ms);
  if (!live && safe < 1000) return `${Math.round(safe)}ms`;
  if (safe < 60_000) return `${(Math.floor(safe / 100) / 10).toFixed(1)}s`;
  const totalSeconds = Math.floor(safe / 1000);
  const minutes = Math.floor(totalSeconds / 60);
  const seconds = totalSeconds % 60;
  return `${minutes}m ${String(seconds).padStart(2, "0")}s`;
}
