import { StyleSheet, TextInput, View } from "react-native";

import { strings } from "../../strings";
import { IconButton, radius, space, Text, type, useTheme } from "../../ui";
import type { Find } from "./useFind";

export function FindBar({ find }: { find: Find }) {
  const { colors, scheme } = useTheme();
  const say = strings.terminal.find;
  return (
    <View style={[styles.bar, { backgroundColor: colors.surface, borderBottomColor: colors.border }]}>
      <View style={styles.row}>
        <TextInput
          accessibilityLabel={say.label}
          placeholder={say.label}
          placeholderTextColor={colors.textTertiary}
          value={find.query}
          onChangeText={find.setQuery}
          onSubmitEditing={() => find.step(1)}
          onKeyPress={({ nativeEvent }) => {
            if (nativeEvent.key === "Escape") find.close();
          }}
          submitBehavior="submit"
          returnKeyType="search"
          autoFocus
          autoCapitalize="none"
          autoCorrect={false}
          spellCheck={false}
          keyboardAppearance={scheme}
          selectionColor={colors.link}
          cursorColor={colors.link}
          style={[styles.field, { fontSize: type.body.fontSize, color: colors.text, backgroundColor: colors.control }]}
        />
        <IconButton icon="send" label={say.previous} disabled={find.count === 0} onPress={() => find.step(-1)} />
        <IconButton icon="arrowDown" label={say.next} disabled={find.count === 0} onPress={() => find.step(1)} />
        <IconButton icon="close" label={say.close} onPress={find.close} />
      </View>
      <View style={styles.row}>
        <Text variant="caption" accessibilityLiveRegion="polite" style={styles.status}>{find.status}</Text>
        <Text variant="caption" color="textSecondary">{find.scope}</Text>
      </View>
    </View>
  );
}

const styles = StyleSheet.create({
  bar: { paddingLeft: space.m, paddingBottom: space.s, borderBottomWidth: StyleSheet.hairlineWidth },
  row: { flexDirection: "row", alignItems: "center", paddingRight: space.xs },
  field: { flex: 1, minHeight: 40, marginVertical: space.xs, paddingHorizontal: space.m, paddingVertical: space.s, borderRadius: radius.control },
  status: { flex: 1, fontVariant: ["tabular-nums"] },
});
