import { createNativeStackNavigator } from "@react-navigation/native-stack";

import { useSheetOptions } from "../../ui";
import { CustomizeKeysSheet } from "./CustomizeKeysSheet";

export type TerminalParams = { TerminalKeys: undefined };

const Stack = createNativeStackNavigator<TerminalParams>();

/** What the terminal opens over itself. The terminal is not a screen: it is what a session's screen shows. */
export function useTerminalScreens() {
  const sheet = useSheetOptions();
  return <Stack.Screen name="TerminalKeys" component={CustomizeKeysSheet} options={sheet({ detents: [0.6, 1] })} />;
}
