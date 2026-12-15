import { act, render, screen, fireEvent, waitFor, within } from "@testing-library/react";
import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";

const mockToast = vi.fn();
const mockToastAction = vi.fn();
vi.mock("../../ui/Toast", () => ({
  useToast: () => ({ toast: mockToast, toastAction: mockToastAction }),
  ToastProvider: ({ children }: { children: React.ReactNode }) => children,
}));

vi.mock("../../../api", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../../api")>();
  return {
    ...actual,
    md5Hash: vi.fn().mockResolvedValue(null),
  };
});

import { AddressPopover } from "../AddressPopover";
import { ConfirmProvider } from "../../ui/ConfirmDialog";
import * as api from "../../../api";
import { UNDO_WINDOW_MS } from "../../../hooks/useDeferredCommits";

const mockWriteText = vi.fn().mockResolvedValue(undefined);
Object.defineProperty(globalThis.navigator, "clipboard", {
  value: { writeText: mockWriteText },
  configurable: true,
  writable: true,
});

function renderPopover(props: Partial<React.ComponentProps<typeof AddressPopover>> = {}) {
  return render(
    <ConfirmProvider>
      <AddressPopover address="foo@example.com" name="Foo Bar" {...props}>
        <button type="button" data-testid="trigger">open</button>
      </AddressPopover>
    </ConfirmProvider>,
  );
}

describe("AddressPopover", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    mockWriteText.mockClear();
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  it("renders the trigger child and opens popover content on click", async () => {
    renderPopover({ onCompose: vi.fn() });
    fireEvent.click(screen.getByTestId("trigger"));
    await waitFor(() => {
      expect(screen.getByRole("button", { name: /compose an email/i })).toBeInTheDocument();
    });
    expect(screen.getAllByText("foo@example.com").length).toBeGreaterThan(0);
    expect(screen.getByText("Foo Bar")).toBeInTheDocument();
  });

  it("writes the email address to clipboard when Copy email address button is clicked", async () => {
    renderPopover({ address: "bar@example.com" });
    fireEvent.click(screen.getByTestId("trigger"));
    const copyBtn = await screen.findByRole("button", { name: /copy email address/i });
    fireEvent.click(copyBtn);
    await waitFor(() => {
      expect(mockWriteText).toHaveBeenCalledWith("bar@example.com");
    });
  });

  it("invokes onCompose with the email address when 'Compose an Email' is clicked", async () => {
    const onCompose = vi.fn();
    renderPopover({ address: "baz@example.com", onCompose });
    fireEvent.click(screen.getByTestId("trigger"));
    const composeBtn = await screen.findByRole("button", { name: /compose an email/i });
    fireEvent.click(composeBtn);
    expect(onCompose).toHaveBeenCalledWith("baz@example.com");
  });

  it("populates the global mail search input with 'from:<address>' when Search Emails from is clicked", async () => {
    const input = document.createElement("input");
    input.setAttribute("data-mail-search-input", "true");
    document.body.appendChild(input);

    let observedValue = "";
    input.addEventListener("input", (e) => {
      observedValue = (e.target as HTMLInputElement).value;
    });

    renderPopover({ address: "qux@example.com" });
    fireEvent.click(screen.getByTestId("trigger"));
    const searchBtn = await screen.findByRole("button", { name: /search emails from/i });
    fireEvent.click(searchBtn);

    expect(input.value).toBe("from:qux@example.com ");
    // Regression guard: the input event must fire with the NEW value so React's
    // onChange / setState pathway can sync. If the native value setter is not
    // used, _valueTracker is pre-synced and onChange is skipped, leaving
    // observedValue empty.
    expect(observedValue).toBe("from:qux@example.com ");
    document.body.removeChild(input);
  });

  it("falls back to an info toast when no mail search input exists", async () => {
    renderPopover({ address: "noinput@example.com" });
    fireEvent.click(screen.getByTestId("trigger"));
    const searchBtn = await screen.findByRole("button", { name: /search emails from/i });
    fireEvent.click(searchBtn);
    expect(mockToast).toHaveBeenCalledWith(
      "info",
      expect.stringMatching(/search unavailable/i),
      expect.any(String),
    );
  });

  it("offers neither Compose nor Block Sender when the surface cannot perform them", async () => {
    renderPopover({ address: "zap@example.com" });
    fireEvent.click(screen.getByTestId("trigger"));
    await screen.findByRole("button", { name: /search emails from/i });
    expect(screen.queryByRole("button", { name: /compose an email/i })).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: /block sender/i })).not.toBeInTheDocument();
  });

  /** Opens the popover, asks to block and confirms; answers the Undo toast's action. */
  async function confirmBlock(): Promise<{ onClick: () => void }> {
    vi.spyOn(api, "searchContacts").mockResolvedValue([]);
    renderPopover({ address: "zap@example.com", accountId: "acc-1" });
    fireEvent.click(screen.getByTestId("trigger"));
    fireEvent.click(await screen.findByRole("button", { name: /block sender/i }));
    const dialog = await screen.findByRole("alertdialog");
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
    await act(async () => {
      fireEvent.click(within(dialog).getByRole("button", { name: /block sender/i }));
    });
    expect(mockToastAction).toHaveBeenCalledWith(
      "success",
      "Blocked zap@example.com",
      expect.objectContaining({ label: "Undo" }),
      UNDO_WINDOW_MS,
    );
    return mockToastAction.mock.calls[0][2];
  }

  it("asks for confirmation, then blocks the sender once the Undo window closes", async () => {
    const blockSender = vi.spyOn(api, "blockSender").mockResolvedValue({ moved: 1 });
    await confirmBlock();
    expect(blockSender).not.toHaveBeenCalled();
    await act(async () => {
      vi.advanceTimersByTime(UNDO_WINDOW_MS);
    });
    expect(blockSender).toHaveBeenCalledWith("acc-1", "zap@example.com", true);
  });

  it("never blocks the sender when Undo is pressed inside the window", async () => {
    const blockSender = vi.spyOn(api, "blockSender").mockResolvedValue({ moved: 1 });
    const undo = await confirmBlock();
    act(() => undo.onClick());
    await act(async () => {
      vi.advanceTimersByTime(UNDO_WINDOW_MS);
    });
    expect(blockSender).not.toHaveBeenCalled();
  });

  it("does not render controls that have no working feature behind them", async () => {
    renderPopover({ accountId: "acc-1", onCompose: vi.fn() });
    fireEvent.click(screen.getByTestId("trigger"));
    await screen.findByRole("button", { name: /compose an email/i });
    expect(screen.getByText("Mark as Priority")).toBeInTheDocument();
    expect(screen.getByText("Block Sender")).toBeInTheDocument();
    expect(screen.queryByText("Group Emails")).not.toBeInTheDocument();
    expect(screen.queryByText("Show in Primary List")).not.toBeInTheDocument();
    expect(screen.queryByText("Notifications")).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: /change category/i })).not.toBeInTheDocument();
  });
});
