import { useCallback, useEffect, useState, useSyncExternalStore } from "react";

import { getAccountSidebarView, useAccountSidebarDocument } from "./accountSidebarView";
import {
  GENERAL_SETTINGS_STORAGE_KEY,
  SIDEBAR_OPEN_STORAGE_KEY,
  SIDEBAR_REVEAL_ON_WORKTREE_CREATE_STORAGE_KEY,
  SIDEBAR_SHOW_WORKTREES_STORAGE_KEY,
  getMigratedItem,
} from "./storageKeys";

export type SessionRestorePolicy = "lazy" | "activeOnly" | "eager";

export type GeneralSettings = {
  /** Ask before closing a single tab or pane whose shell or agent still runs. */
  confirmCloseTab: boolean;
  sessionRestorePolicy: SessionRestorePolicy;
  featureTipsEnabled: boolean;
  starNagEnabled: boolean;
};

export const DEFAULT_GENERAL_SETTINGS: GeneralSettings = {
  confirmCloseTab: true,
  sessionRestorePolicy: "lazy",
  featureTipsEnabled: true,
  starNagEnabled: true,
};

export const GENERAL_SETTINGS_EVENT = "ferryx:general-settings";
/**
 * Schema marker written into the stored blob. Blobs without it predate the close confirmation being
 * on by default: every save wrote `confirmCloseTab`, so a stored `false` there is the old implicit
 * default, not a choice.
 */
const GENERAL_SETTINGS_VERSION = 2;

function normalizeGeneralSettings(value: unknown): GeneralSettings {
  const source = typeof value === "object" && value !== null
    ? value as {
        confirmCloseTab?: unknown;
        sessionRestorePolicy?: unknown;
        featureTipsEnabled?: unknown;
        starNagEnabled?: unknown;
      }
    : {};
  const sessionRestorePolicy: SessionRestorePolicy = source.sessionRestorePolicy === "activeOnly" || source.sessionRestorePolicy === "eager"
    ? source.sessionRestorePolicy
    : "lazy";
  return {
    confirmCloseTab: typeof source.confirmCloseTab === "boolean"
      ? source.confirmCloseTab
      : DEFAULT_GENERAL_SETTINGS.confirmCloseTab,
    sessionRestorePolicy,
    featureTipsEnabled: typeof source.featureTipsEnabled === "boolean"
      ? source.featureTipsEnabled
      : DEFAULT_GENERAL_SETTINGS.featureTipsEnabled,
    starNagEnabled: typeof source.starNagEnabled === "boolean"
      ? source.starNagEnabled
      : DEFAULT_GENERAL_SETTINGS.starNagEnabled,
  };
}

function browserStorage(): Storage | null {
  if (typeof window === "undefined") return null;
  try {
    return window.localStorage;
  } catch {
    return null;
  }
}

export function loadGeneralSettings(storage: Storage | null = browserStorage()): GeneralSettings {
  try {
    const raw = getMigratedItem(GENERAL_SETTINGS_STORAGE_KEY, storage);
    if (!raw) return { ...DEFAULT_GENERAL_SETTINGS };
    const stored = JSON.parse(raw) as { version?: unknown } | null;
    const settings = normalizeGeneralSettings(stored);
    return stored?.version === GENERAL_SETTINGS_VERSION
      ? settings
      : { ...settings, confirmCloseTab: DEFAULT_GENERAL_SETTINGS.confirmCloseTab };
  } catch {
    return { ...DEFAULT_GENERAL_SETTINGS };
  }
}

export function saveGeneralSettings(
  patch: Partial<GeneralSettings>,
  storage: Storage | null = browserStorage(),
): GeneralSettings {
  const next = normalizeGeneralSettings({ ...loadGeneralSettings(storage), ...patch });
  try {
    storage?.setItem(GENERAL_SETTINGS_STORAGE_KEY, JSON.stringify({ ...next, version: GENERAL_SETTINGS_VERSION }));
  } catch (error) {
    console.warn("Failed to persist general settings", error);
  }
  if (typeof window !== "undefined") {
    window.dispatchEvent(new CustomEvent<GeneralSettings>(GENERAL_SETTINGS_EVENT, { detail: next }));
  }
  return next;
}

export function resetGeneralSettings(storage: Storage | null = browserStorage()): GeneralSettings {
  try {
    storage?.removeItem(GENERAL_SETTINGS_STORAGE_KEY);
  } catch (error) {
    console.warn("Failed to reset general settings", error);
  }
  const next = { ...DEFAULT_GENERAL_SETTINGS };
  if (typeof window !== "undefined") {
    window.dispatchEvent(new CustomEvent<GeneralSettings>(GENERAL_SETTINGS_EVENT, { detail: next }));
  }
  return next;
}

