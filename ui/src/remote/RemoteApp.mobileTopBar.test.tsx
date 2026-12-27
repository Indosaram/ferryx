import "@testing-library/jest-dom/vitest";
import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { RemoteApp } from "./RemoteApp";

vi.mock("./RemoteTerminal", () => ({
  RemoteTerminal: ({
    sessionId,
    showTitleBar = true,
    onBack,
  }: {
    sessionId: string;
    showTitleBar?: boolean;
    onBack?: () => void;
  }) => (
    <div data-testid="remote-terminal" data-session-id={sessionId}>
      {showTitleBar ? (
        <button type="button" data-testid="remote-terminal-back" onClick={onBack}>
          Back to chat
        </button>
      ) : null}
      Mirrored terminal {sessionId}
    </div>
  ),
}));

// The phone's own mail engine is reached over Tauri IPC, which jsdom does not have.
vi.mock("../mail/mobileMailTransport", () => ({
  createMobileMailTransport: () => ({
    kind: "mobile",
    status: async () => ({ configured: false, opened: false }),
    subscribe: () => () => {},
  }),
}));

function jsonResponse(body: unknown, ok = true): Response {
  return {
    ok,
    status: ok ? 200 : 500,
    json: vi.fn(async () => body),
    text: vi.fn(async () => JSON.stringify(body)),
  } as unknown as Response;
}

function ticketed(inner: typeof fetch): typeof fetch {
  return vi.fn<typeof fetch>(async (input, init) => {
    const url = String(input instanceof Request ? input.url : input);
    if (url.includes("/api/v1/socket-ticket")) {
      return jsonResponse({ ticket: "ui-test-ticket", expiresAt: 9999999999 });
    }
    return inner(input, init);
  }) as unknown as typeof fetch;
}

class EventWebSocket {
  static latest: EventWebSocket | null = null;
  readonly url: string;
  close = vi.fn();
  onmessage: ((event: MessageEvent) => void) | null = null;

  constructor(url: string) {
    this.url = url;
    EventWebSocket.latest = this;
  }
}

const baseState = {
  activeContext: {
    workspaceId: "ferryx",
    worktreeSlug: "main",
    worktreeLabel: "main",
    activeTabId: "tab-1",
    activeTerminal: { sessionId: "sess-1", title: "Shell 1", running: true },
    terminalTabs: [
      {
        id: "tab-1",
        sessionId: "sess-1",
        label: "Shell 1",
        agentType: "shell",
        activityState: "working",
        worktreeLabel: "main",
      },
      {
        id: "tab-2",
        sessionId: "sess-2",
        label: "Agent Task",
        agentType: "claude",
        activityState: "waiting",
        worktreeLabel: "main",
      },
    ],
  },
};

