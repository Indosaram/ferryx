import { ScrollView, StyleSheet, View } from "react-native";

import { strings } from "../../../strings";
import { Row, RowGroup, space, Text } from "../../../ui";

const say = strings.chat.empty;

/** Nothing was said yet: what this is for, and something to begin with. */
export function Hero({ place, note, onPrompt }: { place: string; note?: string; onPrompt: ((prompt: string) => void) | null }) {
  return (
    <ScrollView testID="hero" contentContainerStyle={styles.hero} keyboardShouldPersistTaps="handled">
      <View style={styles.words}>
        <Text variant="title" accessibilityRole="header" style={styles.centered}>{say.title(place)}</Text>
        <Text variant="secondary" color="textSecondary" style={styles.centered}>{note ?? say.detail}</Text>
      </View>
      {onPrompt ? <RowGroup>{say.prompts(place).map((prompt) => <Row key={prompt} testID="starter" title={prompt} onPress={() => onPrompt(prompt)} />)}</RowGroup> : null}
    </ScrollView>
  );
}

const styles = StyleSheet.create({
  hero: { flexGrow: 1, justifyContent: "center", gap: space.xl, paddingVertical: space.xl },
  words: { gap: space.s, paddingHorizontal: space.xl },
  centered: { textAlign: "center" },
});