export function loadSidebarOpenStartup(storage: Storage | null = browserStorage()): boolean {
  try {
    const raw = getMigratedItem(SIDEBAR_OPEN_STORAGE_KEY, storage);
    return raw !== null ? raw !== "false" : true;
  } catch {
    return true;
  }
}

export function saveSidebarOpenStartup(open: boolean, storage: Storage | null = browserStorage()): boolean {
  try {
    storage?.setItem(SIDEBAR_OPEN_STORAGE_KEY, String(open));
  } catch (error) {
    console.warn("Failed to persist sidebar open startup preference", error);
  }
  return open;
}

/**
 * Whether creating a worktree opens the sidebar and expands that project's group. Defaults to on;
 * only an explicit "false" turns it off, so a missing or unreadable value keeps the familiar
 * behaviour.
 */
export function loadRevealOnWorktreeCreate(storage: Storage | null = browserStorage()): boolean {
  try {
    const raw = getMigratedItem(SIDEBAR_REVEAL_ON_WORKTREE_CREATE_STORAGE_KEY, storage);
    return raw !== null ? raw !== "false" : true;
  } catch {
    return true;
  }
}

export function saveRevealOnWorktreeCreate(reveal: boolean, storage: Storage | null = browserStorage()): boolean {
  try {
    storage?.setItem(SIDEBAR_REVEAL_ON_WORKTREE_CREATE_STORAGE_KEY, String(reveal));
  } catch (error) {
    console.warn("Failed to persist worktree reveal preference", error);
  }
  return reveal;
}

const SIDEBAR_SHOW_WORKTREES_EVENT = "ferryx:sidebar-show-worktrees";

/** Worktrees stay hidden in the sidebar until the owner turns this on. */
export function loadSidebarShowWorktrees(storage: Storage | null = browserStorage()): boolean {
  try {
    return storage?.getItem(SIDEBAR_SHOW_WORKTREES_STORAGE_KEY) === "true";
  } catch {
    return false;
  }
}

export function saveSidebarShowWorktrees(show: boolean, storage: Storage | null = browserStorage()): boolean {
  try {
    storage?.setItem(SIDEBAR_SHOW_WORKTREES_STORAGE_KEY, String(show));
  } catch (error) {
    console.warn("Failed to persist sidebar worktree visibility", error);
  }
  // The owner's choice follows the account while its sidebar document is the source.
  getAccountSidebarView()?.apply({ type: "setShowWorktrees", value: show });
  if (typeof window !== "undefined") window.dispatchEvent(new Event(SIDEBAR_SHOW_WORKTREES_EVENT));
  return show;
}

function subscribeSidebarShowWorktrees(listener: () => void): () => void {
  const onStorage = (event: StorageEvent) => {
    if (event.key === SIDEBAR_SHOW_WORKTREES_STORAGE_KEY || event.key === null) listener();
  };
  window.addEventListener("storage", onStorage);
  window.addEventListener(SIDEBAR_SHOW_WORKTREES_EVENT, listener);
  return () => {
    window.removeEventListener("storage", onStorage);
    window.removeEventListener(SIDEBAR_SHOW_WORKTREES_EVENT, listener);
  };
}

/**
 * Live value: toggling it in Settings shows or hides worktrees without a reload. The account
 * document's value, once one machine chose it, wins over this desktop's own.
 */
export function useSidebarShowWorktrees(): boolean {
  const local = useSyncExternalStore(subscribeSidebarShowWorktrees, () => loadSidebarShowWorktrees(), () => false);
  return useAccountSidebarDocument().document?.showWorktrees ?? local;
}

export function useGeneralSettings() {
  const [settings, setSettings] = useState<GeneralSettings>(loadGeneralSettings);

  useEffect(() => {
    const sync = (event: Event) => {
      const detail = event instanceof CustomEvent ? event.detail : undefined;
      setSettings(normalizeGeneralSettings(detail));
    };
    const syncStorage = (event: StorageEvent) => {
      if (event.key === GENERAL_SETTINGS_STORAGE_KEY) setSettings(loadGeneralSettings());
    };
    window.addEventListener(GENERAL_SETTINGS_EVENT, sync);
    window.addEventListener("storage", syncStorage);
    return () => {
      window.removeEventListener(GENERAL_SETTINGS_EVENT, sync);
      window.removeEventListener("storage", syncStorage);
    };
  }, []);

  const updateSettings = useCallback((patch: Partial<GeneralSettings>) => {
    const next = saveGeneralSettings(patch);
    setSettings(next);
    return next;
  }, []);

  const resetSettings = useCallback(() => {
    const next = resetGeneralSettings();
    setSettings(next);
    return next;
  }, []);

  return { settings, updateSettings, resetSettings };
}
