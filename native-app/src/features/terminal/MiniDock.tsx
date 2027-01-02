import { useRef, useState } from "react";
import { StyleSheet, View } from "react-native";

import { strings } from "../../strings";
import { Icon, space, TOUCH, useTheme } from "../../ui";
import { DockKey } from "./DockKey";
import { type DockActions, ModifierKey } from "./KeyDock";

const EDGE = 8;
/** Four keys, the handle and what is between them. */
const HEIGHT = TOUCH * 4 + 32 + space.xs * 4 + space.xs * 2;

/** The most needed keys, floating over a terminal that has the rest of the screen. `room` is the size of that terminal. */
export function MiniDock({ modifiers, onModifiers, onKey, onExpand, room }: Pick<DockActions, "modifiers" | "onModifiers" | "onKey"> & { onExpand: () => void; room: { width: number; height: number } }) {
  const { colors } = useTheme();
  const say = strings.terminal.dock;
  const [side, setSide] = useState<"left" | "right">("right");
  const [top, setTop] = useState(EDGE);
  const from = useRef({ y: 0, top: 0 });
  const lowest = Math.max(EDGE, room.height - HEIGHT - EDGE);
  return (
    <View testID="mini-dock" style={[styles.dock, { [side]: EDGE, top: Math.min(top, lowest), backgroundColor: colors.surface, borderColor: colors.border }]}>
      <View
        testID="mini-dock-handle"
        accessible
        accessibilityRole="adjustable"
        accessibilityLabel={say.move}
        accessibilityActions={[{ name: "activate", label: side === "left" ? say.moveRight : say.moveLeft }]}
        onAccessibilityAction={() => setSide(side === "left" ? "right" : "left")}
        onStartShouldSetResponder={() => true}
        onResponderTerminationRequest={() => false}
        onResponderGrant={({ nativeEvent }) => void (from.current = { y: nativeEvent.pageY, top: Math.min(top, lowest) })}
        onResponderMove={({ nativeEvent }) => setTop(Math.min(lowest, Math.max(EDGE, from.current.top + nativeEvent.pageY - from.current.y)))}
        onResponderRelease={({ nativeEvent }) => setSide(nativeEvent.pageX < room.width / 2 ? "left" : "right")}
        style={styles.handle}
      >
        <Icon name="arrowPad" size={16} color="textSecondary" />
      </View>
      <DockKey label={say.esc} style={styles.key} onPress={() => onKey("Esc")} />
      <ModifierKey name="ctrl" modifiers={modifiers} onModifiers={onModifiers} style={styles.key} />
      <DockKey label={say.enter} icon="enter" style={styles.key} onPress={() => onKey("Enter")} />
      <DockKey label={say.expand} icon="collapse" style={styles.key} onPress={onExpand} />
    </View>
  );
}

const styles = StyleSheet.create({
  dock: { position: "absolute", padding: space.xs, gap: space.xs, borderRadius: 14, borderWidth: StyleSheet.hairlineWidth },
  handle: { height: 32, alignItems: "center", justifyContent: "center" },
  key: { width: TOUCH },
});
