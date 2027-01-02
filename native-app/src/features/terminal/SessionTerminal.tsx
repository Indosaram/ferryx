import { type NavigationProp, useNavigation } from "@react-navigation/native";

import type { Link } from "../../connection/link";
import { strings } from "../../strings";
import { EmptyState } from "../../ui";
import { useMachine } from "../machines/MachinesProvider";
import type { TerminalParams } from "./screens";
import { Terminal, type TerminalHost } from "./Terminal";

/** What the screen of a session hands over: the part of its `SessionContentProps` (plan todo 13) a terminal needs. */
export type SessionTerminalProps = TerminalHost & {
  readonly target: { readonly machine: string; readonly sessionId: string; readonly daemonEpoch: string | null };
  /** As its computer lists it now, which may know the run that `target` does not name. */
  readonly session: { readonly daemonEpoch: string | null };
  readonly link: Link;
};

/** The terminal of an opened session: the `terminal` of `SessionContents`. */
export function SessionTerminal({ target: { machine, sessionId, daemonEpoch: named }, session, link, ...host }: SessionTerminalProps) {
  const navigation = useNavigation<NavigationProp<TerminalParams>>();
  const kind = useMachine(machine)?.target?.kind;
  const daemonEpoch = session.daemonEpoch ?? named;
  // Its computer names the run as soon as it lists the session.
  if (!kind || (kind === "account" && daemonEpoch === null)) return <EmptyState title={strings.terminal.ended.blocked} message={strings.terminal.ended.reasons.STALE_EPOCH} />;
  return <Terminal {...host} key={`${sessionId}/${daemonEpoch}`} link={link} target={{ kind, sessionId, daemonEpoch: daemonEpoch ?? "" }} onCustomizeKeys={() => navigation.navigate("TerminalKeys")} />;
}
