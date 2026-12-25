import { act, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { describe, expect, it, vi, beforeEach } from "vitest";
import { GatekeeperBanner } from "../GatekeeperBanner";
import { SmartInboxList, groupSmartInboxEmails } from "../SmartInboxList";
import { TestProviders, createMockEmail } from "../../../test/mocks";
import * as api from "../../../api";

vi.mock("../../../api", async () => {
  const actual = await vi.importActual("../../../api");
  return {
    ...(actual as object),
    listGatekeeperPending: vi.fn().mockResolvedValue([]),
    approveSender: vi.fn().mockResolvedValue(undefined),
    blockSender: vi.fn().mockResolvedValue({ moved: 1 }),
  };
});

describe("GatekeeperBanner", () => {
  beforeEach(() => {
    vi.clearAllMocks();
  });

  it("renders nothing when there are no pending senders", async () => {
    vi.mocked(api.listGatekeeperPending).mockResolvedValue([]);
    const { container } = render(<GatekeeperBanner accountId="acc-1" />, {
      wrapper: TestProviders,
    });
    await act(async () => {});
    expect(container.querySelector("[data-testid='gatekeeper-banner']")).toBeNull();
  });

  it("expands pending senders and approves or blocks them via Gatekeeper RPC", async () => {
    const onDecision = vi.fn();
    vi.mocked(api.listGatekeeperPending).mockResolvedValue([
      {
        account_id: "acc-1",
        sender_email: "cold@pitch.example",
        sender_name: "Cold Pitch",
        status: "pending",
        first_email_id: "e-1",
        first_seen_at: "2026-12-13T00:00:00Z",
        decided_at: null,
        email_count: 2,
        latest_subject: "Quick question",
        latest_date: "2026-12-13T00:00:30Z",
        latest_email_id: "e-2",
      },
      {
        account_id: "acc-1",
        sender_email: "new@friend.example",
        sender_name: "New Friend",
        status: "pending",
        first_email_id: "e-3",
        first_seen_at: "2026-12-13T00:01:00Z",
        decided_at: null,
        email_count: 1,
        latest_subject: "Hello!",
        latest_date: "2026-12-13T00:01:00Z",
        latest_email_id: "e-3",
      },
    ]);

    render(<GatekeeperBanner accountId="acc-1" onDecision={onDecision} />, {
      wrapper: TestProviders,
    });

    const headerBtn = await screen.findByRole("button", { name: /Gatekeeper/i });
    fireEvent.click(headerBtn);

    expect(await screen.findByText("Cold Pitch")).toBeInTheDocument();
    expect(screen.getByText("New Friend")).toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "Block cold@pitch.example" }));
    await waitFor(() =>
      expect(api.blockSender).toHaveBeenCalledWith("acc-1", "cold@pitch.example", true),
    );
    expect(onDecision).toHaveBeenCalledWith("blocked", expect.objectContaining({ sender_email: "cold@pitch.example" }));

    fireEvent.click(screen.getByRole("button", { name: "Approve new@friend.example" }));
    await waitFor(() =>
      expect(api.approveSender).toHaveBeenCalledWith("acc-1", "new@friend.example"),
    );
    expect(onDecision).toHaveBeenCalledWith("approved", expect.objectContaining({ sender_email: "new@friend.example" }));
  });
});

describe("SmartInboxList", () => {
  it("groups pinned, priority, notifications, newsletters, and promotions cleanly", () => {
    const emails = [
      createMockEmail({ id: "p1", subject: "Pinned doc", is_pinned: true, smart_category: "newsletter" }),
      createMockEmail({ id: "u1", subject: "Direct email", smart_category: "personal" }),
      createMockEmail({ id: "n1", subject: "CI failed", smart_category: "notification" }),
      createMockEmail({ id: "nl1", subject: "Weekly digest", smart_category: "newsletter" }),
      createMockEmail({ id: "pr1", subject: "50% off", smart_category: "promotion" }),
    ];

    const groups = groupSmartInboxEmails(emails);
    expect(groups.pinned.map((e) => e.id)).toEqual(["p1"]);
    expect(groups.personal.map((e) => e.id)).toEqual(["u1"]);
    expect(groups.notification.map((e) => e.id)).toEqual(["n1"]);
    expect(groups.newsletter.map((e) => e.id)).toEqual(["nl1"]);
    expect(groups.promotion.map((e) => e.id)).toEqual(["pr1"]);
  });

  it("moves focus to the section header when the focused mail moves into a collapsed section", () => {
    const emails = [createMockEmail({ id: "nl1", subject: "Digest #1", smart_category: "newsletter" })];
    const list = (pinnedIds: Set<string>) => (
      <SmartInboxList
        emails={emails}
        pinnedIds={pinnedIds}
        renderRow={(email) => <div role="row" tabIndex={0} data-email-row-id={email.id}>{email.subject}</div>}
      />
    );
    const { rerender } = render(list(new Set(["nl1"])), { wrapper: TestProviders });
    screen.getByRole("row").focus();

    rerender(list(new Set()));

    expect(screen.queryByRole("row")).toBeNull();
    expect(screen.getByRole("button", { name: /^Newsletters/i })).toHaveFocus();
  });

  it("renders collapsible sections and triggers one-click section Done/Archive", () => {
    const onArchiveSection = vi.fn();
    const emails = [
      createMockEmail({ id: "p1", subject: "Pinned note", is_pinned: true }),
      createMockEmail({ id: "u1", subject: "From Alice", smart_category: "personal" }),
      createMockEmail({ id: "nl1", subject: "Digest #1", smart_category: "newsletter" }),
    ];

    render(
      <SmartInboxList
        emails={emails}
        onArchiveSection={onArchiveSection}
        renderRow={(email) => <div data-testid={`row-${email.id}`}>{email.subject}</div>}
      />,
      { wrapper: TestProviders },
    );

    // Pinned and Priority expanded by default; Newsletters collapsed by default.
    expect(screen.getByTestId("row-p1")).toBeInTheDocument();
    expect(screen.getByTestId("row-u1")).toBeInTheDocument();
    expect(screen.queryByTestId("row-nl1")).toBeNull();

    // Expand Newsletters
    fireEvent.click(screen.getByRole("button", { name: /^Newsletters/i }));
    expect(screen.getByTestId("row-nl1")).toBeInTheDocument();

    // Archive all Newsletters in one click
    fireEvent.click(screen.getByRole("button", { name: "Archive all Newsletters" }));
    expect(onArchiveSection).toHaveBeenCalledWith("newsletter", ["nl1"]);
  });
});
