import { render, screen, fireEvent, act, waitFor } from "@testing-library/react";
import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { EmailList } from "../EmailList";
import { TestProviders, createMockEmail } from "../../../test/mocks";
import * as api from "../../../api";

// Mock the API module to prevent actual network calls during search tests
vi.mock("../../../api", async () => {
  const actual = await vi.importActual("../../../api");
  return {
    ...(actual as object),
  searchEmails: vi.fn().mockResolvedValue({ emails: [], total_count: 0, query: "" }),
  naturalLanguageSearch: vi.fn().mockResolvedValue({ emails: [], total_count: 0, query: "" }),
    deleteEmail: vi.fn().mockResolvedValue(undefined),
    moveEmail: vi.fn().mockResolvedValue(undefined),
    listMailRules: vi.fn().mockResolvedValue([]),
    createMailRule: vi.fn().mockResolvedValue({}),
    blockSender: vi.fn().mockResolvedValue({ moved: 2 }),
    listGatekeeperPending: vi.fn().mockResolvedValue([]),
    searchEmailsRemote: vi.fn().mockResolvedValue({ emails: [], total_count: 0, query: "", remote_matched: 0, hydrated_count: 0 }),
    unsnoozeEmail: vi.fn().mockResolvedValue(undefined),
    clearReminder: vi.fn().mockResolvedValue(undefined),
    markRead: vi.fn().mockResolvedValue(undefined),
    markUnread: vi.fn().mockResolvedValue(undefined),
    batchMarkRead: vi.fn().mockResolvedValue(undefined),
    batchMarkUnread: vi.fn().mockResolvedValue(undefined),
    batchDelete: vi.fn().mockResolvedValue(undefined),
    batchToggleStar: vi.fn().mockResolvedValue(undefined),
    batchMove: vi.fn().mockResolvedValue(undefined),
    md5Hash: vi.fn().mockResolvedValue("mocked-hash"),
  };
});

// @tanstack/react-virtual reads offsetHeight to size the virtual window.
// JSDOM returns 0 for all layout properties, so we stub it to 600px.
const originalDescriptor = Object.getOwnPropertyDescriptor(HTMLElement.prototype, "offsetHeight");

