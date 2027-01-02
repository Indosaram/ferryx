import { useSyncExternalStore } from "react";

import { useEngine } from "../../connection/ConnectionProvider";

/** Without a network of its own the phone cannot tell whether a computer is on. */
export function usePhoneOnline(): boolean {
  const { network } = useEngine();
  return useSyncExternalStore(network.subscribe, network.online);
}
