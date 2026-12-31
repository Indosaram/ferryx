import type { ThemeDocument } from "./engine";

export type ThemeMode = "system" | "light" | "dark";
export type ThemePreference = Readonly<{ mode: ThemeMode; document: ThemeDocument | null }>;

/** Where the theme choice is kept. Reading is synchronous so the first frame has the right colors. */
export interface ThemeStorage {
  read(): ThemePreference | null;
  write(preference: ThemePreference): void;
}

/** Forgets the theme when the app closes; the versioned store of ferryx-migration replaces it. */
export function createMemoryThemeStorage(): ThemeStorage {
  let stored: ThemePreference | null = null;
  return {
    read: () => stored,
    write: preference => {
      stored = preference;
    },
  };
}
