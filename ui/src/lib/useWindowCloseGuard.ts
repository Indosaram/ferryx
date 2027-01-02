import { useEffect, useRef } from "react";

import { registerWindowCloseGuard } from "./updater";

/**
 * Registers one window-close guard for the mounted lifetime of the component and reads the latest
 * callback from a ref so dependency updates never detach and re-attach `onCloseRequested`.
 */
export function useWindowCloseGuard(guard: () => Promise<void> | void): void {
  const guardRef = useRef(guard);
  guardRef.current = guard;
  useEffect(() => registerWindowCloseGuard(() => guardRef.current()), []);
}
