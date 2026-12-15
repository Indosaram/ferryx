import { beforeEach, describe, expect, it } from "vitest";

import * as storageKeys from "./storageKeys";
import {
  ACTIVE_PROJECT_STORAGE_KEY,
  AGENT_ACCOUNT_LAST_USED_STORAGE_KEY,
  GENERAL_SETTINGS_STORAGE_KEY,
  getMigratedItem,
  LEGACY_STORAGE_KEY_MAP,
  NOTIFICATION_SETTINGS_STORAGE_KEY,
  PROJECTS_STORAGE_KEY,
  readRemoteDirectCandidatesItem,
  REMOTE_DIRECT_CANDIDATES_PREFIX,
  remoteDirectCandidatesStorageKey,
  removeRemoteDirectCandidatesItem,
  removeRetiredSessionStorageKeys,
  removeRetiredStorageKeys,
  RETIRED_STORAGE_KEYS,
  SIDEBAR_COLLAPSED_PROJECTS_STORAGE_KEY,
  SIDEBAR_OPEN_STORAGE_KEY,
  SIDEBAR_WIDTH_STORAGE_KEY,
  TERMINAL_SETTINGS_STORAGE_KEY,
  VOICE_DICTIONARY_HINTS_STORAGE_KEY,
} from "./storageKeys";

