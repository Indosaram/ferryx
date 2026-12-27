import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const invoke = vi.hoisted(() => vi.fn());
const listen = vi.hoisted(() => vi.fn());
vi.mock("@tauri-apps/api/core", () => ({ invoke }));
vi.mock("@tauri-apps/api/event", () => ({ listen }));

import {
  areBrowserProfilesRegistryBacked,
  loadBrowserSettings,
  saveBrowserSettings,
  setRegistryProfileMutationHandler,
  setRegistryProfiles,
} from "../lib/browserSettings";
import {
  isUuid,
  prepareLocalRegistryImport,
  reconcileFirstSync,
  startBrowserRegistryBridge,
  type BrowserRegistryApplyResult,
  type BrowserRegistryChangedEvent,
  type BrowserRegistryOp,
  type BrowserRegistrySnapshot,
  type BrowserRegistryTransport,
  type RawSharedBrowserState,
} from "../lib/browserRegistry";
import {
  BROWSER_SETTINGS_STORAGE_KEY,
  BROWSER_STORE_PRE_SYNC_STORAGE_KEY,
  BROWSER_STORE_STORAGE_KEY,
} from "../lib/storageKeys";
import {
  createBrowserStore,
  DEFAULT_PROFILE_ID,
  DEFAULT_SPACE_ID,
  selectAgentTabs,
  selectProfileList,
  type BrowserRegistryRefusal,
  type BrowserStore,
} from "./browserStore";

function memoryStorage(): Storage {
  const entries = new Map<string, string>();
  return {
    get length() {
      return entries.size;
    },
    clear: () => entries.clear(),
    getItem: (key: string) => entries.get(key) ?? null,
    key: (index: number) => [...entries.keys()][index] ?? null,
    removeItem: (key: string) => void entries.delete(key),
    setItem: (key: string, value: string) => void entries.set(key, String(value)),
  };
}

function makeSnapshot(overrides: Partial<BrowserRegistrySnapshot> = {}): BrowserRegistrySnapshot {
  return {
    revision: 1,
    unchanged: false,
    projected: {
      profiles: [{ profileId: DEFAULT_PROFILE_ID, name: "Default", rank: "", createdAt: 100 }],
      spaces: [
        {
          spaceId: DEFAULT_SPACE_ID,
          name: "Personal",
          color: "#6C8CFF",
          profileId: DEFAULT_PROFILE_ID,
          rank: "V",
          createdAt: 100,
        },
      ],
      folders: [],
      tabs: [],
    },
    rawState: { profiles: {}, spaces: {}, folders: {}, tabs: {} },
    instances: [],
    agentTabs: [],
    profileDirs: { [DEFAULT_PROFILE_ID]: DEFAULT_PROFILE_ID },
    appSeen: "aware",
    ...overrides,
  };
}

