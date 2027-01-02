import { DEFAULT_TERMINAL_FONT_STACK } from "./tauri";
import type { RemotePreferenceTarget } from "./remoteClient";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";

import {
  getMigratedItem,
  TERMINAL_PERSIST_SCROLLBACK_STORAGE_KEY,
  TERMINAL_SETTINGS_STORAGE_KEY,
} from "./storageKeys";
import {
  applyTerminalOverrides,
  getTerminalPreferences,
  type TerminalPreferences,
  type TerminalThemeColors,
} from "./tauri";

export type TerminalRightClickAction = "context-menu" | "paste" | "copy-or-paste";

export type TerminalSettings = {
  fontFamily: string | null;
  macosOptionAsAlt: boolean | null;
  fontSize: number | null;
  scrollback: number;
  /** Local override for idle scrollback compression; `null` follows Ghostty (default on). */
  scrollbackCompression: boolean | null;
  /** Local override for persisting redacted scrollback tails across restarts; `null` follows daemon default (on). */
  persistScrollbackAcrossReboots: boolean | null;
  shell: string | null;
  rightClickAction: TerminalRightClickAction;
};

export type TerminalSettingSource = "local" | "ghostty" | "fallback";

export type EffectiveTerminalSettings = {
  fontFamily: string;
  macosOptionAsAlt: boolean;
  fontSize: number;
  scrollback: number;
  scrollbackCompression: boolean;
  persistScrollbackAcrossReboots: boolean;
  cursorStyle: "bar" | "block" | "underline";
  theme: TerminalThemeColors;
  fontFamilySource: TerminalSettingSource;
  macosOptionAsAltSource: TerminalSettingSource;
  fontSizeSource: TerminalSettingSource;
};

export type ResolvedTerminalSettings = EffectiveTerminalSettings;

export { TERMINAL_PERSIST_SCROLLBACK_STORAGE_KEY, TERMINAL_SETTINGS_STORAGE_KEY };
export const TERMINAL_BACKGROUND_STORAGE_KEY = "ferryx.terminal.background";
export const DEFAULT_TERMINAL_SETTINGS: TerminalSettings = {
  fontFamily: null,
  macosOptionAsAlt: null,
  fontSize: null,
  scrollback: 50_000,
  scrollbackCompression: null,
  persistScrollbackAcrossReboots: null,
  shell: null,
  rightClickAction: "context-menu",
};

const TERMINAL_SETTINGS_EVENT = "orca:terminal-settings";
/**
 * Schema marker written into the stored terminal settings blob. Blobs without it
 * predate the 50,000-line default: the old normalizer always persisted
 * `scrollback`, so a stored 10,000 there is the old implicit default, not a choice.
 */
const TERMINAL_SETTINGS_VERSION = 2;
const LEGACY_DEFAULT_SCROLLBACK = 10_000;
const FONT_SIZE_MIN = 10;
const FONT_SIZE_MAX = 36;
const SCROLLBACK_MIN = 1_000;
const SCROLLBACK_MAX = 100_000;

export const DEFAULT_TERMINAL_THEME: TerminalThemeColors = {
  background: "#282c34",
  foreground: "#ffffff",
  cursor: "#ffffff",
  cursorAccent: "#282c34",
  selectionBackground: "#52525299",
  black: "#1d1f21",
  red: "#cc6666",
  green: "#b5bd68",
  yellow: "#f0c674",
  blue: "#81a2be",
  magenta: "#b294bb",
  cyan: "#8abeb7",
  white: "#c5c8c6",
  brightBlack: "#666666",
  brightRed: "#d54e53",
  brightGreen: "#b9ca4a",
  brightYellow: "#e7c547",
  brightBlue: "#7aa6da",
  brightMagenta: "#c397d8",
  brightCyan: "#70c0b1",
  brightWhite: "#eaeaea",
  extendedAnsi: [],
};

export const FALLBACK_PREFERENCES: TerminalPreferences = {
  fontFamily: DEFAULT_TERMINAL_FONT_STACK,
  fontSize: 13,
  macosOptionAsAlt: false,
  cursorStyle: "block",
  theme: DEFAULT_TERMINAL_THEME,
  source: "defaults",
  status: "absent",
  sourcePath: null,
  defaultShell: null,
  scrollback: 50_000,
  scrollbackCompression: true,
  persistScrollbackAcrossReboots: true,
};

