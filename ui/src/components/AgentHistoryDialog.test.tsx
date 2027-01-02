import "./worktree-disk-test-dom";
import { act, cleanup, fireEvent, render } from "@testing-library/react";
import { afterEach, describe, expect, it, onTestFinished, vi } from "vitest";

import type { AgentHistoryMessage, AgentHistoryPage, AgentHistorySearchHit, AgentHistorySearchPage } from "../lib/agentHistory";
import {
  AGENT_HISTORY_PROVIDERS,
  agentHistoryEntryOfHit,
  agentHistoryProviderLabel,
  agentHistorySnippetSegments,
} from "../lib/agentHistory";
import { AgentHistoryDialog, type AgentHistoryServices } from "./AgentHistoryDialog";

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

const coverage = { indexedSources: 12, evictedSources: 0, excludedRoots: [], capReached: false };

function hit(overrides: Partial<AgentHistorySearchHit> & Pick<AgentHistorySearchHit, "entryKey">): AgentHistorySearchHit {
  return {
    provider: "claude",
    providerSession: { key: "session_id", id: `session-${overrides.entryKey}` },
    cwd: "/repo/project-a",
    version: null,
    parentId: null,
    accountId: "default",
    messageId: "msg-1",
    ordinal: 1,
    role: "user",
    snippet: { text: "", matches: [] },
    score: 1,
    timestampMs: 0,
    rankBucket: 0,
    rowid: 1,
    ...overrides,
  };
}

function page(items: AgentHistorySearchHit[], extra: Partial<AgentHistorySearchPage> = {}): AgentHistorySearchPage {
  return { items, nextCursor: null, partial: false, warnings: [], coverage, ...extra };
}

const mockEntries: AgentHistorySearchHit[] = [
  hit({
    entryKey: "entry-claude-1",
    providerSession: {
      key: "session_id",
      id: "session-abc-123",
      transcriptPath: "/path/to/claude/session.jsonl",
    },
    cwd: "/repo/project-a",
    version: "1.0",
    parentId: null,
    rowid: 1,
  }),
  hit({
    entryKey: "entry-claude-2",
    providerSession: {
      key: "session_id",
      id: "session-xyz-789",
      transcriptPath: null,
    },
    cwd: "/repo/project-b",
    version: null,
    parentId: "entry-claude-1",
    rowid: 2,
  }),
];

const mockMessages: AgentHistoryMessage[] = [
  {
    ordinal: 1,
    role: "user",
    text: "Can you help me fix the build?",
    id: "msg-1",
    parentId: null,
  },
  {
    ordinal: 2,
    role: "assistant",
    text: "Sure, let's look at the error log.",
    id: "msg-2",
    parentId: "msg-1",
  },
];

function createMockServices(overrides: Partial<AgentHistoryServices> = {}): {
  services: AgentHistoryServices;
} {
  const services: AgentHistoryServices = {
    search: vi.fn(async () => page(mockEntries)),
    read: vi.fn(async () => ({
      items: mockMessages,
      nextCursor: null,
      partial: false,
      warnings: [],
    })),
    ...overrides,
  };
  return { services };
}

async function renderSettled(element: Parameters<typeof render>[0]) {
  let view!: ReturnType<typeof render>;
  await act(async () => {
    view = render(element);
  });
  return view;
}

