import { useState } from "react";
import { ScrollView, StyleSheet, View } from "react-native";

import { strings } from "../../strings";
import { Button, space, SwitchRow, TextField } from "../../ui";
import type { Control } from "./useBrowserControl";

const say = strings.browser;

const KEYS = [
  { key: "Enter", label: say.keys.enter },
  { key: "Tab", label: say.keys.tab },
  { key: "Escape", label: say.keys.escape },
  { key: "Backspace", label: say.keys.backspace },
  { key: "Delete", label: say.keys.delete },
  { key: "ArrowLeft", label: say.keys.left },
  { key: "ArrowRight", label: say.keys.right },
  { key: "ArrowUp", label: say.keys.up },
  { key: "ArrowDown", label: say.keys.down },
] as const;

function Keys({ onKey }: { onKey: (key: string) => void }) {
  return (
    <ScrollView horizontal keyboardShouldPersistTaps="always" showsHorizontalScrollIndicator={false} contentContainerStyle={styles.keys}>
      {KEYS.map(({ key, label }) => (
        <Button key={key} testID={`key-${key}`} label={label} onPress={() => onKey(key)} />
      ))}
    </ScrollView>
  );
}

/**
 * Text is composed here and sent when it is complete, so Korean and other composed input reaches
 * the page whole. An external keyboard types into the same field.
 */
export function TypePanel({ control }: { control: Control }) {
  const [text, setText] = useState("");
  const send = () => {
    if (text === "") return control.key("Enter");
    control.type(text);
    setText("");
  };
  return (
    <View testID="type-panel" style={styles.panel}>
      <Keys onKey={control.key} />
      <TextField
        testID="type-text"
        label={say.typeLabel}
        help={say.typeHelp}
        value={text}
        onChangeText={setText}
        autoFocus
        autoCapitalize="none"
        returnKeyType="send"
        submitBehavior="submit"
        onSubmitEditing={send}
      />
      <View style={styles.button}>
        <Button testID="type-send" kind="primary" label={text === "" ? say.sendEnter : say.send} onPress={send} />
      </View>
    </View>
  );
}

export type ToolsPanelProps = { control: Control; tapping: boolean; onTapping: (on: boolean) => void };

export function ToolsPanel({ control, tapping, onTapping }: ToolsPanelProps) {
  const [reference, setReference] = useState("");
  const [value, setValue] = useState("");
  const [key, setKey] = useState("");
  const canTap = control.supports("click");
  return (
    <ScrollView testID="tools-panel" keyboardShouldPersistTaps="handled" style={styles.tools} contentContainerStyle={styles.panel}>
      <SwitchRow title={say.tapToClick} detail={canTap ? undefined : say.noTapToClick} on={tapping && canTap} disabled={!canTap} onChange={onTapping} />
      <TextField testID="fill-reference" label={say.reference} help={say.referenceHelp} value={reference} onChangeText={setReference} autoCapitalize="none" autoCorrect={false} code />
      <TextField testID="fill-value" label={say.value} value={value} onChangeText={setValue} autoCapitalize="none" />
      <View style={styles.button}>
        <Button testID="fill" label={say.fill} disabled={reference.trim() === ""} onPress={() => control.fill(reference.trim(), value)} />
      </View>
      <TextField testID="custom-key" label={say.customKey} help={say.customKeyHelp} value={key} onChangeText={setKey} autoCapitalize="none" autoCorrect={false} code />
      <View style={styles.button}>
        <Button testID="send-key" label={say.sendKey} disabled={key.trim() === ""} onPress={() => control.key(key.trim())} />
      </View>
    </ScrollView>
  );
}

const styles = StyleSheet.create({
  panel: { gap: space.m, paddingVertical: space.m },
  tools: { maxHeight: 280 },
  keys: { gap: space.s, paddingHorizontal: space.l },
  button: { paddingHorizontal: space.l, alignItems: "flex-start" },
});
