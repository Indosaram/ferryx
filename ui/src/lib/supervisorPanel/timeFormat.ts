// One place for the supervisor's times, so every surface says them the same way.

const MINUTE_MS = 60_000;

let clockFormatter: Intl.DateTimeFormat | null = null;

/** A wall-clock time in the owner's own locale and hour cycle (never UTC). */
export function clockTime(ms: number): string {
  clockFormatter ??= new Intl.DateTimeFormat(undefined, { hour: "numeric", minute: "2-digit" });
  return clockFormatter.format(new Date(ms));
}

/** How long something has lasted: "1 min" .. "119 min", then whole hours ("2 h"). */
export function elapsedLabel(ms: number): string {
  const minutes = Math.max(1, Math.floor(ms / MINUTE_MS));
  return minutes < 120 ? `${minutes} min` : `${Math.floor(minutes / 60)} h`;
}

/** The elapsed label since `sinceMs`, or null when the start is unknown. */
export function elapsedSince(sinceMs: number | null, nowMs: number): string | null {
  return sinceMs === null ? null : elapsedLabel(nowMs - sinceMs);
}
