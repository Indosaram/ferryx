// The signed-in phone opens on the Worktrees home with only Worktrees | Supervisor bottom tabs.
// Account transport is faked at the tunnel.
import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { remoteHostStore } from "../state/remoteHostStore";
import * as accountAttachModule from "./accountAttach";
import { clearStoredAccountOrigin, clearStoredAccountSessionToken, storeAccountOrigin, storeAccountSessionToken } from "./accountSession";
import * as attachTunnelModule from "./attachTunnel";
import type { FetchLikeInit, TunnelResponse, TunnelTransport, TunnelWebSocket } from "./attachTunnel";
import { RemoteApp } from "./RemoteApp";
import { requireSidebarRow } from "./remoteSidebarTestUtils";
import { REMOTE_DESKTOP_SIDEBAR_QUERY } from "./RemoteSessionList";
import { openRemoteSessionSwitcher, openRemoteTerminalView } from "./testOpenTerminal";

vi.mock("./RemoteTerminal", () => ({ RemoteTerminal: () => <div data-testid="mock-remote-terminal" /> }));

const SESSION = {
  sessionId: "term-1",
  title: "claude",
  workspaceId: "ws-1",
  worktree: { wsId: "ws-1", slug: "main" },
  target: { machineId: "mach-1", sessionId: "term-1", daemonEpoch: "1" },
  running: true,
  agentType: "claude",
};

const WORKSPACE_STATE = {
  projects: [{ workspaceId: "ws-1", repoRoot: "/Users/dev/ferryx", worktrees: [{ slug: "main", label: "main" }] }],
  activeContext: {
    workspaceId: "ws-1",
    worktreeSlug: "main",
    worktreeLabel: "main",
    sessionId: "term-1",
    activeTerminal: { sessionId: "term-1", title: "claude", running: true },
  },
  sessions: [SESSION],
};

const SUPERVISOR = {
  hub: { available: true, running: true },
  lanes: [
    {
      key: "lane-1",
      title: "Ship inbox",
      status: "running",
      sessionId: "term-1",
      cwd: "/Users/dev/ferryx",
      goal: "Land the inbox",
      paused: false,
      lastActivityAt: "2026-10-24T09:00:00Z",
    },
  ],
  watched: [],
  actions: [],
};

function json(value: unknown, status = 200): TunnelResponse {
  return { status, headers: { "Content-Type": "application/json" }, body: new TextEncoder().encode(JSON.stringify(value)) };
}

function fakeSocket(): TunnelWebSocket {
  return { readyState: 1, binaryType: "arraybuffer", onopen: null, onclose: null, onmessage: null, onerror: null, send: vi.fn(), close: vi.fn() };
}

let supervisorCalls: string[] = [];
let sessionCreateBodies: Array<Record<string, unknown>> = [];
let worktreeCreateCalls: Array<Record<string, unknown>> = [];
let hubRunning = true;
let hostCapabilities: string[] = ["sessionAgentLaunchV1"];
let sessionsCompleteness: "complete" | "partial" = "complete";
let extraSessions: Array<Omit<typeof SESSION, "worktree"> & { worktree: (typeof SESSION)["worktree"] | null; cwd?: string }> = [];
/** True serves the repo root as the daemon does: a checkout without a slug. */
let rootCheckout = false;
/** The row POST /api/v1/sessions answers with, over SESSION. */
let createdRow: Record<string, unknown> = {};
/** Tabs of the main checkout's shared layout as [name, session ids]; null serves no layout route. */
let sharedTabs: Array<[string, string[]]> | null = null;

