import { useCallback, useEffect, useState, useSyncExternalStore } from "react";
import { getCurrentWindow } from "@tauri-apps/api/window";

import { applyAppearanceContrast } from "./appearanceContrast";
import { isDesktopShell } from "./clientRuntime";
import { deriveAccentRingHex, parseHexRgb, pickAccessibleForeground, type ThemeMode } from "./contrastAudit";
import { isSettingsRuntimeBridgeInstalled } from "./settingsRuntimeBridge";
import { APPEARANCE_SETTINGS_LEGACY_BACKUP_KEY, APPEARANCE_SETTINGS_STORAGE_KEY } from "./storageKeys";
import { loadRenderMath, PANE_CHAT_RENDER_MATH_STORAGE_KEY } from "./paneChatPreferences";
import { parseLegacyThemeDocument, parseThemeColor, parseThemeDocument, type T3ThemeBridgeDocument, type ThemeDocumentV1, type ThemeValidationError } from "./themeDocument";
import { applyAppThemeCss, clearAppThemeCss } from "./themeCss";
import {
  APP_THEME_VARIABLES,
  getCuratedTheme,
  RESERVED_THEME_IDS,
  resolveDocumentRoles,
  themeColorsToTerminalPalette,
  themeColorsToFerryxTokens,
  themeDefinitionToDocument,
  type TerminalThemePalette,
  type ThemeAppearance,
  type ThemeColorRole,
  type ThemeHalves,
} from "./themePalettes";
import { loadThemeBackgroundUrl, subscribeThemeBackgrounds } from "./themeBackgroundStore";

export type AppearanceTheme = "charcoal" | "dark" | "light" | "system";
export type AppearanceMode = "system" | "light" | "dark";

export const MIN_GLASS_OPACITY = 40;
export const MAX_GLASS_OPACITY = 100;
export const DEFAULT_GLASS_OPACITY = 80;

export const MIN_APPEARANCE_CONTRAST = 50;
export const MAX_APPEARANCE_CONTRAST = 200;
export const DEFAULT_APPEARANCE_CONTRAST = 100;

export type AppearanceSettingsState = {
  theme: AppearanceTheme;
  customThemes: ThemeDocumentV1[];
  activeCustomThemeId: string | null;
  themeHalves?: ThemeHalves;
  glassOpacity?: number;
  appearanceContrast?: number;
  appearanceSource?: "user" | "environment";
  legacyCssDropped?: boolean;
  syncSystemAccent?: boolean;
};

export function appearanceModeOf(theme: AppearanceTheme): AppearanceMode {
  return theme === "charcoal" ? "dark" : theme;
}

function normalizeBoundedInt(raw: unknown, min: number, max: number, fallback: number): number | undefined {
  if (typeof raw !== "number" || !Number.isFinite(raw)) return undefined;
  const clamped = Math.min(max, Math.max(min, Math.round(raw)));
  return clamped === fallback ? undefined : clamped;
}

export type PublishedEnvironmentTheme = {
  doc: ThemeDocumentV1;
  hasBackground: boolean;
  backgroundRevision?: string;
};

export type InvalidAppearanceTheme = { raw: unknown; errors: ThemeValidationError[] };

const APPEARANCE_OWNERSHIP_FIELDS = [
  "theme",
  "activeCustomThemeId",
  "themeHalves",
  "customThemes",
  "glassOpacity",
  "appearanceContrast",
] as const;
export type AppearanceSettingsLoadResult = {
  settings: AppearanceSettingsState;
  invalidThemes: InvalidAppearanceTheme[];
};

export const DEFAULT_APPEARANCE_SETTINGS: AppearanceSettingsState = {
  theme: "charcoal",
  customThemes: [],
  activeCustomThemeId: null,
  syncSystemAccent: false,
};

export const APPEARANCE_SETTINGS_EVENT = "ferryx:appearance-settings";

const THEMES = new Set<AppearanceTheme>(["charcoal", "dark", "light", "system"]);

let publishedEnvironmentThemes: PublishedEnvironmentTheme[] = [];
const environmentThemeListeners = new Set<() => void>();

export function getPublishedEnvironmentThemes(): ReadonlyArray<PublishedEnvironmentTheme> {
  return publishedEnvironmentThemes;
}

