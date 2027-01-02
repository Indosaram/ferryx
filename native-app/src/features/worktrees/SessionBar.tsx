import { StyleSheet, View } from "react-native";
import { Directions, Gesture, GestureDetector } from "react-native-gesture-handler";

import { strings } from "../../strings";
import { haptic, IconButton, space, Status, Text, TOUCH, Touch, useTheme } from "../../ui";
import { statusOfSession } from "./sessionStatus";
import type { SessionEntry } from "./shared";
import type { Place } from "./target";

export type SessionBarProps = { place: Place; session: SessionEntry; title: string; onSelect: (session: SessionEntry) => void; onAll: () => void };

/** Where the session stands among those of its worktree. A swipe over the bar goes to its neighbours. */
export function SessionBar({ place, session, title, onSelect, onAll }: SessionBarProps) {
  const { colors } = useTheme();
  const say = strings.sessions;
  // A place in this row must not change while an agent starts or stops to work.
  const all = [...place.sessions].sort((a, b) => a.sessionId.localeCompare(b.sessionId));
  const at = all.findIndex(({ sessionId }) => sessionId === session.sessionId);
  const [before, after] = [all[at - 1], all[at + 1]];
  const go = (to: SessionEntry | undefined) => {
    if (!to) return;
    haptic("select");
    onSelect(to);
  };
  const fling = (direction: Directions, to: SessionEntry | undefined) => Gesture.Fling().runOnJS(true).withTestId(direction === Directions.LEFT ? "swipe-left" : "swipe-right").direction(direction).onEnd((_event, done) => void (done && go(to)));
  const status = statusOfSession(session);
  return (
    <GestureDetector gesture={Gesture.Race(fling(Directions.LEFT, after), fling(Directions.RIGHT, before))}>
      <View testID="session-bar" style={[styles.bar, { borderColor: colors.border }]}>
        <IconButton icon="back" label={say.previous} disabled={!before} onPress={() => go(before)} />
        <Touch testID="session-switcher" feedback="dim" accessibilityLabel={say.switcher(title)} onPress={onAll} style={styles.middle}>
          <Text variant="secondary" numberOfLines={1} style={styles.label}>{place.label}</Text>
          <Text variant="caption" color="textSecondary">{say.position(at + 1, all.length)}</Text>
          {status ? <Status {...status} /> : null}
        </Touch>
        <IconButton icon="chevron" label={say.next} disabled={!after} onPress={() => go(after)} />
      </View>
    </GestureDetector>
  );
}

const styles = StyleSheet.create({
  bar: { minHeight: TOUCH, flexDirection: "row", alignItems: "center", borderBottomWidth: StyleSheet.hairlineWidth, paddingHorizontal: space.s },
  middle: { flex: 1, minHeight: TOUCH, flexDirection: "row", alignItems: "center", justifyContent: "center", gap: space.s },
  label: { flexShrink: 1, fontWeight: "600" },
});
