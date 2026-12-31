import { DEFAULT_TERMINAL_FONT_STACK } from "./tauri";
import type { RemotePreferenceTarget } from "./remoteClient";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";

import {
  getMigratedItem,
  TERMINAL_PERSIST_SCROLLBACK_STORAGE_KEY,
  TERMINAL_SETTINGS_STORAGE_KEY,
} from "./storageKeys";
import {
  getActiveTerminalProfile,
  updateTerminalProfile,
  useTerminalProfiles,
  type TerminalProfile,
  type TerminalProfilePatch,
} from "./terminalProfiles";
import {
  applyTerminalOverrides,
  getTerminalPreferences,
  type TerminalPreferences,
  type TerminalThemeColors,
} from "./tauri";

export type TerminalRightClickAction = "context-menu" | "paste" | "copy-or-paste";

export type TerminalCursorStyle = "bar" | "block" | "underline";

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
  /** Copy a mouse selection to the clipboard as soon as the button is released. */
  copyOnSelect: boolean;
  /** Return to the bottom on new output while scrolled up; off keeps the reader's place. */
  scrollOnOutput: boolean;
  /** Local appearance overrides; `null` follows Ghostty. */
  cursorStyle: TerminalCursorStyle | null;
  cursorBlink: boolean | null;
  ligatures: boolean | null;
  /** Logical pixels on every side of the grid. */
  padding: number | null;
  /** Opacity of the default background, 0 to 1. */
  backgroundOpacity: number | null;
};

export type TerminalSettingSource = "local" | "ghostty" | "fallback";

export type EffectiveTerminalSettings = {
  fontFamily: string;
  macosOptionAsAlt: boolean;
  fontSize: number;
  scrollback: number;
  scrollbackCompression: boolean;
  persistScrollbackAcrossReboots: boolean;
  cursorStyle: TerminalCursorStyle;
  cursorBlink: boolean;
  ligatures: boolean;
  paddingX: number;
  paddingY: number;
  backgroundOpacity: number;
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
  copyOnSelect: true,
  scrollOnOutput: false,
  cursorStyle: null,
  cursorBlink: null,
  ligatures: null,
  padding: null,
  backgroundOpacity: null,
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
export const TERMINAL_PADDING_MAX = 64;
/** Lowest opacity the settings offer; text over a bare desktop is unreadable below it. */
export const TERMINAL_OPACITY_MIN = 0.2;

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

/** `NativeTerminalPane` insets its viewport by these, and the native surface fills that viewport. */
export function syncTerminalPadding(x: number, y: number) {
  if (typeof document === "undefined") return;
  document.documentElement.style.setProperty("--terminal-padding-x", `${x}px`);
  document.documentElement.style.setProperty("--terminal-padding-y", `${y}px`);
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

  const cursorStyle = local.cursorStyle ?? normalizeCursorStyle(nativePreferences.cursorStyle) ?? "block";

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
    cursorBlink: local.cursorBlink ?? nativePreferences.cursorBlink ?? false,
    ligatures: local.ligatures ?? nativePreferences.ligatures ?? false,
    paddingX: local.padding ?? nativePreferences.windowPaddingX ?? 0,
    paddingY: local.padding ?? nativePreferences.windowPaddingY ?? 0,
    backgroundOpacity: local.backgroundOpacity ?? nativePreferences.backgroundOpacity ?? 1,
    theme: nativePreferences.theme ?? DEFAULT_TERMINAL_THEME,
    fontFamilySource: localFontFamily ? "local" : ghosttyImported ? "ghostty" : "fallback",
    macosOptionAsAltSource: hasLocalOptionOverride ? "local" : ghosttyImported ? "ghostty" : "fallback",
    fontSizeSource: hasLocalFontSizeOverride ? "local" : ghosttyImported ? "ghostty" : "fallback",
  };
}

let globalPreferencesPromise: Promise<TerminalPreferences> | null = null;
let lastResolvedPreferences: TerminalPreferences | null = null;
let pushedOverrides: { serialized: string; applied: Promise<boolean> } | null = null;

export function resetTerminalPreferencesCache() {
  globalPreferencesPromise = null;
  lastResolvedPreferences = null;
  pushedOverrides = null;
}

/** The settings terminals use: the shared ones with what the profile in use sets on top. */
export function withTerminalProfile(shared: TerminalSettings, profile: TerminalProfile | null): TerminalSettings {
  if (!profile) return shared;
  return normalizeTerminalSettings({
    ...shared,
    fontFamily: profile.fontFamily ?? shared.fontFamily,
    fontSize: profile.fontSize ?? shared.fontSize,
    shell: profile.shell ?? shared.shell,
  });
}

/**
 * Hands the profile in use to the native side, which gives its font, shell and environment to
 * every terminal it opens. Resolves `false` when the native side refused it.
 */
export function applyActiveTerminalProfile(): Promise<boolean> {
  const profile = getActiveTerminalProfile();
  return syncNativeOverrides(withTerminalProfile(loadTerminalSettings(), profile), profile);
}

