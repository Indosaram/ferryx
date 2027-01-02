import { createNativeStackNavigator, type NativeStackScreenProps } from "@react-navigation/native-stack";
import { ScrollView, StyleSheet } from "react-native";

import type { Target } from "../../connection/types";
import { strings } from "../../strings";
import { Sheet, space, useSheetOptions } from "../../ui";
import { BrowserScreen } from "./BrowserScreen";
import { HandoffCard, type HandoffDeed } from "./HandoffCards";
import type { Handoff } from "./reference";
import type { BrowserPlace } from "./useBrowserTabs";

/**
 * The way in for other features: navigation.navigate("Browser", { computer, place }). Offer it
 * only while `useBrowserTabs(...).offered`.
 */
export type BrowserParams = {
  Browser: {
    computer: Target;
    place?: BrowserPlace;
    /** The tab to open first. */
    browserId?: string;
    /** Set by the sheet below. */
    deed?: HandoffDeed;
  };
  BrowserHandoffs: { pending: readonly Handoff[]; open: string | null };
};

const Stack = createNativeStackNavigator<BrowserParams>();

export function useBrowserScreens() {
  const sheet = useSheetOptions();
  return (
    <Stack.Group>
      <Stack.Screen name="Browser" component={BrowserScreen} options={{ title: strings.browser.title }} />
      <Stack.Screen name="BrowserHandoffs" component={BrowserHandoffs} options={sheet({ detents: [0.5, 1] })} />
    </Stack.Group>
  );
}

/** The requests for help with room for large text. What is chosen here the browser screen below does. */
function BrowserHandoffs({ route, navigation }: NativeStackScreenProps<BrowserParams, "BrowserHandoffs">) {
  const { pending, open } = route.params;
  const act = (deed: HandoffDeed) => navigation.popTo("Browser", { deed } as BrowserParams["Browser"], { merge: true });
  return (
    <Sheet title={strings.browser.handoff.title} scrolls onClose={navigation.goBack}>
      <ScrollView testID="handoffs" contentContainerStyle={styles.cards}>
        {pending.map((record) => (
          <HandoffCard key={record.requestId} record={record} busy={false} open={open} onAct={act} />
        ))}
      </ScrollView>
    </Sheet>
  );
}

const styles = StyleSheet.create({ cards: { padding: space.l, gap: space.s } });
