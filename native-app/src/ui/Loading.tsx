import { ActivityIndicator, StyleSheet, View } from "react-native";
import Animated, { FadeIn } from "react-native-reanimated";

import { Button } from "./Button";
import { Text } from "./Text";
import { useTheme } from "./theme/ThemeProvider";
import { space } from "./tokens";

export type LoadingProps = {
  /** Read aloud, such as "Loading sessions". */
  label: string;
  /** Say this once it takes longer than expected, with one way to try again. */
  slow?: { message: string; onRetry: () => void };
  /** Under content that is already listed, instead of alone in the middle. */
  inline?: boolean;
};

/**
 * One spinner for everything still loading; never one per row. It appears after a moment, so a
 * load that ends at once shows none.
 */
export function Loading({ label, slow, inline = false }: LoadingProps) {
  const { colors } = useTheme();
  return (
    <Animated.View entering={FadeIn.delay(300).duration(150)} style={[styles.loading, inline ? styles.inline : styles.alone]}>
      <View accessible accessibilityRole="progressbar" accessibilityLabel={label} accessibilityState={{ busy: true }}>
        <ActivityIndicator size={inline ? "small" : "large"} color={colors.textSecondary} />
      </View>
      {slow ? (
        <>
          <Text variant="secondary" color="textSecondary" accessibilityLiveRegion="polite" style={styles.message}>
            {slow.message}
          </Text>
          <Button kind="plain" label="Try again" onPress={slow.onRetry} />
        </>
      ) : null}
    </Animated.View>
  );
}

const styles = StyleSheet.create({
  loading: { alignItems: "center", justifyContent: "center", gap: space.m, paddingHorizontal: space.xl },
  alone: { flexGrow: 1, paddingVertical: space.xxl * 2 },
  inline: { paddingVertical: space.l },
  message: { textAlign: "center" },
});
