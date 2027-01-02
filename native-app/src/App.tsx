import { NavigationContainer } from "@react-navigation/native";
import type { ReactNode } from "react";
import { StyleSheet } from "react-native";
import { GestureHandlerRootView } from "react-native-gesture-handler";
import { KeyboardProvider } from "react-native-keyboard-controller";
import { initialWindowMetrics, SafeAreaProvider } from "react-native-safe-area-context";

import { ConnectionProvider } from "./connection/ConnectionProvider";
import { coreFailure } from "./coreStart";
import { AccountProvider, phoneClock } from "./features/account/AccountProvider";
import { AlertsProvider } from "./features/alerts/AlertsProvider";
import { enablePush } from "./features/alerts/enablePush";
import { MachinesProvider } from "./features/machines/MachinesProvider";
import { WorktreesProvider } from "./features/worktrees/WorktreesProvider";
import { PhoneMailProvider } from "./features/mail/data";
import { CoreFailureStack, RootStack } from "./navigation/RootStack";
import { StartScreen } from "./start/StartScreen";
import { usePhoneKey } from "./start/usePhoneKey";
import { PhoneProvider, usePhoneStart } from "./start/usePhoneStart";
import { createMemoryThemeStorage, navigationTheme, ThemeProvider, useTheme } from "./ui";
import { VaultProvider } from "./vault/VaultProvider";

/** Until the phone's own theme can be read. */
const startThemes = createMemoryThemeStorage();

export function App() {
  const start = usePhoneStart();
  const phone = start.started?.state === "ready" ? start.started.phone : null;
  usePhoneKey(phone);
  return (
    <GestureHandlerRootView style={styles.root}>
      {/* The sheets' options read the insets above the navigator, which brings no provider of its own up there. */}
      <SafeAreaProvider initialMetrics={initialWindowMetrics}>
        <KeyboardProvider>
          <ThemeProvider key={phone ? "phone" : "start"} storage={phone?.themes ?? startThemes}>
            {phone ? (
              <PhoneProvider value={phone}>
                <ConnectionProvider access={phone.data} hosts={phone.data}>
                  <AlertsProvider data={phone.data} clock={phoneClock}>
                    <AccountProvider data={phone.data}>
                      <MachinesProvider>
                        <PhoneMailProvider enablePush={enablePush}>
                          <WorktreesProvider>
                            <Navigation>
                              <VaultProvider>
                                <RootStack notices={phone.notices} />
                              </VaultProvider>
                            </Navigation>
                          </WorktreesProvider>
                        </PhoneMailProvider>
                      </MachinesProvider>
                    </AccountProvider>
                  </AlertsProvider>
                </ConnectionProvider>
              </PhoneProvider>
            ) : coreFailure ? (
              <Navigation>
                <CoreFailureStack />
              </Navigation>
            ) : (
              <StartScreen {...start} />
            )}
          </ThemeProvider>
        </KeyboardProvider>
      </SafeAreaProvider>
    </GestureHandlerRootView>
  );
}

function Navigation({ children }: { children: ReactNode }) {
  return <NavigationContainer theme={navigationTheme(useTheme())}>{children}</NavigationContainer>;
}

const styles = StyleSheet.create({ root: { flex: 1 } });
