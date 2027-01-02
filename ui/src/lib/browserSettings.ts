import { useCallback, useEffect, useState } from "react";

import {
  BROWSER_EXTERNAL_CHROME_ENABLED_STORAGE_KEY,
  BROWSER_EXTERNAL_CHROME_PORT_STORAGE_KEY,
  BROWSER_HISTORY_ENABLED_STORAGE_KEY,
  BROWSER_SETTINGS_STORAGE_KEY,
} from "./storageKeys";

export type BrowserSearchEngine = "duckduckgo" | "google" | "bing" | "brave";
export type RemoteLocalhostAction = "remote-browser" | "port-forward" | "ask";

export type BrowserProfile = {
  id: string;
  name: string;
};

export type BrowserSettingsState = {
  homePage: string;
  searchEngine: BrowserSearchEngine;
  defaultZoom: number;
  restoreTabsOnLaunch: boolean;
  rememberBrowsingHistory: boolean;
  openLinksInBuiltInBrowser: boolean;
  linkClickTarget: "builtin" | "external";
  modifierClickTarget: "builtin" | "external";
  shiftOpensSystemBrowser: boolean;
  showTerminalLinkActions: boolean;
  remoteLocalhostAction: RemoteLocalhostAction;
  localhostWorktreeLabels: boolean;
  /** Ask where to save each download instead of saving it to the download folder. */
  askWhereToSave: boolean;
  profiles: BrowserProfile[];
  defaultProfileId: string;
  /** Opt-in: ask the search engine for suggestions as the user types (sends typed text). */
  searchSuggestions: boolean;
  showBookmarkBar: boolean;
  /** Opt-in: attach to a local external Chrome instance over loopback CDP (127.0.0.1 only). */
  externalChromeEnabled: boolean;
  /** Loopback port for the opt-in external Chrome CDP bridge (default 9222). */
  externalChromePort: number;
};

export const DEFAULT_EXTERNAL_CHROME_PORT = 9222;

export function normalizeExternalChromePort(value: unknown): number {
  const numeric = typeof value === "number"
    ? value
    : typeof value === "string" && /^\d+$/.test(value.trim())
      ? Number(value.trim())
      : NaN;
  if (!Number.isInteger(numeric) || numeric < 1 || numeric > 65535) {
    return DEFAULT_EXTERNAL_CHROME_PORT;
  }
  return numeric;
}

/** Strict 127.0.0.1 loopback validation mirroring Rust's external_chrome bridge. */
export function isLoopbackChromeEndpoint(rawUrl: string): boolean {
  try {
    const parsed = new URL(rawUrl.trim());
    if (parsed.protocol !== "http:" && parsed.protocol !== "ws:") return false;
    if (parsed.username || parsed.password) return false;
    if (parsed.hostname !== "127.0.0.1") return false;
    const port = Number(parsed.port);
    return Number.isInteger(port) && port >= 1 && port <= 65535;
  } catch {
    return false;
  }
}

export const DEFAULT_BROWSER_PROFILE: BrowserProfile = { id: "default", name: "Default" };
export const PRIVATE_BROWSER_PROFILE: BrowserProfile = { id: "private", name: "Private" };
const BUILT_IN_BROWSER_PROFILE_IDS = new Set([DEFAULT_BROWSER_PROFILE.id, PRIVATE_BROWSER_PROFILE.id]);

export const DEFAULT_BROWSER_SETTINGS: BrowserSettingsState = {
  homePage: "",
  searchEngine: "duckduckgo",
  defaultZoom: 100,
  restoreTabsOnLaunch: true,
  rememberBrowsingHistory: true,
  openLinksInBuiltInBrowser: true,
  linkClickTarget: "builtin",
  modifierClickTarget: "builtin",
  shiftOpensSystemBrowser: true,
  showTerminalLinkActions: true,
  remoteLocalhostAction: "remote-browser",
  localhostWorktreeLabels: true,
  askWhereToSave: false,
  profiles: [DEFAULT_BROWSER_PROFILE, PRIVATE_BROWSER_PROFILE],
  defaultProfileId: DEFAULT_BROWSER_PROFILE.id,
  searchSuggestions: false,
  showBookmarkBar: true,
  externalChromeEnabled: false,
  externalChromePort: DEFAULT_EXTERNAL_CHROME_PORT,
};

