import { LegendList } from "@legendapp/list/react-native";
import type { ReactElement } from "react";
import { Platform, RefreshControl, StyleSheet, View } from "react-native";
import { useSafeAreaInsets } from "react-native-safe-area-context";

import { useTheme } from "./theme/ThemeProvider";
import { CONTENT_WIDTH } from "./tokens";

export type ListProps<Item> = {
  data: readonly Item[];
  keyOf: (item: Item) => string;
  renderItem: (item: Item) => ReactElement;
  /** Close to the usual row height; rows are measured as they appear. */
  estimatedItemSize: number;
  header?: ReactElement;
  empty?: ReactElement;
  footer?: ReactElement;
  /** Rows of one type take over each other's views while scrolling. Name the types where rows differ a lot. */
  typeOf?: (item: Item) => string;
  /** Pulling down calls this; `refreshing` keeps the platform's spinner in place. */
  onRefresh?: () => void;
  refreshing?: boolean;
  /** Called close to the end, for the next page. */
  onEnd?: () => void;
  testID?: string;
};

/** A long list that scrolls under the header and the home indicator. */
export function List<Item>({ data, keyOf, renderItem, estimatedItemSize, header, empty, footer, typeOf, onRefresh, refreshing = false, onEnd, testID }: ListProps<Item>) {
  const { colors } = useTheme();
  const insets = useSafeAreaInsets();
  return (
    <LegendList
      testID={testID}
      data={data}
      keyExtractor={keyOf}
      estimatedItemSize={estimatedItemSize}
      recycleItems
      // Rows may depend on more than their item, such as a selection.
      extraData={renderItem}
      renderItem={({ item }) => <View style={styles.item}>{renderItem(item)}</View>}
      ListHeaderComponent={header}
      ListEmptyComponent={empty}
      ListFooterComponent={footer}
      getItemType={typeOf}
      onEndReached={onEnd}
      onEndReachedThreshold={0.5}
      contentInsetAdjustmentBehavior="automatic"
      // Android draws under its navigation bar: end above it, so that no row shows through the buttons.
      style={Platform.OS === "android" && { marginBottom: insets.bottom }}
      keyboardShouldPersistTaps="handled"
      refreshControl={
        onRefresh ? (
          <RefreshControl
            refreshing={refreshing}
            onRefresh={onRefresh}
            tintColor={colors.textSecondary}
            colors={[colors.link]}
            progressBackgroundColor={colors.raised}
          />
        ) : undefined
      }
    />
  );
}

const styles = StyleSheet.create({ item: { width: "100%", maxWidth: CONTENT_WIDTH, alignSelf: "center" } });
