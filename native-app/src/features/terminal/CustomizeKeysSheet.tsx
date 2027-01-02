import type { NativeStackScreenProps } from "@react-navigation/native-stack";
import { useState } from "react";
import { StyleSheet, View } from "react-native";

import { strings } from "../../strings";
import { Button, ErrorNote, IconButton, Row, RowGroup, Screen, Sheet, space, Text, TextField } from "../../ui";
import { CHORD_KEYS } from "./keys";
import type { TerminalParams } from "./screens";
import { addFavoriteKey, BUILTIN_AGENT_QA_KEYS, type CustomKey, type DockConfig, parseKeySequenceInput, removeFavoriteKey, reorderFavoriteKey, validateCustomKeyInput } from "./shared";
import { useDockConfig } from "./useDockConfig";

const PRESETS: readonly Omit<CustomKey, "id">[] = [
  ...BUILTIN_AGENT_QA_KEYS.map(({ label, sequence, chordLabel }) => ({ label, sequence, chordLabel })),
  ...CHORD_KEYS.flatMap((chord) => {
    const parsed = parseKeySequenceInput(chord);
    return parsed.ok ? [{ label: chord, sequence: parsed.sequence, chordLabel: chord }] : [];
  }),
];

/** The row of favorite keys: what is in it and in which order. */
export function CustomizeKeysSheet({ navigation }: NativeStackScreenProps<TerminalParams, "TerminalKeys">) {
  const [{ favorites }, save] = useDockConfig();
  const [label, setLabel] = useState("");
  const [sequence, setSequence] = useState("");
  const [error, setError] = useState<string>();
  const [lost, setLost] = useState(false);
  const say = strings.terminal.customize;
  const change = async (next: (now: DockConfig) => DockConfig | null) => setLost(!(await save(next)));
  const add = () => {
    const checked = validateCustomKeyInput(label, sequence);
    if (!checked.ok) return setError(checked.error);
    setError(undefined);
    void save((now) => addFavoriteKey(now, checked.entry)).then((ok) => { setLost(!ok); if (ok) { setLabel(""); setSequence(""); } });
  };
  return (
    <Sheet title={say.title} onClose={navigation.goBack} scrolls>
      <Screen>
        {lost ? <ErrorNote message={say.notSaved} /> : null}
        <RowGroup title={say.favorites} footer={favorites.length === 0 ? say.none : undefined}>
          {favorites.map((key, index) => (
            <View key={key.id} testID={`favorite-${key.label}`} style={styles.favorite}>
              <View style={styles.words}>
                <Text numberOfLines={1}>{key.label}</Text>
                {key.chordLabel === undefined || key.chordLabel === key.label ? null : <Text variant="caption" color="textSecondary" numberOfLines={1}>{key.chordLabel}</Text>}
              </View>
              <IconButton icon="send" label={`${say.moveUp}: ${key.label}`} disabled={index === 0} onPress={() => void change((now) => reorderFavoriteKey(now, key.id, "up"))} />
              <IconButton icon="arrowDown" label={`${say.moveDown}: ${key.label}`} disabled={index === favorites.length - 1} onPress={() => void change((now) => reorderFavoriteKey(now, key.id, "down"))} />
              <IconButton icon="delete" color="danger" label={`${say.remove}: ${key.label}`} onPress={() => void change((now) => removeFavoriteKey(now, key.id))} />
            </View>
          ))}
        </RowGroup>
        <RowGroup title={say.own}>
          <View style={styles.form}>
            <TextField label={say.keyLabel} value={label} onChangeText={setLabel} maxLength={24} autoCapitalize="none" />
            <TextField label={say.sequence} help={say.sequenceHelp} error={error} value={sequence} onChangeText={setSequence} code autoCapitalize="none" autoCorrect={false} onSubmitEditing={add} />
            <View style={styles.add}><Button label={say.add} onPress={add} /></View>
          </View>
        </RowGroup>
        <RowGroup title={say.presets}>
          {PRESETS.filter((preset) => !favorites.some((key) => key.sequence === preset.sequence)).map((preset) => (
            <Row key={preset.label} icon="add" title={preset.label} value={preset.chordLabel === preset.label ? undefined : preset.chordLabel} onPress={() => void change((now) => addFavoriteKey(now, preset))} />
          ))}
        </RowGroup>
        <RowGroup>
          <Row icon="undo" title={say.reset} destructive onPress={() => void change(() => null)} />
        </RowGroup>
      </Screen>
    </Sheet>
  );
}

const styles = StyleSheet.create({
  favorite: { flexDirection: "row", alignItems: "center", paddingLeft: space.l, minHeight: 56 },
  words: { flex: 1 },
  form: { gap: space.l, paddingVertical: space.l },
  add: { paddingHorizontal: space.l },
});
