import { NavigationContainer } from "@react-navigation/native";
import { StyleSheet } from "react-native";
import { GestureHandlerRootView } from "react-native-gesture-handler";
import { KeyboardProvider } from "react-native-keyboard-controller";
import { initialWindowMetrics, SafeAreaProvider } from "react-native-safe-area-context";

import { ConnectionProvider } from "./connection/ConnectionProvider";
import { memoryHosts, waitingAccess } from "./connection/waiting";
import { RootStack } from "./navigation/RootStack";
import { createMemoryThemeStorage, navigationTheme, ThemeProvider, useTheme } from "./ui";

const themeStorage = createMemoryThemeStorage();
const hosts = memoryHosts();

export function App() {
  return (
    <GestureHandlerRootView style={styles.root}>
      {/* The sheets' options read the insets above the navigator, which brings no provider of its own up there. */}
      <SafeAreaProvider initialMetrics={initialWindowMetrics}>
        <KeyboardProvider>
          <ThemeProvider storage={themeStorage}>
            <ConnectionProvider access={waitingAccess} hosts={hosts}>
              <Navigation />
            </ConnectionProvider>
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
