import { act, renderHook, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const tauriMocks = vi.hoisted(() => ({
  isTauri: false,
  getNotificationSettings: vi.fn(),
  setNotificationSettings: vi.fn(),
  onNotificationSettingsChanged: vi.fn(async () => () => undefined),
}));

vi.mock("./tauri", () => ({
  isTauriRuntime: () => tauriMocks.isTauri,
  getNotificationSettings: () => tauriMocks.getNotificationSettings(),
  setNotificationSettings: (settings: unknown) => tauriMocks.setNotificationSettings(settings),
  onNotificationSettingsChanged: () => tauriMocks.onNotificationSettingsChanged(),
}));

import {
  DEFAULT_NOTIFICATION_SETTINGS,
  NOTIFICATION_SETTINGS_EVENT,
  NOTIFICATION_SETTINGS_STORAGE_KEY,
  loadNotificationSettings,
  resetNotificationSettings,
  saveNotificationSettings,
  stopNotificationSettingsStore,
  useAttentionFrameEnabled,
  useNotificationSettings,
} from "./notificationSettings";

describe("notificationSettings", () => {
  beforeEach(() => {
    tauriMocks.isTauri = false;
    tauriMocks.getNotificationSettings.mockReset();
    tauriMocks.setNotificationSettings.mockReset();
    tauriMocks.onNotificationSettingsChanged.mockReset();
    tauriMocks.onNotificationSettingsChanged.mockResolvedValue(() => undefined);
    stopNotificationSettingsStore();
    localStorage.clear();
    resetNotificationSettings();
  });

  afterEach(() => {
    tauriMocks.isTauri = false;
    stopNotificationSettingsStore();
    localStorage.clear();
    resetNotificationSettings();
  });

  it("defaults phone alerts to needs-input on and finished after long turns", () => {
    expect(DEFAULT_NOTIFICATION_SETTINGS.phoneNeedsInput).toBe(true);
    expect(DEFAULT_NOTIFICATION_SETTINGS.phoneFinishedMode).toBe("longTurns");
    saveNotificationSettings({ phoneFinishedMode: "everyTurn", phoneNeedsInput: false });
    expect(loadNotificationSettings()).toMatchObject({ phoneFinishedMode: "everyTurn", phoneNeedsInput: false });
    localStorage.setItem(NOTIFICATION_SETTINGS_STORAGE_KEY, JSON.stringify({ phoneFinishedMode: "sometimes" }));
    expect(loadNotificationSettings().phoneFinishedMode).toBe("longTurns");
  });

  it("loads defaults with attentionFrame as true", () => {
    const settings = loadNotificationSettings();
    expect(settings.attentionFrame).toBe(true);
    expect(settings).toEqual(DEFAULT_NOTIFICATION_SETTINGS);
  });

  it("roundtrips attentionFrame false and preserves other fields", () => {
    const saved = saveNotificationSettings({ attentionFrame: false });
    expect(saved.attentionFrame).toBe(false);

    const loaded = loadNotificationSettings();
    expect(loaded.attentionFrame).toBe(false);
    expect(loaded.enabled).toBe(true);
    expect(loaded.agentTaskComplete).toBe(true);
  });

  it("resets attentionFrame back to true on resetNotificationSettings", () => {
    saveNotificationSettings({ attentionFrame: false });
    expect(loadNotificationSettings().attentionFrame).toBe(false);

    const reset = resetNotificationSettings();
    expect(reset.attentionFrame).toBe(true);
    expect(loadNotificationSettings().attentionFrame).toBe(true);
  });

  it("dispatches NOTIFICATION_SETTINGS_EVENT when saving settings", () => {
    let captured: any = null;
    const listener = (e: Event) => {
      captured = (e as CustomEvent).detail;
    };
    window.addEventListener(NOTIFICATION_SETTINGS_EVENT, listener);

    try {
      saveNotificationSettings({ attentionFrame: false });
      expect(captured).not.toBeNull();
      expect(captured.attentionFrame).toBe(false);
    } finally {
      window.removeEventListener(NOTIFICATION_SETTINGS_EVENT, listener);
    }
  });

  it("useAttentionFrameEnabled reflects stored value and updates on settings change event", () => {
    const { result } = renderHook(() => useAttentionFrameEnabled());
    expect(result.current).toBe(true);

    act(() => {
      saveNotificationSettings({ attentionFrame: false });
    });

    expect(result.current).toBe(false);

    act(() => {
      saveNotificationSettings({ attentionFrame: true });
    });

    expect(result.current).toBe(true);
  });

  it("preserves legacy localStorage key when Rust migration persistence fails, and removes it once persistence succeeds", async () => {
    const legacyPayload = JSON.stringify({ terminalBell: true, attentionFrame: false });
    localStorage.setItem(NOTIFICATION_SETTINGS_STORAGE_KEY, legacyPayload);

    tauriMocks.isTauri = true;
    tauriMocks.getNotificationSettings.mockResolvedValue({ ...DEFAULT_NOTIFICATION_SETTINGS });
    tauriMocks.setNotificationSettings.mockRejectedValueOnce(new Error("ipc offline"));

    const first = renderHook(() => useNotificationSettings());
    await waitFor(() => expect(tauriMocks.setNotificationSettings).toHaveBeenCalledTimes(1));
    await act(async () => {
      await Promise.resolve();
    });

    // Failed IPC persistence must NEVER delete the legacy localStorage backup.
    expect(localStorage.getItem(NOTIFICATION_SETTINGS_STORAGE_KEY)).toBe(legacyPayload);
    first.unmount();

    // Once Rust persistence succeeds on a later mount, the legacy key is removed.
    tauriMocks.setNotificationSettings.mockImplementationOnce(async (saved: unknown) => saved);
    const second = renderHook(() => useNotificationSettings());
    await waitFor(() => expect(tauriMocks.setNotificationSettings).toHaveBeenCalledTimes(2));
    await waitFor(() => expect(localStorage.getItem(NOTIFICATION_SETTINGS_STORAGE_KEY)).toBeNull());
    expect(second.result.current.settings).toMatchObject({ terminalBell: true, attentionFrame: false });
    second.unmount();
  });
});
