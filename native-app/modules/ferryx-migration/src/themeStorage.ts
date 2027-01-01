import { parseAnyThemeImport, type ThemeDocument } from "../../../src/ui/theme/engine";
import type { ThemeMode, ThemePreference, ThemeStorage } from "../../../src/ui/theme/storage";
import type { UpgradeStorage } from "./storage";
import { storeErrorName } from "./store";

const APPEARANCE_KEY = "ferryx.settings.appearance";

/** What `ui/src/lib/appearanceSettings.ts` stores; fields this app does not use are kept. */
type Appearance = Record<string, unknown> & {
  theme?: unknown;
  customThemes?: unknown;
  activeCustomThemeId?: unknown;
};

function appearance(storage: UpgradeStorage): Appearance | null {
  try {
    const stored: unknown = JSON.parse(storage.get(APPEARANCE_KEY) ?? "null");
    return stored && typeof stored === "object" && !Array.isArray(stored) ? (stored as Appearance) : null;
  } catch {
    return null;
  }
}

function customThemes(stored: Appearance | null): ThemeDocument[] {
  return Array.isArray(stored?.customThemes) ? (stored.customThemes as ThemeDocument[]) : [];
}

/** The theme as this app shows it: checked, with every color filled in. */
function shown(theme: ThemeDocument | undefined): ThemeDocument | null {
  const parsed = theme ? parseAnyThemeImport(JSON.stringify(theme)) : null;
  return parsed?.ok ? parsed.doc : null;
}

/** "charcoal" is what the previous app calls its dark colors. */
function modeOf(theme: unknown): ThemeMode {
  return theme === "light" || theme === "system" ? theme : "dark";
}

/** Keeps the theme where the previous app keeps it, so both show the same one. */
export function createStoredThemeStorage(storage: UpgradeStorage): ThemeStorage {
  return {
    read(): ThemePreference | null {
      const stored = appearance(storage);
      if (!stored) return null;
      const active = customThemes(stored).find((theme) => theme?.id === stored.activeCustomThemeId);
      return { mode: modeOf(stored.theme), document: shown(active) };
    },
    write({ mode, document }): void {
      const stored = appearance(storage) ?? {};
      const next: Appearance = { ...stored, customThemes: customThemes(stored) };
      if (mode !== modeOf(stored.theme) || stored.theme === undefined) next.theme = mode;
      if ((document?.id ?? null) !== (stored.activeCustomThemeId ?? null)) {
        next.activeCustomThemeId = document?.id ?? null;
        // A pair of a light and a dark theme, which would win over the one just chosen.
        delete next.themeHalves;
      }
      const known = customThemes(stored).find((theme) => theme?.id === document?.id);
      // An unchanged theme stays as the previous app wrote it.
      if (document && JSON.stringify(shown(known)) !== JSON.stringify(document)) {
        next.customThemes = [...customThemes(stored).filter((theme) => theme?.id !== document.id), document];
      }
      storage.set({ [APPEARANCE_KEY]: JSON.stringify(next) }).catch((error: unknown) => {
        console.warn("The theme could not be saved", storeErrorName(error));
      });
    },
  };
}
