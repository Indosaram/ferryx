import { useEffect, useState } from "react";

import { useWorktrees } from "./WorktreesProvider";

/** The time, once a minute: as often as the age of a row can change. */
export function useMinute(): number {
  const { clock } = useWorktrees();
  const [now, setNow] = useState(() => clock.now());
  useEffect(() => clock.every(60_000, () => setNow(clock.now())), [clock]);
  return now;
}
