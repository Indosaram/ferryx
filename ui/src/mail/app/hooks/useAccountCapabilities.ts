import { useEffect, useState } from "react";
import * as api from "../api";
import type { AccountCapabilities } from "../types";

/**
 * What each account's protocol can do. An account that has not answered yet is absent, and
 * callers keep its actions: the backend refuses what it cannot do.
 */
export function useAccountCapabilities(accountIds: readonly string[]): Record<string, AccountCapabilities> {
  const [capabilities, setCapabilities] = useState<Record<string, AccountCapabilities>>({});
  const key = [...new Set(accountIds)].sort().join("\n");

  useEffect(() => {
    if (!key) return;
    let cancelled = false;
    for (const accountId of key.split("\n")) {
      api.getAccountCapabilities(accountId).then(
        (answer) => {
          if (!cancelled) setCapabilities((previous) => ({ ...previous, [accountId]: answer }));
        },
        (error) => console.warn("account capabilities unavailable", error),
      );
    }
    return () => {
      cancelled = true;
    };
  }, [key]);

  return capabilities;
}
