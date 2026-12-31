import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import { toast } from "sonner";
import { tr } from "../mail/app/i18n/language";
import { toastError } from "./toastError";

import {
  isBuiltInBrowserProfileId,
  setRegistryProfileMutationHandler,
  setRegistryProfiles,
  stripProfilesFromBrowserSettingsStorage,
  type BrowserProfile,
} from "./browserSettings";
import {
  BROWSER_REGISTRY_CHANGED_EVENT,
  isDaemonUpgradeRequiredError,
  prepareLocalRegistryImport,
  type BrowserRegistryApplyResult,
  type BrowserRegistryChangedEvent,
  type BrowserRegistryOp,
  type BrowserRegistrySnapshot,
} from "./browserRegistryModel";
import { getOrCreateInstallationId } from "./storageKeys";
import type {
  BrowserArchiveEntry,
  BrowserRegistryBridge,
  BrowserRegistryRefusal,
  BrowserStore,
} from "../state/browserStore";

export * from "./browserRegistryModel";

export function getBrowserRegistry(since?: number): Promise<BrowserRegistrySnapshot> {
  return invoke<BrowserRegistrySnapshot>("cmd_browser_registry_get", { since: since ?? null });
}

export function applyBrowserRegistry(
  ops: BrowserRegistryOp[],
  baseRevision?: number,
): Promise<BrowserRegistryApplyResult> {
  return invoke<BrowserRegistryApplyResult>("cmd_browser_registry_apply", {
    ops,
    baseRevision: baseRevision ?? null,
  });
}

export function listLocalBrowserProfileDirs(): Promise<string[]> {
  return invoke<string[]>("cmd_browser_registry_local_profile_dirs");
}

export function onBrowserRegistryChanged(
  listener: (event: BrowserRegistryChangedEvent) => void,
): Promise<UnlistenFn> {
  return listen<BrowserRegistryChangedEvent>(BROWSER_REGISTRY_CHANGED_EVENT, (event) => listener(event.payload));
}

export type BrowserRegistryTransport = {
  get: (since?: number) => Promise<BrowserRegistrySnapshot>;
  apply: (ops: BrowserRegistryOp[], baseRevision?: number) => Promise<BrowserRegistryApplyResult>;
  listLocalProfileDirs?: () => Promise<string[]>;
  subscribe?: (listener: (event: BrowserRegistryChangedEvent) => void) => Promise<UnlistenFn>;
  fetchDeviceNames?: () => Promise<{ localDeviceId?: string; deviceNames: Record<string, string> }>;
};

export type StartBrowserRegistryBridgeOptions = {
  transport?: BrowserRegistryTransport;
  storage?: Storage | null;
  deviceSeed?: string;
  onRefusal?: (refusal: BrowserRegistryRefusal) => void;
  onError?: (error: unknown) => void;
  onRemoteTabClosed?: (entry: BrowserArchiveEntry, liveBrowserId?: string) => void;
  onCloseLocalSession?: (liveBrowserId: string) => void;
};

function defaultStorage(): Storage | null {
  if (typeof window === "undefined") return null;
  try {
    return window.localStorage;
  } catch {
    return null;
  }
}

async function fetchSyncDeviceDirectory(): Promise<{ localDeviceId?: string; deviceNames: Record<string, string> }> {
  const deviceNames: Record<string, string> = {};
  let localDeviceId: string | undefined;
  try {
    const status = await invoke<{ deviceId?: string; deviceName?: string; enabled?: boolean }>("cmd_browser_sync_status");
    if (status?.deviceId) {
      localDeviceId = status.deviceId;
      if (status.deviceName) deviceNames[status.deviceId] = status.deviceName;
    }
    if (status?.enabled) {
      const meta = await invoke<{ devices?: Array<{ deviceId: string; name: string }> }>("cmd_browser_sync_devices");
      for (const device of meta?.devices ?? []) {
        if (device.deviceId && device.name) deviceNames[device.deviceId] = device.name;
      }
    }
  } catch {
    // Device names are optional; closedOnMachine falls back to the device id when offline/signed out.
  }
  return { localDeviceId, deviceNames };
}

/**
 * Connects `store` to the daemon-owned browser registry (`browserRegistryV1`):
 * - Older daemons (`DAEMON_UPGRADE_REQUIRED`) or non-Tauri runtimes leave `store` in local mode
 *   unchanged.
 * - On `browserRegistryV1`, performs the idempotent one-time local import (backing up
 *   `ferryx.browser.store:v1.pre-sync` and moving profiles out of `ferryx.settings.browser`),
 *   hydrates shared state + device-local `agentTabs` + `profileDirs`, listens to
 *   `browserRegistryChanged`, and forwards mutating actions with optimistic apply + rollback.
 */
