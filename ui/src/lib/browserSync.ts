import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";

import {
  BROWSER_SETTINGS_EVENT,
  DEFAULT_BROWSER_SETTINGS,
  loadBrowserSettings,
  saveBrowserSettings,
  type BrowserSettingsState,
} from "./browserSettings";
import { localized, tr } from "../mail/app/i18n/language";
import { browserStore, selectSpaceList, type BrowserStoreState } from "../state/browserStore";

/** End-to-end encrypted browser sync (src-tauri/src/ipc/browser_sync.rs, docs/browser/SYNC.md). */

export const BROWSER_SYNC_CHANGED_EVENT = "browser_sync_changed";

export type BrowserSyncError = { code: string; message: string; at: number };

export type BrowserSyncLifecycleState =
  | "synced"
  | "disabled"
  | "needsKey"
  | "accountMismatch"
  | "signedOut"
  | "offline"
  | "pausedOldApp";

export type BrowserSyncStatus = {
  signedIn: boolean;
  enabled: boolean;
  hasKey: boolean;
  accountId: string;
  deviceId: string;
  deviceName: string;
  lastSyncAt: number | null;
  lastError: BrowserSyncError | null;
  state?: BrowserSyncLifecycleState;
  optedOut?: boolean;
  daemonCursor?: number;
  stateCursor?: number;
  pausedByOldApp?: boolean;
  longPollSupported?: boolean;
  lockHeld?: boolean;
  previousAccountId?: string | null;
};

export type BrowserSyncDevice = { deviceId: string; name: string; createdAt: number; lastSeenAt: number };

export type BrowserSyncMeta = {
  accountId: string;
  keyId: string | null;
  cursor: number;
  usedBytes: number;
  recordCount: number;
  quotaBytes: number;
  quotaRecords: number;
  devices: BrowserSyncDevice[];
};

export type BrowserSyncEnableOutcome =
  | { outcome: "created"; recoverySecret?: string; recoverySecretRedacted?: boolean }
  | { outcome: "joined" }
  | { outcome: "needsKey" };

export type BrowserSyncReport = {
  pulled: number;
  uploaded: number;
  undecryptable: number;
  conflictsRetried: number;
  bookmarksChanged: boolean;
  historyChanged: boolean;
  settingsChanged: boolean;
  tabsChanged: boolean;
  sharedChanged?: boolean;
  keysShared: number;
  keyShareError?: string;
};

export type SyncedTab = { url: string; title: string; section: string };
export type SyncedSpace = { id: string; name: string; color: string; icon?: string; tabs: SyncedTab[] };
export type SyncedDeviceTabs = { deviceId: string; deviceName: string; updatedAt: number; spaces: SyncedSpace[] };

export type BrowserSyncChange = { report?: BrowserSyncReport; error?: { code: string; message: string } };

/** Settings that mean the same on every device; mirrors `SYNCED_SETTING_KEYS` on the host. */
export const SYNCED_BROWSER_SETTING_KEYS = [
  "homePage",
  "searchEngine",
  "defaultZoom",
  "restoreTabsOnLaunch",
  "rememberBrowsingHistory",
  "openLinksInBuiltInBrowser",
  "linkClickTarget",
  "modifierClickTarget",
  "shiftOpensSystemBrowser",
  "showTerminalLinkActions",
  "localhostWorktreeLabels",
  "askWhereToSave",
  "searchSuggestions",
  "showBookmarkBar",
] as const satisfies readonly (keyof BrowserSettingsState)[];