function parseStoredBooleanKey(raw: string | null): boolean | null {
  if (raw === "true") return true;
  if (raw === "false") return false;
  return null;
}

export function loadTerminalSettings(storage: Pick<Storage, "getItem" | "setItem"> | null = browserStorage()): TerminalSettings {
  if (!storage) return DEFAULT_TERMINAL_SETTINGS;
  const dedicatedPersist = parseStoredBooleanKey(
    (() => {
      try {
        return storage.getItem(TERMINAL_PERSIST_SCROLLBACK_STORAGE_KEY);
      } catch {
        return null;
      }
    })(),
  );
  try {
    const raw = getMigratedItem(TERMINAL_SETTINGS_STORAGE_KEY, storage);
    if (!raw) {
      return dedicatedPersist === null
        ? DEFAULT_TERMINAL_SETTINGS
        : { ...DEFAULT_TERMINAL_SETTINGS, persistScrollbackAcrossReboots: dedicatedPersist };
    }
    const stored = JSON.parse(raw) as Partial<TerminalSettings> & { version?: unknown };
    if (stored.version !== TERMINAL_SETTINGS_VERSION && stored.scrollback === LEGACY_DEFAULT_SCROLLBACK) {
      delete stored.scrollback;
    }
    if (dedicatedPersist !== null) {
      stored.persistScrollbackAcrossReboots = dedicatedPersist;
    }
    return normalizeTerminalSettings(stored);
  } catch {
    return dedicatedPersist === null
      ? DEFAULT_TERMINAL_SETTINGS
      : { ...DEFAULT_TERMINAL_SETTINGS, persistScrollbackAcrossReboots: dedicatedPersist };
  }
}

export function saveTerminalSettings(
  next: Partial<TerminalSettings>,
  storage: (Pick<Storage, "setItem"> & Partial<Pick<Storage, "removeItem">>) | null = browserStorage(),
): TerminalSettings {
  const normalized = normalizeTerminalSettings(next);
  try {
    storage?.setItem(
      TERMINAL_SETTINGS_STORAGE_KEY,
      JSON.stringify({ ...normalized, version: TERMINAL_SETTINGS_VERSION }),
    );
    if (typeof normalized.persistScrollbackAcrossReboots === "boolean") {
      storage?.setItem(
        TERMINAL_PERSIST_SCROLLBACK_STORAGE_KEY,
        String(normalized.persistScrollbackAcrossReboots),
      );
    } else {
      storage?.removeItem?.(TERMINAL_PERSIST_SCROLLBACK_STORAGE_KEY);
    }
  } catch {
  }
  if (typeof window !== "undefined") {
    window.dispatchEvent(new CustomEvent<TerminalSettings>(TERMINAL_SETTINGS_EVENT, { detail: normalized }));
  }
  return normalized;
}

export function syncTerminalBackground(background: string) {
  if (typeof document !== "undefined") {
    document.documentElement.style.setProperty("--terminal", background);
    const channels = hexColorChannels(background);
    if (channels) document.documentElement.style.setProperty("--terminal-rgb", channels);
  }
  try {
    browserStorage()?.setItem(TERMINAL_BACKGROUND_STORAGE_KEY, background);
  } catch {
  }
}

export function applyCachedTerminalBackground() {
  try {
    const background = browserStorage()?.getItem(TERMINAL_BACKGROUND_STORAGE_KEY) ?? null;
    if (background && typeof document !== "undefined") {
      document.documentElement.style.setProperty("--terminal", background);
      const channels = hexColorChannels(background);
      if (channels) document.documentElement.style.setProperty("--terminal-rgb", channels);
    }
    return background;
  } catch {
    return null;
  }
}

function hexColorChannels(background: string) {
  const match = /^#([\da-f]{2})([\da-f]{2})([\da-f]{2})$/i.exec(background);
  if (!match) return null;
  return `${Number.parseInt(match[1], 16)} ${Number.parseInt(match[2], 16)} ${Number.parseInt(match[3], 16)}`;
}

