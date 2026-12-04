import { isDesktopShell as selectDesktopShell } from "./clientRuntime";
import {
  APPEARANCE_SETTINGS_EVENT,
  applyAppearanceSettings,
  applyThemeBackgroundUrl,
  getPublishedEnvironmentThemes,
  loadAppearanceSettings,
  resolveActiveTerminalPalette,
  resolveActiveThemeChoice,
  saveAppearanceSettings,
  resetAppearanceSettings,
  subscribeThemeDraftPreview,
  setPublishedEnvironmentThemes,
  subscribeSystemColorScheme,
  type AppearanceSettingsState,
  type PublishedEnvironmentTheme,
} from "./appearanceSettings";
import {
  listEnvironmentThemes,
  readEnvironmentThemeBackground,
  setTerminalAppearance,
  setTerminalThemePalette,
} from "./tauri";

import { parseAnyThemeImport } from "./vscodeThemeImport";

import { isPrimaryWindow } from "./windowIdentity";
import { APPEARANCE_SETTINGS_STORAGE_KEY } from "./storageKeys";

let installed = false;
export function isSettingsRuntimeBridgeInstalled() { return installed; }
let lifecycle = 0;
let runtimeGeneration = 0;
let draining = false;
let terminalDrain: Promise<void> = Promise.resolve();
export function _flushSettingsRuntimeBridgeForTest() { return terminalDrain; }
type TerminalUpdate = { generation: number; appearance: "light" | "dark"; palette: ReturnType<typeof resolveActiveTerminalPalette>; paletteKey: string };
let desiredTerminal: TerminalUpdate | null = null;
let backgroundRequest = 0;
let environmentRequest = 0;
let publishedSnapshotKey: string | null = null;

let lastPushedAppearance: "light" | "dark" | null = null;
let lastPushedPaletteKey: string | null = null;
let lastTerminalBackground: string | undefined;
let lastAppliedEnvRevision: number | null = null;
let lastBackgroundKey: string | null | undefined;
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
}

function isDesktopShell() {
  return selectDesktopShell(Boolean((window as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__));
}

function pushTerminalAppearance(settings: AppearanceSettingsState) {
  if (!isDesktopShell() || !isPrimaryWindow()) return;
  const appearance = document.documentElement.dataset.theme === "light" ? "light" : "dark";
  const palette = resolveActiveTerminalPalette(settings);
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

function syncThemeBackground(settings: AppearanceSettingsState) {
  const { doc } = resolveActiveThemeChoice(settings);
  const isSavedOverride = Boolean(doc && settings.customThemes.some((t) => t.id === doc.id));
  const published =
    doc && !isSavedOverride
      ? getPublishedEnvironmentThemes().find((item) => item.doc.id === doc.id && item.hasBackground)
      : undefined;
  const key = published ? `${published.doc.id}:${published.backgroundRevision ?? ""}` : null;
  if (key === lastBackgroundKey) return;
  const request = ++backgroundRequest;
  lastBackgroundKey = key;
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

function coordinate(settings: AppearanceSettingsState) {
  runtimeGeneration++;
  applyAppearanceSettings(settings);
  pushTerminalAppearance(settings);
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
  const handleStorage = (event: StorageEvent) => {
    if (event.key === null || event.key === APPEARANCE_SETTINGS_STORAGE_KEY) coordinate(loadAppearanceSettings());
  };
  const handleVisibility = () => {
    if (document.visibilityState === "visible") refreshEnvironmentThemes();
  };
  window.addEventListener("storage", handleStorage);
  window.addEventListener("focus", refreshEnvironmentThemes);
  document.addEventListener("visibilitychange", handleVisibility);
  window.addEventListener(APPEARANCE_SETTINGS_EVENT, handleAppearanceSettingChange);
  uninstallListeners = () => {
    unsubscribeSystemTheme();
    unsubscribePreview();
    window.removeEventListener("storage", handleStorage);
    window.removeEventListener("focus", refreshEnvironmentThemes);
    document.removeEventListener("visibilitychange", handleVisibility);
    window.removeEventListener(APPEARANCE_SETTINGS_EVENT, handleAppearanceSettingChange);
  };
  refreshEnvironmentThemes();
}
