import { useCallback, useSyncExternalStore } from "react";

import type { LoudnessOverrides, NotificationSettings, PhoneFinishedMode } from "./attentionTypes";
import { isDesktopShell } from "./clientRuntime";
import { getMigratedItem, NOTIFICATION_SETTINGS_STORAGE_KEY } from "./storageKeys";
import {
  getNotificationSettings as fetchNotificationSettings,
  isTauriRuntime,
  onNotificationSettingsChanged,
  setNotificationSettings as persistNotificationSettings,
} from "./tauri";

export type { LoudnessOverrides, NotificationSettings, PhoneFinishedMode };

const PHONE_FINISHED_MODES: readonly PhoneFinishedMode[] = ["off", "longTurns", "everyTurn"];
const VALID_LOUDNESS = new Set(["passive", "active", "timeSensitive"]);

export { NOTIFICATION_SETTINGS_STORAGE_KEY };
export const NOTIFICATION_SETTINGS_EVENT = "ferryx:notifications:settings-changed";

export const DEFAULT_NOTIFICATION_SETTINGS: NotificationSettings = {
  enabled: true,
  agentTaskComplete: true,
  terminalBell: false,
  oscNotifications: true,
  notifyOnFinish: true,
  attentionFrame: true,
  includeMailInDockBadge: false,
  customSoundId: "system",
  customSoundPath: null,
  customSoundVolume: 0.8,
  privacySilence: false,
  phoneNeedsInput: true,
  phoneFinishedMode: "longTurns",
  phoneErrorEnabled: true,
  phoneLoudness: {},
};

function sanitizeLoudness(raw: unknown): LoudnessOverrides {
  if (!raw || typeof raw !== "object") return {};
  const obj = raw as Record<string, unknown>;
  const out: { decision?: "passive" | "active" | "timeSensitive"; finished?: "passive" | "active" | "timeSensitive"; error?: "passive" | "active" | "timeSensitive" } = {};
  if (typeof obj.decision === "string" && VALID_LOUDNESS.has(obj.decision)) {
    out.decision = obj.decision as "passive" | "active" | "timeSensitive";
  }
  if (typeof obj.finished === "string" && VALID_LOUDNESS.has(obj.finished)) {
    out.finished = obj.finished as "passive" | "active" | "timeSensitive";
  }
  if (typeof obj.error === "string" && VALID_LOUDNESS.has(obj.error)) {
    out.error = obj.error as "passive" | "active" | "timeSensitive";
  }
  return out;
}

export function normalizeNotificationSettings(
  parsed: Partial<NotificationSettings> | null | undefined,
  base: NotificationSettings = DEFAULT_NOTIFICATION_SETTINGS,
): NotificationSettings {
  if (!parsed || typeof parsed !== "object") return { ...base };
  const rawVolume = typeof parsed.customSoundVolume === "number" ? parsed.customSoundVolume : base.customSoundVolume;
  return {
    enabled: typeof parsed.enabled === "boolean" ? parsed.enabled : base.enabled,
    agentTaskComplete: typeof parsed.agentTaskComplete === "boolean" ? parsed.agentTaskComplete : base.agentTaskComplete,
    terminalBell: typeof parsed.terminalBell === "boolean" ? parsed.terminalBell : base.terminalBell,
    oscNotifications: typeof parsed.oscNotifications === "boolean" ? parsed.oscNotifications : base.oscNotifications,
    notifyOnFinish: typeof parsed.notifyOnFinish === "boolean" ? parsed.notifyOnFinish : base.notifyOnFinish,
    attentionFrame: typeof parsed.attentionFrame === "boolean" ? parsed.attentionFrame : base.attentionFrame,
    includeMailInDockBadge:
      typeof parsed.includeMailInDockBadge === "boolean"
        ? parsed.includeMailInDockBadge
        : base.includeMailInDockBadge,
    customSoundId: typeof parsed.customSoundId === "string" ? parsed.customSoundId : base.customSoundId,
    customSoundPath:
      parsed.customSoundPath === null
        ? null
        : typeof parsed.customSoundPath === "string"
          ? parsed.customSoundPath
          : base.customSoundPath,
    customSoundVolume: Number.isNaN(rawVolume) ? base.customSoundVolume : Math.max(0, Math.min(1, rawVolume)),
    privacySilence: typeof parsed.privacySilence === "boolean" ? parsed.privacySilence : base.privacySilence,
    phoneNeedsInput: typeof parsed.phoneNeedsInput === "boolean" ? parsed.phoneNeedsInput : base.phoneNeedsInput,
    phoneFinishedMode: PHONE_FINISHED_MODES.includes(parsed.phoneFinishedMode as PhoneFinishedMode)
      ? (parsed.phoneFinishedMode as PhoneFinishedMode)
      : base.phoneFinishedMode,
    phoneErrorEnabled:
      typeof parsed.phoneErrorEnabled === "boolean" ? parsed.phoneErrorEnabled : base.phoneErrorEnabled,
    phoneLoudness: parsed.phoneLoudness !== undefined ? sanitizeLoudness(parsed.phoneLoudness) : base.phoneLoudness,
  };
}

