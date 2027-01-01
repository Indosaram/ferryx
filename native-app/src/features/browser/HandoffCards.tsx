import { ScrollView, StyleSheet, View } from "react-native";

import { strings } from "../../strings";
import { Button, ErrorNote, radius, space, Status, Text, useTheme } from "../../ui";
import type { Handoffs } from "./useHandoffs";

const say = strings.browser.handoff;

export type HandoffCardsProps = { handoffs: Handoffs; /** The tab on the screen. */ open: string | null; onOpen: (browserId: string) => void };

export function HandoffCards({ handoffs: { pending, busy, failed, answer }, open, onOpen }: HandoffCardsProps) {
  const { colors } = useTheme();
  if (pending.length === 0) return null;
  return (
    <ScrollView style={styles.list} contentContainerStyle={styles.cards}>
      {pending.map(({ browserId, title, url, reason }) => (
        <View key={browserId} testID={`handoff-${browserId}`} style={[styles.card, { backgroundColor: colors.surface, borderColor: colors.border }]}>
          <Status kind="waiting" label={say.needed} />
          <Text>{reason?.trim() || say.noReason}</Text>
          <Text variant="caption" color="textSecondary" numberOfLines={1}>
            {title?.trim() || url?.trim() || browserId}
          </Text>
          <View style={styles.actions}>
            {open === browserId ? null : <Button testID="handoff-open" kind="primary" label={say.takeOver} onPress={() => onOpen(browserId)} />}
            <Button testID="handoff-done" kind={open === browserId ? "primary" : "secondary"} label={say.done} busy={busy === browserId} onPress={() => answer(browserId, "complete")} />
            <Button testID="handoff-cancel" kind="plain" label={say.cancel} disabled={busy === browserId} onPress={() => answer(browserId, "cancel")} />
          </View>
        </View>
      ))}
      {failed ? <ErrorNote message={say.failed} /> : null}
    </ScrollView>
  );
}

const styles = StyleSheet.create({
  // Several requests scroll, so that the page stays in sight.
  list: { flexGrow: 0, maxHeight: "50%" },
  cards: { paddingHorizontal: space.l, paddingVertical: space.s, gap: space.s },
  card: { borderWidth: StyleSheet.hairlineWidth, borderRadius: radius.card, padding: space.m, gap: space.s },
  actions: { flexDirection: "row", flexWrap: "wrap", gap: space.s },
});
