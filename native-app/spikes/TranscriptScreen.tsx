import { LegendList } from "@legendapp/list/react-native";
import { useCallback, useEffect, useState } from "react";
import { Pressable, StyleSheet, Text, View } from "react-native";

import { launchArgument } from "./launch";
import { rowsFrom, type Row } from "./transcript";

const SEED = 10_000;
const PAGE = 50;

/**
 * A 10,000-row transcript: the last row grows 20 times a second, a new row follows every two seconds,
 * and older rows are prepended every three seconds and when the top is reached.
 */
export function TranscriptScreen() {
  const [rows, setRows] = useState<Row[]>(() => rowsFrom(0, SEED));
  const [streaming, setStreaming] = useState(() => launchArgument("SpikeAuto") !== undefined);

  const prepend = useCallback(() => {
    setRows(current => {
      const first = Number(current[0]!.id);
      console.log(`TERM_LIST prepend before=${first} total=${current.length + PAGE}`);
      return [...rowsFrom(first - PAGE, PAGE), ...current];
    });
  }, []);

  useEffect(() => {
    if (!streaming) return;
    let ticks = 0;
    const timer = setInterval(() => {
      ticks++;
      setRows(current => {
        if (ticks % 40 === 0) return [...current, ...rowsFrom(Number(current.at(-1)!.id) + 1, 1)];
        const last = current.at(-1)!;
        const next = current.slice();
        next[next.length - 1] = { id: last.id, text: `${last.text} token${ticks}` };
        return next;
      });
      if (ticks % 60 === 0) prepend();
    }, 50);
    return () => clearInterval(timer);
  }, [streaming, prepend]);

  return (
    <View style={styles.fill}>
      <View style={styles.bar}>
        <Pressable accessibilityRole="button" onPress={() => setStreaming(on => !on)} style={styles.button}>
          <Text style={styles.label}>{streaming ? "Stop" : "Stream"}</Text>
        </Pressable>
        <Pressable accessibilityRole="button" onPress={prepend} style={styles.button}>
          <Text style={styles.label}>Prepend</Text>
        </Pressable>
        <Text style={styles.count}>{rows.length} rows</Text>
      </View>
      <LegendList
        data={rows}
        keyExtractor={row => row.id}
        renderItem={({ item }) => <Text style={styles.row}>{item.text}</Text>}
        estimatedItemSize={90}
        recycleItems
        initialScrollAtEnd
        maintainScrollAtEnd
        maintainVisibleContentPosition={{ data: true, size: true }}
        onStartReached={prepend}
        style={styles.fill}
      />
    </View>
  );
}

const styles = StyleSheet.create({
  fill: { flex: 1 },
  bar: { alignItems: "center", flexDirection: "row", gap: 8, padding: 8 },
  button: { backgroundColor: "#333", paddingHorizontal: 20, paddingVertical: 10 },
  label: { color: "#fff" },
  count: { color: "#9f9" },
  row: { borderBottomColor: "#333", borderBottomWidth: 1, color: "#eee", fontSize: 14, padding: 10 },
});
