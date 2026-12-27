import { act, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { getMailTransport, setMailTransport, type MailTransport } from "../../../../shellTransport";
import { captureMailLink, takeScheduledTap } from "../../../scheduled_link";
import { announceScheduleChanged, scheduleMode } from "../../../scheduled_confirm";
import type { SendLaterItem } from "../../../types";
import { MailPaneVisibleContext } from "../../../pane_scope";
import type { PhoneMail } from "../../../scheduled_confirm";
import { ScheduledSendPrompt, ShellScheduledSendPrompt } from "../ScheduledSendPrompt";

const { api, toast } = vi.hoisted(() => ({
  api: {
    listScheduledSends: vi.fn(),
    sendScheduledNow: vi.fn(),
    cancelScheduledSend: vi.fn(),
    rescheduleScheduledSend: vi.fn(),
  },
  toast: vi.fn(),
}));

vi.mock("../../../api", () => api);
vi.mock("../../ui/Toast", () => ({ useToast: () => ({ toast }), Toaster: () => null }));

const NOW = new Date("2026-09-05T12:00:00Z");

const row = (id: string, at: string, over: Partial<SendLaterItem> = {}): SendLaterItem => ({
  id,
  account_id: "a",
  to_addresses: '["to@example.test"]',
  cc_addresses: null,
  bcc_addresses: null,
  subject: `subject ${id}`,
  body_html: null,
  body_text: `body ${id}`,
  scheduled_at: at,
  status: "pending",
  created_at: at,
  mode: "confirm",
  ...over,
});

const sync = vi.fn();
const phone = {
  kind: "mobile",
  syncScheduleNotifications: sync,
  setOutboxNotice: vi.fn(async () => {}),
} as unknown as MailTransport;

const settle = () => act(async () => { await vi.advanceTimersByTimeAsync(0); });
const mount = async () => {
  render(<ScheduledSendPrompt refreshKey={0} />);
  await settle();
};

describe("ScheduledSendPrompt", () => {
  beforeEach(() => {
    vi.useFakeTimers();
    vi.setSystemTime(NOW);
    vi.clearAllMocks();
    takeScheduledTap();
    sync.mockResolvedValue({ permission: true });
    api.sendScheduledNow.mockResolvedValue({ changed: true, status: "sent" });
    api.cancelScheduledSend.mockResolvedValue({ changed: true });
    setMailTransport(phone);
  });

  afterEach(() => {
    setMailTransport(null);
    vi.useRealTimers();
  });

  it("shows nothing and leaves scheduling alone without phone notifications", async () => {
    setMailTransport(null);
    await mount();
    expect(api.listScheduledSends).not.toHaveBeenCalled();
    expect(scheduleMode("2026-09-05T13:00:00Z", 5)).toEqual({});
  });

  it("makes only a send beyond the undo window wait for the user", () => {
    expect(scheduleMode("2026-09-05T13:00:00Z", 5)).toEqual({ mode: "confirm" });
    expect(scheduleMode("2026-09-05T12:00:05Z", 5)).toEqual({});
  });

  it("prompts at the due time while the app is in front", async () => {
    api.listScheduledSends.mockResolvedValue([row("s1", "2026-09-05T12:01:00Z")]);
    await mount();
    expect(screen.queryByRole("dialog")).toBeNull();
    expect(sync).toHaveBeenLastCalledWith([expect.objectContaining({ id: "s1", dueAtMs: NOW.getTime() + 60_000 })]);
    await act(async () => { await vi.advanceTimersByTimeAsync(60_000); });
    expect(screen.getByText("body s1")).toBeInTheDocument();
    for (const name of ["Send now", "Change time", "Cancel"]) {
      expect(screen.getByRole("button", { name })).toBeInTheDocument();
    }
    expect(api.sendScheduledNow).not.toHaveBeenCalled();
  });

  it("sends once however often the button is tapped", async () => {
    api.listScheduledSends.mockResolvedValue([row("s1", "2026-09-05T11:00:00Z")]);
    await mount();
    const send = screen.getByRole("button", { name: "Send now" });
    fireEvent.click(send);
    fireEvent.click(send);
    await settle();
    expect(api.sendScheduledNow).toHaveBeenCalledTimes(1);
  });

  it("opens the tapped message first", async () => {
    api.listScheduledSends.mockResolvedValue([row("s1", "2026-09-05T10:00:00Z"), row("s2", "2026-09-05T11:00:00Z")]);
    expect(captureMailLink("/?panel=mail&scheduled=s2")).toBe(true);
    await mount();
    expect(screen.getByText("body s2")).toBeInTheDocument();
  });

  it("removes the notification when the send is cancelled", async () => {
    api.listScheduledSends.mockResolvedValueOnce([row("s1", "2026-09-05T11:00:00Z")]).mockResolvedValue([]);
    await mount();
    fireEvent.click(screen.getByRole("button", { name: "Cancel" }));
    await settle();
    expect(api.cancelScheduledSend).toHaveBeenCalledWith("s1");
    expect(sync).toHaveBeenLastCalledWith([]);
  });

  it("warns when notifications are denied and still shows the overdue mail", async () => {
    sync.mockResolvedValue({ permission: false });
    api.listScheduledSends.mockResolvedValue([row("s1", "2026-09-05T11:00:00Z")]);
    await mount();
    expect(toast).toHaveBeenCalledWith("warning", expect.stringContaining("Notifications are off"));
    expect(screen.getByText("body s1")).toBeInTheDocument();
  });

  it("says so when the row was already sent elsewhere", async () => {
    api.listScheduledSends.mockResolvedValueOnce([row("s1", "2026-09-05T11:00:00Z")]).mockResolvedValue([]);
    api.sendScheduledNow.mockResolvedValue({ changed: false, status: "sent" });
    await mount();
    fireEvent.click(screen.getByRole("button", { name: "Send now" }));
    await settle();
    expect(toast).toHaveBeenCalledWith("warning", expect.any(String));
    expect(screen.queryByRole("dialog")).toBeNull();
  });

  it("keeps reading its own store after another source is bound", async () => {
    const seen: (string | undefined)[] = [];
    api.listScheduledSends.mockImplementation(async () => {
      seen.push(getMailTransport().kind);
      return [];
    });
    await mount();
    setMailTransport({ kind: "remote" } as unknown as MailTransport);
    await act(async () => {
      announceScheduleChanged();
      await vi.advanceTimersByTimeAsync(0);
    });
    expect(seen).toEqual(["mobile", "mobile"]);
  });

  it("prompts at the due time outside Mail from this phone's store, binding nothing", async () => {
    setMailTransport(null);
    const seen: (string | undefined)[] = [];
    api.listScheduledSends.mockImplementation(async () => {
      seen.push(getMailTransport().kind);
      return [row("s1", "2026-09-05T12:01:00Z")];
    });
    render(<ShellScheduledSendPrompt mail={phone as PhoneMail} computer={null} />);
    await settle();
    expect(screen.queryByRole("dialog")).toBeNull();
    await act(async () => { await vi.advanceTimersByTimeAsync(60_000); });
    expect(screen.getByText("body s1")).toBeInTheDocument();
    expect(seen).toEqual(["mobile"]);
    expect(getMailTransport().kind).toBe("tauri");
  });

  it("leaves a notification tap to the mail view", async () => {
    api.listScheduledSends.mockResolvedValue([row("s1", "2026-09-05T13:00:00Z")]);
    captureMailLink("/?panel=mail&scheduled=s1");
    render(<ShellScheduledSendPrompt mail={phone as PhoneMail} computer={null} />);
    await settle();
    expect(screen.queryByRole("dialog")).toBeNull();
    expect(takeScheduledTap()).toBe("s1");
  });

  it("stays out of the way while its mail pane is hidden", async () => {
    api.listScheduledSends.mockResolvedValue([row("s1", "2026-09-05T11:00:00Z")]);
    render(
      <MailPaneVisibleContext.Provider value={false}>
        <ScheduledSendPrompt refreshKey={0} />
      </MailPaneVisibleContext.Provider>,
    );
    await settle();
    expect(screen.queryByRole("dialog")).toBeNull();
  });

  it("never offers an uncertain or auto row", async () => {
    api.listScheduledSends.mockResolvedValue([
      row("s1", "2026-09-05T11:00:00Z", { status: "uncertain" }),
      row("s2", "2026-09-05T11:00:00Z", { mode: "auto" }),
    ]);
    await mount();
    expect(screen.queryByRole("dialog")).toBeNull();
    expect(api.sendScheduledNow).not.toHaveBeenCalled();
  });
});
