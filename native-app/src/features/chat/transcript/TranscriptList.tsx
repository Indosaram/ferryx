// The one place that knows which list draws the transcript. Everything else talks to TranscriptListProps
// and ListHandle, so another list, or a native one, can take its place.
import { LegendList, type LegendListRef } from "@legendapp/list/react-native";
import { memo, type ReactElement, type Ref, useCallback, useImperativeHandle, useRef } from "react";
import { type NativeScrollEvent, type NativeSyntheticEvent, StyleSheet, View } from "react-native";

import { CONTENT_WIDTH, space } from "../../../ui/tokens";
import { RowView } from "./parts/RowView";
import { type RowStore, useRowKeys } from "./rowStore";

/** This close to the end counts as being there. */
const NEAR = 80;

export interface ListHandle {
  toEnd(): void;
  toRow(key: string): void;
  /** A screen up or down, for the page keys. */
  page(direction: 1 | -1): void;
}

export type TranscriptListProps = {
  store: RowStore;
  header: ReactElement | null;
  footer: ReactElement | null;
  /** The first row is close. */
  onStart: () => void;
  onAtEnd: (atEnd: boolean) => void;
  ref?: Ref<ListHandle>;
};

/**
 * Starts at the end, stays there while it is there, and keeps the line being read in place when rows
 * come before it or change their height. Its data are the keys alone.
 */
export const TranscriptList = memo(function TranscriptList({ store, header, footer, onStart, onAtEnd, ref }: TranscriptListProps) {
  const keys = useRowKeys(store);
  const list = useRef<LegendListRef>(null);
  const at = useRef({ offset: 0, height: 0, atEnd: true });
  useImperativeHandle(
    ref,
    () => ({
      toEnd: () => void list.current?.scrollToEnd({ animated: true }),
      toRow(key) {
        const index = store.keys().indexOf(key);
        if (index >= 0) void list.current?.scrollToIndex({ index, animated: false, viewPosition: 0.3 });
      },
      page: (direction) => void list.current?.scrollToOffset({ offset: Math.max(0, at.current.offset + direction * at.current.height * 0.85), animated: true }),
    }),
    [store],
  );
  const onScroll = useCallback(
    ({ nativeEvent: { contentOffset, contentSize, layoutMeasurement } }: NativeSyntheticEvent<NativeScrollEvent>) => {
      const atEnd = contentSize.height - layoutMeasurement.height - contentOffset.y < NEAR;
      const before = at.current.atEnd;
      at.current = { offset: contentOffset.y, height: layoutMeasurement.height, atEnd };
      if (atEnd !== before) onAtEnd(atEnd);
    },
    [onAtEnd],
  );
  const renderItem = useCallback(
    ({ item }: { item: string }) => (
      <View style={styles.item}>
        <RowView key={item} store={store} id={item} />
      </View>
    ),
    [store],
  );
  return (
    <LegendList
      ref={list}
      testID="transcript"
      data={keys}
      keyExtractor={(key) => key}
      renderItem={renderItem}
      getItemType={(key) => store.row(key)?.kind}
      estimatedItemSize={90}
      // Rows differ too much to take over each other's views, and each remembers what is open in it.
      recycleItems={false}
      initialScrollAtEnd
      maintainScrollAtEnd
      maintainScrollAtEndThreshold={0.1}
      maintainVisibleContentPosition={{ data: true, size: true }}
      ListHeaderComponent={header}
      ListFooterComponent={footer}
      onStartReached={onStart}
      onStartReachedThreshold={0.5}
      onScroll={onScroll}
      keyboardDismissMode="interactive"
      keyboardShouldPersistTaps="handled"
      contentContainerStyle={styles.content}
      style={styles.fill}
    />
  );
});

const styles = StyleSheet.create({
  fill: { flex: 1 },
  content: { paddingVertical: space.s },
  item: { width: "100%", maxWidth: CONTENT_WIDTH, alignSelf: "center" },
});