const SYNC_ERROR_TEXT: Record<string, string> = localized<Record<string, string>>({
  en: {
    SYNC_NOT_SIGNED_IN: "Sign in to your Ferryx account to use sync.",
    SYNC_DISABLED: "Sync is off on this device.",
    SYNC_NEEDS_KEY: "This device doesn't have the sync key yet.",
    SYNC_KEY_CHANGED: "The sync key was reset on another device. Enter the new recovery secret.",
    SYNC_ACCOUNT_CHANGED: "This device is signed in to a different account. Turn sync off and on again.",
    SYNC_INVALID_RECOVERY_SECRET: "That recovery secret isn't valid. Check it and try again.",
    SYNC_RECOVERY_MISMATCH: "That recovery secret belongs to an older or different sync key.",
    SYNC_CONFLICT: "Another device was syncing at the same time. Sync will try again.",
    SYNC_QUOTA_EXCEEDED: "Sync storage for this account is full.",
    SYNC_VAULT_UNAVAILABLE: "The vault isn't reachable, so the key can't be shared with other devices yet.",
    SYNC_NETWORK: "The sync server can't be reached. Sync will retry.",
    SYNC_LOCAL_STORAGE: "Sync data on this device couldn't be read or written.",
    SYNC_LOCK_HELD: "Another Ferryx process is currently syncing this device.",
    BROWSER_SYNC_PAUSED_OLD_APP: "Sync is paused while an older Ferryx app is open.",
    DAEMON_UPGRADE_REQUIRED: "Update the Ferryx background service to use unified machine removal.",
    VAULT_PRESENCE_DENIED: "Confirmation was cancelled or timed out.",
  },
  ko: {
    SYNC_NOT_SIGNED_IN: "동기화를 사용하려면 Ferryx 계정에 로그인하세요.",
    SYNC_DISABLED: "이 기기에서 동기화가 꺼져 있습니다.",
    SYNC_NEEDS_KEY: "이 기기에 아직 동기화 키가 없습니다.",
    SYNC_KEY_CHANGED: "다른 기기에서 동기화 키가 재설정되었습니다. 새 복구 키를 입력하세요.",
    SYNC_ACCOUNT_CHANGED: "이 기기가 다른 계정에 로그인되어 있습니다. 동기화를 껐다가 다시 켜세요.",
    SYNC_INVALID_RECOVERY_SECRET: "올바른 복구 키가 아닙니다. 확인한 뒤 다시 시도하세요.",
    SYNC_RECOVERY_MISMATCH: "이전 동기화 키 또는 다른 동기화 키의 복구 키입니다.",
    SYNC_CONFLICT: "다른 기기가 동시에 동기화하고 있었습니다. 동기화를 다시 시도합니다.",
    SYNC_QUOTA_EXCEEDED: "이 계정의 동기화 저장 공간이 가득 찼습니다.",
    SYNC_VAULT_UNAVAILABLE: "보관함에 연결할 수 없어 아직 다른 기기와 키를 공유할 수 없습니다.",
    SYNC_NETWORK: "동기화 서버에 연결할 수 없습니다. 동기화를 다시 시도합니다.",
    SYNC_LOCAL_STORAGE: "이 기기의 동기화 데이터를 읽거나 쓰지 못했습니다.",
    SYNC_LOCK_HELD: "다른 Ferryx 프로세스가 현재 이 기기를 동기화하고 있습니다.",
    BROWSER_SYNC_PAUSED_OLD_APP: "이전 버전의 Ferryx 앱이 열려 있어 동기화가 일시 중지되었습니다.",
    DAEMON_UPGRADE_REQUIRED: "통합 기기 제거 기능을 사용하려면 Ferryx 백그라운드 서비스를 업데이트하세요.",
    VAULT_PRESENCE_DENIED: "확인이 취소되었거나 시간이 초과되었습니다.",
  },
});

/** Plain words for a sync error code; unknown codes fall back to a generic sentence. */
export function browserSyncErrorText(code: string): string {
  return (
    SYNC_ERROR_TEXT[code] ??
    tr("Couldn't sync browser data. Try again.", "브라우저 데이터를 동기화하지 못했습니다. 다시 시도하세요.")
  );
}

export type SidebarSyncAttentionKind =
  | "signedOut"
  | "needsKey"
  | "offline"
  | "accountMismatch"
  | "error";

export type SidebarSyncAttention = {
  kind: SidebarSyncAttentionKind;
  label: string;
  detail: string;
  actionLabel: string;
  settingsSection: "account" | "browser";
};

/**
 * Derives whether the browser sidebar should display a compact sync attention badge.
 * Returns `null` when sync is healthy (`synced`), intentionally off (`disabled` / `optedOut`),
 * paused for compatibility (`pausedOldApp`), or unavailable.
 */
