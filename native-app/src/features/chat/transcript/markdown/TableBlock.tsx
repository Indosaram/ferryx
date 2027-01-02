import type { Table } from "mdast";
import { memo } from "react";
import { ScrollView, StyleSheet, useWindowDimensions, View } from "react-native";

import { strings } from "../../../../strings";
import { MenuButton, radius, space, Text, useTheme } from "../../../../ui";
import { useActions } from "../context";
import { Inline } from "./Markdown";
import { gridOf, type TableFormat, writeTable } from "./table";

const NARROW = 64;
const WIDE = 260;
const LETTER = 8.2;
/** Letters of East Asian scripts are about twice as wide. */
const lettersIn = (text: string) => [...text].reduce((sum, letter) => sum + (letter.codePointAt(0)! > 0x2e7f ? 2 : 1), 0);

/** A table that scrolls sideways on its own. Copying it is offered, since its cells cannot be selected well on a phone. */
export const TableBlock = memo(function TableBlock({ table }: { table: Table }) {
  const { colors } = useTheme();
  const { fontScale } = useWindowDimensions();
  const { copy } = useActions();
  const say = strings.chat.table;
  const grid = gridOf(table);
  const widths = grid[0]!.map((_, column) => {
    const letters = Math.max(...grid.map((row) => lettersIn(row[column]!)));
    return Math.min(WIDE, Math.max(NARROW, letters * LETTER + 2 * space.m)) * Math.min(fontScale, 1.6);
  });
  const offer = (format: TableFormat) => ({ label: say[format], icon: "copy" as const, onSelect: () => void copy(writeTable(table, format)) });
  return (
    <View style={[styles.block, { borderColor: colors.border }]}>
      <ScrollView horizontal nestedScrollEnabled showsHorizontalScrollIndicator={false}>
        <View>
          {table.children.map((row, index) => (
            <View key={index} style={[styles.row, index > 0 && { borderTopWidth: StyleSheet.hairlineWidth, borderTopColor: colors.border }, index === 0 && { backgroundColor: colors.surface }]}>
              {widths.map((width, column) => (
                <View key={column} style={[styles.cell, { width }]}>
                  <Text variant="secondary" style={[index === 0 && styles.head, { textAlign: table.align?.[column] ?? "auto" }]}>
                    <Inline nodes={row.children[column]?.children ?? []} />
                  </Text>
                </View>
              ))}
            </View>
          ))}
        </View>
      </ScrollView>
      <View style={[styles.bar, { borderTopColor: colors.border }]}>
        <MenuButton testID="table-copy" icon="copy" label={say.copy} actions={[offer("markdown"), offer("csv"), offer("html")]} />
      </View>
    </View>
  );
});

const styles = StyleSheet.create({
  block: { borderWidth: StyleSheet.hairlineWidth, borderRadius: radius.control, overflow: "hidden" },
  row: { flexDirection: "row" },
  cell: { paddingHorizontal: space.m, paddingVertical: space.s },
  head: { fontWeight: "600" },
  bar: { alignItems: "flex-end", borderTopWidth: StyleSheet.hairlineWidth },
});