export function setPublishedEnvironmentThemes(themes: ReadonlyArray<PublishedEnvironmentTheme>): void {
  publishedEnvironmentThemes = [...themes];
  for (const listener of environmentThemeListeners) listener();
}

export function subscribePublishedEnvironmentThemes(listener: () => void): () => void {
  environmentThemeListeners.add(listener);
  return () => environmentThemeListeners.delete(listener);
}

export function usePublishedEnvironmentThemes(): ReadonlyArray<PublishedEnvironmentTheme> {
  return useSyncExternalStore(
    subscribePublishedEnvironmentThemes,
    getPublishedEnvironmentThemes,
    getPublishedEnvironmentThemes,
  );
}

let draftPreviewDoc: ThemeDocumentV1 | null = null;
let draftPreviewAppearance: ThemeAppearance | null = null;
let draftPreviewBackgroundUrl: string | null = null;
const draftPreviewListeners = new Set<() => void>();
let standaloneAppearanceSubscribers = 0;

export function getThemeDraftPreview(): {
  doc: ThemeDocumentV1;
  appearance: ThemeAppearance;
  backgroundUrl: string | null;
} | null {
  return draftPreviewDoc
    ? {
        doc: draftPreviewDoc,
        appearance: draftPreviewAppearance ?? draftPreviewDoc.appearance,
        backgroundUrl: draftPreviewBackgroundUrl,
      }
    : null;
}

export function setThemeDraftPreview(
  doc: ThemeDocumentV1 | null,
  appearance?: ThemeAppearance,
  backgroundUrl?: string | null,
): void {
  draftPreviewDoc = doc;
  draftPreviewAppearance = doc ? (appearance ?? doc.appearance) : null;
  draftPreviewBackgroundUrl = doc ? (backgroundUrl ?? null) : null;
  for (const listener of draftPreviewListeners) listener();
  if (!isSettingsRuntimeBridgeInstalled() && standaloneAppearanceSubscribers === 0 && typeof document !== "undefined") {
    applyAppearanceSettings(loadAppearanceSettings());
  }
}

export function clearThemeDraftPreview(): void {
  if (!draftPreviewDoc) return;
  setThemeDraftPreview(null);
}

export function subscribeThemeDraftPreview(listener: () => void): () => void {
  draftPreviewListeners.add(listener);
  return () => draftPreviewListeners.delete(listener);
}

function browserStorage(): Storage | null {
  if (typeof window === "undefined") return null;
  try {
    return window.localStorage;
  } catch {
    return null;
  }
}

function normalizeThemeHalves(raw: unknown): ThemeHalves | undefined {
  if (!raw || typeof raw !== "object" || Array.isArray(raw)) return undefined;
  const source = raw as Record<string, unknown>;
  const light = typeof source.light === "string" && source.light.trim() ? source.light.trim() : undefined;
  const dark = typeof source.dark === "string" && source.dark.trim() ? source.dark.trim() : undefined;
  if (!light && !dark) return undefined;
  return { ...(light ? { light } : {}), ...(dark ? { dark } : {}) };
}

function isResolvableThemeId(id: string, customIds: ReadonlySet<string>): boolean {
  return (
    customIds.has(id) ||
    getCuratedTheme(id) !== null ||
    publishedEnvironmentThemes.some((item) => item.doc.id === id)
  );
}

