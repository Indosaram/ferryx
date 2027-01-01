import type { NativeStackScreenProps } from "@react-navigation/native-stack";
import { useEffect, useRef, useState } from "react";
import { StyleSheet, View } from "react-native";

import { strings } from "../../strings";
import { Button, haptic, Screen, space, Text, TextField } from "../../ui";
import { useAccount } from "../account/AccountProvider";
import { enteredCode, joinError } from "./joinCode";
import type { MachineParams } from "./screens";

/** Finds the computer that waits with a code. The scanner comes back here with the one it read. */
export function AddComputerScreen({ navigation, route }: NativeStackScreenProps<MachineParams, "AddComputer">) {
  const { service, session, refused } = useAccount();
  const [typed, setTyped] = useState("");
  const [finding, setFinding] = useState(false);
  const [error, setError] = useState<string>();
  const say = strings.machines.addComputer;

  const find = async (text: string) => {
    const signedIn = session();
    if (finding || !signedIn) return;
    const entered = enteredCode(text, signedIn.origin);
    if (!entered || "error" in entered) {
      haptic("error");
      return setError(entered ? say.errors[entered.error] : say.errors.code);
    }
    setFinding(true);
    setError(undefined);
    try {
      const request = await service.findRequest(signedIn, entered.code);
      navigation.navigate("ApproveComputer", { code: entered.code, request });
    } catch (failure) {
      if (refused(signedIn, failure)) return;
      haptic("error");
      setError(joinError(failure));
    } finally {
      setFinding(false);
    }
  };

  const latest = useRef(find);
  latest.current = find;
  const { scanned } = route.params ?? {};
  useEffect(() => {
    if (!scanned) return;
    navigation.setParams({ scanned: undefined });
    setTyped(scanned);
    void latest.current(scanned);
  }, [navigation, scanned]);

  return (
    <Screen testID="add-computer">
      <View style={styles.page}>
        <Text style={styles.text}>{say.intro}</Text>
        <TextField
          testID="join-code"
          label={say.code}
          placeholder={say.placeholder}
          value={typed}
          onChangeText={(text) => {
            setTyped(text);
            setError(undefined);
          }}
          error={error}
          disabled={finding}
          code
          autoCapitalize="characters"
          autoComplete="off"
          autoCorrect={false}
          returnKeyType="done"
          onSubmitEditing={() => void find(typed)}
        />
        <View style={styles.actions}>
          <Button testID="find-computer" kind="primary" wide label={say.find} busy={finding} disabled={!typed.trim()} onPress={() => void find(typed)} />
          <Button testID="open-scanner" wide icon="scan" label={say.scan} disabled={finding} onPress={() => navigation.navigate("ScanCode")} />
        </View>
        <Text variant="secondary" color="textSecondary" style={styles.text}>
          {say.desktop}
        </Text>
      </View>
    </Screen>
  );
}

const styles = StyleSheet.create({
  page: { gap: space.l },
  text: { paddingHorizontal: space.l },
  actions: { paddingHorizontal: space.l, gap: space.s },
});
