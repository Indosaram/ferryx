import { useCallback, useMemo } from "react";

import { useAccount, usePhoneData } from "../account/AccountProvider";
import { type DockConfig, loadMobileKeyDockConfig } from "./shared";

/** The keys the person chose. Resolves to false if a change could not be stored. */
export function useDockConfig(): [DockConfig, (next: DockConfig | null) => Promise<boolean>] {
  const { data } = useAccount();
  const stored = usePhoneData((values) => values.preference("keyDock"));
  const config = useMemo(() => loadMobileKeyDockConfig({ getItem: () => stored }), [stored]);
  const save = useCallback(
    (next: DockConfig | null) =>
      data.setPreference("keyDock", next && JSON.stringify(next)).then(
        () => true,
        (error: unknown) => {
          console.warn("The keys of the dock were not stored", error);
          return false;
        },
      ),
    [data],
  );
  return [config, save];
}
