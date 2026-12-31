import { useEffect } from "react";
import { AccessibilityInfo, Platform, StyleSheet, View } from "react-native";
import Animated, { FadeIn } from "react-native-reanimated";

import { Button } from "./Button";
import { Icon } from "./Icon";
import { Text } from "./Text";
import { useTheme } from "./theme/ThemeProvider";
import { radius, space } from "./tokens";

export type ErrorNoteProps = {
  /** One plain sentence: what happened and what it means. Never a raw error. */
  message: string;
  action?: { label: string; onPress: () => void };
};

/** A lasting problem, shown beside what it affects. */
export function ErrorNote({ message, action }: ErrorNoteProps) {
  const { colors } = useTheme();
  useEffect(() => {
    // Android announces the live region below by itself.
    if (Platform.OS === "ios") AccessibilityInfo.announceForAccessibility(message);
  }, [message]);
  return (
    <Animated.View
      entering={FadeIn.duration(150)}
      accessibilityLiveRegion="polite"
      style={[styles.note, { backgroundColor: colors.surface, borderColor: colors.border }]}
    >
      <Icon name="error" color="danger" />
      <View style={styles.words}>
        <Text variant="secondary" accessibilityRole="alert" style={styles.message}>
          {message}
        </Text>
        {action ? <Button kind="secondary" label={action.label} onPress={action.onPress} /> : null}
      </View>
    </Animated.View>
  );
}

const styles = StyleSheet.create({
  note: {
    marginHorizontal: space.l,
    padding: space.l,
    flexDirection: "row",
    gap: space.m,
    borderRadius: radius.control,
    borderWidth: StyleSheet.hairlineWidth,
  },
  words: { flex: 1, gap: space.m },
  message: { paddingTop: 1 },
});
