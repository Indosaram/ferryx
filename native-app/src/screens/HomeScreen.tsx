import { LegendList } from "@legendapp/list/react-native";
import { useTheme } from "@react-navigation/native";
import { StyleSheet, Text, View } from "react-native";
import Animated, { FadeIn } from "react-native-reanimated";
import { useSafeAreaInsets } from "react-native-safe-area-context";

import { type RuntimeFact, runtimeFacts } from "../runtimeFacts";

const facts = runtimeFacts();

/** Placeholder until the machine list replaces it: shows what the build runs on. */
export function HomeScreen() {
  const insets = useSafeAreaInsets();
  return (
    <Animated.View entering={FadeIn} style={styles.screen}>
      <LegendList
        testID="facts"
        data={facts}
        keyExtractor={fact => fact.label}
        estimatedItemSize={52}
        recycleItems
        renderItem={({ item }) => <FactRow fact={item} />}
        contentContainerStyle={{ paddingBottom: insets.bottom }}
      />
    </Animated.View>
  );
}

function FactRow({ fact }: { fact: RuntimeFact }) {
  const { colors } = useTheme();
  return (
    <View style={[styles.row, { borderBottomColor: colors.border }]}>
      <Text style={[styles.text, { color: colors.text }]}>{fact.label}</Text>
      <Text style={[styles.text, { color: colors.text }]}>{fact.value}</Text>
    </View>
  );
}

const styles = StyleSheet.create({
  screen: { flex: 1 },
  row: {
    minHeight: 52,
    paddingHorizontal: 16,
    paddingVertical: 14,
    flexDirection: "row",
    justifyContent: "space-between",
    gap: 16,
    borderBottomWidth: StyleSheet.hairlineWidth,
  },
  text: { fontSize: 17 },
});
