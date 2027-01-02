import { useCallback, useMemo, useRef } from "react";

import { useAccount, usePhoneData } from "../account/AccountProvider";
import { type DockConfig, loadMobileKeyDockConfig } from "./shared";

const read = (stored: string | null) => loadMobileKeyDockConfig({ getItem: () => stored });

/** The keys the person chose, and how to change them; null is what the app came with. Resolves to false if a change could not be stored. */
export function useDockConfig(): [DockConfig, (next: (now: DockConfig) => DockConfig | null) => Promise<boolean>] {
  const { data } = useAccount();
  const stored = usePhoneData((values) => values.preference("keyDock"));
  const config = useMemo(() => read(stored), [stored]);
  /** One change after the other, each to what the last one left. */
  const last = useRef<Promise<unknown>>(Promise.resolve());
  const change = useCallback(
    (next: (now: DockConfig) => DockConfig | null) => {
      const changed = last.current.then(async () => {
        const chosen = next(read(data.preference("keyDock")));
        try {
          await data.setPreference("keyDock", chosen && JSON.stringify(chosen));
          return true;
        } catch (error) {
          console.warn("The keys of the dock were not stored", error);
          return false;
        }
      });
      last.current = changed;
      return changed;
    },
    [data],
  );
  return [config, change];
}
