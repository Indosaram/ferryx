import { NavigationContainer } from "@react-navigation/native";
import { StyleSheet } from "react-native";
import { GestureHandlerRootView } from "react-native-gesture-handler";
import { KeyboardProvider } from "react-native-keyboard-controller";
import { initialWindowMetrics, SafeAreaProvider } from "react-native-safe-area-context";

import { ConnectionProvider } from "./connection/ConnectionProvider";
import { memoryHosts, waitingAccess } from "./connection/waiting";
import { coreFailure } from "./coreStart";
import { RootStack } from "./navigation/RootStack";
import { StartScreen } from "./start/StartScreen";
import { PhoneProvider, usePhoneStart } from "./start/usePhoneStart";
import { createMemoryThemeStorage, navigationTheme, ThemeProvider, useTheme } from "./ui";

/** Until the phone's own theme can be read. */
const startThemes = createMemoryThemeStorage();
const hosts = memoryHosts();

export function App() {
  const start = usePhoneStart();
  const phone = start.started?.state === "ready" ? start.started.phone : null;
  return (
    <GestureHandlerRootView style={styles.root}>
      {/* The sheets' options read the insets above the navigator, which brings no provider of its own up there. */}
      <SafeAreaProvider initialMetrics={initialWindowMetrics}>
        <KeyboardProvider>
          <ThemeProvider key={phone ? "phone" : "start"} storage={phone?.themes ?? startThemes}>
            {phone || coreFailure ? (
              <PhoneProvider value={phone}>
                <ConnectionProvider access={waitingAccess} hosts={hosts}>
                  <Navigation />
                </ConnectionProvider>
              </PhoneProvider>
            ) : (
              <StartScreen {...start} />
            )}
          </ThemeProvider>
        </KeyboardProvider>
      </SafeAreaProvider>
    </GestureHandlerRootView>
  );
}

function Navigation() {
  return (
    <NavigationContainer theme={navigationTheme(useTheme())}>
      <RootStack />
    </NavigationContainer>
  );
}

const styles = StyleSheet.create({ root: { flex: 1 } });
