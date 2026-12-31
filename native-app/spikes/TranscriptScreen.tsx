import { LegendList } from "@legendapp/list/react-native";
import { useCallback, useEffect, useRef, useState, useSyncExternalStore } from "react";
import { FlatList, Pressable, StyleSheet, Text, View } from "react-native";

import { launchArgument } from "./launch";
import { rowsFrom, type Row } from "./transcript";

const SEED = 10_000;
const PAGE = 50;
/** Rows kept while new ones arrive; the oldest go and are paged in again when they are wanted. */
const RETAINED = 2_000;
/** The oldest rows are dropped this many at a time, so that most appends only append. */
const DROP_BATCH = 200;

/** One change each from "legend", to find what a memory or frame difference comes from. */
const VARIANTS = ["legend", "lastrow", "arrayswap", "norecycle", "noanchor", "flatlist", "plain", "const"] as const;
type Variant = (typeof VARIANTS)[number];
const CONSTANT_TEXT = rowsFrom(0, 1)[0]!.text;

/**
 * The last part of a 10,000-row transcript: the last row grows 20 times a second, a new row follows every two seconds,
 * and older rows are prepended every three seconds and when the top is reached.
 */
export function TranscriptScreen() {
  const [rows, setRows] = useState<Row[]>(() => rowsFrom(SEED - RETAINED, RETAINED));
  const [streaming, setStreaming] = useState(() => launchArgument("SpikeAuto") !== undefined);

  const [variant, setVariant] = useState<Variant>("legend");
  const [live] = useState(createLiveText);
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
    variant === "plain" ? <View style={styles.plain} /> : <RowText live={live} id={item.id} text={variant === "const" ? CONSTANT_TEXT : item.text} />;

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
      const last = latest.current.at(-1)!;
      if (variant === "lastrow") {
        // Streaming alone: the list data never changes and the row keeps its size.
        live.set(last.id, `${last.text} token${ticks % 40}`);
      } else if (ticks % 40 === 0) {
        // The finished text moves into the data once, together with the row that follows it.
        const text = live.textOf(last.id, last.text);
        setRows(current => {
          const next = [...current.slice(0, -1), { id: last.id, text }, ...rowsFrom(Number(last.id) + 1, 1)];
          return next.length > RETAINED + DROP_BATCH ? next.slice(-RETAINED) : next;
        });
      } else if (variant === "arrayswap") {
        setRows(current => [...current.slice(0, -1), { id: last.id, text: `${current.at(-1)!.text} token${ticks}` }]);
      } else {
        // Only the row that shows this text renders; the list keeps the same data.
        live.set(last.id, `${live.textOf(last.id, last.text)} token${ticks}`);
      }
      if (ticks % 60 === 0 && variant !== "lastrow") prepend();
    }, 50);
    return () => clearInterval(timer);
  }, [streaming, variant, live, prepend]);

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

/** The text of the row that is being streamed, outside the list data. */
function createLiveText() {
  let id: string | undefined;
  let value = "";
  const listeners = new Set<() => void>();
  return {
    textOf: (row: string, text: string) => (row === id ? value : text),
    set(row: string, text: string) {
      id = row;
      value = text;
      listeners.forEach(listener => listener());
    },
    subscribe(listener: () => void) {
      listeners.add(listener);
      return () => {
        listeners.delete(listener);
      };
    },
  };
}

function RowText({ live, id, text }: { live: ReturnType<typeof createLiveText>; id: string; text: string }) {
  const shown = useSyncExternalStore(live.subscribe, () => live.textOf(id, text));
  return <Text style={styles.row}>{shown}</Text>;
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
