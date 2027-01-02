import { useRef } from "react";
import { StyleSheet, View } from "react-native";

import { strings } from "../../strings";
import { haptic, Text, useTheme } from "../../ui";
import { type Arrow, padSteps } from "./keys";

/** Dragging on it moves the cursor, one arrow key at a time. Screen readers have the arrow keys below it. */
export function ArrowPad({ onArrow }: { onArrow: (arrow: Arrow) => void }) {
  const { colors } = useTheme();
  const anchor = useRef({ x: 0, y: 0 });
  return (
    <View
      testID="arrow-pad"
      importantForAccessibility="no-hide-descendants"
      accessibilityElementsHidden
      onStartShouldSetResponder={() => true}
      onResponderTerminationRequest={() => false}
      onResponderGrant={({ nativeEvent }) => void (anchor.current = { x: nativeEvent.pageX, y: nativeEvent.pageY })}
      onResponderMove={({ nativeEvent }) => {
        const { x, y } = anchor.current;
        const steps = padSteps(nativeEvent.pageX - x, nativeEvent.pageY - y);
        if (!steps) return;
        anchor.current = { x: x + steps.x, y: y + steps.y };
        haptic("select");
        for (let sent = 0; sent < steps.count; sent += 1) onArrow(steps.arrow);
      }}
      style={[styles.pad, { backgroundColor: colors.control }]}
    >
      <Text variant="caption" color="textSecondary">{strings.terminal.dock.padHint}</Text>
    </View>
  );
}

const styles = StyleSheet.create({ pad: { height: 112, borderRadius: 10, alignItems: "center", justifyContent: "center" } });