beforeEach(() => {
  supervisorCalls = [];
  sessionCreateBodies = [];
  worktreeCreateCalls = [];
  hubRunning = true;
  hostCapabilities = ["sessionAgentLaunchV1"];
  sessionsCompleteness = "complete";
  extraSessions = [];
  sharedTabs = null;
  createdRow = {};
  rootCheckout = false;
  clearStoredAccountSessionToken();
  clearStoredAccountOrigin();
  remoteHostStore.reset();
  window.history.replaceState(null, "", "/");
  const origin = window.location.origin;
  storeAccountOrigin(origin);
  storeAccountSessionToken("session-token-1", origin);

  vi.stubGlobal(
    "fetch",
    vi.fn(async (input: RequestInfo | URL) => {
      const url = String(input);
      if (url.endsWith("/api/account/v1/machines")) {
        return new Response(
          JSON.stringify([
            {
              machineRecordId: "rec-1",
              machineId: "mach-1",
              displayName: "Studio",
              publicKey: "pub",
              attachPublicKey: "attach-pub",
              relayOrigin: origin,
              platform: "darwin",
              online: true,
              enrollmentEpoch: "1",
              lastSeenAt: Date.now(),
            },
          ]),
          { status: 200 },
        );
      }
      if (url.includes("/grants")) {
        return new Response(
          JSON.stringify({
            grantId: "grant-1",
            machineId: "mach-1",
            relayOrigin: origin,
            pairingToken: "pair-1",
            machineAttachPublicKey: "attach-pub",
            grantScope: "machine",
            expiresAt: Date.now() + 600_000,
          }),
          { status: 200 },
        );
      }
      if (url.endsWith("/api/v1/attach/session")) return new Response(JSON.stringify({ sessionId: "alloc-1" }), { status: 200 });
      return new Response("Not Found", { status: 404 });
    }),
  );

  const transport: TunnelTransport = {
    fetchLike: vi.fn(async (path: string, init?: FetchLikeInit): Promise<TunnelResponse> => {
      if (path.startsWith("/api/v1/pair/exchange")) {
        return json({ token: "device-1", device: { id: "dev-1", name: "Phone" }, machineId: "mach-1", displayName: "Studio" });
      }
      if (path.startsWith("/api/v1/capabilities")) {
        return json({
          apiVersion: 1,
          machineId: "mach-1",
          daemonEpoch: "1",
          referenceOwnerId: "owner-1",
          platform: "darwin",
          capabilities: hostCapabilities,
        });
      }
      if (path.startsWith("/api/v1/supervisor")) {
        supervisorCalls.push(`${init?.method ?? "GET"} ${path}`);
        if (path === "/api/v1/supervisor/start") {
          hubRunning = true;
          return json({ started: true });
        }
        if (path === "/api/v1/supervisor/pause") return json({ laneKey: "lane-1", paused: true, changed: true });
        return json({ ...SUPERVISOR, hub: { available: true, running: hubRunning } });
      }
      if (path.startsWith("/api/v1/workspace/state")) return json(rootCheckout ? {
        ...WORKSPACE_STATE,
        projects: [{ ...WORKSPACE_STATE.projects[0], worktrees: [{ slug: null, label: "main" }] }],
        activeContext: { ...WORKSPACE_STATE.activeContext, worktreeSlug: null },
        sessions: [{ ...SESSION, worktree: null, cwd: "/Users/dev/ferryx" }],
      } : WORKSPACE_STATE);
      if (path === "/api/v1/workspace/projects") {
        return json({
          revision: 1,
          completeness: "complete",
          projects: [{ workspaceId: "ws-1", repoRoot: "/Users/dev/ferryx", availability: "ready", revision: 1 }],
          unavailableWorkspaceIds: [],
        });
      }
      if (path.startsWith("/api/v1/workspace/worktrees?workspaceId=")) {
        return json({
          revision: 1,
          worktrees: [
            {
              workspaceId: "ws-1",
              identity: rootCheckout ? null : { wsId: "ws-1", slug: "main" },
              path: "/Users/dev/ferryx",
              head: "h1",
              branch: "refs/heads/main",
              bare: false,
              detached: false,
              locked: null,
              prunable: null,
              managed: false,
            },
          ],
        });
      }
      if (path === "/api/v1/workspace/worktrees" && (init?.method ?? "GET").toUpperCase() === "POST") {
        const parsed = typeof init?.body === "string" ? JSON.parse(init.body) : {};
        worktreeCreateCalls.push(parsed);
        return json({ ok: true });
      }
      if (path.startsWith("/api/v1/sessions")) {
        if ((init?.method ?? "GET").toUpperCase() === "POST") {
          const parsed = typeof init?.body === "string" ? JSON.parse(init.body) : {};
          sessionCreateBodies.push(parsed);
          return json({ ...SESSION, workspaceId: parsed.workspaceId ?? "ws-1", worktree: parsed.worktree ?? SESSION.worktree, ...createdRow });
        }
        return json({ revision: "1", completeness: sessionsCompleteness, sessions: [rootCheckout ? { ...SESSION, worktree: null, cwd: "/Users/dev/ferryx" } : SESSION, ...extraSessions] });
      }
      if (sharedTabs && path.startsWith("/api/v1/workspace/layout?")) {
        const shown = new URL(path, "http://owner").searchParams.get("workspaceId") === "ws-1" ? sharedTabs : [];
        const leaf = (id: string) => ({ type: "leaf", leafId: id, backendSessionId: id });
        const tree = ([first, ...rest]: string[]): object =>
          rest.length ? { type: "split", direction: "horizontal", ratio: 0.5, first: leaf(first!), second: tree(rest) } : leaf(first!);
        return json({ layout: { tabs: shown.map(([label, ids]) => ({ label, paneTree: tree(ids) })) } });
      }
      if (path.startsWith("/api/v1/workspace/select")) return json({ ok: true });
      return { status: 404, headers: {}, body: new Uint8Array(0) };
    }),
    openWebSocket: vi.fn(async () => fakeSocket()),
    close: vi.fn(),
  };
  vi.spyOn(attachTunnelModule, "openAccountTunnel").mockResolvedValue({ transport, close: vi.fn() });
  vi.spyOn(accountAttachModule, "getOrCreateAttachKey").mockResolvedValue({ publicKey: "p", privateKey: "k" });
});

