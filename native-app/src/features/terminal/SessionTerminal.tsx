import { type NavigationProp, useNavigation } from "@react-navigation/native";

import { strings } from "../../strings";
import { EmptyState } from "../../ui";
import { useMachine } from "../machines/MachinesProvider";
import type { WorktreeParams } from "../worktrees/screens";
import type { SessionContentProps } from "../worktrees/sessionContent";
import { targetOf } from "../worktrees/target";
import type { TerminalParams } from "./screens";
import { Terminal, type TerminalHost } from "./Terminal";

/** The terminal of an opened session: the `terminal` of `SessionContents`. */
export function SessionTerminal({ target: { machine }, session: { sessionId, daemonEpoch }, place, link, ...host }: SessionContentProps & TerminalHost) {
  const navigation = useNavigation<NavigationProp<TerminalParams & WorktreeParams>>();
  const kind = useMachine(machine)?.target?.kind;
  // An account names the run of the daemon it means. Its computer tells it with the next list of sessions.
  if (!kind || (kind === "account" && daemonEpoch === null)) return <EmptyState title={strings.terminal.ended.blocked} message={strings.terminal.ended.reasons.STALE_EPOCH} />;
  /** In the order of the bar above the terminal. */
  const toNeighbour = (direction: "next" | "previous") => {
    const all = [...place.sessions].sort((a, b) => a.sessionId.localeCompare(b.sessionId));
    const to = all[all.findIndex((other) => other.sessionId === sessionId) + (direction === "next" ? 1 : -1)];
    if (to) navigation.navigate("Session", targetOf(place, to));
  };
  return (
    <Terminal
      {...host}
      key={`${sessionId}/${daemonEpoch}`}
      link={link}
      target={{ kind, sessionId, daemonEpoch: daemonEpoch ?? "" }}
      onNeighbour={toNeighbour}
      onCustomizeKeys={() => navigation.navigate("TerminalKeys")}
    />
  );
}
