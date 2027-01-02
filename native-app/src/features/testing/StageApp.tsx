import { createNavigationContainerRef, NavigationContainer, type ParamListBase, StackActions } from "@react-navigation/native";
import { useEffect } from "react";
import { StyleSheet } from "react-native";
import { GestureHandlerRootView } from "react-native-gesture-handler";
import { KeyboardProvider } from "react-native-keyboard-controller";
import { initialWindowMetrics, SafeAreaProvider } from "react-native-safe-area-context";

import { ConnectionProvider } from "../../connection/ConnectionProvider";
import type { PairedComputer, PhoneAccess, Target } from "../../connection/types";
import { RootStack } from "../../navigation/RootStack";
import { createMemoryThemeStorage, navigationTheme, type ThemeMode, ThemeProvider, useTheme } from "../../ui";
import { useComputer } from "../preview/computer";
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
      <RootStack notices={[]} />
    </NavigationContainer>
  );
}

function Orders({ target }: { target: Target }) {
  const { live } = useComputer(target);
  const { setMode } = useTheme();
  useEffect(() => {
    if (!live) return;
    const abort = new AbortController();
    const follow = async () => {
      // Not over the connection: a request that waits there holds up every other one.
      while (!abort.signal.aborted) {
        const order = (await (await fetch("http://127.0.0.1:18990/stage/next", { signal: abort.signal })).json()) as Order | null;
        if (!order) continue;
        if (order.mode) setMode(order.mode);
        if (!order.push) navigation.resetRoot({ index: 0, routes: [{ name: "Home" }] });
        navigation.dispatch(StackActions.push(order.screen, { computer: target, ...order.params }));
      }
    };
    follow().catch((error: unknown) => !abort.signal.aborted && console.warn("the stage has no orders", error));
    return () => abort.abort();
  }, [live, target, setMode]);
  return null;
}

const styles = StyleSheet.create({ root: { flex: 1 } });
