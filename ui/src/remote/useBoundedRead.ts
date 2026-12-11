import { useEffect, useState } from "react";

export type BoundedReadState = "ready" | "loading" | "stalled";

export const BOUNDED_READ_GRACE_MS = 10_000;

/**
 * The state of one read: `loading` until `ready`, and `stalled` once `graceMs` passes without it.
 * A new `readKey` (a retry, another target) starts a fresh grace window; `null` means no read is
 * in flight. Timers are the global ones, so `vi.useFakeTimers()` drives it.
 */
export function useBoundedRead(readKey: string | null, ready: boolean, graceMs: number = BOUNDED_READ_GRACE_MS): BoundedReadState {
  const [stalledKey, setStalledKey] = useState<string | null>(null);
  useEffect(() => {
    if (ready || readKey === null) return;
    const timer = setTimeout(() => setStalledKey(readKey), graceMs);
    return () => clearTimeout(timer);
  }, [readKey, ready, graceMs]);
  if (ready) return "ready";
  return readKey !== null && stalledKey === readKey ? "stalled" : "loading";
}
