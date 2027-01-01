import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import {
  NOTIFICATION_SETTINGS_EVENT,
  loadNotificationSettings,
  resetNotificationSettings,
  saveNotificationSettings,
} from "../../lib/notificationSettings";
import { NotificationsSection, PhoneAlertsSettings, readHostPhoneAlertPreferences } from "./NotificationsSection";

const mockPushState = vi.hoisted(() => ({
  mobile: true,
  permission: (async () => ({ token: "ab".repeat(32), sandbox: true })) as () => Promise<{ token: string; sandbox: boolean } | null>,
}));

vi.mock("../../lib/clientRuntime", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../lib/clientRuntime")>();
  return {
    ...actual,
    isMobileCompanion: () => mockPushState.mobile,
  };
});

const native = vi.hoisted(() => ({
  getNotificationPermissionStatus: vi.fn(),
  openNotificationSystemSettings: vi.fn(),
  pickNotificationAudio: vi.fn(),
  playNotificationSound: vi.fn(),
  probeNotificationDelivery: vi.fn(),
  requestNotificationPermission: vi.fn(),
  getNotificationDiagnostics: vi.fn(),
}));

vi.mock("../../lib/tauri", () => ({
  isTauriRuntime: () => false,
  getNotificationPermissionStatus: native.getNotificationPermissionStatus,
  openNotificationSystemSettings: native.openNotificationSystemSettings,
  pickNotificationAudio: native.pickNotificationAudio,
  playNotificationSound: native.playNotificationSound,
  probeNotificationDelivery: native.probeNotificationDelivery,
  requestNotificationPermission: native.requestNotificationPermission,
  requestNativePushPermission: () => mockPushState.permission(),
  getNotificationSettings: vi.fn(),
  setNotificationSettings: vi.fn(),
  onNotificationSettingsChanged: vi.fn(async () => () => undefined),
  getNotificationDiagnostics: native.getNotificationDiagnostics,
}));