export const BROWSER_SETTINGS_EVENT = "ferryx:browser-settings";

const SEARCH_ENGINES = new Set<BrowserSearchEngine>(["duckduckgo", "google", "bing", "brave"]);
const REMOTE_LOCALHOST_ACTIONS = new Set<RemoteLocalhostAction>(["remote-browser", "port-forward", "ask"]);
export const BROWSER_ZOOM_LEVELS = [75, 80, 90, 100, 110, 125, 150, 175, 200] as const;
const ZOOM_LEVELS = new Set<number>(BROWSER_ZOOM_LEVELS);
const PROFILE_ID_PATTERN = /^[A-Za-z0-9][A-Za-z0-9._:-]{0,127}$/;

export type RegistryProfileMutationHandler = (
  previous: readonly BrowserProfile[],
  next: readonly BrowserProfile[],
) => void;

let registryProfiles: BrowserProfile[] | null = null;
let registryProfileMutationHandler: RegistryProfileMutationHandler | null = null;

function mergeRegistryProfiles(list: readonly BrowserProfile[]): BrowserProfile[] {
  const defaultEntry = list.find((profile) => profile.id === DEFAULT_BROWSER_PROFILE.id);
  const normalized: BrowserProfile[] = [
    defaultEntry ? { id: DEFAULT_BROWSER_PROFILE.id, name: defaultEntry.name } : DEFAULT_BROWSER_PROFILE,
    PRIVATE_BROWSER_PROFILE,
  ];
  const seen = new Set(normalized.map((profile) => profile.id));
  for (const candidate of list) {
    const profile = normalizeProfile(candidate);
    if (!profile || seen.has(profile.id)) continue;
    seen.add(profile.id);
    normalized.push(profile);
  }
  return normalized;
}

/**
 * Feeds shared profiles from the daemon browser registry into `loadBrowserSettings` /
 * `useBrowserSettings`. Passing `null` restores legacy `ferryx.settings.browser` storage
 * (older daemon without `browserRegistryV1`).
 */
export function setRegistryProfiles(profiles: readonly BrowserProfile[] | null): void {
  const next = profiles === null ? null : mergeRegistryProfiles(profiles);
  if (JSON.stringify(registryProfiles) === JSON.stringify(next)) return;
  registryProfiles = next;
  if (typeof window !== "undefined") {
    window.dispatchEvent(new CustomEvent<BrowserSettingsState>(BROWSER_SETTINGS_EVENT, { detail: loadBrowserSettings() }));
  }
}

/** Returns whether profiles are currently backed by the daemon browser registry. */
export function areBrowserProfilesRegistryBacked(): boolean {
  return registryProfiles !== null;
}

/** Registers the handler that routes `saveBrowserSettings({ profiles })` writes to the registry. */
export function setRegistryProfileMutationHandler(handler: RegistryProfileMutationHandler | null): void {
  registryProfileMutationHandler = handler;
}

/**
 * Removes legacy `profiles` from `ferryx.settings.browser` after one-time import into the
 * daemon registry so profiles live only in the registry while keeping all other settings intact.
 */
export function stripProfilesFromBrowserSettingsStorage(
  storage: Storage | null = browserStorage(),
): void {
  if (!storage) return;
  try {
    const raw = storage.getItem(BROWSER_SETTINGS_STORAGE_KEY);
    if (!raw) return;
    const parsed = JSON.parse(raw);
    if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) return;
    if (!("profiles" in parsed)) return;
    const rest: Record<string, unknown> = { ...(parsed as Record<string, unknown>) };
    delete rest.profiles;
    storage.setItem(BROWSER_SETTINGS_STORAGE_KEY, JSON.stringify(rest));
  } catch {
    // ignore storage failures
  }
}

