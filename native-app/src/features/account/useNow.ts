import { useEffect, useState } from "react";

import type { Clock } from "../../connection/types";

/** The time of `clock`, once a second while `running`. */
export function useNow(clock: Clock, running: boolean): number {
  const [now, setNow] = useState(clock.now);
  useEffect(() => {
    if (!running) return;
    setNow(clock.now());
    return clock.every(1_000, () => setNow(clock.now()));
  }, [clock, running]);
  return now;
}