function readLegacyLocalStorageSettings(): Partial<NotificationSettings> | null {
  if (typeof window === "undefined" || !window.localStorage) return null;
  try {
    const raw = getMigratedItem(NOTIFICATION_SETTINGS_STORAGE_KEY);
    if (!raw) return null;
    const parsed = JSON.parse(raw) as unknown;
    return parsed && typeof parsed === "object" ? (parsed as Partial<NotificationSettings>) : null;
  } catch {
    return null;
  }
}

export function loadNotificationSettings(): NotificationSettings {
  if (isDesktopShell(isTauriRuntime())) {
    return currentSettings;
  }
  const parsed = readLegacyLocalStorageSettings();
  return normalizeNotificationSettings(parsed, DEFAULT_NOTIFICATION_SETTINGS);
}

/** The stored settings, asked of the desktop app when it owns them and this window has not read them yet. */
export async function readNotificationSettings(): Promise<NotificationSettings> {
  return isDesktopShell(isTauriRuntime())
    ? normalizeNotificationSettings(await fetchNotificationSettings())
    : loadNotificationSettings();
}

let currentSettings: NotificationSettings = normalizeNotificationSettings(
  readLegacyLocalStorageSettings(),
  DEFAULT_NOTIFICATION_SETTINGS,
);
const listeners = new Set<() => void>();
let started = false;
let generation = 0;
let mutationEpoch = 0;
let inFlightWrites = 0;
let unlistenFn: (() => void) | null = null;
let migratedLegacyToRust = false;

function settingsEqual(a: NotificationSettings, b: NotificationSettings): boolean {
  return (
    a.enabled === b.enabled
    && a.agentTaskComplete === b.agentTaskComplete
    && a.terminalBell === b.terminalBell
    && a.oscNotifications === b.oscNotifications
    && a.notifyOnFinish === b.notifyOnFinish
    && a.attentionFrame === b.attentionFrame
    && a.includeMailInDockBadge === b.includeMailInDockBadge
    && a.customSoundId === b.customSoundId
    && a.customSoundPath === b.customSoundPath
    && a.customSoundVolume === b.customSoundVolume
    && a.privacySilence === b.privacySilence
    && a.phoneNeedsInput === b.phoneNeedsInput
    && a.phoneFinishedMode === b.phoneFinishedMode
    && a.phoneErrorEnabled === b.phoneErrorEnabled
    && a.phoneLoudness.decision === b.phoneLoudness.decision
    && a.phoneLoudness.finished === b.phoneLoudness.finished
    && a.phoneLoudness.error === b.phoneLoudness.error
  );
}

function notifyListeners(next: NotificationSettings): void {
  if (settingsEqual(currentSettings, next)) return;
  currentSettings = next;
  for (const listener of [...listeners]) {
    listener();
  }
}

function emitDomSettingsEvent(next: NotificationSettings): void {
  if (typeof window !== "undefined") {
    try {
      window.dispatchEvent(new CustomEvent(NOTIFICATION_SETTINGS_EVENT, { detail: next }));
    } catch {
      // ignore
    }
  }
}

function start(): void {
  if (started) return;
  started = true;
  const epoch = ++generation;

  if (!isDesktopShell(isTauriRuntime())) {
    const loaded = loadNotificationSettings();
    if (!settingsEqual(currentSettings, loaded)) {
      currentSettings = loaded;
    }
    const onDomUpdate = (e: Event) => {
      const detail = (e as CustomEvent<NotificationSettings>).detail;
      notifyListeners(detail ? normalizeNotificationSettings(detail, currentSettings) : loadNotificationSettings());
    };
    const onStorage = (e: StorageEvent) => {
      if (e.key === NOTIFICATION_SETTINGS_STORAGE_KEY) {
        notifyListeners(loadNotificationSettings());
      }
    };
    if (typeof window !== "undefined") {
      window.addEventListener(NOTIFICATION_SETTINGS_EVENT, onDomUpdate);
      window.addEventListener("storage", onStorage);
      unlistenFn = () => {
        window.removeEventListener(NOTIFICATION_SETTINGS_EVENT, onDomUpdate);
        window.removeEventListener("storage", onStorage);
      };
    }
    return;
  }

  void onNotificationSettingsChanged((next) => {
    if (epoch !== generation || inFlightWrites > 0) return;
    mutationEpoch += 1;
    const normalized = normalizeNotificationSettings(next, currentSettings);
    notifyListeners(normalized);
    emitDomSettingsEvent(normalized);
  }).then(
    (unlisten) => {
      if (epoch !== generation || !started) {
        unlisten();
        return;
      }
      unlistenFn = unlisten;
    },
    () => undefined,
  );

  const fetchStartMutationEpoch = mutationEpoch;
  void fetchNotificationSettings().then(
    async (remote) => {
      if (epoch !== generation || mutationEpoch !== fetchStartMutationEpoch) return;
      let resolved = normalizeNotificationSettings(remote, DEFAULT_NOTIFICATION_SETTINGS);
      if (!migratedLegacyToRust) {
        const legacy = readLegacyLocalStorageSettings();
        if (!legacy) {
          migratedLegacyToRust = true;
        } else {
          resolved = normalizeNotificationSettings(legacy, resolved);
          try {
            const saved = await persistNotificationSettings(resolved);
            migratedLegacyToRust = true;
            try {
              window.localStorage.removeItem(NOTIFICATION_SETTINGS_STORAGE_KEY);
            } catch {
              // ignore
            }
            if (epoch !== generation || mutationEpoch !== fetchStartMutationEpoch) return;
            resolved = normalizeNotificationSettings(saved, resolved);
          } catch {
            // Keep legacy localStorage key intact so a later retry can persist it to Rust.
          }
        }
      }
      if (epoch !== generation || mutationEpoch !== fetchStartMutationEpoch) return;
      notifyListeners(resolved);
    },
    () => undefined,
  );
}

