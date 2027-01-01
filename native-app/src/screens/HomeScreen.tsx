import { type NavigationProp, useNavigation } from "@react-navigation/native";
import { StyleSheet } from "react-native";
import Animated, { FadeIn } from "react-native-reanimated";

import { coreFailure } from "../coreStart";
import { internalBuild } from "../internalBuild";
import type { RootStackParamList } from "../navigation/RootStack";
import { runtimeFacts } from "../runtimeFacts";
import { strings } from "../strings";
import { ErrorNote, List, Row } from "../ui";

const facts = runtimeFacts();

/** Placeholder until the machine list replaces it: shows what the build runs on. */
export function HomeScreen() {
  const navigation = useNavigation<NavigationProp<RootStackParamList>>();
  return (
    <Animated.View entering={FadeIn} style={styles.screen}>
      <List
        testID="facts"
        data={facts}
        keyOf={fact => fact.label}
        estimatedItemSize={52}
        renderItem={fact => <Row title={fact.label} value={fact.value} />}
        header={
          <>
            {coreFailure ? <ErrorNote message={strings.connectionsUnavailable(coreFailure)} /> : null}
            {internalBuild() ? (
              <Row testID="open-gallery" icon="palette" title="Component gallery" opens onPress={() => navigation.navigate("Gallery")} />
            ) : null}
          </>
        }
      />
    </Animated.View>
  );
}

const styles = StyleSheet.create({ screen: { flex: 1 } });
