import { type NavigationProp, useNavigation } from "@react-navigation/native";
import { useCallback, useSyncExternalStore } from "react";
import { StyleSheet, View } from "react-native";
import Animated, { FadeIn } from "react-native-reanimated";

import { coreFailure } from "../coreStart";
import { internalBuild } from "../internalBuild";
import type { RootStackParamList } from "../navigation/RootStack";
import { runtimeFacts } from "../runtimeFacts";
import { usePhone } from "../start/usePhoneStart";
import { strings } from "../strings";
import { ErrorNote, List, Row, space } from "../ui";

const facts = runtimeFacts();

/** Placeholder until the machine list replaces it: shows what the build runs on. */
export function HomeScreen() {
  const navigation = useNavigation<NavigationProp<RootStackParamList>>();
  const notices = useNotices();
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
            <View style={styles.notes}>
              {coreFailure ? <ErrorNote message={strings.connectionsUnavailable(coreFailure)} /> : null}
              {notices.map((notice) => <ErrorNote key={notice} message={notice} />)}
            </View>
            {internalBuild() ? (
              <Row testID="open-gallery" icon="palette" title="Component gallery" opens onPress={() => navigation.navigate("Gallery")} />
            ) : null}
          </>
        }
      />
    </Animated.View>
  );
}

/** What is wrong with the phone's stored state, as it is now. */
function useNotices(): string[] {
  const phone = usePhone();
  const subscribe = useCallback((listener: () => void) => phone?.data.subscribe(listener) ?? (() => {}), [phone]);
  const expired = useSyncExternalStore(subscribe, () => phone?.data.sessionExpired() ?? false);
  const keyMissing = useSyncExternalStore(subscribe, () => phone?.data.attachIdentity() === "importing");
  return [
    ...(expired ? [strings.connection.signedOut] : []),
    ...(keyMissing ? [strings.migration.keyMissing] : []),
    ...(phone?.notices ?? []),
  ];
}

const styles = StyleSheet.create({ screen: { flex: 1 }, notes: { gap: space.s } });
