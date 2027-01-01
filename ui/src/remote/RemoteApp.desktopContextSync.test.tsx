import { openRemoteTerminalView, hasRemoteWorkspaceHeader } from "./testOpenTerminal";
import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { findSidebarRow, SIDEBAR_PATH, sidebarBody } from "./remoteSidebarTestUtils";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { RemoteApp, desktopContextSyncDecision } from "./RemoteApp";
import { REMOTE_DESKTOP_SIDEBAR_QUERY, normalizeRemoteWorkspaceState } from "./RemoteSessionList";
import { clearAccountLastSelectedTarget, clearStoredAccountSessionToken, getAccountLastSelectedTarget, storeAccountSessionToken } from "./accountSession";
import * as accountSessionModule from "./accountSession";
import * as attachTunnelModule from "./attachTunnel";
import * as accountAttachModule from "./accountAttach";
import type {
  FetchLikeInit,
  TunnelCloseEvent,
  TunnelErrorEvent,
  TunnelMessageEvent,
  TunnelResponse,
  TunnelTransport,
} from "./attachTunnel";
import { remoteHostStore } from "../state/remoteHostStore";

const MACHINE_ID = "f47ac10b-58cc-4372-a567-0e02b2c3d479";
const TOKEN = "acct-session-91b";
const SID_FIRST = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa1";
const SID_SECOND = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb2";
const SID_DESKTOP = "cccccccc-cccc-4ccc-8ccc-ccccccccccc3";
const EPOCH = "1790742255752";

function machine() {
  return {
    machineRecordId: "rec-1",
    machineId: MACHINE_ID,
    displayName: "Desktop Mac",
    publicKey: "pk",
    attachPublicKey: "apk",
    relayOrigin: window.location.origin,
    platform: "linux",
    online: true,
    enrollmentEpoch: "1",
    lastSeenAt: Date.now(),
  };
}

function session(sessionId: string, title: string, extra: Record<string, unknown> = {}) {
  return {
    sessionId,
    workspaceId: "ws-ferryx",
    title,
    shell: "/bin/zsh",
    running: true,
    pid: 4321,
    exitCode: null,
    worktree: { wsId: "ws-ferryx", slug: "main" },
    target: { machineId: MACHINE_ID, sessionId: sessionId, daemonEpoch: EPOCH },
    ...extra,
  };
}

class MockSocket {
  static instances: MockSocket[] = [];
  url: string;
  readyState = 1;
  binaryType = "arraybuffer";
  onopen: ((event: Event) => void) | null = null;
  onmessage: ((event: TunnelMessageEvent) => void) | null = null;
  onclose: ((event: TunnelCloseEvent) => void) | null = null;
  onerror: ((event: TunnelErrorEvent) => void) | null = null;
  send = vi.fn();
  close = vi.fn(() => {
    this.readyState = 3;
    this.onclose?.({ code: 1000, reason: "", wasClean: true });
  });
  constructor(url: string) {
    this.url = url;
    MockSocket.instances.push(this);
  }
}

let timeline: string[] = [];
let fetchImpl: typeof fetch;
let stateBody: unknown;
let sessionsPayload: unknown;
let sessionsCompleteness = "complete";
let socketsFactory: () => any;
let deferStateResponse = false;
let stateDeferreds: Array<{ promise: Promise<TunnelResponse>; resolve: (value: TunnelResponse) => void }> = [];
let openedSocketPaths: string[] = [];
let eventSockets: MockSocket[] = [];
let worktreeIdentitySlug: string | null = "main";
/** Called for every read of the sessions; the answer waits for what it returns. */
let sessionsRead: () => Promise<void> | undefined = () => undefined;

function addPath(input: RequestInfo | URL, init?: RequestInit) {
  const raw =
    typeof input === "string"
      ? input
      : input instanceof Request
        ? input.url
        : String((input as URL).href ?? input);
  let path: string;
  try {
    path = raw.startsWith("http") ? new URL(raw).pathname + new URL(raw).search : raw;
  } catch {
    path = raw;
  }
  const method = String(init?.method ?? "GET").toUpperCase();
  timeline.push(`${method} ${path}`);
}

function jsonResponse(body: unknown, ok = true): Response {
  return { ok, status: ok ? 200 : 500, json: vi.fn(async () => body) } as unknown as Response;
}

function respond(value: unknown, status = 200): TunnelResponse {
  return {
    status,
    headers: {},
    body: new TextEncoder().encode(JSON.stringify(value ?? null)),
  };
}

function freshActiveContext(worktreeSlug: string | null = "main") {
  return {
    activeContext: {
      workspaceId: "ws-ferryx",
      worktreeSlug,
      worktreeLabel: worktreeSlug,
      sessionId: SID_DESKTOP,
      tabId: "tab-desktop-active",
      terminalTabs: [
        { id: "tab-desktop-active", label: "desktop tab", sessionId: SID_DESKTOP },
      ],
    },
    daemonEpoch: EPOCH,
  };
}

function armState(body: unknown = freshActiveContext()) {
  stateBody = body;
}

function stateGetCount() {
  return timeline.filter(
    (entry) => entry.startsWith("GET ") && entry.includes("/api/v1/workspace/state"),
  ).length;
}

function sessionsGetCount() {
  return timeline.filter(
    (entry) => entry.startsWith("GET ") && entry.includes("/api/v1/sessions"),
  ).length;
}

function postSelectPaths() {
  return timeline.filter((entry) => entry.includes("/api/v1/workspace/select"));
}