describe("NotificationsSection", () => {
  beforeEach(() => {
    resetNotificationSettings();
    vi.clearAllMocks();
    native.getNotificationPermissionStatus.mockResolvedValue({ authorization: "authorized" });
  });

  afterEach(() => {
    cleanup();
    resetNotificationSettings();
  });

  it("never paints non-authoritative permission as authorized and refreshes on return", async () => {
    native.getNotificationPermissionStatus.mockResolvedValue({ authorization: "authorized", authoritative: false, supported: true });
    await act(async () => { render(<NotificationsSection />); });
    expect(screen.getByTestId("notification-permission-status")).toHaveAttribute("data-permission-state", "unknown");
    native.getNotificationPermissionStatus.mockResolvedValue({ authorization: "denied", authoritative: true, supported: true });
    await act(async () => { window.dispatchEvent(new Event("focus")); });
    expect(native.getNotificationPermissionStatus).toHaveBeenCalledTimes(2);
    expect(screen.getByTestId("notification-permission-status")).toHaveAttribute("data-permission-state", "denied");
  });

  it("lets an already-authorized user re-request permission without triggering it on mount or focus", async () => {
    native.getNotificationPermissionStatus.mockResolvedValue({ authorization: "authorized", authoritative: true, supported: true });
    await act(async () => { render(<NotificationsSection />); });

    expect(screen.getByTestId("notification-permission-status")).toHaveAttribute("data-permission-state", "authorized");
    const requestButton = screen.getByRole("button", { name: /request permission/i });
    expect(requestButton).toBeInTheDocument();

    expect(native.requestNotificationPermission).not.toHaveBeenCalled();
    await act(async () => { window.dispatchEvent(new Event("focus")); });
    expect(native.requestNotificationPermission).not.toHaveBeenCalled();

    const statusCallsBeforeClick = native.getNotificationPermissionStatus.mock.calls.length;
    await act(async () => { fireEvent.click(requestButton); });

    expect(native.requestNotificationPermission).toHaveBeenCalledTimes(1);
    expect(native.getNotificationPermissionStatus.mock.calls.length).toBe(statusCallsBeforeClick + 1);
  });

  it("offers no request permission action when notifications are unavailable on this platform", async () => {
    native.getNotificationPermissionStatus.mockResolvedValue({ authorization: "authorized", authoritative: true, supported: false });
    await act(async () => { render(<NotificationsSection />); });

    expect(screen.getByTestId("notification-permission-status")).toHaveAttribute("data-permission-state", "unavailable");
    expect(screen.queryByRole("button", { name: /request permission/i })).not.toBeInTheDocument();
    expect(native.requestNotificationPermission).not.toHaveBeenCalled();
  });

  it.each([
    ["system", "system"], ["none", "silent"], ["custom", "silent"],
  ])("passes the selected %s sound mode to the native test notification", async (customSoundId, sound) => {
    saveNotificationSettings({ enabled: true, customSoundId, customSoundPath: "/retained.wav" });
    native.probeNotificationDelivery.mockResolvedValue({ outcome: "submitted", testSubmitted: true });
    await act(async () => { render(<NotificationsSection />); });
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: /send test notification/i })); });
    expect(native.probeNotificationDelivery).toHaveBeenCalledWith(true, sound);
  });

  it("disables send test notification button when notifications are disabled", async () => {
    saveNotificationSettings({ enabled: false });

    render(<NotificationsSection />);

    const sendButton = await screen.findByRole("button", { name: /send test notification/i });
    expect(sendButton).toBeDisabled();
  });

  it("disables browse and preview buttons when notifications are disabled with custom sound", async () => {
    saveNotificationSettings({
      enabled: false,
      customSoundId: "custom",
      customSoundPath: "/path/to/sound.mp3",
    });

    render(<NotificationsSection />);

    const browseButton = await screen.findByRole("button", { name: /browse/i });
    const previewButton = await screen.findByRole("button", { name: /preview/i });

    expect(browseButton).toBeDisabled();
    expect(previewButton).toBeDisabled();
  });

  it("requests permission and probes again when a test notification needs permission", async () => {
    saveNotificationSettings({ enabled: true });
    native.getNotificationPermissionStatus.mockResolvedValue({
      authorization: "not-determined",
      authoritative: true,
      supported: true,
    });
    native.probeNotificationDelivery
      .mockResolvedValueOnce({ outcome: "permission-required", testSubmitted: false })
      .mockResolvedValueOnce({ outcome: "submitted", testSubmitted: true });
    native.requestNotificationPermission.mockResolvedValue({ granted: true });

    render(<NotificationsSection />);
    fireEvent.click(await screen.findByRole("button", { name: /send test notification/i }));

    await waitFor(() => {
      expect(native.requestNotificationPermission).toHaveBeenCalledTimes(1);
    });
    expect(native.probeNotificationDelivery).toHaveBeenCalledTimes(2);
  });

  it("requests permission when the master switch is turned on while authorization is not determined", async () => {
    saveNotificationSettings({ enabled: false });
    native.getNotificationPermissionStatus.mockResolvedValue({
      authorization: "not-determined",
      authoritative: true,
      supported: true,
    });

    render(<NotificationsSection />);
    fireEvent.click(await screen.findByRole("switch", { name: /^enable notifications$/i }));

    await waitFor(() => {
      expect(native.requestNotificationPermission).toHaveBeenCalledTimes(1);
    });
  });

  it("shows the structured permission error instead of swallowing it", async () => {
    native.getNotificationPermissionStatus.mockResolvedValue({
      authorization: "not-determined",
      authoritative: true,
      supported: true,
    });
    native.requestNotificationPermission.mockResolvedValue({
      granted: false,
      error: "notifications require a bundled .app",
    });

    render(<NotificationsSection />);
    fireEvent.click(await screen.findByRole("button", { name: /request permission/i }));

    expect(await screen.findByRole("alert")).toHaveTextContent("Couldn't request notification permission.");
    expect(screen.getByTestId("error-detail")).toHaveTextContent("notifications require a bundled .app");
  });

  it("reports why a test notification did not appear when the OS withholds permission", async () => {
    saveNotificationSettings({ enabled: true });
    native.probeNotificationDelivery.mockResolvedValue({
      outcome: "permission-required",
      testSubmitted: false,
    });
    native.requestNotificationPermission.mockResolvedValue({ granted: false });

    render(<NotificationsSection />);

    fireEvent.click(await screen.findByRole("button", { name: /send test notification/i }));

    await waitFor(() => {
      expect(screen.getByRole("alert")).toHaveTextContent(/permission/i);
    });
  });

  it("reports a blocked notification instead of silently doing nothing", async () => {
    saveNotificationSettings({ enabled: true });
    native.probeNotificationDelivery.mockResolvedValue({
      outcome: "blocked-by-system",
      testSubmitted: false,
    });

    render(<NotificationsSection />);

    fireEvent.click(await screen.findByRole("button", { name: /send test notification/i }));

    await waitFor(() => {
      expect(screen.getByRole("alert")).toHaveTextContent(/blocked/i);
    });
  });

  it("does not play the backend sound for the built-in system sound", async () => {
    saveNotificationSettings({ enabled: true, customSoundId: "system" });
    native.probeNotificationDelivery.mockResolvedValue({
      outcome: "submitted",
      testSubmitted: true,
    });

    render(<NotificationsSection />);

    fireEvent.click(await screen.findByRole("button", { name: /send test notification/i }));

    await waitFor(() => expect(native.probeNotificationDelivery).toHaveBeenCalled());
    expect(native.playNotificationSound).not.toHaveBeenCalled();
  });

  it("displays warning when custom sound is selected without a file chosen", async () => {
    saveNotificationSettings({
      enabled: true,
      customSoundId: "custom",
      customSoundPath: null,
    });

    render(<NotificationsSection />);

    const alert = await screen.findByRole("alert");
    expect(alert).toHaveTextContent("Choose an audio file to enable the custom sound.");
  });

  it("persists attentionFrame and fires the settings event when toggling the pane attention border switch", async () => {
    saveNotificationSettings({ enabled: true, attentionFrame: true });

    let eventFiredWith: any = null;
    const listener = (e: Event) => {
      eventFiredWith = (e as CustomEvent).detail;
    };
    window.addEventListener(NOTIFICATION_SETTINGS_EVENT, listener);

    try {
      render(<NotificationsSection />);

      const toggle = await screen.findByRole("switch", { name: /pane attention border/i });
      expect(toggle).toBeInTheDocument();
      expect(toggle).toHaveAttribute("data-state", "checked");

      fireEvent.click(toggle);

      expect(loadNotificationSettings().attentionFrame).toBe(false);
      expect(eventFiredWith).not.toBeNull();
      expect(eventFiredWith.attentionFrame).toBe(false);
    } finally {
      window.removeEventListener(NOTIFICATION_SETTINGS_EVENT, listener);
    }
  });

  it("renders dock badge off hint on macos when dock badge is disabled", async () => {
    native.getNotificationPermissionStatus.mockResolvedValue({
      authorization: "authorized",
      authoritative: true,
      supported: true,
      platform: "macos",
      badgesEnabled: false,
    });
    await act(async () => { render(<NotificationsSection />); });

    expect(screen.getByText("Dock badge: Off")).toBeInTheDocument();
    expect(
      screen.getByText(
        "Enable 'Badge application icon' under System Settings → Notifications → Ferryx."
      )
    ).toBeInTheDocument();
  });

  it("shows registered-capability notice when requesting permission while already authorized", async () => {
    native.getNotificationPermissionStatus.mockResolvedValue({
      authorization: "authorized",
      authoritative: true,
      supported: true,
      platform: "macos",
      badgesEnabled: false,
    });
    native.requestNotificationPermission.mockResolvedValue({ granted: true });

    await act(async () => { render(<NotificationsSection />); });

    const requestButton = screen.getByRole("button", { name: /request permission/i });
    await act(async () => { fireEvent.click(requestButton); });

    expect(native.requestNotificationPermission).toHaveBeenCalledTimes(1);
    expect(
      screen.getByText(
        "macOS does not re-prompt apps that already have permission. Badge notifications were registered — enable 'Badge application icon' under System Settings → Notifications → Ferryx if the Dock badge is missing."
      )
    ).toBeInTheDocument();
  });

  it("hides Request Permission on non-authoritative OSes and when macOS permission is denied", async () => {
    native.getNotificationPermissionStatus.mockResolvedValue({
      authorization: "unknown",
      authoritative: false,
      supported: true,
      platform: "windows",
    });
    const { unmount } = render(<NotificationsSection />);
    await waitFor(() => {
      expect(screen.getByTestId("notification-permission-status")).toHaveTextContent("Managed by OS");
    });
    expect(screen.queryByRole("button", { name: /request permission/i })).not.toBeInTheDocument();
    unmount();

    native.getNotificationPermissionStatus.mockResolvedValue({
      authorization: "denied",
      authoritative: true,
      supported: true,
      platform: "macos",
    });
    await act(async () => { render(<NotificationsSection />); });
    expect(screen.getByTestId("notification-permission-status")).toHaveTextContent("Blocked");
    expect(screen.queryByRole("button", { name: /request permission/i })).not.toBeInTheDocument();
  });

  it("turns finished-command alerts off from its own switch", async () => {
    await act(async () => { render(<NotificationsSection />); });

    expect(loadNotificationSettings().notifyOnFinish).toBe(true);
    fireEvent.click(screen.getByRole("switch", { name: "Finished Commands" }));
    expect(loadNotificationSettings().notifyOnFinish).toBe(false);
  });

  it("keeps attentionFrame enabled even when OS alert notifications are disabled, exposes new toggles, and loads diagnostics", async () => {
    saveNotificationSettings({
      enabled: false,
      attentionFrame: true,
      customSoundId: "system",
    });
    native.getNotificationDiagnostics.mockResolvedValue({
      guiSnapshotPresent: true,
      bundleOrAumid: "dev.ferryx.app",
      permissionSummary: "authorized",
      presence: { main: { focused: true, activityMode: "worktrees", activeSessionRef: null, lastHumanInputMs: 1 } },
      revision: 12,
      counts: {
        dockBadge: 1,
        trayCount: 1,
        inboxStage: 1,
        inboxCenter: 0,
        supervisorNeedsYou: 1,
        worktreesBadge: 1,
        mailBadge: 0,
      },
      events: [{ timestampMs: 10, kind: "dispatch", outcome: "dispatched approval", detail: null }],
    });

    await act(async () => { render(<NotificationsSection />); });

    const borderToggle = screen.getByRole("switch", { name: /pane attention border/i });
    expect(borderToggle).not.toBeDisabled();
    fireEvent.click(borderToggle);
    expect(loadNotificationSettings().attentionFrame).toBe(false);

    const oscToggle = screen.getByRole("switch", { name: "Terminal OSC Notifications" });
    const mailBadgeToggle = screen.getByRole("switch", { name: "Include Mail in Dock Badge" });
    const privacyToggle = screen.getByRole("switch", { name: "Privacy Silence" });
    expect(oscToggle).toBeInTheDocument();
    const finishToggle = screen.getByRole("switch", { name: "Finished Commands" });
    // Finished-command alerts are OS notifications, so the master switch gates them.
    expect(finishToggle).toBeDisabled();
    expect(mailBadgeToggle).toBeInTheDocument();
    expect(privacyToggle).toBeInTheDocument();

    const volumeSlider = screen.getByRole("slider");
    expect(volumeSlider).toHaveAttribute("data-disabled");

    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: /diagnostics/i }));
    });
    await waitFor(() => expect(native.getNotificationDiagnostics).toHaveBeenCalledTimes(1));
    expect(await screen.findByTestId("notification-diagnostics-drawer")).toHaveTextContent("dispatched approval");
  });
});

