import { LegendList } from "@legendapp/list/react-native";
import { useCallback, useEffect, useRef, useState } from "react";
import { FlatList, Pressable, StyleSheet, Text, View } from "react-native";

import { launchArgument } from "./launch";
import { rowsFrom, type Row } from "./transcript";

const SEED = 10_000;
const PAGE = 50;

/** One change each from "legend", to find what a memory or frame difference comes from. */
const VARIANTS = ["legend", "norecycle", "noanchor", "flatlist", "plain", "const"] as const;
type Variant = (typeof VARIANTS)[number];
const CONSTANT_TEXT = rowsFrom(0, 1)[0]!.text;

/**
 * A 10,000-row transcript: the last row grows 20 times a second, a new row follows every two seconds,
 * and older rows are prepended every three seconds and when the top is reached.
 */
export function TranscriptScreen() {
  const [rows, setRows] = useState<Row[]>(() => rowsFrom(0, SEED));
  const [streaming, setStreaming] = useState(() => launchArgument("SpikeAuto") !== undefined);

  const [variant, setVariant] = useState<Variant>("legend");
  const latest = useRef(rows);
  latest.current = rows;

  // What the data itself holds, next to the memory samples taken from outside.
  useEffect(() => {
    const timer = setInterval(() => {
      const chars = latest.current.reduce((sum, row) => sum + row.text.length, 0);
      const heap = (globalThis as HermesGlobal).HermesInternal?.getInstrumentedStats?.();
      console.log(`TERM_MEM rows=${latest.current.length} chars=${chars} jsAlloc=${heap?.js_allocatedBytes} jsHeap=${heap?.js_heapSize}`);
    }, 10_000);
    return () => clearInterval(timer);
  }, []);

  const renderItem = ({ item }: { item: Row }) =>
    variant === "plain" ? <View style={styles.plain} /> : <Text style={styles.row}>{variant === "const" ? CONSTANT_TEXT : item.text}</Text>;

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
      <View style={styles.variants}>
        {VARIANTS.map(name => (
          <Pressable accessibilityRole="button" key={name} onPress={() => setVariant(name)} style={styles.chip}>
            <Text style={name === variant ? styles.count : styles.label}>{name}</Text>
          </Pressable>
        ))}
      </View>
      {variant === "flatlist" ? (
        <FlatList
          data={rows}
          keyExtractor={row => row.id}
          renderItem={renderItem}
          maintainVisibleContentPosition={{ minIndexForVisible: 0 }}
          onStartReached={prepend}
          style={styles.fill}
        />
      ) : (
        <LegendList
          key={variant}
          data={rows}
          keyExtractor={row => row.id}
          renderItem={renderItem}
          estimatedItemSize={90}
          recycleItems={variant !== "norecycle"}
          initialScrollAtEnd
          maintainScrollAtEnd={variant !== "noanchor"}
          maintainVisibleContentPosition={variant === "noanchor" ? false : { data: true, size: true }}
          onStartReached={prepend}
          style={styles.fill}
        />
      )}
    </View>
  );
}

type HermesGlobal = { HermesInternal?: { getInstrumentedStats?: () => Record<string, number> } };

const styles = StyleSheet.create({
  fill: { flex: 1 },
  bar: { alignItems: "center", flexDirection: "row", gap: 8, padding: 8 },
  button: { backgroundColor: "#333", paddingHorizontal: 20, paddingVertical: 10 },
  label: { color: "#fff" },
  count: { color: "#9f9" },
  variants: { flexDirection: "row", flexWrap: "wrap" },
  chip: { paddingHorizontal: 10, paddingVertical: 8 },
  plain: { backgroundColor: "#222", borderBottomColor: "#333", borderBottomWidth: 1, height: 90 },
  row: { borderBottomColor: "#333", borderBottomWidth: 1, color: "#eee", fontSize: 14, padding: 10 },
});
