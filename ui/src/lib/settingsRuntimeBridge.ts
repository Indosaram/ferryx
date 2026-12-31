import { isDesktopShell as selectDesktopShell } from "./clientRuntime";
import {
  APPEARANCE_SETTINGS_EVENT,
  applyAppearanceSettings,
  applyResolvedSystemAccent,
  applyThemeBackgroundUrl,
  getPublishedEnvironmentThemes,
  getThemeDraftPreview,
  loadAppearanceSettings,
  prefersLightColorScheme,
  resolveActiveTerminalPalette,
  resolveActiveThemeChoice,
  resolveTerminalAppearance,
  saveAppearanceSettings,
  resetAppearanceSettings,
  subscribeThemeDraftPreview,
  setPublishedEnvironmentThemes,
  subscribeSystemColorScheme,
  type AppearanceSettingsState,
  type AppearanceTheme,
  type PublishedEnvironmentTheme,
} from "./appearanceSettings";
import { type ThemeMode } from "./contrastAudit";
import { toast } from "sonner";
import {
  getPlatformAccent,
  listEnvironmentThemes,
  readEnvironmentThemeBackground,
  setTerminalAppearance,
  setTerminalThemePalette,
  type PlatformAccent,
  type TerminalThemePaletteOverride,
} from "./tauri";
import { setBrowserAppearance } from "./browserTauri";
import { getActiveTerminalProfile, subscribeTerminalProfiles } from "./terminalProfiles";
import {
  ensureTerminalPaletteContrast,
  TERMINAL_BODY_TEXT_MIN_CONTRAST,
  terminalPaletteContrastRatio,
  themeColorToHex,
} from "./themePalettes";
import { parseAnyThemeImport } from "./vscodeThemeImport";
import {
  getThemeBackgroundStoreVersion,
  hasCachedThemeBackground,
  loadThemeBackgroundUrl,
  subscribeThemeBackgrounds,
} from "./themeBackgroundStore";

import { isPrimaryWindow } from "./windowIdentity";
import { APPEARANCE_SETTINGS_STORAGE_KEY } from "./storageKeys";

let installed = false;
export function isSettingsRuntimeBridgeInstalled() { return installed; }
let lifecycle = 0;
let runtimeGeneration = 0;
let draining = false;
let terminalDrain: Promise<void> = Promise.resolve();
export function _flushSettingsRuntimeBridgeForTest() { return terminalDrain; }
type TerminalUpdate = { generation: number; appearance: "light" | "dark"; palette: TerminalThemePaletteOverride | null; paletteKey: string };
let desiredTerminal: TerminalUpdate | null = null;
let backgroundRequest = 0;
let environmentRequest = 0;
let publishedSnapshotKey: string | null = null;

let lastPushedAppearance: "light" | "dark" | null = null;
let lastPushedPaletteKey: string | null = null;
let lastTerminalBackground: string | undefined;
let lastAppliedEnvRevision: number | null = null;
let lastBackgroundKey: string | null | undefined;
let browserPushRequest = 0;
let lastPushedBrowserAppearanceKey: string | null = null;
let systemAccentRequest = 0;
let systemAccent: PlatformAccent | null = null;
const systemAccentListeners = new Set<() => void>();
let uninstallListeners: (() => void) | null = null;

export function _resetSettingsRuntimeBridgeForTest() {
  uninstallListeners?.();
  uninstallListeners = null;
  installed = false;
  lifecycle++;
  runtimeGeneration++;
  backgroundRequest++;
  environmentRequest++;
  publishedSnapshotKey = null;
  draining = false;
  desiredTerminal = null;
  lastPushedAppearance = null;
  lastPushedPaletteKey = null;
  lastTerminalBackground = undefined;
  lastAppliedEnvRevision = null;
  lastBackgroundKey = undefined;
  lastTerminalContrastKey = null;
  browserPushRequest = 0;
  lastPushedBrowserAppearanceKey = null;
  systemAccentRequest++;
  publishSystemAccent(null);
}

/** The OS accent this window last read: null while sync is off or unread, `hex: null` when there is none. */
export function getSystemAccent(): PlatformAccent | null { return systemAccent; }

