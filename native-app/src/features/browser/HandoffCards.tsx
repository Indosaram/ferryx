import { ScrollView, StyleSheet, useWindowDimensions, View } from "react-native";

import { strings } from "../../strings";
import { Button, ErrorNote, radius, space, Status, Text, useTheme } from "../../ui";
import type { Handoff } from "./reference";
import type { Handoffs, Outcome } from "./useHandoffs";

const say = strings.browser.handoff;
/** Above this text size, or in a window lower than this (a phone on its side), a card would leave no room for the page. */
const LARGE_TEXT = 1.5;
const LOW_WINDOW = 500;

export type HandoffDeed = Readonly<{ requestId: string; browserId: string; act: "open" | Outcome }>;
type Act = (deed: HandoffDeed) => void;
type Shown = {
  /** The tab on the screen. */
  open: string | null;
  onAct: Act;
};

/** Requests for help above the page: cards, or where those do not fit one row that opens them in a sheet. */
export function HandoffCards({ handoffs: { pending, busy, failed }, open, onAct, onMore }: Shown & { handoffs: Handoffs; onMore: () => void }) {
  const { fontScale, height } = useWindowDimensions();
  const { colors } = useTheme();
  if (pending.length === 0) return null;
  const error = failed ? <ErrorNote message={say.failed} /> : null;
  if (fontScale > LARGE_TEXT || height < LOW_WINDOW) {
    return (
      <View style={[styles.cards, { backgroundColor: colors.surface }]}>
        <Button testID="handoff-more" icon="question" wide label={say.help(pending.length)} busy={busy !== null} onPress={onMore} />
        {error}
      </View>
    );
  }
  return (
    <ScrollView style={styles.list} contentContainerStyle={styles.cards}>
      {pending.map((record) => (
        <HandoffCard key={record.requestId} record={record} busy={busy === record.requestId} open={open} onAct={onAct} />
      ))}
      {error}
    </ScrollView>
  );
}

export function HandoffCard({ record: { requestId, browserId, title, url, reason }, busy, open, onAct }: Shown & { record: Handoff; busy: boolean }) {
  const { colors } = useTheme();
  const act = (what: HandoffDeed["act"]) => () => onAct({ requestId, browserId, act: what });
  return (
    <View testID={`handoff-${browserId}`} style={[styles.card, { backgroundColor: colors.surface, borderColor: colors.border }]}>
      <Status kind="waiting" label={say.needed} />
      <Text>{reason?.trim() || say.noReason}</Text>
      <Text variant="caption" color="textSecondary" numberOfLines={1}>
        {title?.trim() || url?.trim() || browserId}
      </Text>
      <View style={styles.actions}>
        {open === browserId ? null : <Button testID="handoff-open" kind="primary" label={say.takeOver} onPress={act("open")} />}
        <Button testID="handoff-done" kind={open === browserId ? "primary" : "secondary"} label={say.done} busy={busy} onPress={act("complete")} />
        <Button testID="handoff-cancel" kind="plain" label={say.cancel} disabled={busy} onPress={act("cancel")} />
      </View>
    </View>
  );
}

const styles = StyleSheet.create({
  // Several requests scroll, so that the page stays in sight.
  list: { flexGrow: 0, maxHeight: "50%" },
  cards: { paddingHorizontal: space.l, paddingVertical: space.s, gap: space.s },
  card: { borderWidth: StyleSheet.hairlineWidth, borderRadius: radius.card, padding: space.m, gap: space.s },
  actions: { flexDirection: "row", flexWrap: "wrap", gap: space.s },
});
