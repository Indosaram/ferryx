import { type NavigationProp, StackActions, useNavigation } from "@react-navigation/native";
import { useEffect, useState } from "react";

import { push } from "../../../modules/ferryx-push";
import { useAccount } from "../account/AccountProvider";
import { useRosterState } from "../machines/MachinesProvider";
import type { MachineParams } from "../machines/screens";
import { type AlertLink, alertLinkOf } from "./link";

type Waiting = { link: Exclude<AlertLink, { panel: "mail" }>; grant: string };

/**
 * Opens what a tapped alert is about, also when the tap started the app. `openMail` gets the links of
 * mail alerts (plan todo 21); without it the tap opens the app where it was.
 */
export function useAlertTaps(openMail?: (url: string) => void): void {
  const navigation = useNavigation<NavigationProp<MachineParams>>();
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
    if (machine) navigation.navigate("Machine", { machine: machine.key, alert: waiting.link });
    else navigation.dispatch(StackActions.popTo("Machines"));
  }, [waiting, machines, read, data, navigation]);
}
