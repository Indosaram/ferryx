import { useEffect, useState } from "react";
import { StyleSheet, View } from "react-native";
import Animated, { cancelAnimation, Easing, FadeIn, ReduceMotion, useAnimatedStyle, useSharedValue, withRepeat, withTiming } from "react-native-reanimated";

import { strings } from "../../../../strings";
import { Icon, space, Text, TOUCH, useTheme } from "../../../../ui";
import type { RowOf } from "../rows";
import { formatWorkedDuration } from "../shared";

/** An answer that begins at once needs no sign that one is coming. */
const DELAY_MS = 700;
const TURN_MS = 2_400;
const RAYS = [0, 1, 2, 3, 4, 5, 6, 7];

/** What the agent does now and for how long. */
export function ActivityRow({ row: { state, since } }: { row: RowOf<"activity"> }) {
  const [now, setNow] = useState(Date.now);
  useEffect(() => {
    if (since === null) return;
    const timer = setInterval(() => setNow(Date.now()), 1_000);
    return () => clearInterval(timer);
  }, [since]);
  const label = strings.chat.activity[state];
  const time = since !== null && now - since >= 1_000 ? formatWorkedDuration(now - since) : null;
  return (
    <Animated.View testID="activity" entering={FadeIn.delay(DELAY_MS).duration(150)} accessible accessibilityLabel={label} style={styles.row}>
      {state === "waiting" ? <Icon name="question" size={16} color="warning" /> : <Rays />}
      <Text variant="secondary" color={state === "waiting" ? "warning" : "textSecondary"}>{label}</Text>
      {time ? <Text testID="stopwatch" variant="caption" color="textTertiary" style={styles.time}>{time}</Text> : null}
    </Animated.View>
  );
}

function Rays() {
  const { colors } = useTheme();
  const turn = useSharedValue(0);
  useEffect(() => {
    turn.value = withRepeat(withTiming(1, { duration: TURN_MS, easing: Easing.linear, reduceMotion: ReduceMotion.System }), -1);
    return () => cancelAnimation(turn);
  }, [turn]);
  const turning = useAnimatedStyle(() => ({ transform: [{ rotate: `${turn.value * 360}deg` }] }));
  return (
    <Animated.View testID="rays" style={[styles.rays, turning]}>
      {RAYS.map((ray) => (
        <View key={ray} style={[styles.ray, { backgroundColor: colors.working, opacity: 0.25 + ray / 10, transform: [{ rotate: `${ray * 45}deg` }, { translateY: -6 }] }]} />
      ))}
    </Animated.View>
  );
}

const styles = StyleSheet.create({
  row: { flexDirection: "row", alignItems: "center", gap: space.s, minHeight: TOUCH },
  time: { fontVariant: ["tabular-nums"] },
  rays: { width: 18, height: 18 },
  ray: { position: "absolute", left: 8, top: 6.5, width: 2, height: 5, borderRadius: 1 },
});
