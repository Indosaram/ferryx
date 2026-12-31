import { NavigationContainer } from "@react-navigation/native";
import { StyleSheet } from "react-native";
import { GestureHandlerRootView } from "react-native-gesture-handler";
import { KeyboardProvider } from "react-native-keyboard-controller";

import { RootStack } from "./navigation/RootStack";
import { createMemoryThemeStorage, navigationTheme, ThemeProvider, useTheme } from "./ui";

const themeStorage = createMemoryThemeStorage();

export function App() {
  return (
    <GestureHandlerRootView style={styles.root}>
      <KeyboardProvider>
        <ThemeProvider storage={themeStorage}>
          <Navigation />
        </ThemeProvider>
      </KeyboardProvider>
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