export function stopNotificationSettingsStore(): void {
  generation += 1;
  started = false;
  inFlightWrites = 0;
  migratedLegacyToRust = false;
  if (unlistenFn) {
    const unlisten = unlistenFn;
    unlistenFn = null;
    unlisten();
  }
}

function subscribe(listener: () => void): () => void {
  listeners.add(listener);
  if (!started) start();
  return () => {
    listeners.delete(listener);
    if (listeners.size === 0) {
      stopNotificationSettingsStore();
    }
  };
}

function getSnapshot(): NotificationSettings {
  return currentSettings;
}

export function saveNotificationSettings(partial: Partial<NotificationSettings>): NotificationSettings {
  const writeEpoch = ++mutationEpoch;
  const base = isDesktopShell(isTauriRuntime()) ? currentSettings : loadNotificationSettings();
  const next = normalizeNotificationSettings(partial, base);
  notifyListeners(next);

  if (!isDesktopShell(isTauriRuntime())) {
    if (typeof window !== "undefined" && window.localStorage) {
      try {
        window.localStorage.setItem(NOTIFICATION_SETTINGS_STORAGE_KEY, JSON.stringify(next));
      } catch {
        // ignore
      }
    }
    emitDomSettingsEvent(next);
    return next;
  }

  emitDomSettingsEvent(next);
  inFlightWrites += 1;
  void persistNotificationSettings(next).then(
    (saved) => {
      inFlightWrites = Math.max(0, inFlightWrites - 1);
      if (writeEpoch !== mutationEpoch) return;
      notifyListeners(normalizeNotificationSettings(saved, next));
    },
    () => {
      inFlightWrites = Math.max(0, inFlightWrites - 1);
    },
  );
  return next;
}

export function resetNotificationSettings(): NotificationSettings {
  const writeEpoch = ++mutationEpoch;
  const next = { ...DEFAULT_NOTIFICATION_SETTINGS };
  notifyListeners(next);

  if (!isDesktopShell(isTauriRuntime())) {
    if (typeof window !== "undefined" && window.localStorage) {
      try {
        window.localStorage.removeItem(NOTIFICATION_SETTINGS_STORAGE_KEY);
      } catch {
        // ignore
      }
    }
    emitDomSettingsEvent(next);
    return next;
  }

  emitDomSettingsEvent(next);
  inFlightWrites += 1;
  void persistNotificationSettings(next).then(
    (saved) => {
      inFlightWrites = Math.max(0, inFlightWrites - 1);
      if (writeEpoch !== mutationEpoch) return;
      notifyListeners(normalizeNotificationSettings(saved, next));
    },
    () => {
      inFlightWrites = Math.max(0, inFlightWrites - 1);
    },
  );
  return next;
}

export function useNotificationSettings() {
  const settings = useSyncExternalStore(subscribe, getSnapshot, getSnapshot);

  const updateSettings = useCallback((partial: Partial<NotificationSettings>) => {
    saveNotificationSettings(partial);
  }, []);

  const reset = useCallback(() => {
    resetNotificationSettings();
  }, []);

  return {
    settings,
    updateSettings,
    resetSettings: reset,
  };
}

function getAttentionFrameSnapshot(): boolean {
  return currentSettings.attentionFrame;
}

export function useAttentionFrameEnabled(): boolean {
  return useSyncExternalStore(subscribe, getAttentionFrameSnapshot, getAttentionFrameSnapshot);
}

if (import.meta.hot) {
  import.meta.hot.dispose(() => {
    stopNotificationSettingsStore();
    listeners.clear();
  });
}