describe("browserStore shared registry integration", () => {
  let storage: Storage;

  beforeEach(() => {
    storage = memoryStorage();
    invoke.mockReset();
    listen.mockReset();
    listen.mockResolvedValue(() => {});
    setRegistryProfileMutationHandler(null);
    setRegistryProfiles(null);
  });

  afterEach(() => {
    setRegistryProfileMutationHandler(null);
    setRegistryProfiles(null);
    vi.restoreAllMocks();
  });

  describe("one-time idempotent import & pre-sync backup", () => {
    it("is idempotent per device, preserves pre-sync backup, keeps fixed ids, numbers local duplicate profile dirs before push, and never imports private tabs", () => {
      const legacyStoreBlob = JSON.stringify({
        version: 1,
        spaces: [
          { id: DEFAULT_SPACE_ID, name: "Personal", color: "#6C8CFF", order: 0 },
          { id: "space-work-a", name: "Work", color: "#FF6600", profileId: "work-a", order: 1 },
          { id: "space-work-b", name: " work ", color: "#22AA66", profileId: "work-b", order: 2 },
        ],
        folders: [
          { id: "folder-parent", spaceId: "space-work-a", name: "Docs", order: 0 },
          { id: "folder-child", spaceId: "space-work-a", name: "API", parentId: "folder-parent", order: 0 },
        ],
        tabs: [
          {
            browserId: "b-1",
            spaceId: "space-work-a",
            url: "https://docs.example.com/",
            title: "Docs",
            section: "pinned",
            folderId: "folder-child",
            profileId: "work-a",
            order: 0,
            lastActiveAt: 1000,
          },
          {
            browserId: "b-private",
            spaceId: DEFAULT_SPACE_ID,
            url: "https://secret.example.com/",
            title: "Secret",
            section: "today",
            private: true,
            profileId: "private",
            order: 0,
            lastActiveAt: 1000,
          },
          {
            browserId: "b-file",
            spaceId: DEFAULT_SPACE_ID,
            url: "file:///tmp/local.html",
            title: "Local",
            section: "today",
            order: 1,
            lastActiveAt: 1000,
          },
        ],
        archive: [],
        mru: ["b-1"],
        activeSpaceId: "space-work-a",
        activeBrowserIdBySpace: { "space-work-a": "b-1" },
        miniBrowserId: null,
        splitAttachments: {},
        dismissedMediaSessionIds: [],
      });
      storage.setItem(BROWSER_STORE_STORAGE_KEY, legacyStoreBlob);
      storage.setItem(
        BROWSER_SETTINGS_STORAGE_KEY,
        JSON.stringify({
          profiles: [
            { id: "default", name: "Default" },
            { id: "private", name: "Private" },
            { id: "work-a", name: "Work" },
            { id: "work-b", name: "  work  " },
          ],
          defaultProfileId: "work-a",
        }),
      );

      const first = prepareLocalRegistryImport({
        storage,
        deviceSeed: "machine-laptop-1",
        machineId: "machine-laptop-1",
        localProfileDirIds: ["default", "work-a", "work-b"],
      });

      // Pre-sync backup is written once (and strips any stray private tab).
      const backup = storage.getItem(BROWSER_STORE_PRE_SYNC_STORAGE_KEY);
      expect(backup).not.toBeNull();
      expect(backup).toContain("https://docs.example.com/");
      expect(backup).not.toContain("secret.example.com");
      expect(first.preSyncBackupWritten).toBe(true);

      // Fixed ids stay fixed; everything else gets RFC-4122 UUIDs.
      expect(first.profileIdMap.default).toBe(DEFAULT_PROFILE_ID);
      expect(first.spaceIdMap[DEFAULT_SPACE_ID]).toBe(DEFAULT_SPACE_ID);
      expect(isUuid(first.profileIdMap["work-a"])).toBe(true);
      expect(isUuid(first.profileIdMap["work-b"])).toBe(true);
      expect(isUuid(first.spaceIdMap["space-work-a"])).toBe(true);
      expect(isUuid(first.spaceIdMap["space-work-b"])).toBe(true);
      expect(isUuid(first.folderIdMap["folder-parent"])).toBe(true);
      expect(isUuid(first.folderIdMap["folder-child"])).toBe(true);
      expect(isUuid(first.tabIdMap["b-1"])).toBe(true);

      // Private profile, private tabs, and non-http(s) tabs are NEVER imported.
      expect(first.importOp.profiles.some((p) => p.profileId === "private")).toBe(false);
      expect(first.importOp.tabs.map((t) => t.url)).toEqual(["https://docs.example.com/"]);
      expect(first.importOp.tabs[0].originMachineId).toBe("machine-laptop-1");

      // Local duplicate profile names with directories on THIS machine are numbered BEFORE push,
      // and both keep their own `profileDirs` entries.
      const importedWorkProfiles = first.importOp.profiles.filter(
        (p) => p.profileId === first.profileIdMap["work-a"] || p.profileId === first.profileIdMap["work-b"],
      );
      expect(importedWorkProfiles).toHaveLength(2);
      expect(importedWorkProfiles.map((p) => p.name.trim().toLowerCase()).sort()).toEqual(["work", "work 2"]);
      expect(Object.keys(first.renamedLocalProfiles)).toHaveLength(1);
      expect(first.importOp.profileDirs[first.profileIdMap["work-a"]]).toBe("work-a");
      expect(first.importOp.profileDirs[first.profileIdMap["work-b"]]).toBe("work-b");

      // Same-name spaces are NOT merged at import (name merge happens at FIRST SYNC only).
      expect(first.importOp.spaces).toHaveLength(3);

      // Running import a second time produces the EXACT same op and NEVER clobbers pre-sync backup.
      storage.setItem(BROWSER_STORE_STORAGE_KEY, JSON.stringify({ version: 1, registryBacked: true }));
      const second = prepareLocalRegistryImport({
        storage,
        deviceSeed: "machine-laptop-1",
        machineId: "machine-laptop-1",
        localProfileDirIds: ["default", "work-a", "work-b"],
      });
      expect(second.preSyncBackupWritten).toBe(false);
      expect(storage.getItem(BROWSER_STORE_PRE_SYNC_STORAGE_KEY)).toBe(backup);
      expect(second.importOp).toEqual(first.importOp);
    });
  });

  describe("first-sync name-merge reconciliation", () => {
    it("merges profiles then spaces by trimmed case-insensitive name to lowest uuid, preserves local profileDirs, keeps dual-dir local profiles separate, and collapses tabs only when originMachineId matches", () => {
      const stampA = { wallMs: 1_000, counter: 1, deviceId: "dev-a" };
      const stampB = { wallMs: 2_000, counter: 1, deviceId: "dev-b" };
      const raw: RawSharedBrowserState = {
        profiles: {
          [DEFAULT_PROFILE_ID]: {
            profileId: DEFAULT_PROFILE_ID,
            name: "Default",
            rank: "",
            createdAt: 100,
            updatedStamp: stampA,
          },
          // Remote "Work" (lowest UUID) vs Local " work " (higher UUID, has local dir) -> merge!
          "11111111-1111-5111-8111-111111111111": {
            profileId: "11111111-1111-5111-8111-111111111111",
            name: "Work",
            rank: "V",
            createdAt: 1_000,
            updatedStamp: stampA,
          },
          "99999999-9999-5999-8999-999999999999": {
            profileId: "99999999-9999-5999-8999-999999999999",
            name: "  work  ",
            rank: "W",
            createdAt: 2_000,
            updatedStamp: stampB,
          },
          // Two local profiles that BOTH have directories on this machine -> MUST NOT merge!
          "33333333-3333-5333-8333-333333333333": {
            profileId: "33333333-3333-5333-8333-333333333333",
            name: "Client",
            rank: "X",
            createdAt: 1_500,
            updatedStamp: stampB,
          },
          "44444444-4444-5444-8444-444444444444": {
            profileId: "44444444-4444-5444-8444-444444444444",
            name: " client ",
            rank: "Y",
            createdAt: 1_600,
            updatedStamp: stampB,
          },
        },
        spaces: {
          [DEFAULT_SPACE_ID]: {
            spaceId: DEFAULT_SPACE_ID,
            name: "Personal",
            color: "#6C8CFF",
            profileId: DEFAULT_PROFILE_ID,
            rank: "V",
            createdAt: 100,
            updatedStamp: stampA,
          },
          "22222222-2222-5222-8222-222222222222": {
            spaceId: "22222222-2222-5222-8222-222222222222",
            name: "Engineering",
            color: "#224466",
            profileId: "11111111-1111-5111-8111-111111111111",
            rank: "W",
            createdAt: 1_000,
            updatedStamp: stampA,
          },
          "88888888-8888-5888-8888-888888888888": {
            spaceId: "88888888-8888-5888-8888-888888888888",
            name: "  ENGINEERING ",
            color: "#446688",
            profileId: "99999999-9999-5999-8999-999999999999",
            rank: "X",
            createdAt: 2_000,
            updatedStamp: stampB,
          },
        },
        folders: {
          "folder-b": {
            folderId: "folder-b",
            spaceId: "88888888-8888-5888-8888-888888888888",
            name: "RFCs",
            rank: "V",
            createdAt: 2_000,
            updatedStamp: stampB,
          },
        },
        tabs: {
          // Same url, same merged space, same section, SAME originMachineId -> collapse to tab-a!
          "tab-a": {
            tabId: "tab-a",
            spaceId: "22222222-2222-5222-8222-222222222222",
            profileId: "11111111-1111-5111-8111-111111111111",
            section: "today",
            rank: "V",
            url: "https://ferryx.app/docs",
            title: "Docs",
            originMachineId: "machine-1",
            createdAt: 1_000,
            placementStamp: stampA,
            contentStamp: stampA,
          },
          "tab-b": {
            tabId: "tab-b",
            spaceId: "88888888-8888-5888-8888-888888888888",
            profileId: "99999999-9999-5999-8999-999999999999",
            section: "today",
            rank: "W",
            url: "https://ferryx.app/docs",
            title: "Docs copy",
            originMachineId: "machine-1",
            createdAt: 2_000,
            placementStamp: stampB,
            contentStamp: stampB,
          },
          // Same url, same merged space, same section, DIFFERENT originMachineId -> MUST NOT collapse!
          "tab-c": {
            tabId: "tab-c",
            spaceId: "88888888-8888-5888-8888-888888888888",
            profileId: "99999999-9999-5999-8999-999999999999",
            section: "today",
            rank: "X",
            url: "https://ferryx.app/docs",
            title: "Docs from other machine",
            originMachineId: "machine-2",
            createdAt: 2_000,
            placementStamp: stampB,
            contentStamp: stampB,
          },
        },
      };

      const localDirs = {
        "99999999-9999-5999-8999-999999999999": "legacy-work-dir",
        "33333333-3333-5333-8333-333333333333": "client-dir-1",
        "44444444-4444-5444-8444-444444444444": "client-dir-2",
      };

      const res = reconcileFirstSync(raw, localDirs, { deviceId: "dev-b", nowMs: 3_000 });
      expect(res.changed).toBe(true);

      // Lowest UUID wins for Work profile; local profileDir stays wired to the winner so logins stay.
      expect(res.profileAliases["99999999-9999-5999-8999-999999999999"]).toBe(
        "11111111-1111-5111-8111-111111111111",
      );
      expect(res.profileDirs["11111111-1111-5111-8111-111111111111"]).toBe("legacy-work-dir");
      expect(res.state.profiles["99999999-9999-5999-8999-999999999999"].deletedStamp).toBeTruthy();

      // Dual-dir local profiles "Client" & " client " are NOT merged; second is numbered.
      expect(res.profileAliases["44444444-4444-5444-8444-444444444444"]).toBeUndefined();
      expect(res.state.profiles["33333333-3333-5333-8333-333333333333"].deletedStamp).toBeFalsy();
      expect(res.state.profiles["44444444-4444-5444-8444-444444444444"].deletedStamp).toBeFalsy();
      expect(res.state.profiles["44444444-4444-5444-8444-444444444444"].name).toBe("client 2");

      // Spaces merge to lowest UUID and folders/tabs re-point.
      expect(res.spaceAliases["88888888-8888-5888-8888-888888888888"]).toBe(
        "22222222-2222-5222-8222-222222222222",
      );
      expect(res.state.folders["folder-b"].spaceId).toBe("22222222-2222-5222-8222-222222222222");

      // Tabs collapse ONLY when originMachineId matches: tab-b collapsed into tab-a; tab-c survives!
      expect(res.tabAliases["tab-b"]).toBe("tab-a");
      expect(res.tabAliases["tab-c"]).toBeUndefined();
      expect(res.state.tabs["tab-a"].closedStamp).toBeFalsy();
      expect(res.state.tabs["tab-b"].closedStamp).toBeTruthy();
      expect(res.state.tabs["tab-c"].closedStamp).toBeFalsy();
      expect(res.state.tabs["tab-c"].spaceId).toBe("22222222-2222-5222-8222-222222222222");
      expect(res.state.tabs["tab-c"].profileId).toBe("11111111-1111-5111-8111-111111111111");
    });
  });

  describe("optimistic apply and rollback on daemon refusal", () => {
    it("applies moveTab optimistically, then rolls back cleanly and surfaces refusal reason on TAB_CLOSED", async () => {
      const store = createBrowserStore({ storage, now: () => 5_000 });
      const refusals: BrowserRegistryRefusal[] = [];
      let rejectApply!: (reason: unknown) => void;

      const applyMock = vi.fn(
        (_ops: BrowserRegistryOp[], _baseRev?: number) =>
          new Promise<BrowserRegistryApplyResult>((_resolve, reject) => {
            rejectApply = reject;
          }),
      );

      store.attachRegistry({
        apply: applyMock,
        localDeviceId: "dev-laptop",
        onRefusal: (refusal) => refusals.push(refusal),
      });

      store.hydrateFromRegistrySnapshot(
        makeSnapshot({
          revision: 4,
          projected: {
            profiles: [{ profileId: DEFAULT_PROFILE_ID, name: "Default", rank: "", createdAt: 100 }],
            spaces: [
              {
                spaceId: DEFAULT_SPACE_ID,
                name: "Personal",
                color: "#6C8CFF",
                profileId: DEFAULT_PROFILE_ID,
                rank: "V",
                createdAt: 100,
              },
            ],
            folders: [],
            tabs: [
              {
                tabId: "tab-1",
                spaceId: DEFAULT_SPACE_ID,
                profileId: DEFAULT_PROFILE_ID,
                section: "today",
                rank: "V",
                url: "https://ferryx.app/",
                title: "Ferryx",
                originMachineId: "dev-laptop",
                createdAt: 100,
                placementStamp: { wallMs: 100, counter: 0, deviceId: "dev-laptop" },
                contentStamp: { wallMs: 100, counter: 0, deviceId: "dev-laptop" },
              },
            ],
          },
        }),
      );

      // Keep a running private tab in memory to verify rollback never drops private tabs.
      store.upsertTab({
        browserId: "priv-1",
        url: "https://private.example/",
        title: "Private",
        private: true,
      });

      // Optimistic move updates UI immediately before daemon responds.
      const moved = store.moveTab("tab-1", { section: "pinned" });
      expect(moved.ok).toBe(true);
      expect(store.getState().tabs["tab-1"].section).toBe("pinned");
      await Promise.resolve();
      expect(applyMock).toHaveBeenCalledWith(
        [expect.objectContaining({ op: "moveTab", tabId: "tab-1", section: "pinned" })],
        4,
      );

      // Daemon refuses with TAB_CLOSED -> store rolls back to "today" and exposes reason.
      rejectApply({ code: "TAB_CLOSED", message: "tab 'tab-1' is closed" });
      await store.flushRegistryOps();

      expect(store.getState().tabs["tab-1"].section).toBe("today");
      expect(store.getState().tabs["priv-1"]?.private).toBe(true);
      expect(store.getState().lastRegistryError).toMatchObject({
        code: "TAB_CLOSED",
        message: "That tab was already closed.",
      });
      expect(refusals).toHaveLength(1);
      expect(refusals[0].code).toBe("TAB_CLOSED");
    });
  });

  describe("remote close archiving, live/asleep tab instances, private tabs, and device-only persistence", () => {
    it("archives tabs closed on another machine as 'Closed on <machine>', keys tabs by tabId with liveBrowserId, hydrates agentTabs, and preserves private tabs in memory only", () => {
      const applyMock = vi.fn().mockResolvedValue({ revision: 10, applied: 1 });
      const store = createBrowserStore({ storage, now: () => 10_000 });
      store.attachRegistry({
        apply: applyMock,
        localDeviceId: "dev-laptop",
        getDeviceNames: () => ({ "dev-laptop": "MacBook", "dev-desktop": "Mac Studio" }),
      });

      // Initial snapshot: two shared tabs (one live locally, one asleep) plus one agent tab.
      store.hydrateFromRegistrySnapshot(
        makeSnapshot({
          revision: 2,
          projected: {
            profiles: [
              { profileId: DEFAULT_PROFILE_ID, name: "Default", rank: "", createdAt: 100 },
              { profileId: "prof-work", name: "Work", rank: "V", createdAt: 100 },
            ],
            spaces: [
              {
                spaceId: DEFAULT_SPACE_ID,
                name: "Personal",
                color: "#6C8CFF",
                profileId: DEFAULT_PROFILE_ID,
                rank: "V",
                createdAt: 100,
              },
            ],
            folders: [],
            tabs: [
              {
                tabId: "tab-live",
                spaceId: DEFAULT_SPACE_ID,
                profileId: "prof-work",
                section: "today",
                rank: "V",
                url: "https://live.example/",
                title: "Live Page",
                originMachineId: "dev-laptop",
                createdAt: 1_000,
                placementStamp: { wallMs: 1_000, counter: 0, deviceId: "dev-laptop" },
                contentStamp: { wallMs: 1_000, counter: 0, deviceId: "dev-laptop" },
              },
              {
                tabId: "tab-asleep",
                spaceId: DEFAULT_SPACE_ID,
                profileId: DEFAULT_PROFILE_ID,
                section: "pinned",
                rank: "V",
                url: "https://remote.example/",
                title: "Remote Page",
                originMachineId: "dev-desktop",
                createdAt: 1_000,
                placementStamp: { wallMs: 1_000, counter: 0, deviceId: "dev-desktop" },
                contentStamp: { wallMs: 1_000, counter: 0, deviceId: "dev-desktop" },
              },
            ],
          },
          instances: [
            {
              tabId: "tab-live",
              browserId: "local-webview-42",
              owner: "desktop",
              state: "live",
              isAgentTab: false,
              profileId: "prof-work",
              updatedAt: 2_000,
            },
          ],
          agentTabs: [
            {
              tabId: "agent-tab-1",
              browserId: "headless-9",
              owner: "headless",
              state: "live",
              isAgentTab: true,
              url: "https://agent.example/",
              title: "Agent Task",
              updatedAt: 2_500,
            },
          ],
          profileDirs: { [DEFAULT_PROFILE_ID]: "default", "prof-work": "work" },
        }),
      );

      // Tabs are keyed by tabId with local liveBrowserId only when live.
      const state = store.getState();
      expect(state.tabs["tab-live"]).toMatchObject({
        browserId: "tab-live",
        tabId: "tab-live",
        liveBrowserId: "local-webview-42",
        state: "live",
        suspended: false,
        instanceOwner: "desktop",
      });
      expect(state.tabs["tab-asleep"]).toMatchObject({
        browserId: "tab-asleep",
        tabId: "tab-asleep",
        state: "asleep",
        suspended: true,
      });
      expect(state.tabs["tab-asleep"].liveBrowserId).toBeUndefined();
      expect(selectProfileList(state).map((p) => p.id)).toEqual([DEFAULT_PROFILE_ID, "prof-work"]);
      expect(selectAgentTabs(state)).toHaveLength(1);
      expect(selectAgentTabs(state)[0].tabId).toBe("agent-tab-1");

      // Add a running private tab: must stay in memory and NEVER be written to localStorage.
      store.upsertTab({
        browserId: "priv-session",
        url: "https://secret.example/",
        title: "Incognito",
        private: true,
      });
      const persistedRaw = storage.getItem(BROWSER_STORE_STORAGE_KEY) ?? "";
      const persisted = JSON.parse(persistedRaw) as Record<string, unknown>;
      expect(persisted.registryBacked).toBe(true);
      expect(persisted.tabs).toBeUndefined();
      expect(persisted.spaces).toBeUndefined();
      expect(persistedRaw).not.toContain("priv-session");
      expect(persistedRaw).not.toContain("secret.example");

      // Remote machine ("dev-desktop" -> "Mac Studio") closes `tab-asleep`.
      store.hydrateFromRegistrySnapshot(
        makeSnapshot({
          revision: 3,
          projected: {
            profiles: [
              { profileId: DEFAULT_PROFILE_ID, name: "Default", rank: "", createdAt: 100 },
              { profileId: "prof-work", name: "Work", rank: "V", createdAt: 100 },
            ],
            spaces: [
              {
                spaceId: DEFAULT_SPACE_ID,
                name: "Personal",
                color: "#6C8CFF",
                profileId: DEFAULT_PROFILE_ID,
                rank: "V",
                createdAt: 100,
              },
            ],
            folders: [],
            tabs: [
              {
                tabId: "tab-live",
                spaceId: DEFAULT_SPACE_ID,
                profileId: "prof-work",
                section: "today",
                rank: "V",
                url: "https://live.example/",
                title: "Live Page",
                originMachineId: "dev-laptop",
                createdAt: 1_000,
                placementStamp: { wallMs: 1_000, counter: 0, deviceId: "dev-laptop" },
                contentStamp: { wallMs: 1_000, counter: 0, deviceId: "dev-laptop" },
              },
            ],
          },
          rawState: {
            profiles: {},
            spaces: {},
            folders: {},
            tabs: {
              "tab-asleep": {
                tabId: "tab-asleep",
                spaceId: DEFAULT_SPACE_ID,
                profileId: DEFAULT_PROFILE_ID,
                section: "pinned",
                rank: "V",
                url: "https://remote.example/",
                title: "Remote Page",
                originMachineId: "dev-desktop",
                createdAt: 1_000,
                placementStamp: { wallMs: 1_000, counter: 0, deviceId: "dev-desktop" },
                contentStamp: { wallMs: 1_000, counter: 0, deviceId: "dev-desktop" },
                closedStamp: { wallMs: 9_000, counter: 2, deviceId: "dev-desktop" },
              },
            },
          },
          instances: [
            {
              tabId: "tab-live",
              browserId: "local-webview-42",
              owner: "desktop",
              state: "live",
              isAgentTab: false,
              profileId: "prof-work",
              updatedAt: 2_000,
            },
          ],
        }),
      );

      const afterClose = store.getState();
      expect(afterClose.tabs["tab-asleep"]).toBeUndefined();
      // Running private tab survived daemon update untouched!
      expect(afterClose.tabs["priv-session"]).toMatchObject({ private: true, url: "https://secret.example/" });
      // Remotely closed tab landed in THIS device's local archive labeled "Closed on Mac Studio".
      expect(afterClose.archive).toHaveLength(1);
      expect(afterClose.archive[0]).toMatchObject({
        reason: "remote-closed",
        closedOnMachine: "Mac Studio",
        archivedAt: 9_000,
      });
      expect(afterClose.archive[0].tab.url).toBe("https://remote.example/");
    });
  });

  describe("bridge lifecycle: profiles move to registry & older daemon fallback", () => {
    it("falls back cleanly to today's local store unchanged on DAEMON_UPGRADE_REQUIRED", async () => {
      const store: BrowserStore = createBrowserStore({ storage, now: () => 1_000 });
      const onError = vi.fn();
      const transport: BrowserRegistryTransport = {
        get: vi.fn().mockRejectedValue({ code: "DAEMON_UPGRADE_REQUIRED", message: "old daemon" }),
        apply: vi.fn(),
      };

      const stop = startBrowserRegistryBridge(store, { transport, storage, deviceSeed: "dev-old", onError });
      await vi.waitFor(() => expect(transport.get).toHaveBeenCalledTimes(1));

      expect(onError).not.toHaveBeenCalled();
      expect(store.getState().registryMode).toBeUndefined();
      expect(areBrowserProfilesRegistryBacked()).toBe(false);

      // Store operates identically to today's local store.
      const created = store.createSpace({ name: "Local Only" });
      expect(created.ok).toBe(true);
      store.upsertTab({ browserId: "local-1", url: "https://local.example/", title: "Local" });
      expect(transport.apply).not.toHaveBeenCalled();
      const persisted = JSON.parse(storage.getItem(BROWSER_STORE_STORAGE_KEY) ?? "{}") as {
        spaces?: Array<{ name: string }>;
        tabs?: Array<{ browserId: string }>;
      };
      expect(persisted.spaces?.map((s) => s.name)).toContain("Local Only");
      expect(persisted.tabs?.map((t) => t.browserId)).toEqual(["local-1"]);

      stop();
    });

    it("moves profiles from ferryx.settings.browser to the registry and reacts to browserRegistryChanged events", async () => {
      storage.setItem(
        BROWSER_SETTINGS_STORAGE_KEY,
        JSON.stringify({
          homePage: "https://home.example/",
          profiles: [
            { id: "default", name: "Default" },
            { id: "private", name: "Private" },
            { id: "work", name: "Work" },
          ],
        }),
      );
      const store = createBrowserStore({ storage, now: () => 2_000 });
      let onEvent: ((event: BrowserRegistryChangedEvent) => void) | null = null;

      let currentSnapshot = makeSnapshot({ revision: 1 });
      const transport: BrowserRegistryTransport = {
        get: vi.fn(async () => currentSnapshot),
        apply: vi.fn(async (ops: BrowserRegistryOp[]) => {
          const importOp = ops.find((op) => op.op === "importSnapshot");
          if (importOp && importOp.op === "importSnapshot") {
            currentSnapshot = makeSnapshot({
              revision: 2,
              projected: {
                profiles: importOp.profiles.map((p, idx) => ({
                  profileId: p.profileId,
                  name: p.name,
                  rank: p.rank ?? (idx === 0 ? "" : "V"),
                  createdAt: 2_000,
                })),
                spaces: [
                  {
                    spaceId: DEFAULT_SPACE_ID,
                    name: "Personal",
                    color: "#6C8CFF",
                    profileId: DEFAULT_PROFILE_ID,
                    rank: "V",
                    createdAt: 100,
                  },
                ],
                folders: [],
                tabs: [],
              },
              profileDirs: importOp.profileDirs,
            });
          } else {
            const nextProfiles = [...(currentSnapshot.projected?.profiles ?? [])];
            const nextProfileDirs = { ...(currentSnapshot.profileDirs ?? {}) };
            for (const op of ops) {
              if (op.op === "createProfile" && op.profileId) {
                nextProfiles.push({
                  profileId: op.profileId,
                  name: op.name,
                  rank: op.rank ?? "W",
                  createdAt: 2_500,
                });
              } else if (op.op === "setProfileDir") {
                nextProfileDirs[op.profileId] = op.dirId;
              }
            }
            currentSnapshot = {
              ...currentSnapshot,
              revision: currentSnapshot.revision + 1,
              projected: currentSnapshot.projected
                ? { ...currentSnapshot.projected, profiles: nextProfiles }
                : currentSnapshot.projected,
              profileDirs: nextProfileDirs,
            };
          }
          return {
            revision: currentSnapshot.revision,
            rebased: false,
            appliedCount: ops.length,
            snapshot: currentSnapshot,
          };
        }),
        subscribe: vi.fn(async (listener) => {
          onEvent = listener;
          return () => {
            onEvent = null;
          };
        }),
      };

      const stop = startBrowserRegistryBridge(store, {
        transport,
        storage,
        deviceSeed: "dev-new",
      });

      await vi.waitFor(() => expect(store.getState().registryMode).toBe("registry"));
      expect(areBrowserProfilesRegistryBacked()).toBe(true);

      // Legacy `profiles` stripped from `ferryx.settings.browser`, other settings preserved!
      const rawSettings = JSON.parse(storage.getItem(BROWSER_SETTINGS_STORAGE_KEY) ?? "{}") as Record<string, unknown>;
      expect(rawSettings.profiles).toBeUndefined();
      expect(rawSettings.homePage).toBe("https://home.example/");

      // `loadBrowserSettings()` reads profiles from the registry (including built-in Private).
      const settings = loadBrowserSettings(storage);
      expect(settings.profiles.map((p) => p.name)).toEqual(["Default", "Private", "Work"]);

      // Adding a profile through browserSettings dispatches CreateProfile + SetProfileDir to daemon.
      const saved = saveBrowserSettings(
        { profiles: [...settings.profiles, { id: "qa", name: "QA" }] },
        storage,
      );
      const qaProfile = saved.profiles.find((p) => p.name === "QA");
      expect(qaProfile).toBeDefined();
      expect(isUuid(qaProfile!.id)).toBe(true);
      await store.flushRegistryOps();
      expect(transport.apply).toHaveBeenCalledWith(
        expect.arrayContaining([
          expect.objectContaining({ op: "createProfile", profileId: qaProfile!.id, name: "QA" }),
          expect.objectContaining({ op: "setProfileDir", profileId: qaProfile!.id, dirId: "qa" }),
        ]),
        expect.any(Number),
      );
      expect(loadBrowserSettings(storage).profiles.find((p) => p.name === "QA")?.id).toBe(qaProfile!.id);

      // Remote daemon change event triggers snapshot pull and updates store.
      currentSnapshot = makeSnapshot({
        revision: 10,
        projected: {
          profiles: [
            { profileId: DEFAULT_PROFILE_ID, name: "Default", rank: "", createdAt: 100 },
            { profileId: "remote-prof", name: "Synced Profile", rank: "V", createdAt: 3_000 },
          ],
          spaces: [
            {
              spaceId: DEFAULT_SPACE_ID,
              name: "Personal",
              color: "#6C8CFF",
              profileId: DEFAULT_PROFILE_ID,
              rank: "V",
              createdAt: 100,
            },
          ],
          folders: [],
          tabs: [],
        },
      });
      (onEvent as ((ev: { revision: number }) => void) | null)?.({ revision: 10 });
      await vi.waitFor(() => expect(store.getState().registryRevision).toBe(10));
      expect(selectProfileList(store.getState()).map((p) => p.name)).toEqual(["Default", "Synced Profile"]);

      stop();
      expect(areBrowserProfilesRegistryBacked()).toBe(false);
    });

    it("promotes a device-local agent tab into a shared tab via keepAgentTab", async () => {
      const applyMock = vi.fn().mockResolvedValue({ revision: 4, applied: 1 });
      const store = createBrowserStore({ storage, now: () => 20_000 });
      store.attachRegistry({
        apply: applyMock,
        localDeviceId: "dev-laptop",
      });
      store.hydrateFromRegistrySnapshot(
        makeSnapshot({
          revision: 3,
          agentTabs: [
            {
              tabId: "agent-tab-keep",
              browserId: "headless-42",
              owner: "headless",
              state: "live",
              isAgentTab: true,
              url: "https://agent-keep.example/",
              title: "Agent Keep",
              updatedAt: 19_000,
            },
          ],
        }),
      );
      expect(selectAgentTabs(store.getState())).toHaveLength(1);

      const kept = store.keepAgentTab("agent-tab-keep");
      expect(kept.ok).toBe(true);
      if (kept.ok) {
        expect(selectAgentTabs(store.getState())).toHaveLength(0);
        expect(store.getState().tabs[kept.value.browserId]).toMatchObject({
          url: "https://agent-keep.example/",
          title: "Agent Keep",
          liveBrowserId: "headless-42",
        });
        await store.flushRegistryOps();
        expect(applyMock).toHaveBeenCalledWith(
          expect.arrayContaining([
            expect.objectContaining({
              op: "keepAgentTab",
              tabId: "agent-tab-keep",
              newTabId: kept.value.browserId,
            }),
          ]),
          expect.any(Number),
        );
      }
    });
  });
});