/** Reads legacy profiles directly from `ferryx.settings.browser` (used only by one-time import). */
export function readLegacyBrowserProfilesFromStorage(
  storage: Storage | null = browserStorage(),
): BrowserProfile[] {
  if (!storage) return [DEFAULT_BROWSER_PROFILE, PRIVATE_BROWSER_PROFILE];
  try {
    const raw = storage.getItem(BROWSER_SETTINGS_STORAGE_KEY);
    if (!raw) return [DEFAULT_BROWSER_PROFILE, PRIVATE_BROWSER_PROFILE];
    const parsed = JSON.parse(raw) as Partial<BrowserSettingsState> | null;
    return normalizeProfiles(parsed?.profiles);
  } catch {
    return [DEFAULT_BROWSER_PROFILE, PRIVATE_BROWSER_PROFILE];
  }
}

function browserStorage(): Storage | null {
  if (typeof window === "undefined") return null;
  try {
    return window.localStorage;
  } catch {
    return null;
  }
}

function normalizeProfile(input: unknown): BrowserProfile | null {
  if (!input || typeof input !== "object") return null;
  const source = input as Partial<BrowserProfile>;
  const id = typeof source.id === "string" ? source.id.trim() : "";
  const name = typeof source.name === "string" ? source.name.trim() : "";
  if (!PROFILE_ID_PATTERN.test(id) || !name) return null;
  return { id, name: name.slice(0, 80) };
}

function normalizeProfiles(value: unknown): BrowserProfile[] {
  const normalized: BrowserProfile[] = [DEFAULT_BROWSER_PROFILE, PRIVATE_BROWSER_PROFILE];
  const seen = new Set(normalized.map((profile) => profile.id));
  if (Array.isArray(value)) {
    for (const candidate of value) {
      const profile = normalizeProfile(candidate);
      if (!profile || seen.has(profile.id)) continue;
      seen.add(profile.id);
      normalized.push(profile);
    }
  }
  return normalized;
}

export function isBuiltInBrowserProfileId(profileId: string): boolean {
  return BUILT_IN_BROWSER_PROFILE_IDS.has(profileId);
}

// Ferryx browser tabs always use Chromium (CEF) across macOS, Windows, and Linux, so named
// profiles are unconditionally supported on every platform.
let chromiumEngineAvailable = false;

export function setChromiumEngineAvailable(available: boolean): void {
  if (chromiumEngineAvailable === available) return;
  chromiumEngineAvailable = available;
  if (typeof window !== "undefined") {
    window.dispatchEvent(new CustomEvent<BrowserSettingsState>(BROWSER_SETTINGS_EVENT, { detail: loadBrowserSettings() }));
  }
}

export function browserNamedProfilesSupported(): boolean {
  return true;
}

export function supportedBrowserProfiles(
  settings: BrowserSettingsState = loadBrowserSettings(),
): BrowserProfile[] {
  return settings.profiles;
}

export function resolveSupportedBrowserProfileId(
  requestedProfileId: string | null | undefined,
  settings: BrowserSettingsState = loadBrowserSettings(),
): string {
  const supported = supportedBrowserProfiles(settings);
  const requested = requestedProfileId?.trim() || settings.defaultProfileId;
  if (supported.some((profile) => profile.id === requested)) return requested;
  return DEFAULT_BROWSER_PROFILE.id;
}

export function normalizeHomePageInput(input: string): string {
  const trimmed = input.trim();
  if (!trimmed) return "";
  if (/\s/.test(trimmed)) throw new Error("Home page must be a URL without spaces.");
  const localhostInput = /^(?:localhost|127\.0\.0\.1)(?::\d+)?(?:\/|$)/i.test(trimmed);
  if (!localhostInput && /^[A-Za-z][A-Za-z0-9+.-]*:/.test(trimmed) && !/^https?:\/\//i.test(trimmed)) {
    throw new Error("Home page must use http:// or https://.");
  }

  const withScheme = /^(?:https?):\/\//i.test(trimmed)
    ? trimmed
    : localhostInput
      ? `http://${trimmed}`
      : `https://${trimmed}`;

  let parsed: URL;
  try {
    parsed = new URL(withScheme);
  } catch {
    throw new Error("Enter a valid http(s) URL.");
  }
  if (parsed.protocol !== "http:" && parsed.protocol !== "https:") {
    throw new Error("Home page must use http:// or https://.");
  }
  return parsed.toString();
}