export function startBrowserRegistryBridge(
  store: BrowserStore,
  options: StartBrowserRegistryBridgeOptions = {},
): () => void {
  let disposed = false;
  let detachStore: (() => void) | null = null;
  let unlistenChanged: UnlistenFn | null = null;
  let unsubscribeProfiles: (() => void) | null = null;
  let refreshInFlight = false;
  let refreshQueued = false;
  let lastRevision: number | undefined;
  let localDeviceId: string | undefined;
  let deviceNames: Record<string, string> = {};

  const storage = options.storage === undefined ? defaultStorage() : options.storage;
  const transport: BrowserRegistryTransport = options.transport ?? {
    get: getBrowserRegistry,
    apply: applyBrowserRegistry,
    listLocalProfileDirs: listLocalBrowserProfileDirs,
    subscribe: onBrowserRegistryChanged,
    fetchDeviceNames: fetchSyncDeviceDirectory,
  };
  const onRefusal = options.onRefusal ?? ((refusal: BrowserRegistryRefusal) => {
    toastError(refusal, tr("Couldn't sync the browser change.", "브라우저 변경 사항을 동기화하지 못했습니다."));
  });
  const onRemoteTabClosed = (entry: BrowserArchiveEntry, liveBrowserId?: string) => {
    if (liveBrowserId) {
      options.onCloseLocalSession?.(liveBrowserId);
    }
    if (options.onRemoteTabClosed) {
      options.onRemoteTabClosed(entry, liveBrowserId);
      return;
    }
    const machine = entry.closedOnMachine?.trim() || "another device";
    toast.info(`Closed on ${machine}`, {
      action: {
        label: "Undo",
        onClick: () => {
          store.undoRemoteClose(entry.tab.browserId);
        },
      },
    });
  };

  const syncProfilesToSettings = () => {
    const state = store.getState();
    if (state.registryMode !== "registry" || !state.profiles) return;
    const list: BrowserProfile[] = Object.values(state.profiles)
      .sort((a, b) => a.order - b.order || a.id.localeCompare(b.id))
      .map((profile) => ({ id: profile.id, name: profile.name }));
    setRegistryProfiles(list);
  };

  const handleSettingsProfileMutation = (
    previous: readonly BrowserProfile[],
    next: readonly BrowserProfile[],
  ) => {
    const prevById = new Map(previous.map((profile) => [profile.id, profile]));
    const nextById = new Map(next.map((profile) => [profile.id, profile]));
    for (const profile of next) {
      if (isBuiltInBrowserProfileId(profile.id)) continue;
      const existing = prevById.get(profile.id);
      if (!existing) {
        store.createProfile({ name: profile.name, dirId: profile.id });
      } else if (existing.name !== profile.name) {
        store.renameProfile(profile.id, profile.name);
      }
    }
    for (const profile of previous) {
      if (isBuiltInBrowserProfileId(profile.id)) continue;
      if (!nextById.has(profile.id)) {
        store.deleteProfile(profile.id);
      }
    }
  };

  const pullSnapshot = async (forceFull = false) => {
    if (disposed) return;
    if (refreshInFlight) {
      refreshQueued = true;
      return;
    }
    refreshInFlight = true;
    try {
      const snapshot = await transport.get(forceFull ? undefined : lastRevision);
      if (disposed) return;
      lastRevision = snapshot.revision;
      if (!snapshot.unchanged) {
        store.hydrateFromRegistrySnapshot(snapshot, { localDeviceId, deviceNames });
        syncProfilesToSettings();
      }
    } catch (error) {
      if (!disposed && !isDaemonUpgradeRequiredError(error)) {
        options.onError?.(error);
      }
    } finally {
      refreshInFlight = false;
      if (refreshQueued && !disposed) {
        refreshQueued = false;
        void pullSnapshot(false);
      }
    }
  };

  void (async () => {
    try {
      const initial = await transport.get(undefined);
      if (disposed) return;

      const deviceSeed = options.deviceSeed ?? getOrCreateInstallationId(storage);
      localDeviceId = deviceSeed;

      if (transport.fetchDeviceNames) {
        const dir = await transport.fetchDeviceNames().catch(() => ({ localDeviceId: undefined, deviceNames: {} }));
        if (disposed) return;
        if (dir.localDeviceId) localDeviceId = dir.localDeviceId;
        deviceNames = dir.deviceNames;
      }

      const localProfileDirs = transport.listLocalProfileDirs
        ? await transport.listLocalProfileDirs().catch(() => undefined)
        : undefined;
      if (disposed) return;

      const prepared = prepareLocalRegistryImport({
        storage,
        deviceSeed,
        machineId: localDeviceId,
        localProfileDirIds: localProfileDirs,
      });

      let activeSnapshot = initial;
      if (prepared.hasPreSyncData) {
        const applied = await transport.apply([prepared.importOp], initial.revision);
        if (disposed) return;
        activeSnapshot = applied.snapshot;
        if (applied.appliedCount > 0) {
          store.remapLocalIds({
            spaceIdMap: prepared.spaceIdMap,
            tabIdMap: prepared.tabIdMap,
          });
        }
      }
      stripProfilesFromBrowserSettingsStorage(storage);

      const bridge: BrowserRegistryBridge = {
        apply: transport.apply,
        get: transport.get,
        localDeviceId,
        getDeviceNames: () => deviceNames,
        onRefusal,
        onRemoteTabClosed,
      };
      detachStore = store.attachRegistry(bridge);
      lastRevision = activeSnapshot.revision;
      store.hydrateFromRegistrySnapshot(activeSnapshot, { localDeviceId, deviceNames });
      setRegistryProfileMutationHandler(handleSettingsProfileMutation);
      syncProfilesToSettings();
      unsubscribeProfiles = store.subscribe(syncProfilesToSettings);

      if (transport.subscribe) {
        try {
          const disposeListener = await transport.subscribe((event) => {
            if (disposed) return;
            if (event?.resync || lastRevision === undefined || event.revision > lastRevision) {
              void pullSnapshot(Boolean(event?.resync));
            }
          });
          if (disposed) disposeListener();
          else unlistenChanged = disposeListener;
        } catch (error) {
          options.onError?.(error);
        }
      }
    } catch (error) {
      if (!isDaemonUpgradeRequiredError(error)) {
        options.onError?.(error);
      }
    }
  })();

  return () => {
    disposed = true;
    unlistenChanged?.();
    unsubscribeProfiles?.();
    detachStore?.();
    setRegistryProfileMutationHandler(null);
    setRegistryProfiles(null);
  };
}