export function deriveSidebarSyncAttention(
  status: BrowserSyncStatus | null,
): SidebarSyncAttention | null {
  if (!status) return null;
  if (status.state === "synced" || status.state === "disabled" || status.state === "pausedOldApp") {
    return null;
  }
  if (status.optedOut && !status.enabled) return null;

  if (status.state === "signedOut" || !status.signedIn) {
    return {
      kind: "signedOut",
      label: "Not signed in",
      detail: "Sign in to sync your browser spaces, tabs, and profiles.",
      actionLabel: "Sign in",
      settingsSection: "account",
    };
  }
  if (status.state === "accountMismatch" || status.lastError?.code === "SYNC_ACCOUNT_CHANGED") {
    return {
      kind: "accountMismatch",
      label: "Account changed",
      detail: browserSyncErrorText("SYNC_ACCOUNT_CHANGED"),
      actionLabel: "Review",
      settingsSection: "browser",
    };
  }
  if (
    status.state === "needsKey"
    || (status.enabled && !status.hasKey)
    || status.lastError?.code === "SYNC_NEEDS_KEY"
    || status.lastError?.code === "SYNC_KEY_CHANGED"
  ) {
    return {
      kind: "needsKey",
      label: "Sync needs key",
      detail: "Approve this device or enter your recovery secret to sync.",
      actionLabel: "Unlock",
      settingsSection: "browser",
    };
  }
  if (status.state === "offline" || status.lastError?.code === "SYNC_NETWORK") {
    return {
      kind: "offline",
      label: "Sync offline",
      detail: "Working locally. Changes will sync automatically once back online.",
      actionLabel: "Details",
      settingsSection: "browser",
    };
  }
  if (status.enabled && status.hasKey && status.lastError) {
    return {
      kind: "error",
      label: "Sync attention",
      detail: browserSyncErrorText(status.lastError.code),
      actionLabel: "Details",
      settingsSection: "browser",
    };
  }
  return null;
}

export function getBrowserSyncStatus(): Promise<BrowserSyncStatus> {
  return invoke<BrowserSyncStatus>("cmd_browser_sync_status");
}
export function getBrowserSyncDevices(): Promise<BrowserSyncMeta> {
  return invoke<BrowserSyncMeta>("cmd_browser_sync_devices");
}
export function enableBrowserSync(
  deviceName: string,
  adoptDifferentAccount?: boolean,
): Promise<BrowserSyncEnableOutcome> {
  return invoke<BrowserSyncEnableOutcome>("cmd_browser_sync_enable", {
    deviceName,
    ...(adoptDifferentAccount ? { adoptDifferentAccount: true } : {}),
  });
}
export function disableBrowserSync(deleteServerData: boolean): Promise<void> {
  return invoke<void>("cmd_browser_sync_disable", { deleteServerData });
}
export function recoverBrowserSync(secret: string): Promise<void> {
  return invoke<void>("cmd_browser_sync_recover", { secret });
}
export function resetBrowserSyncKey(): Promise<string> {
  return invoke<string>("cmd_browser_sync_reset_key");
}
export function getBrowserSyncRecoverySecret(): Promise<string> {
  return invoke<string>("cmd_browser_sync_recovery_secret");
}
export function syncBrowserNow(): Promise<BrowserSyncReport | null> {
  return invoke<BrowserSyncReport | null>("cmd_browser_sync_now");
}
export function removeBrowserSyncDevice(deviceId: string): Promise<void> {
  return invoke<void>("cmd_browser_sync_remove_device", { deviceId });
}
export function getSyncedDeviceTabs(): Promise<SyncedDeviceTabs[]> {
  return invoke<SyncedDeviceTabs[]>("cmd_browser_sync_remote_tabs");
}
export function onBrowserSyncChanged(listener: (change: BrowserSyncChange) => void): Promise<UnlistenFn> {
  return listen<BrowserSyncChange>(BROWSER_SYNC_CHANGED_EVENT, (event) => listener(event.payload));
}

