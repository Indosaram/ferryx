import { useEffect, useMemo, useState } from "react";

import {
  resolveActiveThemeChoice,
  subscribeSystemColorScheme,
  subscribeThemeDraftPreview,
  useAppearanceSettings,
  usePublishedEnvironmentThemes,
  type AppearanceSettingsState,
} from "../../../lib/appearanceSettings";
import { contrastTextColor } from "../../../lib/appearanceContrast";
import { parseThemeColor } from "../../../lib/themeDocument";
import { parseColorToRgb, resolveDocumentRoles, rgbToHex } from "../../../lib/themePalettes";
import type { MahoScheme, MahoThemeBase } from "./mahoSpacePalette";

/** Built-in Ferryx sidebar bases (`index.css` Charcoal, `settings-runtime.css` Dark/Light). */
const BUILTIN_THEME_BASES: Readonly<Record<"charcoal" | "dark" | "light", MahoThemeBase>> = {
  charcoal: {
    surface: "#23262d",
    foreground: "#fafafa",
    mutedForeground: "#a1a1a1",
    accent: "#60a5fa",
  },
  dark: {
    surface: "#0a0a0a",
    foreground: "#fafafa",
    mutedForeground: "#a1a1a1",
    accent: "#60a5fa",
  },
  light: {
    surface: "#f6f7f9",
    foreground: "#171717",
    mutedForeground: "#666b74",
    accent: "#2563eb",
  },
};

function solidHex(value: string, backdrop: string): string {
  const parsed = parseThemeColor(value);
  if (!parsed) return value;
  const alpha = parsed[3];
  if (alpha >= 0.999) return rgbToHex({ r: parsed[0], g: parsed[1], b: parsed[2] });
  const bg = parseThemeColor(backdrop) ?? [10, 10, 10, 1];
  return rgbToHex({
    r: parsed[0] * alpha + bg[0] * (1 - alpha),
    g: parsed[1] * alpha + bg[1] * (1 - alpha),
    b: parsed[2] * alpha + bg[2] * (1 - alpha),
  });
}

function withContrast(base: MahoThemeBase, contrast: number | undefined): MahoThemeBase {
  const surface = parseColorToRgb(base.surface);
  if (contrast === undefined || !surface) return base;
  const adjust = (value: string | undefined) => {
    const text = value ? parseColorToRgb(value) : null;
    return text ? rgbToHex(contrastTextColor(text, surface, contrast)) : value;
  };
  return {
    ...base,
    foreground: adjust(base.foreground),
    mutedForeground: adjust(base.mutedForeground),
  };
}

/**
 * Resolve the active Ferryx / t3code theme into the opaque base palette that Maho
 * Browser Space tinting layers onto.
 *
 * When a t3code ThemeFile v1 (curated, imported, environment, or live draft preview)
 * supports `scheme`, its sidebar/text/accent roles anchor the browser chrome; otherwise
 * Ferryx's built-in scheme base (`charcoal`, `dark`, or `light`) anchors it. The contrast
 * setting applies to its text as it does to the app's own tokens.
 */
export function resolveMahoThemeBase(
  settings: AppearanceSettingsState,
  scheme: MahoScheme,
): MahoThemeBase {
  const choice = resolveActiveThemeChoice(settings);
  if (choice.doc) {
    const supportsScheme =
      choice.doc.appearance === scheme || Boolean(choice.doc.variants?.[scheme]);
    if (supportsScheme) {
      const roles = resolveDocumentRoles(choice.doc, scheme);
      const canvasHex = solidHex(roles.canvas, scheme === "light" ? "#ffffff" : "#0a0a0a");
      const surface = solidHex(roles.sidebar, canvasHex);
      return withContrast({
        surface,
        foreground: solidHex(roles.sidebarForeground, surface),
        mutedForeground: solidHex(roles.sidebarMutedForeground, surface),
        accent: solidHex(roles.accent, surface),
      }, settings.appearanceContrast);
    }
  }
  const builtin = scheme === "light" ? "light" : choice.effectiveTheme === "dark" ? "dark" : "charcoal";
  return withContrast(BUILTIN_THEME_BASES[builtin], settings.appearanceContrast);
}

/** Reactive hook returning the active t3code / Ferryx theme base for Maho surfaces. */
export function useMahoThemeBase(scheme: MahoScheme): MahoThemeBase {
  const { settings } = useAppearanceSettings();
  usePublishedEnvironmentThemes();
  const [, setRevision] = useState(0);

  useEffect(() => {
    const bump = () => setRevision((value) => value + 1);
    const unsubPreview = subscribeThemeDraftPreview(bump);
    const unsubSystem = subscribeSystemColorScheme(bump);
    return () => {
      unsubPreview();
      unsubSystem();
    };
  }, []);

  const resolved = resolveMahoThemeBase(settings, scheme);
  return useMemo(
    () => ({
      surface: resolved.surface,
      foreground: resolved.foreground,
      mutedForeground: resolved.mutedForeground,
      accent: resolved.accent,
    }),
    [resolved.surface, resolved.foreground, resolved.mutedForeground, resolved.accent],
  );
}