describe("AgentHistoryDialog", () => {
  it("defaults to all providers and still offers every provider with a readable store", async () => {
    const { services } = createMockServices({
      search: vi.fn(async () => page([])),
    });

    const view = await renderSettled(
      <AgentHistoryDialog
        workspaceId="ws-1"
        projectName="Test Project"
        cwd="/repo/project-a"
        onClose={vi.fn()}
        onResume={vi.fn()}
        services={services}
      />,
    );

    const select = view.getByLabelText("Provider:") as HTMLSelectElement;
    expect(select.value).toBe("");
    expect([...select.options].map((option) => option.value)).toEqual(["", ...AGENT_HISTORY_PROVIDERS]);
    expect([...select.options].map((option) => option.textContent)).toEqual([
      "All providers",
      ...AGENT_HISTORY_PROVIDERS.map((provider) => agentHistoryProviderLabel(provider)),
    ]);

    await act(async () => {
      fireEvent.click(view.getByRole("button", { name: /^Search$/i }));
    });
    expect(services.search).toHaveBeenLastCalledWith({
      provider: undefined,
      cwd: "/repo/project-a",
      query: "",
      cursor: null,
      limit: 20,
      humanOnly: false,
      tags: [],
      accountId: undefined,
    });

    await act(async () => {
      fireEvent.change(select, { target: { value: "opencode" } });
    });
    await act(async () => {
      fireEvent.click(view.getByRole("button", { name: /^Search$/i }));
    });

    expect(services.search).toHaveBeenLastCalledWith({
      provider: "opencode",
      cwd: "/repo/project-a",
      query: "",
      cursor: null,
      limit: 20,
      humanOnly: false,
      tags: [],
      accountId: undefined,
    });
  });

  it("searching renders exactly the returned entries", async () => {
    const { services } = createMockServices();

    const view = await renderSettled(
      <AgentHistoryDialog
        workspaceId="ws-1"
        projectName="Test Project"
        cwd="/repo/project-a"
        onClose={vi.fn()}
        onResume={vi.fn()}
        services={services}
      />,
    );

    const input = view.getByLabelText("Search past conversations");
    const searchButton = view.getByRole("button", { name: /^Search$/i });

    await act(async () => {
      fireEvent.change(input, { target: { value: "build error" } });
    });

    await act(async () => {
      fireEvent.click(searchButton);
    });

    expect(services.search).toHaveBeenCalledWith({
      provider: undefined,
      cwd: "/repo/project-a",
      query: "build error",
      cursor: null,
      limit: 20,
      humanOnly: false,
      tags: [],
      accountId: undefined,
    });

    expect(view.getByText("session-abc-123")).toBeTruthy();
    expect(view.getByText("session-xyz-789")).toBeTruthy();
    // The dialog header renders its own cwd prop, so the first entry's cwd is deliberately
    // not unique; the second entry's cwd appears only in the result row.
    expect(view.getAllByText("/repo/project-a").length).toBeGreaterThanOrEqual(1);
    expect(view.getAllByText("/repo/project-b").length).toBe(1);
  });

  it("empty result renders the empty-state text", async () => {
    const { services } = createMockServices({
      search: vi.fn(async () => page([])),
    });

    const view = await renderSettled(
      <AgentHistoryDialog
        workspaceId="ws-1"
        projectName="Test Project"
        cwd="/repo/project-a"
        onClose={vi.fn()}
        onResume={vi.fn()}
        services={services}
      />,
    );

    const searchButton = view.getByRole("button", { name: /^Search$/i });

    await act(async () => {
      fireEvent.click(searchButton);
    });

    expect(view.getByText("No conversations found")).toBeTruthy();
  });

  it("clicking Resume passes the entry to onResume", async () => {
    const { services } = createMockServices();
    const handleResume = vi.fn();

    const view = await renderSettled(
      <AgentHistoryDialog
        workspaceId="ws-1"
        projectName="Test Project"
        cwd="/repo/project-a"
        onClose={vi.fn()}
        onResume={handleResume}
        services={services}
      />,
    );

    const searchButton = view.getByRole("button", { name: /^Search$/i });
    await act(async () => {
      fireEvent.click(searchButton);
    });

    const resumeButtons = view.getAllByRole("button", { name: /Resume/i });
    expect(resumeButtons.length).toBe(2);

    await act(async () => {
      fireEvent.click(resumeButtons[0]);
    });

    expect(handleResume).toHaveBeenCalledTimes(1);
    expect(handleResume).toHaveBeenCalledWith(agentHistoryEntryOfHit(mockEntries[0]));
  });

  it("an error from search renders inside a role=\"alert\"", async () => {
    const { services } = createMockServices({
      search: vi.fn(async () => {
        throw new Error("Failed to scan past conversations");
      }),
    });

    const view = await renderSettled(
      <AgentHistoryDialog
        workspaceId="ws-1"
        projectName="Test Project"
        cwd="/repo/project-a"
        onClose={vi.fn()}
        onResume={vi.fn()}
        services={services}
      />,
    );

    const searchButton = view.getByRole("button", { name: /^Search$/i });
    await act(async () => {
      fireEvent.click(searchButton);
    });

    const alertElement = view.getByRole("alert");
    expect(alertElement).toBeTruthy();
    expect(alertElement.textContent).toContain("Couldn't search past conversations.");
    expect(view.getByTestId("error-detail").textContent).toContain("Failed to scan past conversations");
  });

  it("a stale entry-read response must not survive a newer search", async () => {
    type ReadDeferred = {
      resolve: (value: AgentHistoryPage<AgentHistoryMessage>) => void;
      reject: (err: unknown) => void;
    };
    const readDeferreds: ReadDeferred[] = [];
    const readMock = vi.fn(
      () =>
        new Promise<AgentHistoryPage<AgentHistoryMessage>>((resolve, reject) => {
          readDeferreds.push({ resolve, reject });
        }),
    );

    const { services } = createMockServices({ read: readMock });

    const view = await renderSettled(
      <AgentHistoryDialog
        workspaceId="ws-1"
        projectName="Test Project"
        cwd="/repo/project-a"
        onClose={vi.fn()}
        onResume={vi.fn()}
        services={services}
      />,
    );

    const input = view.getByLabelText("Search past conversations");
    const searchButton = view.getByRole("button", { name: /^Search$/i });

    // 2. Click Search -> the two entries render
    await act(async () => {
      fireEvent.click(searchButton);
    });

    expect(view.getByText("session-abc-123")).toBeTruthy();
    expect(view.getByText("session-xyz-789")).toBeTruthy();

    // 3. Click the entry row session-abc-123 -> a read deferred is created (assert exactly one)
    const entryRow = view.getByText("session-abc-123");
    await act(async () => {
      fireEvent.click(entryRow);
    });

    expect(readDeferreds.length).toBe(1);

    // 4. WITHOUT resolving that read, change query and click Search again
    await act(async () => {
      fireEvent.change(input, { target: { value: "different query" } });
    });
    await act(async () => {
      fireEvent.click(searchButton);
    });

    // Assert the entry list is re-rendered from the new search
    expect(view.getByText("session-abc-123")).toBeTruthy();
    expect(view.getByText("session-xyz-789")).toBeTruthy();

    // 5. Now resolve the STALE read deferred with sentinel text
    await act(async () => {
      readDeferreds[0].resolve({
        items: [
          {
            ordinal: 1,
            role: "user",
            text: "stale-conversation-sentinel",
            id: "msg-stale-1",
            parentId: null,
          },
        ],
        nextCursor: null,
        partial: false,
        warnings: [],
      });
    });

    // 6. Assert sentinel is NOT in document, and message area shows no leftover from aborted read
    expect(view.queryByText("stale-conversation-sentinel")).toBeNull();
    expect(view.getByText("Select a conversation to view its messages.")).toBeTruthy();

    // 7. Finally assert entry list still shows the entries from the second search
    expect(view.getByText("session-abc-123")).toBeTruthy();
    expect(view.getByText("session-xyz-789")).toBeTruthy();
  });

  it("clears previous conversation messages while a new entry read is still pending", async () => {
    type ReadDeferred = {
      resolve: (value: AgentHistoryPage<AgentHistoryMessage>) => void;
      reject: (err: unknown) => void;
    };
    const readDeferreds: ReadDeferred[] = [];
    const readMock = vi.fn(
      () =>
        new Promise<AgentHistoryPage<AgentHistoryMessage>>((resolve, reject) => {
          readDeferreds.push({ resolve, reject });
        }),
    );

    const { services } = createMockServices({ read: readMock });

    const view = await renderSettled(
      <AgentHistoryDialog
        workspaceId="ws-1"
        projectName="Test Project"
        cwd="/repo/project-a"
        onClose={vi.fn()}
        onResume={vi.fn()}
        services={services}
      />,
    );

    const searchButton = view.getByRole("button", { name: /^Search$/i });
    await act(async () => {
      fireEvent.click(searchButton);
    });

    // Select first entry
    const entry1Button = view.getByText("session-abc-123");
    await act(async () => {
      fireEvent.click(entry1Button);
    });

    expect(readDeferreds.length).toBe(1);

    // Resolve first entry read
    await act(async () => {
      readDeferreds[0].resolve({
        items: [
          {
            ordinal: 1,
            role: "user",
            text: "First conversation message text",
            id: "msg-first-1",
            parentId: null,
          },
        ],
        nextCursor: null,
        partial: false,
        warnings: [],
      });
    });

    expect(view.getByText("First conversation message text")).toBeTruthy();

    // Now select second entry while read will be pending
    const entry2Button = view.getByText("session-xyz-789");
    await act(async () => {
      fireEvent.click(entry2Button);
    });

    expect(readDeferreds.length).toBe(2);

    // While second read is still pending, the previous conversation's message must be cleared immediately
    expect(view.queryByText("First conversation message text")).toBeNull();
    // ...and the preview holds message-shaped skeleton rows instead.
    expect(view.getByTestId("agent-history-messages-skeleton")).toHaveTextContent("Loading messages…");

    // Resolve second read
    await act(async () => {
      readDeferreds[1].resolve({
        items: [
          {
            ordinal: 1,
            role: "user",
            text: "Second conversation message text",
            id: "msg-second-1",
            parentId: null,
          },
        ],
        nextCursor: null,
        partial: false,
        warnings: [],
      });
    });

    expect(view.getByText("Second conversation message text")).toBeTruthy();
    expect(view.queryByText("First conversation message text")).toBeNull();
    expect(view.queryByTestId("agent-history-messages-skeleton")).toBeNull();
  });

  it("shows row-shaped skeletons while a search is pending, then reveals the results", async () => {
    let resolveSearch!: (value: AgentHistorySearchPage) => void;
    const { services } = createMockServices({
      search: vi.fn(() => new Promise<AgentHistorySearchPage>((resolve) => { resolveSearch = resolve; })),
    });
    const view = await renderSettled(
      <AgentHistoryDialog
        workspaceId="ws-1"
        projectName="Test Project"
        cwd="/repo/project-a"
        onClose={vi.fn()}
        onResume={vi.fn()}
        services={services}
      />,
    );

    await act(async () => {
      fireEvent.click(view.getByRole("button", { name: /^Search$/i }));
    });
    const skeleton = view.getByTestId("agent-history-search-skeleton");
    expect(skeleton).toHaveAttribute("role", "status");
    expect(skeleton).toHaveClass("motion-reduce:animate-none");
    expect(view.queryByText(mockEntries[0].providerSession.id)).toBeNull();

    await act(async () => {
      resolveSearch(page(mockEntries));
    });
    expect(view.queryByTestId("agent-history-search-skeleton")).toBeNull();
    for (const entry of mockEntries) expect(view.getByText(entry.providerSession.id)).toBeTruthy();
  });

  it("a stale read cannot restore messages after the selection is cleared", async () => {
    const readDeferreds: Array<{ resolve: (value: AgentHistoryPage<AgentHistoryMessage>) => void }> = [];
    const readMock = vi.fn(
      () =>
        new Promise<AgentHistoryPage<AgentHistoryMessage>>((resolve) => {
          readDeferreds.push({ resolve });
        }),
    );
    const { services } = createMockServices({ read: readMock });

    const view = await renderSettled(
      <AgentHistoryDialog
        workspaceId="ws-1"
        projectName="Test Project"
        cwd="/repo/project-a"
        onClose={vi.fn()}
        onResume={vi.fn()}
        services={services}
      />,
    );

    const searchButton = view.getByRole("button", { name: /^Search$/i });
    await act(async () => {
      fireEvent.click(searchButton);
    });

    await act(async () => {
      fireEvent.click(view.getByText("session-abc-123"));
    });
    expect(readDeferreds.length).toBe(1);

    await act(async () => {
      fireEvent.click(searchButton);
    });

    await act(async () => {
      readDeferreds[0].resolve({
        items: [
          {
            ordinal: 1,
            role: "user",
            text: "stale-read-sentinel",
            id: "msg-stale",
            parentId: null,
          },
        ],
        nextCursor: null,
        partial: false,
        warnings: [],
      });
    });

    expect(view.queryByText("stale-read-sentinel")).toBeNull();
    expect(view.getByText("Select a conversation to view its messages.")).toBeTruthy();
  });

  it("a superseded load-more read does not disable later pagination", async () => {
    const readCalls: Array<{ resolve: (value: AgentHistoryPage<AgentHistoryMessage>) => void; cursor: string | null }> = [];
    const readMock = vi.fn((request: { entryKey: string; cursor: string | null; limit: number }) => {
      void request;
      return new Promise<AgentHistoryPage<AgentHistoryMessage>>((resolve) => {
        readCalls.push({ resolve, cursor: null });
      });
    });
    const { services } = createMockServices({ read: readMock as unknown as AgentHistoryServices["read"] });

    const view = await renderSettled(
      <AgentHistoryDialog
        workspaceId="ws-1"
        projectName="Test Project"
        cwd="/repo/project-a"
        onClose={vi.fn()}
        onResume={vi.fn()}
        services={services}
      />,
    );

    await act(async () => {
      fireEvent.click(view.getByRole("button", { name: /^Search$/i }));
    });

    await act(async () => {
      fireEvent.click(view.getByText("session-abc-123"));
    });
    expect(readCalls.length).toBe(1);

    await act(async () => {
      readCalls[0].resolve({
        items: [{ ordinal: 1, role: "user", text: "first page", id: "m1", parentId: null }],
        nextCursor: "cursor-1",
        partial: false,
        warnings: [],
      });
    });

    await act(async () => {
      fireEvent.click(view.getByRole("button", { name: /load more/i }));
    });
    expect(readCalls.length).toBe(2);

    await act(async () => {
      fireEvent.click(view.getByText("session-xyz-789"));
    });
    expect(readCalls.length).toBe(3);

    await act(async () => {
      readCalls[2].resolve({
        items: [{ ordinal: 1, role: "user", text: "second entry", id: "m2", parentId: null }],
        nextCursor: "cursor-2",
        partial: false,
        warnings: [],
      });
    });

    await act(async () => {
      fireEvent.click(view.getByRole("button", { name: /load more/i }));
    });
    expect(readCalls.length).toBe(4);
  });

  it("sends the human-only, tag and account filters", async () => {
    const search = vi.fn(async () => page([hit({ entryKey: "e-work", accountId: "work", rowid: 7 })]));
    const { services } = createMockServices({ search });
    const view = await renderSettled(
      <AgentHistoryDialog workspaceId="ws-1" projectName="P" cwd={null} onClose={vi.fn()} onResume={vi.fn()} services={services} />,
    );

    await act(async () => {
      fireEvent.click(view.getByRole("button", { name: /^Search$/i }));
    });
    const account = view.getByLabelText("Account:") as HTMLSelectElement;
    expect([...account.options].map((option) => option.value)).toEqual(["", "work"]);

    await act(async () => {
      fireEvent.change(account, { target: { value: "work" } });
    });
    await act(async () => {
      fireEvent.click(view.getByLabelText("Human messages only"));
    });
    const tagInput = view.getByLabelText("Add tag filter");
    await act(async () => {
      fireEvent.change(tagInput, { target: { value: "release" } });
    });
    await act(async () => {
      fireEvent.keyDown(tagInput, { key: "Enter" });
    });
    expect(view.getAllByTestId("agent-history-tag-chip").map((chip) => chip.textContent)).toEqual(["release"]);
    expect(search).toHaveBeenCalledTimes(1);

    await act(async () => {
      fireEvent.click(view.getByRole("button", { name: /^Search$/i }));
    });
    expect(search).toHaveBeenLastCalledWith({
      provider: undefined,
      cwd: null,
      query: "",
      cursor: null,
      limit: 20,
      humanOnly: true,
      tags: ["release"],
      accountId: "work",
    });

    await act(async () => {
      fireEvent.click(view.getByRole("button", { name: "Remove tag release" }));
    });
    expect(view.queryAllByTestId("agent-history-tag-chip")).toHaveLength(0);
  });

  it("renders highlights as React <mark> spans from byte offsets, never as HTML", async () => {
    const text = "<b>bold</b> 한글 build 🚀 build";
    const encoder = new TextEncoder();
    const byteAt = (index: number) => encoder.encode(text.slice(0, index)).length;
    const first = text.indexOf("build");
    const second = text.lastIndexOf("build");
    const snippet = {
      text,
      matches: [
        [byteAt(first), byteAt(first + 5)],
        [byteAt(second), byteAt(second + 5)],
        [byteAt(first) + 1, byteAt(first) + 2],
        [999, 1000],
      ] as Array<[number, number]>,
    };
    const { services } = createMockServices({
      search: vi.fn(async () => page([hit({ entryKey: "e-snippet", snippet })])),
    });
    const view = await renderSettled(
      <AgentHistoryDialog workspaceId="ws-1" projectName="P" cwd={null} onClose={vi.fn()} onResume={vi.fn()} services={services} />,
    );
    await act(async () => {
      fireEvent.click(view.getByRole("button", { name: /^Search$/i }));
    });

    const rendered = view.getByTestId("agent-history-snippet");
    expect(rendered.textContent).toBe(text);
    expect([...rendered.querySelectorAll("mark")].map((mark) => mark.textContent)).toEqual(["build", "build"]);
    expect(rendered.querySelector("b")).toBeNull();
    expect(agentHistorySnippetSegments(snippet).map((segment) => segment.text).join("")).toBe(text);
    // An offset inside a multi-byte character is dropped rather than splitting it.
    const inside = byteAt(text.indexOf("한")) + 1;
    expect(agentHistorySnippetSegments({ text, matches: [[inside, inside + 2]] })).toEqual([{ text, match: false }]);
  });

  it("jumps to the hit's [data-message-id], reading pages until it is loaded", async () => {
    const scrolled: Element[] = [];
    const scrollIntoView = vi.fn(function (this: Element) {
      scrolled.push(this);
    });
    const originalScrollIntoView = Element.prototype.scrollIntoView;
    Element.prototype.scrollIntoView = scrollIntoView;
    onTestFinished(() => {
      Element.prototype.scrollIntoView = originalScrollIntoView;
    });
    const target = hit({ entryKey: "e-jump", messageId: "msg-30", ordinal: 30, rowid: 9 });
    const read = vi.fn(async (request: { entryKey: string; cursor: string | null; limit: number }) =>
      request.cursor === null
        ? { items: mockMessages, nextCursor: "c1", partial: false, warnings: [] }
        : {
            items: [{ ordinal: 30, role: "user", text: "the matching message", id: "msg-30", parentId: null }],
            nextCursor: null,
            partial: false,
            warnings: [],
          },
    );
    const { services } = createMockServices({ search: vi.fn(async () => page([target])), read });
    const view = await renderSettled(
      <AgentHistoryDialog workspaceId="ws-1" projectName="P" cwd={null} onClose={vi.fn()} onResume={vi.fn()} services={services} />,
    );
    await act(async () => {
      fireEvent.click(view.getByRole("button", { name: /^Search$/i }));
    });
    await act(async () => {
      fireEvent.click(view.getByText("session-e-jump"));
    });

    expect(read.mock.calls.map(([request]) => request.cursor)).toEqual([null, "c1"]);
    const node = view.container.querySelector('[data-message-id="msg-30"]') as HTMLElement;
    expect(node).not.toBeNull();
    expect(node.getAttribute("data-highlighted")).toBe("true");
    expect(scrollIntoView).toHaveBeenCalledTimes(1);
    expect(scrolled).toEqual([node]);
    expect(view.container.querySelector('[data-message-id="msg-1"]')?.getAttribute("data-highlighted")).toBeNull();
  });

  it("offers a reload when the conversation changed on disk during the read", async () => {
    const read = vi
      .fn()
      .mockRejectedValueOnce({ code: "INTERNAL_ERROR", message: "history source modified during scan", details: {} })
      .mockResolvedValue({ items: mockMessages, nextCursor: null, partial: false, warnings: [] });
    const { services } = createMockServices({ read: read as unknown as AgentHistoryServices["read"] });
    const view = await renderSettled(
      <AgentHistoryDialog workspaceId="ws-1" projectName="P" cwd={null} onClose={vi.fn()} onResume={vi.fn()} services={services} />,
    );
    await act(async () => {
      fireEvent.click(view.getByRole("button", { name: /^Search$/i }));
    });
    await act(async () => {
      fireEvent.click(view.getByText("session-abc-123"));
    });
    expect(view.getByRole("alert").textContent).toContain("changed on disk");

    await act(async () => {
      fireEvent.click(view.getByRole("button", { name: "Reload conversation" }));
    });
    expect(read).toHaveBeenCalledTimes(2);
    expect(view.queryByRole("alert")).toBeNull();
    expect(view.getByText("Can you help me fix the build?")).toBeTruthy();
  });

  it("discloses local indexing and coverage and rebuilds the index on request", async () => {
    const rebuild = vi.fn(async () => ({
      coverage: { indexedSources: 40, evictedSources: 3, excludedRoots: ["secret-root"], capReached: true },
      scanComplete: true,
      scanEpoch: 2,
    }));
    const { services } = createMockServices({ rebuild });
    const view = await renderSettled(
      <AgentHistoryDialog workspaceId="ws-1" projectName="P" cwd={null} onClose={vi.fn()} onResume={vi.fn()} services={services} />,
    );
    const note = view.getByRole("note", { name: "Search index coverage" });
    expect(note.textContent).toContain("only on this computer");
    expect(note.textContent).toContain("shell output");

    await act(async () => {
      fireEvent.click(view.getByRole("button", { name: /^Search$/i }));
    });
    expect(view.getByTestId("agent-history-coverage").textContent).toContain("12 sources indexed");
    expect(view.queryByTestId("agent-history-cap")).toBeNull();

    await act(async () => {
      fireEvent.click(view.getByRole("button", { name: /Rebuild index/i }));
    });
    expect(rebuild).toHaveBeenCalledTimes(1);
    // A rebuild after a search re-runs it, so the page coverage replaces the rebuild's.
    expect(services.search).toHaveBeenCalledTimes(2);
    expect(view.getByTestId("agent-history-coverage").textContent).toContain("12 sources indexed");
  });

  it("shows the cap and eviction notice from rebuild coverage before any search", async () => {
    const rebuild = vi.fn(async () => ({
      coverage: { indexedSources: 40, evictedSources: 3, excludedRoots: ["root-a"], capReached: true },
      scanComplete: true,
      scanEpoch: 2,
    }));
    const { services } = createMockServices({ rebuild });
    const view = await renderSettled(
      <AgentHistoryDialog workspaceId="ws-1" projectName="P" cwd={null} onClose={vi.fn()} onResume={vi.fn()} services={services} />,
    );
    await act(async () => {
      fireEvent.click(view.getByRole("button", { name: /Rebuild index/i }));
    });
    expect(services.search).not.toHaveBeenCalled();
    expect(view.getByTestId("agent-history-coverage").textContent).toContain("40 sources indexed, 1 excluded");
    expect(view.getByTestId("agent-history-cap").textContent).toContain("3 older sources were evicted");
  });
});
