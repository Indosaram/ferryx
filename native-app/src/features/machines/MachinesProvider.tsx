import { createContext, type ReactNode, useContext, useEffect, useState, useSyncExternalStore } from "react";

import { useEngine } from "../../connection/ConnectionProvider";
import type { Clock } from "../../connection/types";
import { phoneClock, useAccount } from "../account/AccountProvider";
import type { Machine } from "./machine";
import { createRoster, type Roster, type RosterState } from "./roster";

const RosterContext = createContext<Roster | null>(null);

/** Knows the computers of this phone while the app runs. Sits below the AccountProvider. */
export function MachinesProvider({ children, clock = phoneClock }: { children: ReactNode; /** Only tests give one. */ clock?: Clock }) {
  const engine = useEngine();
  const { data, service, refused } = useAccount();
  const [roster, setRoster] = useState<Roster | null>(null);
  useEffect(() => {
    const mine = createRoster({ engine, data, service, refused, clock });
    setRoster(mine);
    return mine.dispose;
  }, [engine, data, service, refused, clock]);
  return roster && <RosterContext.Provider value={roster}>{children}</RosterContext.Provider>;
}

export function useRoster(): Roster {
  const roster = useContext(RosterContext);
  if (!roster) throw new Error("useRoster needs a MachinesProvider above it");
  return roster;
}

export function useRosterState(): RosterState {
  const roster = useRoster();
  return useSyncExternalStore(roster.subscribe, roster.state);
}

/** One computer as it is now, or null once it is gone. */
export function useMachine(key: string): Machine | null {
  return useRosterState().machines.find((machine) => machine.key === key) ?? null;
}