export function normalizeBrowserSettings(value: unknown): BrowserSettingsState {
  const source = value && typeof value === "object" ? (value as Partial<BrowserSettingsState>) : {};
  const zoom = typeof source.defaultZoom === "number" && Number.isFinite(source.defaultZoom)
    ? Math.round(source.defaultZoom)
    : DEFAULT_BROWSER_SETTINGS.defaultZoom;
  const profiles = normalizeProfiles(source.profiles);
  const profileIds = new Set(profiles.map((profile) => profile.id));
  const requestedDefault = typeof source.defaultProfileId === "string" ? source.defaultProfileId : "";
  let homePage = DEFAULT_BROWSER_SETTINGS.homePage;
  if (typeof source.homePage === "string") {
    try {
      homePage = normalizeHomePageInput(source.homePage);
    } catch {
      homePage = DEFAULT_BROWSER_SETTINGS.homePage;
    }
  }

  return {
    homePage,
    searchEngine: typeof source.searchEngine === "string" && SEARCH_ENGINES.has(source.searchEngine as BrowserSearchEngine)
      ? (source.searchEngine as BrowserSearchEngine)
      : DEFAULT_BROWSER_SETTINGS.searchEngine,
    defaultZoom: ZOOM_LEVELS.has(zoom) ? zoom : DEFAULT_BROWSER_SETTINGS.defaultZoom,
    restoreTabsOnLaunch: typeof source.restoreTabsOnLaunch === "boolean"
      ? source.restoreTabsOnLaunch
      : DEFAULT_BROWSER_SETTINGS.restoreTabsOnLaunch,
    rememberBrowsingHistory: typeof source.rememberBrowsingHistory === "boolean"
      ? source.rememberBrowsingHistory
      : DEFAULT_BROWSER_SETTINGS.rememberBrowsingHistory,
    openLinksInBuiltInBrowser: typeof source.openLinksInBuiltInBrowser === "boolean"
      ? source.openLinksInBuiltInBrowser
      : DEFAULT_BROWSER_SETTINGS.openLinksInBuiltInBrowser,
    linkClickTarget: source.linkClickTarget === "external" || source.linkClickTarget === "builtin"
      ? source.linkClickTarget
      : (typeof source.openLinksInBuiltInBrowser === "boolean"
        ? (source.openLinksInBuiltInBrowser ? "builtin" : "external")
        : DEFAULT_BROWSER_SETTINGS.linkClickTarget),
    modifierClickTarget: source.modifierClickTarget === "builtin" || source.modifierClickTarget === "external"
      ? source.modifierClickTarget
      : DEFAULT_BROWSER_SETTINGS.modifierClickTarget,
    shiftOpensSystemBrowser: typeof source.shiftOpensSystemBrowser === "boolean"
      ? source.shiftOpensSystemBrowser
      : DEFAULT_BROWSER_SETTINGS.shiftOpensSystemBrowser,
    showTerminalLinkActions: typeof source.showTerminalLinkActions === "boolean"
      ? source.showTerminalLinkActions
      : DEFAULT_BROWSER_SETTINGS.showTerminalLinkActions,
    remoteLocalhostAction:
      typeof source.remoteLocalhostAction === "string"
      && REMOTE_LOCALHOST_ACTIONS.has(source.remoteLocalhostAction as RemoteLocalhostAction)
        ? (source.remoteLocalhostAction as RemoteLocalhostAction)
        : DEFAULT_BROWSER_SETTINGS.remoteLocalhostAction,
    localhostWorktreeLabels: typeof source.localhostWorktreeLabels === "boolean"
      ? source.localhostWorktreeLabels
      : DEFAULT_BROWSER_SETTINGS.localhostWorktreeLabels,
    askWhereToSave: typeof source.askWhereToSave === "boolean"
      ? source.askWhereToSave
      : DEFAULT_BROWSER_SETTINGS.askWhereToSave,
    profiles,
    defaultProfileId: profileIds.has(requestedDefault) ? requestedDefault : DEFAULT_BROWSER_PROFILE.id,
    searchSuggestions: typeof source.searchSuggestions === "boolean"
      ? source.searchSuggestions
      : DEFAULT_BROWSER_SETTINGS.searchSuggestions,
    showBookmarkBar: typeof source.showBookmarkBar === "boolean"
      ? source.showBookmarkBar
      : DEFAULT_BROWSER_SETTINGS.showBookmarkBar,
    externalChromeEnabled: typeof source.externalChromeEnabled === "boolean"
      ? source.externalChromeEnabled
      : DEFAULT_BROWSER_SETTINGS.externalChromeEnabled,
    externalChromePort: normalizeExternalChromePort(source.externalChromePort),
  };
}

