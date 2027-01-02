import { type ReactNode, type Ref, useEffect, useImperativeHandle, useState } from "react";
import { StyleSheet, useWindowDimensions, View } from "react-native";

import { strings } from "../../../strings";
import { Button, IconButton, space, Text, Touch, useTheme } from "../../../ui";

export type Decision = { readonly id: string; readonly content: ReactNode };
export type ShelfHandle = { step(by: 1 | -1): void; fold(): void };

/** What the person has to decide, one at a time above the message box. Folding it away decides nothing. */
export function Shelf({ items, ref }: { items: readonly Decision[]; ref?: Ref<ShelfHandle> }) {
  const { colors } = useTheme();
  const { height } = useWindowDimensions();
  const say = strings.chatWriting.prompt;
  const [chosen, setChosen] = useState<string | null>(null);
  const [folded, setFolded] = useState(false);
  const newest = items.at(-1)?.id ?? null;
  // A new decision shows itself.
  useEffect(() => {
    setFolded(false);
    setChosen(null);
  }, [newest]);
  const at = Math.max(0, items.findIndex(({ id }) => id === chosen));
  const shown = items[at];
  const step = (by: 1 | -1) => setChosen(items[at + by]?.id ?? shown?.id ?? null);
  useImperativeHandle(ref, () => ({ step, fold: () => setFolded(true) }));
  if (!shown) return null;
  if (folded) {
    return (
      <Touch testID="shelf-show" accessibilityLabel={`${say.hidden(items.length)}. ${say.show}`} onPress={() => setFolded(false)} style={[styles.folded, { borderColor: colors.border }]}>
        <Text variant="secondary" style={styles.title}>{say.hidden(items.length)}</Text>
        <Text variant="secondary" color="link">{say.show}</Text>
      </Touch>
    );
  }
  return (
    // Half the screen at most, so that the conversation it is about stays in sight.
    <View testID="shelf" style={[styles.shelf, { borderColor: colors.border, maxHeight: height * 0.5 }]}>
      <View style={styles.head}>
        <Text variant="caption" color="textSecondary" style={styles.title}>{items.length > 1 ? say.position(at + 1, items.length) : say.waiting}</Text>
        {items.length > 1 ? (
          <>
            <IconButton testID="shelf-previous" icon="back" label={say.previous} disabled={at === 0} onPress={() => step(-1)} />
            <IconButton testID="shelf-next" icon="forward" label={say.next} disabled={at === items.length - 1} onPress={() => step(1)} />
          </>
        ) : null}
        <Button testID="shelf-later" label={say.later} kind="plain" onPress={() => setFolded(true)} />
      </View>
      {/* Each keeps what was typed into it. */}
      {items.map(({ id, content }) => <View key={id} style={id === shown.id ? styles.content : styles.hidden}>{content}</View>)}
    </View>
  );
}

const styles = StyleSheet.create({
  shelf: { borderTopWidth: StyleSheet.hairlineWidth },
  head: { minHeight: 48, flexDirection: "row", alignItems: "center", paddingLeft: space.l },
  title: { flex: 1 },
  content: { flexShrink: 1 },
  hidden: { display: "none" },
  folded: { minHeight: 48, flexDirection: "row", alignItems: "center", gap: space.s, paddingHorizontal: space.l, borderTopWidth: StyleSheet.hairlineWidth },
});
