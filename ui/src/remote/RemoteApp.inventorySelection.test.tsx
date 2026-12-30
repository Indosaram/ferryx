import { openRemoteChatView, openRemoteSessionSwitcher, openRemoteTerminalView, hasRemoteWorkspaceHeader } from "./testOpenTerminal";
import { describe, it, expect, beforeEach, afterEach, onTestFinished, vi } from "vitest";
import { findSidebarRow, SIDEBAR_PATH, sidebarBody } from "./remoteSidebarTestUtils";
import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { RemoteApp } from "./RemoteApp";
import { openWorkspacePicker } from "./home/phoneHomeTestUtils";
import { clearStoredAccountSessionToken, storeAccountSessionToken } from "./accountSession";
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
  TunnelWebSocket,
} from "./attachTunnel";
import { remoteHostStore } from "../state/remoteHostStore";
import { referenceDrafts } from "./chat/referenceDraft";
import { referenceQueues } from "./chat/referenceQueue";
import { referenceFollowUps } from "./chat/referenceFollowUp";
import { referenceChatRoute } from "./chat/referenceTypes";
import { REMOTE_DESKTOP_SIDEBAR_QUERY } from "./RemoteSessionList";

const MACHINE_ID = "mach-parity-1";
const OTHER_MACHINE_ID = "mach-other-9";
const EPOCH = "101";
const SID_FIRST = "s-1a-alpha";
const SID_SECOND = "s-1b-beta";
/** When set, the machine advertises a desktop-local snapshot and answers the scoped query with it. */
let desktopScopedProjects: Array<{ workspaceId: string; availability: string }> | null = null;
/** Worktrees of ws-ferryx the desktop publishes besides main (a second row to open). */
let extraSidebarSlugs: string[] = [];
/** Extra tunnel answers by exact path, for what only a host that restores panes serves. */
const hostAnswers = new Map<string, () => TunnelResponse | Promise<TunnelResponse>>();

type SessionRow = {
  workspaceId: string;
  worktree: { wsId: string; slug: string } | null;
  target: { machineId: string; sessionId: string; daemonEpoch: string };
  sessionId: string;
  running: boolean;
  title: string;
  agentType?: string;
  continuity?: { state: "none" | "restoring" | "restored" | "failed"; owned: boolean; reason?: string; recoveredFrom?: string };
};

type SessionsPayload = { revision: string; completeness: string; sessions: SessionRow[] };

function session(sessionId: string, title: string, overrides: Partial<SessionRow> = {}): SessionRow {
  return {
    workspaceId: "ws-ferryx",
    worktree: { wsId: "ws-ferryx", slug: "main" },
    target: { machineId: MACHINE_ID, sessionId, daemonEpoch: EPOCH },
    sessionId,
    running: true,
    title,
    ...overrides,
  };
}

function payload(rows: SessionRow[], completeness = "complete"): SessionsPayload {
  return { revision: String(rows.length + 1), completeness, sessions: rows };
}

function encode(value: unknown): Uint8Array {
  return new TextEncoder().encode(JSON.stringify(value));
}

function respond(value: unknown, status = 200): TunnelResponse {
  return { status, headers: { "content-type": "application/json" }, body: encode(value) };
}

