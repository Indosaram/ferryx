import { render, screen, fireEvent, waitFor, act } from "@testing-library/react";
import { useEffect } from "react";
import { describe, it, expect, vi, beforeEach } from "vitest";
import { ComposeWindow } from "../ComposeWindow";
import { TestProviders } from "../../../test/mocks";
import type { AccountSummary } from "../../../types";

const {
  toastMock, sendEmailMock, scheduleSendMock, cancelScheduledSendMock, listScheduledSendsMock,
  listAccountsMock, composeInitPayload, closeSelfMock,
} = vi.hoisted(() => ({
  toastMock: vi.fn(),
  sendEmailMock: vi.fn().mockResolvedValue(undefined),
  // The popout's undo send is a backend ScheduleSend row (contract C5), cancelled on Undo.
  scheduleSendMock: vi.fn(),
  cancelScheduledSendMock: vi.fn(),
  listScheduledSendsMock: vi.fn(),
  listAccountsMock: vi.fn(),
  composeInitPayload: {
    to: "friend@example.com",
    cc: "",
    bcc: "",
    subject: "Hello",
    body: "Plain text",
    bodyHtml: "<p>Plain text</p>",
    accountId: "acc-1",
  },
  closeSelfMock: vi.fn(),
}));


vi.mock("../../../events", () => ({
  emit: vi.fn().mockResolvedValue(undefined),
  listen: vi.fn((event: string, handler: (event: { payload: unknown }) => void) => {
    if (event === "compose:init") {
      queueMicrotask(() => handler({ payload: composeInitPayload }));
    }
    return Promise.resolve(() => {});
  }),
}));

vi.mock("../../../api", () => ({
  listAccounts: listAccountsMock,
  sendEmail: sendEmailMock,
  scheduleSend: scheduleSendMock,
  cancelScheduledSend: cancelScheduledSendMock,
  listScheduledSends: listScheduledSendsMock,
  adjustTone: vi.fn().mockResolvedValue({ adjusted_text: "" }),
  encryptEmailPgp: vi.fn().mockResolvedValue("encrypted body"),
  listSignatures: vi.fn().mockResolvedValue([]),
  listTemplates: vi.fn().mockResolvedValue([]),
}));
vi.mock("../RichTextEditor", () => ({
  RichTextEditor: ({ content, placeholder, onChange }: { content: string; placeholder?: string; onChange: (html: string, text: string) => void }) => {
    return (
      <textarea
        aria-label="compose-body"
        placeholder={placeholder ?? ""}
        value={content}
        onChange={(e) => {
          const val = e.target.value;
          const html = val.startsWith("<p>") ? val : `<p>${val}</p>`;
          onChange(html, val);
        }}
      />
    );
  },
}));

vi.mock("../../../hooks/usePopoutWindow", () => ({
  useComposeInitListener: (onInit: (payload: typeof composeInitPayload) => void) => {
    useEffect(() => {
      onInit(composeInitPayload);
    }, [onInit]);
  },
  emitMailUpdated: vi.fn().mockResolvedValue(undefined),
  announceComposeReady: vi.fn(() => () => {}),
  closeSelf: closeSelfMock,
  usePopoutWindow: () => ({
    openCompose: vi.fn(),
    openReader: vi.fn(),
    close: vi.fn(),
    isPopout: false,
    popoutType: null,
    popoutEmailId: null,
  }),
}));

vi.mock("../../../hooks/useSettings", () => ({
  useSettings: () => ({ undoSendDelay: 1 }),
}));

const mockConfirm = vi.fn().mockResolvedValue(true);
vi.mock("../../ui/ConfirmDialog", () => ({
  useConfirm: () => mockConfirm,
  ConfirmProvider: ({ children }: any) => children,
}));

vi.mock("../../ui/Toast", () => ({
  useToast: () => ({ toast: toastMock }),
}));

vi.mock("../RichTextEditor", () => ({
  RichTextEditor: ({ content, onChange, placeholder }: { content: string; onChange: (html: string, text: string) => void; placeholder?: string }) => (
    <textarea
      aria-label="compose-body"
      placeholder={placeholder ?? ""}
      value={content}
      onChange={(e) => onChange(`<p>${e.target.value}</p>`, e.target.value)}
    />
  ),
}));

