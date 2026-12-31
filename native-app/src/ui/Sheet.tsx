import type { ReactNode } from "react";
import { Platform, StyleSheet, View } from "react-native";
import { useSafeAreaInsets } from "react-native-safe-area-context";

import { IconButton } from "./Button";
import { Text } from "./Text";
import { useTheme } from "./theme/ThemeProvider";
import { space } from "./tokens";

export type SheetProps = {
  title: string;
  onClose: () => void;
  /** The body scrolls: use with `sheetOptions({ detents })` and a Screen or a List inside. */
  scrolls?: boolean;
  children: ReactNode;
};

/** The content of a screen shown with `sheetOptions`: a title, a way out and a body. */
export function Sheet({ title, onClose, scrolls = false, children }: SheetProps) {
  const { colors } = useTheme();
  const insets = useSafeAreaInsets();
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
    <View style={{ paddingBottom: bottomPadding(insets.bottom) }}>
      {head}
      {children}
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
});
