import { describe, expect, it, vi, beforeEach } from "vitest";

const onFocusChangedMock = vi.fn();
const isFocusedMock = vi.fn().mockResolvedValue(true);

function deferred<T>() {
  let resolve: (value: T) => void = () => { throw new Error("Promise executor did not run"); };
  let reject: (reason: Error) => void = () => { throw new Error("Promise executor did not run"); };
  const promise = new Promise<T>((settle, fail) => { resolve = settle; reject = fail; });
  return { promise, resolve, reject };
}

vi.mock("./tauri", () => ({
  dispatchNotification: vi.fn(() => Promise.resolve({ submitted: true })),
  playNotificationSound: vi.fn(() => Promise.resolve({ played: true })),
  reportDesktopWindowFocus: vi.fn(() => Promise.resolve()),
}));

vi.mock("@tauri-apps/api/window", () => ({
  getCurrentWindow: () => ({
    isFocused: isFocusedMock,
    onFocusChanged: onFocusChangedMock,
  }),
}));

describe("nativeWindowFocus", () => {
  beforeEach(() => {
    vi.resetModules();
    vi.resetAllMocks();
    isFocusedMock.mockResolvedValue(true);
  });

  it("registers focus tracking and dispatches custom event on window focus", async () => {
    let focusCallback: ((event: { payload: boolean }) => void) | undefined;
    const subscribed = deferred<void>();
    onFocusChangedMock.mockImplementation((cb: (event: { payload: boolean }) => void) => {
      focusCallback = cb;
      subscribed.resolve();
      return Promise.resolve(() => {});
    });

    const { startNativeWindowFocusTracking, getNativeWindowFocused } = await import("./nativeWindowFocus");
    startNativeWindowFocusTracking();

    await subscribed.promise;

    const focusedListener = vi.fn();
    window.addEventListener("ferryx:window-focused", focusedListener);

    try {
      if (!focusCallback) throw new Error("Focus subscription was not registered");
      focusCallback({ payload: true });
      expect(getNativeWindowFocused()).toBe(true);
      expect(focusedListener).toHaveBeenCalledTimes(1);
    } finally {
      window.removeEventListener("ferryx:window-focused", focusedListener);
    }
  });

  it("publishes focus return only on gain so acknowledgment cannot run on blur", async () => {
    let callback!: (event: { payload: boolean }) => void;
    const subscribed = deferred<void>();
    onFocusChangedMock.mockImplementation((cb: typeof callback) => {
      callback = cb;
      subscribed.resolve();
      return Promise.resolve(() => {});
    });
    const focusReturn = vi.fn();
    window.addEventListener("ferryx:window-focused", focusReturn);
    const { startNativeWindowFocusTracking, stopNativeWindowFocusTracking } = await import("./nativeWindowFocus");
    try {
      startNativeWindowFocusTracking();
      await subscribed.promise;
      callback({ payload: false });
      expect(focusReturn).not.toHaveBeenCalled();
      callback({ payload: true });
      expect(focusReturn).toHaveBeenCalledTimes(1);
      callback({ payload: false });
      expect(focusReturn).toHaveBeenCalledTimes(1);
    } finally {
      stopNativeWindowFocusTracking();
      window.removeEventListener("ferryx:window-focused", focusReturn);
    }
  });

  it("reports native focus to the daemon when a focus event arrives", async () => {
    let focusCallback: ((event: { payload: boolean }) => void) | undefined;
    const subscribed = deferred<void>();
    onFocusChangedMock.mockImplementation((cb: (event: { payload: boolean }) => void) => {
      focusCallback = cb;
      subscribed.resolve();
      return Promise.resolve(() => {});
    });

    const { startNativeWindowFocusTracking } = await import("./nativeWindowFocus");
    const { reportDesktopWindowFocus } = await import("./tauri");
    startNativeWindowFocusTracking();
    await subscribed.promise;

    if (!focusCallback) throw new Error("Focus subscription was not registered");
    focusCallback({ payload: true });
    expect(reportDesktopWindowFocus).toHaveBeenCalledWith(true);
  });

  it("finishes subscription before querying and retains an event newer than the snapshot", async () => {
    const registration = deferred<() => void>();
    const snapshot = deferred<boolean>();
    const queryStarted = deferred<void>();
    let focusCallback: ((event: { payload: boolean }) => void) | undefined;
    onFocusChangedMock.mockImplementation((cb: (event: { payload: boolean }) => void) => {
      focusCallback = cb;
      return registration.promise;
    });
    isFocusedMock.mockImplementation(() => {
      queryStarted.resolve();
      return snapshot.promise;
    });
    const { startNativeWindowFocusTracking, getNativeWindowFocused } = await import("./nativeWindowFocus");

    startNativeWindowFocusTracking();
    startNativeWindowFocusTracking();

    try {
      expect(onFocusChangedMock).toHaveBeenCalledTimes(1);
      expect(isFocusedMock).not.toHaveBeenCalled();
      registration.resolve(() => {});
      await queryStarted.promise;
      if (!focusCallback) throw new Error("Focus subscription was not registered");
      focusCallback({ payload: false });
      snapshot.resolve(true);
      await snapshot.promise;
      expect(getNativeWindowFocused()).toBe(false);
      expect(isFocusedMock).toHaveBeenCalledTimes(1);
    } finally {
      registration.resolve(() => {});
      snapshot.resolve(true);
      await snapshot.promise;
    }
  });

  it.each([
    { focused: false, rejects: false },
    { focused: true, rejects: false },
    { focused: false, rejects: true },
    { focused: true, rejects: true },
  ])("uses latest focus $focused for bell decisions after snapshot rejection=$rejects", async ({ focused, rejects }) => {
    const snapshot = deferred<boolean>();
    const queryStarted = deferred<void>();
    let focusCallback: ((event: { payload: boolean }) => void) | undefined;
    onFocusChangedMock.mockImplementation((cb: (event: { payload: boolean }) => void) => {
      focusCallback = cb;
      return Promise.resolve(() => {});
    });
    isFocusedMock.mockImplementation(() => {
      queryStarted.resolve();
      return snapshot.promise;
    });
    const { startNativeWindowFocusTracking, getNativeWindowFocused } = await import("./nativeWindowFocus");
    const { NotificationCoordinator } = await import("./notificationCoordinator");
    const { DEFAULT_NOTIFICATION_SETTINGS } = await import("./notificationSettings");
    const { dispatchNotification, playNotificationSound } = await import("./tauri");
    const unread = vi.fn();
    const coordinator = new NotificationCoordinator({
      isWindowFocused: () => getNativeWindowFocused() ?? false,
      getSettings: () => ({ ...DEFAULT_NOTIFICATION_SETTINGS, enabled: true, terminalBell: true }),
      onMarkTabUnread: unread,
    });
    startNativeWindowFocusTracking();
    await queryStarted.promise;
    try {
      if (!focusCallback) throw new Error("Focus subscription was not registered");
      focusCallback({ payload: !focused });
      focusCallback({ payload: focused });
      if (rejects) snapshot.reject(new Error("Focus query failed"));
      else snapshot.resolve(!focused);
      await snapshot.promise.catch(() => {});
      expect(coordinator.handleTerminalBell({ sessionId: "session", tabId: "tab" })).toEqual({ accepted: true });
      expect(unread).toHaveBeenCalledTimes(focused ? 0 : 1);
      expect(dispatchNotification).toHaveBeenCalledTimes(focused ? 0 : 1);
      expect(playNotificationSound).toHaveBeenCalledTimes(focused ? 0 : 1);
      expect(getNativeWindowFocused()).toBe(focused);
    } finally {
      snapshot.resolve(false);
      await snapshot.promise.catch(() => {});
    }
  });

  it.each([true, false, null])("uses initial snapshot %s when no focus event arrives", async (focused) => {
    const snapshot = deferred<boolean>();
    const queryStarted = deferred<void>();
    onFocusChangedMock.mockResolvedValue(() => {});
    isFocusedMock.mockImplementation(() => {
      queryStarted.resolve();
      return snapshot.promise;
    });
    const { startNativeWindowFocusTracking, getNativeWindowFocused } = await import("./nativeWindowFocus");
    startNativeWindowFocusTracking();
    await queryStarted.promise;
    if (focused === null) snapshot.reject(new Error("Focus query failed"));
    else snapshot.resolve(focused);
    await snapshot.promise.catch(() => {});
    expect(getNativeWindowFocused()).toBe(focused);
  });

  it("keeps focus unknown and does not query if subscription fails", async () => {
    const registration = deferred<() => void>();
    onFocusChangedMock.mockReturnValue(registration.promise);
    const { startNativeWindowFocusTracking, getNativeWindowFocused } = await import("./nativeWindowFocus");
    startNativeWindowFocusTracking();
    expect(onFocusChangedMock).toHaveBeenCalledTimes(1);
    registration.reject(new Error("Subscription failed"));
    await registration.promise.catch(() => {});
    expect(getNativeWindowFocused()).toBeNull();
    expect(isFocusedMock).not.toHaveBeenCalled();
  });

  it("stops focus tracking, invokes unlisten, clears report timer, and allows restarting", async () => {
    vi.useFakeTimers();
    try {
      const unlistenFirst = vi.fn();
      const unlistenSecond = vi.fn();
      const firstQueryStarted = deferred<void>();
      const firstSnapshot = deferred<boolean>();
      onFocusChangedMock
        .mockResolvedValueOnce(unlistenFirst)
        .mockResolvedValueOnce(unlistenSecond);
      isFocusedMock
        .mockImplementationOnce(() => {
          firstQueryStarted.resolve();
          return firstSnapshot.promise;
        })
        .mockResolvedValueOnce(false);

      const { startNativeWindowFocusTracking, stopNativeWindowFocusTracking } = await import("./nativeWindowFocus");
      const { reportDesktopWindowFocus } = await import("./tauri");

      startNativeWindowFocusTracking();
      await firstQueryStarted.promise;
      firstSnapshot.resolve(true);
      await firstSnapshot.promise;
      await Promise.resolve();

      expect(reportDesktopWindowFocus).toHaveBeenCalledTimes(1);
      vi.advanceTimersByTime(60_000);
      expect(reportDesktopWindowFocus).toHaveBeenCalledTimes(2);

      stopNativeWindowFocusTracking();
      expect(unlistenFirst).toHaveBeenCalledTimes(1);

      vi.advanceTimersByTime(120_000);
      expect(reportDesktopWindowFocus).toHaveBeenCalledTimes(2);

      // Can restart cleanly after stopping.
      startNativeWindowFocusTracking();
      expect(onFocusChangedMock).toHaveBeenCalledTimes(2);
      stopNativeWindowFocusTracking();
    } finally {
      vi.useRealTimers();
    }
  });

  it("guards against leaks when stopped before onFocusChanged resolves", async () => {
    const registration = deferred<() => void>();
    const unlisten = vi.fn();
    onFocusChangedMock.mockReturnValue(registration.promise);

    const { startNativeWindowFocusTracking, stopNativeWindowFocusTracking } = await import("./nativeWindowFocus");
    startNativeWindowFocusTracking();
    stopNativeWindowFocusTracking();

    registration.resolve(unlisten);
    await registration.promise;
    await Promise.resolve();

    expect(unlisten).toHaveBeenCalledTimes(1);
    expect(isFocusedMock).not.toHaveBeenCalled();
  });

  it("guards against leaks when stopped while isFocused is pending", async () => {
    vi.useFakeTimers();
    try {
      const unlisten = vi.fn();
      const queryStarted = deferred<void>();
      const snapshot = deferred<boolean>();
      onFocusChangedMock.mockResolvedValue(unlisten);
      isFocusedMock.mockImplementation(() => {
        queryStarted.resolve();
        return snapshot.promise;
      });

      const {
        startNativeWindowFocusTracking,
        stopNativeWindowFocusTracking,
        getNativeWindowFocused,
      } = await import("./nativeWindowFocus");
      const { reportDesktopWindowFocus } = await import("./tauri");

      startNativeWindowFocusTracking();
      await queryStarted.promise;
      stopNativeWindowFocusTracking();
      expect(unlisten).toHaveBeenCalledTimes(1);

      snapshot.resolve(true);
      await snapshot.promise;
      await Promise.resolve();

      expect(getNativeWindowFocused()).toBeNull();
      expect(reportDesktopWindowFocus).not.toHaveBeenCalled();
      vi.advanceTimersByTime(60_000);
      expect(reportDesktopWindowFocus).not.toHaveBeenCalled();
    } finally {
      vi.useRealTimers();
    }
  });
});
