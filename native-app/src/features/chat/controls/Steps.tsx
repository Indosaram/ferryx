import { type AccessibilityActionEvent, StyleSheet, View } from "react-native";

import { radius, space, Text, Touch, useTheme } from "../../../ui";

type StepsProps = { label: string; values: readonly { readonly id: string; readonly label: string }[]; current: string | null; disabled?: boolean; onPick: (id: string) => void; testID: string };

/** A scale with few steps, as for the effort. A screen reader moves it like a slider. */
export function Steps({ label, values, current, disabled = false, onPick, testID }: StepsProps) {
  const { colors } = useTheme();
  const at = values.findIndex(({ id }) => id === current);
  const move = ({ nativeEvent: { actionName } }: AccessibilityActionEvent) => {
    const next = values[actionName === "increment" ? at + 1 : at - 1];
    if (next && !disabled) onPick(next.id);
  };
  return (
    <View style={styles.place}>
      <Text variant="secondary" color="textSecondary">{label}</Text>
      <View testID={testID} accessible accessibilityRole="adjustable" accessibilityLabel={label} accessibilityValue={{ text: values[at]?.label ?? "" }} accessibilityState={{ disabled }} accessibilityActions={[{ name: "increment" }, { name: "decrement" }]} onAccessibilityAction={move} style={[styles.scale, { backgroundColor: colors.control }, disabled && styles.disabled]}>
        {values.map(({ id, label: name }) => (
          <Touch key={id} testID={`${testID}:${id}`} disabled={disabled} feedback="dim" onPress={() => onPick(id)} style={[styles.step, id === current && { backgroundColor: colors.raised }]}>
            <Text variant="secondary" color={id === current ? "text" : "textSecondary"} numberOfLines={1}>{name}</Text>
          </Touch>
        ))}
      </View>
    </View>
  );
}

const styles = StyleSheet.create({
  place: { gap: space.s, paddingHorizontal: space.l, paddingVertical: space.s },
  scale: { flexDirection: "row", flexWrap: "wrap", borderRadius: radius.control, padding: space.xs / 2 },
  step: { flexGrow: 1, minHeight: 48, minWidth: 64, alignItems: "center", justifyContent: "center", borderRadius: radius.control, paddingHorizontal: space.s, overflow: "hidden" },
  disabled: { opacity: 0.45 },
});
