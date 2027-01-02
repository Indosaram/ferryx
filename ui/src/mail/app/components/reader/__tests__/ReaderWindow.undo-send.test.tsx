import { render, screen, fireEvent, waitFor } from "@testing-library/react";
import { describe, it, expect, vi, beforeEach } from "vitest";
import { ReaderWindow } from "../ReaderWindow";
import { createMockEmailDetail, TestProviders } from "../../../test/mocks";

const {
  sendEmailMock, scheduleSendMock, cancelScheduledSendMock, listScheduledSendsMock,
  getEmailMock, emitMailUpdatedMock, toastMock, settings,
} = vi.hoisted(() => ({
  sendEmailMock: vi.fn(),
  // The quick reply's undo send is a backend ScheduleSend row (contract C5), cancelled on Undo.
  scheduleSendMock: vi.fn(),
  cancelScheduledSendMock: vi.fn(),
  listScheduledSendsMock: vi.fn(),
  getEmailMock: vi.fn(),
  emitMailUpdatedMock: vi.fn(),
  toastMock: vi.fn(),
  settings: { undoSendDelay: 5 },
}));

vi.mock("../../../api", () => ({
  getEmail: getEmailMock,
  markRead: vi.fn().mockResolvedValue(undefined),
  sendEmail: sendEmailMock,
  scheduleSend: scheduleSendMock,
  cancelScheduledSend: cancelScheduledSendMock,
  listScheduledSends: listScheduledSendsMock,
  md5Hash: vi.fn().mockResolvedValue("mock-hash"),
  toggleStar: vi.fn().mockResolvedValue(undefined),
  deleteEmail: vi.fn().mockResolvedValue(undefined),
  // The quick reply threads under the original (In-Reply-To / References).
  getReplyContext: vi.fn().mockResolvedValue({ original_message_id: "<orig@example.com>", original_references: "<root@example.com>" }),
}));

vi.mock("../../../hooks/usePopoutWindow", () => ({
  useMailUpdatedListener: vi.fn(),
  usePopoutWindow: () => ({ openCompose: vi.fn(), openReader: vi.fn() }),
  emitMailUpdated: emitMailUpdatedMock,
  closeSelf: vi.fn(),
}));

vi.mock("../../../hooks/useSettings", () => ({
  useSettings: () => settings,
}));

vi.mock("../../ui/Toast", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../ui/Toast")>();
  return {
    ...actual,
    useToast: () => ({ toast: toastMock }),
  };
});

vi.mock("../../common/UndoSendToast", () => ({
  UndoSendToast: ({ onComplete, onUndo }: { onComplete: () => void; onUndo: () => void }) => (
    <>
      <button type="button" onClick={onComplete}>Complete send</button>
      <button type="button" onClick={onUndo}>Undo send</button>
    </>
  ),
}));

