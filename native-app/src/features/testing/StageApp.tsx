import { createNavigationContainerRef, NavigationContainer, type ParamListBase } from "@react-navigation/native";
import { useEffect } from "react";
import { StyleSheet } from "react-native";
import { GestureHandlerRootView } from "react-native-gesture-handler";
import { KeyboardProvider } from "react-native-keyboard-controller";
import { initialWindowMetrics, SafeAreaProvider } from "react-native-safe-area-context";

import { ConnectionProvider } from "../../connection/ConnectionProvider";
import type { PairedComputer, PhoneAccess, Target } from "../../connection/types";
import { RootStack } from "../../navigation/RootStack";
import { createMemoryThemeStorage, navigationTheme, type ThemeMode, ThemeProvider, useTheme } from "../../ui";
import { textOf, useComputer } from "../preview/computer";
import { memoryHosts } from "./memoryHosts";

// The app for checks on a simulator, in builds made with EXPO_PUBLIC_FERRYX_STAGE: one computer, given at build
// time, whose stand-in gateway (gateway.mjs) names the screens to open.

type Order = { screen: string; params?: object; mode?: ThemeMode; /** Stays on the screens below it. */ push?: boolean };

const access: PhoneAccess = { session: () => null, attachIdentity: () => "ready", sessionEnded() {}, subscribe: () => () => {} };
const hosts = memoryHosts();
const storage = createMemoryThemeStorage();
const navigation = createNavigationContainerRef<ParamListBase>();

export function stageApp(computer: PairedComputer) {
  const target: Target = { kind: "paired", computer, name: "Studio" };
  return function StageApp() {
    return (
      <GestureHandlerRootView style={styles.root}>
        <SafeAreaProvider initialMetrics={initialWindowMetrics}>
          <KeyboardProvider>
            <ThemeProvider storage={storage}>
              <ConnectionProvider access={access} hosts={hosts}>
                <Screens />
                <Orders target={target} />
              </ConnectionProvider>
            </ThemeProvider>
          </KeyboardProvider>
        </SafeAreaProvider>
      </GestureHandlerRootView>
    );
  };
}

function Screens() {
  return (
    <NavigationContainer ref={navigation} theme={navigationTheme(useTheme())}>
      <RootStack />
    </NavigationContainer>
  );
}

function Orders({ target }: { target: Target }) {
  const { send, live } = useComputer(target);
  const { setMode } = useTheme();
  useEffect(() => {
    if (!live) return;
    const abort = new AbortController();
    const follow = async () => {
      while (!abort.signal.aborted) {
        const order = JSON.parse(textOf((await send("/stage/next", { signal: abort.signal })).body)) as Order | null;
        if (!order) continue;
        if (order.mode) setMode(order.mode);
        const route = { name: order.screen, params: { computer: target, ...order.params } };
        const below = order.push ? (navigation.getRootState()?.routes ?? []) : [{ name: "Home" }];
        navigation.reset({ index: below.length, routes: [...below, route] });
      }
    };
    follow().catch((error: unknown) => !abort.signal.aborted && console.warn("the stage has no orders", error));
    return () => abort.abort();
  }, [live, send, target, setMode]);
  return null;
}

const styles = StyleSheet.create({ root: { flex: 1 } });