function normalizeAppearanceSettings(value: unknown): AppearanceSettingsLoadResult {
  const source = value && typeof value === "object" && !Array.isArray(value)
    ? value as Record<string, unknown> : {};
  const customThemes: T3ThemeBridgeDocument[] = [];
  let legacyCssDropped = source.legacyCssDropped === true;
  const invalidThemes: InvalidAppearanceTheme[] = [];
  const ids = new Set<string>();
  if (source.customThemes !== undefined && !Array.isArray(source.customThemes)) {
    invalidThemes.push({ raw: source.customThemes, errors: [{ path: "customThemes", message: "Expected a theme document array." }] });
  }
  for (const raw of Array.isArray(source.customThemes) ? source.customThemes : []) {
    // Long legacy ids remain readable after conversion; strict publication still rejects them.
    const canonical = raw && typeof raw === "object" && "appearance" in raw && "colors" in raw;
    const legacy = raw && typeof raw === "object" && "tokens" in raw
      && (!canonical || (typeof raw.id === "string" && raw.id.length > 48));
    const legacyRaw = legacy ? Object.fromEntries(Object.entries(raw).filter(([key]) => !["appearance", "colors", "author", "description"].includes(key))) : raw;
    const longCanonical = canonical && raw && typeof raw === "object" && "id" in raw
      && typeof raw.id === "string" && /^[a-z0-9][a-z0-9-]{48,63}$/.test(raw.id);
    const result = legacy ? parseLegacyThemeDocument(legacyRaw)
      : parseThemeDocument(longCanonical ? { ...raw, id: "migrated-theme", name: "Migrated theme" } : raw);
    if (result.ok && longCanonical && raw && typeof raw === "object" && "id" in raw && "name" in raw) {
      result.doc.id = raw.id as string;
      result.doc.name = raw.name as string;
    }
    if (!result.ok) invalidThemes.push({ raw, errors: result.errors });
    else if (RESERVED_THEME_IDS.has(result.doc.id)) invalidThemes.push({ raw, errors: [{ path: "id", message: "User theme ids must not be reserved." }] });
    else if (ids.has(result.doc.id)) invalidThemes.push({ raw, errors: [{ path: "id", message: "Theme ids must be unique." }] });
    else {
      if (legacy && raw && typeof raw === "object" && "css" in raw
        && (!("cssScope" in raw) || raw.cssScope !== "app")) legacyCssDropped = true;
      ids.add(result.doc.id);
      customThemes.push(result.doc);
    }
  }
  for (const row of Array.isArray(source.invalidThemes) ? source.invalidThemes : []) {
    if (row && typeof row === "object" && Array.isArray(row.errors) && row.errors.length > 0
      && row.errors.every((error: unknown) => error && typeof error === "object"
        && typeof (error as ThemeValidationError).path === "string" && typeof (error as ThemeValidationError).message === "string")) {
      invalidThemes.push({ raw: row.raw, errors: row.errors });
    } else invalidThemes.push({ raw: row, errors: [{ path: "invalidThemes", message: "Malformed saved theme diagnostic." }] });
  }
  const themeHalves = normalizeThemeHalves(source.themeHalves);
  const glassOpacity = normalizeBoundedInt(
    source.glassOpacity,
    MIN_GLASS_OPACITY,
    MAX_GLASS_OPACITY,
    DEFAULT_GLASS_OPACITY,
  );
  const appearanceContrast = normalizeBoundedInt(
    source.appearanceContrast,
    MIN_APPEARANCE_CONTRAST,
    MAX_APPEARANCE_CONTRAST,
    DEFAULT_APPEARANCE_CONTRAST,
  );
  const activeId =
    typeof source.activeCustomThemeId === "string" && isResolvableThemeId(source.activeCustomThemeId, ids)
      ? source.activeCustomThemeId
      : null;
  return { settings: {
    theme: typeof source.theme === "string" && THEMES.has(source.theme as AppearanceTheme)
      ? source.theme as AppearanceTheme
      : DEFAULT_APPEARANCE_SETTINGS.theme,
    customThemes,
    activeCustomThemeId: activeId,
    syncSystemAccent: source.syncSystemAccent === true,
    ...(themeHalves ? { themeHalves } : {}),
    ...(glassOpacity !== undefined ? { glassOpacity } : {}),
    ...(appearanceContrast !== undefined ? { appearanceContrast } : {}),
    ...(source.appearanceSource === "user" || source.appearanceSource === "environment" ? { appearanceSource: source.appearanceSource } : {}),
    ...(legacyCssDropped ? { legacyCssDropped: true } : {}),
  }, invalidThemes };
}

export function loadAppearanceSettings(storage: Storage | null = browserStorage()): AppearanceSettingsState {
  return loadAppearanceSettingsState(storage).settings;
}