describe("PhoneAlertsSettings", () => {
  function gateway() {
    return vi.fn(async (path: string, _init?: RequestInit) => {
      if (path === "/api/v1/push/test") return new Response(JSON.stringify({ sent: 1, delivered: 1, removed: 0 }), { status: 200 });
      return new Response(null, { status: 204 });
    });
  }

  beforeEach(() => {
    resetNotificationSettings();
    localStorage.clear();
    mockPushState.mobile = true;
    mockPushState.permission = async () => ({ token: "ab".repeat(32), sandbox: true });
  });
  afterEach(() => {
    cleanup();
    resetNotificationSettings();
  });

  it("asks for native push permission only on the Phone alerts tap, then registers APNs and sends a test", async () => {
    const requestPermission = vi.fn(async () => ({ token: "ab".repeat(32), sandbox: true }));
    mockPushState.permission = requestPermission;
    const request = gateway();
    await act(async () => { render(<PhoneAlertsSettings hostId="host-a" request={request} />); });
    expect(requestPermission).not.toHaveBeenCalled();
    expect(screen.getByRole("button", { name: /send test to this phone/i })).toBeDisabled();

    await act(async () => { fireEvent.click(screen.getByRole("switch", { name: "Phone alerts" })); });

    expect(requestPermission).toHaveBeenCalledTimes(1);
    expect(request).toHaveBeenCalledWith("/api/v1/push/apns", expect.objectContaining({
      method: "POST",
      body: JSON.stringify({
        token: "ab".repeat(32),
        sandbox: true,
        phoneNeedsInput: true,
        phoneFinishedMode: "longTurns",
        phoneErrorEnabled: true,
        phoneLoudness: {},
      }),
    }));
    expect(screen.getByRole("switch", { name: "Phone alerts" })).toHaveAttribute("data-state", "checked");

    await act(async () => {
      fireEvent.click(screen.getByRole("combobox", { name: /finishes/i }));
    });
    await act(async () => {
      fireEvent.click(await screen.findByRole("option", { name: "Every turn" }));
    });
    expect(readHostPhoneAlertPreferences("host-a").phoneFinishedMode).toBe("everyTurn");
    expect(request).toHaveBeenCalledWith("/api/v1/push/preferences", expect.objectContaining({
      body: JSON.stringify({
        phoneNeedsInput: true,
        phoneFinishedMode: "everyTurn",
        phoneErrorEnabled: true,
        phoneLoudness: {},
      }),
    }));

    await act(async () => { fireEvent.click(screen.getByRole("button", { name: /send test to this phone/i })); });
    expect(request).toHaveBeenCalledWith("/api/v1/push/test", { method: "POST" });
    expect(screen.getByText(/test alert sent/i)).toBeInTheDocument();
  });

  it("still shows alerts on when the sheet is reopened, for that host only", async () => {
    const request = gateway();
    const first = await act(async () => render(<PhoneAlertsSettings hostId="host-a" request={request} />));
    await act(async () => { fireEvent.click(screen.getByRole("switch", { name: "Phone alerts" })); });
    first.unmount();

    const reopened = await act(async () => render(<PhoneAlertsSettings hostId="host-a" request={request} />));
    expect(screen.getByRole("switch", { name: "Phone alerts" })).toHaveAttribute("data-state", "checked");
    reopened.unmount();

    await act(async () => { render(<PhoneAlertsSettings hostId="host-b" request={request} />); });
    expect(screen.getByRole("switch", { name: "Phone alerts" })).toHaveAttribute("data-state", "unchecked");
  });

  it("shows an error and never registers APNs when native push permission returns no token", async () => {
    const requestPermission = vi.fn(async () => null);
    mockPushState.permission = requestPermission;
    const request = gateway();
    await act(async () => { render(<PhoneAlertsSettings hostId="host-a" request={request} />); });
    await act(async () => { fireEvent.click(screen.getByRole("switch", { name: "Phone alerts" })); });

    expect(requestPermission).toHaveBeenCalledTimes(1);
    expect(request).not.toHaveBeenCalled();
    expect(screen.getByText("Phone alerts could not be turned on. Try again.")).toBeInTheDocument();
  });

  it("omits unset phoneLoudness keys locally while posting explicit null to reset a gateway override back to default", async () => {
    const request = gateway();
    await act(async () => { render(<PhoneAlertsSettings hostId="host-a" request={request} />); });
    await act(async () => { fireEvent.click(screen.getByRole("switch", { name: "Phone alerts" })); });
    request.mockClear();

    await act(async () => {
      fireEvent.click(screen.getByRole("combobox", { name: "Decision loudness" }));
    });
    await act(async () => {
      fireEvent.click(await screen.findByRole("option", { name: "Decision: Passive" }));
    });
    expect(readHostPhoneAlertPreferences("host-a").phoneLoudness).toEqual({ decision: "passive" });
    expect(request).toHaveBeenLastCalledWith(
      "/api/v1/push/preferences",
      expect.objectContaining({
        body: JSON.stringify({
          phoneNeedsInput: true,
          phoneFinishedMode: "longTurns",
          phoneErrorEnabled: true,
          phoneLoudness: { decision: "passive" },
        }),
      }),
    );

    await act(async () => {
      fireEvent.click(screen.getByRole("combobox", { name: "Error loudness" }));
    });
    await act(async () => {
      fireEvent.click(await screen.findByRole("option", { name: "Error: Time Sensitive" }));
    });

    await act(async () => {
      fireEvent.click(screen.getByRole("combobox", { name: "Decision loudness" }));
    });
    await act(async () => {
      fireEvent.click(await screen.findByRole("option", { name: "Decision: Default" }));
    });

    expect(readHostPhoneAlertPreferences("host-a").phoneLoudness).toEqual({ error: "timeSensitive" });
    expect("decision" in readHostPhoneAlertPreferences("host-a").phoneLoudness).toBe(false);
    expect(request).toHaveBeenLastCalledWith(
      "/api/v1/push/preferences",
      expect.objectContaining({
        body: JSON.stringify({
          phoneNeedsInput: true,
          phoneFinishedMode: "longTurns",
          phoneErrorEnabled: true,
          phoneLoudness: { decision: null, error: "timeSensitive" },
        }),
      }),
    );
  });

  it("rolls back optimistic preference changes and renders an inline error when the gateway rejects /api/v1/push/preferences", async () => {
    const request = vi.fn(async (path: string) => {
      if (path === "/api/v1/push/preferences") return new Response(null, { status: 500 });
      return new Response(null, { status: 204 });
    });
    await act(async () => { render(<PhoneAlertsSettings hostId="host-a" request={request} />); });
    await act(async () => { fireEvent.click(screen.getByRole("switch", { name: "Phone alerts" })); });

    const needsInputSwitch = screen.getByRole("switch", { name: "Phone alert when an agent needs input" });
    expect(needsInputSwitch).toHaveAttribute("data-state", "checked");

    await act(async () => { fireEvent.click(needsInputSwitch); });

    await waitFor(() => {
      expect(screen.getByTestId("phone-alerts-pref-error")).toHaveTextContent(
        "Could not update phone alert preferences. Try again.",
      );
    });
    expect(needsInputSwitch).toHaveAttribute("data-state", "checked");
    expect(readHostPhoneAlertPreferences("host-a").phoneNeedsInput).toBe(true);
  });

  it("rolls back to a superseded change the gateway accepted, not to the state before it", async () => {
    const answers: ((response: Response) => void)[] = [];
    const request = vi.fn(async (path: string) =>
      path === "/api/v1/push/preferences"
        ? new Promise<Response>((resolve) => { answers.push(resolve); })
        : new Response(null, { status: 204 }));
    await act(async () => { render(<PhoneAlertsSettings hostId="host-a" request={request} />); });
    await act(async () => { fireEvent.click(screen.getByRole("switch", { name: "Phone alerts" })); });

    const needsInputSwitch = screen.getByRole("switch", { name: "Phone alert when an agent needs input" });
    await act(async () => { fireEvent.click(needsInputSwitch); });
    await act(async () => { fireEvent.click(needsInputSwitch); });
    await act(async () => { answers[0](new Response(null, { status: 204 })); });
    await act(async () => { answers[1](new Response(null, { status: 500 })); });

    expect(needsInputSwitch).toHaveAttribute("data-state", "unchecked");
    expect(readHostPhoneAlertPreferences("host-a").phoneNeedsInput).toBe(false);
  });

  it("scopes phone alert preferences per hostId so editing Host A never overwrites Host B", async () => {
    const request = gateway();
    const { rerender } = await act(async () => render(<PhoneAlertsSettings hostId="host-a" request={request} />));
    await act(async () => { fireEvent.click(screen.getByRole("switch", { name: "Phone alerts" })); });

    await act(async () => {
      fireEvent.click(screen.getByRole("switch", { name: "Phone alert when an agent needs input" }));
    });
    await act(async () => {
      fireEvent.click(screen.getByRole("combobox", { name: /finishes/i }));
    });
    await act(async () => {
      fireEvent.click(await screen.findByRole("option", { name: "Every turn" }));
    });

    expect(screen.getByRole("switch", { name: "Phone alert when an agent needs input" })).toHaveAttribute(
      "data-state",
      "unchecked",
    );
    expect(readHostPhoneAlertPreferences("host-a")).toMatchObject({
      phoneNeedsInput: false,
      phoneFinishedMode: "everyTurn",
    });

    // Switch to Host B: must retain its own defaults, unaffected by Host A's edits.
    await act(async () => {
      rerender(<PhoneAlertsSettings hostId="host-b" request={request} />);
    });
    expect(screen.getByRole("switch", { name: "Phone alert when an agent needs input" })).toHaveAttribute(
      "data-state",
      "checked",
    );
    expect(screen.getByRole("combobox", { name: /finishes/i })).toHaveTextContent("Long turns only");
    expect(readHostPhoneAlertPreferences("host-b")).toMatchObject({
      phoneNeedsInput: true,
      phoneFinishedMode: "longTurns",
    });

    // Switch back to Host A: Host A's preferences remain intact.
    await act(async () => {
      rerender(<PhoneAlertsSettings hostId="host-a" request={request} />);
    });
    expect(screen.getByRole("switch", { name: "Phone alert when an agent needs input" })).toHaveAttribute(
      "data-state",
      "unchecked",
    );
    expect(screen.getByRole("combobox", { name: /finishes/i })).toHaveTextContent("Every turn");
  });
});

