import { NavigationBar } from "expo-navigation-bar";
import { setStatusBarStyle } from "expo-status-bar";
import { setBackgroundColorAsync } from "expo-system-ui";
import { createContext, type ReactNode, useContext, useEffect, useLayoutEffect, useMemo, useState } from "react";
import { Appearance, Platform, useColorScheme } from "react-native";

import { parseAnyThemeImport, type Scheme, type ThemeDocument } from "./engine";
import { DEFAULT_PALETTES, type Palette, themePalette, themeScheme } from "./palette";
import type { ThemeMode, ThemePreference, ThemeStorage } from "./storage";

export const THEME_IMPORT_ERROR = "Ferryx can't read that theme file, so your current theme stays.";

export type ThemeImport = { ok: true; name: string } | { ok: false; message: string };

export type Theme = Readonly<{
  /** What is on screen now. */
  scheme: Scheme;
  colors: Palette;
  /** What the user chose. */
  mode: ThemeMode;
  document: ThemeDocument | null;
  setMode(mode: ThemeMode): void;
  /** Applies the text of a theme file, or keeps the current theme and says so. */
  importTheme(source: string): ThemeImport;
  /** Goes back to the Ferryx colors. */
  clearTheme(): void;
}>;

const ThemeContext = createContext<Theme | null>(null);

export function useTheme(): Theme {
  const theme = useContext(ThemeContext);
  if (!theme) throw new Error("useTheme needs a ThemeProvider above it");
  return theme;
}

export function ThemeProvider({ storage, children }: { storage: ThemeStorage; children: ReactNode }) {
  const [preference, setPreference] = useState<ThemePreference>(
    () => storage.read() ?? { mode: "system", document: null },
  );
  const { mode, document } = preference;
  const system: Scheme = useColorScheme() === "light" ? "light" : "dark";
  const wanted = mode === "system" ? system : mode;
  const scheme = document ? themeScheme(document, wanted) : wanted;
  const colors = useMemo(() => (document ? themePalette(document, scheme) : DEFAULT_PALETTES[scheme]), [document, scheme]);

  // System menus, alerts, the keyboard and the status bar follow the app's appearance, not only ours.
  const followsSystem = mode === "system" && (!document || themeScheme(document, "light") !== themeScheme(document, "dark"));
  const override = followsSystem ? "unspecified" : scheme;
  useLayoutEffect(() => void Appearance.setColorScheme(override), [override]);
  // After the override above: changing Android's night mode puts both system bars back to the system's look.
  useEffect(() => {
    if (Platform.OS !== "android") return;
    // Both name what is drawn on the bar: light icons and buttons on a dark theme.
    const content = scheme === "dark" ? "light" : "dark";
    const show = (style: "light" | "dark") => {
      setStatusBarStyle(style);
      // The library's docs call this the bar's own color; on a phone it colors the buttons.
      NavigationBar.setStyle(style);
    };
    show(content);
    // A switch of the system is laid out at the same moment, and about every second time the window kept
    // the old look on a Galaxy. Said again once that is drawn, by way of the other look: what is said
    // twice in a row is dropped.
    let frame = requestAnimationFrame(() => {
      frame = requestAnimationFrame(() => {
        show(content === "light" ? "dark" : "light");
        show(content);
      });
    });
    return () => cancelAnimationFrame(frame);
  }, [scheme, override]);
  // Shows behind the app while it rotates and while the keyboard moves.
  useEffect(() => void setBackgroundColorAsync(colors.screen), [colors.screen]);

  const theme = useMemo<Theme>(() => {
    const change = (next: ThemePreference) => {
      storage.write(next);
      setPreference(next);
    };
    return {
      scheme,
      colors,
      mode,
      document,
      setMode: next => change({ mode: next, document }),
      importTheme: source => {
        const result = parseAnyThemeImport(source);
        if (!result.ok) return { ok: false, message: THEME_IMPORT_ERROR };
        change({ mode, document: result.doc });
        return { ok: true, name: result.doc.name };
      },
      clearTheme: () => change({ mode, document: null }),
    };
  }, [storage, scheme, colors, mode, document]);

  return <ThemeContext.Provider value={theme}>{children}</ThemeContext.Provider>;
}