function settingsForPersistence(settings: BrowserSettingsState): Partial<BrowserSettingsState> {
  const persisted: Partial<BrowserSettingsState> = {};
  const scalarKeys: Array<
    Exclude<
      keyof BrowserSettingsState,
      "profiles" | "rememberBrowsingHistory" | "externalChromeEnabled" | "externalChromePort"
    >
  > = [
    "homePage",
    "searchEngine",
    "defaultZoom",
    "restoreTabsOnLaunch",
    "openLinksInBuiltInBrowser",
    "linkClickTarget",
    "modifierClickTarget",
    "shiftOpensSystemBrowser",
    "showTerminalLinkActions",
    "remoteLocalhostAction",
    "localhostWorktreeLabels",
    "askWhereToSave",
    "defaultProfileId",
    "searchSuggestions",
    "showBookmarkBar",
  ];
  for (const key of scalarKeys) {
    if (settings[key] !== DEFAULT_BROWSER_SETTINGS[key]) {
      (persisted as Record<string, unknown>)[key] = settings[key];
    }
  }
  if (
    registryProfiles === null
    && JSON.stringify(settings.profiles) !== JSON.stringify(DEFAULT_BROWSER_SETTINGS.profiles)
  ) {
    persisted.profiles = settings.profiles;
  }
  return persisted;
}

function applyRegistryProfilesOverride(settings: BrowserSettingsState): BrowserSettingsState {
  if (registryProfiles === null) return settings;
  const profiles = registryProfiles;
  const ids = new Set(profiles.map((profile) => profile.id));
  return {
    ...settings,
    profiles,
    defaultProfileId: ids.has(settings.defaultProfileId) ? settings.defaultProfileId : DEFAULT_BROWSER_PROFILE.id,
  };
}

function applyHistorySettingOverride(settings: BrowserSettingsState, storage: Storage): BrowserSettingsState {
  let next = settings;
  const raw = storage.getItem(BROWSER_HISTORY_ENABLED_STORAGE_KEY);
  if (raw === "true" || raw === "false") {
    next = { ...next, rememberBrowsingHistory: raw === "true" };
  }
  const rawExternalEnabled = storage.getItem(BROWSER_EXTERNAL_CHROME_ENABLED_STORAGE_KEY);
  if (rawExternalEnabled === "true" || rawExternalEnabled === "false") {
    next = { ...next, externalChromeEnabled: rawExternalEnabled === "true" };
  }
  const rawExternalPort = storage.getItem(BROWSER_EXTERNAL_CHROME_PORT_STORAGE_KEY);
  if (rawExternalPort !== null) {
    next = { ...next, externalChromePort: normalizeExternalChromePort(rawExternalPort) };
  }
  return next;
}

export function loadBrowserSettings(storage: Storage | null = browserStorage()): BrowserSettingsState {
  if (!storage) return applyRegistryProfilesOverride(normalizeBrowserSettings(DEFAULT_BROWSER_SETTINGS));
  try {
    const raw = storage.getItem(BROWSER_SETTINGS_STORAGE_KEY);
    const normalized = raw
      ? normalizeBrowserSettings(JSON.parse(raw))
      : normalizeBrowserSettings(DEFAULT_BROWSER_SETTINGS);
    return applyRegistryProfilesOverride(applyHistorySettingOverride(normalized, storage));
  } catch {
    return applyRegistryProfilesOverride(applyHistorySettingOverride(normalizeBrowserSettings(DEFAULT_BROWSER_SETTINGS), storage));
  }
}