vi.mock("../ContactAutocomplete", () => ({
  ContactAutocomplete: ({ value, onChange, placeholder, autoFocus }: { value: string; onChange: (value: string) => void; placeholder?: string; autoFocus?: boolean }) => (
    <input
      aria-label="compose-to"
      placeholder={placeholder ?? ""}
      value={value}
      onChange={(e) => onChange(e.target.value)}
      autoFocus={autoFocus}
    />
  ),
}));

vi.mock("../../common/UndoSendToast", () => ({
  UndoSendToast: ({ onComplete, onUndo }: { onComplete: () => void; onUndo: () => void }) => (
    <>
      <button type="button" onClick={onComplete}>Complete send</button>
      <button type="button" onClick={onUndo}>Undo send</button>
    </>
  ),
}));



describe("ComposeWindow", () => {
  const accounts: AccountSummary[] = [
    { id: "acc-1", email: "sender@example.com", display_name: "Sender", auth_type: "password" },
  ];

  beforeEach(() => {
    vi.clearAllMocks();
    listAccountsMock.mockResolvedValue(accounts);
    scheduleSendMock.mockResolvedValue({ id: "row-1", status: "pending" });
    cancelScheduledSendMock.mockResolvedValue({ changed: true, cancelled: true, status: "cancelled" });
    listScheduledSendsMock.mockResolvedValue([]);
  });

  /** Fills the form and clicks Send; answers the clock window around the click. */
  async function composeAndSend(): Promise<{ before: number; after: number }> {
    await waitFor(() => {
      expect(screen.getByRole("button", { name: /^send$/i })).toBeInTheDocument();
    });
    fireEvent.change(screen.getByLabelText("compose-to"), { target: { value: "friend@example.com" } });
    fireEvent.change(screen.getByPlaceholderText("Subject"), { target: { value: "Hello" } });
    fireEvent.change(screen.getByLabelText("compose-body"), { target: { value: "Plain text" } });
    await waitFor(() => {
      expect(screen.getByLabelText("compose-to")).toHaveValue("friend@example.com");
      expect(screen.getByPlaceholderText("Subject")).toHaveValue("Hello");
      expect(screen.getByLabelText("compose-body")).toHaveValue("<p>Plain text</p>");
    });
    const before = Date.now();
    fireEvent.click(screen.getByRole("button", { name: /^send$/i }));
    await waitFor(() => {
      expect(screen.getByRole("button", { name: /complete send/i })).toBeInTheDocument();
    });
    return { before, after: Date.now() };
  }

  it("renders the compose window after initialization", async () => {
    render(<ComposeWindow />, { wrapper: TestProviders });

    await waitFor(() => {
      expect(screen.getByRole("button", { name: /send/i })).toBeInTheDocument();
      expect(screen.getByRole("button", { name: /discard/i })).toBeInTheDocument();
      expect(screen.getByPlaceholderText("recipient@example.com")).toBeInTheDocument();
      expect(screen.getByPlaceholderText("Subject")).toBeInTheDocument();
      expect(screen.getByLabelText("compose-body")).toBeInTheDocument();
    });
  });

  it("closes the current window when Discard is clicked", async () => {
    render(<ComposeWindow />, { wrapper: TestProviders });

    await waitFor(() => {
      expect(screen.getByRole("button", { name: /discard/i })).toBeInTheDocument();
    });

    fireEvent.click(screen.getByRole("button", { name: /discard/i }));

    await waitFor(() => {
      expect(closeSelfMock).toHaveBeenCalledTimes(1);
    });
  });

  it("hands the composed message to the backend scheduler for the undo window", async () => {
    render(<ComposeWindow />, { wrapper: TestProviders });

    const { before, after } = await composeAndSend();
    // The queued message is frozen during the undo window: Send cannot queue a second copy.
    expect(screen.getByRole("button", { name: /^send$/i })).toBeDisabled();

    // Queued as a ScheduleSend row due undoSendDelay (1 s here) after the click.
    expect(scheduleSendMock).toHaveBeenCalledTimes(1);
    const scheduled = scheduleSendMock.mock.calls[0][0];
    expect(scheduled).toEqual(
      expect.objectContaining({
        account_id: "acc-1",
        to: ["friend@example.com"],
        subject: "Hello",
        body_text: "Plain text",
        body_html: "<p>Plain text</p>",
      }),
    );
    const dueAt = Date.parse(scheduled.scheduled_at);
    expect(dueAt).toBeGreaterThanOrEqual(before + 1000);
    expect(dueAt).toBeLessThanOrEqual(after + 1000);

    // The undo window closing leaves delivery to the daemon: the popout only closes.
    fireEvent.click(screen.getByRole("button", { name: /complete send/i }));
    await waitFor(() => {
      expect(closeSelfMock).toHaveBeenCalledTimes(1);
    });
    expect(sendEmailMock).not.toHaveBeenCalled();
    expect(cancelScheduledSendMock).not.toHaveBeenCalled();
  });

  it("cancels the scheduled row when Undo is clicked and keeps the composition open", async () => {
    render(<ComposeWindow />, { wrapper: TestProviders });

    await composeAndSend();
    fireEvent.click(screen.getByRole("button", { name: /undo send/i }));

    await waitFor(() => {
      expect(cancelScheduledSendMock).toHaveBeenCalledWith("row-1");
    });
    await waitFor(() => {
      expect(screen.queryByRole("button", { name: /complete send/i })).not.toBeInTheDocument();
    });
    expect(sendEmailMock).not.toHaveBeenCalled();
    expect(closeSelfMock).not.toHaveBeenCalled();
    expect(screen.getByPlaceholderText("Subject")).toHaveValue("Hello");
  });

  describe("P2-a: attachment limits", () => {
    it("rejects the 11th attachment with a toast error", async () => {
      render(<ComposeWindow />, { wrapper: TestProviders });

      await waitFor(() => {
        expect(screen.getByRole("button", { name: /send/i })).toBeInTheDocument();
      });

      const fileInput = document.querySelector('input[type="file"]') as HTMLInputElement;
      expect(fileInput).toBeTruthy();

      const makeFile = (name: string) => new File(["x"], name, { type: "text/plain" });
      const elevenFiles = Array.from({ length: 11 }, (_, i) => makeFile(`file${i + 1}.txt`));

      await act(async () => {
        fireEvent.change(fileInput, { target: { files: elevenFiles } });
      });

      expect(toastMock).toHaveBeenCalledWith("error", expect.stringContaining("10"));
    });
  });

  describe("P2-g: recipient validation in ComposeWindow", () => {
    it("shows error for invalid email and does not send", async () => {
      composeInitPayload.to = "bad-email";
      render(<ComposeWindow />, { wrapper: TestProviders });

      await waitFor(() => {
        expect(screen.getByRole("button", { name: /send/i })).toBeInTheDocument();
        expect(screen.getByLabelText("compose-to")).toHaveValue("bad-email");
      });

      await act(async () => {
        fireEvent.click(screen.getByRole("button", { name: /send/i }));
      });

      await waitFor(() => {
        expect(screen.getByText(/Invalid email addresses/)).toBeInTheDocument();
      });

      expect(sendEmailMock).not.toHaveBeenCalled();
      expect(scheduleSendMock).not.toHaveBeenCalled();
      composeInitPayload.to = "friend@example.com";
    });
  });

  it("closes the window when Escape key is pressed", async () => {
    render(<ComposeWindow />, { wrapper: TestProviders });

    await waitFor(() => {
      expect(screen.getByRole("button", { name: /send/i })).toBeInTheDocument();
    });

    fireEvent.keyDown(document, { key: "Escape" });

    await waitFor(() => {
      expect(closeSelfMock).toHaveBeenCalledTimes(1);
    });
  });

  it("focuses the To input on mount for a new compose", async () => {
    render(<ComposeWindow />, { wrapper: TestProviders });

    await waitFor(() => {
      expect(screen.getByLabelText("compose-to")).toBeInTheDocument();
    });

    await waitFor(() => {
      expect(screen.getByLabelText("compose-to")).toHaveFocus();
    });
  });
});