describe("storageKeys unification and migration", () => {
  beforeEach(() => {
    localStorage.clear();
  });

  it("all storage keys start with ferryx.", () => {
    const keys = [
      PROJECTS_STORAGE_KEY,
      ACTIVE_PROJECT_STORAGE_KEY,
      SIDEBAR_OPEN_STORAGE_KEY,
      SIDEBAR_WIDTH_STORAGE_KEY,
      SIDEBAR_COLLAPSED_PROJECTS_STORAGE_KEY,
      TERMINAL_SETTINGS_STORAGE_KEY,
      NOTIFICATION_SETTINGS_STORAGE_KEY,
      GENERAL_SETTINGS_STORAGE_KEY,
      REMOTE_DIRECT_CANDIDATES_PREFIX,
      VOICE_DICTIONARY_HINTS_STORAGE_KEY,
      AGENT_ACCOUNT_LAST_USED_STORAGE_KEY,
    ];
    for (const key of keys) {
      expect(key.startsWith("ferryx.")).toBe(true);
    }
  });

  it("does not expose a dedicated Quick Commands storage key", () => {
    expect("QUICK_COMMANDS_STORAGE_KEY" in storageKeys).toBe(false);
    const stringValues = Object.values(storageKeys).filter((value) => typeof value === "string");
    expect(stringValues).not.toContain("ferryx.settings.quickCommands");
  });

  it("returns current value when new key exists", () => {
    localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify([{ workspaceId: "proj-1" }]));
    localStorage.setItem("rorca.projects", JSON.stringify([{ workspaceId: "old-proj" }]));

    const result = getMigratedItem(PROJECTS_STORAGE_KEY, localStorage);
    expect(result).toBe(JSON.stringify([{ workspaceId: "proj-1" }]));
  });

  it("migrates legacy key once and persists to new key when new key is absent (F10)", () => {
    localStorage.setItem("rorca.projects", JSON.stringify([{ workspaceId: "legacy-proj" }]));
    expect(localStorage.getItem(PROJECTS_STORAGE_KEY)).toBeNull();

    const result = getMigratedItem(PROJECTS_STORAGE_KEY, localStorage);
    expect(result).toBe(JSON.stringify([{ workspaceId: "legacy-proj" }]));
    expect(localStorage.getItem(PROJECTS_STORAGE_KEY)).toBe(JSON.stringify([{ workspaceId: "legacy-proj" }]));
  });

  it("migrates each defined key from its legacy counterparts", () => {
    localStorage.setItem("orca.sidebar.width", "350");
    expect(getMigratedItem(SIDEBAR_WIDTH_STORAGE_KEY, localStorage)).toBe("350");
    expect(localStorage.getItem(SIDEBAR_WIDTH_STORAGE_KEY)).toBe("350");

    localStorage.setItem("orca.terminal.settings", JSON.stringify({ fontSize: 16 }));
    expect(getMigratedItem(TERMINAL_SETTINGS_STORAGE_KEY, localStorage)).toBe(JSON.stringify({ fontSize: 16 }));
    expect(localStorage.getItem(TERMINAL_SETTINGS_STORAGE_KEY)).toBe(JSON.stringify({ fontSize: 16 }));

    localStorage.setItem("rorca:settings:notifications:v1", JSON.stringify({ enabled: false }));
    expect(getMigratedItem(NOTIFICATION_SETTINGS_STORAGE_KEY, localStorage)).toBe(JSON.stringify({ enabled: false }));
    expect(localStorage.getItem(NOTIFICATION_SETTINGS_STORAGE_KEY)).toBe(JSON.stringify({ enabled: false }));

    localStorage.setItem("orca.sidebar.open", "false");
    expect(getMigratedItem(SIDEBAR_OPEN_STORAGE_KEY, localStorage)).toBe("false");
    expect(localStorage.getItem(SIDEBAR_OPEN_STORAGE_KEY)).toBe("false");

    localStorage.setItem("rorca.active-project", "project-x");
    expect(getMigratedItem(ACTIVE_PROJECT_STORAGE_KEY, localStorage)).toBe("project-x");
    expect(localStorage.getItem(ACTIVE_PROJECT_STORAGE_KEY)).toBe("project-x");

    localStorage.setItem("rorca.sidebar.collapsedProjects", JSON.stringify(["p1"]));
    expect(getMigratedItem(SIDEBAR_COLLAPSED_PROJECTS_STORAGE_KEY, localStorage)).toBe(JSON.stringify(["p1"]));
    expect(localStorage.getItem(SIDEBAR_COLLAPSED_PROJECTS_STORAGE_KEY)).toBe(JSON.stringify(["p1"]));

    localStorage.setItem("rorca.settings.general", JSON.stringify({ confirmCloseTab: true }));
    expect(getMigratedItem(GENERAL_SETTINGS_STORAGE_KEY, localStorage)).toBe(JSON.stringify({ confirmCloseTab: true }));
    expect(localStorage.getItem(GENERAL_SETTINGS_STORAGE_KEY)).toBe(JSON.stringify({ confirmCloseTab: true }));

    localStorage.removeItem(GENERAL_SETTINGS_STORAGE_KEY);
    localStorage.setItem("orca.settings.general", JSON.stringify({ confirmCloseTab: true }));
    expect(getMigratedItem(GENERAL_SETTINGS_STORAGE_KEY, localStorage)).toBe(JSON.stringify({ confirmCloseTab: true }));
    expect(localStorage.getItem(GENERAL_SETTINGS_STORAGE_KEY)).toBe(JSON.stringify({ confirmCloseTab: true }));
  });

  it("consumes the legacy key so a later reset cannot be resurrected", () => {
    // Reset deletes only the canonical key. If migration leaves the legacy entry
    // behind, the next load re-reads it and re-materialises the user's stale
    // pre-upgrade settings -- making "Reset to defaults" impossible to complete
    // for anyone who upgraded from an orca/rorca build.
    localStorage.setItem("rorca:settings:notifications:v1", JSON.stringify({ enabled: false }));

    expect(getMigratedItem(NOTIFICATION_SETTINGS_STORAGE_KEY, localStorage)).toBe(
      JSON.stringify({ enabled: false }),
    );
    expect(localStorage.getItem("rorca:settings:notifications:v1")).toBeNull();

    // Simulate Settings -> "Reset to defaults".
    localStorage.removeItem(NOTIFICATION_SETTINGS_STORAGE_KEY);

    expect(getMigratedItem(NOTIFICATION_SETTINGS_STORAGE_KEY, localStorage)).toBeNull();
  });

  it("removes the retired notification history, window-scoped copies and legacy names included", () => {
    localStorage.setItem("ferryx.notifications.history:v1", "{}");
    localStorage.setItem("ferryx.notifications.history:v1@ws-2", "{}");
    localStorage.setItem("orca.notifications.history:v1", "{}");
    localStorage.setItem("rorca.notifications.history:v1", "{}");
    localStorage.setItem(PROJECTS_STORAGE_KEY, "[]");
    localStorage.setItem(NOTIFICATION_SETTINGS_STORAGE_KEY, "{}");

    removeRetiredStorageKeys(localStorage);

    expect(Object.keys(localStorage).sort()).toEqual([NOTIFICATION_SETTINGS_STORAGE_KEY, PROJECTS_STORAGE_KEY].sort());
  });

  it("sweeps retired per-session prefixes and keeps every other session key", () => {
    sessionStorage.setItem("ferryx.diffNotes./repo/wt/a", "[]");
    sessionStorage.setItem("ferryx.diffNotes./repo", "[]");
    sessionStorage.setItem("ferryx.other", "1");

    removeRetiredSessionStorageKeys(sessionStorage);

    expect(Object.keys(sessionStorage)).toEqual(["ferryx.other"]);
    sessionStorage.clear();
  });

  it("never migrates a retired key forward", () => {
    const canonical = Object.keys(LEGACY_STORAGE_KEY_MAP);
    const legacy = Object.values(LEGACY_STORAGE_KEY_MAP).flat();
    for (const key of RETIRED_STORAGE_KEYS) {
      expect(canonical).not.toContain(key);
      expect(legacy).not.toContain(key);
    }
    expect(Object.values(storageKeys)).not.toContain("ferryx.notifications.history:v1");
  });

  it("registers the remote direct-route, voice hint and agent account keys", () => {
    expect(REMOTE_DIRECT_CANDIDATES_PREFIX).toBe("ferryx.remote.directCandidates.");
    expect(VOICE_DICTIONARY_HINTS_STORAGE_KEY).toBe("ferryx.voice.dictionaryHints");
    expect(AGENT_ACCOUNT_LAST_USED_STORAGE_KEY).toBe("ferryx.agentAccount.lastUsed");
    expect(remoteDirectCandidatesStorageKey("relay/host/m1")).toBe("ferryx.remote.directCandidates.relay/host/m1");
  });

  it("reads legacy direct candidates through the canonical key without losing the legacy copy", () => {
    const hostId = "local:https://relay.example.com";
    const legacy = JSON.stringify([{ type: "lan", url: "http://192.168.1.20:43821", priority: 30 }]);
    localStorage.setItem(`ferryx_remote_direct_candidates_${hostId}`, legacy);

    expect(readRemoteDirectCandidatesItem(hostId, localStorage)).toBe(legacy);
    expect(localStorage.getItem(remoteDirectCandidatesStorageKey(hostId))).toBe(legacy);
    expect(localStorage.getItem(`ferryx_remote_direct_candidates_${hostId}`)).toBe(legacy);

    localStorage.setItem(remoteDirectCandidatesStorageKey(hostId), "[]");
    expect(readRemoteDirectCandidatesItem(hostId, localStorage)).toBe("[]");

    removeRemoteDirectCandidatesItem(hostId, localStorage);
    expect(readRemoteDirectCandidatesItem(hostId, localStorage)).toBeNull();
  });

  it("returns null for a host without any stored direct candidates", () => {
    expect(readRemoteDirectCandidatesItem("unknown-host", localStorage)).toBeNull();
    expect(readRemoteDirectCandidatesItem("unknown-host", null)).toBeNull();
  });
});

describe("mail pane storage keys", () => {
  beforeEach(() => {
    localStorage.clear();
  });

  it("names every mail key ferryx.mail.* and moves each maho-* value forward once", () => {
    for (const [key, legacyKeys] of Object.entries(storageKeys.MAIL_LEGACY_STORAGE_KEY_MAP)) {
      expect(key.startsWith("ferryx.mail.")).toBe(true);
      for (const legacy of legacyKeys) expect(legacy.startsWith("maho-")).toBe(true);
    }
    localStorage.setItem("maho-density", "compact");
    expect(storageKeys.getMailItem(storageKeys.MAIL_DENSITY_STORAGE_KEY)).toBe("compact");
    expect(localStorage.getItem(storageKeys.MAIL_DENSITY_STORAGE_KEY)).toBe("compact");
    expect(localStorage.getItem("maho-density")).toBeNull();
  });

  it("keeps the retired plaintext mail list snapshot out of the live keys", () => {
    expect(storageKeys.MAIL_RETIRED_STORAGE_KEYS).toContain("maho-mail-list-snapshot-v1");
    expect(Object.values(storageKeys.MAIL_LEGACY_STORAGE_KEY_MAP).flat()).not.toContain("maho-mail-list-snapshot-v1");
  });
});
