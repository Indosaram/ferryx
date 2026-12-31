import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { AGENTS_SETTINGS_CHANGED_EVENT, AGENTS_SETTINGS_STORAGE_KEY } from "./agentsSettings";
import { loadNotificationSettings, saveNotificationSettings } from "./notificationSettings";
import { exportSettings, importSettings, type SettingsFileProblem } from "./settingsTransfer";
import {
  FILE_LINK_EDITOR_STORAGE_KEY,
  GENERAL_SETTINGS_STORAGE_KEY,
  MAIL_TRANSLATION_CONFIG_STORAGE_KEY,
  PROJECTS_STORAGE_KEY,
  SHORTCUT_OVERRIDES_STORAGE_KEY,
  SIDEBAR_SHOW_WORKTREES_STORAGE_KEY,
  TERMINAL_PROFILES_STORAGE_KEY,
  TERMINAL_SETTINGS_STORAGE_KEY,
} from "./storageKeys";
import { createTerminalProfile, getActiveTerminalProfile, subscribeTerminalProfiles } from "./terminalProfiles";

const STORED: Record<string, string> = {
  [TERMINAL_SETTINGS_STORAGE_KEY]: JSON.stringify({ fontSize: 17, version: 2 }),
  [GENERAL_SETTINGS_STORAGE_KEY]: JSON.stringify({ confirmClose: true }),
  [SHORTCUT_OVERRIDES_STORAGE_KEY]: JSON.stringify({ "tab.next": null }),
  [AGENTS_SETTINGS_STORAGE_KEY]: JSON.stringify({
    version: 1,
    defaultAgentId: "claude",
    overrides: { claude: { args: "--verbose" } },
    custom: [],
  }),
  [SIDEBAR_SHOW_WORKTREES_STORAGE_KEY]: "true",
};

function storeSettings() {
  for (const [key, value] of Object.entries(STORED)) localStorage.setItem(key, value);
}

function storedNow() {
  const keys = Array.from({ length: localStorage.length }, (_, index) => localStorage.key(index)!);
  return Object.fromEntries(keys.map((key) => [key, localStorage.getItem(key)]));
}

beforeEach(() => localStorage.clear());
afterEach(() => vi.restoreAllMocks());

describe("settings export and import", () => {
  it("restores the exported settings and profiles on another computer", async () => {
    storeSettings();
    saveNotificationSettings({ customSoundVolume: 0.3 });
    const profile = createTerminalProfile({ name: "Work", shell: "fish", env: { NODE_ENV: "development" } });
    const file = await exportSettings();

    localStorage.clear();
    // The other computer's own choices are replaced, including one the exporter left at its default.
    localStorage.setItem(TERMINAL_SETTINGS_STORAGE_KEY, JSON.stringify({ fontSize: 11 }));
    localStorage.setItem(FILE_LINK_EDITOR_STORAGE_KEY, "zed");
    importSettings(file);

    for (const key of [TERMINAL_SETTINGS_STORAGE_KEY, GENERAL_SETTINGS_STORAGE_KEY, SHORTCUT_OVERRIDES_STORAGE_KEY, SIDEBAR_SHOW_WORKTREES_STORAGE_KEY]) {
      expect(localStorage.getItem(key)).toBe(STORED[key]);
    }
    expect(JSON.parse(localStorage.getItem(AGENTS_SETTINGS_STORAGE_KEY)!)).toMatchObject({
      defaultAgentId: "claude",
      overrides: { claude: { args: "--verbose" } },
    });
    expect(localStorage.getItem(FILE_LINK_EDITOR_STORAGE_KEY)).toBeNull();
    expect(getActiveTerminalProfile()).toEqual(profile);
    expect(loadNotificationSettings().customSoundVolume).toBe(0.3);
    expect(JSON.parse(await exportSettings())).toEqual(JSON.parse(file));
  });

  it("tells the running app about the imported values", async () => {
    storeSettings();
    createTerminalProfile({ name: "Work" });
    const file = await exportSettings();
    localStorage.clear();

    const onProfiles = vi.fn();
    const onAgents = vi.fn();
    const unsubscribe = subscribeTerminalProfiles(onProfiles);
    window.addEventListener(AGENTS_SETTINGS_CHANGED_EVENT, onAgents);
    try {
      importSettings(file);
    } finally {
      unsubscribe();
      window.removeEventListener(AGENTS_SETTINGS_CHANGED_EVENT, onAgents);
    }
    expect(onProfiles).toHaveBeenCalledTimes(1);
    expect(onAgents).toHaveBeenCalledTimes(1);
  });

  it("leaves keys that are not settings out of the file and ignores them in one", async () => {
    localStorage.setItem(MAIL_TRANSLATION_CONFIG_STORAGE_KEY, JSON.stringify({ apiKey: "sk-secret" }));
    localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify([{ path: "/private/repo" }]));
    const file = await exportSettings();
    expect(file).not.toContain("sk-secret");
    expect(file).not.toContain("/private/repo");

    const forged = JSON.parse(file);
    forged.settings[PROJECTS_STORAGE_KEY] = "[]";
    importSettings(JSON.stringify(forged));
    expect(localStorage.getItem(PROJECTS_STORAGE_KEY)).toContain("/private/repo");
  });

  const settingsFile = (settings: unknown, version: unknown = 1) => JSON.stringify({ kind: "ferryx-settings", version, settings });
  it.each<[string, string, SettingsFileProblem]>([
    ["cut-off JSON", settingsFile({ [TERMINAL_SETTINGS_STORAGE_KEY]: "{}" }).slice(0, -4), "damaged"],
    ["a damaged setting after a good one", settingsFile({ [AGENTS_SETTINGS_STORAGE_KEY]: "{}", [TERMINAL_PROFILES_STORAGE_KEY]: "{" }), "damaged"],
    ["a value of the wrong type", settingsFile({ [SIDEBAR_SHOW_WORKTREES_STORAGE_KEY]: true }), "damaged"],
    ["another app's JSON", JSON.stringify({ name: "theme" }), "not-settings"],
    ["a newer format", settingsFile({}, 2), "newer-version"],
  ])("refuses %s and changes nothing", (_label, text, problem) => {
    storeSettings();
    const before = storedNow();
    expect(() => importSettings(text)).toThrow(expect.objectContaining({ problem }));
    expect(storedNow()).toEqual(before);
  });

  it("puts the old settings back when the storage runs out halfway", async () => {
    storeSettings();
    const file = await exportSettings();
    localStorage.clear();
    localStorage.setItem(TERMINAL_SETTINGS_STORAGE_KEY, JSON.stringify({ fontSize: 11 }));
    const before = storedNow();

    // The test setup installs a plain object where jsdom has no localStorage.
    const owner = Object.prototype.hasOwnProperty.call(localStorage, "setItem") ? localStorage : Storage.prototype;
    const write = owner.setItem;
    const full = new Error("storage is full");
    let refused = false;
    vi.spyOn(owner, "setItem").mockImplementation(function (this: Storage, key: string, value: string) {
      if (key === SIDEBAR_SHOW_WORKTREES_STORAGE_KEY && !refused) {
        refused = true;
        throw full;
      }
      write.call(this, key, value);
    });

    expect(() => importSettings(file)).toThrow(full);
    expect(storedNow()).toEqual(before);
  });
});
