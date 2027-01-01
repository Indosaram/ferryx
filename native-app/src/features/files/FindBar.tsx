import { useState } from "react";
import { StyleSheet, TextInput, View } from "react-native";

import { strings } from "../../strings";
import { IconButton, radius, space, Text, TOUCH, type, useTheme } from "../../ui";

export type Found = { count: number; index: number; more: boolean };

export type FindBarProps = {
  found: Found | null;
  onFind: (query: string, step: 0 | 1 | -1) => void;
  onClose: () => void;
};

export function FindBar({ found, onFind, onClose }: FindBarProps) {
  const { colors, scheme } = useTheme();
  const [query, setQuery] = useState("");
  const say = strings.files;
  return (
    <View testID="find-bar" style={[styles.bar, { borderColor: colors.border, backgroundColor: colors.screen }]}>
      <TextInput
        testID="find-input"
        accessibilityLabel={say.findLabel}
        placeholder={say.findLabel}
        placeholderTextColor={colors.textTertiary}
        keyboardAppearance={scheme}
        selectionColor={colors.primary}
        style={[styles.input, { fontSize: type.body.fontSize, color: colors.text, backgroundColor: colors.surface, borderColor: colors.inputBorder }]}
        autoFocus
        autoCapitalize="none"
        autoCorrect={false}
        returnKeyType="search"
        submitBehavior="submit"
        value={query}
        onChangeText={(text) => {
          setQuery(text);
          onFind(text, 0);
        }}
        onSubmitEditing={() => onFind(query, 1)}
      />
      {query !== "" && found ? (
        <Text testID="find-count" variant="caption" color="textSecondary" accessibilityLiveRegion="polite">
          {say.matches(found.index, found.count, found.more)}
        </Text>
      ) : null}
      <View style={styles.steps}>
        <IconButton icon="collapse" label={say.previous} onPress={() => onFind(query, -1)} />
        <IconButton icon="expand" label={say.next} onPress={() => onFind(query, 1)} />
        <IconButton icon="close" label={say.closeFind} onPress={onClose} />
      </View>
    </View>
  );
}

const styles = StyleSheet.create({
  bar: { flexDirection: "row", flexWrap: "wrap", alignItems: "center", gap: space.s, paddingLeft: space.l, paddingVertical: space.xs, borderBottomWidth: StyleSheet.hairlineWidth },
  input: { flexGrow: 1, flexBasis: 140, minHeight: TOUCH - 4, borderWidth: 1, borderRadius: radius.control, paddingHorizontal: space.m, paddingVertical: space.xs },
  steps: { flexDirection: "row", marginLeft: "auto" },
});
