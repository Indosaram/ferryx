import type { ReactNode } from "react";
import { Platform, StyleSheet, View } from "react-native";
import { KeyboardAwareScrollView } from "react-native-keyboard-controller";
import { useSafeAreaInsets } from "react-native-safe-area-context";

import { CONTENT_WIDTH, space } from "./tokens";

/** The scrolling body of a screen or a tall sheet. The focused field stays above the keyboard. */
export function Screen({ children, testID }: { children: ReactNode; testID?: string }) {
  const insets = useSafeAreaInsets();
  return (
    <KeyboardAwareScrollView
      testID={testID}
      contentInsetAdjustmentBehavior="automatic"
      keyboardDismissMode={Platform.OS === "ios" ? "interactive" : "on-drag"}
      keyboardShouldPersistTaps="handled"
      bottomOffset={space.xl}
      // As in List: Android ends above its navigation bar.
      style={Platform.OS === "android" && { marginBottom: insets.bottom }}
      contentContainerStyle={{ paddingTop: space.l, paddingBottom: space.xl }}
    >
      <View style={styles.content}>{children}</View>
    </KeyboardAwareScrollView>
  );
}

const styles = StyleSheet.create({ content: { width: "100%", maxWidth: CONTENT_WIDTH, alignSelf: "center" } });
