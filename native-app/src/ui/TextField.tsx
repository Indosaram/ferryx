import { useState } from "react";
import { Platform, StyleSheet, TextInput, type TextInputProps, View } from "react-native";

import { Text } from "./Text";
import { useTheme } from "./theme/ThemeProvider";
import { mono, radius, space, type } from "./tokens";

export type TextFieldProps = Omit<TextInputProps, "style" | "placeholderTextColor" | "editable"> & {
  /** Always visible above the field; a placeholder only shows the format. */
  label: string;
  help?: string;
  /** One plain sentence, shown in place of the help. */
  error?: string;
  disabled?: boolean;
  /** For code, tokens and theme files. */
  code?: boolean;
};

export function TextField({ label, help, error, disabled = false, code = false, multiline, onFocus, onBlur, ...props }: TextFieldProps) {
  const { colors, scheme } = useTheme();
  const [focused, setFocused] = useState(false);
  const note = error ?? help;
  return (
    <View style={[styles.field, disabled && styles.disabled]}>
      <Text variant="secondary" color="textSecondary" accessible={false} importantForAccessibility="no">
        {label}
      </Text>
      <TextInput
        accessibilityLabel={label}
        accessibilityHint={note}
        accessibilityState={{ disabled }}
        // A code to type is Latin letters and digits: this opens them on a phone that writes Korean, too.
        keyboardType={code && !multiline && !props.secureTextEntry ? Platform.select({ ios: "ascii-capable", default: "visible-password" }) : undefined}
        {...props}
        multiline={multiline}
        editable={!disabled}
        onFocus={event => {
          setFocused(true);
          onFocus?.(event);
        }}
        onBlur={event => {
          setFocused(false);
          onBlur?.(event);
        }}
        keyboardAppearance={scheme}
        lineBreakStrategyIOS="hangul-word"
        placeholderTextColor={colors.textTertiary}
        selectionColor={colors.link}
        cursorColor={colors.link}
        style={[
          styles.input,
          multiline && styles.multiline,
          // No line height: a single-line field would draw its text off center.
          { fontSize: type.body.fontSize, color: colors.text, backgroundColor: colors.surface },
          code && { fontFamily: mono, fontSize: type.mono.fontSize },
          { borderColor: error !== undefined ? colors.danger : focused ? colors.link : colors.inputBorder },
        ]}
      />
      {note !== undefined ? (
        <Text variant="caption" color={error !== undefined ? "danger" : "textSecondary"} accessibilityLiveRegion="polite">
          {note}
        </Text>
      ) : null}
    </View>
  );
}

const styles = StyleSheet.create({
  field: { paddingHorizontal: space.l, gap: space.s - 2 },
  disabled: { opacity: 0.45 },
  input: { minHeight: 50, paddingHorizontal: space.m + 2, paddingVertical: space.m, borderWidth: 1, borderRadius: radius.control },
  multiline: { minHeight: 112, textAlignVertical: "top" },
});
