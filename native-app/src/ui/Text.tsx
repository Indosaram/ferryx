import { Children, type ReactNode } from "react";
import { Platform, Text as NativeText, type TextProps as NativeTextProps } from "react-native";

import { keepWords } from "./keepWords";
import type { ColorName } from "./theme/palette";
import { useTheme } from "./theme/ThemeProvider";
import { type, type TypeName } from "./tokens";

export type TextProps = NativeTextProps & { variant?: TypeName; color?: ColorName };

const RAMPS = {
  largeTitle: "largeTitle",
  title: "title2",
  headline: "headline",
  body: "body",
  secondary: "subheadline",
  caption: "footnote",
  mono: "footnote",
} as const satisfies Record<TypeName, NativeTextProps["dynamicTypeRamp"]>;

/** Joins the pieces of `{count}개` first, so that a word is seen whole. */
function plainText(children: ReactNode): string | null {
  const parts = Children.toArray(children);
  return parts.every(part => typeof part === "string" || typeof part === "number") ? parts.join("") : null;
}

/** Text in the theme's type and colors. It grows with the system text size and keeps Korean words whole. */
export function Text({ variant = "body", color = "text", style, children, ...props }: TextProps) {
  const { colors } = useTheme();
  // Selected text is copied with every character in it, so it is left alone.
  const plain = Platform.OS === "android" && !props.selectable ? plainText(children) : null;
  const shown = plain === null ? children : keepWords(plain);
  return (
    <NativeText
      dynamicTypeRamp={RAMPS[variant]}
      lineBreakStrategyIOS="hangul-word"
      accessibilityLabel={shown === plain || plain === null ? undefined : plain}
      {...props}
      style={[type[variant], { color: colors[color] }, style]}
    >
      {shown}
    </NativeText>
  );
}