/** This device's open Spaces and tabs as the host syncs them: no private tabs, web pages only. */
export function syncedSpacesFrom(state: BrowserStoreState): SyncedSpace[] {
  const tabs = Object.values(state.tabs);
  return selectSpaceList(state).map((space) => ({
    id: space.id,
    name: space.name,
    color: space.color,
    ...(space.icon ? { icon: space.icon } : {}),
    tabs: tabs
      .filter((tab) => tab.spaceId === space.id && !tab.private && /^https?:\/\//i.test(tab.url))
      .sort((left, right) => left.order - right.order)
      .map((tab) => ({ url: tab.url, title: tab.title, section: tab.section })),
  }));
}

function syncedSettingsFrom(settings: BrowserSettingsState): Record<string, unknown> {
  return Object.fromEntries(SYNCED_BROWSER_SETTING_KEYS.map((key) => [key, settings[key]]));
}

/** Applies synced values that differ from the local ones; returns whether anything changed. */
export function applySyncedBrowserSettings(synced: Record<string, unknown>): boolean {
  const current = loadBrowserSettings();
  const patch: Partial<Record<string, unknown>> = {};
  for (const key of SYNCED_BROWSER_SETTING_KEYS) {
    if (key in synced && JSON.stringify(synced[key]) !== JSON.stringify(current[key])) patch[key] = synced[key];
  }
  if (Object.keys(patch).length === 0) return false;
  saveBrowserSettings(patch as Partial<BrowserSettingsState>);
  return true;
}

const PUBLISH_DEBOUNCE_MS = 2000;

/** Invokes a host command, turning a synchronous throw into a rejection. */
function call<T>(command: string, args?: Record<string, unknown>): Promise<T> {
  return Promise.resolve().then(() => invoke<T>(command, args));
}

/**
 * Keeps the host's sync state in step with this window: publishes the open Spaces and tabs and
 * the browser settings after they change, and applies settings that arrive from other devices.
 * The host ignores both while sync is off. Returns a disposer.
 */
export function startBrowserSyncBridge(onError: (error: unknown) => void = () => {}): () => void {
  let disposed = false;
  let tabsTimer: ReturnType<typeof setTimeout> | null = null;
  let lastTabs = "";

  const publishSettings = (settings: BrowserSettingsState) => {
    call<Record<string, unknown> | null>("cmd_browser_sync_publish_settings", {
      values: syncedSettingsFrom(settings),
      defaults: syncedSettingsFrom(DEFAULT_BROWSER_SETTINGS),
    })
      .then((synced) => {
        if (!disposed && synced && typeof synced === "object") applySyncedBrowserSettings(synced);
      })
      .catch(onError);
  };

  const publishTabs = () => {
    tabsTimer = null;
    const state = browserStore.getState();
    // When backed by `browserRegistryV1`, the daemon owns shared tab sync and also mirrors the
    // legacy per-device `tabs` record itself from `registry.sqlite`.
    if (state.registryMode === "registry") return;
    const spaces = syncedSpacesFrom(state);
    const serialized = JSON.stringify(spaces);
    if (serialized === lastTabs) return;
    lastTabs = serialized;
    call<void>("cmd_browser_sync_publish_tabs", { spaces }).catch(onError);
  };

  const scheduleTabs = () => {
    if (tabsTimer === null) tabsTimer = setTimeout(publishTabs, PUBLISH_DEBOUNCE_MS);
  };

  const onSettings = (event: Event) => {
    const detail = (event as CustomEvent<BrowserSettingsState>).detail;
    publishSettings(detail ?? loadBrowserSettings());
  };

  publishSettings(loadBrowserSettings());
  publishTabs();
  const unsubscribe = browserStore.subscribe(scheduleTabs);
  window.addEventListener(BROWSER_SETTINGS_EVENT, onSettings);
  const changed = Promise.resolve()
    .then(() =>
      onBrowserSyncChanged((change) => {
        if (disposed || !change.report) return;
        // A cycle ran: sync may have just been turned on, so offer the current state again, and
        // the reply carries any settings that arrived from other devices.
        lastTabs = "";
        publishTabs();
        publishSettings(loadBrowserSettings());
      }),
    )
    .catch((error: unknown) => {
      onError(error);
      return null;
    });

  return () => {
    disposed = true;
    if (tabsTimer !== null) clearTimeout(tabsTimer);
    unsubscribe();
    window.removeEventListener(BROWSER_SETTINGS_EVENT, onSettings);
    void changed.then((unlisten) => unlisten?.());
  };
}
