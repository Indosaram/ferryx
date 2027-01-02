import { ActivityIndicator, StyleSheet, View } from "react-native";

import { Icon } from "./Icon";
import type { IconName } from "./icons";
import { Text } from "./Text";
import type { ColorName } from "./theme/palette";
import { useTheme } from "./theme/ThemeProvider";
import { space, TOUCH } from "./tokens";
import { Touch } from "./Touch";

const KINDS: Record<"primary" | "secondary" | "plain" | "destructive", { fill?: ColorName; ink: ColorName }> = {
  primary: { fill: "primary", ink: "onPrimary" },
  secondary: { fill: "control", ink: "text" },
  /** Text only, for the quieter of two actions. */
  plain: { ink: "link" },
  destructive: { fill: "danger", ink: "onDanger" },
};

export type ButtonProps = {
  label: string;
  onPress: () => void;
  kind?: keyof typeof KINDS;
  icon?: IconName;
  /** Shows a spinner in place of the label; the button keeps its size. */
  busy?: boolean;
  disabled?: boolean;
  /** As wide as its container instead of its label. */
  wide?: boolean;
  testID?: string;
};

export function Button({ label, onPress, kind = "secondary", icon, busy = false, disabled = false, wide = false, testID }: ButtonProps) {
  const { colors } = useTheme();
  const { fill, ink } = KINDS[kind];
  return (
    <Touch
      testID={testID}
      accessibilityLabel={label}
      accessibilityState={{ busy, disabled: disabled || busy }}
      disabled={disabled || busy}
      feedback="dim"
      onPress={onPress}
      style={[styles.button, wide ? styles.wide : styles.hug, fill && { backgroundColor: colors[fill] }, disabled && styles.disabled]}
    >
      <View style={[styles.content, busy && styles.hidden]}>
        {icon ? <Icon name={icon} size={20} color={ink} /> : null}
        <Text variant="headline" color={ink} style={styles.label}>
          {label}
        </Text>
      </View>
      {busy ? <ActivityIndicator color={colors[ink]} style={StyleSheet.absoluteFill} /> : null}
    </Touch>
  );
}

export type IconButtonProps = {
  icon: IconName;
  /** Read aloud; the button shows no text. */
  label: string;
  onPress: () => void;
  color?: ColorName;
  disabled?: boolean;
  /** See `Icon`. */
  fixed?: boolean;
  testID?: string;
};

export function IconButton({ icon, label, onPress, color, disabled = false, fixed, testID }: IconButtonProps) {
  return (
    <Touch
      testID={testID}
      accessibilityLabel={label}
      accessibilityState={{ disabled }}
      disabled={disabled}
      feedback="dim"
      round
      onPress={onPress}
      style={[styles.icon, disabled && styles.disabled]}
    >
      <Icon name={icon} size={24} fixed={fixed} color={color} />
    </Touch>
  );
}

const styles = StyleSheet.create({
  button: {
    minHeight: 48,
    paddingHorizontal: space.xl - 2,
    paddingVertical: space.m - 1,
    borderRadius: 24,
    overflow: "hidden",
    alignItems: "center",
    justifyContent: "center",
  },
  hug: { alignSelf: "flex-start", maxWidth: "100%" },
  wide: { alignSelf: "stretch" },
  content: { flexDirection: "row", alignItems: "center", justifyContent: "center", gap: space.s },
  label: { flexShrink: 1, textAlign: "center" },
  hidden: { opacity: 0 },
  disabled: { opacity: 0.45 },
  icon: { minWidth: TOUCH, minHeight: TOUCH, alignItems: "center", justifyContent: "center" },
});