export function saveBrowserSettings(
  patch: Partial<BrowserSettingsState>,
  storage: Storage | null = browserStorage(),
): BrowserSettingsState {
  const previous = loadBrowserSettings(storage);
  if (registryProfiles !== null && patch.profiles !== undefined) {
    const nextProfiles = mergeRegistryProfiles(patch.profiles);
    if (registryProfileMutationHandler) {
      registryProfileMutationHandler(previous.profiles, nextProfiles);
    } else {
      registryProfiles = nextProfiles;
    }
  }
  const syncedPatch: Partial<BrowserSettingsState> = { ...patch };
  if (patch.openLinksInBuiltInBrowser !== undefined && patch.linkClickTarget === undefined) {
    syncedPatch.linkClickTarget = patch.openLinksInBuiltInBrowser ? "builtin" : "external";
  } else if (patch.linkClickTarget !== undefined && patch.openLinksInBuiltInBrowser === undefined) {
    syncedPatch.openLinksInBuiltInBrowser = patch.linkClickTarget === "builtin";
  }
  const next = applyRegistryProfilesOverride(normalizeBrowserSettings({ ...previous, ...syncedPatch }));
  try {
    storage?.setItem(BROWSER_SETTINGS_STORAGE_KEY, JSON.stringify(settingsForPersistence(next)));
    if (storage) {
      if (next.rememberBrowsingHistory === DEFAULT_BROWSER_SETTINGS.rememberBrowsingHistory) {
        storage.removeItem(BROWSER_HISTORY_ENABLED_STORAGE_KEY);
      } else {
        storage.setItem(BROWSER_HISTORY_ENABLED_STORAGE_KEY, String(next.rememberBrowsingHistory));
      }
      if (next.externalChromeEnabled === DEFAULT_BROWSER_SETTINGS.externalChromeEnabled) {
        storage.removeItem(BROWSER_EXTERNAL_CHROME_ENABLED_STORAGE_KEY);
      } else {
        storage.setItem(BROWSER_EXTERNAL_CHROME_ENABLED_STORAGE_KEY, String(next.externalChromeEnabled));
      }
      if (next.externalChromePort === DEFAULT_BROWSER_SETTINGS.externalChromePort) {
        storage.removeItem(BROWSER_EXTERNAL_CHROME_PORT_STORAGE_KEY);
      } else {
        storage.setItem(BROWSER_EXTERNAL_CHROME_PORT_STORAGE_KEY, String(next.externalChromePort));
      }
    }
  } catch {
    // ignore storage failures
  }
  if (typeof window !== "undefined") {
    window.dispatchEvent(new CustomEvent<BrowserSettingsState>(BROWSER_SETTINGS_EVENT, { detail: next }));
  }
  return next;
}

export function resetBrowserSettings(storage: Storage | null = browserStorage()): BrowserSettingsState {
  try {
    storage?.removeItem(BROWSER_SETTINGS_STORAGE_KEY);
    storage?.removeItem(BROWSER_HISTORY_ENABLED_STORAGE_KEY);
    storage?.removeItem(BROWSER_EXTERNAL_CHROME_ENABLED_STORAGE_KEY);
    storage?.removeItem(BROWSER_EXTERNAL_CHROME_PORT_STORAGE_KEY);
  } catch {
    // ignore
  }
  const next = applyRegistryProfilesOverride(normalizeBrowserSettings(DEFAULT_BROWSER_SETTINGS));
  if (typeof window !== "undefined") {
    window.dispatchEvent(new CustomEvent<BrowserSettingsState>(BROWSER_SETTINGS_EVENT, { detail: next }));
  }
  return next;
}

