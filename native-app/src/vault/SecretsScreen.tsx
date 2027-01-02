import { useCallback, useEffect, useState } from "react";
import { Alert, StyleSheet, View } from "react-native";

import { deleteSecret, saveSecret, secretNames } from "../../modules/ferryx-secure";
import { strings } from "../strings";
import { Button, ErrorNote, haptic, IconButton, Loading, Row, RowGroup, Screen, space, Text, TextField } from "../ui";

const say = strings.vault.secrets;
const NAME = /^[A-Za-z0-9_.-]{1,200}$/;

function secretError(error: unknown): string {
  const { code } = (error ?? {}) as { code?: string };
  return say.errors[code as keyof typeof say.errors] ?? say.failed;
}

/** The secrets on this phone that agents may ask for. Only their names are ever read back. */
export function SecretsScreen() {
  const [names, setNames] = useState<string[] | null>(null);
  const [name, setName] = useState("");
  const [value, setValue] = useState("");
  const [busy, setBusy] = useState<"save" | "delete" | null>(null);
  const [error, setError] = useState<string | null>(null);

  const read = useCallback(async () => {
    try {
      setNames(await secretNames());
      setError((before) => (before === say.failed ? null : before));
    } catch (failure) {
      setError(secretError(failure));
    }
  }, []);
  useEffect(() => void read(), [read]);

  const change = async (verb: "save" | "delete", work: () => Promise<void>) => {
    setBusy(verb);
    setError(null);
    try {
      await work();
      haptic("success");
      if (verb === "save") setName("");
    } catch (failure) {
      haptic("error");
      setError(secretError(failure));
    }
    // Also after a failure: replacing a secret removes the old one first.
    await read();
    setBusy(null);
  };

  const wanted = name.trim();
  const save = () => {
    const secret = value;
    const store = () => {
      // It is in the store or nowhere.
      setValue("");
      void change("save", () => saveSecret(wanted, secret));
    };
    if (!NAME.test(wanted)) return setError(say.errors.INVALID_SECRET_NAME);
    if (!names?.includes(wanted)) return store();
    Alert.alert(say.replaceQuestion(wanted), say.replaceDetail, [
      { text: say.cancel, style: "cancel" },
      { text: say.replace, style: "destructive", onPress: store },
    ]);
  };
  const askRemove = (saved: string) =>
    Alert.alert(say.removeQuestion(saved), say.removeDetail, [
      { text: say.cancel, style: "cancel" },
      { text: say.delete, style: "destructive", onPress: () => void change("delete", () => deleteSecret(saved)) },
    ]);

  return (
    <Screen testID="secrets">
      <Text variant="secondary" color="textSecondary" style={styles.words}>
        {say.detail}
      </Text>
      {names === null ? (
        error ? null : <Loading label={say.loading} />
      ) : (
        <RowGroup>
          {names.length === 0 ? (
            <Row testID="secrets-empty" title={say.empty} />
          ) : (
            names.map((saved) => (
              <View key={saved} style={styles.row}>
                <View style={styles.fill}>
                  <Row icon="lock" title={saved} />
                </View>
                <IconButton testID={`secret-delete-${saved}`} icon="delete" label={say.remove(saved)} color="textSecondary" disabled={busy !== null} onPress={() => askRemove(saved)} />
              </View>
            ))
          )}
        </RowGroup>
      )}
      {error ? (
        <View style={styles.error}>
          <ErrorNote message={error} action={names === null ? { label: strings.machines.retry, onPress: () => void read() } : undefined} />
        </View>
      ) : null}
      <View style={styles.form}>
        <Text variant="headline" accessibilityRole="header" style={styles.inset}>
          {say.add}
        </Text>
        <TextField testID="secret-name" label={say.name} help={say.nameHelp} code autoCapitalize="none" autoCorrect={false} spellCheck={false} autoComplete="off" value={name} disabled={busy !== null} onChangeText={setName} />
        <TextField testID="secret-value" label={say.value} code secureTextEntry autoCapitalize="none" autoCorrect={false} spellCheck={false} autoComplete="off" textContentType="none" value={value} disabled={busy !== null} onChangeText={setValue} />
        <View style={styles.inset}>
          <Button testID="secret-save" kind="primary" wide label={say.save} busy={busy === "save"} disabled={busy !== null || names === null || wanted === "" || value === ""} onPress={save} />
        </View>
      </View>
    </Screen>
  );
}

const styles = StyleSheet.create({
  words: { paddingHorizontal: space.l, paddingBottom: space.l },
  row: { flexDirection: "row", alignItems: "center", paddingRight: space.s },
  fill: { flex: 1 },
  error: { paddingBottom: space.xl },
  form: { gap: space.l },
  inset: { paddingHorizontal: space.l },
});