describe("RemoteApp - MobileTopBar and Sheets (Todo 7)", () => {
  beforeEach(() => {
    localStorage.setItem("ferryx_remote_token", "test-token");
    vi.stubGlobal("WebSocket", EventWebSocket);
  });

  afterEach(() => {
    cleanup();
    localStorage.clear();
    vi.unstubAllGlobals();
    vi.unstubAllEnvs();
    vi.restoreAllMocks();
  });

  it("offers phone alerts in the iOS app only", async () => {
    vi.stubGlobal("fetch", ticketed(vi.fn<typeof fetch>().mockResolvedValue(jsonResponse(baseState))));
    const view = render(<RemoteApp />);
    await screen.findByTestId("mobile-top-bar");
    fireEvent.click(screen.getByRole("button", { name: "More actions" }));
    await screen.findByTestId("overflow-action-open-terminal");
    expect(screen.queryByTestId("overflow-action-phone-alerts")).not.toBeInTheDocument();
    view.unmount();

    vi.stubEnv("VITE_FERRYX_MOBILE", "1");
    vi.spyOn(navigator, "userAgent", "get").mockReturnValue("Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X)");
    render(<RemoteApp />);
    await screen.findByTestId("mobile-top-bar");
    fireEvent.click(screen.getByRole("button", { name: "More actions" }));
    fireEvent.click(await screen.findByTestId("overflow-action-phone-alerts"));

    expect(await screen.findByRole("switch", { name: "Phone alerts" })).toBeInTheDocument();
  });

  it("renders exactly one mobile-top-bar and hides mobile-chat-header under compact matchMedia", async () => {
    vi.stubGlobal("fetch", ticketed(vi.fn<typeof fetch>().mockResolvedValue(jsonResponse(baseState))));

    render(<RemoteApp />);

    expect(await screen.findByTestId("mobile-top-bar")).toBeInTheDocument();
    expect(screen.getAllByTestId("mobile-top-bar")).toHaveLength(1);
    expect(screen.queryByTestId("mobile-chat-header")).not.toBeInTheDocument();
  });

  it("renders terminal mode without remote-terminal-back under compact mode", async () => {
    vi.stubGlobal("fetch", ticketed(vi.fn<typeof fetch>().mockResolvedValue(jsonResponse(baseState))));

    render(<RemoteApp />);

    await screen.findByTestId("mobile-top-bar");
    fireEvent.click(screen.getByRole("button", { name: "More actions" }));
    fireEvent.click(await screen.findByTestId("overflow-action-open-terminal"));

    expect(await screen.findByTestId("remote-terminal")).toBeInTheDocument();
    expect(screen.queryByTestId("remote-terminal-back")).not.toBeInTheDocument();
  });

  it("opens the switcher sheet and selecting the second tab POSTs /api/v1/workspace/select with that tabId", async () => {
    const fetchMock = vi.fn<typeof fetch>().mockResolvedValue(jsonResponse(baseState));
    vi.stubGlobal("fetch", ticketed(fetchMock));

    render(<RemoteApp />);

    await screen.findByTestId("mobile-top-bar");

    const sessionsBtn = screen.getByRole("button", { name: /sessions/i });
    expect(sessionsBtn).toBeInTheDocument();
    fireEvent.click(sessionsBtn);

    expect(await screen.findByRole("dialog", { name: "Sessions" })).toBeInTheDocument();

    const tab2 = screen.getByTestId("session-switcher-tab-tab-2");
    expect(tab2).toBeInTheDocument();
    fireEvent.click(tab2);

    await waitFor(() => {
      expect(fetchMock).toHaveBeenCalledWith(
        expect.stringContaining("/api/v1/workspace/select"),
        expect.objectContaining({
          method: "POST",
          body: JSON.stringify({
            workspaceId: "ferryx",
            worktreeSlug: "main", worktreeLabel: "main",
            tabId: "tab-2",
          }),
        }),
      );
    });
  });

  it("opens the overflow sheet, triggers New terminal with createTerminal, and Escape closes it", async () => {
    const fetchMock = vi.fn<typeof fetch>().mockResolvedValue(jsonResponse(baseState));
    vi.stubGlobal("fetch", ticketed(fetchMock));

    render(<RemoteApp />);

    await screen.findByTestId("mobile-top-bar");

    const menuBtn = screen.getByRole("button", { name: "More actions" });
    fireEvent.click(menuBtn);

    expect(await screen.findByRole("dialog", { name: "Actions" })).toBeInTheDocument();

    const newTerminalBtn = screen.getByText("New terminal");
    fireEvent.click(newTerminalBtn);

    await waitFor(() => {
      expect(fetchMock).toHaveBeenCalledWith(
        expect.stringContaining("/api/v1/workspace/select"),
        expect.objectContaining({
          method: "POST",
          body: JSON.stringify({
            workspaceId: "ferryx",
            worktreeSlug: "main", worktreeLabel: "main",
            createTerminal: true,
          }),
        }),
      );
    });

    // Re-open and verify Escape closes it
    fireEvent.click(screen.getByRole("button", { name: "More actions" }));
    const dialog = await screen.findByRole("dialog", { name: "Actions" });
    expect(dialog).toBeInTheDocument();

    fireEvent.keyDown(window, { key: "Escape" });
    fireEvent.animationEnd(dialog);
    await waitFor(() => {
      expect(screen.queryByRole("dialog", { name: "Actions" })).not.toBeInTheDocument();
    });
  });

  it("names the worktree, not a plain shell's own title, in the header", async () => {
    const state = {
      activeContext: {
        ...baseState.activeContext,
        terminalTabs: [{ id: "tab-1", sessionId: "sess-1", label: "indo@host:/Volumes/repo/src", worktreeLabel: "main" }],
      },
    };
    vi.stubGlobal("fetch", ticketed(vi.fn<typeof fetch>().mockResolvedValue(jsonResponse(state))));

    render(<RemoteApp />);

    const bar = await screen.findByTestId("mobile-top-bar");
    await waitFor(() => expect(within(bar).getByText("main")).toBeInTheDocument());
    expect(within(bar).queryByText("indo@host:/Volumes/repo/src")).toBeNull();
  });

  it("keeps the worktree name in the header after an agent starts and titles its pane", async () => {
    const state = {
      activeContext: {
        ...baseState.activeContext,
        worktreeSlug: "qa2-mobile",
        worktreeLabel: "qa2-mobile",
        activeTabId: "tab-agent",
        terminalTabs: [
          // Claude sets the pane title to the repo name.
          { id: "tab-agent", sessionId: "sess-1", label: "ferryx", agentType: "claude", worktreeLabel: "qa2-mobile" },
        ],
      },
    };
    vi.stubGlobal("fetch", ticketed(vi.fn<typeof fetch>().mockResolvedValue(jsonResponse(state))));

    render(<RemoteApp />);

    const bar = await screen.findByTestId("mobile-top-bar");
    await waitFor(() => expect(within(bar).getByText("qa2-mobile")).toBeInTheDocument());
    expect(within(bar).queryByText("ferryx")).toBeNull();
  });

  it("has one header row in chat and in the terminal, with the terminal options slot in More actions", async () => {
    vi.stubGlobal("fetch", ticketed(vi.fn<typeof fetch>().mockResolvedValue(jsonResponse(baseState))));

    render(<RemoteApp />);

    await screen.findByTestId("mobile-top-bar");
    expect(screen.getAllByTestId("mobile-top-bar")).toHaveLength(1);
    expect(screen.queryByTestId("remote-terminal-tab-strip")).not.toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "More actions" }));
    fireEvent.click(await screen.findByTestId("overflow-action-open-terminal"));
    expect(await screen.findByTestId("remote-terminal")).toBeInTheDocument();
    expect(screen.getAllByTestId("mobile-top-bar")).toHaveLength(1);
    expect(screen.queryByTestId("remote-terminal-tab-strip")).not.toBeInTheDocument();
    expect(screen.queryByTestId("remote-terminal-menu-button")).not.toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "More actions" }));
    expect(await screen.findByTestId("overflow-terminal-options")).toBeInTheDocument();
  });

  it.each([
    { tabId: "tab-2", lands: "terminal", why: "the same worktree keeps the user's terminal switch" },
  ])("picking $tabId from the terminal lands in $lands: $why", async ({ tabId }) => {
    const state = {
      activeContext: {
        ...baseState.activeContext,
        terminalTabs: [
          ...baseState.activeContext.terminalTabs,
          { id: "tab-3", sessionId: "sess-3", label: "Feature shell", worktreeSlug: "feature", worktreeLabel: "feature" },
        ],
      },
    };
    vi.stubGlobal("fetch", ticketed(vi.fn<typeof fetch>().mockResolvedValue(jsonResponse(state))));

    render(<RemoteApp />);
    await screen.findByTestId("mobile-top-bar");
    fireEvent.click(screen.getByRole("button", { name: "More actions" }));
    fireEvent.click(await screen.findByTestId("overflow-action-open-terminal"));
    await screen.findByTestId("remote-terminal");

    fireEvent.click(screen.getByRole("button", { name: /sessions/i }));
    fireEvent.click(await screen.findByTestId(`session-switcher-tab-${tabId}`));

    expect(await screen.findByTestId("remote-terminal")).toBeInTheDocument();
  });

  it("renders desktop global header and omits mobile-top-bar when matchMedia matches:true", async () => {
    vi.stubGlobal("matchMedia", (query: string) => ({
      matches: true,
      media: query,
      onchange: null,
      addListener: vi.fn(),
      removeListener: vi.fn(),
      addEventListener: vi.fn(),
      removeEventListener: vi.fn(),
      dispatchEvent: vi.fn(),
    }));

    vi.stubGlobal("fetch", ticketed(vi.fn<typeof fetch>().mockResolvedValue(jsonResponse(baseState))));

    render(<RemoteApp />);

    expect(screen.queryByTestId("mobile-top-bar")).not.toBeInTheDocument();

    const trigger = await screen.findByRole("button", { name: "Change workspace context" });
    expect(trigger).toBeInTheDocument();

    const header = trigger.closest("header");
    expect(header).toBeInTheDocument();
    expect(header).toHaveClass("h-7");
  });
});

