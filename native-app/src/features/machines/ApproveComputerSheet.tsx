import type { NativeStackScreenProps } from "@react-navigation/native-stack";
import { useRef, useState } from "react";
import { StyleSheet, View } from "react-native";

import { strings } from "../../strings";
import { Button, ErrorNote, haptic, Row, RowGroup, Sheet, space, Text } from "../../ui";
import { useAccount } from "../account/AccountProvider";
import { systemOf } from "./describe";
import { joinError } from "./joinCode";
import { useRoster } from "./MachinesProvider";
import type { MachineParams } from "./screens";

/** Shows who asks to join the account. Nothing joins before the person said so here. */
export function ApproveComputerSheet({ navigation, route }: NativeStackScreenProps<MachineParams, "ApproveComputer">) {
  const { code, request } = route.params;
  const { service, session, refused } = useAccount();
  const roster = useRoster();
  const [busy, setBusy] = useState<"approve" | "deny" | null>(null);
  const [error, setError] = useState<string | null>(null);
  const deciding = useRef(false);
  const say = strings.machines.addComputer;
  const decide = async (verb: "approve" | "deny") => {
    const signedIn = session();
    if (deciding.current || !signedIn) return;
    deciding.current = true;
    setBusy(verb);
    setError(null);
    try {
      await service[verb](signedIn, request, code);
      if (verb === "approve") roster.joined(request.name);
      if (!navigation.isFocused()) return;
      haptic(verb === "approve" ? "success" : "commit");
      if (navigation.getState().routes.some(({ name }) => name === "Machines")) navigation.popTo("Machines");
      else navigation.popToTop();
    } catch (failure) {
      if (refused(signedIn, failure)) return;
      deciding.current = false;
      setBusy(null);
      if (!navigation.isFocused()) return;
      haptic("error");
      setError(joinError(failure));
    }
  };
  return (
    <Sheet title={say.found} onClose={navigation.goBack}>
      <View style={styles.body}>
        <Text color="textSecondary" style={styles.text}>
          {say.detail}
        </Text>
        <View>
          <RowGroup>
            <Row title={say.name} value={request.name} />
            <Row title={say.code} value={code} />
            {request.platform ? <Row title={say.system} value={systemOf(request.platform)} /> : null}
            {request.address ? <Row title={say.address} value={request.address} /> : null}
          </RowGroup>
        </View>
        {error ? <ErrorNote message={error} /> : null}
        <View style={styles.actions}>
          <Button testID="approve" kind="primary" wide label={say.approve} busy={busy === "approve"} disabled={busy !== null} onPress={() => void decide("approve")} />
          <Button testID="deny" wide label={say.deny} busy={busy === "deny"} disabled={busy !== null} onPress={() => void decide("deny")} />
        </View>
      </View>
    </Sheet>
  );
}

const styles = StyleSheet.create({
  body: { gap: space.m },
  text: { paddingHorizontal: space.l },
  actions: { paddingHorizontal: space.l, gap: space.s },
});
