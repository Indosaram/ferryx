import { useEffect, useState } from "react";
import { StyleSheet, TextInput, View } from "react-native";

import { strings } from "../../strings";
import { IconButton, radius, space, TOUCH, type, useTheme } from "../../ui";
import { normalizeTabUrl } from "./reference";

const say = strings.browser;

export type AddressBarProps = { url: string; disabled: boolean; onGo: (url: string) => void; onStep: (where: "back" | "forward" | "reload") => void };

export function AddressBar({ url, disabled, onGo, onStep }: AddressBarProps) {
  const { colors, scheme } = useTheme();
  const [text, setText] = useState(url);
  const [editing, setEditing] = useState(false);
  // The page goes its own way while nobody types.
  useEffect(() => {
    if (!editing) setText(url);
  }, [url, editing]);
  return (
    <View style={styles.bar}>
      <IconButton testID="page-back" icon="back" label={say.back} disabled={disabled} onPress={() => onStep("back")} />
      <IconButton testID="page-forward" icon="forward" label={say.forward} disabled={disabled} onPress={() => onStep("forward")} />
      <TextInput
        testID="page-address"
        accessibilityLabel={say.address}
        style={[type.secondary, styles.input, { color: colors.text, backgroundColor: colors.surface, borderColor: colors.inputBorder }]}
        value={text}
        onChangeText={setText}
        onFocus={() => setEditing(true)}
        onBlur={() => setEditing(false)}
        editable={!disabled}
        selectTextOnFocus
        keyboardAppearance={scheme}
        selectionColor={colors.primary}
        keyboardType="url"
        autoCapitalize="none"
        autoCorrect={false}
        returnKeyType="go"
        onSubmitEditing={() => text.trim() !== "" && onGo(normalizeTabUrl(text))}
      />
      <IconButton testID="page-reload" icon="refresh" label={say.reload} disabled={disabled} onPress={() => onStep("reload")} />
    </View>
  );
}

const styles = StyleSheet.create({
  bar: { flexDirection: "row", alignItems: "center", paddingHorizontal: space.xs },
  input: { flex: 1, minHeight: TOUCH - 4, borderWidth: 1, borderRadius: radius.control, paddingHorizontal: space.m, paddingVertical: space.xs },
});