export function searchUrlFor(engine: BrowserSearchEngine, query: string): string {
  const encoded = encodeURIComponent(query.trim());
  switch (engine) {
    case "google":
      return `https://www.google.com/search?q=${encoded}`;
    case "bing":
      return `https://www.bing.com/search?q=${encoded}`;
    case "brave":
      return `https://search.brave.com/search?q=${encoded}`;
    case "duckduckgo":
    default:
      return `https://duckduckgo.com/?q=${encoded}`;
  }
}

const HTML_FILE_EXTENSIONS = [".html", ".htm", ".xhtml"];

function hasHtmlFileExtension(rawPath: string): boolean {
  const clean = rawPath.replace(/[?#].*$/, "").toLowerCase();
  return HTML_FILE_EXTENSIONS.some((ext) => clean.endsWith(ext));
}

export function normalizeBrowserAddress(
  input: string,
  settings: BrowserSettingsState = loadBrowserSettings(),
): string {
  const trimmed = input.trim();
  if (!trimmed) return "about:blank";
  if (trimmed === "about:blank" || /^https?:\/\//i.test(trimmed)) return trimmed;

  // Block dangerous execution schemes from turning into navigations.
  if (/^(javascript|data|vbscript|blob):/i.test(trimmed)) {
    return searchUrlFor(settings.searchEngine, trimmed);
  }

  // Already a file URL: normalize whitespace to standard percent-encoding.
  if (trimmed.startsWith("file://")) {
    return trimmed.replace(/\s+/g, "%20");
  }
  if (trimmed.startsWith("file:/")) {
    const stripped = trimmed.slice("file:/".length).replace(/^\/+/, "");
    return `file:///${stripped}`.replace(/\s+/g, "%20");
  }

  // `~` needs the user's home directory, which the UI cannot resolve; `file://~/x` would be an
  // invalid file URL, so tilde input is a search instead.
  if (trimmed.startsWith("~")) return searchUrlFor(settings.searchEngine, trimmed);

  // Local filesystem path: Unix (/...) or Windows (C:\... or C:/...).
  const isUnixPath = trimmed.startsWith("/");
  const isWindowsPath = /^[a-zA-Z]:[\\/]/.test(trimmed);
  if (isUnixPath || isWindowsPath) {
    if (hasHtmlFileExtension(trimmed)) {
      if (isWindowsPath) {
        const normalized = trimmed.replace(/\\/g, "/");
        return `file:///${encodeURI(normalized).replace(/^\/+/, "")}`;
      }
      return `file://${encodeURI(trimmed)}`;
    }
    // Non-HTML path or command-like input (e.g. /search query): treat as genuine search.
    return searchUrlFor(settings.searchEngine, trimmed);
  }

  if (/^(localhost|127\.0\.0\.1)(:\d+)?(\/|$)/i.test(trimmed)) return `http://${trimmed}`;
  if (/^\d{1,3}\.\d{1,3}\.\d{1,3}\.\d{1,3}(:\d+)?(\/.*)?$/.test(trimmed)) return `http://${trimmed}`;
  // Developer targets: a bracketed IPv6 literal (`[::1]:8080`) or a single-label host with a
  // numeric port (`devbox:3000`). A bare single label stays a search; the URL parser rejects
  // malformed literals and out-of-range ports, so those stay searches too.
  if (
    (/^\[[0-9a-fA-F:.]+\](:\d{1,5})?([/?#].*)?$/.test(trimmed)
      || (/^[a-zA-Z0-9-]+:\d{1,5}([/?#].*)?$/.test(trimmed) && !/^(tel|sms|mailto|about|file|ftp):/i.test(trimmed)))
    && parsesAsHttpUrl(trimmed)
  ) {
    return `http://${trimmed}`;
  }

  const looksLikeHost =
    !trimmed.startsWith("/") &&
    !trimmed.startsWith("\\") &&
    /^([a-zA-Z0-9-]+\.)+([a-zA-Z]{2,}|xn--[a-zA-Z0-9-]+)(:\d+)?([/?#].*)?$/.test(trimmed) &&
    parsesAsHttpUrl(trimmed);
  if (looksLikeHost) return `https://${trimmed}`;
  return searchUrlFor(settings.searchEngine, trimmed);
}

function parsesAsHttpUrl(hostAndPath: string): boolean {
  try {
    new URL(`http://${hostAndPath}`);
    return true;
  } catch {
    return false;
  }
}

export function newBrowserTabUrl(settings: BrowserSettingsState = loadBrowserSettings()): string {
  return settings.homePage || "about:blank";
}

export function isHttpUrl(url: string): boolean {
  return /^https?:\/\//i.test(url.trim());
}

export function isFileUrl(url: string): boolean {
  return /^file:\/\//i.test(url.trim());
}

/** Profiles whose tabs never reach disk: no restore, no saved back/forward stack. */
export function isPrivateBrowserProfileId(profileId: string | null | undefined): boolean {
  const trimmed = profileId?.trim();
  return trimmed === PRIVATE_BROWSER_PROFILE.id || trimmed === "private" || trimmed === "remote";
}

export function isNavigableBrowserUrl(url: string): boolean {
  const trimmed = url.trim();
  return isHttpUrl(trimmed) || isFileUrl(trimmed) || trimmed === "about:blank";
}

export function isLocalhostUrl(url: string): boolean {
  try {
    const parsed = new URL(url);
    return parsed.hostname === "localhost" || parsed.hostname === "127.0.0.1";
  } catch {
    return false;
  }
}

export function formatBrowserTabLabel(
  baseLabel: string,
  url: string,
  worktreeLabel: string | null | undefined,
  settings: BrowserSettingsState = loadBrowserSettings(),
): string {
  if (!settings.localhostWorktreeLabels || !worktreeLabel || !isLocalhostUrl(url)) return baseLabel;
  return `${baseLabel} · ${worktreeLabel}`;
}

export function makeBrowserProfileId(name: string, profiles: BrowserProfile[]): string {
  const stem = name
    .trim()
    .toLowerCase()
    .replace(/[^a-z0-9._-]+/g, "-")
    .replace(/^[^a-z0-9]+/, "")
    .slice(0, 40) || "profile";
  const ids = new Set(profiles.map((profile) => profile.id));
  if (!ids.has(stem) && !isBuiltInBrowserProfileId(stem)) return stem;
  for (let index = 2; index < 10_000; index += 1) {
    const candidate = `${stem}-${index}`.slice(0, 64);
    if (!ids.has(candidate) && !isBuiltInBrowserProfileId(candidate)) return candidate;
  }
  return `profile-${Date.now()}`;
}

export function useBrowserSettings() {
  const [settings, setSettings] = useState<BrowserSettingsState>(loadBrowserSettings);

  useEffect(() => {
    const sync = (event: Event) => {
      const detail = (event as CustomEvent<BrowserSettingsState>).detail;
      setSettings(detail ? normalizeBrowserSettings(detail) : loadBrowserSettings());
    };
    const storage = (event: StorageEvent) => {
      if (
        event.key === BROWSER_SETTINGS_STORAGE_KEY ||
        event.key === BROWSER_HISTORY_ENABLED_STORAGE_KEY ||
        event.key === BROWSER_EXTERNAL_CHROME_ENABLED_STORAGE_KEY ||
        event.key === BROWSER_EXTERNAL_CHROME_PORT_STORAGE_KEY
      ) {
        setSettings(loadBrowserSettings());
      }
    };
    window.addEventListener(BROWSER_SETTINGS_EVENT, sync);
    window.addEventListener("storage", storage);
    return () => {
      window.removeEventListener(BROWSER_SETTINGS_EVENT, sync);
      window.removeEventListener("storage", storage);
    };
  }, []);

  const updateSettings = useCallback((patch: Partial<BrowserSettingsState>) => {
    const next = saveBrowserSettings(patch);
    setSettings(next);
    return next;
  }, []);

  const resetSettings = useCallback(() => {
    const next = resetBrowserSettings();
    setSettings(next);
    return next;
  }, []);

  return { settings, updateSettings, resetSettings };
}
