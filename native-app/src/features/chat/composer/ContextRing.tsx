import { StyleSheet, View } from "react-native";

import { strings } from "../../../strings";
import { useTheme } from "../../../ui";

const SIZE = 18;
const LINE = 2.5;
const short = (tokens: number) => (tokens >= 1_000_000 ? `${Math.round(tokens / 100_000) / 10}M` : tokens >= 1_000 ? `${Math.round(tokens / 1_000)}k` : String(tokens));

/** How full the agent's context is. Two halves of a ring turn into view, one after the other. */
export function ContextRing({ used, limit }: { used: number | null; limit: number | null }) {
  const { colors } = useTheme();
  if (used === null) return null;
  const say = strings.chatWriting;
  const share = limit ? Math.min(1, used / limit) : 0;
  const color = share >= 0.9 ? colors.danger : colors.text;
  const half = (turn: number, side: "left" | "right") => (
    <View style={[styles.half, side === "right" ? styles.right : styles.left]}>
      <View style={[styles.ring, side === "right" ? styles.fromRight : null, { borderColor: color, borderLeftColor: "transparent", borderBottomColor: "transparent", transform: [{ rotate: `${turn}deg` }] }]} />
    </View>
  );
  return (
    <View testID="context-ring" accessible accessibilityRole="image" accessibilityLabel={limit ? say.context(Math.round(share * 100), short(used), short(limit)) : say.contextUsed(short(used))} style={styles.place}>
      <View style={styles.ringBox}>
        <View style={[styles.ring, { borderColor: colors.inputBorder }]} />
        {half(-135 + Math.min(share, 0.5) * 360, "right")}
        {share > 0.5 ? half(45 + (share - 0.5) * 360, "left") : null}
      </View>
    </View>
  );
}

const styles = StyleSheet.create({
  place: { minWidth: 32, minHeight: 32, alignItems: "center", justifyContent: "center" },
  ringBox: { width: SIZE, height: SIZE },
  ring: { position: "absolute", width: SIZE, height: SIZE, borderRadius: SIZE / 2, borderWidth: LINE },
  half: { position: "absolute", width: SIZE / 2, height: SIZE, overflow: "hidden" },
  right: { left: SIZE / 2 },
  left: { left: 0 },
  fromRight: { right: 0 },
});