export function resolveTerminalSettings(
  local: TerminalSettings,
  nativePreferences: TerminalPreferences = FALLBACK_PREFERENCES,
): EffectiveTerminalSettings {
  const ghosttyImported = nativePreferences.source === "ghostty" && nativePreferences.status === "imported";
  const localFontFamily = normalizeOptionalFontFamily(local.fontFamily);
  const hasLocalOptionOverride = typeof local.macosOptionAsAlt === "boolean";
  const hasLocalFontSizeOverride = typeof local.fontSize === "number" && Number.isFinite(local.fontSize);

  const cursorStyle: "bar" | "block" | "underline" =
    nativePreferences.cursorStyle === "bar" || nativePreferences.cursorStyle === "underline"
      ? nativePreferences.cursorStyle
      : "block";

  const effectiveFontSize = hasLocalFontSizeOverride
    ? local.fontSize!
    : nativePreferences.fontSize ?? 13;

  return {
    fontFamily: localFontFamily ?? (nativePreferences.fontFamily || DEFAULT_TERMINAL_FONT_STACK),
    macosOptionAsAlt: hasLocalOptionOverride ? local.macosOptionAsAlt! : nativePreferences.macosOptionAsAlt,
    fontSize: effectiveFontSize,
    scrollback: local.scrollback,
    scrollbackCompression: typeof local.scrollbackCompression === "boolean"
      ? local.scrollbackCompression
      : nativePreferences.scrollbackCompression ?? true,
    persistScrollbackAcrossReboots: typeof local.persistScrollbackAcrossReboots === "boolean"
      ? local.persistScrollbackAcrossReboots
      : nativePreferences.persistScrollbackAcrossReboots ?? true,
    cursorStyle,
    theme: nativePreferences.theme ?? DEFAULT_TERMINAL_THEME,
    fontFamilySource: localFontFamily ? "local" : ghosttyImported ? "ghostty" : "fallback",
    macosOptionAsAltSource: hasLocalOptionOverride ? "local" : ghosttyImported ? "ghostty" : "fallback",
    fontSizeSource: hasLocalFontSizeOverride ? "local" : ghosttyImported ? "ghostty" : "fallback",
  };
}

let globalPreferencesPromise: Promise<TerminalPreferences> | null = null;
let lastResolvedPreferences: TerminalPreferences | null = null;
let pushedOverrides: string | null = null;

export function resetTerminalPreferencesCache() {
  globalPreferencesPromise = null;
  lastResolvedPreferences = null;
  pushedOverrides = null;
}

async function syncNativeOverrides(settings: TerminalSettings): Promise<void> {
  const payload = {
    fontFamily: settings.fontFamily,
    fontSize: settings.fontSize,
    macosOptionAsAlt: settings.macosOptionAsAlt,
    shell: settings.shell,
    // The default is "unset": let the native side keep Ghostty's own scrollback-limit.
    scrollback: settings.scrollback === DEFAULT_TERMINAL_SETTINGS.scrollback ? null : settings.scrollback,
    scrollbackCompression: settings.scrollbackCompression,
    persistScrollbackAcrossReboots: settings.persistScrollbackAcrossReboots,
  };
  const serialized = JSON.stringify(payload);
  if (pushedOverrides === serialized) return;
  pushedOverrides = serialized;
  try {
    await applyTerminalOverrides(payload);
  } catch {
    pushedOverrides = null;
  }
}

export async function fetchCachedNativePreferences(force = false): Promise<TerminalPreferences> {
  if (!globalPreferencesPromise || force) {
    try {
      const promise = getTerminalPreferences();
      globalPreferencesPromise =
        promise && typeof promise.catch === "function"
          ? promise.catch(() => FALLBACK_PREFERENCES)
          : Promise.resolve(FALLBACK_PREFERENCES);
    } catch {
      globalPreferencesPromise = Promise.resolve(FALLBACK_PREFERENCES);
    }
    const tracked: Promise<TerminalPreferences> = globalPreferencesPromise.then((preferences) => {
      if (globalPreferencesPromise !== tracked) return globalPreferencesPromise ?? FALLBACK_PREFERENCES;
      lastResolvedPreferences = preferences;
      return preferences;
    });
    globalPreferencesPromise = tracked;
  }
  return globalPreferencesPromise;
}

