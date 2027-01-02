import type { NativeStackScreenProps } from "@react-navigation/native-stack";
import { CameraView, useCameraPermissions } from "expo-camera";
import { useEffect, useRef, useState } from "react";
import { Linking, StyleSheet, View } from "react-native";
import { useSafeAreaInsets } from "react-native-safe-area-context";

import { strings } from "../../strings";
import { Button, EmptyState, haptic, space, Text, useTheme } from "../../ui";
import { useAccount } from "../account/AccountProvider";
import { scannedCode } from "./joinCode";
import type { MachineParams } from "./screens";

/** Reads the QR code of the link a computer shows. */
export function ScanCodeScreen({ navigation }: NativeStackScreenProps<MachineParams, "ScanCode">) {
  const { session } = useAccount();
  const { colors } = useTheme();
  const insets = useSafeAreaInsets();
  const [permission, ask] = useCameraPermissions();
  const [error, setError] = useState<string | null>(null);
  const done = useRef(false);
  const say = strings.machines.scanner;
  const undecided = permission !== null && !permission.granted && permission.canAskAgain;
  const asked = useRef(false);
  useEffect(() => {
    if (!undecided || asked.current) return;
    asked.current = true;
    void ask();
  }, [undecided, ask]);

  const read = (text: string) => {
    if (done.current) return;
    const found = scannedCode(text, session()?.origin ?? "");
    if ("error" in found) return setError(strings.machines.addComputer.errors[found.error]);
    done.current = true;
    haptic("success");
    navigation.popTo("AddComputer", { scanned: found.code });
  };

  if (!permission) return null;
  if (!permission.granted) {
    return (
      <View style={styles.fill}>
        <EmptyState title={say.title} message={say.blocked} action={permission.canAskAgain ? undefined : { label: say.settings, onPress: () => void Linking.openSettings().catch(() => {}) }} />
        <View style={[styles.foot, { paddingBottom: insets.bottom + space.l }]}>
          <Button testID="type-instead" wide label={say.typeInstead} onPress={navigation.goBack} />
        </View>
      </View>
    );
  }
  return (
    <View style={styles.fill}>
      <CameraView testID="camera" style={styles.fill} facing="back" barcodeScannerSettings={{ barcodeTypes: ["qr"] }} onBarcodeScanned={({ data }) => read(data)} />
      <View style={[styles.foot, { backgroundColor: colors.screen, paddingBottom: insets.bottom + space.l }]}>
        <View style={styles.words}>
          <Text variant="secondary" color={error ? "danger" : "textSecondary"} accessibilityLiveRegion="polite" style={styles.centered}>
            {error ?? say.hint}
          </Text>
        </View>
        <Button testID="type-instead" wide label={say.typeInstead} onPress={navigation.goBack} />
      </View>
    </View>
  );
}

const styles = StyleSheet.create({
  fill: { flex: 1 },
  foot: { paddingHorizontal: space.l, paddingTop: space.l, gap: space.m },
  // Two lines, so that an error does not move the button.
  words: { minHeight: 42, justifyContent: "center" },
  centered: { textAlign: "center" },
});
