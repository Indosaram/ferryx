import { useCallback, useMemo } from "react";

import { useAccount, usePhoneData } from "../account/AccountProvider";
import { type HomeView, parseView } from "./view";

/** How the person wants to see the worktrees, as this phone keeps it. */
export function useHomeView(): [HomeView, (change: Partial<HomeView>) => void] {
  const { data } = useAccount();
  const stored = usePhoneData((phone) => phone.preference("homeView"));
  const view = useMemo(() => parseView(stored), [stored]);
  const set = useCallback((change: Partial<HomeView>) => {
    data.setPreference("homeView", JSON.stringify({ ...parseView(data.preference("homeView")), ...change })).catch(() => console.warn("The view of the worktrees could not be kept"));
  }, [data]);
  return [view, set];
}
