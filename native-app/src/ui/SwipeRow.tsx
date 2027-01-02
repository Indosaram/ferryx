import { type ReactNode, useEffect, useRef } from "react";
import { StyleSheet, View } from "react-native";
import Swipeable, { type SwipeableMethods } from "react-native-gesture-handler/ReanimatedSwipeable";

import { haptic } from "./haptics";
import { Icon } from "./Icon";
import type { IconName } from "./icons";
import { Text } from "./Text";
import type { ColorName } from "./theme/palette";
import { useTheme } from "./theme/ThemeProvider";
import { space } from "./tokens";
import { Touch } from "./Touch";

export type SwipeAction = { readonly label: string; readonly icon: IconName; readonly destructive?: boolean; readonly onPress: () => void };

export type SwipeRowProps = {
  /** Names the item: a list reuses rows, and an open one must not open for another item. */
  id: string;
  /** Behind the leading edge, shown by a swipe to the trailing side. */
  leading?: readonly SwipeAction[];
  trailing?: readonly SwipeAction[];
  children: ReactNode;
};

/** The one row that is open. Opening another one closes it, as the system lists do. */
let opened: SwipeableMethods | null = null;
const WIDTH = 80;

/** A row with actions behind it. A swipe is a shortcut: offer the same actions in the row's menu. */
export function SwipeRow({ id, leading = [], trailing = [], children }: SwipeRowProps) {
  const { colors } = useTheme();
  const row = useRef<SwipeableMethods>(null);
  const hasActions = leading.length > 0 || trailing.length > 0;
  useEffect(() => {
    const mine = row.current;
    return () => {
      mine?.reset();
      if (opened === mine) opened = null;
    };
  }, [id, hasActions]);
  if (!hasActions) return children;
  const buttons = (actions: readonly SwipeAction[]) => (
    <View style={styles.actions}>
      {actions.map(({ label, icon, destructive = false, onPress }) => {
        const ink: ColorName = destructive ? "danger" : "text";
        return (
          <Touch
            key={label}
            accessibilityLabel={label}
            style={[styles.action, { backgroundColor: colors.control }]}
            onPress={() => {
              row.current?.close();
              onPress();
            }}
          >
            <Icon name={icon} size={20} color={ink} />
            <Text variant="caption" color={ink} numberOfLines={1}>
              {label}
            </Text>
          </Touch>
        );
      })}
    </View>
  );
  return (
    <Swipeable
      ref={row}
      friction={1.6}
      overshootFriction={8}
      // A back swipe from the edge and a vertical scroll come first.
      dragOffsetFromLeft={24}
      dragOffsetFromRight={-16}
      overshootLeft={false}
      overshootRight={false}
      renderLeftActions={leading.length > 0 ? () => buttons(leading) : undefined}
      renderRightActions={trailing.length > 0 ? () => buttons(trailing) : undefined}
      onSwipeableWillOpen={() => {
        haptic("select");
        if (opened !== row.current) opened?.close();
        opened = row.current;
      }}
    >
      <View style={{ backgroundColor: colors.screen }}>{children}</View>
    </Swipeable>
  );
}

const styles = StyleSheet.create({
  actions: { flexDirection: "row" },
  action: { width: WIDTH, alignItems: "center", justifyContent: "center", gap: space.xs, paddingHorizontal: space.xs },
});