afterEach(async () => {
  const hadOverlay = Boolean((window.history.state as Record<string, unknown> | null)?.ferryxOverlay);
  const popped = hadOverlay
    ? new Promise<void>((resolve) => {
        const timer = setTimeout(resolve, 200);
        window.addEventListener(
          "popstate",
          () => {
            clearTimeout(timer);
            resolve();
          },
          { once: true },
        );
      })
    : null;
  cleanup();
  if (popped) await popped;
  vi.unstubAllGlobals();
  clearStoredAccountSessionToken();
  clearStoredAccountOrigin();
  remoteHostStore.reset();
  vi.restoreAllMocks();
  window.history.replaceState(null, "", "/");
});

describe("RemoteApp phone home", () => {
  const shell = (sessionId: string, title: string) => ({ ...SESSION, sessionId, title, agentType: "",
    foreground: { name: "zsh", shell: true }, target: { machineId: "mach-1", sessionId, daemonEpoch: "1" } });

  async function openMain(slug: string | null = "main") {
    render(<RemoteApp />);
    const row = await waitFor(() => requireSidebarRow("ws-1", slug), { timeout: 3000 });
    await act(async () => { fireEvent.click(row); });
  }

  /** A screen the test widens once the checkout is open in terminal view. */
  function stubScreen() {
    const listeners = new Set<(event: { matches: boolean }) => void>();
    let wide = false;
    vi.stubGlobal("matchMedia", (query: string) => ({
      media: query,
      get matches() { return wide && query === REMOTE_DESKTOP_SIDEBAR_QUERY; },
      addEventListener: (_: string, listener: (event: { matches: boolean }) => void) => { listeners.add(listener); },
      removeEventListener: (_: string, listener: (event: { matches: boolean }) => void) => { listeners.delete(listener); },
      addListener: () => {}, removeListener: () => {},
    }));
    return () => act(() => { wide = true; listeners.forEach((listener) => listener({ matches: true })); });
  }

  async function stripRows(widen: () => void) {
    await screen.findByTestId("mobile-top-bar");
    await act(async () => { openRemoteTerminalView(); });
    widen();
    const strip = await screen.findByRole("tablist", { name: "Terminal tabs" });
    return () => within(strip).getAllByRole("tab");
  }

  async function sheetRows() {
    await screen.findByTestId("mobile-topbar-session-switcher");
    await act(async () => { openRemoteSessionSwitcher(); });
    const sheet = await screen.findByRole("dialog", { name: "Sessions" });
    return () => within(sheet).getAllByRole("button").filter((el) => el.dataset.testid?.startsWith("session-switcher-tab-"));
  }

  it("draws the tab strip of a wide screen in the shared order", async () => {
    const widen = stubScreen();
    extraSessions = [shell("term-2", "second")];
    sharedTabs = [["Terminal", ["term-2"]], ["Terminal", ["term-1"]]];
    await openMain();
    const rows = await stripRows(widen);
    await waitFor(() => expect(rows().map((el) => el.dataset.sessionId)).toEqual(["term-2", "term-1"]));
  });

  it.each([["sheet", sheetRows], ["strip", stripRows]] as const)(
    "names the unnamed panes of a split tab by the tab in the %s, and keeps a real title",
    async (_list, rowsOf) => {
      const widen = stubScreen();
      extraSessions = [shell("term-2", "Terminal"), shell("term-3", "vim notes")];
      sharedTabs = [["Build", ["term-2", "term-1", "term-3"]]];
      await openMain();
      const rows = await rowsOf(widen);
      await waitFor(() => expect(rows().map((el) => el.textContent)).toEqual([
        expect.stringContaining("Build"), expect.stringContaining("Build"), expect.stringContaining("vim notes"),
      ]));
    });

  it.each([["sheet", sheetRows], ["strip", stripRows]] as const)(
    "names tabs nobody named in the %s as a desktop does",
    async (_list, rowsOf) => {
      const widen = stubScreen();
      extraSessions = [shell("term-2", "Terminal"), shell("term-3", "dev@box:~/ferryx"), shell("term-4", "vim notes")];
      sharedTabs = [["Terminal", ["term-2"]], ["main", ["term-3"]], ["main", ["term-4"]]];
      await openMain();
      const rows = await rowsOf(widen);
      await waitFor(() => expect(rows().slice(0, 3).map((el) => (el.querySelector(".truncate") ?? el).textContent?.trim())).toEqual(["Terminal", "main", "vim notes"]));
    });

  it("names an unnamed shell outside the checkout folder by its split tab", async () => {
    const widen = stubScreen();
    rootCheckout = true;
    extraSessions = [{ ...shell("term-2", "Terminal"), worktree: null, cwd: "/tmp" }];
    sharedTabs = [["Build", ["term-2", "term-1"]]];
    await openMain(null);
    const rows = await stripRows(widen);
    await waitFor(() => expect(rows().map((el) => [el.dataset.sessionId, el.textContent])).toEqual([
      ["term-2", expect.stringContaining("Build")], ["term-1", expect.stringContaining("Build")],
    ]));
    expect(rows().map((el) => el.textContent).join()).not.toContain("Terminal");
  });

  it("names a just-started session by its split tab before the list has it", async () => {
    createdRow = { sessionId: "term-9", target: { ...SESSION.target, sessionId: "term-9" }, title: undefined, threadTitle: undefined, agentType: "claude" };
    sharedTabs = [["Build", ["term-1", "term-9"]]];
    await openMain();
    const newChat = await screen.findByTestId("mobile-topbar-new-chat");
    await waitFor(() => expect(newChat).not.toBeDisabled());
    await act(async () => { fireEvent.click(newChat); });
    await waitFor(() => expect(sessionCreateBodies).not.toHaveLength(0));
    const rows = await sheetRows();
    await waitFor(() => expect(rows().map((el) => el.textContent)).toEqual([
      expect.stringContaining("Build"), expect.stringContaining("Build"),
    ]));
  });

  it("lists a session only the inventory knows in the shared order and under its shared name", async () => {
    // A shell another workspace id reported, placed in this checkout by its folder.
    extraSessions = [{ ...SESSION, sessionId: "term-2", title: "Terminal", agentType: "", workspaceId: "ws-other",
      worktree: { wsId: "ws-other", slug: "main" }, cwd: "/Users/dev/ferryx",
      target: { machineId: "mach-1", sessionId: "term-2", daemonEpoch: "1" } }];
    sharedTabs = [["Tab term-2", ["term-2"]], ["Tab term-1", ["term-1"]]];
    render(<RemoteApp />);
    const row = await waitFor(() => requireSidebarRow("ws-1", "main"), { timeout: 3000 });
    await act(async () => { fireEvent.click(row); });
    await screen.findByTestId("mobile-topbar-session-switcher");
    await act(async () => { openRemoteSessionSwitcher(); });
    const sheet = await screen.findByRole("dialog", { name: "Sessions" });
    await waitFor(() => {
      const rows = within(sheet).getAllByRole("button").filter((el) => el.dataset.testid?.startsWith("session-switcher-tab-"));
      expect(rows.map((el) => el.textContent)).toEqual([expect.stringContaining("Tab term-2"), expect.stringContaining("Tab term-1")]);
    });
  });

  it("opens on the Worktrees tab with only the Worktrees | Supervisor bottom tab bar and no Mail, Fleet, or Inbox", async () => {
    render(<RemoteApp />);
    const home = await screen.findByTestId("mobile-home");
    expect(home).toHaveAttribute("data-home", "panel-start");
    expect(home).toHaveAttribute("data-destination", "worktrees");
    expect(screen.queryByTestId("mobile-top-bar")).toBeNull();
    expect(screen.getByTestId("phone-home-nav")).toBeInTheDocument();
    expect(screen.getByTestId("phone-panel-start-session")).toBeInTheDocument();
    expect(screen.getByTestId("phone-home-nav-supervisor")).toBeInTheDocument();
    expect(screen.queryByTestId("phone-home-nav-mail")).toBeNull();
    expect(screen.queryByTestId("phone-home-nav-fleet")).toBeNull();
    expect(screen.queryByTestId("inbox-home")).toBeNull();
    expect(screen.queryByTestId("supervisor-lane-card")).toBeNull();
    expect(screen.queryByTestId("supervisor-home")).toBeNull();
  });

  it("shows the setup card with the online computer name (never 'this computer') when switching to Supervisor", async () => {
    render(<RemoteApp />);
    const supTab = await screen.findByTestId("phone-home-nav-supervisor");
    act(() => fireEvent.click(supTab));
    const card = await screen.findByTestId("setup-card", undefined, { timeout: 3000 });
    expect(card).toHaveTextContent(/Turn on the supervisor on Studio/);
    expect(card).not.toHaveTextContent(/this computer/i);
    for (const section of ["Needs you", "Handling", "Sessions"]) expect(screen.queryByRole("region", { name: section })).toBeNull();
    await waitFor(() => expect(supervisorCalls).toContain("GET /api/v1/supervisor"));
  });

  it("turns the supervisor on through the hub start route on the one computer that can run it", async () => {
    hubRunning = false;
    render(<RemoteApp />);
    const supTab = await screen.findByTestId("phone-home-nav-supervisor");
    act(() => fireEvent.click(supTab));
    const card = await screen.findByTestId("setup-card", undefined, { timeout: 3000 });
    await waitFor(() => expect(supervisorCalls).toContain("GET /api/v1/supervisor"));
    await act(async () => fireEvent.click(within(card).getByRole("button", { name: "Turn on" })));
    await waitFor(() => expect(supervisorCalls).toContain("POST /api/v1/supervisor/start"));
  });

  it("opens a discovered worktree from the Worktrees tab into the session screen without a bottom New terminal bar and navigates back", async () => {
    render(<RemoteApp />);
    const inline = await screen.findByTestId("remote-worktrees-inline");
    const mainRow = await waitFor(() => requireSidebarRow("ws-1", "main", inline), { timeout: 3000 });
    expect(within(inline).queryByRole("button", { name: "New terminal" })).toBeNull();
    await act(async () => {
      fireEvent.click(mainRow);
    });
    expect(await screen.findByTestId("phone-session-screen")).toBeInTheDocument();
    expect(screen.getByTestId("mobile-top-bar")).toBeInTheDocument();
    act(() => fireEvent.click(screen.getByTestId("mobile-session-back")));
    const returned = await screen.findByTestId("mobile-home");
    expect(returned).toHaveAttribute("data-destination", "worktrees");
    expect(screen.getByTestId("phone-home-nav")).toBeInTheDocument();
  });

  it("keeps the phone chat overflow menu focused on session actions while recovering Find in thread, Chat preferences, Git actions, and connection info", async () => {
    render(<RemoteApp />);
    const inline = await screen.findByTestId("remote-worktrees-inline");
    const mainRow = await waitFor(() => requireSidebarRow("ws-1", "main", inline), { timeout: 3000 });
    await act(async () => {
      fireEvent.click(mainRow);
    });
    await screen.findByTestId("phone-session-screen");
    const moreActionsBtn = await screen.findByRole("button", { name: "More actions" });
    // Host connection badge is visible in MobileTopBar on phoneHome.
    await waitFor(() => {
      expect(screen.getByTestId("remote-connection-badge-label")).toHaveTextContent("Studio");
    });

    act(() => fireEvent.click(moreActionsBtn));
    const sheet = await screen.findByTestId("mobile-overflow-sheet");
    expect(within(sheet).getByTestId("overflow-action-find-in-thread")).toBeInTheDocument();
    expect(within(sheet).getByTestId("overflow-action-open-terminal")).toBeInTheDocument();
    expect(within(sheet).getByTestId("overflow-action-chat-preferences")).toBeInTheDocument();
    expect(within(sheet).getByText("Studio")).toBeInTheDocument();
    expect(within(sheet).queryByTestId("overflow-action-preview")).toBeNull();
    expect(within(sheet).queryByTestId("overflow-action-appearance")).toBeNull();
    expect(within(sheet).queryByTestId("overflow-action-sign-out")).toBeNull();
    expect(within(sheet).queryByTestId("overflow-action-open-browser")).toBeNull();

    // Opening Chat preferences exposes all 3 preference groups matching Desktop ChatSection.
    fireEvent.click(within(sheet).getByTestId("overflow-action-chat-preferences"));
    const prefs = await screen.findByTestId("remote-chat-preferences-sheet");
    expect(within(prefs).getByRole("checkbox", { name: "Render math in chat" })).toBeInTheDocument();
    expect(within(prefs).getByTestId("pane-chat-tool-call-visibility-all")).toBeInTheDocument();
    expect(within(prefs).getByTestId("pane-chat-tool-call-visibility-hide-successful")).toBeInTheDocument();
    expect(within(prefs).getByTestId("pane-chat-tool-call-visibility-hide-all")).toBeInTheDocument();
    expect(within(prefs).getByTestId("pane-chat-tool-call-visibility-zen")).toBeInTheDocument();
    expect(within(prefs).getByTestId("pane-chat-announce-level-status-only")).toBeInTheDocument();
    expect(within(prefs).getByTestId("pane-chat-announce-level-status-and-messages")).toBeInTheDocument();
    expect(within(prefs).getByTestId("pane-chat-announce-level-everything")).toBeInTheDocument();

    fireEvent.click(within(prefs).getByTestId("pane-chat-tool-call-visibility-zen"));
    fireEvent.click(within(prefs).getByTestId("pane-chat-announce-level-everything"));
    expect(localStorage.getItem("ferryx.paneChat.toolCallVisibility")).toBe("zen");
    expect(localStorage.getItem("ferryx.paneChat.announceLevel")).toBe("everything");
  });

  it("offers 1-tap Back to chat from Terminal mode on phoneHome while keeping Back to home", async () => {
    render(<RemoteApp />);
    const inline = await screen.findByTestId("remote-worktrees-inline");
    const mainRow = await waitFor(() => requireSidebarRow("ws-1", "main", inline), { timeout: 3000 });
    await act(async () => {
      fireEvent.click(mainRow);
    });
    await screen.findByTestId("phone-session-screen");
    const moreActionsBtn = await screen.findByRole("button", { name: "More actions" });

    act(() => fireEvent.click(moreActionsBtn));
    fireEvent.click(await screen.findByTestId("overflow-action-open-terminal"));
    expect(await screen.findByTestId("mock-remote-terminal")).toBeInTheDocument();

    expect(screen.getByTestId("mobile-session-back")).toBeInTheDocument();
    const backToChat = screen.getByTestId("remote-view-mode-chat");
    expect(backToChat).toHaveAccessibleName("Back to chat");
    fireEvent.click(backToChat);
    await waitFor(() => {
      expect(screen.queryByTestId("mock-remote-terminal")).toBeNull();
    });
  });

  it("gates New chat and harness trigger on phoneHome when host lacks sessionAgentLaunchV1", async () => {
    hostCapabilities = [];
    render(<RemoteApp />);
    const inline = await screen.findByTestId("remote-worktrees-inline");
    const mainRow = await waitFor(() => requireSidebarRow("ws-1", "main", inline), { timeout: 3000 });
    await act(async () => {
      fireEvent.click(mainRow);
    });
    await screen.findByTestId("phone-session-screen");
    await screen.findByRole("button", { name: "More actions" });
    await waitFor(() => {
      expect(screen.queryByTestId("remote-connecting")).toBeNull();
    });
    expect(screen.queryByTestId("mobile-topbar-new-chat")).toBeNull();
    expect(screen.queryByTestId("composer-harness-trigger")).toBeNull();
  });

  it("proceeds directly to POST /api/v1/sessions for explicit agentLaunch even when session inventory is partial", async () => {
    sessionsCompleteness = "partial";
    render(<RemoteApp />);
    const inline = await screen.findByTestId("remote-worktrees-inline");
    const mainRow = await waitFor(() => requireSidebarRow("ws-1", "main", inline), { timeout: 3000 });
    await act(async () => {
      fireEvent.click(mainRow);
    });
    await screen.findByTestId("phone-session-screen");
    const newChatBtn = await screen.findByTestId("mobile-topbar-new-chat");
    await waitFor(() => {
      expect(newChatBtn).not.toBeDisabled();
    });
    await act(async () => {
      fireEvent.click(newChatBtn);
    });
    await waitFor(() => {
      expect(sessionCreateBodies.some((body) => (body.startup as { kind?: string } | undefined)?.kind === "agentLaunch")).toBe(true);
    });
    expect(screen.queryByTestId("remote-chat-launch-error")).toBeNull();
  });

  it("switches between Worktrees and Supervisor via the bottom tab bar and opens profile account sheet", async () => {
    render(<RemoteApp />);
    const start = await screen.findByTestId("mobile-home");
    expect(start).toHaveAttribute("data-destination", "worktrees");
    act(() => fireEvent.click(screen.getByTestId("phone-home-nav-supervisor")));
    expect(await screen.findByTestId("phone-supervisor-home")).toBeInTheDocument();
    act(() => fireEvent.click(screen.getByTestId("phone-panel-start-session")));
    expect(await screen.findByTestId("remote-worktrees-inline")).toBeInTheDocument();
    act(() => fireEvent.click(screen.getByTestId("phone-home-nav-supervisor")));
    expect(await screen.findByTestId("phone-supervisor-home")).toBeInTheDocument();
    act(() => fireEvent.click(screen.getByTestId("account-open")));
    expect(await screen.findByTestId("account-delete-open")).toBeInTheDocument();
  });

  it("enables New worktree on Worktrees home before opening a session", async () => {
    render(<RemoteApp />);
    const inline = await screen.findByTestId("remote-worktrees-inline");
    await waitFor(() => requireSidebarRow("ws-1", "main", inline), { timeout: 3000 });

    const newWorktreeBtn = screen.getByRole("button", { name: "New worktree" });
    expect(newWorktreeBtn).not.toBeDisabled();
    expect(within(inline).queryByRole("button", { name: "New terminal" })).toBeNull();

    await act(async () => {
      fireEvent.click(newWorktreeBtn);
    });
    const sheet = await screen.findByTestId("new-worktree-sheet");
    fireEvent.change(within(sheet).getByLabelText("Worktree name"), { target: { value: "feat-remote" } });
    await act(async () => {
      fireEvent.click(within(sheet).getByRole("button", { name: "Create worktree" }));
    });
    await waitFor(() => expect(worktreeCreateCalls).toHaveLength(1));
    expect(worktreeCreateCalls[0]).toMatchObject({ workspaceId: "ws-1", worktree: { wsId: "ws-1", slug: "feat-remote" } });
  });

  it("targets the filtered second computer when creating a worktree", async () => {
    const origin = window.location.origin;
    const mach2Worktrees: Array<Record<string, unknown>> = [];
    vi.stubGlobal(
      "fetch",
      vi.fn(async (input: RequestInfo | URL) => {
        const url = String(input);
        if (url.endsWith("/api/account/v1/machines")) {
          return new Response(
            JSON.stringify([
              { machineRecordId: "rec-1", machineId: "mach-1", displayName: "Studio", publicKey: "pub", attachPublicKey: "attach-pub", relayOrigin: origin, platform: "darwin", online: true, enrollmentEpoch: "1", lastSeenAt: Date.now() },
              { machineRecordId: "rec-2", machineId: "mach-2", displayName: "Linux Box", publicKey: "pub2", attachPublicKey: "ap2", relayOrigin: origin, platform: "linux", online: true, enrollmentEpoch: "1", lastSeenAt: Date.now() },
            ]),
            { status: 200 },
          );
        }
        if (url.includes("/grants")) {
          const machineId = url.includes("mach-2") ? "mach-2" : "mach-1";
          return new Response(
            JSON.stringify({ grantId: `grant-${machineId}`, machineId, relayOrigin: origin, pairingToken: `pair-${machineId}`, machineAttachPublicKey: machineId === "mach-2" ? "ap2" : "attach-pub", grantScope: "machine", expiresAt: Date.now() + 600_000 }),
            { status: 200 },
          );
        }
        if (url.endsWith("/api/v1/attach/session")) return new Response(JSON.stringify({ sessionId: "alloc-2" }), { status: 200 });
        return new Response("Not Found", { status: 404 });
      }),
    );

    const makeTransport = (machineId: string, wsId: string, label: string): TunnelTransport => ({
      fetchLike: vi.fn(async (path: string, init?: FetchLikeInit): Promise<TunnelResponse> => {
        if (path.startsWith("/api/v1/pair/exchange")) return json({ token: `dev-${machineId}`, device: { id: "dev-1", name: "Phone" }, machineId, displayName: label });
        if (path.startsWith("/api/v1/supervisor")) return json({ ...SUPERVISOR, hub: { available: true, running: machineId === "mach-1" } });
        if (path.startsWith("/api/v1/workspace/projects")) {
          return json({ revision: 1, completeness: "complete", projects: [{ workspaceId: wsId, repoRoot: `/Users/dev/${wsId}`, availability: "ready", revision: 1 }], unavailableWorkspaceIds: [] });
        }
        if (path.startsWith("/api/v1/workspace/worktrees?workspaceId=")) {
          return json({ revision: 1, worktrees: [{ workspaceId: wsId, identity: { wsId, slug: "main" }, path: `/Users/dev/${wsId}`, head: "h1", branch: "refs/heads/main", bare: false, detached: false, locked: null, prunable: null, managed: false }] });
        }
        if (path === "/api/v1/workspace/worktrees" && (init?.method ?? "GET").toUpperCase() === "POST") {
          const parsed = typeof init?.body === "string" ? JSON.parse(init.body) : {};
          if (machineId === "mach-2") mach2Worktrees.push(parsed);
          return json({ ok: true });
        }
        if (path.startsWith("/api/v1/workspace/state")) return json({ projects: [{ workspaceId: wsId, repoRoot: `/Users/dev/${wsId}`, worktrees: [{ slug: "main", label: "main" }] }], activeContext: { workspaceId: wsId, worktreeSlug: "main", worktreeLabel: "main", sessionId: `term-${machineId}`, activeTerminal: { sessionId: `term-${machineId}`, title: "claude", running: true } }, sessions: [{ ...SESSION, sessionId: `term-${machineId}`, workspaceId: wsId, target: { machineId, sessionId: `term-${machineId}`, daemonEpoch: "1" } }] });
        if (path.startsWith("/api/v1/sessions")) {
          if ((init?.method ?? "GET").toUpperCase() === "POST") {
            const parsed = typeof init?.body === "string" ? JSON.parse(init.body) : {};
            return json({ ...SESSION, sessionId: `new-${machineId}`, workspaceId: parsed.workspaceId ?? wsId, worktree: parsed.worktree ?? { wsId, slug: "main" }, target: { machineId, sessionId: `new-${machineId}`, daemonEpoch: "1" } });
          }
          return json({ revision: "1", completeness: "complete", sessions: [{ ...SESSION, sessionId: `term-${machineId}`, workspaceId: wsId, target: { machineId, sessionId: `term-${machineId}`, daemonEpoch: "1" } }] });
        }
        return { status: 404, headers: {}, body: new Uint8Array(0) };
      }),
      openWebSocket: vi.fn(async () => fakeSocket()),
      close: vi.fn(),
    });

    vi.spyOn(attachTunnelModule, "openAccountTunnel").mockImplementation(async (opts) => {
      const isMach2 = opts.machineId === "mach-2";
      return { transport: makeTransport(opts.machineId, isMach2 ? "ws-2" : "ws-1", isMach2 ? "Linux Box" : "Studio"), close: vi.fn() };
    });

    render(<RemoteApp />);
    const inline = await screen.findByTestId("remote-worktrees-inline");
    await waitFor(() => requireSidebarRow("ws-2", "main", inline), { timeout: 3000 });

    act(() => fireEvent.click(screen.getByTestId("worktrees-filter-button")));
    const filterPopover = await screen.findByTestId("worktrees-filter-popover");
    const linuxChip = await within(filterPopover).findByRole("tab", { name: /Linux Box/ });
    act(() => fireEvent.click(linuxChip));
    act(() => fireEvent.click(screen.getByTestId("worktrees-filter-backdrop")));

    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "New worktree" }));
    });
    const sheet = await screen.findByTestId("new-worktree-sheet");
    fireEvent.change(within(sheet).getByLabelText("Worktree name"), { target: { value: "feat-linux" } });
    await act(async () => {
      fireEvent.click(within(sheet).getByRole("button", { name: "Create worktree" }));
    });
    await waitFor(() => expect(mach2Worktrees).toHaveLength(1));
    expect(mach2Worktrees[0]).toMatchObject({ workspaceId: "ws-2", worktree: { wsId: "ws-2", slug: "feat-linux" } });
  });

  it("syncs account-mode CarCredentials to sync_car_credentials inside the mobile Tauri shell", async () => {
    const invokeCalls: Array<{ cmd: string; args: unknown }> = [];
    const origUserAgent = navigator.userAgent;
    const origPlatform = navigator.platform;
    const hadInternals = "__TAURI_INTERNALS__" in window;
    const prevInternals = (window as unknown as Record<string, unknown>).__TAURI_INTERNALS__;

    (window as unknown as Record<string, unknown>).__TAURI_INTERNALS__ = {
      invoke: async (cmd: string, args?: unknown) => {
        invokeCalls.push({ cmd, args });
        return undefined;
      },
    };
    Object.defineProperty(navigator, "userAgent", {
      value: "Mozilla/5.0 (Linux; Android 15; Pixel 9)",
      configurable: true,
    });
    Object.defineProperty(navigator, "platform", { value: "Linux armv81", configurable: true });

    try {
      render(<RemoteApp />);
      const inline = await screen.findByTestId("remote-worktrees-inline");
      await waitFor(() => requireSidebarRow("ws-1", "main", inline), { timeout: 3000 });
      await waitFor(
        () => {
          const synced = invokeCalls.filter((call) => call.cmd === "sync_car_credentials");
          expect(synced).toContainEqual({
            cmd: "sync_car_credentials",
            args: expect.objectContaining({
              credentials: expect.objectContaining({
                mode: "account",
                accountOrigin: window.location.origin,
                relayOrigin: window.location.origin,
                accountSessionToken: "session-token-1",
                machines: [
                  expect.objectContaining({
                    machineId: "mach-1",
                    machineRecordId: "rec-1",
                    displayName: "Studio",
                    enrollmentEpoch: "1",
                    attachPublicKey: "attach-pub",
                    relayOrigin: window.location.origin,
                    online: true,
                  }),
                ],
              }),
            }),
          });
        },
        { timeout: 4000 },
      );
    } finally {
      if (hadInternals) {
        (window as unknown as Record<string, unknown>).__TAURI_INTERNALS__ = prevInternals;
      } else {
        delete (window as unknown as Record<string, unknown>).__TAURI_INTERNALS__;
      }
      Object.defineProperty(navigator, "userAgent", { value: origUserAgent, configurable: true });
      Object.defineProperty(navigator, "platform", { value: origPlatform, configurable: true });
    }
  });
});