function syncNativeOverrides(settings: TerminalSettings, profile: TerminalProfile | null): Promise<boolean> {
  const payload = {
    fontFamily: settings.fontFamily,
    fontSize: settings.fontSize,
    macosOptionAsAlt: settings.macosOptionAsAlt,
    shell: settings.shell,
    // The default is "unset": let the native side keep Ghostty's own scrollback-limit.
    scrollback: settings.scrollback === DEFAULT_TERMINAL_SETTINGS.scrollback ? null : settings.scrollback,
    scrollbackCompression: settings.scrollbackCompression,
    persistScrollbackAcrossReboots: settings.persistScrollbackAcrossReboots,
    scrollOnOutput: settings.scrollOnOutput,
    cursorStyle: settings.cursorStyle,
    cursorBlink: settings.cursorBlink,
    ligatures: settings.ligatures,
    padding: settings.padding,
    backgroundOpacity: settings.backgroundOpacity,
    ...(profile && Object.keys(profile.env).length > 0 ? { env: profile.env } : {}),
  };
  const serialized = JSON.stringify(payload);
  if (pushedOverrides?.serialized === serialized) return pushedOverrides.applied;
  const push = { serialized, applied: Promise.resolve(true) };
  pushedOverrides = push;
  push.applied = (async () => {
    try {
      await applyTerminalOverrides(payload);
      return true;
    } catch {
      if (pushedOverrides === push) pushedOverrides = null;
      return false;
    }
  })();
  return push.applied;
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
  const [sharedSettings, setSharedSettings] = useState<TerminalSettings>(() => loadTerminalSettings());
  const { activeProfile } = useTerminalProfiles();
  const localSettings = useMemo(
    () => withTerminalProfile(sharedSettings, activeProfile),
    [sharedSettings, activeProfile],
  );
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
      if (detail) setSharedSettings(normalizeTerminalSettings(detail));
    };
    const handleStorage = (event: StorageEvent) => {
      if (
        event.key === TERMINAL_SETTINGS_STORAGE_KEY ||
        event.key === TERMINAL_PERSIST_SCROLLBACK_STORAGE_KEY
      ) {
        setSharedSettings(loadTerminalSettings());
      }
    };
    window.addEventListener(TERMINAL_SETTINGS_EVENT, handleSettings);
    window.addEventListener("storage", handleStorage);
    return () => {
      window.removeEventListener(TERMINAL_SETTINGS_EVENT, handleSettings);
      window.removeEventListener("storage", handleStorage);
    };
  }, []);

  // Font and shell belong to the profile in use; everything else is shared by all of them.
  const updateSettings = useCallback((patch: Partial<TerminalSettings>) => {
    const profile = getActiveTerminalProfile();
    if (!profile) {
      setSharedSettings((current) => saveTerminalSettings({ ...current, ...patch }));
      return;
    }
    const { fontFamily, fontSize, shell, ...shared } = patch;
    const own: TerminalProfilePatch = {
      ...(fontFamily !== undefined ? { fontFamily } : {}),
      ...(fontSize !== undefined ? { fontSize } : {}),
      ...(shell !== undefined ? { shell } : {}),
    };
    if (Object.keys(own).length > 0) updateTerminalProfile(profile.id, own);
    if (Object.keys(shared).length > 0) {
      setSharedSettings((current) => saveTerminalSettings({ ...current, ...shared }));
    }
  }, []);

  const settings = useMemo(
    () => resolveTerminalSettings(localSettings, nativePreferences),
    [localSettings, nativePreferences],
  );

  useEffect(() => {
    void syncNativeOverrides(localSettings, activeProfile);
  }, [localSettings, activeProfile]);

  useEffect(() => {
    if (resolvedPreferences) syncTerminalBackground(settings.theme.background);
  }, [resolvedPreferences, settings.theme.background]);

  useEffect(() => {
    if (resolvedPreferences) syncTerminalPadding(settings.paddingX, settings.paddingY);
  }, [resolvedPreferences, settings.paddingX, settings.paddingY]);

  return { settings, localSettings, nativePreferences, updateSettings, refreshNativePreferences };
}

function normalizeRightClickAction(value: unknown): TerminalRightClickAction {
  if (value === "paste" || value === "copy-or-paste" || value === "context-menu") {
    return value;
  }
  return DEFAULT_TERMINAL_SETTINGS.rightClickAction;
}

function normalizeCursorStyle(value: unknown): TerminalCursorStyle | null {
  return value === "bar" || value === "block" || value === "underline" ? value : null;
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
    copyOnSelect: typeof settings.copyOnSelect === "boolean"
      ? settings.copyOnSelect
      : DEFAULT_TERMINAL_SETTINGS.copyOnSelect,
    scrollOnOutput: typeof settings.scrollOnOutput === "boolean"
      ? settings.scrollOnOutput
      : DEFAULT_TERMINAL_SETTINGS.scrollOnOutput,
    cursorStyle: normalizeCursorStyle(settings.cursorStyle),
    cursorBlink: typeof settings.cursorBlink === "boolean" ? settings.cursorBlink : null,
    ligatures: typeof settings.ligatures === "boolean" ? settings.ligatures : null,
    padding: typeof settings.padding === "number" && Number.isFinite(settings.padding)
      ? clampInteger(settings.padding, 0, 0, TERMINAL_PADDING_MAX)
      : null,
    backgroundOpacity: typeof settings.backgroundOpacity === "number" && Number.isFinite(settings.backgroundOpacity)
      ? Math.min(1, Math.max(TERMINAL_OPACITY_MIN, settings.backgroundOpacity))
      : null,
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