function terminalPaths() {
  return openedSocketPaths.filter((path) => path.startsWith("/api/v1/terminal/"));
}

function sessionRow(sessionId: string): HTMLElement | null {
  return document.querySelector<HTMLElement>(`[data-session-id="${sessionId}"]`);
}

function marked(element: HTMLElement | null): boolean {
  return (
    element !== null &&
    (element.getAttribute("aria-current") === "true" ||
      element.getAttribute("aria-selected") === "true")
  );
}

async function mountAccountApp() {
  storeAccountSessionToken(TOKEN, window.location.origin);
  render(<RemoteApp />);
  await waitFor(() => {
    expect(screen.getByRole("button", { name: /Change workspace context/i })).toBeInTheDocument();
  });
  await waitFor(() => {
    expect(
      timeline.some((entry) => entry.startsWith("GET ") && entry.endsWith("/api/v1/sessions")),
    ).toBe(true);
  });
}

async function openPicker(): Promise<void> {
  const trigger = await waitFor(() =>
    screen.getByRole("button", { name: /Change workspace context/i }),
  );
  if (trigger.getAttribute("aria-expanded") !== "true") {
    act(() => {
      fireEvent.click(trigger);
    });
  }
  // The wide sidebar opens on the Supervisor panel; the worktree rows are one tab away.
  const worktreesTab = await screen.findByRole("tab", { name: "Worktrees" });
  if (worktreesTab.getAttribute("aria-selected") !== "true") {
    act(() => {
      fireEvent.click(worktreesTab);
    });
  }
}

/* Selects the worktree row; the attached worktree's sessions then fill the terminal tab strip. */
async function selectWorktreeRow() {
  await openPicker();
  const row = await findSidebarRow("ws-ferryx", worktreeIdentitySlug);
  act(() => {
    fireEvent.click(row);
  });
}

/* A session is picked from the tab strip of its worktree, so the worktree is selected first. */
async function pickSession(sessionId: string) {
  await selectWorktreeRow();
  const tab = await waitFor(() => {
    const found = document.querySelector<HTMLElement>(`[role="tab"][data-session-id="${sessionId}"]`);
    if (!found) throw new Error(`session tab ${sessionId} not rendered`);
    expect(found).toBeEnabled();
    return found;
  });
  act(() => {
    fireEvent.click(tab);
  });
  await waitFor(() => expect(hasRemoteWorkspaceHeader()).toBe(true));
    openRemoteTerminalView();
}

async function pickWorktree() {
  await selectWorktreeRow();
  await waitFor(() => expect(hasRemoteWorkspaceHeader()).toBe(true));
    openRemoteTerminalView();
}

async function eventsSocket(): Promise<MockSocket> {
  await waitFor(() => {
    expect(eventSockets.length).toBeGreaterThan(0);
  });
  return eventSockets[eventSockets.length - 1];
}

function inventoryBoundary() {
  return JSON.stringify({
    type: "inventoryInvalidated",
    sequence: "9001",
    reason: "session_started",
    payload: {
      completeness: "complete",
      sessions: {
        revision: "9001",
        completeness: "complete",
        sessions: sessionsPayload,
      },
    },
  });
}

