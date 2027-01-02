import { useState } from "react";
import { Platform, StyleSheet, TextInput, View } from "react-native";
import { useSafeAreaInsets } from "react-native-safe-area-context";

import { strings } from "../../../strings";
import { Button, space, Text, type as typeScale, useTheme } from "../../../ui";
import { type MessageText, useCopy } from "./context";
import { Overlay } from "./Overlay";

const say = strings.chat;

/**
 * A message as plain text in a field, since only a field tells the app what is selected in it. Nothing
 * can be typed: no keyboard opens and its text stays what it is.
 */
export function SelectText({ message, onQuote, onClose }: { message: MessageText; onQuote: ((message: MessageText) => void) | null; onClose: () => void }) {
  const { colors, scheme } = useTheme();
  const { bottom } = useSafeAreaInsets();
  const [{ start, end }, select] = useState({ start: 0, end: 0 });
  const [, resync] = useState(0);
  const [copied, copy] = useCopy();
  const part = message.text.slice(start, end);
  const chosen = part.trim() !== "";
  const text = chosen ? part : message.text;
  return (
    <Overlay testID="select-text" title={say.selectText} onClose={onClose}>
      <Text variant="secondary" color="textSecondary" style={styles.help}>{say.selectHelp}</Text>
      <TextInput
        testID="selectable"
        multiline
        value={message.text}
        readOnly={Platform.OS === "ios"}
        showSoftInputOnFocus={false}
        caretHidden
        contextMenuHidden={false}
        keyboardAppearance={scheme}
        selectionColor={colors.primary}
        onChangeText={(next) => {
          if (next === message.text) return;
          select({ start: 0, end: 0 });
          resync((count) => count + 1);
        }}
        onSelectionChange={({ nativeEvent }) => select(nativeEvent.selection)}
        style={[styles.text, typeScale.body, { color: colors.text }]}
      />
      <View style={[styles.bar, { borderTopColor: colors.border, paddingBottom: bottom + space.m }]}>
        <View style={styles.fill}>
          <Button wide testID="copy-selection" icon="copy" label={copied ? say.copied : chosen ? say.copySelection : say.copyMessage} onPress={() => copy(text)} />
        </View>
        {onQuote ? (
          <View style={styles.fill}>
            <Button wide testID="quote-selection" kind="primary" icon="quote" label={chosen ? say.quoteSelection : say.quote} onPress={() => onQuote({ entry: message.entry, text })} />
          </View>
        ) : null}
      </View>
    </Overlay>
  );
}

const styles = StyleSheet.create({
  fill: { flex: 1 },
  help: { paddingHorizontal: space.l },
  text: { flex: 1, paddingHorizontal: space.l, paddingVertical: space.m, textAlignVertical: "top" },
  bar: { flexDirection: "row", gap: space.m, borderTopWidth: StyleSheet.hairlineWidth, paddingHorizontal: space.l, paddingTop: space.m },
});
