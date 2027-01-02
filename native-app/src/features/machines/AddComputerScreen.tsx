import type { NativeStackScreenProps } from "@react-navigation/native-stack";
import { useEffect, useRef, useState } from "react";
import { Platform, StyleSheet, View } from "react-native";

import { prepareScanner, scanCode } from "../../../modules/ferryx-scanner";
import { useEngine } from "../../connection/ConnectionProvider";
import { strings } from "../../strings";
import { Button, haptic, Screen, space, Text, TextField } from "../../ui";
import { useAccount } from "../account/AccountProvider";
import { enteredCode, joinError, scannedCode } from "./joinCode";
import type { MachineParams } from "./screens";

const DOWNLOAD_LIMIT_MS = 60_000;
const DOWNLOAD_RETRY_MS = 1_500;

/** Opens the scanner, and tries again while Play services still download it and `wanted` holds. */
async function openScanner(wanted: () => boolean): Promise<string | null> {
  const end = Date.now() + DOWNLOAD_LIMIT_MS;
  while (wanted()) {
    try {
      return await scanCode();
    } catch (failure) {
      if ((failure as { code?: string }).code !== "SCANNER_DOWNLOADING" || Date.now() >= end) throw failure;
      await new Promise((resolve) => setTimeout(resolve, DOWNLOAD_RETRY_MS));
    }
  }
  return null;
}

/** Finds the computer that waits with a code. The scanner comes back here with the one it read. */
export function AddComputerScreen({ navigation, route }: NativeStackScreenProps<MachineParams, "AddComputer">) {
  const { service, session, refused } = useAccount();
  const { app } = useEngine();
  const [typed, setTyped] = useState("");
  const [finding, setFinding] = useState(false);
  const [opening, setOpening] = useState(false);
  const [error, setError] = useState<string>();
  const findingRef = useRef(false);
  /** The scanner that is being opened. Whatever the person does instead makes it stale. */
  const attempt = useRef<object | null>(null);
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
    attempt.current = null;
    setOpening(false);
    setFinding(true);
    setError(undefined);
    try {
      const request = await service.findRequest(signedIn, entered.code);
      if (!navigation.isFocused()) return;
      navigation.navigate("ApproveComputer", { code: entered.code, request });
    } catch (failure) {
      if (refused(signedIn, failure) || !navigation.isFocused()) return;
      haptic("error");
      setError(joinError(failure));
    } finally {
      findingRef.current = false;
      setFinding(false);
    }
  };

  const scan = async () => {
    if (findingRef.current) return;
    if (Platform.OS !== "android") return navigation.navigate("ScanCode");
    if (attempt.current) return;
    const mine = {};
    attempt.current = mine;
    setError(undefined);
    setOpening(true);
    try {
      await prepareScanner();
      if (attempt.current !== mine || !navigation.isFocused() || !app.visible()) return;
      const text = await openScanner(() => attempt.current === mine && navigation.isFocused() && app.visible());
      if (attempt.current !== mine || text === null) return;
      const found = scannedCode(text, session()?.origin ?? "");
      if ("error" in found) {
        haptic("error");
        return setError(say.errors[found.error]);
      }
      haptic("success");
      navigation.setParams({ scanned: found.code });
    } catch (failure) {
      if (attempt.current !== mine || !navigation.isFocused() || !app.visible()) return;
      console.warn("The scanner did not open", failure instanceof Error ? failure.message : failure);
      haptic("error");
      setError(strings.machines.scanner.unavailable);
    } finally {
      if (attempt.current === mine) {
        attempt.current = null;
        setOpening(false);
      }
    }
  };

  useEffect(() => {
    const cancel = () => {
      attempt.current = null;
      setOpening(false);
    };
    const unsubscribe = navigation.addListener("blur", cancel);
    return () => {
      unsubscribe();
      attempt.current = null;
    };
  }, [navigation]);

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
