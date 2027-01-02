import { useEffect, useRef, useState } from "react";
import { AppState, type GestureResponderEvent, StyleSheet, View, type ViewStyle } from "react-native";

import { haptic, Icon, type IconName, Text, TOUCH, useTheme } from "../../ui";
import { SWIPE_UP } from "./keys";

const REPEAT_DELAY_MS = 380;
const REPEAT_MS = 55;

export type DockKeyProps = {
  /** Shown unless there is an icon, and read aloud unless there is a `name`. */
  readonly label: string;
  readonly name?: string;
  readonly icon?: IconName;
  readonly onPress: () => void;
  /** Presses again and again while it is held. */
  readonly repeats?: boolean;
  /** What holding it does instead. */
  readonly onHold?: { readonly afterMs: number; readonly run: () => void };
  readonly onSwipeUp?: { readonly name: string; readonly run: () => void };
  /** "on" for what is switched on, "once" for a modifier that waits for one key. */
  readonly state?: "off" | "once" | "on";
  readonly stateName?: string;
  readonly style?: ViewStyle;
};

/**
 * A key of the dock. It acts as it is touched, like a keyboard; one that can be swiped or held acts once
 * it is clear which of them was meant.
 */
export function DockKey({ label, name = label, icon, onPress, repeats = false, onHold, onSwipeUp, state = "off", stateName, style }: DockKeyProps) {
  const { colors } = useTheme();
  const [pressed, setPressed] = useState(false);
  const from = useRef(0);
  /** The touch already did something else. */
  const spent = useRef(false);
  const timer = useRef<ReturnType<typeof setTimeout> | undefined>(undefined);
  /** Repeating and holding do what the key does now, not what it did when it was touched. */
  const now = useRef({ onPress, onHold });
  useEffect(() => void (now.current = { onPress, onHold }));
  useEffect(() => () => clearTimeout(timer.current), []);

  const act = (run: () => void) => {
    haptic("select");
    run();
  };
  const begin = ({ nativeEvent }: GestureResponderEvent) => {
    setPressed(true);
    from.current = nativeEvent.pageY;
    spent.current = false;
    clearTimeout(timer.current);
    if (onHold) {
      timer.current = setTimeout(() => {
        spent.current = true;
        if (now.current.onHold) act(now.current.onHold.run);
      }, onHold.afterMs);
    } else if (repeats) {
      const again = () => {
        spent.current = true;
        now.current.onPress();
        timer.current = setTimeout(again, REPEAT_MS);
      };
      timer.current = setTimeout(again, REPEAT_DELAY_MS);
    }
  };
  const move = ({ nativeEvent }: GestureResponderEvent) => {
    if (!onSwipeUp || spent.current || from.current - nativeEvent.pageY < SWIPE_UP) return;
    spent.current = true;
    clearTimeout(timer.current);
    act(onSwipeUp.run);
  };
  const end = (acts: boolean) => {
    setPressed(false);
    clearTimeout(timer.current);
    if (acts && !spent.current) act(onPress);
    spent.current = true;
  };
  useEffect(() => {
    if (!pressed) return;
    // The system may take the touch along with the screen and not say so.
    const app = AppState.addEventListener("change", (next) => next !== "active" && end(false));
    return () => app.remove();
  }, [pressed]);
  const ink = state === "on" ? "onPrimary" : state === "once" ? "link" : "text";

  return (
    <View
      accessible
      accessibilityRole="button"
      accessibilityLabel={name}
      accessibilityState={state === "off" ? {} : { selected: true }}
      accessibilityValue={stateName === undefined ? undefined : { text: stateName }}
      accessibilityActions={[{ name: "activate" }, ...(onSwipeUp ? [{ name: "swipe", label: onSwipeUp.name }] : []), ...(onHold ? [{ name: "longpress" }] : [])]}
      onAccessibilityAction={({ nativeEvent: { actionName } }) => act(actionName === "swipe" && onSwipeUp ? onSwipeUp.run : actionName === "longpress" && onHold ? onHold.run : onPress)}
      onStartShouldSetResponder={() => true}
      onResponderTerminationRequest={() => false}
      onResponderGrant={begin}
      onResponderMove={move}
      onResponderRelease={() => end(true)}
      onResponderTerminate={() => end(false)}
      style={[
        styles.key,
        { backgroundColor: state === "on" ? colors.primary : colors.control, borderColor: state === "once" ? colors.link : "transparent" },
        pressed && styles.pressed,
        style,
      ]}
    >
      {icon ? (
        <Icon name={icon} size={20} color={ink} />
      ) : (
        <Text variant="secondary" color={ink} numberOfLines={1} adjustsFontSizeToFit maxFontSizeMultiplier={1.3} style={styles.label}>
          {label}
        </Text>
      )}
    </View>
  );
}

const styles = StyleSheet.create({
  key: { minHeight: TOUCH, minWidth: 36, paddingHorizontal: 2, alignItems: "center", justifyContent: "center", borderRadius: 10, borderWidth: 1.5 },
  pressed: { opacity: 0.5 },
  label: { fontWeight: "500", letterSpacing: -0.2 },
});
