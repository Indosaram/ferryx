import type { ReactNode } from "react";
import { Modal, Platform, StyleSheet, View } from "react-native";
import { useSafeAreaInsets } from "react-native-safe-area-context";

import { strings } from "../../../strings";
import { IconButton, space, Text, useTheme } from "../../../ui";

export type OverlayProps = { title: string; onClose: () => void; actions?: ReactNode; /** The whole screen, also in landscape. */ full?: boolean; testID?: string; children: ReactNode };

/** Something of the chat that lies over it for a while and hands its result back to it. */
export function Overlay({ title, onClose, actions, full = false, testID, children }: OverlayProps) {
  const { colors } = useTheme();
  const insets = useSafeAreaInsets();
  // The iOS sheet starts below the status bar by itself.
  const top = full || Platform.OS === "android" ? insets.top : space.s;
  return (
    <Modal visible animationType={full ? "fade" : "slide"} presentationStyle={full ? "fullScreen" : "pageSheet"} statusBarTranslucent navigationBarTranslucent supportedOrientations={["portrait", "landscape"]} onRequestClose={onClose}>
      <View
        testID={testID}
        accessibilityViewIsModal
        onAccessibilityEscape={onClose}
        onKeyDown={({ nativeEvent }) => nativeEvent.key === "Escape" && onClose()}
        style={[styles.fill, { backgroundColor: colors.screen, paddingTop: top, paddingLeft: insets.left, paddingRight: insets.right }]}
      >
        <View style={styles.head}>
          <Text variant="headline" accessibilityRole="header" numberOfLines={1} style={styles.title}>{title}</Text>
          {actions}
          <IconButton testID="overlay-close" icon="close" label={strings.chat.close} onPress={onClose} />
        </View>
        {children}
      </View>
    </Modal>
  );
}

const styles = StyleSheet.create({
  fill: { flex: 1 },
  head: { flexDirection: "row", alignItems: "center", paddingLeft: space.l, paddingRight: space.xs },
  title: { flex: 1 },
});
