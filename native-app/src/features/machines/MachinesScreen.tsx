import type { NativeStackScreenProps } from "@react-navigation/native-stack";
import { useLayoutEffect, useSyncExternalStore } from "react";
import { Alert, StyleSheet, View } from "react-native";

import { strings } from "../../strings";
import { useEngine } from "../../connection/ConnectionProvider";
import { EmptyState, ErrorNote, haptic, headerActions, List, Loading, Row, Screen, space, Text } from "../../ui";
import { useAccount, usePhoneData, useSignedIn } from "../account/AccountProvider";
import { askSignOut } from "../account/askSignOut";
import { PlanLimitNotice } from "../account/PlanLimitNotice";
import { canRetry, detailOf, problemOf, statusOf } from "./describe";
import { useRoster, useRosterState } from "./MachinesProvider";
import type { Machine } from "./machine";
import type { MachineParams, Navigate } from "./screens";

type Props = Pick<NativeStackScreenProps<MachineParams, "Machines">, "navigation"> & {
  /** What the person should know about this phone's stored state. */
  notices: readonly string[];
};

/** The first screen of a signed-in phone: every computer, and what its agents do. */
export function MachinesScreen({ navigation, notices }: Props) {
  const roster = useRoster();
  const { read, failed, refreshing, machines, plan, joining } = useRosterState();
  const { signOut } = useAccount();
  const signedIn = useSignedIn();
  const { network } = useEngine();
  const phoneOnline = useSyncExternalStore(network.subscribe, network.online);
  const keyMissing = usePhoneData((data) => data.attachIdentity() === "importing");
  const say = strings.machines;

  useLayoutEffect(() => {
    if (!signedIn) return;
    navigation.setOptions(
      headerActions([
        ...(plan ? [] : [{ icon: "add", label: say.add, onPress: () => navigation.navigate("AddComputer") } as const]),
        { icon: "person", label: strings.account.open, onPress: () => navigation.navigate("Account") },
      ]),
    );
  }, [navigation, signedIn, plan, say.add]);

  if (plan) return <PlanLimitNotice limit={plan} busy={refreshing} onRetry={() => void roster.refresh()} onSignOut={() => askSignOut(signOut)} />;
  // What was listed last is there at once, whatever the service does.
  const waits = machines.length === 0;
  if (waits && read === "loading") return <Loading label={say.loading} />;
  if (waits && read === "slow") {
    return (
      <Screen>
        <View style={styles.slow}>
          <Loading label={say.loading} inline />
          <ErrorNote message={say.slow} action={{ label: say.retry, onPress: () => void roster.refresh() }} />
          <Row icon="link" title={say.details} opens onPress={() => navigation.navigate("ConnectionDetails", {})} />
        </View>
      </Screen>
    );
  }
  const joiningRow = joining && !machines.some(({ name }) => name === joining);
  const offline = !joining && machines.length > 0 && machines.every((machine) => statusOf(machine).kind === "offline");
  const empty = signedIn
    ? { title: say.none, message: say.noneDetail, action: { label: say.add, onPress: () => navigation.navigate("AddComputer") } }
    : { title: say.nonePaired, message: say.nonePairedDetail };
  return (
    <List
      testID="machines"
      data={machines}
      keyOf={(machine) => machine.key}
      estimatedItemSize={76}
      refreshing={refreshing}
      onRefresh={() => void roster.refresh()}
      renderItem={(machine) => <MachineRow machine={machine} joining={machine.name === joining} navigation={navigation} />}
      header={
        <View style={styles.notes}>
          {notices.map((notice) => (
            <ErrorNote key={notice} message={notice} />
          ))}
          {keyMissing ? <ErrorNote message={strings.migration.keyMissing} /> : null}
          {read === "slow" ? <ErrorNote message={say.slow} action={{ label: say.retry, onPress: () => void roster.refresh() }} /> : null}
          {failed ? <ErrorNote message={phoneOnline ? say.failed : say.phoneOffline} action={{ label: say.retry, onPress: () => void roster.refresh() }} /> : null}
          {offline && (phoneOnline || !failed) ? (
            <Text testID="all-offline" variant="secondary" color="textSecondary" style={styles.note}>
              {phoneOnline ? say.allOffline : say.phoneOffline}
            </Text>
          ) : null}
          {/* Takes the place its row will have, so that nothing moves when it comes. */}
          {joiningRow ? <Row testID="joining" icon="computer" title={joining} detail={say.joining} status={{ kind: "working", label: say.status.connecting }} /> : null}
        </View>
      }
      empty={failed || joining ? undefined : <EmptyState {...empty} />}
    />
  );
}

function MachineRow({ machine, joining, navigation }: { machine: Machine; joining: boolean; navigation: Navigate }) {
  const roster = useRoster();
  const say = strings.machines;
  const retry = () => {
    haptic("select");
    roster.retry(machine.key);
  };
  const failing = canRetry(machine);
  const status = statusOf(machine);
  const coming = joining && status.kind === "offline";
  return (
    <View>
      <Row
        testID={`machine-${machine.key}`}
        icon="computer"
        title={machine.name}
        detail={coming ? say.joining : detailOf(machine)}
        value={machine.lastUsed ? say.lastUsed : undefined}
        status={coming ? { kind: "working", label: say.status.connecting } : status}
        opens
        onPress={() => navigation.navigate("Machine", { machine: machine.key })}
        menu={[
          ...(failing ? [{ label: say.retry, icon: "refresh", onSelect: retry } as const] : []),
          { label: say.details, icon: "link", onSelect: () => navigation.navigate("ConnectionDetails", { machine: machine.key }) },
          ...(machine.listed === null ? [{ label: say.remove, icon: "delete", destructive: true, onSelect: () => askRemove(machine, roster.forget) } as const] : []),
        ]}
      />
      {failing ? <ErrorNote message={problemOf(machine)} action={{ label: say.retry, onPress: retry }} /> : null}
    </View>
  );
}

/** Asks before this phone forgets a computer. */
export function askRemove(machine: Machine, remove: (machine: Machine) => Promise<void>, then?: () => void): void {
  const say = strings.machines;
  Alert.alert(say.removeQuestion(machine.name), say.removeDetail, [
    { text: say.cancel, style: "cancel" },
    {
      text: say.remove,
      style: "destructive",
      onPress: () => {
        haptic("warning");
        then?.();
        remove(machine).catch((error: unknown) => console.warn("A computer was not removed", (error as Error).name));
      },
    },
  ]);
}

const styles = StyleSheet.create({
  slow: { gap: space.m },
  notes: { gap: space.s },
  note: { paddingHorizontal: space.l, paddingVertical: space.s },
});
