import { act, renderHook } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const ipc = vi.hoisted(() => {
  const getQueue: Array<{ resolve: (value: unknown) => void }> = [];
  const setQueue: Array<{ settings: unknown; resolve: (value: unknown) => void }> = [];
  return {
    getQueue,
    setQueue,
    reset() {
      getQueue.length = 0;
      setQueue.length = 0;
    },
    getNotificationSettings: vi.fn(
      () => new Promise((resolve) => getQueue.push({ resolve })),
    ),
    setNotificationSettings: vi.fn(
      (settings: unknown) => new Promise((resolve) => setQueue.push({ settings, resolve })),
    ),
    onNotificationSettingsChanged: vi.fn(async () => () => undefined),
  };
});

vi.mock("./tauri", () => ({
  isTauriRuntime: () => true,
  getNotificationSettings: ipc.getNotificationSettings,
  setNotificationSettings: ipc.setNotificationSettings,
  onNotificationSettingsChanged: ipc.onNotificationSettingsChanged,
}));

import {
  DEFAULT_NOTIFICATION_SETTINGS,
  NOTIFICATION_SETTINGS_STORAGE_KEY,
  loadNotificationSettings,
  resetNotificationSettings,
  saveNotificationSettings,
  stopNotificationSettingsStore,
  useNotificationSettings,
} from "./notificationSettings";

describe("notificationSettings async race regressions", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    ipc.reset();
    stopNotificationSettingsStore();
    resetNotificationSettings();
    ipc.reset();
  });

  afterEach(() => {
    vi.unstubAllEnvs();
    localStorage.clear();
    stopNotificationSettingsStore();
  });

  it("out-of-order cmd_notification_settings_set response must not overwrite newer local edits", async () => {
    const { result, unmount } = renderHook(() => useNotificationSettings());

    expect(ipc.getQueue.length).toBe(1);
    await act(async () => {
      ipc.getQueue[0].resolve({ ...DEFAULT_NOTIFICATION_SETTINGS });
      await Promise.resolve();
    });

    act(() => {
      result.current.updateSettings({ enabled: false });
    });
    act(() => {
      result.current.updateSettings({ terminalBell: true });
    });

    expect(ipc.setQueue.length).toBe(2);
    expect(result.current.settings.enabled).toBe(false);
    expect(result.current.settings.terminalBell).toBe(true);

    // Resolve second save first, then first save out of order.
    await act(async () => {
      ipc.setQueue[1].resolve(ipc.setQueue[1].settings);
      await Promise.resolve();
    });
    await act(async () => {
      ipc.setQueue[0].resolve(ipc.setQueue[0].settings);
      await Promise.resolve();
    });

    expect(result.current.settings.enabled).toBe(false);
    expect(result.current.settings.terminalBell).toBe(true);
    unmount();
  });

  it("late initial cmd_notification_settings_get must not overwrite pre-fetch user edits", async () => {
    const { result, unmount } = renderHook(() => useNotificationSettings());

    expect(ipc.getQueue.length).toBe(1);

    act(() => {
      result.current.updateSettings({ privacySilence: true });
    });
    expect(result.current.settings.privacySilence).toBe(true);

    await act(async () => {
      ipc.getQueue[0].resolve({ ...DEFAULT_NOTIFICATION_SETTINGS, privacySilence: false });
      await Promise.resolve();
    });

    expect(result.current.settings.privacySilence).toBe(true);
    unmount();
  });

  it("persists to localStorage and skips desktop IPC in native mobile shell (isTauriRuntime=true, isMobileCompanion=true)", () => {
    vi.stubEnv("VITE_FERRYX_MOBILE", "1");
    localStorage.clear();
    stopNotificationSettingsStore();
    vi.clearAllMocks();
    ipc.reset();

    const { result, unmount } = renderHook(() => useNotificationSettings());

    expect(ipc.getNotificationSettings).not.toHaveBeenCalled();
    expect(ipc.onNotificationSettingsChanged).not.toHaveBeenCalled();

    act(() => {
      saveNotificationSettings({ privacySilence: true, phoneFinishedMode: "everyTurn" });
    });

    expect(ipc.setNotificationSettings).not.toHaveBeenCalled();
    expect(result.current.settings.privacySilence).toBe(true);
    expect(result.current.settings.phoneFinishedMode).toBe("everyTurn");

    const storedRaw = window.localStorage.getItem(NOTIFICATION_SETTINGS_STORAGE_KEY);
    expect(storedRaw).not.toBeNull();
    expect(JSON.parse(storedRaw!)).toMatchObject({
      privacySilence: true,
      phoneFinishedMode: "everyTurn",
    });
    expect(loadNotificationSettings()).toMatchObject({
      privacySilence: true,
      phoneFinishedMode: "everyTurn",
    });
    unmount();
  });
});