describe("ReaderWindow quick reply undo send", () => {
  const mockEmail = createMockEmailDetail({
    email: {
      id: "email-1",
      account_id: "acc-1",
      from_address: "alice@example.com",
      from_name: "Alice",
      to_addresses: "user@example.com",
      subject: "Important Project Update",
      body_text: "Please review the notes.",
      is_read: true,
    },
  });

  beforeEach(() => {
    vi.clearAllMocks();
    settings.undoSendDelay = 5;
    getEmailMock.mockResolvedValue(mockEmail);
    sendEmailMock.mockResolvedValue({ status: "sent" });
    scheduleSendMock.mockResolvedValue({ id: "row-1", status: "pending" });
    cancelScheduledSendMock.mockResolvedValue({ changed: true, cancelled: true, status: "cancelled" });
    listScheduledSendsMock.mockResolvedValue([]);
  });

  /** Types `text` into the quick reply and clicks Send; answers the clock window around the click. */
  async function sendQuickReply(text: string): Promise<{ before: number; after: number }> {
    const textarea = await screen.findByPlaceholderText("Quick reply...");
    fireEvent.change(textarea, { target: { value: text } });
    const before = Date.now();
    fireEvent.click(screen.getByRole("button", { name: "Send reply" }));
    return { before, after: Date.now() };
  }

  it("hands the reply to the backend scheduler and needs no flush when the window closes", async () => {
    const { unmount } = render(<ReaderWindow emailId="email-1" />, { wrapper: TestProviders });

    const { before, after } = await sendQuickReply("Got it, thanks Alice!");
    await screen.findByRole("button", { name: /complete send/i });

    expect(scheduleSendMock).toHaveBeenCalledTimes(1);
    const scheduled = scheduleSendMock.mock.calls[0][0];
    expect(scheduled).toEqual(
      expect.objectContaining({
        account_id: "acc-1",
        to: ["alice@example.com"],
        subject: "Re: Important Project Update",
        body_text: "Got it, thanks Alice!",
        in_reply_to: "<orig@example.com>",
        references: "<root@example.com> <orig@example.com>",
      }),
    );
    const dueAt = Date.parse(scheduled.scheduled_at);
    expect(dueAt).toBeGreaterThanOrEqual(before + 5000);
    expect(dueAt).toBeLessThanOrEqual(after + 5000);
    expect(screen.getByPlaceholderText("Quick reply...")).toHaveValue("");

    // Closing the window leaves delivery to the daemon: nothing is sent from the UI.
    window.dispatchEvent(new Event("beforeunload"));
    unmount();
    expect(sendEmailMock).not.toHaveBeenCalled();
    expect(cancelScheduledSendMock).not.toHaveBeenCalled();
  });

  it("leaves delivery to the daemon when the undo window closes", async () => {
    render(<ReaderWindow emailId="email-1" />, { wrapper: TestProviders });

    await sendQuickReply("Finished send normally.");
    fireEvent.click(await screen.findByRole("button", { name: /complete send/i }));

    await waitFor(() => {
      expect(screen.queryByRole("button", { name: /complete send/i })).not.toBeInTheDocument();
    });
    expect(emitMailUpdatedMock).toHaveBeenCalledWith("email-1", "send");
    expect(sendEmailMock).not.toHaveBeenCalled();
    expect(cancelScheduledSendMock).not.toHaveBeenCalled();
  });

  it("cancels the scheduled row on Undo and restores the reply text", async () => {
    render(<ReaderWindow emailId="email-1" />, { wrapper: TestProviders });

    await sendQuickReply("Accidental reply draft");
    fireEvent.click(await screen.findByRole("button", { name: /undo send/i }));

    await waitFor(() => {
      expect(screen.getByPlaceholderText("Quick reply...")).toHaveValue("Accidental reply draft");
    });
    expect(cancelScheduledSendMock).toHaveBeenCalledWith("row-1");
    expect(toastMock).toHaveBeenCalledWith("success", "Send cancelled");
    expect(screen.queryByRole("button", { name: /undo send/i })).not.toBeInTheDocument();
    expect(sendEmailMock).not.toHaveBeenCalled();
  });

  it("warns and keeps the reply cleared when the cancel comes too late", async () => {
    cancelScheduledSendMock.mockResolvedValue({ changed: false, cancelled: false, status: "sending" });
    render(<ReaderWindow emailId="email-1" />, { wrapper: TestProviders });

    await sendQuickReply("Already on its way");
    fireEvent.click(await screen.findByRole("button", { name: /undo send/i }));

    await waitFor(() => {
      expect(toastMock).toHaveBeenCalledWith("warning", "Too late to undo: the email was already sent.");
    });
    expect(screen.getByPlaceholderText("Quick reply...")).toHaveValue("");
    expect(toastMock).not.toHaveBeenCalledWith("success", "Send cancelled");
  });

  it("sends directly without the scheduler when the undo delay is 0", async () => {
    settings.undoSendDelay = 0;
    render(<ReaderWindow emailId="email-1" />, { wrapper: TestProviders });

    await sendQuickReply("Right now please.");

    await waitFor(() => {
      expect(toastMock).toHaveBeenCalledWith("success", "Reply sent");
    });
    expect(sendEmailMock).toHaveBeenCalledWith(
      expect.objectContaining({ account_id: "acc-1", to: ["alice@example.com"], body_text: "Right now please." }),
    );
    expect(scheduleSendMock).not.toHaveBeenCalled();
    expect(screen.queryByRole("button", { name: /undo send/i })).not.toBeInTheDocument();
    expect(screen.getByPlaceholderText("Quick reply...")).toHaveValue("");
  });

  it("offers Retry when the email fails to load and shows it once the retry succeeds", async () => {
    getEmailMock.mockRejectedValueOnce(new Error("offline"));
    render(<ReaderWindow emailId="email-1" />, { wrapper: TestProviders });

    expect(await screen.findByRole("alert")).toHaveTextContent("Failed to load email");
    expect(screen.getByTestId("error-detail")).toHaveTextContent("offline");
    fireEvent.click(screen.getByRole("button", { name: "Retry" }));

    expect(await screen.findByText("Important Project Update")).toBeInTheDocument();
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
  });
});
