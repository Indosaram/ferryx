import "@testing-library/jest-dom/vitest";
import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import {
  parseRemoteHistorySearchPage,
  remoteHistorySearchPath,
  RemoteSearchSheet,
  searchRemoteHistory,
  sessionIdForProviderSession,
  type RemoteHistorySearchPage,
  type RemoteHistorySearchRequest,
} from "./RemoteSearchSheet";

const RAW_PAGE = {
  items: [
    {
      provider: "claude",
      providerSession: { id: "prov-1" },
      messageId: "msg-7",
      role: "user",
      snippet: { text: "fix the relay timeout", matches: [[8, 13]] },
      timestampMs: 1_700_000_000_000,
      sourcePath: "/Users/someone/.claude/projects/x.jsonl",
    },
    { provider: "codex", messageId: "orphan", snippet: { text: "no session", matches: [] } },
  ],
  nextCursor: "c2",
  partial: false,
  coverage: { indexedSources: 42, excludedRoots: ["/a", "/b"], capReached: true },
};

afterEach(() => {
  cleanup();
});

describe("history search wire", () => {
  it("builds the query with provider, human-only, tags and cursor", () => {
    const request: RemoteHistorySearchRequest = {
      query: "relay timeout",
      provider: "claude",
      humanOnly: true,
      tags: ["ops"],
      cursor: "c1",
      limit: 30,
    };
    const url = new URL(remoteHistorySearchPath(request), "https://host.invalid");
    expect(url.pathname).toBe("/api/v1/agent-history/search");
    expect(url.searchParams.get("query")).toBe("relay timeout");
    expect(url.searchParams.get("provider")).toBe("claude");
    expect(url.searchParams.get("humanOnly")).toBe("true");
    expect(url.searchParams.getAll("tags")).toEqual(["ops"]);
    expect(url.searchParams.get("cursor")).toBe("c1");
    expect(url.searchParams.get("limit")).toBe("30");
  });

  it("parses hits, drops malformed ones and never keeps a host path", () => {
    const page = parseRemoteHistorySearchPage(RAW_PAGE);
    expect(page?.items).toHaveLength(1);
    expect(page?.items[0]).toMatchObject({ provider: "claude", providerSessionId: "prov-1", messageId: "msg-7" });
    expect(JSON.stringify(page)).not.toContain("/Users/someone");
    expect(page?.coverage).toEqual({ indexedSources: 42, excludedRootCount: 2, capReached: true });
    expect(parseRemoteHistorySearchPage({ nope: true })).toBeNull();
  });

  it("refuses to search without an end-to-end channel for the host", async () => {
    const fetchMock = vi.fn<typeof fetch>();
    vi.stubGlobal("fetch", fetchMock);
    try {
      await expect(searchRemoteHistory({
        baseUrl: "https://relay.example.com/host/unregistered",
        token: "tok",
        request: { query: "x", provider: null, humanOnly: false, tags: [], cursor: null, limit: 30 },
      })).rejects.toMatchObject({ code: "E2E_CHANNEL_REQUIRED" });
      expect(fetchMock).not.toHaveBeenCalled();
    } finally {
      vi.unstubAllGlobals();
    }
  });

  it("maps a provider session to exactly one Ferryx session", () => {
    const rows = [
      { sessionId: "sess-a", providerSession: { id: "prov-1" } },
      { target: { sessionId: "sess-b" }, providerSession: { id: "prov-2" } },
      { sessionId: "sess-c", providerSession: { id: "prov-3" } },
      { sessionId: "sess-d", providerSession: { id: "prov-3" } },
    ];
    expect(sessionIdForProviderSession(rows, "prov-1")).toBe("sess-a");
    expect(sessionIdForProviderSession(rows, "prov-2")).toBe("sess-b");
    expect(sessionIdForProviderSession(rows, "prov-3")).toBeNull();
    expect(sessionIdForProviderSession(rows, "missing")).toBeNull();
  });
});