export function useTerminalSettings(remote?: RemotePreferenceTarget) {
  const baseUrl = remote?.baseUrl;
  const token = remote?.token;
  const [localSettings, setLocalSettings] = useState<TerminalSettings>(() => loadTerminalSettings());
  const [resolution, setNativePreferences] = useState(() => ({
    baseUrl, token, preferences: remote ? null : lastResolvedPreferences,
  }));
  const resolvedPreferences = resolution.baseUrl === baseUrl && resolution.token === token
    ? resolution.preferences : null;
  const nativePreferences = resolvedPreferences ?? FALLBACK_PREFERENCES;
  const preferenceRequest = useRef(0);

  const refreshNativePreferences = useCallback(async (force = true): Promise<TerminalPreferences> => {
    const request = ++preferenceRequest.current;
    // Scoped web preferences never enter the process-wide local appearance cache.
    const preferences = baseUrl !== undefined && token !== undefined
      ? await getTerminalPreferences({ baseUrl, token })
      : await fetchCachedNativePreferences(force);
    if (request === preferenceRequest.current) setNativePreferences({ baseUrl, token, preferences });
    return preferences;
  }, [baseUrl, token]);

  useEffect(() => {
    void refreshNativePreferences(false);
    return () => { preferenceRequest.current += 1; };
  }, [refreshNativePreferences]);

  useEffect(() => {
    const handleSettings = (event: Event) => {
      const detail = (event as CustomEvent<TerminalSettings>).detail;
      if (detail) setLocalSettings(normalizeTerminalSettings(detail));
    };
    const handleStorage = (event: StorageEvent) => {
      if (
        event.key === TERMINAL_SETTINGS_STORAGE_KEY ||
        event.key === TERMINAL_PERSIST_SCROLLBACK_STORAGE_KEY
      ) {
        setLocalSettings(loadTerminalSettings());
      }
    };
    window.addEventListener(TERMINAL_SETTINGS_EVENT, handleSettings);
    window.addEventListener("storage", handleStorage);
    return () => {
      window.removeEventListener(TERMINAL_SETTINGS_EVENT, handleSettings);
      window.removeEventListener("storage", handleStorage);
    };
  }, []);

  const updateSettings = useCallback((patch: Partial<TerminalSettings>) => {
    setLocalSettings((current) => saveTerminalSettings({ ...current, ...patch }));
  }, []);

  const settings = useMemo(
    () => resolveTerminalSettings(localSettings, nativePreferences),
    [localSettings, nativePreferences],
  );

  useEffect(() => {
    void syncNativeOverrides(localSettings);
  }, [localSettings]);

  useEffect(() => {
    if (resolvedPreferences) syncTerminalBackground(settings.theme.background);
  }, [resolvedPreferences, settings.theme.background]);

  return { settings, localSettings, nativePreferences, updateSettings, refreshNativePreferences };
}

function normalizeRightClickAction(value: unknown): TerminalRightClickAction {
  if (value === "paste" || value === "copy-or-paste" || value === "context-menu") {
    return value;
  }
  return DEFAULT_TERMINAL_SETTINGS.rightClickAction;
}

function normalizeTerminalSettings(settings: Partial<TerminalSettings>): TerminalSettings {
  return {
    fontFamily: normalizeOptionalFontFamily(settings.fontFamily),
    macosOptionAsAlt: typeof settings.macosOptionAsAlt === "boolean" ? settings.macosOptionAsAlt : null,
    fontSize: typeof settings.fontSize === "number" && Number.isFinite(settings.fontSize)
      ? clampInteger(settings.fontSize, 13, FONT_SIZE_MIN, FONT_SIZE_MAX)
      : null,
    scrollback: clampInteger(settings.scrollback, DEFAULT_TERMINAL_SETTINGS.scrollback, SCROLLBACK_MIN, SCROLLBACK_MAX),
    scrollbackCompression: typeof settings.scrollbackCompression === "boolean" ? settings.scrollbackCompression : null,
    persistScrollbackAcrossReboots: typeof settings.persistScrollbackAcrossReboots === "boolean"
      ? settings.persistScrollbackAcrossReboots
      : null,
    shell: normalizeOptionalString(settings.shell),
    rightClickAction: normalizeRightClickAction(settings.rightClickAction),
  };
}

function normalizeOptionalString(value: string | null | undefined) {
  if (typeof value !== "string") return null;
  const trimmed = value.trim();
  return trimmed.length > 0 ? trimmed : null;
}

function normalizeOptionalFontFamily(value: string | null | undefined) {
  if (typeof value !== "string") return null;
  const trimmed = value.trim();
  return trimmed.length > 0 ? trimmed : null;
}

function clampInteger(value: number | undefined, fallback: number, min: number, max: number) {
  if (!Number.isFinite(value)) return fallback;
  return Math.min(max, Math.max(min, Math.round(value!)));
}

function browserStorage() {
  if (typeof window === "undefined") return null;
  try {
    return window.localStorage;
  } catch {
    return null;
  }
}
