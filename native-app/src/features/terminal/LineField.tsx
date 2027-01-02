import { type ComponentRef, type Ref, useRef, useState } from "react";
import { StyleSheet, TextInput, View } from "react-native";

import { LineKeys } from "../../../modules/ferryx-terminal";
import { strings } from "../../strings";
import { IconButton, radius, space, type, useTheme } from "../../ui";
import { keepLineDraft, lineDraft } from "./drafts";

export type LineFieldProps = {
  readonly ref?: Ref<ComponentRef<typeof TextInput>>;
  readonly sessionId: string;
  readonly onSend: (line: string) => void;
  readonly onFocused: (focused: boolean) => void;
};

/** A whole line written on the phone, where it can be corrected, and sent at once. */
export function LineField({ ref, sessionId, onSend, onFocused }: LineFieldProps) {
  const { colors, scheme } = useTheme();
  const say = strings.terminal.line;
  const [line, setLine] = useState(() => lineDraft(sessionId));
  const draft = useRef(line);
  const cursor = useRef({ start: line.length, end: line.length });
  const input = useRef<ComponentRef<typeof TextInput>>(null);
  const bind = (node: ComponentRef<typeof TextInput> | null) => {
    input.current = node;
    if (typeof ref === "function") ref(node);
    else if (ref) ref.current = node;
  };
  const change = (next: string) => {
    draft.current = next;
    setLine(next);
    keepLineDraft(sessionId, next);
  };
  const lineBreak = () => {
    const { start, end } = cursor.current;
    cursor.current = { start: start + 1, end: start + 1 };
    change(`${draft.current.slice(0, start)}\n${draft.current.slice(end)}`);
  };
  const send = (text: string) => {
    input.current?.clear?.();
    onSend(text.replace(/\u00a0/g, " "));
    cursor.current = { start: 0, end: 0 };
    change("");
  };
  return (
    <LineKeys
      style={styles.line}
      onLineBreak={lineBreak}
    >
      <TextInput
        ref={bind}
        accessibilityLabel={say.label}
        placeholder={say.placeholder}
        placeholderTextColor={colors.textTertiary}
        value={line}
        onChangeText={change}
        onSelectionChange={({ nativeEvent }) => void (cursor.current = nativeEvent.selection)}
        onSubmitEditing={({ nativeEvent }) => send(nativeEvent.text)}
        onFocus={() => onFocused(true)}
        onBlur={() => onFocused(false)}
        multiline
        submitBehavior="submit"
        returnKeyType="send"
        autoCapitalize="none"
        autoCorrect={false}
        spellCheck={false}
        keyboardAppearance={scheme}
        selectionColor={colors.link}
        cursorColor={colors.link}
        style={[styles.field, { fontSize: type.body.fontSize, color: colors.text, backgroundColor: colors.surface, borderColor: colors.inputBorder }]}
      />
      <View style={styles.button}>
        <IconButton icon="send" label={say.send} onPress={() => send(draft.current)} />
      </View>
    </LineKeys>
  );
}

const styles = StyleSheet.create({
  line: { flexDirection: "row", alignItems: "flex-end", paddingLeft: space.s, paddingTop: space.xs },
  field: { flex: 1, minHeight: 44, maxHeight: 132, paddingHorizontal: space.m, paddingVertical: space.s + 2, borderWidth: 1, borderRadius: radius.control, textAlignVertical: "center" },
  button: { justifyContent: "flex-end" },
});
