import { Alert, StyleSheet, View } from "react-native";
import { useSafeAreaInsets } from "react-native-safe-area-context";

import type { MigrationChoice } from "../../modules/ferryx-migration";
import { strings } from "../strings";
import { Button, ErrorNote, Loading, Screen, space, Text, useTheme } from "../ui";
import type { PhoneStart } from "./usePhoneStart";

const { notices, choice: wordsOf, retry, loading: loadingLabel, cancel } = strings.migration;

/** Before the first screen: nothing for a moment, then that it loads, or why the app cannot go on and what to do. */
export function StartScreen({ started, loading, tryAgain }: PhoneStart) {
  const { colors } = useTheme();
  const { top } = useSafeAreaInsets();
  const blocked = started?.state === "blocked" && started.notice !== "background" ? started : null;

  const choose = (way: MigrationChoice) => {
    // Newer changes are lost for good.
    if (way.kind !== "fresh" && way.kind !== "older") return tryAgain(way);
    const { label, loses } = wordsOf(way);
    Alert.alert(label, loses, [
      { text: cancel, style: "cancel" },
      { text: label, style: "destructive", onPress: () => tryAgain(way) },
    ]);
  };

  return (
    <View testID="start" style={[styles.start, { backgroundColor: colors.screen, paddingTop: top }]}>
      {blocked ? (
        <Screen>
          <View style={styles.choices}>
            <ErrorNote message={notices[blocked.notice]} action={{ label: retry, onPress: () => tryAgain() }} />
            {blocked.choices.map((way) => {
              const { label, loses } = wordsOf(way);
              return (
                <View key={way.kind} style={styles.choice}>
                  <Button wide label={label} onPress={() => choose(way)} />
                  <Text variant="secondary" color="textSecondary">
                    {loses}
                  </Text>
                </View>
              );
            })}
          </View>
        </Screen>
      ) : loading ? (
        <Loading label={loadingLabel} />
      ) : null}
    </View>
  );
}

const styles = StyleSheet.create({
  start: { flex: 1 },
  choices: { gap: space.xl },
  choice: { gap: space.s, paddingHorizontal: space.l },
});
