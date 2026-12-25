import { act, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { MailOtpBanner } from "@/components/MailOtpBanner";
import { useMailShellMonitor } from "../useMailShellMonitor";
import {
  setMailTransport,
  type MailBackendEvent,
  type MailStatus,
  type MailTransport,
} from "../shellTransport";
import { setMailUnreadCount, useMailUnreadCount } from "../unreadStore";
import { useTrayBadge } from "../app/hooks/useTrayBadge";
import {
  agentStreamArgs,
  backfillArgs,
  importArgs,
  outboxArgs,
} from "../app/mojo_client";

const submitLocalAttentionMock = vi.fn(async (_input: unknown) => undefined);
const isTauriRuntimeMock = vi.fn(() => false);

vi.mock("@/lib/tauri", () => ({
  isTauriRuntime: () => isTauriRuntimeMock(),
  toIpcError: (e: unknown) => ({ code: "INTERNAL", message: String(e), details: {} }),
  submitLocalAttention: (input: unknown) => submitLocalAttentionMock(input),
}));

function createFakeTransport(initialStatus: MailStatus = { configured: true, opened: true }) {
  const listeners = new Set<(event: MailBackendEvent) => void>();
  const call = vi.fn(async (method: string, _args: readonly unknown[]) => {
    if (method === "GetUnreadSummary") {
      return { ok: true, resultJson: JSON.stringify({ total_unread: 5, by_account: [] }) };
    }
    if (method === "GetAppSetting") {
      return {
        ok: true,
        resultJson: JSON.stringify(
          JSON.stringify({
            desktop_notifications: true,
            sound_enabled: true,
            unread_badge_enabled: true,
            notification_preview: "sender_subject",
          }),
        ),
      };
    }
    if (method === "FilterMutedMessageIds") {
      const ids = JSON.parse(String(_args[1] ?? "[]")) as string[];
      return { ok: true, resultJson: JSON.stringify(ids) };
    }
    return { ok: true, resultJson: "null" };
  });
  const subscribe = vi.fn((listener: (event: MailBackendEvent) => void) => {
    listeners.add(listener);
    return () => {
      listeners.delete(listener);
    };
  });
  const status = vi.fn(async () => initialStatus);
  const transport: MailTransport = {
    kind: "tauri",
    call,
    subscribe,
    status,
  };
  return {
    transport,
    call,
    subscribe,
    status,
    emit(event: MailBackendEvent) {
      for (const listener of listeners) listener(event);
    },
  };
}

function Harness({
  enabled = true,
  onOpenEmail = vi.fn(),
}: {
  enabled?: boolean;
  onOpenEmail?: (target: { accountId: string; emailId: string }) => void;
}) {
  const monitor = useMailShellMonitor({ enabled, onOpenEmail });
  const unread = useMailUnreadCount();
  return (
    <div>
      <span data-testid="unread-count">{unread}</span>
      <MailOtpBanner
        otp={monitor.activeOtp}
        onDismiss={monitor.dismissOtp}
        onOpenEmail={monitor.openOtpEmail}
      />
    </div>
  );
}

describe("useMailShellMonitor & Wave 1 event wiring", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    isTauriRuntimeMock.mockReturnValue(false);
    setMailUnreadCount(0);
    setMailTransport(null);
  });

  it("stays passive without calling GetUnreadSummary when mail is not configured", async () => {
    const fake = createFakeTransport({ configured: false, opened: false });
    setMailTransport(fake.transport);

    render(<Harness />);

    await waitFor(() => expect(fake.status).toHaveBeenCalledTimes(1));
    expect(fake.subscribe).toHaveBeenCalledWith(expect.any(Function), { passive: true });
    expect(fake.call).not.toHaveBeenCalledWith("GetUnreadSummary", expect.anything());
    expect(screen.getByTestId("unread-count").textContent).toBe("0");
  });

  it("populates unread badge at boot and updates on unreadChanged without clearing on Mail unmount", async () => {
    const fake = createFakeTransport({ configured: true, opened: true });
    setMailTransport(fake.transport);

    function MailPaneBadgeProbe({ count }: { count: number }) {
      useTrayBadge(count);
      return null;
    }

    const { rerender } = render(<Harness />);
    await waitFor(() => expect(screen.getByTestId("unread-count").textContent).toBe("5"));

    rerender(
      <>
        <Harness />
        <MailPaneBadgeProbe count={7} />
      </>,
    );
    await waitFor(() => expect(screen.getByTestId("unread-count").textContent).toBe("7"));

    // Unmounting MailPane while shell monitor is mounted must NOT wipe unread count to 0.
    rerender(<Harness />);
    expect(screen.getByTestId("unread-count").textContent).toBe("7");

    act(() => {
      fake.emit({ kind: "unreadChanged", totalUnread: 12 });
    });
    expect(screen.getByTestId("unread-count").textContent).toBe("12");
  });

  it("dispatches native OS notification on unmuted newMail and deduplicates repeats", async () => {
    const fake = createFakeTransport({ configured: true, opened: true });
    setMailTransport(fake.transport);

    render(<Harness />);
    await waitFor(() => expect(fake.call).toHaveBeenCalledWith("GetUnreadSummary", []));

    const newMail: MailBackendEvent = {
      kind: "newMail",
      accountId: "acc-1",
      emailId: "em-99",
      messageId: "<m99@example.com>",
      sender: "Alice",
      subject: "Launch checklist",
      cursor: 1,
      epoch: 1,
    };

    await act(async () => {
      fake.emit(newMail);
      fake.emit(newMail);
    });

    await waitFor(() => expect(submitLocalAttentionMock).toHaveBeenCalledTimes(1));
    expect(submitLocalAttentionMock).toHaveBeenCalledWith(
      expect.objectContaining({
        type: "mailAlert",
        source: "mailArrival",
        sound: "system",
        sender: "Alice",
        subject: "Launch checklist",
        preview: "sender_subject",
        accountId: "acc-1",
        emailId: "em-99",
      }),
    );
  });

  it("skips submitLocalAttention for newMail and scheduler events in desktop Tauri shell while keeping unread count updates", async () => {
    isTauriRuntimeMock.mockReturnValue(true);
    const fake = createFakeTransport({ configured: true, opened: true });
    setMailTransport(fake.transport);

    render(<Harness />);
    await waitFor(() => expect(screen.getByTestId("unread-count").textContent).toBe("5"));

    await act(async () => {
      fake.emit({
        kind: "newMail",
        accountId: "acc-1",
        emailId: "em-100",
        messageId: "<m100@example.com>",
        sender: "Bob",
        subject: "Desktop dedup",
        cursor: 2,
        epoch: 1,
      });
      fake.emit({
        kind: "scheduler",
        accountId: "acc-1",
        emailId: "em-101",
        itemId: "rem-1",
        event: "reminderTriggered",
      });
      fake.emit({
        kind: "scheduler",
        accountId: "acc-1",
        emailId: "em-102",
        itemId: "snz-1",
        event: "snoozeTriggered",
      });
      fake.emit({ kind: "unreadChanged", totalUnread: 9 });
      await Promise.resolve();
    });

    expect(submitLocalAttentionMock).not.toHaveBeenCalled();
    expect(screen.getByTestId("unread-count").textContent).toBe("9");
  });

  it("renders MailOtpBanner on otpDetected and supports copy and open-email", async () => {
    const fake = createFakeTransport({ configured: true, opened: true });
    setMailTransport(fake.transport);
    const onOpenEmail = vi.fn();
    const writeText = vi.fn(async () => undefined);
    Object.assign(navigator, { clipboard: { writeText } });

    render(<Harness onOpenEmail={onOpenEmail} />);

    act(() => {
      fake.emit({
        kind: "otpDetected",
        accountId: "acc-1",
        emailId: "em-otp",
        sender: "GitHub",
        subject: "Your verification code",
        code: "482910",
        expiresAtMs: Date.now() + 180_000,
      });
    });

    expect(screen.getByTestId("mail-otp-banner")).toBeTruthy();
    expect(screen.getByTestId("mail-otp-code").textContent).toBe("482910");

    fireEvent.click(screen.getByTestId("mail-otp-copy-button"));
    await waitFor(() => expect(writeText).toHaveBeenCalledWith("482910"));

    fireEvent.click(screen.getByText("Open email"));
    expect(onOpenEmail).toHaveBeenCalledWith({ accountId: "acc-1", emailId: "em-otp" });
  });

  it("maps outbox, backfill, importProgress, and agentStream wire payloads", () => {
    expect(
      outboxArgs({ kind: "outbox", accountId: "a1", state: "queued", count: 2, error: null }),
    ).toEqual([
      "a1",
      JSON.stringify({ event: "outbox-queued", data: { account_id: "a1", count: 2, error: "" } }),
    ]);

    expect(
      backfillArgs({ kind: "backfill", accountId: "a1", state: "progress", completed: 5, total: 20, error: null }),
    ).toEqual([
      "backfill-progress",
      JSON.stringify({ account_id: "a1", state: "progress", completed: 5, total: 20, error: "" }),
    ]);

    expect(
      importArgs({
        kind: "importProgress",
        accountId: "a1",
        state: "completed",
        processed: 10,
        total: 10,
        imported: 10,
        error: null,
      }),
    ).toEqual([
      JSON.stringify({
        event: "import-progress",
        data: { account_id: "a1", state: "completed", processed: 10, total: 10, imported: 10, error: "" },
      }),
    ]);

    expect(
      agentStreamArgs({ kind: "agentStream", sessionId: "s1", event: "chunk", content: "hi", error: null }),
    ).toEqual(["s1", JSON.stringify({ kind: "token", payload: { delta: "hi" } })]);
  });
});
