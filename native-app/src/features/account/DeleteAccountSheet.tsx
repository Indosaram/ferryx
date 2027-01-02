import type { NativeStackScreenProps } from "@react-navigation/native-stack";
import { useState } from "react";
import { StyleSheet, View } from "react-native";

import { strings } from "../../strings";
import { Button, haptic, Sheet, space, Text, TextField } from "../../ui";
import { useAccount } from "./AccountProvider";
import type { AccountParams } from "./screens";

/** What is left to do after a deletion that did not go through, in words. */
export function deleteError(error: unknown): string {
  const say = strings.account.remove.errors;
  const { code, status } = (error ?? {}) as { code?: string; status?: number };
  if (code === "CONFIRMATION_MISMATCH") return say.mismatch;
  if (code === "SUBSCRIPTION_ACTIVE") return say.subscription;
  if (code === "UNAUTHORIZED") return say.expired;
  if (code === "NOT_REMOVED_HERE") return say.notRemovedHere;
  return status === undefined ? say.unreachable : say.failed;
}

/** Deletes the account inside the app, once its address was typed. */
export function DeleteAccountSheet({ navigation }: NativeStackScreenProps<AccountParams, "DeleteAccount">) {
  const { remove } = useAccount();
  const [typed, setTyped] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string>();
  const say = strings.account.remove;
  const confirm = async () => {
    if (!typed.trim() || busy) return;
    setBusy(true);
    setError(undefined);
    try {
      // The account goes away with every screen of it, this one too.
      await remove(typed.trim());
      haptic("success");
    } catch (failure) {
      haptic("error");
      setError(deleteError(failure));
      setBusy(false);
    }
  };
  return (
    <Sheet title={say.title} onClose={navigation.goBack}>
      <View style={styles.body}>
        <Text color="textSecondary" style={styles.text}>
          {say.detail}
        </Text>
        <TextField
          testID="confirm-email"
          label={say.email}
          value={typed}
          onChangeText={setTyped}
          error={error}
          disabled={busy}
          inputMode="email"
          autoCapitalize="none"
          autoComplete="off"
          autoCorrect={false}
          returnKeyType="done"
        />
        <View style={styles.actions}>
          <Button testID="confirm-delete" wide kind="destructive" label={say.confirm} busy={busy} disabled={!typed.trim()} onPress={() => void confirm()} />
          <Button testID="cancel-delete" wide label={strings.account.cancel} disabled={busy} onPress={navigation.goBack} />
        </View>
      </View>
    </Sheet>
  );
}

const styles = StyleSheet.create({
  body: { gap: space.l },
  text: { paddingHorizontal: space.l },
  actions: { paddingHorizontal: space.l, gap: space.s },
});
