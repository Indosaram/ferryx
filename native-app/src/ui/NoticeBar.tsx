import { useEffect } from "react";
import { AccessibilityInfo, StyleSheet, View } from "react-native";
import Animated, { FadeInDown, FadeOutDown, ReduceMotion } from "react-native-reanimated";
import { useSafeAreaInsets } from "react-native-safe-area-context";

import { Text } from "./Text";
import { useTheme } from "./theme/ThemeProvider";
import { CONTENT_WIDTH, radius, space } from "./tokens";
import { Touch } from "./Touch";

export type Notice = { readonly id: string; readonly message: string; readonly action?: { readonly label: string; readonly onPress: () => void } };

/** What just happened, above the bottom edge and over the content, so that nothing moves. */
export function NoticeBar({ notice }: { notice: Notice | null }) {
  const { colors } = useTheme();
  const { bottom } = useSafeAreaInsets();
  useEffect(() => {
    if (notice) AccessibilityInfo.announceForAccessibility(notice.message);
  }, [notice?.id]);
  if (!notice) return null;
  const { message, action } = notice;
  return (
    <View pointerEvents="box-none" style={[styles.place, { bottom: bottom + space.m }]}>
      <Animated.View
        key={notice.id}
        testID="notice"
        entering={FadeInDown.duration(180).reduceMotion(ReduceMotion.System)}
        exiting={FadeOutDown.duration(140).reduceMotion(ReduceMotion.System)}
        style={[styles.bar, { backgroundColor: colors.raised, borderColor: colors.border }]}
      >
        <Text variant="secondary" style={styles.message}>
          {message}
        </Text>
        {action ? (
          <Touch testID="notice-action" feedback="dim" onPress={action.onPress} style={styles.action}>
            <Text variant="secondary" color="link" style={styles.strong}>
              {action.label}
            </Text>
          </Touch>
        ) : null}
      </Animated.View>
    </View>
  );
}

const styles = StyleSheet.create({
  place: { position: "absolute", left: space.l, right: space.l, alignItems: "center" },
  bar: { width: "100%", maxWidth: CONTENT_WIDTH, minHeight: 48, flexDirection: "row", alignItems: "center", gap: space.m, borderRadius: radius.card, borderWidth: StyleSheet.hairlineWidth, paddingLeft: space.l, boxShadow: "0 4 16 rgba(0, 0, 0, 0.18)" },
  message: { flex: 1, paddingVertical: space.m },
  action: { minHeight: 48, paddingHorizontal: space.l, justifyContent: "center" },
  strong: { fontWeight: "600" },
});
