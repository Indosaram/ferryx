import { type ReactNode, useState } from "react";
import { Platform, ScrollView, StyleSheet, useWindowDimensions, View } from "react-native";
import { useSafeAreaInsets } from "react-native-safe-area-context";

import { IconButton } from "./Button";
import { Text } from "./Text";
import { useTheme } from "./theme/ThemeProvider";
import { space } from "./tokens";

export type SheetProps = {
  title: string;
  onClose: () => void;
  /** The body is a scrolling view of its own: use with `sheetOptions({ detents })` and a Screen or a List inside. */
  scrolls?: boolean;
  children: ReactNode;
};

/**
 * The content of a screen shown with `sheetOptions`: a title, a way out and a body. A sheet that is
 * as tall as its content scrolls once that is taller than the screen, as with large text.
 */
export function Sheet({ title, onClose, scrolls = false, children }: SheetProps) {
  const { colors } = useTheme();
  const insets = useSafeAreaInsets();
  const { height } = useWindowDimensions();
  const ios = Platform.OS === "ios";
  const [room, setRoom] = useState(0);
  const [needed, setNeeded] = useState(0);
  const tall = room > 0 && needed > room + 1;
  // One native view: the iOS sheet fits a scrolling body below it only when the two are its direct children.
  const head = (
    <View collapsable={false}>
      {/* iOS draws its own. */}
      {Platform.OS === "android" ? <View style={[styles.grabber, { backgroundColor: colors.inputBorder }]} /> : null}
      <View style={styles.header}>
        <Text variant="title" accessibilityRole="header" style={styles.title}>
          {title}
        </Text>
        <IconButton icon="close" label="Close" color="textSecondary" onPress={onClose} />
      </View>
    </View>
  );
  if (scrolls) {
    return (
      <>
        {head}
        {children}
      </>
    );
  }
  return (
    // Kept as a view: the iPhone sheet stretches a scrolling body it finds right below it to the screen's edge.
    <View
      collapsable={false}
      style={{ maxHeight: height - insets.top - (ios ? 0 : space.l), paddingBottom: ios && tall ? 0 : bottomPadding(insets.bottom) }}
    >
      {head}
      <ScrollView
        testID="sheet-body"
        style={styles.body}
        // As tall as the screen, an iPhone sheet reaches below the home indicator.
        contentContainerStyle={ios && tall ? { paddingBottom: insets.bottom + space.l } : undefined}
        alwaysBounceVertical={false}
        keyboardShouldPersistTaps="handled"
        // A shorter sheet is lifted above the keyboard as a whole.
        automaticallyAdjustKeyboardInsets={tall}
        onLayout={({ nativeEvent }) => setRoom(nativeEvent.layout.height)}
        onContentSizeChange={(_width, tall) => setNeeded(tall)}
      >
        {children}
      </ScrollView>
    </View>
  );
}

/** The iPhone sheet already ends above the home indicator: padding for it again leaves an empty band. */
function bottomPadding(inset: number): number {
  if (Platform.OS !== "ios") return inset + space.l;
  return Platform.isPad || inset === 0 ? space.l : 0;
}

const styles = StyleSheet.create({
  grabber: { alignSelf: "center", width: 32, height: 4, marginTop: space.m, borderRadius: 2 },
  header: {
    flexDirection: "row",
    alignItems: "center",
    gap: space.s,
    paddingLeft: space.l,
    paddingRight: space.s,
    paddingTop: Platform.OS === "ios" ? space.l : space.xs,
    paddingBottom: space.s,
  },
  title: { flex: 1 },
  body: { flexGrow: 0, flexShrink: 1 },
});