describe("RemoteSearchSheet", () => {
  it("says search is unavailable without the capability or an end-to-end channel", () => {
    const search = vi.fn();
    render(<RemoteSearchSheet open available={false} search={search} onOpenHit={vi.fn()} onClose={vi.fn()} />);
    expect(screen.getByTestId("remote-search-unavailable")).toBeInTheDocument();
    expect(screen.queryByRole("search")).toBeNull();
    expect(search).not.toHaveBeenCalled();
  });

  it("searches with the chosen filters, marks matches, reports coverage and opens a tapped hit", async () => {
    const page = parseRemoteHistorySearchPage(RAW_PAGE) as RemoteHistorySearchPage;
    const search = vi.fn(async (_request: RemoteHistorySearchRequest, _signal: AbortSignal) => page);
    const onOpenHit = vi.fn();
    render(<RemoteSearchSheet open available search={search} onOpenHit={onOpenHit} onClose={vi.fn()} />);

    fireEvent.change(screen.getByLabelText("Search messages"), { target: { value: " relay " } });
    fireEvent.change(screen.getByLabelText("Provider"), { target: { value: "claude" } });
    fireEvent.click(screen.getByRole("switch", { name: "Only messages I wrote" }));
    fireEvent.change(screen.getByLabelText("Tag"), { target: { value: "ops" } });
    fireEvent.click(screen.getByRole("button", { name: "Search" }));

    const hit = await screen.findByTestId("remote-search-hit");
    expect(search.mock.calls[0][0]).toEqual({ query: "relay", provider: "claude", humanOnly: true, tags: ["ops"], cursor: null, limit: 30 });
    expect(within(hit).getByText("relay", { selector: "mark" })).toBeInTheDocument();
    expect(screen.getByTestId("remote-search-coverage")).toHaveTextContent("Searched 42 conversations.");
    expect(screen.getByTestId("remote-search-coverage")).toHaveTextContent("2 history folders were not indexed.");

    fireEvent.click(hit);
    expect(onOpenHit).toHaveBeenCalledWith(expect.objectContaining({ messageId: "msg-7", providerSessionId: "prov-1" }));
  });

  it("an invalid tag disables Search and a failed search says so", async () => {
    const search = vi.fn(async () => { throw new Error("HISTORY_SEARCH_FAILED"); });
    render(<RemoteSearchSheet open available search={search} onOpenHit={vi.fn()} onClose={vi.fn()} />);

    fireEvent.change(screen.getByLabelText("Tag"), { target: { value: "../bad" } });
    expect(screen.getByRole("button", { name: "Search" })).toBeDisabled();

    fireEvent.change(screen.getByLabelText("Tag"), { target: { value: "" } });
    fireEvent.click(screen.getByRole("button", { name: "Search" }));
    await waitFor(() => expect(screen.getByRole("alert")).toHaveTextContent("Couldn't search right now."));
  });

  it("renders nothing while closed", () => {
    render(<RemoteSearchSheet open={false} available search={vi.fn()} onOpenHit={vi.fn()} onClose={vi.fn()} />);
    expect(screen.queryByTestId("remote-search-sheet")).toBeNull();
  });

  it("reads a live conversation in-sheet and resumes it on click", async () => {
    const search = vi.fn(async () => ({
      items: [{
        key: "claude\u0000prov-1\u0000msg-7",
        entryKey: null,
        provider: "claude",
        providerSessionId: "prov-1",
        messageId: "msg-7",
        role: "assistant",
        snippet: { text: "hello world", matches: [] as Array<readonly [number, number]> },
        timestampMs: null,
      }],
      nextCursor: null,
      partial: false,
      coverage: { indexedSources: 1, excludedRootCount: 0, capReached: false },
    }));
    const readConversation = vi.fn(async () => [
      { id: "msg-7", role: "assistant" as const, content: "hello world" },
    ]);
    const onOpenHit = vi.fn();
    render(
      <RemoteSearchSheet
        open
        available
        search={search}
        resolveSessionId={() => "sess-1"}
        readConversation={readConversation}
        onOpenHit={onOpenHit}
        onClose={vi.fn()}
      />,
    );

    fireEvent.submit(screen.getByRole("search"));
    fireEvent.click(await screen.findByTestId("remote-search-hit"));

    await waitFor(() => expect(readConversation).toHaveBeenCalledWith("sess-1", expect.any(AbortSignal)));
    expect(await screen.findByText("hello world")).toBeInTheDocument();

    fireEvent.click(screen.getByTestId("remote-search-open-session"));
    expect(onOpenHit).toHaveBeenCalledWith(expect.objectContaining({ messageId: "msg-7", providerSessionId: "prov-1" }));
  });

  it("shows an unavailable message when a past conversation is not open in a live session", async () => {
    const search = vi.fn(async () => ({
      items: [{
        key: "claude\u0000prov-closed\u0000msg-9",
        entryKey: null,
        provider: "claude",
        providerSessionId: "prov-closed",
        messageId: "msg-9",
        role: "user",
        snippet: { text: "old message", matches: [] as Array<readonly [number, number]> },
        timestampMs: null,
      }],
      nextCursor: null,
      partial: false,
      coverage: { indexedSources: 1, excludedRootCount: 0, capReached: false },
    }));
    render(
      <RemoteSearchSheet
        open
        available
        search={search}
        resolveSessionId={() => null}
        readConversation={vi.fn()}
        onOpenHit={vi.fn()}
        onClose={vi.fn()}
      />,
    );

    fireEvent.submit(screen.getByRole("search"));
    fireEvent.click(await screen.findByTestId("remote-search-hit"));
    expect(await screen.findByTestId("remote-search-detail-unavailable")).toBeInTheDocument();
  });

  it("shows a plain sentence and hides raw error codes behind Details when reading a conversation fails", async () => {
    const search = vi.fn(async () => ({
      items: [{
        key: "claude\u0000prov-err\u0000msg-1",
        entryKey: "entry-1",
        provider: "claude",
        providerSessionId: "prov-err",
        messageId: "msg-1",
        role: "user",
        snippet: { text: "broken conversation", matches: [] as Array<readonly [number, number]> },
        timestampMs: null,
      }],
      nextCursor: null,
      partial: false,
      coverage: { indexedSources: 1, excludedRootCount: 0, capReached: false },
    }));
    const readByEntryKey = vi.fn(async () => {
      throw Object.assign(new Error("Failed to load conversation (HTTP 500)."), { code: "HTTP_500" });
    });
    render(
      <RemoteSearchSheet
        open
        available
        search={search}
        readByEntryKey={readByEntryKey}
        onOpenHit={vi.fn()}
        onClose={vi.fn()}
      />,
    );

    fireEvent.submit(screen.getByRole("search"));
    fireEvent.click(await screen.findByTestId("remote-search-hit"));
    const alert = await screen.findByTestId("remote-search-detail-error");
    expect(alert).toHaveAttribute("role", "alert");
    expect(alert.querySelector("span")).toHaveTextContent("Couldn't load that conversation.");
    expect(alert.querySelector("span")).not.toHaveTextContent("HTTP_500");
    expect(within(alert).getByTestId("error-detail")).toHaveTextContent("HTTP_500");
  });
});
