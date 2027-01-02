import { type ComponentRef, type Ref, useEffect, useImperativeHandle, useRef, useState } from "react";
import { StyleSheet, TextInput, View } from "react-native";

import { Icon, IconButton, radius, Row, space, Text, TOUCH, Touch, type, useTheme } from "../../../ui";
import { useMailStore, type Wire } from "../data";
import { addressOf, contactRecipient, isValidEmail, recipientLabel, splitRecipients, withRecipients } from "./recipients";
import { composeWords as say } from "./words";

export type RecipientHandle = { /** Takes over what was typed but not finished. */ finish(): readonly string[] };
type Props = {
  testID: string;
  label: string;
  value: readonly string[];
  onChange: (value: readonly string[]) => void;
  accountId: string | null;
  autoFocus?: boolean;
  onFocus?: () => void;
  /** Shown at the end of the line, such as the way to Cc. */
  more?: { label: string; onPress: () => void };
  ref?: Ref<RecipientHandle>;
};

const SUGGESTIONS = 4;
const PAUSE_MS = 150;

/** The people a message goes to, each as one piece that is removed as a whole. */
export function RecipientField({ testID, label, value, onChange, accountId, autoFocus, onFocus, more, ref }: Props) {
  const { colors, scheme } = useTheme();
  const [text, setText] = useState("");
  const input = useRef<ComponentRef<typeof TextInput>>(null);
  const contacts = useContacts(accountId, text, value);

  function add(recipients: readonly string[]): readonly string[] {
    const next = withRecipients(value, recipients);
    setText("");
    if (next.length !== value.length) onChange(next);
    return next;
  }
  useImperativeHandle(ref, () => ({ finish: () => (text.trim() ? add(splitRecipients(text)) : value) }));
  function typed(next: string) {
    // A whole list may be pasted. A space ends an address, but not a name.
    if (/[,;\n]/.test(next) || (/\s$/.test(next) && isValidEmail(next))) {
      const parts = splitRecipients(next);
      // A comma inside a name in quotes ends nothing yet.
      if (parts.every(isValidEmail) && parts.length > 0) return void add(parts);
    }
    setText(next);
  }

  return (
    <View style={{ borderBottomWidth: StyleSheet.hairlineWidth, borderBottomColor: colors.border }}>
      <View style={styles.line}>
        <Text variant="secondary" color="textSecondary" style={styles.label} accessible={false} importantForAccessibility="no">
          {label}
        </Text>
        <View style={styles.pieces}>
          {value.map((recipient) => {
            const valid = isValidEmail(recipient);
            return (
              <Touch
                key={recipient}
                testID={`${testID}-${addressOf(recipient)}`}
                feedback="dim"
                accessibilityLabel={say.remove(recipient)}
                onPress={() => onChange(value.filter((other) => other !== recipient))}
                style={[styles.piece, { backgroundColor: colors.control }, !valid && { borderWidth: 1, borderColor: colors.danger }]}
              >
                <Text variant="secondary" color={valid ? "text" : "danger"} numberOfLines={1} style={styles.name}>
                  {recipientLabel(recipient)}
                </Text>
                <Icon name="close" size={14} color="textSecondary" />
              </Touch>
            );
          })}
          <TextInput
            ref={input}
            testID={testID}
            accessibilityLabel={label}
            value={text}
            autoFocus={autoFocus}
            onChangeText={typed}
            onFocus={onFocus}
            onBlur={() => text.trim() && add(splitRecipients(text))}
            onSubmitEditing={() => text.trim() && add(splitRecipients(text))}
            onKeyPress={({ nativeEvent }) => {
              if (nativeEvent.key === "Backspace" && text === "" && value.length > 0) onChange(value.slice(0, -1));
            }}
            submitBehavior="submit"
            keyboardType="email-address"
            autoCapitalize="none"
            autoCorrect={false}
            autoComplete="off"
            keyboardAppearance={scheme}
            selectionColor={colors.link}
            cursorColor={colors.link}
            style={[styles.input, { color: colors.text, fontSize: type.body.fontSize }]}
          />
        </View>
        {more ? <IconButton icon="expand" label={more.label} color="textSecondary" onPress={more.onPress} /> : null}
      </View>
      {contacts.map((contact) => (
        <Row key={contact.id} testID={`contact-${contact.email}`} title={contact.name || contact.email} detail={contact.name ? contact.email : undefined} onPress={() => add([contactRecipient(contact)])} />
      ))}
    </View>
  );
}

function useContacts(accountId: string | null, text: string, chosen: readonly string[]): readonly Wire.Contact[] {
  const { source } = useMailStore();
  const [found, setFound] = useState<{ query: string; contacts: readonly Wire.Contact[] }>({ query: "", contacts: [] });
  const query = text.trim();
  useEffect(() => {
    if (!query || !accountId) return;
    let wanted = true;
    const timer = setTimeout(() => {
      source.call("SearchContacts", accountId, query, SUGGESTIONS * 2).then(
        (contacts) => wanted && setFound({ query, contacts }),
        () => console.warn("[mail] the contacts were not read"),
      );
    }, PAUSE_MS);
    return () => {
      wanted = false;
      clearTimeout(timer);
    };
  }, [source, accountId, query]);
  if (!query || !found.query || !query.startsWith(found.query)) return [];
  const known = new Set(chosen.map(addressOf));
  return found.contacts.filter(({ email, name }) => !known.has(email.toLowerCase()) && `${name ?? ""} ${email}`.toLowerCase().includes(query.toLowerCase())).slice(0, SUGGESTIONS);
}

const styles = StyleSheet.create({
  line: { flexDirection: "row", alignItems: "flex-start", paddingLeft: space.l, paddingRight: space.s, minHeight: TOUCH },
  label: { width: 64, paddingTop: space.m },
  pieces: { flex: 1, flexDirection: "row", flexWrap: "wrap", alignItems: "center", gap: space.xs, paddingVertical: space.xs },
  piece: { flexDirection: "row", alignItems: "center", gap: space.xs, maxWidth: "100%", minHeight: 34, paddingHorizontal: space.m, borderRadius: radius.control },
  name: { flexShrink: 1 },
  input: { flexGrow: 1, minWidth: 120, minHeight: 36, paddingVertical: 0 },
});
