import type { NativeStackScreenProps } from "@react-navigation/native-stack";
import { useEffect, useRef, useState } from "react";
import { Platform, StyleSheet, View } from "react-native";

import { scanCode } from "../../../modules/ferryx-scanner";
import { strings } from "../../strings";
import { Button, haptic, Screen, space, Text, TextField } from "../../ui";
import { useAccount } from "../account/AccountProvider";
import { enteredCode, joinError, scannedCode } from "./joinCode";
import type { MachineParams } from "./screens";

/** Finds the computer that waits with a code. The scanner comes back here with the one it read. */
export function AddComputerScreen({ navigation, route }: NativeStackScreenProps<MachineParams, "AddComputer">) {
  const { service, session, refused } = useAccount();
  const [typed, setTyped] = useState("");
  const [finding, setFinding] = useState(false);
  const [opening, setOpening] = useState(false);
  const [error, setError] = useState<string>();
  const findingRef = useRef(false);
  const scanningRef = useRef(false);
  const mounted = useRef(true);
  useEffect(() => () => { mounted.current = false; }, []);
  const say = strings.machines.addComputer;

  const find = async (text: string) => {
    const signedIn = session();
    if (findingRef.current || !signedIn) return;
    const entered = enteredCode(text, signedIn.origin);
    if (!entered || "error" in entered) {
      haptic("error");
      return setError(entered ? say.errors[entered.error] : say.errors.code);
    }
    findingRef.current = true;
    setFinding(true);
    setError(undefined);
    try {
      const request = await service.findRequest(signedIn, entered.code);
      if (mounted.current) navigation.navigate("ApproveComputer", { code: entered.code, request });
    } catch (failure) {
      if (refused(signedIn, failure)) return;
      if (!mounted.current) return;
      haptic("error");
      setError(joinError(failure));
    } finally {
      findingRef.current = false;
      if (mounted.current) setFinding(false);
    }
  };

  const scan = async () => {
    if (Platform.OS !== "android") return navigation.navigate("ScanCode");
    if (scanningRef.current || findingRef.current) return;
    scanningRef.current = true;
    setError(undefined);
    setOpening(true);
    try {
      const text = await scanCode();
      if (!mounted.current || text === null) return;
      const found = scannedCode(text, session()?.origin ?? "");
      if ("error" in found) {
        haptic("error");
        return setError(say.errors[found.error]);
      }
      haptic("success");
      navigation.setParams({ scanned: found.code });
    } catch {
      if (!mounted.current) return;
      haptic("error");
      setError(strings.machines.scanner.unavailable);
    } finally {
      scanningRef.current = false;
      if (mounted.current) setOpening(false);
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
          <Button testID="open-scanner" wide icon="scan" label={say.scan} busy={opening} disabled={finding} onPress={() => void scan()} />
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
