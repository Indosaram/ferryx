import { DarkTheme, DefaultTheme, type Theme as NavigationTheme } from "@react-navigation/native";
import type { NativeStackHeaderItem, NativeStackNavigationOptions } from "@react-navigation/native-stack";
import { useCallback } from "react";
import { Platform, StyleSheet, View } from "react-native";
import { useReducedMotion } from "react-native-reanimated";
import { useSafeAreaInsets } from "react-native-safe-area-context";

import { IconButton } from "./Button";
import { type IconName, icons } from "./icons";
import type { MenuAction } from "./menuTypes";
import { MenuButton } from "./MenuButton";
import { type Theme, useTheme } from "./theme/ThemeProvider";

/** For NavigationContainer. */
export function navigationTheme({ scheme, colors }: Theme): NavigationTheme {
  const base = scheme === "dark" ? DarkTheme : DefaultTheme;
  return {
    ...base,
    colors: {
      primary: colors.link,
      background: colors.screen,
      card: colors.screen,
      text: colors.text,
      border: colors.border,
      notification: colors.danger,
    },
  };
}

/** iOS takes the status bar from the screen on top; ThemeProvider sets Android's. */
function statusBar(scheme: Theme["scheme"]): NativeStackNavigationOptions {
  return Platform.OS === "ios" ? { statusBarStyle: scheme === "dark" ? "light" : "dark" } : {};
}

/**
 * Screen options of every native stack. Headers, transitions, the iOS back swipe and Android's back
 * gesture stay the platform's own. With reduced motion nothing slides: iOS fades, and Android, whose
 * fade looks like its default transition, cuts.
 */
export function useStackOptions(): NativeStackNavigationOptions {
  const { colors, scheme } = useTheme();
  const reduced = useReducedMotion();
  return {
    ...statusBar(scheme),
    animation: reduced ? (Platform.OS === "android" ? "none" : "fade") : "default",
    contentStyle: { backgroundColor: colors.screen },
    headerBackButtonDisplayMode: "minimal",
    headerShadowVisible: false,
    headerTintColor: colors.text,
  };
}

/** A top-level screen: its title starts large on iOS and shrinks into the bar while scrolling. */
export const largeTitle: NativeStackNavigationOptions = { headerLargeTitleEnabled: true, headerLargeTitleShadowVisible: false };

/**
 * A screen shown as the system sheet, dragged and dismissed by the platform. Without detents it is
 * as tall as its content. Put a `Sheet` inside.
 */
export function useSheetOptions(): (options?: { detents?: number[] }) => NativeStackNavigationOptions {
  const { colors, scheme } = useTheme();
  const reduced = useReducedMotion();
  const { bottom } = useSafeAreaInsets();
  return ({ detents } = {}) => ({
    // At a part height Android's sheet runs on behind the navigation bar: a strip pinned to the
    // visible bottom keeps rows from showing through the buttons.
    unstable_sheetFooter:
      detents && Platform.OS === "android" ? () => <View style={{ height: bottom, backgroundColor: colors.surface }} /> : undefined,
    ...statusBar(scheme),
    presentation: "formSheet",
    animation: reduced && Platform.OS === "android" ? "none" : "default",
    headerShown: false,
    sheetAllowedDetents: detents ?? "fitToContents",
    sheetGrabberVisible: true,
    sheetCornerRadius: Platform.OS === "android" ? 28 : undefined,
    contentStyle: { backgroundColor: colors.surface },
  });
}

/** The system's search field in the header. `onSearch` hears every change, and "" once the search is closed. */
export function useSearchField(): (placeholder: string, onSearch: (query: string) => void) => NativeStackNavigationOptions {
  const { colors } = useTheme();
  return useCallback((placeholder, onSearch) => ({
    headerSearchBarOptions: {
      placeholder,
      autoCapitalize: "none",
      obscureBackground: false,
      hideWhenScrolling: false,
      tintColor: colors.link,
      textColor: colors.text,
      hintTextColor: colors.textSecondary,
      headerIconColor: colors.text,
      onChangeText: ({ nativeEvent }) => onSearch(nativeEvent.text),
      onCancelButtonPress: () => onSearch(""),
      onClose: () => onSearch(""),
    },
  }), [colors]);
}

export type HeaderAction = { icon: IconName; label: string } & ({ onPress: () => void } | { menu: readonly MenuAction[] });

/** Buttons and menus at the trailing end of a header, in reading order. */
export function headerActions(actions: readonly HeaderAction[]): NativeStackNavigationOptions {
  if (Platform.OS === "ios") return { unstable_headerRightItems: () => actions.map(barItem) };
  return {
    headerRight: () => (
      <View style={styles.actions}>
        {actions.map(action =>
          "menu" in action ? (
            <MenuButton key={action.label} icon={action.icon} label={action.label} actions={action.menu} />
          ) : (
            <IconButton key={action.label} icon={action.icon} label={action.label} onPress={action.onPress} />
          ),
        )}
      </View>
    ),
  };
}

/** One button at the leading end of the header of a first screen, which has no way back. */
export function headerStart(action: Extract<HeaderAction, { onPress: () => void }>): NativeStackNavigationOptions {
  if (Platform.OS === "ios") return { unstable_headerLeftItems: () => [barItem(action)] };
  return { headerLeft: () => <IconButton icon={action.icon} label={action.label} onPress={action.onPress} /> };
}

const symbol = (name: IconName) => ({ type: "sfSymbol", name: icons[name].ios }) as const;

function barItem(action: HeaderAction): NativeStackHeaderItem {
  const shared = { label: action.label, accessibilityLabel: action.label, icon: symbol(action.icon) };
  if (!("menu" in action)) return { ...shared, type: "button", onPress: action.onPress };
  return {
    ...shared,
    type: "menu",
    menu: {
      items: action.menu.map(item => ({
        type: "action",
        label: item.label,
        icon: item.icon && symbol(item.icon),
        state: item.selected === undefined ? undefined : item.selected ? "on" : "off",
        disabled: item.disabled,
        destructive: item.destructive,
        onPress: item.onSelect,
      })),
    },
  };
}

const styles = StyleSheet.create({ actions: { flexDirection: "row", alignItems: "center" } });
