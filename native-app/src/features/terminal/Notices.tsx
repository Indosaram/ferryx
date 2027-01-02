import type { ReactNode } from "react";
import { StyleSheet, View } from "react-native";
import Animated, { FadeIn, FadeOut } from "react-native-reanimated";

import { strings } from "../../strings";
import { Button, radius, space, Text, useTheme } from "../../ui";
import { describeOutcome } from "./outcome";
import type { Outcome } from "./session";

/** A short line over the terminal, which takes none of its rows. */
export function Chip({ text, action, delayMs = 0 }: { text: string; action?: { label: string; onPress: () => void }; delayMs?: number }) {
  const { colors } = useTheme();
  return (
    <Animated.View entering={FadeIn.delay(delayMs).duration(150)} exiting={FadeOut.duration(100)} pointerEvents={action ? "box-none" : "none"}>
      <View accessibilityLiveRegion="polite" style={[styles.chip, { backgroundColor: colors.raised }]}>
        <Text variant="secondary">{text}</Text>
        {action ? <Text variant="secondary" color="link" accessibilityRole="button" onPress={action.onPress} style={styles.action}>{action.label}</Text> : null}
      </View>
    </Animated.View>
  );
}

/** Why the terminal is not shown live any more, over the last screen it had. */
export function OutcomeCard({ outcome, onRetry, onTakeOver, onBackToChat }: { outcome: Outcome; onRetry: () => void; onTakeOver: () => void; onBackToChat?: () => void }) {
  const { colors } = useTheme();
  const say = strings.terminal;
  const { title, message, canRetry, canTakeOver } = describeOutcome(outcome);
  return (
    <Animated.View entering={FadeIn.duration(150)} style={[styles.card, { backgroundColor: colors.surface, borderColor: colors.border }]}>
      <View accessibilityLiveRegion="polite" style={styles.words}>
        <Text variant="headline" accessibilityRole="header">{title}</Text>
        {message === undefined ? null : <Text variant="secondary" color="textSecondary">{message}</Text>}
      </View>
      <View style={styles.buttons}>
        {canTakeOver ? <Button kind="primary" label={say.ended.takeOver} onPress={onTakeOver} /> : null}
        {canRetry ? <Button label={say.retry} onPress={onRetry} /> : null}
        {onBackToChat ? <Button label={say.ended.backToChat} onPress={onBackToChat} /> : null}
      </View>
    </Animated.View>
  );
}

/** Typed text that was not sent, or may not have been, and what to do with it. Line breaks are shown as signs. */
export function TypedText({ title, text, children }: { title: string; text: string; children: ReactNode }) {
  const { colors } = useTheme();
  return (
    <View style={[styles.typed, { backgroundColor: colors.surface, borderTopColor: colors.border }]}>
      <Text variant="caption" color="textSecondary" accessibilityLiveRegion="polite">{title}</Text>
      <Text variant="mono" numberOfLines={3}>{text.replace(/\r\n|[\r\n]/g, "\u21b5").replace(/[\u0000-\u001f\u007f]/g, "\u00b7")}</Text>
      <View style={styles.buttons}>{children}</View>
    </View>
  );
}

const styles = StyleSheet.create({
  chip: { alignSelf: "center", flexDirection: "row", alignItems: "center", gap: space.m, paddingHorizontal: space.l, paddingVertical: space.s, borderRadius: 18 },
  action: { fontWeight: "600", paddingVertical: space.xs },
  card: { margin: space.l, padding: space.l, gap: space.l, borderRadius: radius.card, borderWidth: StyleSheet.hairlineWidth },
  words: { gap: space.xs },
  buttons: { flexDirection: "row", flexWrap: "wrap", gap: space.s },
  typed: { paddingHorizontal: space.l, paddingVertical: space.m, gap: space.s, borderTopWidth: StyleSheet.hairlineWidth },
});