export function loadAppearanceSettingsState(storage: Storage | null = browserStorage()): AppearanceSettingsLoadResult {
  const defaults = () => normalizeAppearanceSettings({});
  if (!storage) return defaults();
  let raw: string | null;
  try {
    raw = storage.getItem(APPEARANCE_SETTINGS_STORAGE_KEY);
  } catch (error) {
    return { ...defaults(), invalidThemes: [{ raw: null, errors: [{ path: "$", message: `Could not read appearance storage: ${String(error)}` }] }] };
  }
  if (raw === null) return defaults();
  let parsed: unknown;
  try {
    parsed = JSON.parse(raw);
  } catch {
    return { ...defaults(), invalidThemes: [{ raw, errors: [{ path: "$", message: "Stored appearance settings are not valid JSON." }] }] };
  }
  if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) {
    return { ...defaults(), invalidThemes: [{ raw: parsed, errors: [{ path: "$", message: "Expected a stored appearance settings object." }] }] };
  }
  loadRenderMath(storage);
  const result = normalizeAppearanceSettings(parsed);
  const source = parsed as Record<string, unknown>;
  const persisted = appearanceStoragePayload(result);
  let mathMigrated = true;
  try {
    mathMigrated = typeof source.renderMath !== "boolean" || storage.getItem(PANE_CHAT_RENDER_MATH_STORAGE_KEY) !== null;
  } catch (error) {
    console.warn("Ferryx could not verify chat math migration", error);
    mathMigrated = false;
  }
  if (mathMigrated && JSON.stringify(parsed) !== JSON.stringify(persisted)) {
    persistAppearanceSettings(storage, raw, persisted);
  }
  return result;
}

function appearanceStoragePayload(result: AppearanceSettingsLoadResult) {
  return { ...result.settings, invalidThemes: result.invalidThemes };
}

function persistAppearanceSettings(storage: Storage | null, raw: string | null, payload: unknown): void {
  try {
    if (raw !== null && storage?.getItem(APPEARANCE_SETTINGS_LEGACY_BACKUP_KEY) === null) {
      storage.setItem(APPEARANCE_SETTINGS_LEGACY_BACKUP_KEY, raw);
    }
    storage?.setItem(APPEARANCE_SETTINGS_STORAGE_KEY, JSON.stringify(payload));
  } catch (error) {
    console.warn("Ferryx could not persist appearance settings", error);
  }
}

export function saveAppearanceSettings(
  patch: Partial<AppearanceSettingsState>,
  storage: Storage | null = browserStorage(),
  options: { source?: "user" | "environment" } = {},
): AppearanceSettingsState {
  const loaded = loadAppearanceSettingsState(storage);
  // Metadata-only patches (e.g. dismissing `legacyCssDropped`) keep the current owner so
  // environment/CLI theme defaults keep following.
  const claimsAppearance = APPEARANCE_OWNERSHIP_FIELDS.some((field) => field in patch);
  const appearanceSource = options.source ?? (claimsAppearance ? "user" : loaded.settings.appearanceSource);
  const merged = { ...loaded.settings, ...patch, appearanceSource, invalidThemes: loaded.invalidThemes };
  if ("themeHalves" in patch && patch.themeHalves === undefined) {
    delete merged.themeHalves;
  }
  const normalized = normalizeAppearanceSettings(merged);
  const next = normalized.settings;
  try {
    persistAppearanceSettings(storage, storage?.getItem(APPEARANCE_SETTINGS_STORAGE_KEY) ?? null,
      appearanceStoragePayload(normalized));
  } catch (error) { console.warn("Ferryx could not read appearance storage before saving", error); }
  if (typeof window !== "undefined") {
    window.dispatchEvent(new CustomEvent<AppearanceSettingsState>(APPEARANCE_SETTINGS_EVENT, { detail: next }));
  }
  return next;
}

export function resetAppearanceSettings(storage: Storage | null = browserStorage()): AppearanceSettingsState {
  try {
    storage?.removeItem(APPEARANCE_SETTINGS_STORAGE_KEY);
  } catch (error) {
    console.warn("Ferryx could not reset appearance settings", error);
  }
  const next = normalizeAppearanceSettings({}).settings;
  if (typeof window !== "undefined") {
    window.dispatchEvent(new CustomEvent<AppearanceSettingsState>(APPEARANCE_SETTINGS_EVENT, { detail: next }));
  }
  return next;
}

const LIGHT_QUERY = "(prefers-color-scheme: light)";

let nativeOsTheme: "light" | "dark" | null = null;

