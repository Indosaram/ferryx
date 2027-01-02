import { LegendList } from "@legendapp/list/react-native";
import { useCallback, useEffect, useRef, useState, useSyncExternalStore } from "react";
import { FlatList, Pressable, StyleSheet, Text, View, type NativeScrollEvent, type NativeSyntheticEvent } from "react-native";

import { launchArgument } from "./launch";
import { rowsFrom, type Row } from "./transcript";
import { advance, latestWindow, newer, newestAt, older, textAt, TICKS_PER_ROW } from "./transcriptWindow";

/** One change each from "legend", to find what a memory or frame difference comes from. */
const VARIANTS = ["legend", "lastrow", "arrayswap", "norecycle", "noanchor", "flatlist", "plain", "const"] as const;
type Variant = (typeof VARIANTS)[number];
const CONSTANT_TEXT = rowsFrom(0, 1)[0]!.text;

/**
 * A window over a 10,000-row transcript: the newest row grows 20 times a second, a new row follows every two seconds,
 * and older rows are prepended every three seconds and when the top is reached.
 */
export function TranscriptScreen() {
  const [rows, setRows] = useState<Row[]>(() => latestWindow(0));
  const [streaming, setStreaming] = useState(() => launchArgument("SpikeAuto") !== undefined);

  const [variant, setVariant] = useState<Variant>("legend");
  const [live] = useState(createLiveText);
  const latest = useRef(rows);
  latest.current = rows;
  const ticks = useRef(0);
  const atEnd = useRef(true);
  // Remounting the list is what takes a reader back to the newest row.
  const [visit, setVisit] = useState(0);
  const following = () => atEnd.current && Number(latest.current.at(-1)!.id) >= newestAt(ticks.current) - 1;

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

  const page = useCallback((turn: (current: Row[], now: number) => Row[]) => {
    const now = ticks.current;
    setRows(current => turn(current, now));
  }, []);
  const loadOlder = useCallback(() => page((current, now) => older(current, now, "top")), [page]);
  const loadNewer = useCallback(() => page(newer), [page]);
  const showLatest = () => {
    atEnd.current = true;
    setRows(latestWindow(ticks.current));
    setVisit(count => count + 1);
  };
  const onScroll = ({ nativeEvent: { contentOffset, contentSize, layoutMeasurement } }: NativeSyntheticEvent<NativeScrollEvent>) => {
    const nearEnd = contentSize.height - layoutMeasurement.height - contentOffset.y < layoutMeasurement.height / 10;
    atEnd.current = nearEnd;
    if (nearEnd && Number(latest.current.at(-1)!.id) < newestAt(ticks.current)) loadNewer();
  };

  useEffect(() => {
    if (!streaming) return;
    const timer = setInterval(() => {
      if (variant === "lastrow") {
        // Streaming alone: the list data never changes and the row keeps its size.
        const last = latest.current.at(-1)!;
        live.set(last.id, `${last.text} token${++ticks.current % TICKS_PER_ROW}`);
        return;
      }
      const now = ++ticks.current;
      const newest = String(newestAt(now));
      if (now % TICKS_PER_ROW === 0) {
        // The finished text moves into the data once, together with the row that follows it.
        const follow = following();
        setRows(current => advance(current, now, follow));
      } else if (variant === "arrayswap") {
        setRows(current => (current.at(-1)!.id === newest ? [...current.slice(0, -1), { id: newest, text: textAt(Number(newest), now) }] : current));
      } else {
        // Only the row that shows this text renders; the list keeps the same data.
        live.set(newest, textAt(Number(newest), now));
      }
      if (now % 60 === 0) {
        const reader = following() ? "following" : "elsewhere";
        setRows(current => older(current, now, reader));
      }
    }, 50);
    return () => clearInterval(timer);
  }, [streaming, variant, live]);

  return (
    <View style={styles.fill}>
      <View style={styles.bar}>
        <Pressable accessibilityRole="button" onPress={() => setStreaming(on => !on)} style={styles.button}>
          <Text style={styles.label}>{streaming ? "Stop" : "Stream"}</Text>
        </Pressable>
        <Pressable accessibilityRole="button" onPress={loadOlder} style={styles.button}>
          <Text style={styles.label}>Prepend</Text>
        </Pressable>
        <Pressable accessibilityRole="button" onPress={showLatest} style={styles.button}>
          <Text style={styles.label}>Latest</Text>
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
          key={visit}
          data={rows}
          keyExtractor={row => row.id}
          renderItem={renderItem}
          maintainVisibleContentPosition={{ minIndexForVisible: 0 }}
          onStartReached={loadOlder}
          onEndReached={loadNewer}
          onScroll={onScroll}
          style={styles.fill}
        />
      ) : (
        <LegendList
          key={`${variant}-${visit}`}
          data={rows}
          keyExtractor={row => row.id}
          renderItem={renderItem}
          estimatedItemSize={90}
          recycleItems={variant !== "norecycle"}
          initialScrollAtEnd
          maintainScrollAtEnd={variant !== "noanchor"}
          maintainVisibleContentPosition={variant === "noanchor" ? false : { data: true, size: true }}
          onStartReached={loadOlder}
          onEndReached={loadNewer}
          onScroll={onScroll}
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