beforeEach(() => {
  clearStoredAccountSessionToken();
  localStorage.clear();
  remoteHostStore.reset();
  timeline = [];
  MockSocket.instances = [];
  deferStateResponse = false;
  stateDeferreds = [];
  openedSocketPaths = [];
  eventSockets = [];
  worktreeIdentitySlug = "main";
  sessionsRead = () => undefined;
  sessionsCompleteness = "complete";
  sessionsPayload = [
    session(SID_FIRST, "first shell"),
    session(SID_SECOND, "second shell"),
    session(SID_DESKTOP, "desktop active shell"),
  ];
  armState(freshActiveContext());
  socketsFactory = () => new MockSocket("ws://stub");
  vi.stubGlobal("WebSocket", socketsFactory as unknown as typeof WebSocket);
  vi.stubGlobal("matchMedia", (query: string) => ({
    matches: query === REMOTE_DESKTOP_SIDEBAR_QUERY,
    media: query,
    onchange: null,
    addEventListener() {},
    removeEventListener() {},
    dispatchEvent: () => false,
  }));
  vi.spyOn(Element.prototype, "getBoundingClientRect").mockReturnValue({
    x: 0, y: 0, top: 0, left: 0, right: 800, bottom: 400, width: 800, height: 400,
    toJSON: () => ({}),
  } as DOMRect);

  fetchImpl = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    addPath(input, init);
    const raw =
      typeof input === "string"
        ? input
        : input instanceof Request
          ? input.url
          : String((input as URL).href ?? input);
    const path = raw.startsWith("http") ? new URL(raw).pathname + new URL(raw).search : raw;
    if (path.endsWith("/api/account/v1/machines") || path.startsWith("/api/v1/machines")) {
      return jsonResponse([machine()]);
    }
    if (path.includes("/grants")) {
      return jsonResponse({
        grantId: "grant-1",
        machineId: MACHINE_ID,
        relayOrigin: window.location.origin,
        pairingToken: "pairing-token",
        machineAttachPublicKey: "machine-attach-key",
        grantScope: "machine",
        expiresAt: Date.now() + 600_000,
      });
    }
    if (path.includes("/api/v1/attach/session")) {
      return jsonResponse({ sessionId: "alloc-1" });
    }
    if (path.includes("/api/v1/socket-ticket")) {
      return jsonResponse({ ticket: "ui-test-ticket", expiresAt: Date.now() + 60_000 });
    }
    return jsonResponse({}, false);
  });
  vi.stubGlobal("fetch", fetchImpl);

  const fetchLike = vi.fn(
    async (path: string, init?: FetchLikeInit): Promise<TunnelResponse> => {
      timeline.push(`${init?.method ?? "GET"} ${path}`);
      if (path.startsWith("/api/v1/pair/exchange")) {
        return respond({
          token: "tunnel-device-token",
          device: { id: "dev-1", name: "Phone" },
          machineId: MACHINE_ID,
          displayName: "Desktop Mac",
        });
      }
      if (path === SIDEBAR_PATH) {
        return respond(JSON.parse(sidebarBody([{ workspaceId: "ws-ferryx", slug: worktreeIdentitySlug }])));
      }
      if (path === "/api/v1/workspace/projects") {
        return respond({
          revision: "1",
          completeness: "complete",
          projects: [
            { workspaceId: "ws-ferryx", repoRoot: "/srv/ferryx", availability: "ready", revision: "1" },
          ],
          unavailableWorkspaceIds: [],
        });
      }
      if (path.startsWith("/api/v1/workspace/worktrees?workspaceId=")) {
        return respond({
          revision: "1",
          worktrees: [
            {
              workspaceId: "ws-ferryx",
              identity: worktreeIdentitySlug === null ? null : { wsId: "ws-ferryx", slug: worktreeIdentitySlug },
              path: "/srv/ferryx",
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
      if (path === "/api/v1/sessions") {
        if ((init?.method ?? "GET") === "POST") {
          return respond({ revision: "1", ...session(SID_FIRST, "spawned session") });
        }
        await sessionsRead();
        return respond({ revision: "1", completeness: sessionsCompleteness, sessions: sessionsPayload });
      }
      if (path.startsWith("/api/v1/workspace/state")) {
        if (deferStateResponse) {
          let resolve!: (value: TunnelResponse) => void;
          const promise = new Promise<TunnelResponse>((r) => {
            resolve = r;
          });
          stateDeferreds.push({ promise, resolve });
          return promise;
        }
        return respond(stateBody);
      }
      if (path.startsWith("/api/v1/agent/")) {
        return respond({ messages: [] });
      }
      return respond({}, 404);
    },
  );

  const transport: TunnelTransport = {
    fetchLike,
    openWebSocket: async (pathAndQuery: string) => {
      const socket = new MockSocket(`ws://tunnel${pathAndQuery}`);
      openedSocketPaths.push(pathAndQuery);
      if (!pathAndQuery.startsWith("/api/v1/terminal/")) eventSockets.push(socket);
      return socket;
    },
    close: () => {},
  };

  vi.spyOn(accountSessionModule, "openTunnel").mockResolvedValue({ transport, close: () => {} });
  vi.spyOn(attachTunnelModule, "openAccountTunnel").mockResolvedValue({ transport, close: () => {} });
  vi.spyOn(accountAttachModule, "getOrCreateAttachKey").mockResolvedValue({
    publicKey: "initiator-pk",
    privateKey: "initiator-sk",
  });
});

afterEach(() => {
  cleanup();
  clearStoredAccountSessionToken();
  localStorage.clear();
  remoteHostStore.reset();
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

describe("desktop context sync policy", () => {
  const fresh = {
    hasToken: true,
    connectionMachineId: "mach-omarchy-01",
    contextMachineId: "mach-omarchy-01",
    targetInFlight: false,
    independentSessionChosen: false,
  };

  it("accepts the fresh chosen machine context", () => {
    expect(desktopContextSyncDecision(fresh)).toBe(true);
  });

  it("refuses a connection for a machine other than the chosen context machine", () => {
    expect(
      desktopContextSyncDecision({ ...fresh, connectionMachineId: "mach-maho-root-00" }),
    ).toBe(false);
    expect(
      desktopContextSyncDecision({ ...fresh, connectionMachineId: null, contextMachineId: null }),
    ).toBe(false);
  });

  it("refuses while a stored target is still in flight", () => {
    expect(desktopContextSyncDecision({ ...fresh, targetInFlight: true })).toBe(false);
  });

  it("refuses once a session was chosen independently", () => {
    expect(desktopContextSyncDecision({ ...fresh, independentSessionChosen: true })).toBe(false);
  });

  it("refuses without a token", () => {
    expect(desktopContextSyncDecision({ ...fresh, hasToken: false })).toBe(false);
  });
});

describe("read-only desktop context sync", () => {
  it("keeps the initial picker blank until an explicit choice", async () => {
    await mountAccountApp();
    expect(terminalPaths()).toHaveLength(0);
    expect(postSelectPaths()).toHaveLength(0);
    expect(stateGetCount()).toBe(0);
  });

  it("names the context trigger by its button label, with no ignored aria-label on the inner span", async () => {
    await mountAccountApp();
    const trigger = screen.getByRole("button", { name: /Change workspace context/i });
    const label = screen.getByTestId("remote-context-label");
    expect(trigger).toContainElement(label);
    expect(label).not.toHaveAttribute("aria-label");
    expect(screen.queryByLabelText("Current desktop context")).toBeNull();
  });

  it("follows the desktop active session inside a freshly chosen worktree, not the first row", async () => {
    armState(freshActiveContext("main"));
    const normalized = normalizeRemoteWorkspaceState(stateBody);
    expect(normalized.context.workspaceId).toBe("ws-ferryx");
    expect(normalized.context.worktreeSlug).toBe("main");
    expect(normalized.context.activeTerminal?.sessionId).toBe(SID_DESKTOP);
    expect(normalized.context.activeTabId).toBe("tab-desktop-active");
    expect(normalized.context.daemonEpoch).toBe(EPOCH);
    await mountAccountApp();
    expect(stateGetCount()).toBe(0);

    await pickWorktree();

    try {
      await waitFor(() => {
        expect(stateGetCount()).toBeGreaterThanOrEqual(1);
      });
      await waitFor(() => {
        expect(terminalPaths().some((entry) => entry.includes(SID_DESKTOP))).toBe(true);
      });
    } catch {
      const rows = [SID_FIRST, SID_SECOND, SID_DESKTOP]
        .map((sid) => {
          const row = sessionRow(sid);
          return `${sid}=${row ? (marked(row) ? "marked" : "row") : "absent"}`;
        })
        .join(" ");
      throw new Error(
        `positive attach missing: stateReads=${stateGetCount()} dials=${JSON.stringify(openedSocketPaths)} rows=[${rows}] timeline=${JSON.stringify(timeline)}`,
      );
    }

    expect(postSelectPaths()).toHaveLength(0);
    expect(stateGetCount()).toBeGreaterThanOrEqual(1);

    expect(marked(sessionRow(SID_DESKTOP))).toBe(true);
    expect(marked(sessionRow(SID_FIRST))).toBe(false);
  });

  it("never replaces an explicitly chosen session with the desktop active one", async () => {
    armState(freshActiveContext("main"));
    await mountAccountApp();
    await pickSession(SID_SECOND);
    await waitFor(() => {
      expect(terminalPaths().some((entry) => entry.includes(SID_SECOND))).toBe(true);
    });
    await waitFor(() => {
      expect(marked(sessionRow(SID_SECOND))).toBe(true);
    });

    expect(terminalPaths().some((entry) => entry.includes(SID_DESKTOP))).toBe(false);
    expect(postSelectPaths()).toHaveLength(0);
    expect(marked(sessionRow(SID_DESKTOP))).toBe(false);
  });

  it("fences an active context whose worktree is null against the chosen worktree", async () => {
    armState(freshActiveContext(null));
    deferStateResponse = true;
    await mountAccountApp();
    await pickWorktree();

    await waitFor(() => {
      expect(stateDeferreds.length).toBeGreaterThanOrEqual(1);
    });
    const sessionsBefore = sessionsGetCount();
    await act(async () => {
      for (const deferred of stateDeferreds.splice(0)) deferred.resolve(respond(stateBody));
    });
    // act flush guarantees the deferred read was consumed; a valid context whose
    // worktree is exactly null must be fenced before it is ever applied. The follow path
    // may spend one validation read on /api/v1/sessions, but it must reject the row.
    expect(normalizeRemoteWorkspaceState(stateBody).context.worktreeSlug).toBeNull();
    expect(sessionsGetCount()).toBeLessThanOrEqual(sessionsBefore + 1);
    expect(stateGetCount()).toBeGreaterThanOrEqual(1);

    await waitFor(() => {
      expect(marked(sessionRow(SID_DESKTOP))).toBe(false);
    });
    expect(terminalPaths().some((entry) => entry.includes(SID_DESKTOP))).toBe(false);
    expect(postSelectPaths()).toHaveLength(0);
  });

  it("follows the desktop active session when the desktop context and the choice are both the repository root", async () => {
    armState({
      activeContext: {
        workspaceId: "ws-ferryx",
        worktreeSlug: null,
        worktreeLabel: "main",
        sessionId: SID_DESKTOP,
        tabId: "tab-desktop-active",
        terminalTabs: [
          { id: "tab-desktop-active", label: "desktop tab", sessionId: SID_DESKTOP },
        ],
      },
      daemonEpoch: EPOCH,
    });
    worktreeIdentitySlug = null;
    sessionsPayload = [
      session(SID_FIRST, "first shell", { worktree: null }),
      session(SID_SECOND, "second shell", { worktree: null }),
      session(SID_DESKTOP, "desktop active shell", { worktree: null }),
    ];
    await mountAccountApp();
    const normalized = normalizeRemoteWorkspaceState(stateBody);
    expect(normalized.context.workspaceId).toBe("ws-ferryx");
    expect(normalized.context.worktreeSlug).toBeNull();
    expect(normalized.context.activeTerminal?.sessionId).toBe(SID_DESKTOP);
    expect(normalized.context.daemonEpoch).toBe(EPOCH);

    await pickWorktree();

    await waitFor(() => {
      expect(stateGetCount()).toBeGreaterThanOrEqual(1);
    });
    await waitFor(() => {
      expect(terminalPaths().some((entry) => entry.includes(SID_DESKTOP))).toBe(true);
    });
    expect(marked(sessionRow(SID_DESKTOP))).toBe(true);
    expect(marked(sessionRow(SID_FIRST))).toBe(false);
    expect(postSelectPaths()).toHaveLength(0);
  });

  it("re-reads the desktop context after a same-machine inventory event", async () => {
    armState(freshActiveContext("main"));
    await mountAccountApp();
    await pickWorktree();

    await waitFor(() => {
      expect(terminalPaths().some((entry) => entry.includes(SID_DESKTOP))).toBe(true);
    });
    const baseline = stateGetCount();
    expect(baseline).toBeGreaterThanOrEqual(1);

    const socket = await eventsSocket();
    await act(async () => {
      socket.onmessage?.({ data: inventoryBoundary() });
    });

    await waitFor(() => {
      expect(stateGetCount()).toBeGreaterThan(baseline);
    });
    expect(postSelectPaths()).toHaveLength(0);
  });

  it("ui-workspace-wiring-r22-1: following the desktop keeps the active tab keyed by session id, so the chat still finds its pane", async () => {
    armState(freshActiveContext("main"));
    // The desktop answer is held until the pick has fully landed, so nothing refreshes after it.
    deferStateResponse = true;
    await mountAccountApp();
    await pickWorktree();
    await waitFor(() => {
      expect(stateDeferreds.length).toBeGreaterThanOrEqual(1);
    });
    await waitFor(() => {
      expect(terminalPaths().length).toBeGreaterThan(0);
    });
    expect(terminalPaths().some((entry) => entry.includes(SID_DESKTOP))).toBe(false);
    fireEvent.click(screen.getByTestId("remote-view-mode-chat"));
    await act(async () => {
      await new Promise<void>((done) => setTimeout(done, 0));
    });

    deferStateResponse = false;
    await act(async () => {
      for (const deferred of stateDeferreds.splice(0)) deferred.resolve(respond(stateBody));
    });
    // The desktop answer is applied in the same update that moves the active terminal to its session.
    await waitFor(() => {
      expect(screen.getByTestId("mobile-chat-header")).toHaveTextContent("desktop active shell");
    });
  });
});

describe("always-follow desktop focus", () => {
  function focusOn(sessionId: string) {
    return {
      activeContext: {
        workspaceId: "ws-ferryx",
        worktreeSlug: "main",
        worktreeLabel: "main",
        sessionId,
        tabId: `tab-${sessionId}`,
        terminalTabs: [{ id: `tab-${sessionId}`, label: "tab", sessionId }],
      },
      daemonEpoch: EPOCH,
    };
  }
  function focusChanged() {
    return JSON.stringify({
      type: "desktopSelectionChanged",
      sequence: "9100",
      revision: "9100",
      workspaceId: "ws-ferryx",
      sessionId: SID_DESKTOP,
      payload: { workspaceId: "ws-ferryx", worktreeSlug: "main" },
    });
  }

  it.each([[false, 200], [true, 200], [false, 503], [true, 503], [false, "pending"]] as const)("keeps the exact restored session and follows the first desktop change (retry: %s, baseline: %s)", async (retry, baselineStatus) => {
    let available = !retry;
    let sawRefusal!: () => void;
    const refused = new Promise<void>((resolve) => { sawRefusal = resolve; });
    let sawStateRequest!: () => void;
    const stateRequested = new Promise<void>((resolve) => { sawStateRequest = resolve; });
    const createConnection = accountSessionModule.createAccountConnection;
    const connections = vi.spyOn(accountSessionModule, "createAccountConnection").mockImplementation((params) =>
      createConnection({ ...params, httpTransport: { ...params.httpTransport, fetchLike: (path, init) => {
        // Discovery succeeds. Only the acquired connection's exact-session lookup is unavailable.
        if (!available && path === "/api/v1/sessions") return Promise.resolve(respond(null, 503));
        if (deferStateResponse && path === "/api/v1/workspace/state") sawStateRequest();
        return params.httpTransport.fetchLike(path, init);
      } } }));
    vi.spyOn(console, "warn").mockImplementation((message) => { if (message === "Selection failed") sawRefusal(); });
    vi.spyOn(accountSessionModule, "getAccountContinuity").mockResolvedValue({
      machineId: MACHINE_ID, workspaceId: "ws-ferryx", worktreeSlug: "main",
      sessionId: SID_SECOND, revision: 4, updatedAt: 1,
    });
    armState(focusOn(SID_FIRST));
    deferStateResponse = !retry;
    await mountAccountApp();
    if (retry) {
      await act(async () => { await refused; });
      expect(accountSessionModule.getAccountPreferredSessionId(window.location.origin, MACHINE_ID, "ws-ferryx", "main")).toBeNull();
      deferStateResponse = true;
      available = true;
      await act(async () => { window.dispatchEvent(new Event("online")); });
    }
    await waitFor(() => expect(hasRemoteWorkspaceHeader()).toBe(true));
    openRemoteTerminalView();
    await waitFor(() => expect(marked(sessionRow(SID_SECOND))).toBe(true));
    const socket = await eventsSocket();
    await stateRequested;
    const baseline = stateBody;
    const pendingReads = stateDeferreds.splice(0);
    expect(pendingReads.length).toBeGreaterThan(0);
    deferStateResponse = false;
    if (baselineStatus !== "pending") {
      await act(async () => { for (const pending of pendingReads) pending.resolve(respond(baseline, baselineStatus)); });
    }
    expect(marked(sessionRow(SID_SECOND))).toBe(true);
    expect(terminalPaths().some((path) => path.includes(SID_FIRST))).toBe(false);
    armState(focusOn(SID_DESKTOP));
    await act(async () => { socket.onmessage?.({ data: focusChanged() }); });
    expect(marked(sessionRow(SID_DESKTOP))).toBe(true);
    if (baselineStatus === "pending") {
      // The old focus arrives only after the new focus was actually applied to the phone.
      await act(async () => { for (const pending of pendingReads) pending.resolve(respond(baseline)); });
      expect(marked(sessionRow(SID_DESKTOP))).toBe(true);
      expect(terminalPaths().some((path) => path.includes(SID_FIRST))).toBe(false);
    }
    expect(connections).toHaveBeenCalledTimes(1);
    expect(postSelectPaths()).toHaveLength(0);
  });

  it.each(["unchanged", "changed while offline", "failed apply"] as const)("reconciles desktop focus when replacing the same machine tunnel: %s", async (scenario) => {
    vi.spyOn(accountSessionModule, "getAccountContinuity").mockResolvedValue({
      machineId: MACHINE_ID, workspaceId: "ws-ferryx", worktreeSlug: "main",
      sessionId: SID_SECOND, revision: 4, updatedAt: 1,
    });
    let firstClosed = false;
    let connections = 0;
    let followListings = 0;
    let rejectApply = false;
    let sawFailedApply!: () => void;
    const failedApply = new Promise<void>((resolve) => { sawFailedApply = resolve; });
    let initialRead!: () => void;
    let replacementRead!: () => void;
    const initialRequested = new Promise<void>((resolve) => { initialRead = resolve; });
    const replacementRequested = new Promise<void>((resolve) => { replacementRead = resolve; });
    const create = accountSessionModule.createAccountConnection;
    vi.spyOn(accountSessionModule, "createAccountConnection").mockImplementation((params) => {
      const first = ++connections === 1;
      return create({ ...params, httpTransport: {
        ...params.httpTransport,
        get isClosed() { return (first && firstClosed) || params.httpTransport.isClosed === true; },
        fetchLike(path, init) {
          if (path === "/api/v1/workspace/state") (first ? initialRead : replacementRead)();
          // The first listing validates the focus event; the next one applies the exact selection.
          if (first && rejectApply && path === "/api/v1/sessions" && ++followListings === 2) {
            sawFailedApply();
            return Promise.resolve(respond(null, 503));
          }
          return params.httpTransport.fetchLike(path, init);
        },
      } });
    });
    armState(focusOn(SID_FIRST));
    deferStateResponse = true;
    await mountAccountApp();
    await waitFor(() => expect(hasRemoteWorkspaceHeader()).toBe(true));
    openRemoteTerminalView();
    await initialRequested;
    await act(async () => {
      deferStateResponse = false;
      for (const pending of stateDeferreds.splice(0)) pending.resolve(respond(stateBody));
    });
    expect(marked(sessionRow(SID_SECOND))).toBe(true);

    if (scenario === "failed apply") {
      const socket = await eventsSocket();
      armState(focusOn(SID_DESKTOP));
      rejectApply = true;
      await act(async () => { socket.onmessage?.({ data: focusChanged() }); });
      await failedApply;
      rejectApply = false;
      expect(accountSessionModule.getAccountPreferredSessionId(window.location.origin, MACHINE_ID, "ws-ferryx", "main")).toBe(SID_SECOND);
    }
    firstClosed = true;
    const changed = scenario !== "unchanged";
    armState(focusOn(changed ? SID_DESKTOP : SID_FIRST));
    deferStateResponse = true;
    await act(async () => { window.dispatchEvent(new Event("online")); });
    await replacementRequested;
    await act(async () => {
      deferStateResponse = false;
      for (const pending of stateDeferreds.splice(0)) pending.resolve(respond(stateBody));
    });
    expect(connections).toBe(2);
    expect(marked(sessionRow(changed ? SID_DESKTOP : SID_SECOND))).toBe(true);
    expect(accountSessionModule.getAccountPreferredSessionId(window.location.origin, MACHINE_ID, "ws-ferryx", "main"))
      .toBe(changed ? SID_DESKTOP : SID_SECOND);
    expect(terminalPaths().some((path) => path.includes(SID_FIRST))).toBe(false);
    expect(postSelectPaths()).toHaveLength(0);
  });

  it("replaces a manual pick when the desktop publishes a new focus, without selecting desktop focus", async () => {
    armState(focusOn(SID_FIRST));
    await mountAccountApp();
    await pickSession(SID_SECOND);
    await waitFor(() => {
      expect(terminalPaths().some((entry) => entry.includes(SID_SECOND))).toBe(true);
    });
    // The focus the manual pick connected under is only a baseline: it never overrides the pick.
    expect(terminalPaths().some((entry) => entry.includes(SID_DESKTOP))).toBe(false);

    armState(focusOn(SID_DESKTOP));
    const socket = await eventsSocket();
    await act(async () => {
      socket.onmessage?.({ data: focusChanged() });
    });

    await waitFor(() => {
      expect(terminalPaths().some((entry) => entry.includes(SID_DESKTOP))).toBe(true);
    });
    await waitFor(() => {
      expect(marked(sessionRow(SID_DESKTOP))).toBe(true);
    });
    expect(postSelectPaths()).toHaveLength(0);
  });

  it("remembers the pane of a worktree whose machine lists its sessions only in part", async () => {
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    sessionsPayload = [];
    sessionsCompleteness = "partial";
    await mountAccountApp();
    accountSessionModule.setAccountPreferredSessionId(window.location.origin, MACHINE_ID, "ws-ferryx", "main", SID_SECOND);
    await selectWorktreeRow();
    // Not inside act: the selection is issued by a render, which act holds back until it ends.
    await waitFor(() => {
      expect(warn).toHaveBeenCalledWith("Selection failed", expect.objectContaining({ code: "INVENTORY_INCOMPLETE" }));
    });
    expect(accountSessionModule.getAccountPreferredSessionId(window.location.origin, MACHINE_ID, "ws-ferryx", "main")).toBe(SID_SECOND);
  });

  it("keeps the chat someone is using when the desktop publishes a new focus", async () => {
    armState(focusOn(SID_FIRST));
    await mountAccountApp();
    await pickSession(SID_SECOND);
    fireEvent.click(screen.getByTestId("remote-view-mode-chat"));
    fireEvent.pointerDown(document.body);

    armState(focusOn(SID_DESKTOP));
    const socket = await eventsSocket();
    const reads = sessionsGetCount();
    await act(async () => {
      socket.onmessage?.({ data: focusChanged() });
    });

    await waitFor(() => expect(sessionsGetCount()).toBeGreaterThan(reads));
    await act(async () => {});
    expect(marked(sessionRow(SID_SECOND))).toBe(true);
    expect(marked(sessionRow(SID_DESKTOP))).toBe(false);
  });

  it("does not follow a desktop session the machine inventory cannot confirm", async () => {
    armState(focusOn(SID_FIRST));
    await mountAccountApp();
    await pickSession(SID_SECOND);
    await waitFor(() => {
      expect(terminalPaths().some((entry) => entry.includes(SID_SECOND))).toBe(true);
    });

    armState(focusOn("dddddddd-dddd-4ddd-8ddd-dddddddddddd"));
    const reads = sessionsGetCount();
    const socket = await eventsSocket();
    await act(async () => {
      socket.onmessage?.({ data: focusChanged() });
    });

    await waitFor(() => {
      expect(sessionsGetCount()).toBeGreaterThan(reads);
    });
    expect(terminalPaths().every((entry) => !entry.includes("dddddddd"))).toBe(true);
    expect(marked(sessionRow(SID_SECOND))).toBe(true);
    expect(postSelectPaths()).toHaveLength(0);
  });

  it("follows the desktop to the last session when its focus moves twice at once", async () => {
    armState(focusOn(SID_SECOND));
    await mountAccountApp();
    await pickSession(SID_FIRST);
    await waitFor(() => expect(terminalPaths().some((entry) => entry.includes(SID_FIRST))).toBe(true));
    const socket = await eventsSocket();
    let reads = 0;
    let release!: () => void;
    const held = new Promise<void>((resolve) => { release = resolve; });
    sessionsRead = () => { reads += 1; return reads > 1 ? held : undefined; };

    armState(focusOn(SID_DESKTOP));
    await act(async () => { socket.onmessage?.({ data: focusChanged() }); });
    // The first read belongs to the follow; the selection it makes and the list wait for theirs.
    await waitFor(() => expect(reads).toBe(3));
    armState(focusOn(SID_SECOND));
    await act(async () => { socket.onmessage?.({ data: focusChanged().replace(/9100/g, "9101") }); });
    await waitFor(() => expect(reads).toBeGreaterThan(3));
    const before = terminalPaths().length;
    await act(async () => { release(); });

    await waitFor(() => expect(terminalPaths().slice(before).some((entry) => entry.includes(SID_SECOND))).toBe(true));
  });

  it.each(["a focus that still waited", "the focus that was being followed"])("keeps the worktree a person taps against %s", async (owed) => {
    const other = { worktree: { wsId: "ws-ferryx", slug: "feat-other" } };
    sessionsPayload = [session(SID_FIRST, "first shell"), session(SID_SECOND, "second shell", other), session(SID_DESKTOP, "desktop shell", other)];
    const focusElsewhere = (sessionId: string) => ({
      activeContext: { ...focusOn(sessionId).activeContext, worktreeSlug: "feat-other", worktreeLabel: "feat-other" }, daemonEpoch: EPOCH,
    });
    armState(focusElsewhere(SID_SECOND));
    await mountAccountApp();
    await pickSession(SID_FIRST);
    await waitFor(() => expect(terminalPaths().some((entry) => entry.includes(SID_FIRST))).toBe(true));
    const socket = await eventsSocket();
    let reads = 0;
    let release!: () => void;
    const held = new Promise<void>((resolve) => { release = resolve; });
    // What a later focus reads is answered, so that it waits for the selection and not for an answer.
    sessionsRead = () => { reads += 1; return reads === 2 || reads === 3 ? held : undefined; };
    armState(focusElsewhere(SID_DESKTOP));
    await act(async () => { socket.onmessage?.({ data: focusChanged() }); });
    await waitFor(() => expect(reads).toBe(3));
    if (owed === "a focus that still waited") {
      armState(focusElsewhere(SID_SECOND));
      await act(async () => { socket.onmessage?.({ data: focusChanged().replace(/9100/g, "9101") }); });
      await waitFor(() => expect(reads).toBeGreaterThan(3));
      await act(async () => {});
    }

    await selectWorktreeRow();
    await act(async () => { release(); });
    await waitFor(() => expect(marked(sessionRow(SID_FIRST))).toBe(true));
    const states = stateGetCount();
    await act(async () => { socket.onmessage?.({ data: focusChanged().replace(/9100/g, "9102") }); });
    await waitFor(() => expect(stateGetCount()).toBeGreaterThan(states));
    await act(async () => {});

    expect(marked(sessionRow(SID_FIRST))).toBe(true);
    const dialled = terminalPaths().length;
    // The next change is newer than the tap.
    const next = owed === "a focus that still waited" ? SID_DESKTOP : SID_SECOND;
    armState(focusElsewhere(next));
    await act(async () => { socket.onmessage?.({ data: focusChanged().replace(/9100/g, "9103") }); });
    await waitFor(() => expect(terminalPaths().slice(dialled).some((entry) => entry.includes(next))).toBe(true));
  });

  it("opens the worktree a phone taps while it follows the desktop", async () => {
    vi.stubGlobal("matchMedia", (query: string) => ({
      matches: false, media: query, onchange: null, addEventListener() {}, removeEventListener() {}, dispatchEvent: () => false,
    }));
    armState(focusOn(SID_SECOND));
    storeAccountSessionToken(TOKEN, window.location.origin);
    render(<RemoteApp />);
    fireEvent.click(await findSidebarRow("ws-ferryx", "main"));
    const socket = await eventsSocket();
    await waitFor(() => expect(getAccountLastSelectedTarget(window.location.origin)).toMatchObject({ worktreeSlug: "main" }));
    fireEvent.click(await screen.findByTestId("mobile-session-back"));
    await screen.findByTestId("mobile-home");
    await waitFor(async () => expect(await findSidebarRow("ws-ferryx", "main")).toBeEnabled());
    clearAccountLastSelectedTarget(window.location.origin);
    let reads = 0;
    sessionsRead = () => { reads += 1; return reads > 1 ? new Promise<void>(() => {}) : undefined; };
    armState(focusOn(SID_DESKTOP));
    await act(async () => { socket.onmessage?.({ data: focusChanged() }); });
    await waitFor(() => expect(reads).toBe(3));

    const row = await findSidebarRow("ws-ferryx", "main");
    await act(async () => { fireEvent.click(row); });

    expect(screen.getByTestId("phone-session-screen")).toBeTruthy();
    expect(getAccountLastSelectedTarget(window.location.origin)).toMatchObject({ worktreeSlug: "main" });
  });

  it("opens the session a phone taps while it follows the desktop", async () => {
    vi.stubGlobal("matchMedia", (query: string) => ({
      matches: false, media: query, onchange: null, addEventListener() {}, removeEventListener() {}, dispatchEvent: () => false,
    }));
    sessionsPayload = [session(SID_FIRST, "first shell"), session(SID_SECOND, "second shell"), session(SID_DESKTOP, "desktop shell")];
    armState(focusOn(SID_SECOND));
    storeAccountSessionToken(TOKEN, window.location.origin);
    render(<RemoteApp />);
    fireEvent.click(await findSidebarRow("ws-ferryx", "main"));
    const socket = await eventsSocket();
    await waitFor(() => expect(getAccountLastSelectedTarget(window.location.origin)).toMatchObject({ worktreeSlug: "main" }));
    await waitFor(() => expect(screen.getByTestId("mobile-topbar-session-switcher")).toBeEnabled());
    let reads = 0;
    let release!: () => void;
    const held = new Promise<void>((resolve) => { release = resolve; });
    sessionsRead = () => { reads += 1; return reads === 2 || reads === 3 ? held : undefined; };
    armState(focusOn(SID_DESKTOP));
    await act(async () => { socket.onmessage?.({ data: focusChanged() }); });
    await waitFor(() => expect(reads).toBe(3));
    const before = terminalPaths().length;

    fireEvent.click(screen.getByTestId("mobile-topbar-session-switcher"));
    const sheet = await screen.findByTestId("mobile-session-switcher-sheet");
    const row = within(sheet).getAllByRole("button").find((button) =>
      button.dataset.testid?.startsWith("session-switcher-tab-") && button.textContent?.includes("second shell"));
    expect(row).toBeEnabled();
    await act(async () => { fireEvent.click(row!); });
    await act(async () => { release(); });

    await waitFor(() => expect(terminalPaths().slice(before).some((entry) => entry.includes(SID_SECOND))).toBe(true));
    await act(async () => {});
    expect(terminalPaths().at(-1)).toContain(SID_SECOND);
  });

  it("preserves Terminal mode across worktree focus changes while following the desktop", async () => {
    const SID_OTHER_WT = "eeeeeeee-eeee-4eee-8eee-eeeeeeeeeee5";
    sessionsPayload = [
      session(SID_FIRST, "first shell"),
      session(SID_SECOND, "second shell"),
      session(SID_OTHER_WT, "other worktree shell", { worktree: { wsId: "ws-ferryx", slug: "feat-other" } }),
    ];
    armState(focusOn(SID_FIRST));
    await mountAccountApp();
    await pickSession(SID_SECOND);
    await waitFor(() => {
      expect(terminalPaths().some((entry) => entry.includes(SID_SECOND))).toBe(true);
    });
    openRemoteTerminalView();
    expect(screen.getByTestId("remote-view-mode-terminal")).toHaveAttribute("aria-pressed", "true");

    armState({
      activeContext: {
        workspaceId: "ws-ferryx",
        worktreeSlug: "feat-other",
        worktreeLabel: "feat-other",
        sessionId: SID_OTHER_WT,
        tabId: `tab-${SID_OTHER_WT}`,
        terminalTabs: [{ id: `tab-${SID_OTHER_WT}`, label: "other worktree shell", sessionId: SID_OTHER_WT }],
      },
      daemonEpoch: EPOCH,
    });
    const socket = await eventsSocket();
    await act(async () => {
      socket.onmessage?.({
        data: JSON.stringify({
          type: "desktopSelectionChanged",
          sequence: "9200",
          revision: "9200",
          workspaceId: "ws-ferryx",
          sessionId: SID_OTHER_WT,
          payload: { workspaceId: "ws-ferryx", worktreeSlug: "feat-other" },
        }),
      });
    });

    await waitFor(() => {
      expect(terminalPaths().some((entry) => entry.includes(SID_OTHER_WT))).toBe(true);
    });
    expect(screen.getByTestId("remote-view-mode-terminal")).toHaveAttribute("aria-pressed", "true");
    expect(screen.getByTestId("remote-view-mode-chat")).toHaveAttribute("aria-pressed", "false");
  });
});