export function subscribeSystemAccent(listener: () => void): () => void {
  systemAccentListeners.add(listener);
  return () => { systemAccentListeners.delete(listener); };
}

function publishSystemAccent(next: PlatformAccent | null) {
  if (next?.hex === systemAccent?.hex && next?.source === systemAccent?.source) return;
  systemAccent = next;
  for (const listener of systemAccentListeners) listener();
}

function isDesktopShell() {
  return selectDesktopShell(Boolean((window as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__));
}

/** The theme's terminal colors with those of the terminal profile in use on top. */
function withProfileColors(palette: TerminalThemePaletteOverride | null): TerminalThemePaletteOverride | null {
  const own: TerminalThemePaletteOverride = {};
  const colors = getActiveTerminalProfile()?.colors;
  for (const key of ["background", "foreground", "cursor", "selectionBackground"] as const) {
    // Native terminal colors are opaque.
    const hex = themeColorToHex(colors?.[key] ?? "")?.slice(0, 7);
    if (hex) own[key] = hex;
  }
  return Object.keys(own).length > 0 ? { ...palette, ...own } : palette;
}

let lastTerminalContrastKey: string | null = null;

/**
 * Body-text contrast floor: below WCAG AA 4.5:1 the foreground is lifted to the floor and a
 * warning is emitted once per palette change. A terminal profile's own colors are the user's
 * explicit choice and are never adjusted.
 */
function pushTerminalContrast(
  settings: AppearanceSettingsState,
  palette: TerminalThemePaletteOverride | null,
  warn: (message: string) => void,
) {
  const profile = getActiveTerminalProfile();
  const profileHasBodyColors = Boolean(
    themeColorToHex(profile?.colors?.background ?? "") || themeColorToHex(profile?.colors?.foreground ?? ""),
  );
  if (profileHasBodyColors) {
    lastTerminalContrastKey = null;
    return;
  }
  const resolved = resolveActiveTerminalPalette(settings);
  const ratio = resolved ? terminalPaletteContrastRatio(resolved) : null;
  const below = Boolean(resolved && ratio !== null && ratio < TERMINAL_BODY_TEXT_MIN_CONTRAST);
  const key = `${settings.activeCustomThemeId ?? ""}:${JSON.stringify(resolved ?? null)}`;
  if (below && resolved) {
    const floored = ensureTerminalPaletteContrast(resolved);
    if (palette) {
      palette.background = floored.background;
      palette.foreground = floored.foreground;
      palette.cursor = floored.cursor;
      palette.selectionBackground = floored.selectionBackground;
    }
    if (key !== lastTerminalContrastKey) {
      warn(
        `Terminal text contrast was ${ratio!.toFixed(2)}:1 with the active theme, below the WCAG AA 4.5:1 floor, so its text color was adjusted to stay readable.`,
      );
    }
  }
  lastTerminalContrastKey = key;
}

function pushTerminalAppearance(settings: AppearanceSettingsState) {
  if (!isDesktopShell() || !isPrimaryWindow()) return;
  const appearance = document.documentElement.dataset.theme === "light" ? "light" : "dark";
  const palette = withProfileColors(resolveActiveTerminalPalette(settings));
  pushTerminalContrast(settings, palette, (message) => {
    console.warn(`Ferryx: ${message}`);
    toast(message);
  });
  desiredTerminal = { generation: runtimeGeneration, appearance, palette, paletteKey: JSON.stringify(palette) };
  if (!draining) terminalDrain = drainTerminal(lifecycle);
}

async function drainTerminal(epoch: number) {
  draining = true;
  try {
    while (desiredTerminal && epoch === lifecycle) {
      const desired = desiredTerminal;
      desiredTerminal = null;
      let background = lastTerminalBackground;
      try {
        if (desired.appearance !== lastPushedAppearance) {
          const preferences = await setTerminalAppearance(desired.appearance);
          if (epoch !== lifecycle) return;
          lastPushedAppearance = desired.appearance;
          lastPushedPaletteKey = null;
          background = preferences?.theme?.background;
          lastTerminalBackground = background;
        }
        if (desired.generation !== runtimeGeneration) continue;
        if (desired.paletteKey !== lastPushedPaletteKey) {
          const preferences = await setTerminalThemePalette(desired.palette);
          if (epoch !== lifecycle) return;
          lastPushedPaletteKey = desired.paletteKey;
          background = preferences?.theme?.background ?? desired.palette?.background ?? background;
          lastTerminalBackground = background;
        }
        if (desired.generation === runtimeGeneration && background) {
          const { syncTerminalBackground } = await import("./terminalSettings");
          if (epoch === lifecycle && desired.generation === runtimeGeneration) syncTerminalBackground(background);
        }
      } catch (error) {
        if (epoch !== lifecycle) return;
        lastPushedAppearance = null;
        lastPushedPaletteKey = null;
        console.warn("Ferryx could not push the app appearance to the terminal", error);
      }
    }
  } finally {
    if (epoch === lifecycle) draining = false;
  }
}

/**
 * Web content follows the app theme, not the OS: pages get the resolved light/dark scheme and
 * the app's `--background` as the colour painted before a page draws. Deduplicated on its own
 * key (the terminal push can change without this one), and a failed push is retried on the
 * next change. The "system" theme is sent as `system: true` so engines follow the OS instead of
 * pinning the scheme resolved now (WebView2's scheme is profile-wide and would otherwise stick
 * to the app webview's own `prefers-color-scheme`). The background goes as `#rrggbb`, the one
 * form every engine parses; custom themes may use rgb()/hsl()/oklch().
 */
function pushBrowserAppearance(settings: AppearanceSettingsState) {
  if (!isDesktopShell()) return;
  const root = document.documentElement;
  const theme = root.dataset.theme as Exclude<AppearanceTheme, "system">;
  const dark = resolveTerminalAppearance(theme, prefersLightColorScheme()) === "dark";
  const system = settings.theme === "system";
  const raw = getComputedStyle(root).getPropertyValue("--background").trim();
  const background = raw ? themeColorToHex(raw) : null;
  const key = `${dark ? "dark" : "light"}|${system ? "system" : ""}|${background ?? ""}`;
  if (key === lastPushedBrowserAppearanceKey) return;
  lastPushedBrowserAppearanceKey = key;
  const request = ++browserPushRequest;
  void setBrowserAppearance({ dark, system, background }).catch((error: unknown) => {
    if (request === browserPushRequest) lastPushedBrowserAppearanceKey = null;
    console.warn("Ferryx could not push the app appearance to browser pages", error);
  });
}

function syncThemeBackground(settings: AppearanceSettingsState) {
  const preview = getThemeDraftPreview();
  if (preview) {
    backgroundRequest++;
    lastBackgroundKey = `preview:${preview.doc.id}:${preview.backgroundUrl ?? ""}`;
    applyThemeBackgroundUrl(preview.backgroundUrl);
    return;
  }
  const { doc } = resolveActiveThemeChoice(settings);
  if (!doc) {
    if (lastBackgroundKey !== null) {
      backgroundRequest++;
      lastBackgroundKey = null;
      applyThemeBackgroundUrl(null);
    }
    return;
  }
  const isSavedOverride = settings.customThemes.some((t) => t.id === doc.id);
  const published = !isSavedOverride
    ? getPublishedEnvironmentThemes().find((item) => item.doc.id === doc.id && item.hasBackground)
    : undefined;
  const hasLocalBg = hasCachedThemeBackground(doc.id);
  const storeVer = getThemeBackgroundStoreVersion();
  const key = `${doc.id}:store=${storeVer}:pub=${published?.backgroundRevision ?? ""}`;
  if (key === lastBackgroundKey) return;
  const request = ++backgroundRequest;
  lastBackgroundKey = key;

  if (hasLocalBg || isSavedOverride) {
    void loadThemeBackgroundUrl(doc.id).then(
      (localUrl) => {
        if (request !== backgroundRequest) return;
        applyThemeBackgroundUrl(localUrl);
      },
      () => {
        if (request === backgroundRequest) {
          lastBackgroundKey = null;
          applyThemeBackgroundUrl(null);
        }
      },
    );
    return;
  }

  if (!published || !isDesktopShell() || typeof readEnvironmentThemeBackground !== "function") {
    applyThemeBackgroundUrl(null);
    return;
  }
  void Promise.resolve(readEnvironmentThemeBackground(published.doc.id)).then(
    (bg) => {
      if (request !== backgroundRequest) return;
      applyThemeBackgroundUrl(bg?.dataUrl ?? null);
    },
    () => {
      if (request === backgroundRequest) {
        lastBackgroundKey = null;
        applyThemeBackgroundUrl(null);
      }
    },
  );
}

function activeEnvironmentChoiceKey() {
  const choice = resolveActiveThemeChoice(loadAppearanceSettings());
  const entry = getPublishedEnvironmentThemes().find(item => item.doc.id === choice.doc?.id);
  return JSON.stringify({ choice, entry });
}

function refreshEnvironmentThemes() {
  if (!isDesktopShell() || typeof listEnvironmentThemes !== "function") return;
  const request = ++environmentRequest;
  void Promise.resolve(listEnvironmentThemes()).then(
    (snapshot) => {
      if (!installed || request !== environmentRequest) return;
      if (!snapshot || !Array.isArray(snapshot.themes)) return;
      const previousChoice = activeEnvironmentChoiceKey();
      const snapshotKey = JSON.stringify(snapshot.themes.map(row => ({
        id: row.id,
        backgroundRevision: row.backgroundRevision,
        hasBackground: row.hasBackground,
        document: JSON.stringify(row.document),
      })));
      const publishedChanged = snapshotKey !== publishedSnapshotKey;
      const entries: PublishedEnvironmentTheme[] = [];
      for (const row of publishedChanged ? snapshot.themes : []) {
        const parsed = parseAnyThemeImport(JSON.stringify(row.document));
        if (!parsed.ok) continue;
        entries.push({
          doc: { ...parsed.doc, id: row.id },
          hasBackground: Boolean(row.hasBackground),
          backgroundRevision: row.backgroundRevision,
        });
      }
      if (publishedChanged) {
        publishedSnapshotKey = snapshotKey;
        setPublishedEnvironmentThemes(entries);
      }

      const settings = loadAppearanceSettings();
      let appliedDefaults = false;
      if (settings.appearanceSource !== "user" && snapshot.revision > 0 &&
          (lastAppliedEnvRevision === null || snapshot.revision > lastAppliedEnvRevision || settings.appearanceSource === undefined)) {
        lastAppliedEnvRevision = snapshot.revision;
        const patch: Partial<AppearanceSettingsState> = {};
        if (
          snapshot.defaultAppearance === "light" ||
          snapshot.defaultAppearance === "dark" ||
          snapshot.defaultAppearance === "system"
        ) {
          patch.theme = snapshot.defaultAppearance;
        }
        if (snapshot.defaultThemeId) {
          if (
            snapshot.defaultThemeId === "charcoal" ||
            snapshot.defaultThemeId === "dark" ||
            snapshot.defaultThemeId === "light" ||
            snapshot.defaultThemeId === "system"
          ) {
            patch.theme = snapshot.defaultThemeId === "charcoal" ? "dark" : snapshot.defaultThemeId;
            patch.activeCustomThemeId = null;
          } else {
            patch.activeCustomThemeId = snapshot.defaultThemeId;
          }
        }
        if (Object.keys(patch).length > 0) {
          appliedDefaults = true;
          saveAppearanceSettings(patch, undefined, { source: "environment" });
        } else if (settings.appearanceSource === "environment" && snapshot.defaultThemeId == null && snapshot.defaultAppearance == null) {
          // Rust skips serializing absent defaults, so `theme clear` omits both keys.
          appliedDefaults = true;
          resetAppearanceSettings();
        }
      }
      if (!appliedDefaults && publishedChanged && previousChoice !== activeEnvironmentChoiceKey()) {
        coordinate(loadAppearanceSettings());
      }
    },
    (error: unknown) => console.warn("Ferryx could not refresh environment themes", error),
  );
}

function resolveThemeMode(): ThemeMode {
  const theme = document.documentElement.dataset.theme;
  if (theme === "light" || theme === "dark" || theme === "charcoal") return theme;
  return "charcoal";
}

function adoptSystemAccent(accent: PlatformAccent) {
  const hadAccent = Boolean(systemAccent?.hex);
  publishSystemAccent(accent);
  const applied = applyResolvedSystemAccent(accent.hex, resolveThemeMode());
  // Removing the accent also removes the theme values it had overwritten.
  if (!applied && hadAccent) applyAppearanceSettings(loadAppearanceSettings());
}

function syncSystemAccent(settings: AppearanceSettingsState) {
  if (settings.syncSystemAccent !== true) {
    systemAccentRequest++;
    publishSystemAccent(null);
    applyResolvedSystemAccent(null, resolveThemeMode());
    return;
  }
  const mode = resolveThemeMode();
  if (systemAccent?.hex) {
    applyResolvedSystemAccent(systemAccent.hex, mode);
  }
  if (!isDesktopShell() || typeof getPlatformAccent !== "function") {
    applyResolvedSystemAccent(null, mode);
    return;
  }
  const request = ++systemAccentRequest;
  void Promise.resolve(getPlatformAccent()).then(
    (accent) => {
      if (!installed || request !== systemAccentRequest) return;
      if (loadAppearanceSettings().syncSystemAccent !== true) return;
      adoptSystemAccent(accent ?? { hex: null, source: "none" });
    },
    (error: unknown) => {
      if (!installed || request !== systemAccentRequest) return;
      adoptSystemAccent({ hex: null, source: "none" });
      console.warn("Ferryx could not read the OS accent color", error);
    },
  );
}

function coordinate(settings: AppearanceSettingsState) {
  runtimeGeneration++;
  applyAppearanceSettings(settings);
  syncSystemAccent(settings);
  pushTerminalAppearance(settings);
  pushBrowserAppearance(settings);
  syncThemeBackground(settings);
}

export function installSettingsRuntimeBridge() {
  if (installed || typeof window === "undefined" || typeof document === "undefined") return;
  installed = true;

  const initial = loadAppearanceSettings();
  coordinate(initial);

  const handleSystemThemeChange = () => {
    const settings = loadAppearanceSettings();
    if (settings.theme !== "system") return;
    coordinate(settings);
  };
  const unsubscribeSystemTheme = subscribeSystemColorScheme(handleSystemThemeChange);

  const handleAppearanceSettingChange = (event: Event) => {
    const detail = (event as CustomEvent<AppearanceSettingsState>).detail;
    const current = detail ?? loadAppearanceSettings();
    coordinate(current);
  };
  const unsubscribePreview = subscribeThemeDraftPreview(() => coordinate(loadAppearanceSettings()));
  const unsubscribeProfiles = subscribeTerminalProfiles(() => pushTerminalAppearance(loadAppearanceSettings()));
  const unsubscribeBackgrounds = subscribeThemeBackgrounds(() => syncThemeBackground(loadAppearanceSettings()));
  const handleStorage = (event: StorageEvent) => {
    if (event.key === null || event.key === APPEARANCE_SETTINGS_STORAGE_KEY) coordinate(loadAppearanceSettings());
  };
  const handleFocus = () => {
    refreshEnvironmentThemes();
    const settings = loadAppearanceSettings();
    if (settings.syncSystemAccent === true) syncSystemAccent(settings);
  };
  const handleVisibility = () => {
    if (document.visibilityState === "visible") handleFocus();
  };
  window.addEventListener("storage", handleStorage);
  window.addEventListener("focus", handleFocus);
  document.addEventListener("visibilitychange", handleVisibility);
  window.addEventListener(APPEARANCE_SETTINGS_EVENT, handleAppearanceSettingChange);
  uninstallListeners = () => {
    unsubscribeSystemTheme();
    unsubscribePreview();
    unsubscribeProfiles();
    unsubscribeBackgrounds();
    window.removeEventListener("storage", handleStorage);
    window.removeEventListener("focus", handleFocus);
    document.removeEventListener("visibilitychange", handleVisibility);
    window.removeEventListener(APPEARANCE_SETTINGS_EVENT, handleAppearanceSettingChange);
  };
  refreshEnvironmentThemes();
}
