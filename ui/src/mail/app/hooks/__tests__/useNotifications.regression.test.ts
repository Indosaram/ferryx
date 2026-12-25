import { act, renderHook } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it } from "vitest";

import { useNotifications } from "../useNotifications";

describe("useNotifications desktop shell boundary regression", () => {
  const originalNotification = globalThis.Notification;
  const originalTauriInternals = (window as unknown as Record<string, unknown>).__TAURI_INTERNALS__;

  beforeEach(() => {
    (window as unknown as Record<string, unknown>).__TAURI_INTERNALS__ = {
      invoke: async () => null,
      transformCallback: () => 1,
    };
  });

  afterEach(() => {
    globalThis.Notification = originalNotification;
    if (originalTauriInternals === undefined) {
      delete (window as unknown as Record<string, unknown>).__TAURI_INTERNALS__;
    } else {
      (window as unknown as Record<string, unknown>).__TAURI_INTERNALS__ = originalTauriInternals;
    }
  });

  it("does not invoke browser Notification API inside Tauri desktop shell (e.g. MailPopoutShell)", async () => {
    const created: Array<{ title: string; body?: string }> = [];
    class MockNotification {
      static permission: NotificationPermission = "granted";
      static async requestPermission(): Promise<NotificationPermission> {
        return "granted";
      }
      constructor(title: string, options?: NotificationOptions) {
        created.push({ title, body: options?.body });
      }
    }
    globalThis.Notification = MockNotification as unknown as typeof Notification;

    const { result } = renderHook(() => useNotifications({ enabled: true }));
    await act(async () => {
      await result.current.notify("New email", "Hello from MailPopoutShell");
    });

    expect(created).toEqual([]);
  });
});
