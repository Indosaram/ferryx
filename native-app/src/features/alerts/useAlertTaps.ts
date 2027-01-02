import { type NavigationProp, StackActions, useNavigation } from "@react-navigation/native";
import { useEffect, useState } from "react";

import { push } from "../../../modules/ferryx-push";
import { useAccount } from "../account/AccountProvider";
import { useRosterState } from "../machines/MachinesProvider";
import { jumpTo } from "../chat/transcript/jumps";
import type { MachineParams } from "../machines/screens";
import type { WorktreeParams } from "../worktrees/screens";
import { type AlertLink, alertLinkOf } from "./link";

/** The session that a link is about. The supervisor's own links have none. */
function sessionIn(link: Waiting["link"]): { sessionId: string; messageId: string | null } | null {
  if (link.panel === "chat") return "sessionId" in link ? link : null;
  return link.sessionRef === null ? null : { sessionId: link.sessionRef.slice(link.sessionRef.indexOf(":") + 1), messageId: null };
}

type Waiting = { link: Exclude<AlertLink, { panel: "mail" }>; grant: string };

/**
 * Opens what a tapped alert is about, also when the tap started the app. `openMail` gets the links of
 * mail alerts (plan todo 21); without it the tap opens the app where it was.
 */
export function useAlertTaps(openMail?: (url: string) => void): void {
  const navigation = useNavigation<NavigationProp<MachineParams & WorktreeParams>>();
  const { data } = useAccount();
  const { machines, read } = useRosterState();
  const [waiting, setWaiting] = useState<Waiting | null>(null);

  useEffect(() => {
    let active = true;
    const take = async () => {
      const tap = await push.takeTap();
      if (!active) return;
      const link = tap && alertLinkOf(tap.url);
      if (!link) return;
      if (link.panel === "mail") openMail?.(link.url);
      else setWaiting({ link, grant: tap.grant });
    };
    const look = () => void take().catch((error: Error) => console.warn("A tapped alert could not be read", error.message));
    const tapped = push.addListener("tap", look);
    look();
    return () => {
      active = false;
      tapped.remove();
    };
  }, [openMail]);

  useEffect(() => {
    if (!waiting) return;
    const senders = data.alertHosts().filter((hostId) => waiting.grant === "" || data.alerts(hostId).grant === waiting.grant);
    // An alert that names no computer is only clear when a single one sends any.
    const sender = senders.length === 1 ? senders[0] : undefined;
    const machine = machines.find(({ key }) => key === `account:${sender}` || key === `paired:${sender}`);
    // After a start, the computers of the account are not known yet.
    if (!machine && sender !== undefined && read !== "done") return;
    setWaiting(null);
    if (!machine) return navigation.dispatch(StackActions.popTo("Machines"));
    const session = sessionIn(waiting.link);
    if (!session) return navigation.navigate("Machine", { machine: machine.key });
    const { sessionId, messageId } = session;
    if (messageId !== null) jumpTo(machine.key, sessionId, messageId);
    // The screen finds the worktree once the computer lists its sessions.
    navigation.navigate("Session", { machine: machine.key, sessionId, daemonEpoch: null, workspaceId: "", worktreeSlug: null, worktree: null, title: "" });
  }, [waiting, machines, read, data, navigation]);
}