export function _resetNativeOsThemeForTest() {
  nativeOsTheme = null;
  draftPreviewDoc = null;
  draftPreviewAppearance = null;
  draftPreviewBackgroundUrl = null;
  publishedEnvironmentThemes = [];
}

export function prefersLightColorScheme(): boolean {
  if (nativeOsTheme) return nativeOsTheme === "light";
  return typeof window !== "undefined"
    && typeof window.matchMedia === "function"
    && window.matchMedia(LIGHT_QUERY).matches;
}

function hasDesktopShell(): boolean {
  return typeof window !== "undefined"
    && isDesktopShell(Boolean((window as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__));
}

export function subscribeSystemColorScheme(onChange: () => void): () => void {
  if (typeof window === "undefined") return () => {};
  const media = typeof window.matchMedia === "function" ? window.matchMedia(LIGHT_QUERY) : null;
  const handleMedia = () => {
    nativeOsTheme = null;
    onChange();
  };
  media?.addEventListener?.("change", handleMedia);

  let active = true;
  let unlistenNative: (() => void) | null = null;
  if (hasDesktopShell()) {
    try {
      const win = getCurrentWindow();
      if (typeof win?.onThemeChanged === "function") void win
        .onThemeChanged((event) => {
          if (event.payload !== "light" && event.payload !== "dark") return;
          nativeOsTheme = event.payload;
          onChange();
        })
        .then(
          (unlisten) => {
            if (active) unlistenNative = unlisten;
            else unlisten();
          },
          (error: unknown) => console.warn("Ferryx could not follow the OS theme event", error),
        );
    } catch (error) {
      console.warn("Ferryx could not follow the OS theme event", error);
    }
  }

  return () => {
    active = false;
    media?.removeEventListener?.("change", handleMedia);
    unlistenNative?.();
    unlistenNative = null;
  };
}

function resolvedTheme(theme: AppearanceTheme): Exclude<AppearanceTheme, "system"> {
  if (theme !== "system") return theme;
  return prefersLightColorScheme() ? "light" : "dark";
}

export function resolveTerminalAppearance(theme: AppearanceTheme, prefersLight: boolean): "light" | "dark" {
  if (theme === "light") return "light";
  if (theme === "system") return prefersLight ? "light" : "dark";
  return "dark";
}

export function resolveThemeDocumentById(
  id: string | null | undefined,
  customThemes: ReadonlyArray<ThemeDocumentV1>,
): ThemeDocumentV1 | null {
  if (!id) return null;
  // Built-ins and curated documents own their ids, even for unnormalized callers.
  const curated = getCuratedTheme(id);
  if (curated) return themeDefinitionToDocument(curated);
  if (RESERVED_THEME_IDS.has(id)) return null;
  const published = publishedEnvironmentThemes.find((item) => item.doc.id === id);
  if (published) return published.doc;
  return customThemes.find((doc) => doc.id === id) ?? null;
}

export function resolveActiveThemeChoice(settings: AppearanceSettingsState): {
  doc: ThemeDocumentV1 | null;
  appearance: ThemeAppearance;
  effectiveTheme: Exclude<AppearanceTheme, "system">;
} {
  if (draftPreviewDoc) {
    const appearance = draftPreviewAppearance ?? draftPreviewDoc.appearance;
    return { doc: draftPreviewDoc, appearance, effectiveTheme: appearance };
  }
  const baseResolved = resolvedTheme(settings.theme);
  const targetAppearance: ThemeAppearance = baseResolved === "light" ? "light" : "dark";

  if (settings.themeHalves) {
    const halfId = settings.themeHalves[targetAppearance];
    if (halfId) {
      if (halfId === "charcoal" || halfId === "dark" || halfId === "light") {
        return { doc: null, appearance: halfId === "light" ? "light" : "dark", effectiveTheme: halfId };
      }
      const halfDoc = resolveThemeDocumentById(halfId, settings.customThemes);
      if (halfDoc) {
        const hasTarget = halfDoc.appearance === targetAppearance || Boolean(halfDoc.variants?.[targetAppearance]);
        const finalAppearance = hasTarget ? targetAppearance : halfDoc.appearance;
        return { doc: halfDoc, appearance: finalAppearance, effectiveTheme: finalAppearance };
      }
    }
  }

  const activeDoc = resolveThemeDocumentById(settings.activeCustomThemeId, settings.customThemes);
  if (activeDoc) {
    const effectiveAppearance =
      activeDoc.variants?.[targetAppearance]
        ? targetAppearance
        : activeDoc.appearance;
    return { doc: activeDoc, appearance: effectiveAppearance, effectiveTheme: effectiveAppearance };
  }

  return { doc: null, appearance: targetAppearance, effectiveTheme: baseResolved };
}

export function resolveActiveTerminalPalette(settings: AppearanceSettingsState): TerminalThemePalette | null {
  const { doc, appearance } = resolveActiveThemeChoice(settings);
  if (!doc) return null;

  const roles = resolveDocumentRoles(doc, appearance);
  return themeColorsToTerminalPalette(roles);
}

type AppliedCustomAppearance = {
  originalProperties: Map<string, { value: string; priority: string }>;
  styles: HTMLStyleElement[];
};
const appliedCustomAppearance = new WeakMap<HTMLElement, AppliedCustomAppearance>();

function clearCustomAppearance(root: HTMLElement) {
  clearAppThemeCss(root.ownerDocument);
  const previous = appliedCustomAppearance.get(root);
  if (!previous) return;
  for (const [token, original] of previous.originalProperties) {
    if (original.value) root.style.setProperty(token, original.value, original.priority);
    else root.style.removeProperty(token);
  }
  for (const style of previous.styles) style.remove();
  delete root.dataset.customTheme;
  delete root.dataset.themeId;
  appliedCustomAppearance.delete(root);
}

export function applyThemeBackgroundUrl(
  url: string | null,
  root: HTMLElement | null = typeof document !== "undefined" ? document.documentElement : null,
): void {
  if (!root) return;
  if (!url) {
    root.style.removeProperty("--theme-background-image");
  } else {
    root.style.setProperty("--theme-background-image", `url("${url.replace(/"/g, '\\"')}")`);
  }
}

const SYSTEM_ACCENT_PROPERTIES = [
  "--primary",
  "--primary-rgb",
  "--primary-foreground",
  "--primary-foreground-rgb",
  "--ring",
  "--ring-rgb",
  "--sidebar-primary",
  "--sidebar-primary-rgb",
  "--sidebar-primary-foreground",
  "--sidebar-primary-foreground-rgb",
] as const;

const appliedSystemAccentRoots = new WeakSet<HTMLElement>();

function formatNormalizedHex(rgb: [number, number, number]): string {
  return `#${rgb.map((channel) => channel.toString(16).padStart(2, "0")).join("")}`;
}

export function applyResolvedSystemAccent(
  hex: string | null,
  theme: ThemeMode,
  root: HTMLElement | null = typeof document !== "undefined" ? document.documentElement : null,
): boolean {
  if (!root) return false;
  const rgb = hex ? parseHexRgb(hex) : null;
  if (!rgb) {
    if (!appliedSystemAccentRoots.has(root)) return false;
    for (const property of SYSTEM_ACCENT_PROPERTIES) {
      root.style.removeProperty(property);
    }
    appliedSystemAccentRoots.delete(root);
    return false;
  }
  const normalizedHex = formatNormalizedHex(rgb);
  const fg = pickAccessibleForeground(normalizedHex);
  const fgRgb = parseHexRgb(fg) ?? [250, 250, 250];
  const ring = deriveAccentRingHex(normalizedHex, theme);
  const ringRgb = parseHexRgb(ring) ?? rgb;

  root.style.setProperty("--primary", normalizedHex);
  root.style.setProperty("--primary-rgb", rgb.join(" "));
  root.style.setProperty("--primary-foreground", fg);
  root.style.setProperty("--primary-foreground-rgb", fgRgb.join(" "));
  root.style.setProperty("--ring", ring);
  root.style.setProperty("--ring-rgb", ringRgb.join(" "));
  root.style.setProperty("--sidebar-primary", normalizedHex);
  root.style.setProperty("--sidebar-primary-rgb", rgb.join(" "));
  root.style.setProperty("--sidebar-primary-foreground", fg);
  root.style.setProperty("--sidebar-primary-foreground-rgb", fgRgb.join(" "));
  appliedSystemAccentRoots.add(root);
  return true;
}

export function applyAppearanceSettings(
  settings: AppearanceSettingsState,
  root: HTMLElement | null = typeof document !== "undefined" ? document.documentElement : null,
) {
  if (!root) return;
  const choice = resolveActiveThemeChoice(settings);
  const candidate = choice.doc;
  const parsed = candidate ? parseThemeDocument(candidate) : null;
  const activeTheme = parsed?.ok ? parsed.doc : candidate && candidate.id.length > 48 ? candidate : null;
  const errors: ThemeValidationError[] = parsed && !parsed.ok && !activeTheme ? parsed.errors : [];
  const scopeId = activeTheme?.id ?? "custom-css";
  clearCustomAppearance(root);
  const fallbackTheme = choice.doc ? resolvedTheme(settings.theme) : choice.effectiveTheme;
  // The OS accent overwrites theme tokens inline. Drop it before the theme records what it replaces;
  // the settings bridge puts a current accent back on top.
  applyResolvedSystemAccent(null, fallbackTheme, root);
  const activeAppearance: ThemeAppearance | null = activeTheme
    ? (choice.appearance !== activeTheme.appearance && activeTheme.variants?.[choice.appearance]
        ? choice.appearance
        : activeTheme.appearance)
    : null;
  const theme = activeAppearance ?? fallbackTheme;
  const isLight = theme === "light";
  root.dataset.theme = theme;
  root.dataset.themePreference = settings.theme;
  delete root.dataset.accent;
  delete root.dataset.density;
  root.style.colorScheme = isLight ? "light" : "dark";
  root.classList.toggle("dark", !isLight);

  const glassOpacity = settings.glassOpacity ?? DEFAULT_GLASS_OPACITY;
  const contrast = settings.appearanceContrast ?? DEFAULT_APPEARANCE_CONTRAST;
  root.style.setProperty("--glass-opacity", `${glassOpacity}%`);
  root.style.setProperty("--glass-blur", isLight ? "12px" : "16px");
  root.style.setProperty("--glass-saturation", isLight ? "1.14" : "1.08");
  root.style.setProperty("--appearance-contrast-base", `${Math.min(contrast, 100)}%`);
  root.style.setProperty("--appearance-contrast-boost", `${Math.max(contrast - 100, 0)}%`);
  root.style.setProperty("--appearance-contrast-border-boost", `${Math.max(contrast - 100, 0) / 4}%`);
  root.style.setProperty("--appearance-contrast-target", isLight ? "black" : "white");

  const resolvedRoles = activeTheme && activeAppearance
    ? resolveDocumentRoles(activeTheme, activeAppearance) : null;
  const activeTokens = resolvedRoles ? themeColorsToFerryxTokens(resolvedRoles) : {};

  if (activeTheme && resolvedRoles) {
    const applied: AppliedCustomAppearance = { originalProperties: new Map(), styles: [] };
    appliedCustomAppearance.set(root, applied);
    root.dataset.customTheme = scopeId;
    root.dataset.themeId = draftPreviewDoc ? "__preview" : scopeId;
    const remoteRootDecls: string[] = [];

    const setTrackedProperty = (name: string, resolved: string) => {
      if (!applied.originalProperties.has(name)) {
        applied.originalProperties.set(name, {
          value: root.style.getPropertyValue(name),
          priority: root.style.getPropertyPriority(name),
        });
      }
      root.style.setProperty(name, resolved);
      remoteRootDecls.push(`${name}: ${resolved};`);
    };

    for (const [token, value] of Object.entries(activeTokens)) {
      const color = parseThemeColor(value);
      if (!color) continue;
      setTrackedProperty(token, value);
      setTrackedProperty(`${token}-rgb`, color.slice(0, 3).join(" "));
      setTrackedProperty(`${token}-alpha`, String(Number(color[3].toFixed(4))));
    }

    for (const [role, variable] of Object.entries(APP_THEME_VARIABLES) as Array<[ThemeColorRole, string]>) {
      const value = resolvedRoles[role];
      if (value) setTrackedProperty(variable, value);
    }

    if (remoteRootDecls.length > 0) {
      const mirrorStyle = root.ownerDocument.createElement("style");
      mirrorStyle.dataset.customThemeRemoteMirror = scopeId;
      mirrorStyle.textContent = `:root[data-custom-theme="${scopeId}"] .remote-app-root { ${remoteRootDecls.join(" ")} }`;
      (root.ownerDocument.head ?? root).appendChild(mirrorStyle);
      applied.styles.push(mirrorStyle);
    }

    if (activeTheme.css) {
      applyAppThemeCss(activeTheme.css, root.ownerDocument);
    }
  }
  applyAppearanceContrast(root, contrast, isLight);

  if (draftPreviewDoc) {
    applyThemeBackgroundUrl(draftPreviewBackgroundUrl, root);
  }
  return { errors };
}

export function useAppearanceSettings() {
  const [loaded, setLoaded] = useState<AppearanceSettingsLoadResult>(loadAppearanceSettingsState);
  const settings = loaded.settings;

  useEffect(() => {
    const sync = () => setLoaded(loadAppearanceSettingsState());
    const storage = (event: StorageEvent) => {
      if (event.key === APPEARANCE_SETTINGS_STORAGE_KEY || event.key === null) setLoaded(loadAppearanceSettingsState());
    };
    window.addEventListener(APPEARANCE_SETTINGS_EVENT, sync);
    window.addEventListener("storage", storage);
    const unsubEnv = subscribePublishedEnvironmentThemes(sync);
    return () => {
      window.removeEventListener(APPEARANCE_SETTINGS_EVENT, sync);
      window.removeEventListener("storage", storage);
      unsubEnv();
    };
  }, []);

  const updateSettings = useCallback((patch: Parameters<typeof saveAppearanceSettings>[0]) => {
    const next = saveAppearanceSettings(patch);
    setLoaded({ ...loadAppearanceSettingsState(), settings: next });
    return next;
  }, []);

  const resetSettings = useCallback(() => {
    clearThemeDraftPreview();
    const next = resetAppearanceSettings();
    setLoaded({ ...loadAppearanceSettingsState(), settings: next });
    return next;
  }, []);

  return { settings, invalidThemes: loaded.invalidThemes, updateSettings, resetSettings };
}

export function useApplyAppearanceSettings() {
  const { settings } = useAppearanceSettings();
  const envThemes = usePublishedEnvironmentThemes();

  useEffect(() => {
    if (isSettingsRuntimeBridgeInstalled()) return;
    let requestSeq = 0;
    const apply = () => {
      if (isSettingsRuntimeBridgeInstalled()) return;
      applyAppearanceSettings(settings);
      const preview = getThemeDraftPreview();
      if (preview) {
        applyThemeBackgroundUrl(preview.backgroundUrl);
        return;
      }
      const { doc } = resolveActiveThemeChoice(settings);
      const seq = ++requestSeq;
      if (!doc) {
        applyThemeBackgroundUrl(null);
        return;
      }
      void loadThemeBackgroundUrl(doc.id).then((url) => {
        if (seq !== requestSeq || isSettingsRuntimeBridgeInstalled()) return;
        applyThemeBackgroundUrl(url);
      });
    };
    apply();
    standaloneAppearanceSubscribers++;
    const unsubscribePreview = subscribeThemeDraftPreview(apply);
    const unsubscribeBackgrounds = subscribeThemeBackgrounds(apply);
    const unsubscribeSystem = settings.theme === "system" ? subscribeSystemColorScheme(apply) : () => {};
    return () => {
      requestSeq++;
      standaloneAppearanceSubscribers--;
      unsubscribePreview();
      unsubscribeBackgrounds();
      unsubscribeSystem();
    };
  }, [settings, envThemes]);

  return settings;
}

export function useResolvedTheme(theme?: AppearanceTheme): ThemeAppearance {
  const { settings } = useAppearanceSettings();
  const [, refresh] = useState(0);

  useEffect(() => {
    const sync = () => refresh(value => value + 1);
    const unsubPreview = subscribeThemeDraftPreview(sync);
    const unsubSystem = subscribeSystemColorScheme(sync);
    return () => {
      unsubPreview();
      unsubSystem();
    };
  }, []);

  // An explicit preference remains supported; documents and previews still win.
  return resolveActiveThemeChoice(theme === undefined ? settings : { ...settings, theme }).appearance;
}