function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (reason: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

function rect(width: number, height: number): DOMRect {
  return {
    x: 0,
    y: 0,
    width,
    height,
    top: 0,
    right: width,
    bottom: height,
    left: 0,
    toJSON: () => ({}),
  } as DOMRect;
}

class RecordingSocket implements TunnelWebSocket {
  static readonly CONNECTING = 0;
  static readonly OPEN = 1;
  static readonly CLOSING = 2;
  static readonly CLOSED = 3;
  sent: (string | Uint8Array)[] = [];
  readyState = 1;
  binaryType = "arraybuffer";
  onopen: ((event: Event) => void) | null = null;
  private messageHandler: ((event: TunnelMessageEvent) => void) | null = null;
  onMessageReady?: () => void;
  get onmessage() { return this.messageHandler; }
  set onmessage(handler: ((event: TunnelMessageEvent) => void) | null) {
    this.messageHandler = handler;
    if (handler) this.onMessageReady?.();
  }
  onerror: ((event: TunnelErrorEvent) => void) | null = null;
  onclose: ((event: TunnelCloseEvent) => void) | null = null;

  constructor(readonly path: string) {}

  send(data: Uint8Array | string) {
    this.sent.push(data);
  }

  close() {
    this.readyState = 3;
  }
}

type PendingSessionsQuery = {
  arrived: Promise<void>;
  completed: Promise<void>;
  answer: (body: SessionsPayload) => void;
};

type Harness = {
  openedSocketPaths: string[];
  timeline: () => string;
  terminalPaths: () => string[];
  sessionsQueryCount: () => number;
  postPaths: () => string[];
  sessionCreatePosts: () => string[];
  setSessions: (rows: SessionRow[], completeness?: string) => void;
  expectSessionsQuery: () => PendingSessionsQuery;
  publishInventoryEvent: (body: unknown) => void;
};

async function mountAccountHarness(initial: SessionRow[], chat?: {
  readonly request: (path: string) => Promise<Response> | undefined;
  readonly terminalReady: (socket: RecordingSocket) => void;
}): Promise<Harness> {
  storeAccountSessionToken("parity-account-token", window.location.origin);

  let currentPayload = payload(initial);
  let sessionsQueries = 0;
  const openedSocketPaths: string[] = [];
  const eventSockets: RecordingSocket[] = [];
  let armed: { slot: { arrival: ReturnType<typeof deferred<void>>; completion: ReturnType<typeof deferred<TunnelResponse>> } } | null = null;
  const timeline: string[] = [];

  vi.stubGlobal(
    "fetch",
    vi.fn(async (input: RequestInfo | URL) => {
      const url = typeof input === "string" ? input : input.toString();
      const chatResponse = chat?.request(url);
      if (chatResponse) return chatResponse;
      if (url.endsWith("/api/account/v1/machines")) {
        return new Response(
          JSON.stringify([
            {
              machineRecordId: "rec-parity-1",
              machineId: MACHINE_ID,
              displayName: "Parity Mac",
              publicKey: "pk",
              attachPublicKey: "apk",
              relayOrigin: window.location.origin,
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
            machineId: MACHINE_ID,
            relayOrigin: window.location.origin,
            pairingToken: "pairing-token",
            machineAttachPublicKey: "machine-attach-key",
            grantScope: "machine",
            expiresAt: Date.now() + 600_000,
          }),
          { status: 200 },
        );
      }
      if (url.endsWith("/api/v1/attach/session")) {
        return new Response(JSON.stringify({ sessionId: "alloc-1" }), { status: 200 });
      }
      return new Response("Not Found", { status: 404 });
    }),
  );

  vi.stubGlobal("WebSocket", RecordingSocket);

  vi.spyOn(accountAttachModule, "getOrCreateAttachKey").mockResolvedValue({
    publicKey: "initiator-pk",
    privateKey: "initiator-sk",
  });

  const fetchLike = vi.fn(async (path: string, init?: FetchLikeInit): Promise<TunnelResponse> => {
    timeline.push(`${init?.method ?? "GET"} ${path}`);
    const chatResponse = chat?.request(path);
    if (chatResponse) {
      const response = await chatResponse;
      return respond(await response.json(), response.status);
    }
    if (path.startsWith("/api/v1/pair/exchange")) {
      return respond({
        token: "tunnel-device-token",
        device: { id: "dev-1", name: "Phone" },
        machineId: MACHINE_ID,
        displayName: "Parity Mac",
      });
    }
    const hostAnswer = hostAnswers.get(path);
    if (hostAnswer) return hostAnswer();
    if (path === SIDEBAR_PATH) {
      const workspaces = desktopScopedProjects?.map((project) => project.workspaceId) ?? ["ws-ferryx"];
      return respond(JSON.parse(sidebarBody([
        ...workspaces.map((workspaceId) => ({ workspaceId, slug: "main" })),
        ...extraSidebarSlugs.map((slug) => ({ workspaceId: "ws-ferryx", slug })),
      ])));
    }
    if (path === "/api/v1/workspace/projects") {
      if (desktopScopedProjects) return respond({ revision: "1", completeness: "complete", desktopLocalSnapshotExists: true, projects: [], unavailableWorkspaceIds: [] });
      return respond({
        revision: "1",
        completeness: "complete",
        projects: [{ workspaceId: "ws-ferryx", repoRoot: "/srv/ferryx", availability: "ready", revision: "1" }],
        unavailableWorkspaceIds: [],
      });
    }
    if (path === "/api/v1/workspace/projects?scope=desktopLocal" && desktopScopedProjects) {
      return respond({
        revision: "2", completeness: "complete", desktopLocalSnapshotExists: true,
        projects: desktopScopedProjects.map((project) => ({ ...project, repoRoot: `/srv/${project.workspaceId}`, revision: "2" })),
        unavailableWorkspaceIds: [],
      });
    }
    if (path.startsWith("/api/v1/workspace/worktrees?workspaceId=")) {
      return respond({
        revision: "1",
        worktrees: [
          {
            workspaceId: "ws-ferryx",
            identity: { wsId: "ws-ferryx", slug: "main" },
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
      if (init?.method === "POST") {
        return respond({ ...session("spawned-should-not-happen", "spawned") });
      }
      sessionsQueries += 1;
      if (armed) {
        const slot = armed.slot;
        armed = null;
        slot.arrival.resolve();
        timeline.push(`  (armed GET /api/v1/sessions deferred)`);
        return slot.completion.promise;
      }
      timeline.push(
        `  -> sessions completeness=${currentPayload.completeness} ids=[${currentPayload.sessions
          .map((row) => row.sessionId)
          .join(",")}]`,
      );
      return respond(currentPayload);
    }
    if (path.startsWith("/api/v1/workspace/state")) {
      return respond({ activeContext: { workspaceId: "ws-ferryx", worktreeSlug: "main" } });
    }
    if (path.startsWith("/api/v1/agent/")) {
      return respond({ messages: [] });
    }
    return { status: 404, headers: {}, body: new Uint8Array(0) };
  });

  const openWebSocket = vi.fn(async (path: string): Promise<TunnelWebSocket> => {
    openedSocketPaths.push(path);
    timeline.push(`WS ${path}`);
    const socket = new RecordingSocket(path);
    if (chat && path.startsWith("/api/v1/terminal/")) {
      socket.onMessageReady = () => chat.terminalReady(socket);
    }
    if (!path.startsWith("/api/v1/terminal/")) eventSockets.push(socket);
    return socket;
  });

  const transport: TunnelTransport = {
    fetchLike,
    openWebSocket,
    close: () => {},
  };

  vi.spyOn(accountSessionModule, "openTunnel").mockResolvedValue({ transport, close: () => {} });
  vi.spyOn(attachTunnelModule, "openAccountTunnel").mockResolvedValue({ transport, close: () => {} });

  if (chat) {
    const ready = r25State(() => screen.queryByTestId("phone-panel-start-session") !== null);
    render(<RemoteApp />);
    await ready;
  } else {
    render(<RemoteApp />);
    await waitFor(() => expect(screen.getByTestId("phone-panel-start-session")).toBeDefined());
  }

  return {
    openedSocketPaths,
    timeline: () => timeline.join("\n    "),
    terminalPaths: () => openedSocketPaths.filter((path) => path.startsWith("/api/v1/terminal/")),
    sessionsQueryCount: () => sessionsQueries,
    postPaths: () =>
      fetchLike.mock.calls
        .filter(([, init]) => init?.method === "POST")
        .map(([path]) => String(path)),
    sessionCreatePosts: () =>
      fetchLike.mock.calls
        .filter(([, init]) => init?.method === "POST")
        .map(([path]) => String(path))
        .filter((path) => path === "/api/v1/sessions"),
    setSessions: (rows, completeness = "complete") => {
      currentPayload = payload(rows, completeness);
    },
    expectSessionsQuery: () => {
      const arrival = deferred<void>();
      const completion = deferred<TunnelResponse>();
      armed = { slot: { arrival, completion } };
      return {
        arrived: arrival.promise,
        completed: completion.promise.then(() => undefined),
        answer: (body: SessionsPayload) => {
          timeline.push(
            `  (answered armed GET: completeness=${body.completeness} ids=[${body.sessions
              .map((row) => row.sessionId)
              .join(",")}])`,
          );
          completion.resolve(respond(body));
        },
      };
    },
    publishInventoryEvent: (body: unknown) => {
      const socket = eventSockets[eventSockets.length - 1];
      if (!socket) throw new Error("no events socket was opened");
      socket.onmessage?.({
        data: JSON.stringify({ sequence: "7", revision: "7", type: "inventoryInvalidated", reason: "change", payload: body }),
      });
    },
  };
}

async function openContextPicker(): Promise<void> {
  await ensureSessionRowsVisible();
}

/* Session rows live in the top bar's Sessions sheet for the attached worktree (the same list as
   the terminal tab strip, which a phone shows only beside the terminal), so the worktree row is
   selected first when nothing is attached yet. */
async function ensureSessionRowsVisible(): Promise<void> {
  if (screen.queryByRole("dialog", { name: "Sessions" })) return;
  if (!screen.queryByTestId("phone-session-screen")) {
    await openWorkspacePicker();
    const row = await findSidebarRow("ws-ferryx", "main");
    await act(async () => { fireEvent.click(row); });
  }
  await screen.findByTestId("phone-session-screen");
  // The phone offers the Sessions sheet once the worktree lists more than one session.
  await screen.findByTestId("mobile-topbar-session-switcher");
  await act(async () => { openRemoteSessionSwitcher(); });
  await screen.findByRole("dialog", { name: "Sessions" });
}

function terminalStripTabs(): HTMLElement[] {
  const sheet = screen.queryByRole("dialog", { name: "Sessions" });
  return sheet
    ? within(sheet).queryAllByRole("button").filter((element) => element.dataset.testid?.startsWith("session-switcher-tab-"))
    : [];
}

/* Every session the remote offers: the Sessions sheet rows of the attached worktree. */
function inventoryRowTexts(): string {
  return terminalStripTabs()
    .map((element) => `${element.dataset.testid ?? ""} ${element.textContent ?? ""}`)
    .join(" | ");
}

function sessionRow(needle: RegExp): HTMLElement | null {
  return terminalStripTabs().find((element) =>
    needle.test(`${element.dataset.testid ?? ""} ${element.textContent ?? ""}`)) ?? null;
}

/* Rows are identified by their session id suffix: the title is display data that can
   change or be replaced by "Terminal", the id cannot. */
const SID_SECOND_ROW = new RegExp(SID_SECOND.slice(0, 8));
/* An idle extra session for tests that otherwise list one: the phone offers its Sessions sheet only
   once a worktree lists more than one session. */
const SID_IDLE = "s-idle-0001";
const SID_FOREIGN_TEXT = "s-shared".slice(0, 8);

function awaitSignal<T>(promise: Promise<T>, description: string, timeoutMs = 2000): Promise<T> {
  return Promise.race([
    promise,
    new Promise<never>((_, reject) => {
      const timer = setTimeout(() => {
        reject(new Error(`Timed out after ${timeoutMs}ms waiting for ${description}`));
      }, timeoutMs);
      promise.finally(() => clearTimeout(timer));
    }),
  ]);
}

const r25Cleanups = new Set<() => void>();

/* R25 waits are event-driven and carry no wall-clock deadline of their own: a transition that
   never happens leaves the test pending until vitest's per-test timeout fails it, and afterEach
   disposes every still-armed observer. A private 2000ms race made load, not behavior, the
   failure signal. */
function r25State(matches: () => boolean): Promise<void> {
  return new Promise<void>((resolve) => {
    const observer = new MutationObserver(() => { if (matches()) finish(); });
    const dispose = () => {
      observer.disconnect();
      r25Cleanups.delete(dispose);
    };
    const finish = () => {
      dispose();
      resolve();
    };
    r25Cleanups.add(dispose);
    observer.observe(document.body, { subtree: true, childList: true, attributes: true, characterData: true });
    if (matches()) finish();
  });
}

function r25Signal<T>() {
  let publish: (value: T) => void = () => { throw new Error("R25 signal not initialized"); };
  const promise = new Promise<T>((resolve) => {
    const dispose = () => { r25Cleanups.delete(dispose); };
    r25Cleanups.add(dispose);
    publish = (value) => { dispose(); resolve(value); };
  });
  return { promise, resolve: (value: T) => publish(value) };
}

describe("RemoteApp machine inventory selection", () => {
  beforeEach(() => {
    clearStoredAccountSessionToken();
    localStorage.clear();
    remoteHostStore.reset();
    /* jsdom reports every rect as 0x0, which suppresses the terminal's own geometry
       measurement and therefore its socket. These are the same measurements the
       existing account-session suite supplies; the component still measures normally. */
    vi.spyOn(HTMLElement.prototype, "getBoundingClientRect").mockImplementation(function (this: HTMLElement) {
      if (this.hasAttribute("data-terminal-cell-measure")) return rect(10, 20);
      if (this.getAttribute("data-testid") === "remote-terminal-grid") return rect(800, 400);
      return rect(0, 0);
    });
  });

  afterEach(() => {
    cleanup();
    desktopScopedProjects = null;
    extraSidebarSlugs = [];
    hostAnswers.clear();
    for (const dispose of r25Cleanups) dispose();
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
    clearStoredAccountSessionToken();
    localStorage.clear();
    remoteHostStore.reset();
  });

  it.each([
    ["CONTINUITY_CONFLICT", 409, false],
    ["OTHER_CONFLICT", 409, true],
    ["CONTINUITY_UNSUPPORTED", 404, true],
    ["CONTINUITY_WRITE_FAILED", 503, true],
  ] as const)("keeps the attached phone after continuity publication fails with %s", async (code, status, shouldWarn) => {
    vi.spyOn(accountSessionModule, "getAccountContinuity").mockResolvedValue(null);
    const publication = deferred<accountSessionModule.AccountContinuityPointer>();
    const write = vi.spyOn(accountSessionModule, "putAccountContinuity").mockReturnValue(publication.promise);
    const warning = vi.spyOn(console, "warn").mockImplementation(() => {});
    const terminalReady = deferred<RecordingSocket>();
    // A second, idle session keeps the phone's Sessions sheet on offer (it needs more than one).
    const harness = await mountAccountHarness([session(SID_SECOND, "shell"), session(SID_IDLE, "idle-shell")], {
      request: () => undefined,
      terminalReady: (socket) => terminalReady.resolve(socket),
    });

    /* The worktree row only opens the worktree; the session itself still has to be attached from
       the strip, which is the path that renders the Session screen these assertions inspect. */
    await openContextPicker();
    const sessionTab = await waitFor(() => {
      const found = sessionRow(SID_SECOND_ROW);
      if (!found) throw new Error(`session row not rendered\n  timeline:\n    ${harness.timeline()}`);
      return found;
    });
    const selected = r25State(() => hasRemoteWorkspaceHeader());
    act(() => {
      fireEvent.click(sessionTab);
    });
    await selected;
    await act(async () => openRemoteTerminalView());
    const socket = await terminalReady.promise;
    await act(async () => socket.onmessage?.({ data: JSON.stringify({
      type: "attached", target: { machineId: MACHINE_ID, sessionId: SID_SECOND, daemonEpoch: EPOCH }, generation: "1",
    }) }));
    /* Two gestures, two publications: opening the worktree publishes the session it attached, and
       picking that session from the strip publishes the explicit choice. The one whose failure the
       assertions below inject is the last, and it must name the session this phone is attached to. */
    const publishedTargets = write.mock.calls.map((call) => call[3]);
    expect(publishedTargets.length).toBeGreaterThan(0);
    expect(publishedTargets[publishedTargets.length - 1]).toMatchObject({ machineId: MACHINE_ID, sessionId: SID_SECOND });
    const terminal = screen.getByTestId("remote-terminal-grid");
    const paths = [...harness.terminalPaths()];
    warning.mockClear();

    await act(async () => {
      publication.reject(new accountSessionModule.AccountSessionError(code, "fixture error", status));
    });

    // The attached terminal survives the failed publication untouched.
    expect(screen.getByTestId("remote-terminal-grid")).toBe(terminal);
    expect(socket.readyState).toBe(RecordingSocket.OPEN);
    expect(harness.terminalPaths()).toEqual(paths);
    expect(harness.sessionCreatePosts()).toEqual([]);
    if (shouldWarn) {
      expect(warning).toHaveBeenCalledWith(expect.any(String), expect.objectContaining({ code, status }));
    } else {
      expect(warning).not.toHaveBeenCalled();
    }

    // The account notice lives with the worktree list (the phone's Worktrees home or the context
    // drawer), so it is read there once the terminal has been checked: a conflict asks for a fresh
    // pick, an older server without continuity says nothing, any other failure says it wasn't saved.
    const conflictCopy = "Another device selected a newer session. Choose a session to publish fresh intent.";
    const unsavedCopy = "Couldn't save this selection to your account.";
    await openWorkspacePicker();
    if (code === "CONTINUITY_CONFLICT") {
      await waitFor(() => expect(screen.getByText(conflictCopy)).toBeInTheDocument());
    } else if (code === "CONTINUITY_UNSUPPORTED") {
      expect(screen.queryByText(conflictCopy)).toBeNull();
      expect(screen.queryByText(unsavedCopy)).toBeNull();
    } else {
      await waitFor(() => expect(screen.getByText(unsavedCopy)).toBeInTheDocument());
    }
  });

  it.each([
    ["done", "working", "claude", "claude", "matching"],
    ["working", "done", "claude", "claude", "matching"],
    ["done", "done", "claude", "codex", "matching"],
    ["done", "working", "claude", "codex", "machine"],
    ["done", "working", "claude", "codex", "session"],
    ["done", "working", "claude", "codex", "epoch"],
    ["done", "done", "claude", "claude", "none"],
  ] as const)("r25-ui-m1: %s snapshot to %s observation, %s to %s, %s target", async (snapshot, observed, initialAgent, nextAgent, control) => {
    const reads: string[] = [];
    let promptRead: ReturnType<typeof r25Signal<string>> | null = null;
    let historyRead: ReturnType<typeof r25Signal<string>> | null = null;
    let terminalRead: ReturnType<typeof r25Signal<RecordingSocket>> | null = null;
    const request = (path: string): Promise<Response> | undefined => {
      if (path.includes("/api/v1/capabilities")) return Promise.resolve(new Response(JSON.stringify({
        apiVersion: 1, machineId: MACHINE_ID, daemonEpoch: EPOCH, referenceOwnerId: "r25-owner", platform: "linux",
      })));
      if (!path.includes("/reference-chat/")) return undefined;
      reads.push(path);
      if (path.includes("/prompt")) {
        promptRead?.resolve(path);
        return Promise.resolve(new Response(JSON.stringify({ prompt: null, screenRevision: null })));
      }
      if (path.includes("/history")) {
        historyRead?.resolve(path);
        return Promise.resolve(new Response(JSON.stringify({
          source: "claude-transcript", availability: "native", turns: [], cursor: null,
          hasMore: false, generation: "r25-generation", unavailableReason: null,
        })));
      }
      return Promise.resolve(new Response(JSON.stringify({ files: [] })));
    };
    const harness = await mountAccountHarness([session(SID_SECOND, "native-agent", { agentType: initialAgent }), session(SID_IDLE, "idle-shell")], {
      request,
      terminalReady: (socket) => terminalRead?.resolve(socket),
    });
    const rowsReady = r25State(() => sessionRow(SID_SECOND_ROW) !== null);
    await ensureSessionRowsVisible();
    await rowsReady;
    const row = sessionRow(SID_SECOND_ROW);
    if (!row) throw new Error("Missing R25 native session row");
    const selected = r25State(() => screen.queryByTestId("chat-composer-textarea") !== null);
    promptRead = r25Signal<string>();
    historyRead = r25Signal<string>();
    await act(async () => { fireEvent.click(row); });
    await Promise.all([promptRead.promise, historyRead.promise]);
    await selected;
    const terminalReady = r25Signal<RecordingSocket>();
    terminalRead = terminalReady;
    await act(async () => { openRemoteTerminalView(); });
    const socket = await terminalReady.promise;
    /* Complete the machine attach handshake the real daemon sends. Since c7fbfab3 an online wake
       redials any socket that has not reached readiness (RemoteTerminal recover()), and frames on
       the abandoned socket are ignored, so an unattached fixture socket loses every later frame. */
    await act(async () => socket.onmessage?.({ data: JSON.stringify({
      type: "attached", target: { machineId: MACHINE_ID, sessionId: SID_SECOND, daemonEpoch: EPOCH }, generation: "1",
    }) }));
    const frame = (state: string, agent: string, mismatch = "matching") => JSON.stringify({
      type: "agent_state", state, agent,
      target: {
        machineId: mismatch === "machine" ? OTHER_MACHINE_ID : MACHINE_ID,
        sessionId: mismatch === "session" ? "unreported-session" : SID_SECOND,
        daemonEpoch: mismatch === "epoch" ? "999" : EPOCH,
      },
    });
    if (control !== "none") {
      await act(async () => socket.onmessage?.({ data: frame(snapshot, initialAgent) }));
      const refresh = harness.expectSessionsQuery();
      const refreshArrived = r25Signal<void>();
      void refresh.arrived.then(() => refreshArrived.resolve());
      const releaseRefresh = () => refresh.answer(payload([session(SID_SECOND, "native-agent", { agentType: initialAgent }), session(SID_IDLE, "idle-shell")]));
      r25Cleanups.add(releaseRefresh);
      act(() => { window.dispatchEvent(new Event("online")); });
      await refreshArrived.promise;
      await act(async () => {
        releaseRefresh();
        await refresh.completed;
      });
      r25Cleanups.delete(releaseRefresh);
    }
    const queries = harness.sessionsQueryCount();
    const posts = harness.postPaths();
    const header = screen.getByTestId("mobile-top-bar");
    expect(within(header).queryByText("Working") !== null).toBe(snapshot === "working");
    const matches = control === "matching";
    const expectedState = matches ? observed : snapshot;
    const expectedAgent = matches ? nextAgent : initialAgent;
    const headerChanged = r25State(() =>
      (within(header).queryByText("Working") !== null) === (expectedState === "working")
      && header.querySelector("[data-agent-type]")?.getAttribute("data-agent-type") === expectedAgent);
    await act(async () => {
      if (control !== "none") socket.onmessage?.({ data: frame(observed, nextAgent, control) });
    });
    await headerChanged;
    expect(within(header).queryByText("Working") !== null).toBe(expectedState === "working");
    expect(header.querySelector("[data-agent-type]")?.getAttribute("data-agent-type")).toBe(expectedAgent);
    const controls = r25State(() => screen.queryByTestId(expectedState === "working" ? "stop-button" : "send-button") !== null);
    promptRead = r25Signal<string>();
    historyRead = r25Signal<string>();
    await act(async () => { openRemoteChatView(); });
    const [prompt, history] = await Promise.all([promptRead.promise, historyRead.promise]);
    expect(new URL(prompt, window.location.origin).searchParams.get("registryId")).toBe(expectedAgent);
    expect(new URL(history, window.location.origin).searchParams.get("registryId")).toBe(expectedAgent);
    await controls;
    expect(screen.queryByTestId(expectedState === "working" ? "send-button" : "stop-button")).toBeNull();
    expect(harness.sessionsQueryCount()).toBe(queries);
    const acknowledgement = `/api/v1/reference-chat/${SID_SECOND}/acknowledge-outcome?ownerId=r25-owner&epoch=${EPOCH}&backendSessionId=${SID_SECOND}&registryId=`;
    expect(harness.postPaths()).toEqual([...posts, acknowledgement, acknowledgement]);
    expect(reads.some((path) => path.includes("/prompt"))).toBe(true);
  });

  describe("D1: opening another worktree from the terminal", () => {
    const featureSession = () => session("s-feat-1", "feature-shell", {
      worktree: { wsId: "ws-ferryx", slug: "feature" },
      target: { machineId: MACHINE_ID, sessionId: "s-feat-1", daemonEpoch: EPOCH },
    });

    async function attachMainInTerminal(rows: SessionRow[]) {
      extraSidebarSlugs = ["feature"];
      const harness = await mountAccountHarness(rows);
      await openWorkspacePicker();
      const main = await findSidebarRow("ws-ferryx", "main");
      await act(async () => { fireEvent.click(main); });
      await waitFor(() => expect(hasRemoteWorkspaceHeader()).toBe(true));
      openRemoteTerminalView();
      await screen.findByTestId("remote-terminal-connection-status");
      return harness;
    }

    it("lands in chat once the computer attaches the other worktree", async () => {
      await attachMainInTerminal([session(SID_FIRST, "alpha-shell"), featureSession()]);
      await openWorkspacePicker();
      const feature = await findSidebarRow("ws-ferryx", "feature");
      await act(async () => { fireEvent.click(feature); });
      await waitFor(() => {
        expect(screen.getByTestId("mobile-chat-workspace")).toBeInTheDocument();
        expect(screen.queryByTestId("remote-terminal-connection-status")).toBeNull();
      }, { timeout: 5000 });
    });

    it("says on the phone why the other worktree did not open and offers another try", async () => {
      const harness = await attachMainInTerminal([session(SID_FIRST, "alpha-shell")]);
      harness.setSessions([session(SID_FIRST, "alpha-shell")], "partial");
      await openWorkspacePicker();
      const feature = await findSidebarRow("ws-ferryx", "feature");
      await act(async () => { fireEvent.click(feature); });
      await screen.findByText(/still listing its terminals/);
      expect(screen.getByRole("button", { name: "Try again" })).toBeInTheDocument();
      expect(screen.queryByTestId("mobile-chat-workspace")).toBeNull();
      expect(harness.sessionCreatePosts()).toEqual([]);

      await openWorkspacePicker();
      expect(screen.queryByText(/still listing its terminals/)).toBeNull();
    });

    it("keeps the open terminal on a wide screen when the computer refuses the other worktree", async () => {
      const listeners = new Set<(event: MediaQueryListEvent) => void>();
      let wide = false;
      const matchMedia = vi.fn((query: string) => ({
        media: query,
        get matches() { return wide && query === REMOTE_DESKTOP_SIDEBAR_QUERY; },
        addEventListener: (_: string, listener: (event: MediaQueryListEvent) => void) => {
          if (query === REMOTE_DESKTOP_SIDEBAR_QUERY) listeners.add(listener);
        },
        removeEventListener: (_: string, listener: (event: MediaQueryListEvent) => void) => { listeners.delete(listener); },
        addListener: () => {},
        removeListener: () => {},
      }));
      const previousMatchMedia = window.matchMedia;
      Object.defineProperty(window, "matchMedia", { configurable: true, writable: true, value: matchMedia });
      onTestFinished(() => {
        Object.defineProperty(window, "matchMedia", { configurable: true, writable: true, value: previousMatchMedia });
      });
      const widen = () => {
        wide = true;
        listeners.forEach((listener) => listener({ matches: true } as MediaQueryListEvent));
      };
      const harness = await attachMainInTerminal([session(SID_FIRST, "alpha-shell")]);
      // No running session there and a partial listing: the open is refused, not attached.
      harness.setSessions([session(SID_FIRST, "alpha-shell")], "partial");
      act(() => widen());
      const feature = within(await screen.findByTestId("remote-desktop-sidebar")).getByText("feature");
      await act(async () => { fireEvent.click(feature); });
      await screen.findByText(/still listing its terminals/);
      expect(screen.getByTestId("remote-terminal-connection-status")).toBeInTheDocument();
      expect(screen.queryByTestId("mobile-chat-workspace")).toBeNull();
      expect(harness.sessionCreatePosts()).toEqual([]);
    });
  });

  it("attaches to the second existing session by exact id without creating one", async () => {
    const harness = await mountAccountHarness([session(SID_FIRST, "alpha-shell"), session(SID_SECOND, "beta-agent")]);
    await waitFor(() => {
      expect(harness.sessionsQueryCount()).toBeGreaterThan(0);
    });

    await openContextPicker();
    const row = await waitFor(() => {
      const found = sessionRow(SID_SECOND_ROW);
      if (!found) throw new Error("second-session row not rendered");
      return found;
    });
    act(() => {
      fireEvent.click(row);
    });
    await waitFor(() => expect(hasRemoteWorkspaceHeader()).toBe(true));
    openRemoteTerminalView();

    await waitFor(() => {
      expect(harness.terminalPaths().length).toBeGreaterThan(0);
    });
    const terminalPaths = harness.terminalPaths();
    const attached = terminalPaths.filter((path) => path.startsWith(`/api/v1/terminal/${SID_SECOND}`));
    expect(attached).toHaveLength(1);
    expect(attached[0]).toContain(`daemonEpoch=${EPOCH}`);
    expect(terminalPaths.some((path) => path.includes(SID_FIRST))).toBe(false);
    /* Pairing is an authorized POST on this boundary; only session creation is forbidden. */
    expect(harness.sessionCreatePosts()).toEqual([]);
  });

  it("refuses a session whose daemon epoch changed and never spawns a replacement", async () => {
    const harness = await mountAccountHarness([session(SID_FIRST, "alpha-shell"), session(SID_SECOND, "beta-agent")]);
    await waitFor(() => {
      expect(harness.sessionsQueryCount()).toBeGreaterThan(0);
    });

    await openContextPicker();
    const row = await waitFor(() => {
      const found = sessionRow(SID_SECOND_ROW);
      if (!found) throw new Error("second-session row not rendered");
      return found;
    });

    const query = harness.expectSessionsQuery();
    harness.setSessions([
      session(SID_FIRST, "alpha-shell", {
        target: { machineId: MACHINE_ID, sessionId: SID_FIRST, daemonEpoch: "202" },
      }),
      session(SID_SECOND, "beta-agent", {
        target: { machineId: MACHINE_ID, sessionId: SID_SECOND, daemonEpoch: "202" },
      }),
    ]);
    act(() => {
      fireEvent.click(row);
    });
    await awaitSignal(query.arrived, "GET /api/v1/sessions arrival");
    query.answer(
      payload([
        session(SID_FIRST, "alpha-shell", {
          target: { machineId: MACHINE_ID, sessionId: SID_FIRST, daemonEpoch: "202" },
        }),
        session(SID_SECOND, "beta-agent", {
          target: { machineId: MACHINE_ID, sessionId: SID_SECOND, daemonEpoch: "202" },
        }),
      ]),
    );
    await awaitSignal(query.completed, "GET /api/v1/sessions answer completion");

    await waitFor(() => {
      const alerts = screen.queryAllByRole("alert");
      if (alerts.length === 0) {
        throw new Error(`no accessible error surfaced after the epoch refusal\n  timeline:\n    ${harness.timeline()}`);
      }
      expect(alerts.length).toBeGreaterThan(0);
    });
    expect(harness.terminalPaths().some((path) => path.includes(SID_SECOND))).toBe(false);
    expect(harness.sessionCreatePosts()).toEqual([]);
  });

  it("r28-ui keeps the attached session when its project becomes unavailable in the desktop scope", async () => {
    desktopScopedProjects = [
      { workspaceId: "ws-aaa", availability: "ready" },
      { workspaceId: "ws-ferryx", availability: "ready" },
    ];
    const harness = await mountAccountHarness([
      session(SID_FIRST, "alpha-shell", { workspaceId: "ws-aaa", worktree: null }),
      session(SID_SECOND, "beta-agent"),
      session(SID_IDLE, "idle-shell"),
    ]);
    await waitFor(() => {
      expect(harness.sessionsQueryCount()).toBeGreaterThan(0);
    });
    await openContextPicker();
    const row = await waitFor(() => {
      const found = sessionRow(SID_SECOND_ROW);
      if (!found) throw new Error("second-session row not rendered");
      return found;
    });
    act(() => {
      fireEvent.click(row);
    });
    await waitFor(() => expect(hasRemoteWorkspaceHeader()).toBe(true));
    openRemoteTerminalView();
    await waitFor(() => {
      expect(harness.terminalPaths().some((path) => path.includes(SID_SECOND))).toBe(true);
    });
    const attachedBefore = harness.terminalPaths().length;

    // The attached session's project goes offline (for example an unmounted volume).
    desktopScopedProjects = [
      { workspaceId: "ws-aaa", availability: "ready" },
      { workspaceId: "ws-ferryx", availability: "missing" },
    ];
    const refresh = harness.expectSessionsQuery();
    act(() => {
      harness.publishInventoryEvent({ completeness: "complete", sessions: payload([session(SID_FIRST, "alpha-shell", { workspaceId: "ws-aaa", worktree: null }), session(SID_SECOND, "beta-agent")]) });
    });
    await awaitSignal(refresh.arrived, "inventory refresh arrival");
    refresh.answer(payload([session(SID_FIRST, "alpha-shell", { workspaceId: "ws-aaa", worktree: null }), session(SID_SECOND, "beta-agent")]));
    await awaitSignal(refresh.completed, "inventory refresh answer completion");
    await waitFor(() => {
      expect(harness.timeline()).toContain("GET /api/v1/workspace/projects?scope=desktopLocal");
    });
    // Let any reselection the refresh triggers settle before asserting.
    await act(async () => { await Promise.resolve(); });
    const opened = harness.terminalPaths().slice(attachedBefore);
    expect(opened.some((path) => path.includes(SID_FIRST))).toBe(false);
    expect(harness.sessionCreatePosts()).toEqual([]);
  });

  it("keeps the selected session when a partial inventory answer omits it", async () => {
    const harness = await mountAccountHarness([session(SID_FIRST, "alpha-shell"), session(SID_SECOND, "beta-agent")]);
    await waitFor(() => {
      expect(harness.sessionsQueryCount()).toBeGreaterThan(0);
    });

    await openContextPicker();
    const row = await waitFor(() => {
      const found = sessionRow(SID_SECOND_ROW);
      if (!found) throw new Error("second-session row not rendered");
      return found;
    });
    act(() => {
      fireEvent.click(row);
    });
    await waitFor(() => expect(hasRemoteWorkspaceHeader()).toBe(true));
    openRemoteTerminalView();
    await waitFor(() => {
      expect(harness.terminalPaths().some((path) => path.includes(SID_SECOND))).toBe(true);
    });
    const queriesBeforeEvent = harness.sessionsQueryCount();
    const terminalsBeforeEventPaths = harness.terminalPaths();

    const refresh = harness.expectSessionsQuery();
    act(() => {
      harness.publishInventoryEvent({
        completeness: "partial",
        sessions: payload([session(SID_FIRST, "alpha-shell")], "partial"),
      });
    });

    await awaitSignal(refresh.arrived, "partial inventory refresh arrival");
    expect(harness.sessionsQueryCount()).toBe(queriesBeforeEvent + 1);
    refresh.answer(payload([session(SID_FIRST, "alpha-shell")], "partial"));
    await awaitSignal(refresh.completed, "partial inventory refresh answer completion");

    await waitFor(() => {
      expect(harness.sessionsQueryCount()).toBeGreaterThan(queriesBeforeEvent);
    });
    await ensureSessionRowsVisible();
    await waitFor(() => {
      const selectedSession = sessionRow(new RegExp(SID_SECOND));
      if (!selectedSession) {
        throw new Error(`selected session ${SID_SECOND} missing exact session row\n  rows: ${inventoryRowTexts()}\n  timeline:\n    ${harness.timeline()}`);
      }
      expect(selectedSession).toHaveAttribute("aria-current", "true");
    });
    const selectedSession = sessionRow(new RegExp(SID_SECOND));
    expect(selectedSession).not.toBeNull();
    expect(selectedSession).toHaveAttribute("aria-current", "true");
    const otherSession = sessionRow(new RegExp(SID_FIRST));
    expect(otherSession).not.toBeNull();
    expect(otherSession).not.toHaveAttribute("aria-current");
    expect(harness.terminalPaths()).toEqual(terminalsBeforeEventPaths);
    expect(harness.sessionCreatePosts()).toEqual([]);
  });

  async function attachSecondSession(): Promise<Harness> {
    hostAnswers.set("/api/v1/capabilities", () => respond({
      daemonEpoch: EPOCH,
      referenceHostId: "local",
      referenceOwnerId: "owner-parity",
      machineId: MACHINE_ID,
      capabilities: ["paneContinuityV1"],
    }));
    const harness = await mountAccountHarness([session(SID_FIRST, "alpha-shell"), session(SID_SECOND, "beta-agent")]);
    await openContextPicker();
    const row = await waitFor(() => {
      const found = sessionRow(SID_SECOND_ROW);
      if (!found) throw new Error("second-session row not rendered");
      return found;
    });
    act(() => { fireEvent.click(row); });
    await waitFor(() => expect(hasRemoteWorkspaceHeader()).toBe(true));
    openRemoteTerminalView();
    await waitFor(() => {
      expect(harness.terminalPaths().some((path) => path.includes(SID_SECOND))).toBe(true);
      expect(harness.timeline()).toContain("GET /api/v1/capabilities");
    });
    return harness;
  }

  it("follows a pane restored several times, moving the draft, without starting anything", async () => {
    const restored = "s-3c-gamma";
    const target = (backendSessionId: string) => ({
      target: { hostId: "local", ownerId: "owner-parity", epoch: EPOCH, backendSessionId },
    });
    const harness = await attachSecondSession();
    referenceDrafts.set(target(SID_SECOND), "half-written");
    // The row names no earlier id: only the host's answer for the held one does.
    hostAnswers.set(`/api/v1/sessions/${SID_SECOND}`, () =>
      respond({ error: { code: "SESSION_NOT_FOUND", details: { replacementSessionId: restored } } }, 404));
    const rows = [session(SID_FIRST, "alpha-shell"), session(restored, "beta-agent")];
    harness.setSessions(rows);
    act(() => {
      harness.publishInventoryEvent({ completeness: "complete", sessions: payload(rows) });
    });

    await waitFor(() => {
      expect(harness.terminalPaths().some((path) => path.startsWith(`/api/v1/terminal/${restored}`))).toBe(true);
    });
    expect(referenceDrafts.read(target(restored)).text).toBe("half-written");
    expect(referenceDrafts.read(target(SID_SECOND)).text).toBe("");
    expect(harness.sessionCreatePosts()).toEqual([]);
  });

  const parityPane = (backendSessionId: string) => ({
    target: { hostId: "local", ownerId: "owner-parity", epoch: EPOCH, backendSessionId },
  });
  const restoredRows = (restored: string) => [
    session(SID_FIRST, "alpha-shell"),
    session(restored, "beta-agent", { continuity: { state: "restored", owned: true, recoveredFrom: SID_SECOND } }),
  ];

  it("moves the draft once the computer's identity arrives after the pane was already followed", async () => {
    const identity = deferred<TunnelResponse>();
    hostAnswers.set("/api/v1/capabilities", () => identity.promise);
    referenceDrafts.set(parityPane(SID_SECOND), "typed before the crash");
    const harness = await mountAccountHarness([session(SID_FIRST, "alpha-shell"), session(SID_SECOND, "beta-agent")]);
    await openContextPicker();
    const row = await waitFor(() => {
      const found = sessionRow(SID_SECOND_ROW);
      if (!found) throw new Error("second-session row not rendered");
      return found;
    });
    act(() => { fireEvent.click(row); });
    await waitFor(() => expect(hasRemoteWorkspaceHeader()).toBe(true));
    openRemoteTerminalView();
    const rows = restoredRows("s-4d-delta");
    harness.setSessions(rows);
    act(() => {
      harness.publishInventoryEvent({ completeness: "complete", sessions: payload(rows) });
    });
    await waitFor(() => {
      expect(harness.terminalPaths().some((path) => path.startsWith("/api/v1/terminal/s-4d-delta"))).toBe(true);
    });
    expect(referenceDrafts.read(parityPane(SID_SECOND)).text).toBe("typed before the crash");

    await act(async () => {
      identity.resolve(respond({ daemonEpoch: EPOCH, referenceHostId: "local", referenceOwnerId: "owner-parity",
        machineId: MACHINE_ID, capabilities: ["paneContinuityV1"] }));
    });

    await waitFor(() => expect(referenceDrafts.read(parityPane("s-4d-delta")).text).toBe("typed before the crash"));
    expect(referenceDrafts.read(parityPane(SID_SECOND)).text).toBe("");
  });

  it("takes held and queued messages to the replacement pane and settles the one being sent there", async () => {
    const submit = deferred<TunnelResponse>();
    const submitPath = referenceChatRoute(SID_SECOND, "submit");
    hostAnswers.set(submitPath, () => submit.promise);
    referenceQueues.add(parityPane(SID_SECOND), "first held");
    referenceQueues.add(parityPane(SID_SECOND), "second held");
    referenceFollowUps.admit(parityPane(SID_SECOND), "queued later", { requireExplicitIdle: true });
    const harness = await attachSecondSession();
    openRemoteChatView();
    fireEvent.click(await screen.findByTestId("chat-composer-held-toggle"));
    act(() => { fireEvent.click(screen.getAllByTestId(/^held-message-send-/)[0]!); });
    await waitFor(() => expect(harness.postPaths()).toContain(submitPath));

    const rows = restoredRows("s-5e-epsilon");
    harness.setSessions(rows);
    act(() => {
      harness.publishInventoryEvent({ completeness: "complete", sessions: payload(rows) });
    });
    await waitFor(() => expect(referenceQueues.read(parityPane("s-5e-epsilon")).map((held) => held.text))
      .toEqual(["first held", "second held"]));
    expect(referenceQueues.read(parityPane(SID_SECOND))).toEqual([]);
    expect(referenceFollowUps.read(parityPane("s-5e-epsilon")).map(({ text, phase }) => ({ text, phase })))
      .toEqual([{ text: "queued later", phase: "queued" }]);
    expect(referenceFollowUps.read(parityPane(SID_SECOND))).toEqual([]);

    await act(async () => {
      submit.resolve(respond({ ok: true, data: { receipt: { requestId: "r1", target: {}, stage: "accepted" } } }));
    });

    await waitFor(() => expect(referenceQueues.read(parityPane("s-5e-epsilon")).map((held) => held.text))
      .toEqual(["second held"]));
    expect(harness.postPaths().filter((path) => path.endsWith("/submit"))).toEqual([submitPath]);
  });

  it("moves an unsent terminal line to the session that replaced its pane", async () => {
    const restored = "s-3c-gamma";
    localStorage.setItem("ferryx.remote.terminalInputMode", "line");
    const harness = await attachSecondSession();
    fireEvent.change(await screen.findByTestId("remote-terminal-line-input"), { target: { value: "git push --dry-run" } });
    const rows = [
      session(SID_FIRST, "alpha-shell"),
      session(restored, "beta-agent", { continuity: { state: "restored", owned: true, recoveredFrom: SID_SECOND } }),
    ];
    harness.setSessions(rows);
    act(() => {
      harness.publishInventoryEvent({ completeness: "complete", sessions: payload(rows) });
    });

    await waitFor(() => {
      expect(harness.terminalPaths().some((path) => path.startsWith(`/api/v1/terminal/${restored}`))).toBe(true);
    });
    expect(screen.getByTestId("remote-terminal-line-input")).toHaveValue("git push --dry-run");
    // It may be a password: nothing keeps it on the phone.
    expect(JSON.stringify({ ...localStorage })).not.toContain("git push --dry-run");
    expect(harness.sessionCreatePosts()).toEqual([]);
  });

  it.each([
    ["is rejected", () => { throw new Error("tunnel closed"); }],
    ["answers a 404 that is not JSON", () => ({ status: 404, headers: {}, body: new TextEncoder().encode("Not Found") })],
  ])("keeps the held pane and the list updating when its lookup %s", async (_how, answer) => {
    const added = "s-3c-gamma";
    const harness = await attachSecondSession();
    const lookup = vi.fn(answer);
    hostAnswers.set(`/api/v1/sessions/${SID_SECOND}`, lookup);
    const rows = [session(SID_FIRST, "alpha-shell"), session(added, "gamma-shell")];
    harness.setSessions(rows);
    act(() => {
      harness.publishInventoryEvent({ completeness: "complete", sessions: payload(rows) });
    });
    await openContextPicker();

    await waitFor(() => {
      expect(lookup).toHaveBeenCalled();
      expect(sessionRow(/gamma/)).not.toBeNull();
    });
    expect(harness.terminalPaths().some((path) => path.includes(SID_FIRST) || path.includes(added))).toBe(false);
    expect(harness.sessionCreatePosts()).toEqual([]);
  });

  it("asks the owner to restore a pane that ended there when Retry is pressed", async () => {
    const restorePath = `/api/v1/sessions/${SID_SECOND}/restore`;
    const harness = await attachSecondSession();
    hostAnswers.set(restorePath, () => respond({}));
    const rows = [
      session(SID_FIRST, "alpha-shell"),
      session(SID_SECOND, "beta-agent", { running: false, continuity: { state: "failed", owned: true, reason: "spawnFailed" } }),
    ];
    harness.setSessions(rows);
    act(() => {
      harness.publishInventoryEvent({ completeness: "complete", sessions: payload(rows) });
    });

    const retry = await screen.findByRole("button", { name: "Retry" });
    act(() => { fireEvent.click(retry); });

    await waitFor(() => expect(harness.postPaths()).toContain(restorePath));
    expect(harness.sessionCreatePosts()).toEqual([]);
  });

  it("opens a failed pane picked over the relay with its notice and Retry", async () => {
    hostAnswers.set("/api/v1/capabilities", () => respond({ daemonEpoch: EPOCH, machineId: MACHINE_ID,
      capabilities: ["paneContinuityV1"] }));
    const harness = await mountAccountHarness([
      session(SID_FIRST, "alpha-shell"),
      session(SID_SECOND, "beta-agent", { running: false, continuity: { state: "failed", owned: true, reason: "spawnFailed" } }),
    ]);
    await openContextPicker();
    const row = await waitFor(() => {
      const found = sessionRow(SID_SECOND_ROW);
      if (!found) throw new Error("failed-session row not rendered");
      return found;
    });
    act(() => { fireEvent.click(row); });

    expect(await screen.findByRole("button", { name: "Retry" })).toBeDefined();
    expect(harness.sessionCreatePosts()).toEqual([]);
  });

  it("offers no Retry on a pane whose agent the machine can never resume", async () => {
    hostAnswers.set("/api/v1/capabilities", () => respond({ daemonEpoch: EPOCH, machineId: MACHINE_ID,
      capabilities: ["paneContinuityV1"] }));
    await mountAccountHarness([
      session(SID_FIRST, "alpha-shell"),
      session(SID_SECOND, "beta-agent", { running: false, continuity: { state: "failed", owned: true, reason: "agentNotResumable" } }),
    ]);
    await openContextPicker();
    const row = await waitFor(() => {
      const found = sessionRow(SID_SECOND_ROW);
      if (!found) throw new Error("failed-session row not rendered");
      return found;
    });
    act(() => { fireEvent.click(row); });

    expect(await screen.findByTestId("remote-pane-continuity")).toHaveTextContent("This agent cannot be resumed automatically.");
    expect(screen.queryByRole("button", { name: "Retry" })).toBeNull();
  });

  it("says that a running pane will not survive a crash until the machine saved it", async () => {
    const unsaved = [
      session(SID_FIRST, "alpha-shell"),
      session(SID_SECOND, "beta-agent", { continuity: { state: "none", owned: false, reason: "notSaved" } }),
    ];
    const harness = await mountAccountHarness(unsaved);
    await openContextPicker();
    const row = await waitFor(() => {
      const found = sessionRow(SID_SECOND_ROW);
      if (!found) throw new Error("unsaved-session row not rendered");
      return found;
    });
    await act(async () => { fireEvent.click(row); });
    expect(await screen.findByTestId("remote-pane-continuity"))
      .toHaveTextContent("This terminal will not be restored after a crash.");
    expect(screen.queryByRole("button", { name: "Retry" })).toBeNull();

    const saved = [
      session(SID_FIRST, "alpha-shell"),
      session(SID_SECOND, "beta-agent", { continuity: { state: "none", owned: true } }),
    ];
    harness.setSessions(saved);
    act(() => { harness.publishInventoryEvent({ completeness: "complete", sessions: payload(saved) }); });
    await waitFor(() => expect(screen.queryByTestId("remote-pane-continuity")).toBeNull());
  });

  it("opens a worktree whose only shell failed without starting another", async () => {
    const harness = await mountAccountHarness([
      session(SID_FIRST, "alpha-shell", { running: false, continuity: { state: "failed", owned: true } }),
    ]);
    await openWorkspacePicker();
    const row = await findSidebarRow("ws-ferryx", "main");
    await act(async () => { fireEvent.click(row); });

    await screen.findByTestId("remote-pane-continuity");
    expect(harness.sessionCreatePosts()).toEqual([]);
  });

  it("retries a failed pane after a reboot with no desktop and types into the restored one", async () => {
    hostAnswers.set("/api/v1/capabilities", () => respond({ daemonEpoch: EPOCH, machineId: MACHINE_ID,
      capabilities: ["paneContinuityV1"] }));
    const restorePath = `/api/v1/sessions/${SID_SECOND}/restore`;
    hostAnswers.set(restorePath, () => respond({}));
    const restored = deferred<RecordingSocket>();
    const harness = await mountAccountHarness([
      session(SID_SECOND, "beta-agent", { running: false, continuity: { state: "failed", owned: true } }),
    ], {
      request: () => undefined,
      terminalReady: (socket) => { if (socket.path.includes(SID_FIRST)) restored.resolve(socket); },
    });
    await openWorkspacePicker();
    const row = await findSidebarRow("ws-ferryx", "main");
    await act(async () => { fireEvent.click(row); });
    const retry = await screen.findByRole("button", { name: "Retry" });
    // A shell opens in the terminal view already; with no process it draws the notice only.
    await act(async () => { fireEvent.click(retry); });
    await waitFor(() => expect(harness.postPaths()).toContain(restorePath));

    const rows = [session(SID_FIRST, "beta-agent", {
      continuity: { state: "restored", owned: true, recoveredFrom: SID_SECOND },
    })];
    harness.setSessions(rows);
    act(() => { harness.publishInventoryEvent({ completeness: "complete", sessions: payload(rows) }); });

    const socket = await restored.promise;
    await act(async () => {
      socket.onmessage?.({ data: JSON.stringify({
        type: "attached", target: { machineId: MACHINE_ID, sessionId: SID_FIRST, daemonEpoch: EPOCH }, generation: "1",
      }) });
      socket.onmessage?.({ data: JSON.stringify({
        type: "grid", cols: 80, rows: 20, cursor: { row: 0, col: 0, visible: false }, lines: [],
      }) });
    });
    fireEvent.keyDown(screen.getByTestId("remote-terminal-grid"), { key: "Enter" });

    expect(socket.sent.map((frame) => (typeof frame === "string" ? frame : new TextDecoder().decode(frame))))
      .toContainEqual(expect.stringContaining("\r"));
    expect(harness.sessionCreatePosts()).toEqual([]);
  });

  it("rejects a row the machine payload attributes to another machine", async () => {
    const harness = await mountAccountHarness([
      session(SID_FIRST, "alpha-shell"),
      session("s-shared", "foreign-shell", {
        target: { machineId: OTHER_MACHINE_ID, sessionId: "s-shared", daemonEpoch: "55" },
      }),
      session(SID_IDLE, "idle-shell"),
    ]);
    await waitFor(() => {
      expect(harness.sessionsQueryCount()).toBeGreaterThan(0);
    });

    await openContextPicker();
    await ensureSessionRowsVisible();
    await waitFor(() => {
      const rendered = inventoryRowTexts();
      if (!rendered.includes(SID_FIRST.slice(0, 8))) {
        throw new Error(`first session row missing from the picker\n  timeline:\n    ${harness.timeline()}`);
      }
      expect(rendered).toContain(SID_FIRST.slice(0, 8));
    });
    const rendered = inventoryRowTexts();
    expect(rendered).toContain(SID_FIRST.slice(0, 8));
    expect(rendered).not.toContain(SID_FOREIGN_TEXT);
  });
});
