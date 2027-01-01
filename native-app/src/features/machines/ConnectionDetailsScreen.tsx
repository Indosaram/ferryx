import type { NativeStackScreenProps } from "@react-navigation/native-stack";
import { useSyncExternalStore } from "react";
import { View } from "react-native";

import { RouteBadge } from "../../connection/ConnectionStrip";
import { useConnection, useEngine, usePreferences } from "../../connection/ConnectionProvider";
import type { Target } from "../../connection/types";
import { strings } from "../../strings";
import { Button, ErrorNote, Row, RowGroup, Screen, space, SwitchRow } from "../../ui";
import { usePhoneData, useSignedIn } from "../account/AccountProvider";
import { lastSeen, problemOf, statusOf, systemOf } from "./describe";
import { useMachine, useRoster, useRosterState } from "./MachinesProvider";
import type { Machine } from "./machine";
import type { MachineParams } from "./screens";

/** How this phone reaches the account service and, when one is named, a computer. */
export function ConnectionDetailsScreen({ route }: NativeStackScreenProps<MachineParams, "ConnectionDetails">) {
  const { network } = useEngine();
  const roster = useRoster();
  const { failed, read } = useRosterState();
  const online = useSyncExternalStore(network.subscribe, network.online);
  const signedIn = useSignedIn();
  const origin = usePhoneData((data) => data.session()?.origin ?? data.accountOrigin());
  const email = usePhoneData((data) => data.accountEmail());
  const keyReady = usePhoneData((data) => data.attachIdentity() === "ready");
  const machine = useMachine(route.params.machine ?? "");
  const say = strings.machines.connection;
  return (
    <Screen testID="connection-details">
      {machine?.target ? <MachineDetails machine={machine} target={machine.target} /> : null}
      <RowGroup>
        <Row testID="network" title={say.network} value={online ? say.connected : say.noNetwork} />
        <Row testID="service" title={say.service} detail={origin.replace(/^https?:\/\//, "")} />
        <Row testID="account-state" title={say.account} detail={signedIn ? (email ?? strings.account.noEmail) : say.signedOut} />
        <Row testID="phone-key" title={say.phoneKey} value={keyReady ? say.keyReady : say.keyMissing} />
      </RowGroup>
      {signedIn && (failed || read !== "done") ? (
        <ErrorNote message={failed ? strings.machines.failed : strings.machines.slow} action={{ label: strings.machines.retry, onPress: () => void roster.refresh() }} />
      ) : null}
    </Screen>
  );
}

function MachineDetails({ machine, target }: { machine: Machine; target: Target }) {
  const link = useConnection(target);
  const [preferences, setPreferences] = usePreferences(target);
  const say = strings.machines.connection;
  const addresses = target.kind === "paired" ? target.computer.hints.filter(({ type }) => type !== "relay").map(({ url }) => url.replace(/^https?:\/\//, "")) : [];
  const status = statusOf(machine);
  const system = systemOf(machine.platform);
  return (
    <>
      <RowGroup title={machine.name}>
        <Row testID="machine-status" title={say.state} detail={status.kind === "offline" ? lastSeen(machine.lastSeenAt) : undefined} status={status} />
        <Row testID="latency" title={say.latency} value={machine.latencyMs === null ? say.unknown : strings.machines.milliseconds(Math.round(machine.latencyMs))} />
        {system ? <Row title={say.system} value={system} /> : null}
        {addresses.length > 0 ? <Row title={say.addresses} detail={addresses.join(", ")} /> : null}
        {target.kind === "account" ? (
          <SwitchRow testID="direct-path" title={say.directPath} detail={say.directPathDetail} on={preferences.directPath} onChange={(directPath) => setPreferences({ ...preferences, directPath })} />
        ) : null}
      </RowGroup>
      <View style={{ paddingHorizontal: space.l, paddingBottom: space.xl, gap: space.s }}>
        <RouteBadge link={link} target={target} />
      </View>
      {status.kind === "failed" ? <ErrorNote message={problemOf(machine)} /> : null}
      <View style={{ paddingHorizontal: space.l, paddingBottom: space.xl }}>
        <Button testID="reconnect" wide label={strings.connection.tryAgain} onPress={() => link?.restart()} />
      </View>
    </>
  );
}
