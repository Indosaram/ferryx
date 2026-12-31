import { useState } from "react";
import { Pressable, StyleSheet, Text, View } from "react-native";
import { GestureHandlerRootView } from "react-native-gesture-handler";
import { KeyboardProvider } from "react-native-keyboard-controller";
import { SafeAreaProvider, SafeAreaView } from "react-native-safe-area-context";

import { GlyphScreen } from "./GlyphScreen";
import { InputScreen } from "./InputScreen";
import { launchArgument } from "./launch";
import { StreamScreen } from "./StreamScreen";
import { TranscriptScreen } from "./TranscriptScreen";

const SCREENS = { Input: InputScreen, Stream: StreamScreen, Glyphs: GlyphScreen, Transcript: TranscriptScreen };

export function SpikeApp() {
  const [name, setName] = useState<keyof typeof SCREENS>((launchArgument("SpikeScreen") as keyof typeof SCREENS | undefined) ?? "Input");
  const Screen = SCREENS[name];
  return (
    <GestureHandlerRootView style={styles.fill}>
      <KeyboardProvider>
        <SafeAreaProvider>
          <SafeAreaView style={styles.fill}>
            <View style={styles.tabs}>
              {(Object.keys(SCREENS) as (keyof typeof SCREENS)[]).map(screen => (
                <Pressable accessibilityRole="tab" key={screen} onPress={() => setName(screen)} style={styles.tab}>
                  <Text style={screen === name ? styles.active : styles.label}>{screen}</Text>
                </Pressable>
              ))}
            </View>
            <Screen />
          </SafeAreaView>
        </SafeAreaProvider>
      </KeyboardProvider>
    </GestureHandlerRootView>
  );
}

const styles = StyleSheet.create({
  fill: { backgroundColor: "#101010", flex: 1 },
  tabs: { flexDirection: "row" },
  tab: { alignItems: "center", flex: 1, paddingVertical: 12 },
  label: { color: "#999" },
  active: { color: "#f5a623", fontWeight: "700" },
});
