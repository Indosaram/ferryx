import { AGENTS_SETTINGS_STORAGE_KEY, loadAgentSettings, saveAgentSettings } from "./agentsSettings";
import {
  normalizeNotificationSettings,
  readNotificationSettings,
  saveNotificationSettings,
} from "./notificationSettings";
import {
  ADVANCED_FEATURES_STORAGE_KEY,
  APPEARANCE_SETTINGS_STORAGE_KEY,
  BROWSER_AUTO_ARCHIVE_HOURS_STORAGE_KEY,
  BROWSER_HISTORY_ENABLED_STORAGE_KEY,
  BROWSER_SETTINGS_STORAGE_KEY,
  FEATURE_TIPS_DISABLED_STORAGE_KEY,
  FILE_LINK_EDITOR_STORAGE_KEY,
  FILE_OPEN_TARGETS_STORAGE_KEY,
  FILE_PREVIEW_MARKDOWN_FONT_SIZE_STORAGE_KEY,
  FILE_PREVIEW_MARKDOWN_WIDE_STORAGE_KEY,
  FILE_PREVIEW_WORD_WRAP_STORAGE_KEY,
  GENERAL_SETTINGS_STORAGE_KEY,
  getMigratedItem,
  MAIL_DENSITY_STORAGE_KEY,
  MAIL_INBOX_MODE_STORAGE_KEY,
  MAIL_LANGUAGE_OVERRIDE_STORAGE_KEY,
  NOTIFICATION_SETTINGS_STORAGE_KEY,
  PANE_CHAT_ANNOUNCE_LEVEL_STORAGE_KEY,
  PANE_CHAT_RENDER_MATH_STORAGE_KEY,
  PANE_CHAT_TOOL_CALL_VISIBILITY_STORAGE_KEY,
  RD_AUDIO_MUTED_STORAGE_KEY,
  RD_AUDIO_VOLUME_STORAGE_KEY,
  RD_IME_MODE_STORAGE_KEY,
  RD_PLAYOUT_MODE_STORAGE_KEY,
  RD_REMAP_CMD_TO_CTRL_STORAGE_KEY,
  RD_SCALE_MODE_STORAGE_KEY,
  RD_STATS_OVERLAY_STORAGE_KEY,
  SHORTCUT_OVERRIDES_STORAGE_KEY,
  SHORTCUT_PRESET_STORAGE_KEY,
  SIDEBAR_OPEN_STORAGE_KEY,
  SIDEBAR_REVEAL_ON_WORKTREE_CREATE_STORAGE_KEY,
  SIDEBAR_SHOW_WORKTREES_STORAGE_KEY,
  STAR_NAG_DISABLED_STORAGE_KEY,
  SUPERVISOR_MODEL_FAVORITES_STORAGE_KEY,
  TERMINAL_PROFILES_STORAGE_KEY,
  TERMINAL_SETTINGS_STORAGE_KEY,
  UPDATE_BACKGROUND_DOWNLOAD_STORAGE_KEY,
  WORKTREE_DISK_UNUSED_DAYS_KEY,
} from "./storageKeys";

/** Settings stored as JSON; a value that does not parse means the file is damaged. */
const JSON_SETTINGS = [
  AGENTS_SETTINGS_STORAGE_KEY,
  APPEARANCE_SETTINGS_STORAGE_KEY,
  BROWSER_SETTINGS_STORAGE_KEY,
  FILE_OPEN_TARGETS_STORAGE_KEY,
  GENERAL_SETTINGS_STORAGE_KEY,
  NOTIFICATION_SETTINGS_STORAGE_KEY,
  SHORTCUT_OVERRIDES_STORAGE_KEY,
  SUPERVISOR_MODEL_FAVORITES_STORAGE_KEY,
  TERMINAL_PROFILES_STORAGE_KEY,
  TERMINAL_SETTINGS_STORAGE_KEY,
] as const;

const PLAIN_SETTINGS = [
  ADVANCED_FEATURES_STORAGE_KEY,
  BROWSER_AUTO_ARCHIVE_HOURS_STORAGE_KEY,
  BROWSER_HISTORY_ENABLED_STORAGE_KEY,
  FEATURE_TIPS_DISABLED_STORAGE_KEY,
  FILE_LINK_EDITOR_STORAGE_KEY,
  FILE_PREVIEW_MARKDOWN_FONT_SIZE_STORAGE_KEY,
  FILE_PREVIEW_MARKDOWN_WIDE_STORAGE_KEY,
  FILE_PREVIEW_WORD_WRAP_STORAGE_KEY,
  MAIL_DENSITY_STORAGE_KEY,
  MAIL_INBOX_MODE_STORAGE_KEY,
  MAIL_LANGUAGE_OVERRIDE_STORAGE_KEY,
  PANE_CHAT_ANNOUNCE_LEVEL_STORAGE_KEY,
  PANE_CHAT_RENDER_MATH_STORAGE_KEY,
  PANE_CHAT_TOOL_CALL_VISIBILITY_STORAGE_KEY,
  RD_AUDIO_MUTED_STORAGE_KEY,
  RD_AUDIO_VOLUME_STORAGE_KEY,
  RD_IME_MODE_STORAGE_KEY,
  RD_PLAYOUT_MODE_STORAGE_KEY,
  RD_REMAP_CMD_TO_CTRL_STORAGE_KEY,
  RD_SCALE_MODE_STORAGE_KEY,
  RD_STATS_OVERLAY_STORAGE_KEY,
  SHORTCUT_PRESET_STORAGE_KEY,
  SIDEBAR_OPEN_STORAGE_KEY,
  SIDEBAR_REVEAL_ON_WORKTREE_CREATE_STORAGE_KEY,
  SIDEBAR_SHOW_WORKTREES_STORAGE_KEY,
  STAR_NAG_DISABLED_STORAGE_KEY,
  UPDATE_BACKGROUND_DOWNLOAD_STORAGE_KEY,
  WORKTREE_DISK_UNUSED_DAYS_KEY,
] as const;

