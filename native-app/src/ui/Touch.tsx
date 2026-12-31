import { Platform, Pressable, type PressableProps, type StyleProp, type ViewStyle } from "react-native";

import { useTheme } from "./theme/ThemeProvider";

export type TouchProps = Omit<PressableProps, "style" | "android_ripple"> & {
  style?: StyleProp<ViewStyle>;
  /** Ripple from the center without bounds, for a bare icon. */
  round?: boolean;
  /** What iOS shows while pressed: a filled row, or a dimmed control. */
  feedback?: "fill" | "dim";
};

/** Something to press, answering in the platform's way: a ripple on Android, an instant change on iOS. */
export function Touch({ style, round = false, feedback = "fill", ...props }: TouchProps) {
  const { colors } = useTheme();
  const pressedStyle = feedback === "fill" ? { backgroundColor: colors.control } : { opacity: 0.55 };
  return (
    <Pressable
      accessibilityRole="button"
      android_ripple={round ? { color: colors.ripple, borderless: true, radius: 22 } : { color: colors.ripple, foreground: true }}
      {...props}
      style={({ pressed }) => [style, Platform.OS === "ios" && pressed && pressedStyle]}
    />
  );
}
