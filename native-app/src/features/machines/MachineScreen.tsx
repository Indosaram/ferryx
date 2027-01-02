import { type NavigationProp, useNavigation } from "@react-navigation/native";
import type { NativeStackScreenProps } from "@react-navigation/native-stack";
import { type ComponentType, useEffect, useLayoutEffect } from "react";
import { StyleSheet, View } from "react-native";

import { useConnection, useLinkState } from "../../connection/ConnectionProvider";
import { ConnectionStrip } from "../../connection/ConnectionStrip";
import type { Link } from "../../connection/link";
import type { Target } from "../../connection/types";
import { strings } from "../../strings";
import { EmptyState, type HeaderAction, headerActions, Row, RowGroup, space } from "../../ui";
import { useAccount } from "../account/AccountProvider";
import { lastSeen, statusOf, systemOf } from "./describe";
import { useMachine, useRoster } from "./MachinesProvider";
import { askRemove } from "./MachinesScreen";
import type { Machine } from "./machine";
import type { MachineParams } from "./screens";

/** What the screen of an open computer shows. */
export type MachineContent = ComponentType<{ target: Target; link: Link | null; machine: Machine }>;

type Props = NativeStackScreenProps<MachineParams, "Machine"> & { Content: MachineContent };

/** One computer: what stops its connection, or what is on it. */
export function MachineScreen({ navigation, route, Content }: Props) {
  const roster = useRoster();
  const machine = useMachine(route.params.machine);
  const say = strings.machines;
  const key = machine?.key;
  useEffect(() => {
    const opened = roster.state().machines.find((known) => known.key === key);
    if (opened) roster.opened(opened);
  }, [roster, key]);
  useLayoutEffect(() => {
    if (!machine) return;
    const menu = [
      { label: say.tools, icon: "computer", onSelect: () => navigation.navigate("MachineTools", { machine: machine.key }) },
      { label: strings.alerts.title, icon: "notifications", onSelect: () => navigation.navigate("Alerts", { machine: machine.key }) },
      { label: say.details, icon: "link", onSelect: () => navigation.navigate("ConnectionDetails", { machine: machine.key }) },
      ...(machine.listed === null ? [{ label: say.remove, icon: "delete", destructive: true, onSelect: () => askRemove(machine, roster.forget, navigation.goBack) } as const] : []),
    ] as const;
    const actions: HeaderAction[] = [{ icon: "more", label: machine.name, menu }];
    navigation.setOptions({ title: machine.name, ...headerActions(actions) });
  }, [navigation, machine, roster, say]);
  if (!machine) return <EmptyState title={say.gone} />;
  if (!machine.target) {
    return (
      <EmptyState
        title={say.status.unpaired}
        message={strings.connection.phoneUnknown(machine.name)}
        action={{ label: say.pairAgain, onPress: () => askRemove(machine, roster.forget, () => navigation.popToTop()) }}
      />
    );
  }
  return <OpenMachine machine={machine} target={machine.target} navigation={navigation} Content={Content} />;
}

function OpenMachine({ machine, target, navigation, Content }: Pick<Props, "navigation"> & { machine: Machine; target: Target; Content: MachineContent }) {
  const roster = useRoster();
  const { signInAgain } = useAccount();
  const link = useConnection(target);
  const state = useLinkState(link);
  const say = strings.machines;
  if (link && state?.phase.name === "stopped" && state.phase.fault.code === "UPDATE_REQUIRED") {
    return <EmptyState title={say.update.title} message={say.update.detail(machine.name)} action={{ label: say.update.check, onPress: link.restart }} />;
  }
  /** The pairing that the computer refuses goes first, so that the sign-in makes a new one. */
  const onSignIn = async () => {
    navigation.popToTop();
    await roster.forget(machine).catch((error: unknown) => console.warn("A computer was not removed", (error as Error).name));
    if (target.kind === "account") signInAgain();
  };
  return (
    <View style={styles.fill}>
      <ConnectionStrip link={link} target={target} onSignIn={() => void onSignIn()} />
      <Content target={target} link={link} machine={machine} />
    </View>
  );
}

/** The computer itself: its state, its agents, and the ways to its resources and connection. */
export function MachineSummary({ machine, target }: { machine: Machine; target: Target }) {
  const navigation = useNavigation<NavigationProp<MachineParams>>();
  const say = strings.machines;
  const { agents } = machine;
  const status = statusOf(machine);
  const system = systemOf(machine.platform);
  const seen = status.kind === "offline" ? lastSeen(machine.lastSeenAt) : undefined;
  return (
    <View style={styles.summary}>
      <RowGroup>
        <Row testID="machine-state" icon="computer" title={target.name} detail={[system, seen].filter(Boolean).join(" · ") || undefined} status={status} />
      </RowGroup>
      <RowGroup title={say.agentsTitle} footer={agents && agents.running + agents.waiting === 0 ? say.noAgents : undefined}>
        <Row testID="agents-running" title={say.runningCount} value={agents ? String(agents.running) : "-"} />
        <Row testID="agents-waiting" title={say.waitingCount} value={agents ? String(agents.waiting) : "-"} />
      </RowGroup>
      <RowGroup>
        <Row testID="open-tools" icon="settings" title={say.tools} opens onPress={() => navigation.navigate("MachineTools", { machine: machine.key })} />
        <Row testID="open-alerts" icon="notifications" title={strings.alerts.title} opens onPress={() => navigation.navigate("Alerts", { machine: machine.key })} />
        <Row testID="open-details" icon="link" title={say.details} opens onPress={() => navigation.navigate("ConnectionDetails", { machine: machine.key })} />
      </RowGroup>
    </View>
  );
}

const styles = StyleSheet.create({ fill: { flex: 1 }, summary: { gap: space.xl, paddingVertical: space.l } });