/**
 * What a settings file carries. An allowlist: a new key stays out until it is added here. Never
 * add account or pairing data, tokens (`ferryx.mail.translationConfig` holds an API key), device
 * ids, projects, history, drafts or caches.
 */
const PORTABLE_SETTINGS: readonly string[] = [...JSON_SETTINGS, ...PLAIN_SETTINGS];

const SETTINGS_FILE_KIND = "ferryx-settings";
const SETTINGS_FILE_VERSION = 1;

export type SettingsFileProblem = "damaged" | "not-settings" | "newer-version";

/** Why a chosen file was refused; nothing was changed. */
export class SettingsFileError extends Error {
  constructor(readonly problem: SettingsFileProblem) {
    super(`Settings file refused: ${problem}`);
    this.name = "SettingsFileError";
  }
}

/** Every portable setting as stored; `null` marks one that is at its default. */
export async function exportSettings(): Promise<string> {
  const settings: Record<string, string | null> = {};
  for (const key of PORTABLE_SETTINGS) settings[key] = getMigratedItem(key);
  // The desktop app keeps these in its own store, not in the browser storage.
  settings[NOTIFICATION_SETTINGS_STORAGE_KEY] = JSON.stringify(await readNotificationSettings());
  return JSON.stringify({ kind: SETTINGS_FILE_KIND, version: SETTINGS_FILE_VERSION, settings }, null, 2);
}

/**
 * Applies a settings file. The whole file is checked before anything is written, and a write the
 * storage refuses undoes the ones before it. A setting the file does not mention stays as it is.
 */
export function importSettings(text: string): void {
  const incoming = readSettingsFile(text);
  const notifications = incoming.get(NOTIFICATION_SETTINGS_STORAGE_KEY);
  incoming.delete(NOTIFICATION_SETTINGS_STORAGE_KEY);

  // Reading through the migration consumes pre-rename keys, so a removed setting cannot come back.
  const previous = new Map([...incoming.keys()].map((key) => [key, getMigratedItem(key)]));
  try {
    for (const [key, value] of incoming) writeStored(key, value);
  } catch (error) {
    // Free the space the new values took before putting the old ones back.
    for (const key of previous.keys()) writeStored(key, null);
    for (const [key, value] of previous) writeStored(key, value);
    throw error;
  }

  // Browsers send "storage" only to other windows; this window's stores listen for the same event.
  for (const [key, newValue] of incoming) {
    window.dispatchEvent(new StorageEvent("storage", { key, newValue, oldValue: previous.get(key) }));
  }
  if (incoming.has(AGENTS_SETTINGS_STORAGE_KEY)) saveAgentSettings(loadAgentSettings());
  if (notifications) saveNotificationSettings(normalizeNotificationSettings(JSON.parse(notifications)));
}

function readSettingsFile(text: string): Map<string, string | null> {
  const file = parseJson(text);
  if (!isRecord(file) || file.kind !== SETTINGS_FILE_KIND || !isRecord(file.settings)) {
    throw new SettingsFileError("not-settings");
  }
  if (typeof file.version !== "number") throw new SettingsFileError("damaged");
  if (file.version > SETTINGS_FILE_VERSION) throw new SettingsFileError("newer-version");

  const settings = new Map<string, string | null>();
  for (const key of PORTABLE_SETTINGS) {
    const value = file.settings[key];
    if (value === undefined) continue;
    if (value !== null && typeof value !== "string") throw new SettingsFileError("damaged");
    if (value !== null && (JSON_SETTINGS as readonly string[]).includes(key)) {
      const stored = parseJson(value);
      if (typeof stored !== "object" || stored === null) throw new SettingsFileError("damaged");
    }
    settings.set(key, value);
  }
  return settings;
}

function writeStored(key: string, value: string | null): void {
  if (value === null) window.localStorage.removeItem(key);
  else window.localStorage.setItem(key, value);
}

function parseJson(text: string): unknown {
  try {
    return JSON.parse(text);
  } catch {
    throw new SettingsFileError("damaged");
  }
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}
