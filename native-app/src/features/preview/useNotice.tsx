import { type ReactElement, useCallback, useEffect, useState } from "react";
import { AccessibilityInfo, StyleSheet, View } from "react-native";
import Animated, { FadeIn, FadeOut } from "react-native-reanimated";

import { radius, space, Text, useTheme } from "../../ui";

const SHOWN_MS = 2_500;

/** One short sentence over the lower edge, such as "Path copied". It is read aloud and leaves by itself. */
export function useNotice(): [show: (message: string) => void, notice: ReactElement | null] {
  const { colors } = useTheme();
  const [notice, setNotice] = useState<{ message: string } | null>(null);
  useEffect(() => {
    if (!notice) return;
    AccessibilityInfo.announceForAccessibility(notice.message);
    const timer = setTimeout(() => setNotice(null), SHOWN_MS);
    return () => clearTimeout(timer);
  }, [notice]);
  return [
    // A new object each time, so the same sentence shown again counts from the start.
    useCallback((message: string) => setNotice({ message }), []),
    notice && (
      <View pointerEvents="none" style={styles.place}>
        <Animated.View testID="notice" entering={FadeIn.duration(150)} exiting={FadeOut.duration(150)} style={[styles.pill, { backgroundColor: colors.raised, borderColor: colors.border }]}>
          <Text variant="secondary">{notice.message}</Text>
        </Animated.View>
      </View>
    ),
  ];
}

const styles = StyleSheet.create({
  place: { position: "absolute", left: space.l, right: space.l, bottom: space.xxl * 3, alignItems: "center" },
  pill: { borderRadius: radius.card, borderWidth: StyleSheet.hairlineWidth, paddingHorizontal: space.l, paddingVertical: space.s },
});