describe("EmailList", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    localStorage.clear();
    vi.mocked(api.searchEmails).mockResolvedValue({ emails: [], total_count: 0, query: "" });
    vi.mocked(api.naturalLanguageSearch).mockResolvedValue({ emails: [], total_count: 0, query: "" });
    Object.defineProperty(HTMLElement.prototype, "offsetHeight", {
      configurable: true,
      get() { return 600; },
    });
  });

  afterEach(() => {
    if (originalDescriptor) {
      Object.defineProperty(HTMLElement.prototype, "offsetHeight", originalDescriptor);
    }
  });

  it("renders email rows with subject, sender, and snippet", async () => {
    const emails = [
      createMockEmail({ id: "e1", subject: "Subject 1", from_name: "Alice", snippet: "Snippet 1" }),
      createMockEmail({ id: "e2", subject: "Subject 2", from_name: "Bob", snippet: "Snippet 2" }),
    ];

    render(
      <EmailList
        emails={emails}
        selectedEmailId={null}
        onSelectEmail={vi.fn()}
        onToggleStar={vi.fn()}
        loading={false}
      />,
      { wrapper: TestProviders },
    );

    await act(async () => {});

    await waitFor(() => {
      expect(screen.getByText("Subject 1")).toBeInTheDocument();
      expect(screen.getByText("Alice")).toBeInTheDocument();
      expect(screen.getByText("Snippet 1")).toBeInTheDocument();
    });
  });

  it("marks rows with their account only in a view that mixes accounts", async () => {
    const emails = [
      createMockEmail({ id: "e1", account_id: "a1", subject: "Work mail", from_name: "Alice" }),
      createMockEmail({ id: "e2", account_id: "a2", subject: "Home mail", from_name: "Bob" }),
    ];
    const accounts = [
      { id: "a1", email: "me@work.example", display_name: "" },
      { id: "a2", email: "me@home.example", display_name: "" },
    ];
    const { rerender } = render(
      <EmailList emails={emails} selectedEmailId={null} onSelectEmail={vi.fn()} onToggleStar={vi.fn()} loading={false} mixedAccounts={accounts} />,
      { wrapper: TestProviders },
    );
    await waitFor(() => expect(document.querySelectorAll("[data-account-label]")).toHaveLength(2));
    expect(screen.getAllByText("me").length).toBe(2);
    rerender(<EmailList emails={emails} selectedEmailId={null} onSelectEmail={vi.fn()} onToggleStar={vi.fn()} loading={false} />);
    await waitFor(() => expect(document.querySelectorAll("[data-account-label]")).toHaveLength(0));
  });

  it("blocks a sender via Gatekeeper BlockSender RPC and removes their listed mail", async () => {
    const onEmailsRemoved = vi.fn();
    const emails = [
      createMockEmail({ id: "e1", account_id: "a1", folder_id: "inbox", subject: "Buy now", from_address: "Spam@Ads.example" }),
      createMockEmail({ id: "e2", account_id: "a1", folder_id: "inbox", subject: "Again", from_address: "spam@ads.example" }),
      createMockEmail({ id: "e3", account_id: "a1", folder_id: "inbox", subject: "Friend", from_address: "friend@example.com" }),
    ];
    render(
      <EmailList
        emails={emails}
        selectedEmailId={null}
        onSelectEmail={vi.fn()}
        onToggleStar={vi.fn()}
        loading={false}
        spamFolders={[{ id: "spam1", account_id: "a1", name: "Junk" }]}
        onEmailsRemoved={onEmailsRemoved}
      />,
      { wrapper: TestProviders },
    );
    const row = await screen.findByText("Buy now");
    fireEvent.contextMenu(row.closest("[role=\"row\"]") as Element);
    fireEvent.click(await screen.findByRole("menuitem", { name: "Block Spam@Ads.example" }));
    fireEvent.click(await screen.findByRole("button", { name: "Block" }));
    await waitFor(() => expect(onEmailsRemoved).toHaveBeenCalledWith(["e1", "e2"]));
    expect(api.blockSender).toHaveBeenCalledWith("a1", "spam@ads.example", true);
    expect(api.createMailRule).not.toHaveBeenCalled();
  });

  it("highlights selected email", async () => {
    const emails = [
      createMockEmail({ id: "e1", subject: "Selected", from_name: "Alice", snippet: "S" }),
      createMockEmail({ id: "e2", subject: "Other", from_name: "Bob", snippet: "O" }),
    ];

    render(
      <EmailList
        emails={emails}
        selectedEmailId={"e1"}
        onSelectEmail={vi.fn()}
        onToggleStar={vi.fn()}
        loading={false}
      />,
      { wrapper: TestProviders },
    );

    const row = screen.getByText("Selected").closest("[role=\"row\"]");
    expect(row).not.toBeNull();
    await waitFor(() => {
      expect(row).toHaveClass("bg-primary/10");
    });
  });

  it("calls onSelectEmail when row is clicked", async () => {
    const onSelectEmail = vi.fn();
    const emails = [createMockEmail({ id: "e1", subject: "Clickable", from_name: "Alice" })];

    render(
      <EmailList
        emails={emails}
        selectedEmailId={null}
        onSelectEmail={onSelectEmail}
        onToggleStar={vi.fn()}
        loading={false}
      />,
      { wrapper: TestProviders },
    );

    const row = screen.getByText("Clickable").closest("[role=\"row\"]");
    expect(row).not.toBeNull();
    fireEvent.click(row as Element);
    await waitFor(() => expect(onSelectEmail).toHaveBeenCalledWith("e1"));
  });

  it("shows pinned state immediately after pin click without selecting the row", async () => {
    const onSelectEmail = vi.fn();
    const onPin = vi.fn().mockResolvedValue(undefined);
    const emails = [createMockEmail({ id: "e1", subject: "Pin me", from_name: "Alice" })];

    render(
      <EmailList
        emails={emails}
        selectedEmailId={null}
        onSelectEmail={onSelectEmail}
        onToggleStar={vi.fn()}
        onPin={onPin}
        loading={false}
      />,
      { wrapper: TestProviders },
    );

    await act(async () => {});

    const pinButton = screen.getByTitle("Pin");
    fireEvent.click(pinButton);

    await waitFor(() => {
      expect(onPin).toHaveBeenCalledWith("e1", true);
      expect(onSelectEmail).not.toHaveBeenCalled();
      expect(screen.getByTitle("Unpin")).toHaveClass("bg-primary/10", "text-primary");
    });
  });

  it.each([
    ["scrolls to it after the keyboard", false],
    ["leaves the list where it is after a click", true],
  ])("keeps focus on a mail that Pin moves to another Smart inbox section and %s", async (_name, pointer) => {
    render(
      <EmailList
        emails={[createMockEmail({ id: "e1", subject: "Pin me" }), createMockEmail({ id: "e2", subject: "Other" })]}
        selectedEmailId={null}
        onSelectEmail={vi.fn()}
        onToggleStar={vi.fn()}
        onPin={vi.fn().mockResolvedValue(undefined)}
        loading={false}
        isInboxView
      />,
      { wrapper: TestProviders },
    );
    fireEvent.click(await screen.findByRole("button", { name: "Smart" }));
    const rowOf = (subject: string) => screen.getByText(subject).closest<HTMLElement>('[role="row"]')!;
    const oldRow = rowOf("Pin me");
    oldRow.focus();
    const use = (element: HTMLElement) => (pointer ? fireEvent.pointerDown(element) : fireEvent.keyDown(element, { key: "Enter" }));
    if (pointer) use(oldRow);
    fireEvent.contextMenu(oldRow, pointer ? { clientX: 40, clientY: 40 } : { clientX: 0, clientY: 0 });
    const pin = await screen.findByRole("menuitem", { name: "Pin" });
    use(pin);
    const staysPut = new Map<HTMLElement, boolean>();
    const focus = HTMLElement.prototype.focus;
    const spy = vi.spyOn(HTMLElement.prototype, "focus").mockImplementation(function (this: HTMLElement, options?: FocusOptions) {
      staysPut.set(this, options?.preventScroll ?? false);
      focus.call(this, options);
    });
    try {
      fireEvent.click(pin);
      await waitFor(() => expect(rowOf("Pin me").closest("[data-smart-section]")).toHaveAttribute("data-smart-section", "pinned"));
    } finally {
      spy.mockRestore();
    }
    expect(oldRow).not.toBeInTheDocument();
    expect(rowOf("Pin me")).toHaveFocus();
    expect(staysPut.get(rowOf("Pin me"))).toBe(pointer);
    fireEvent.click(screen.getByRole("button", { name: "Classic" }));
  });

  it("shows unpinned state immediately after clicking an active pin", async () => {
    const onPin = vi.fn().mockResolvedValue(undefined);
    const emails = [createMockEmail({ id: "e1", subject: "Unpin me", from_name: "Alice" })];

    render(
      <EmailList
        emails={emails}
        selectedEmailId={null}
        onSelectEmail={vi.fn()}
        onToggleStar={vi.fn()}
        onPin={onPin}
        loading={false}
      />,
      { wrapper: TestProviders },
    );

    await act(async () => {});

    fireEvent.click(screen.getByTitle("Pin"));

    await waitFor(() => {
      expect(screen.getByTitle("Unpin")).toBeInTheDocument();
    });

    fireEvent.click(screen.getByTitle("Unpin"));

    await waitFor(() => {
      expect(onPin).toHaveBeenNthCalledWith(1, "e1", true);
      expect(onPin).toHaveBeenNthCalledWith(2, "e1", false);
      expect(screen.getByTitle("Pin")).toHaveClass("text-muted-foreground");
    });
  });

  it("shows search input", async () => {
    render(
      <EmailList
        emails={[]}
        selectedEmailId={null}
        onSelectEmail={vi.fn()}
        onToggleStar={vi.fn()}
        loading={false}
      />,
      { wrapper: TestProviders },
    );

    await waitFor(() => {
      expect(screen.getByPlaceholderText("Search emails...")).toBeInTheDocument();
    });
  });

  it("does not expose a Mail-specific Agent action", async () => {
    render(
      <EmailList
        emails={[]}
        selectedEmailId={null}
        onSelectEmail={vi.fn()}
        onToggleStar={vi.fn()}
        onCompose={vi.fn()}
        onSync={vi.fn()}
        loading={false}
      />,
      { wrapper: TestProviders },
    );

    await waitFor(() => {
      expect(screen.queryByRole("button", { name: /agent/i })).not.toBeInTheDocument();
      expect(screen.queryByTitle(/agent/i)).not.toBeInTheDocument();
    });
  });

  it("presents mailbox context and Compose as the primary action", async () => {
    render(
      <EmailList
        emails={[]}
        selectedEmailId={null}
        onSelectEmail={vi.fn()}
        onToggleStar={vi.fn()}
        onCompose={vi.fn()}
        onSync={vi.fn()}
        mailboxTitle="Inbox"
        loading={false}
      />,
      { wrapper: TestProviders },
    );

    expect(screen.getByRole("heading", { name: "Inbox" })).toBeInTheDocument();
    expect(screen.getByRole("button", { name: /compose/i })).toHaveTextContent(/compose/i);
    expect(screen.getByRole("button", { name: /ask about mail/i })).toBeInTheDocument();
  });

  it("shows search filter button", async () => {
    render(
      <EmailList
        emails={[]}
        selectedEmailId={null}
        onSelectEmail={vi.fn()}
        onToggleStar={vi.fn()}
        loading={false}
      />,
      { wrapper: TestProviders },
    );

    await waitFor(() => {
      expect(screen.getByTitle("Search filters")).toBeInTheDocument();
    });
  });

  it("shows natural language search button", async () => {
    render(
      <EmailList
        emails={[]}
        selectedEmailId={null}
        onSelectEmail={vi.fn()}
        onToggleStar={vi.fn()}
        loading={false}
      />,
      { wrapper: TestProviders },
    );

    await waitFor(() => {
      expect(screen.getByTitle("Natural language search")).toBeInTheDocument();
    });
  });

  it("has search input that accepts user input", async () => {
    render(
      <EmailList
        emails={[]}
        selectedEmailId={null}
        onSelectEmail={vi.fn()}
        onToggleStar={vi.fn()}
        loading={false}
      />,
      { wrapper: TestProviders },
    );

    const searchInput = screen.getByPlaceholderText("Search emails...");

    await waitFor(() => {
      expect(searchInput).toBeInTheDocument();
    });

    fireEvent.change(searchInput, { target: { value: "test query" } });

    expect(searchInput).toHaveValue("test query");
  });

  it("shows a visible scope selector near the search input", async () => {
    render(
      <EmailList
        emails={[]}
        selectedEmailId={null}
        onSelectEmail={vi.fn()}
        onToggleStar={vi.fn()}
        loading={false}
        accountId="acc-1"
        folderId="folder-1"
      />,
      { wrapper: TestProviders },
    );

    expect(screen.getByText("Scope")).toBeInTheDocument();
    expect(screen.getByRole("combobox")).toBeInTheDocument();
    // The current scope is named after the open mailbox, not a vague "Current view".
    expect(screen.getByRole("combobox")).toHaveTextContent("Inbox");
  });

  it("shows a search results header with total count and scope during active search", async () => {
    const resultEmail = createMockEmail({
      id: "search-1",
      subject: "Alpha update",
      from_name: "Alice Alpha",
      snippet: "Alpha snippet",
    });
    vi.mocked(api.searchEmails).mockResolvedValue({
      emails: [resultEmail],
      total_count: 12,
      query: "alpha",
    });

    render(
      <EmailList
        emails={[]}
        selectedEmailId={null}
        onSelectEmail={vi.fn()}
        onToggleStar={vi.fn()}
        loading={false}
        accountId="acc-1"
        folderId="folder-1"
      />,
      { wrapper: TestProviders },
    );

    fireEvent.change(screen.getByPlaceholderText("Search emails..."), {
      target: { value: "alpha" },
    });

    await waitFor(() => {
      expect(vi.mocked(api.searchEmails)).toHaveBeenCalled();
    }, { timeout: 3000 });

    await waitFor(() => {
      expect(screen.getByText("Search results")).toBeInTheDocument();
      expect(screen.getAllByText(/12 results in Inbox/i).length).toBeGreaterThan(0);
      expect(screen.getByText('"alpha"')).toBeInTheDocument();
    }, { timeout: 3000 });
  });

  it("highlights literal free-text matches in sender, subject, and snippet", async () => {
    const resultEmail = createMockEmail({
      id: "search-2",
      subject: "Alpha roadmap",
      from_name: "Alice Alpha",
      snippet: "Preview alpha launch",
    });
    vi.mocked(api.searchEmails).mockResolvedValue({
      emails: [resultEmail],
      total_count: 1,
      query: "alpha",
    });

    const { container } = render(
      <EmailList
        emails={[]}
        selectedEmailId={null}
        onSelectEmail={vi.fn()}
        onToggleStar={vi.fn()}
        loading={false}
      />,
      { wrapper: TestProviders },
    );

    fireEvent.change(screen.getByPlaceholderText("Search emails..."), {
      target: { value: "alpha" },
    });

    await waitFor(() => {
      expect(container.querySelectorAll(".bg-primary\\/15").length).toBeGreaterThanOrEqual(3);
    });
  });

  it("does not apply literal highlighting for natural language search input", async () => {
    const resultEmail = createMockEmail({
      id: "search-3",
      subject: "Alpha roadmap",
      from_name: "Alice Alpha",
      snippet: "Preview alpha launch",
    });
    vi.mocked(api.naturalLanguageSearch).mockResolvedValue({
      emails: [resultEmail],
      total_count: 1,
      query: "show me alpha emails",
    });

    const { container } = render(
      <EmailList
        emails={[]}
        selectedEmailId={null}
        onSelectEmail={vi.fn()}
        onToggleStar={vi.fn()}
        loading={false}
        accountId="acc-1"
        folderId="folder-1"
      />,
      { wrapper: TestProviders },
    );

    fireEvent.change(screen.getByPlaceholderText("Search emails..."), {
      target: { value: "? show me alpha emails" },
    });

    // Wait for the API to be called and results to render
    await waitFor(() => {
      expect(vi.mocked(api.naturalLanguageSearch)).toHaveBeenCalled();
    }, { timeout: 2000 });

    await waitFor(() => {
      expect(screen.getByText("Search results")).toBeInTheDocument();
    }, { timeout: 2000 });

    expect(screen.getByText(/natural language search/i)).toBeInTheDocument();
    expect(container.querySelectorAll(".bg-primary\\/15")).toHaveLength(0);
  });

  it("displays different empty state when search query is entered", async () => {
    render(
      <EmailList
        emails={[]}
        selectedEmailId={null}
        onSelectEmail={vi.fn()}
        onToggleStar={vi.fn()}
        loading={false}
      />,
      { wrapper: TestProviders },
    );

    const searchInput = screen.getByPlaceholderText("Search emails...");

    await waitFor(() => {
      expect(searchInput).toBeInTheDocument();
    });

    fireEvent.change(searchInput, { target: { value: "nonexistent" } });

    await waitFor(() => {
      expect(screen.getByDisplayValue("nonexistent")).toBeInTheDocument();
    });
  });

  it("shows an idle search panel with recent searches and tips when the search input is focused", async () => {
    localStorage.setItem("ferryx.mail.searchHistory", JSON.stringify([
      { query: "project phoenix", filters: {} },
    ]));

    render(
      <EmailList
        emails={[]}
        selectedEmailId={null}
        onSelectEmail={vi.fn()}
        onToggleStar={vi.fn()}
        loading={false}
      />,
      { wrapper: TestProviders },
    );

    const searchInput = screen.getByPlaceholderText("Search emails...");
    fireEvent.focus(searchInput);

    await waitFor(() => {
      expect(screen.getByText("Search your mail")).toBeInTheDocument();
      expect(screen.getByText("Recent searches")).toBeInTheDocument();
      expect(screen.getByText("project phoenix")).toBeInTheDocument();
      expect(screen.getByText("Tips")).toBeInTheDocument();
      expect(screen.getByText("Exact phrase")).toBeInTheDocument();
    });
  });

  it("loads malformed recent search storage safely and falls back to tips-only idle state", async () => {
    localStorage.setItem("ferryx.mail.searchHistory", "{not-valid-json");

    render(
      <EmailList
        emails={[]}
        selectedEmailId={null}
        onSelectEmail={vi.fn()}
        onToggleStar={vi.fn()}
        loading={false}
      />,
      { wrapper: TestProviders },
    );

    fireEvent.focus(screen.getByPlaceholderText("Search emails..."));

    await waitFor(() => {
      expect(screen.getByText("Search your mail")).toBeInTheDocument();
      expect(screen.queryByText("Recent searches")).not.toBeInTheDocument();
      expect(screen.getByText("Tips")).toBeInTheDocument();
    });
  });

  it("restores a recent search chip into the current query", async () => {
    localStorage.setItem("ferryx.mail.searchHistory", JSON.stringify([
      { query: "invoice", filters: {} },
    ]));

    render(
      <EmailList
        emails={[]}
        selectedEmailId={null}
        onSelectEmail={vi.fn()}
        onToggleStar={vi.fn()}
        loading={false}
      />,
      { wrapper: TestProviders },
    );

    const searchInput = screen.getByPlaceholderText("Search emails...");
    fireEvent.focus(searchInput);

    await waitFor(() => {
      expect(screen.getByRole("button", { name: "invoice" })).toBeInTheDocument();
    });

    fireEvent.click(screen.getByRole("button", { name: "invoice" }));

    await waitFor(() => {
      expect(searchInput).toHaveValue("invoice");
    });
  });

  it("applies a clickable tip to the current query using supported UI behavior", async () => {
    render(
      <EmailList
        emails={[]}
        selectedEmailId={null}
        onSelectEmail={vi.fn()}
        onToggleStar={vi.fn()}
        loading={false}
      />,
      { wrapper: TestProviders },
    );

    const searchInput = screen.getByPlaceholderText("Search emails...");
    fireEvent.focus(searchInput);

    await waitFor(() => {
      expect(screen.getByRole("button", { name: /Exact phrase/i })).toBeInTheDocument();
    });

    fireEvent.click(screen.getByRole("button", { name: /Exact phrase/i }));

    await waitFor(() => {
      expect(searchInput).toHaveValue('"quarterly review"');
    });
  });

  it("persists a successful search into recent history", async () => {
    vi.mocked(api.searchEmails).mockResolvedValue({
      emails: [createMockEmail({ id: "persist-1", subject: "Invoice update" })],
      total_count: 1,
      query: "invoice",
    });

    render(
      <EmailList
        emails={[]}
        selectedEmailId={null}
        onSelectEmail={vi.fn()}
        onToggleStar={vi.fn()}
        loading={false}
      />,
      { wrapper: TestProviders },
    );

    fireEvent.change(screen.getByPlaceholderText("Search emails..."), {
      target: { value: "invoice" },
    });

    await waitFor(() => {
      expect(vi.mocked(api.searchEmails)).toHaveBeenCalled();
    });

    await waitFor(() => {
      const stored = localStorage.getItem("ferryx.mail.searchHistory");
      expect(stored).not.toBeNull();
      expect(JSON.parse(stored ?? "[]")).toEqual([
        {
          query: "invoice",
          filters: {},
        },
      ]);
    });
  });

  it("shows empty state when no emails", async () => {
    render(
      <EmailList
        emails={[]}
        selectedEmailId={null}
        onSelectEmail={vi.fn()}
        onToggleStar={vi.fn()}
        loading={false}
        isInboxView
      />,
      { wrapper: TestProviders },
    );

    await waitFor(() => {
      expect(screen.getByText("All caught up")).toBeInTheDocument();
    });
  });

  it("names an empty non-Inbox folder instead of calling it all caught up", async () => {
    render(
      <EmailList emails={[]} selectedEmailId={null} onSelectEmail={vi.fn()} onToggleStar={vi.fn()} loading={false} mailboxTitle="Sent" />,
      { wrapper: TestProviders },
    );

    await waitFor(() => expect(screen.getByText("No mail in Sent")).toBeInTheDocument());
    expect(screen.queryByText("All caught up")).not.toBeInTheDocument();
  });

  it("shows a retryable sync error instead of all caught up", () => {
    const onSync = vi.fn();
    render(
      <EmailList
        emails={[]}
        selectedEmailId={null}
        onSelectEmail={vi.fn()}
        onToggleStar={vi.fn()}
        loading={false}
        syncError="Failed to sync Gmail inbox"
        onSync={onSync}
      />,
      { wrapper: TestProviders },
    );

    expect(screen.getByRole("alert")).toHaveTextContent("Failed to sync Gmail inbox");
    expect(screen.queryByText("All caught up")).not.toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "Try again" }));
    expect(onSync).toHaveBeenCalledTimes(1);
  });

  it("tells the app when its sync error card is on screen, so the error is reported once", () => {
    const shown = vi.fn();
    const props = { selectedEmailId: null, onSelectEmail: vi.fn(), onToggleStar: vi.fn(), loading: false, syncError: "IMAP down", onSyncErrorShownChange: shown };
    const { rerender, unmount } = render(<EmailList emails={[]} {...props} />, { wrapper: TestProviders });
    expect(shown).toHaveBeenLastCalledWith(true);
    rerender(<EmailList emails={[createMockEmail({ id: "e1" })]} {...props} />);
    expect(shown).toHaveBeenLastCalledWith(false);
    expect(screen.queryByRole("alert")).toBeNull();
    rerender(<EmailList emails={[]} {...props} />);
    expect(shown).toHaveBeenLastCalledWith(true);
    unmount();
    expect(shown).toHaveBeenLastCalledWith(false);
  });

  it("shows loading skeleton when loading and no emails", async () => {
    render(
      <EmailList
        emails={[]}
        selectedEmailId={null}
        onSelectEmail={vi.fn()}
        onToggleStar={vi.fn()}
        loading={true}
      />,
      { wrapper: TestProviders },
    );

    await act(async () => {});
    await waitFor(() => {
      expect(document.querySelectorAll(".animate-pulse").length).toBeGreaterThan(0);
    });
  });
  it("is one Tab stop: rows rove with the arrow keys and inner buttons stay out of the tab order", async () => {
    const emails = [
      createMockEmail({ id: "e1", subject: "Subject 1", from_name: "Alice", is_read: false, is_starred: true, has_attachments: true }),
      createMockEmail({ id: "e2", subject: "Subject 2", from_name: "Bob" }),
      createMockEmail({ id: "e3", subject: "Subject 3", from_name: "Carol" }),
    ];
    render(
      <EmailList emails={emails} selectedEmailId={null} onSelectEmail={vi.fn()} onToggleStar={vi.fn()} loading={false} />,
      { wrapper: TestProviders },
    );
    await act(async () => {});
    const rows = await screen.findAllByRole("row");
    expect(rows.map((row) => row.tabIndex)).toEqual([0, -1, -1]);
    for (const button of rows[0].querySelectorAll("button")) {
      expect(button.tabIndex).toBe(-1);
    }
    // The row names its state, not only sender and subject.
    expect(rows[0].getAttribute("aria-label")).toEqual(expect.stringContaining("Unread"));
    expect(rows[0].getAttribute("aria-label")).toEqual(expect.stringContaining("Starred"));
    expect(rows[0].getAttribute("aria-label")).toEqual(expect.stringContaining("Has attachment"));

    rows[0].focus();
    await act(async () => { fireEvent.keyDown(rows[0], { key: "ArrowDown" }); });
    await waitFor(() => expect(document.activeElement).toBe(screen.getAllByRole("row")[1]));
    expect(screen.getAllByRole("row").map((row) => row.tabIndex)).toEqual([-1, 0, -1]);
    await act(async () => { fireEvent.keyDown(screen.getAllByRole("row")[1], { key: "End" }); });
    await waitFor(() => expect(document.activeElement).toBe(screen.getAllByRole("row")[2]));
  });

  it("hands the selection's Delete to the app's undo flow without asking", async () => {
    const onDeleteEmails = vi.fn();
    const emails = [
      createMockEmail({ id: "e1", subject: "First", from_name: "Alice" }),
      createMockEmail({ id: "e2", subject: "Second", from_name: "Bob" }),
    ];
    render(
      <EmailList emails={emails} selectedEmailId={null} onSelectEmail={vi.fn()} onToggleStar={vi.fn()} loading={false} onDeleteEmails={onDeleteEmails} />,
      { wrapper: TestProviders },
    );

    fireEvent.click(screen.getByRole("checkbox", { name: "Select email from Alice" }));
    fireEvent.click(screen.getByRole("checkbox", { name: "Select email from Bob" }));
    const batchDelete = screen.getAllByTitle("Delete").find((button) => !button.closest("[role=\"row\"]"));
    if (!batchDelete) throw new Error("selection Delete button missing");
    await act(async () => { fireEvent.click(batchDelete); });

    expect(screen.queryByRole("alertdialog")).toBeNull();
    expect(api.batchDelete).not.toHaveBeenCalled();
    expect(onDeleteEmails).toHaveBeenCalledTimes(1);
    expect(onDeleteEmails.mock.calls[0][0].map((email: { id: string }) => email.id)).toEqual(["e1", "e2"]);
    expect(typeof onDeleteEmails.mock.calls[0][1]).toBe("function");
  });
  it("hands the selection's Archive to the app's undo flow", async () => {
    const onMoveEmailsWithUndo = vi.fn();
    const emails = [
      createMockEmail({ id: "e1", subject: "First", from_name: "Alice" }),
      createMockEmail({ id: "e2", subject: "Second", from_name: "Bob" }),
    ];
    render(
      <EmailList emails={emails} selectedEmailId={null} onSelectEmail={vi.fn()} onToggleStar={vi.fn()} loading={false} archiveFolderId="archive-1" onMoveEmailsWithUndo={onMoveEmailsWithUndo} />,
      { wrapper: TestProviders },
    );

    fireEvent.click(screen.getByRole("checkbox", { name: "Select email from Alice" }));
    fireEvent.click(screen.getByRole("checkbox", { name: "Select email from Bob" }));
    const batchArchive = screen.getAllByTitle("Archive").find((button) => !button.closest("[role=\"row\"]"));
    if (!batchArchive) throw new Error("selection Archive button missing");
    await act(async () => { fireEvent.click(batchArchive); });

    expect(api.batchMove).not.toHaveBeenCalled();
    expect(onMoveEmailsWithUndo).toHaveBeenCalledTimes(1);
    const [moved, target, message, onRestore] = onMoveEmailsWithUndo.mock.calls[0];
    expect(moved.map((email: { id: string }) => email.id)).toEqual(["e1", "e2"]);
    expect(target).toBe("archive-1");
    expect(typeof message).toBe("string");
    expect(typeof onRestore).toBe("function");
  });

  it("stars a mixed selection instead of flipping each star", async () => {
    const emails = [
      createMockEmail({ id: "e1", subject: "First", from_name: "Alice", is_starred: true }),
      createMockEmail({ id: "e2", subject: "Second", from_name: "Bob", is_starred: false }),
    ];
    render(
      <EmailList emails={emails} selectedEmailId={null} onSelectEmail={vi.fn()} onToggleStar={vi.fn()} loading={false} />,
      { wrapper: TestProviders },
    );

    fireEvent.click(screen.getByRole("checkbox", { name: "Select email from Alice" }));
    fireEvent.click(screen.getByRole("checkbox", { name: "Select email from Bob" }));
    const batchStar = screen.getAllByTitle("Star").find((button) => !button.closest("[role=\"row\"]"));
    if (!batchStar) throw new Error("selection Star button missing");
    await act(async () => { fireEvent.click(batchStar); });

    expect(api.batchToggleStar).toHaveBeenCalledWith({ email_ids: ["e2"] });
  });
});
