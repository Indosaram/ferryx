import { createContext, type ReactNode, useContext, useEffect, useState, useSyncExternalStore } from "react";
import { StyleSheet, View } from "react-native";

import { useEngine } from "../../connection/ConnectionProvider";
import { ConnectionError } from "../../connection/faults";
import type { Clock } from "../../connection/types";
import { strings } from "../../strings";
import { type Notice, NoticeBar } from "../../ui";
import { phoneClock, useAccount } from "../account/AccountProvider";
import { useRoster } from "../machines/MachinesProvider";
import { createFleet, type Fleet, type FleetState } from "./fleet";
import { createLastSession, type LastSession } from "./lastSession";
import { createMessages, type Messages } from "./messages";
import { createOpener, type Opener } from "./opener";

export type Worktrees = { readonly fleet: Fleet; readonly messages: Messages; readonly opener: Opener; readonly last: LastSession; readonly clock: Clock };

const WorktreesContext = createContext<Worktrees | null>(null);

/** Knows the worktrees and sessions of every computer while the app runs. Sits below the MachinesProvider. */
export function WorktreesProvider({ children, clock = phoneClock }: { children: ReactNode; /** Only tests give one. */ clock?: Clock }) {
  const engine = useEngine();
  const roster = useRoster();
  const { data } = useAccount();
  const [worktrees, setWorktrees] = useState<Worktrees | null>(null);
  useEffect(() => {
    const { network, app, continuity } = engine;
    const messages = createMessages(clock);
    const fleet = createFleet({
      engine, roster, clock, network, app, random: Math.random, kept: data,
      onRefused(name, error) {
        messages.say(error instanceof ConnectionError && error.status === 409 ? strings.home.laneChanged(name) : strings.home.laneFailed(name));
      },
    });
    const last = createLastSession({ continuity, network, stored: data, say: messages.say });
    setWorktrees({ fleet, messages, last, clock, opener: createOpener(fleet, messages) });
    return () => {
      last.dispose();
      fleet.dispose();
      messages.dispose();
    };
  }, [engine, roster, data, clock]);
  if (!worktrees) return null;
  return (
    <WorktreesContext.Provider value={worktrees}>
      <View style={styles.fill}>
        {children}
        <Notices />
      </View>
    </WorktreesContext.Provider>
  );
}

export function useWorktrees(): Worktrees {
  const worktrees = useContext(WorktreesContext);
  if (!worktrees) throw new Error("useWorktrees needs a WorktreesProvider above it");
  return worktrees;
}

export function useFleetState(): FleetState {
  const { fleet } = useWorktrees();
  return useSyncExternalStore(fleet.subscribe, fleet.state);
}

/** One bar for every screen: what was put away and can be undone, or what just happened. */
function Notices() {
  const { fleet, messages } = useWorktrees();
  const message = useSyncExternalStore(messages.subscribe, messages.current);
  const { notice: lane } = useFleetState();
  const say = strings.home;
  const undoable: Notice | null = lane && {
    id: `${lane.key}/${lane.action}`,
    message: say.putAwayOf(say.putAway[lane.action], lane.label),
    action: { label: say.undo, onPress: () => fleet.lanes.undo(lane.key) },
  };
  return <NoticeBar notice={undoable ?? message} />;
}

const styles = StyleSheet.create({ fill: { flex: 1 } });
