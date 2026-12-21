import { openRemoteTerminalView } from "./testOpenTerminal";
import "@testing-library/jest-dom/vitest";
import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { useId } from "react";
import { afterEach, beforeEach, describe, expect, it, onTestFailed, vi } from "vitest";

/**
 * Failure-only diagnostics for the post-merge run: the fetch order (method + PATHNAME only) and the
 * terminal-related selector state at the point of failure. Pathnames only - query strings can carry
 * tickets and tokens - and no header, body or DOM dump is ever read or printed. Bounded to 40 calls
 * per mock. Registered through onTestFailed, so a passing test prints nothing and the original
 * assertion error is untouched.
 */
/**
 * Writes a diagnostic line straight to the process stdout. The JSON reporter does not implement
 * onUserConsoleLog, so a console.log never reaches a --reporter=json receipt; process.stdout does.
 */
function emitLine(line: string): void {
  try {
    process.stdout.write(`${line}\n`);
  } catch {
    /* a diagnostic must never change the outcome of the test it reports on */
  }
}

/**
 * The report a failure should carry: the fetch order (method + PATHNAME only) and the presence of
 * the selectors these suites look for. Pathnames only - query strings can carry tickets and tokens
 * - and no header, body or DOM dump is ever read or printed. Bounded to 40 calls per mock.
 */
function buildFailureTrace(label: string, ...mocks: unknown[]): string[] {
  const lines: string[] = [];
  try {
    mocks.forEach((mock, mockIndex) => {
      const calls = (mock as { mock?: { calls?: unknown[][] } })?.mock?.calls ?? [];
      const shown = calls.slice(0, 40).map((args, index) => {
        const raw = String(args[0] instanceof Request ? args[0].url : args[0]);
        let pathname = "(unparseable-url)";
        try {
          pathname = new URL(raw, "http://localhost").pathname;
        } catch {
          /* never print the raw value */
        }
        const init = args[1] as RequestInit | undefined;
        return `${index + 1} ${(init?.method ?? "GET").toUpperCase()} ${pathname}`;
      });
      const more = calls.length > 40 ? ` (+${calls.length - 40} more)` : "";
      lines.push(
        `[ui-diag] ${label} | mock${mockIndex + 1} order (${calls.length}): ${shown.join(" | ") || "(none)"}${more}`,
      );
    });
    const selectors = ["mobile-top-bar", "remote-view-mode-terminal", "remote-terminal", "remote-terminal-grid", "mobile-chat-workspace"]
      .map((id) => `${id}=${document.querySelector(`[data-testid="${id}"]`) ? "present" : "absent"}`)
      .join(", ");
    const trigger = document.querySelector('button[aria-label="Change workspace context"]') ? "present" : "absent";
    lines.push(`[ui-diag] ${label} | selectors: ${selectors}, context-trigger=${trigger}`);
  } catch {
    /* a diagnostic must never change the outcome of the test it reports on */
  }
  return lines;
}

/**
 * Emit the report NOW. Call it from a catch block at the assertion boundary: vitest runs
 * onTestFailed AFTER afterEach (which here does cleanup() plus the configured
 * clearMocks/restoreMocks), so a report built inside the hook sees an empty document and zero
 * recorded calls. A report frozen before an await can also miss requests that arrive while waiting.
 */
function emitFailureTrace(label: string, ...mocks: unknown[]): void {
  for (const line of buildFailureTrace(label, ...mocks)) emitLine(line);
}

/** Freeze the report now and emit it only if the test fails - for boundaries that normally pass. */
function captureOnFailure(label: string, ...mocks: unknown[]): void {
  const frozen = buildFailureTrace(label, ...mocks);
  onTestFailed(() => {
    for (const line of frozen) emitLine(line);
  });
}

import { resolveAgentLogo } from "../lib/agentIcon";
import { MobileKeyDock } from "../components/MobileKeyDock";
import { PairingPage } from "./PairingPage";
import { RemoteApp, RemoteHostConnection } from "./RemoteApp";
import { normalizeRemoteWorkspaceState, RemoteWorkspaceMirror, type RemoteContextOption } from "./RemoteSessionList";
import {
  findSidebarRow,
  publishSidebarRows,
  querySidebarRow,
  resetSidebarRows,
  sidebarFixtureResponse,
  sidebarModelFixture,
  type FixtureWorktree,
} from "./remoteSidebarTestUtils";
import type { RemoteSidebarSection } from "./useRemoteSidebarModel";
import { remoteHostStore } from "../state/remoteHostStore";
import { clearRemoteAuthToken, setRemoteAuthToken } from "../lib/remoteClient";
import { clearStoredAccountSessionToken, storeAccountSessionToken } from "./accountSession";

/**
 * Chat is the default surface at every width now (plan task 12), so a test that asserts the
 * terminal asks for it explicitly through the mode switch the header always offers.
 */
async function switchToTerminalMode(): Promise<void> {
  // Timer-free readiness, then switch ONLY when the chat surface is actually showing.
  //
  // Flushing the pending microtasks inside act() is the exact readiness step - it lets the mocked
  // state read settle - and it must NOT be a polling wait: several tests here run under
  // vi.useFakeTimers(), where a polling helper never sees its own timers fire and hangs the test.
  //
  // The switch is idempotent on purpose. Calling it twice must not toggle back to chat (a caller
  // that already switched would otherwise silently end up in chat and fail a terminal assertion for
  // the wrong reason), and a screen that legitimately offers no switch - the sign-in screen a magic
  // link lands on - must not fail here: the test's own terminal assertion decides that.
  await act(async () => {});
  // Already showing the terminal: clicking the switch again would toggle back to chat.
  if (screen.queryByTestId("remote-terminal") !== null || screen.queryByTestId("remote-terminal-grid") !== null) {
    return;
  }
  // The sign-in screen legitimately offers no switch and no terminal; the caller's own assertion
  // decides that case.
  if (screen.queryByRole("heading", { name: /sign in to ferryx/i }) !== null) return;
  // Anything else must offer the switch, so this throws loudly instead of silently leaving chat up.
  // Deliberately NOT keyed on the chat surface: it is a lazily imported chunk, so on the first
  // render of a file it is absent - keying on it made a necessary switch a silent no-op.
  await act(async () => {
    openRemoteTerminalView();
  });
}


vi.mock("./RemoteTerminal", () => ({
  RemoteTerminal: ({
    sessionId,
    onSocketLifecycle,
  }: {
    sessionId: string;
    onSocketLifecycle?: (sessionId: string, state: "open" | "closed") => void;
  }) => (
    <div
      data-testid="remote-terminal"
      data-session-id={sessionId}
      data-instance-id={useId()}
      onClick={() => onSocketLifecycle?.(sessionId, "closed")}
      onDoubleClick={() => onSocketLifecycle?.(sessionId, "open")}
    >
      Mirrored terminal {sessionId}
    </div>
  ),
}));

type Deferred<T> = {
  promise: Promise<T>;
  resolve: (value: T) => void;
};

function deferred<T>(): Deferred<T> {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((next) => {
    resolve = next;
  });
  return { promise, resolve };
}

function jsonResponse(body: unknown, ok = true): Response {
  return {
    ok,
    status: ok ? 200 : 500,
    json: vi.fn(async () => body),
  } as unknown as Response;
}

/**
 * The chat lane's own reads. Chat is the default surface, so these fire on mount in every test in
 * this file - and a mock that answers by CALL ORDER would hand them the workspace states a test
 * wrote for its own terminal sequence. They are answered by URL instead, so the terminal lane's
 * request order stays exactly what each test wrote.
 */
function chatLaneFixture(url: string): Response | null {
  if (url.includes("/api/v1/capabilities")) {
    // A truthful capabilities answer from a gateway that publishes no daemon incarnation, which
    // leaves the chat lane idle: these tests are about the terminal, not about chat polling.
    return jsonResponse({ apiVersion: 1, machineId: "mach-1", platform: "linux" });
  }
  if (url.includes("/api/v1/sessions")) {
    return jsonResponse({ sessions: [] });
  }
  // A worktree opening in Chat asks for a running structured chat to attach to; none is running.
  // Answered by URL so the probe never consumes a response a test queued for its own sequence.
  if (/\/api\/v1\/structured-chat\/sessions(?:\?|$)/.test(url)) {
    return jsonResponse({ sessions: [] });
  }
  if (url.includes("/reference-chat/") && url.includes("/history")) {
    return jsonResponse({
      source: "claude-transcript",
      availability: "native",
      turns: [],
      cursor: null,
      hasMore: false,
      generation: "gen-1",
      unavailableReason: null,
    });
  }
  if (url.includes("/reference-chat/") && url.includes("/prompt")) {
    return jsonResponse({ prompt: null, screenRevision: "rev-1", cols: 80, rows: 24 });
  }
  return null;
}

/** One recorded call: the URL it asked for and the init it carried. */
interface RecordedCall {
  readonly url: string;
  readonly init: RequestInit | undefined;
}

function recordedCalls(mock: unknown): RecordedCall[] {
  const calls = (mock as { mock: { calls: unknown[][] } }).mock.calls;
  return calls.map((args) => ({
    url: String(args[0] instanceof Request ? (args[0] as Request).url : args[0]),
    init: args[1] as RequestInit | undefined,
  }));
}

/**
 * Spy counts and ordinals are scoped to the endpoints that carry the terminal contract, so a
 * request made by another lane can never change what "called twice" or "the 2nd call" means.
 * `stateReads` is the no-extra-read assertion's own counter: the selection flow must not add one.
 */
function stateReads(mock: unknown): RecordedCall[] {
  return recordedCalls(mock).filter((call) => call.url.includes("/api/v1/workspace/state"));
}

function selectCalls(mock: unknown): RecordedCall[] {
  return recordedCalls(mock).filter((call) => call.url.includes("/api/v1/workspace/select"));
}

/** The workspace-state and selection calls together, in the order they were made. */
function workspaceCalls(mock: unknown): RecordedCall[] {
  return recordedCalls(mock).filter((call) => /\/api\/v1\/workspace\/(state|select)/.test(call.url));
}

function ticketed(inner: typeof fetch): typeof fetch {
  return vi.fn<typeof fetch>(async (input, init) => {
    const url = String(input instanceof Request ? input.url : input);
    if (url.includes("/api/v1/socket-ticket")) {
      return jsonResponse({ ticket: "ui-test-ticket", expiresAt: 9999999999 });
    }
    const lane = chatLaneFixture(url);
    if (lane !== null) return lane;
    // The browser view's session probe fires once the context is known; answered by URL (no
    // browsers listed) so it never consumes a response a test queued for its own sequence.
    if (url.includes("/api/v1/browser/sessions")) return jsonResponse([]);
    // The voice status probe rides along with the workspace read. Answered here by URL like the
    // probes above: left to fall through, it consumes a response the test queued for its own
    // read sequence and every read-count assertion sees one extra request.
    if (url.includes("/api/v1/voice/status")) return jsonResponse({ available: false, sttSource: null, speakAvailable: false, speakReason: null });
    const sidebar = sidebarFixtureResponse(url);
    if (sidebar !== null) return sidebar;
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

function eventSocket(): EventWebSocket {
  const socket = EventWebSocket.latest;
  if (!socket) throw new Error("Expected active-selection event socket");
  return socket;
}

const focusedState = {
  activeContext: {
    workspaceId: "ferryx-ui",
    worktreeSlug: "main",
    worktreeLabel: "main",
    activeTerminal: {
      sessionId: "focused-terminal",
      title: "Focused desktop terminal",
      running: true,
    },
  },
  projects: [
    {
      workspaceId: "ferryx-ui",
      repoRoot: "/Users/alice/secret/ferryx-ui",
      worktrees: [
        {
          slug: "main",
          label: "main",
          path: "/Users/alice/secret/ferryx-ui",
        },
      ],
    },
    {
      workspaceId: "api-service",
      repoRoot: "/Volumes/private/api-service",
      worktrees: [
        {
          slug: "feature/remote-safe",
          label: "feature/remote-safe",
          path: "/Volumes/private/api-service-worktree",
        },
      ],
    },
  ],
  sessions: [
    {
      sessionId: "focused-terminal",
      title: "Focused desktop terminal",
      workspaceId: "ferryx-ui",
      worktreeLabel: "main",
      running: true,
    },
    {
      sessionId: "background-terminal",
      title: "Hidden /Users/alice/secret shell",
      workspaceId: "api-service",
      worktreeLabel: "private-background",
      running: true,
    },
  ],
};

const currentNativeState = {
  activeWorkspaceId: "ferryx-ui",
  projects: [
    { workspaceId: "ferryx-ui", repoRoot: "/Users/alice/secret/ferryx-ui" },
    { workspaceId: "api-service", repoRoot: "/Volumes/private/api-service" },
  ],
  worktrees: [
    {
      path: "/Users/alice/secret/ferryx-ui",
      branch: "refs/heads/orca/ferryx-ui/main",
    },
  ],
  sessions: [
    {
      sessionId: "focused-terminal",
      workspaceId: "ferryx-ui",
      worktreeLabel: "main",
      running: true,
    },
  ],
};

const confirmedNoFocusState = {
  activeContext: {
    workspaceId: "api-service",
    worktreeSlug: "feature/remote-safe",
    worktreeLabel: "feature/remote-safe",
    activeTerminal: null,
  },
  projects: focusedState.projects,
  sessions: focusedState.sessions,
};

const secondFocusedState = {
  activeContext: {
    workspaceId: "api-service",
    worktreeSlug: "feature/remote-safe",
    worktreeLabel: "feature/remote-safe",
    sessionId: "new-focused-terminal",
  },
  activeWorkspaceId: "api-service",
  projects: focusedState.projects,
  worktrees: [{ worktreeSlug: "feature/remote-safe", worktreeLabel: "feature/remote-safe" }],
  sessions: [
    {
      sessionId: "new-focused-terminal",
      workspaceId: "api-service",
      worktreeLabel: "feature/remote-safe",
      running: true,
    },
  ],
};

const safeServerWorkspaceState = {
  activeContext: {
    workspaceId: "remote-e2e",
    worktreeSlug: "mobile-control",
    worktreeLabel: "mobile-control",
    sessionId: "focused-terminal",
  },
  activeWorkspaceId: "remote-e2e",
  projects: [
    {
      workspaceId: "remote-e2e",
      worktrees: [{ worktreeSlug: "mobile-control", worktreeLabel: "mobile-control" }],
    },
    {
      workspaceId: "other-project",
      worktrees: [{ worktreeSlug: "other-worktree", worktreeLabel: "other-worktree" }],
    },
  ],
  worktrees: [{ worktreeSlug: "mobile-control", worktreeLabel: "mobile-control" }],
  sessions: [
    {
      sessionId: "focused-terminal",
      workspaceId: "remote-e2e",
      worktreeLabel: "mobile-control",
      running: true,
    },
  ],
};

beforeEach(() => {
  localStorage.clear();
  vi.restoreAllMocks();
});

afterEach(() => {
  cleanup();
  localStorage.clear();
  resetSidebarRows();
  EventWebSocket.latest = null;
  vi.unstubAllGlobals();
});

function stubDesktopMatchMedia() {
  vi.stubGlobal("matchMedia", (query: string) => ({
    matches: query.includes("min-width: 768px") || query.includes("min-width: 1024px") || query.includes("pointer: fine"),
    media: query,
    onchange: null,
    addEventListener: vi.fn(),
    removeEventListener: vi.fn(),
    addListener: vi.fn(),
    removeListener: vi.fn(),
    dispatchEvent: vi.fn(() => false),
  }));
}

// On the phone, session switching lives in the top bar's Sessions sheet; act() opens it without
// touching timers, which several selection-lifetime tests fake.
async function openWorktreeSheet(): Promise<HTMLElement> {
  const existing = screen.queryByTestId("mobile-session-switcher-sheet");
  if (existing && existing.getAttribute("aria-hidden") !== "true") return existing;
  await act(async () => {
    const trigger =
      screen.queryByRole("button", { name: /^Sessions \(/ }) ??
      screen.getByTestId("mobile-topbar-session-switcher");
    fireEvent.click(trigger);
  });
  return screen.getByTestId("mobile-session-switcher-sheet");
}

// A row captured before a pick may be unmounted when the pick closes the sheet, so look it up again.
async function sheetTab(name: string | RegExp): Promise<HTMLElement> {
  return within(await openWorktreeSheet()).getByRole("button", { name });
}

// The worktree drawer: the sidebar rows and the Machines entry. act() flushes it open without
// touching timers, which some suites fake.
async function openWorktreeDrawer(): Promise<HTMLElement> {
  const open = screen.queryByRole("dialog", { name: "Workspace context" });
  if (open) return open;
  await act(async () => {
    fireEvent.click(screen.getByRole("button", { name: /Change workspace context/i }));
  });
  return screen.getByRole("dialog", { name: "Workspace context" });
}

describe("account worktree picker", () => {
  afterEach(() => cleanup());

  it("lists one section per machine, never the machine id, and dispatches the row's machine", () => {
    const options: RemoteContextOption[] = [
      { workspaceId: "ws-ferryx", worktreeSlug: "main", worktreeLabel: "main", machineId: "mach-a" },
      { workspaceId: "ws-ferryx", worktreeSlug: "main", worktreeLabel: "main", machineId: "mach-b" },
      { workspaceId: "ws-infra", worktreeSlug: "prod", worktreeLabel: "prod", machineId: "mach-b" },
    ];
    const sectionFor = (machineId: string, label: string, rows: FixtureWorktree[]): RemoteSidebarSection => {
      const model = sidebarModelFixture(rows);
      return { machineId, platform: "unknown", label, state: "ok", model, signals: {}, error: null };
    };
    const onSelect = vi.fn();
    render(
      <RemoteWorkspaceMirror
        model={{
          context: { workspaceId: null, worktreeSlug: null, worktreeLabel: null, activeTerminal: null },
          options,
        }}
        pending={null}
        selectorOpen
        onSelectorOpenChange={() => {}}
        onSelect={onSelect}
        sidebarSections={[
          sectionFor("mach-a", "Studio", [{ workspaceId: "ws-ferryx", slug: "main" }]),
          sectionFor("mach-b", "Build box", [{ workspaceId: "ws-ferryx", slug: "main" }, { workspaceId: "ws-infra", slug: "prod" }]),
        ]}
      />,
    );

    const dialog = screen.getByRole("dialog", { name: "Workspace context" });
    // One section per machine, headed by its display name; the same workspace on two machines
    // stays two distinct sections, and the machine id itself is never rendered.
    const sections = within(dialog).getAllByTestId("remote-sidebar-section");
    expect(sections.map((section) => section.getAttribute("aria-label"))).toEqual(["Studio", "Build box"]);
    expect(sections.map((section) => within(section).getAllByTestId("remote-sidebar-row").map((row) => row.getAttribute("data-workspace-id"))))
      .toEqual([["ws-ferryx"], ["ws-ferryx", "ws-infra"]]);
    expect(dialog.textContent).not.toMatch(/mach-a|mach-b/);

    // Same workspace/worktree on two machines stays two distinct targets.
    const mainRows = sections.map((section) => querySidebarRow("ws-ferryx", "main", section));
    expect(mainRows.every((row) => row !== null)).toBe(true);
    fireEvent.click(mainRows[1]!);
    expect(onSelect).toHaveBeenCalledWith(expect.objectContaining({ machineId: "mach-b", workspaceId: "ws-ferryx", worktreeSlug: "main" }));
  });
});

describe("selection request lifetime", () => {
  const snapshot = (tabId: string) => ({
    ...focusedState,
    activeContext: {
      ...focusedState.activeContext,
      tabId,
      activeTerminal: { sessionId: `session-${tabId}`, running: true },
      terminalTabs: ["editor", "dev", "tests"].map((id) => ({
        id, label: id, sessionId: `session-${id}`,
      })),
    },
  });

  // Every request and socket subscription is installed before its triggering
  // action. Vitest's test timeout bounds these signal awaits, not polling.
  async function mountSelectionHost() {
    const initialRead = deferred<void>();
    const socketCreated = deferred<EventWebSocket>();
    const postA = deferred<void>();
    const postB = deferred<void>();
    const responseA = deferred<Response>();
    const responseB = deferred<Response>();
    const refresh = deferred<void>();
    const confirmationRead = deferred<void>();
    let state = snapshot("editor");
    let posts = 0;
    let reads = 0;
    let rejectA = false;
    const request = vi.fn<typeof fetch>(async (_input, init) => {
      if (init?.method === "POST") {
        posts += 1;
        if (posts === 1) {
          postA.resolve();
          const response = await responseA.promise;
          if (rejectA) throw new TypeError("selection connection lost");
          return response;
        }
        postB.resolve();
        return responseB.promise;
      }
      reads += 1;
      if (reads === 1) initialRead.resolve();
      else if (reads === 2) refresh.resolve();
      else confirmationRead.resolve();
      return jsonResponse(state);
    });
    class SelectionEventSocket extends EventWebSocket {
      constructor(url: string) {
        super(url);
        socketCreated.resolve(this);
      }
    }
    localStorage.setItem("ferryx_remote_token_selection-lifetime", "test-token");
    vi.stubGlobal("WebSocket", SelectionEventSocket);
    vi.stubGlobal("fetch", ticketed(request));
    const { unmount } = render(<RemoteHostConnection hostId="selection-lifetime" relayUrl={window.location.origin} readUrlHints={false} />);
    await act(async () => {
      await initialRead.promise;
      await socketCreated.promise;
    });
    const socket = await socketCreated.promise;
    const publish = (tabId: string) => {
      const onMessage = socket.onmessage;
      if (!onMessage) throw new Error("Selection event subscription missing");
      onMessage(new MessageEvent("message", {
        data: JSON.stringify({ event: "remote_active_selection_changed", payload: snapshot(tabId).activeContext }),
      }));
    };
    return {
      postA, postB, responseA, responseB, refresh, confirmationRead, publish, unmount,
      setState: (tabId: string) => { state = snapshot(tabId); },
      rejectA: () => { rejectA = true; },
      readCount: () => reads,
    };
  }

  it("releases selection when the request never settles", async () => {
    vi.useFakeTimers();
    try {
      const host = await mountSelectionHost();
      await switchToTerminalMode();
      const target = within(await openWorktreeSheet()).getByRole("button", { name: "dev" });
      await act(async () => {
        fireEvent.click(target);
        await host.postA.promise;
      });
      expect(await sheetTab("dev")).toBeDisabled();
      try {
        expect(screen.getByTestId("remote-terminal")).toHaveAttribute("data-session-id", "session-dev");
      } catch (error) {
        // Snapshot at the failure boundary, before afterEach cleanup clears the DOM and the mocks.
        emitFailureTrace("selection lifetime: releases when the request never settles", globalThis.fetch);
        throw error;
      }
      await act(async () => { await vi.advanceTimersByTimeAsync(5999); });
      expect(await sheetTab("dev")).toBeDisabled();
      await act(async () => { await vi.advanceTimersByTimeAsync(1); });
      expect(await sheetTab("dev")).toBeEnabled();
      expect(within(await openWorktreeSheet()).getByTestId("session-switcher-new-terminal")).toBeEnabled();
      expect(screen.getByTestId("remote-terminal")).toHaveAttribute("data-session-id", "session-editor");
      expect(within(await openWorktreeSheet()).getByRole("button", { name: "editor" })).toHaveAttribute("aria-current", "true");
      expect(host.readCount()).toBe(1);
      host.unmount();
      expect(vi.getTimerCount()).toBe(0);
    } finally {
      cleanup();
      vi.useRealTimers();
    }
  });

  it.each([
    { outcome: "success", acceptedB: true },
    { outcome: "http-failure", acceptedB: true },
    { outcome: "network-failure", acceptedB: true },
    { outcome: "success", acceptedB: false },
    { outcome: "http-failure", acceptedB: false },
    { outcome: "network-failure", acceptedB: false },
  ])("ignores an obsolete selection response while a newer selection is pending ($outcome, acceptedB=$acceptedB)", async ({ outcome, acceptedB }) => {
    vi.useFakeTimers();
    try {
      const host = await mountSelectionHost();
      await switchToTerminalMode();
      const sheet = await openWorktreeSheet();
      await act(async () => {
        fireEvent.click(within(sheet).getByRole("button", { name: "dev" }));
        await host.postA.promise;
      });
      // Desktop replaces A with tests, releasing the picker before A settles.
      host.setState("tests");
      await act(async () => {
        host.publish("tests");
        await host.refresh.promise;
      });
      const targetB = within(await openWorktreeSheet()).getByRole("button", { name: "editor" });
      expect(targetB).toBeEnabled();
      try {
        expect(screen.getByTestId("remote-terminal")).toHaveAttribute("data-session-id", "session-tests");
      } catch (error) {
        emitFailureTrace(`selection lifetime: obsolete response (${outcome}, acceptedB=${acceptedB})`, globalThis.fetch);
        throw error;
      }
      await act(async () => {
        fireEvent.click(targetB);
        await host.postB.promise;
        if (acceptedB) {
          host.responseB.resolve(jsonResponse({ accepted: true }));
          await host.responseB.promise;
        }
      });
      await act(async () => { await vi.advanceTimersByTimeAsync(2000); });
      await act(async () => {
        if (outcome === "network-failure") host.rejectA();
        host.responseA.resolve(jsonResponse({}, outcome !== "http-failure"));
        await host.responseA.promise;
      });
      expect(await sheetTab("editor")).toBeDisabled();
      expect(await sheetTab("editor")).toHaveAttribute("aria-current", "true");
      expect(screen.getByTestId("remote-terminal")).toHaveAttribute("data-session-id", "session-editor");
      if (!acceptedB) {
        // A's success must not accept B. Only B's own headers may start the
        // event-triggered refresh; a stale snapshot still cannot confirm B.
        await act(async () => { host.publish("editor"); });
        expect(host.readCount()).toBe(2);
        await act(async () => {
          host.responseB.resolve(jsonResponse({ accepted: true }));
          await host.responseB.promise;
          await host.confirmationRead.promise;
        });
        expect(host.readCount()).toBe(3);
        expect(await sheetTab("editor")).toBeDisabled();
      }
      // B expires at its original start + 6000, not at either response + 6000.
      await act(async () => { await vi.advanceTimersByTimeAsync(3999); });
      expect(await sheetTab("editor")).toBeDisabled();
      await act(async () => { await vi.advanceTimersByTimeAsync(1); });
      expect(await sheetTab("editor")).toBeEnabled();
      expect(screen.getByTestId("remote-terminal")).toHaveAttribute("data-session-id", "session-tests");
      host.unmount();
      expect(vi.getTimerCount()).toBe(0);
    } finally {
      cleanup();
      vi.useRealTimers();
    }
  });
});

describe("Remote UI Components", () => {
  it("creates a terminal in an empty selected worktree and waits for desktop publication", async () => {
    stubDesktopMatchMedia();
    localStorage.setItem("ferryx_remote_token", "test-token");
    vi.stubGlobal("WebSocket", EventWebSocket);
    let snapshot: { activeContext: { workspaceId: string; worktreeSlug: string; worktreeLabel: string; activeTerminal: { sessionId: string; running: boolean } | null } } = { ...confirmedNoFocusState };
    const request = vi.fn<typeof fetch>(async (_input, init) => {
      if (init?.method === "POST") return jsonResponse({});
      return jsonResponse(snapshot);
    });
    vi.stubGlobal("fetch", ticketed(request));
    await act(async () => { render(<RemoteApp />); });
    await switchToTerminalMode();
    const button = await screen.findByRole("button", { name: "New terminal tab" });
    await waitFor(() => expect(button).toBeEnabled());
    await act(async () => { fireEvent.click(button); });
    expect(request).toHaveBeenCalledWith(expect.stringContaining("/api/v1/workspace/select"), expect.objectContaining({
      method: "POST",
      headers: expect.objectContaining({ Authorization: "Bearer test-token" }),
      body: JSON.stringify({ workspaceId: "api-service", worktreeSlug: "feature/remote-safe", worktreeLabel: "feature/remote-safe", createTerminal: true }),
    }));
    expect(button).toBeDisabled();
    expect(screen.queryByTestId("remote-terminal")).toBeNull();
    snapshot = { ...confirmedNoFocusState, activeContext: { ...confirmedNoFocusState.activeContext, activeTerminal: { sessionId: "created-terminal", running: true } } };
    await act(async () => {
      eventSocket().onmessage?.(new MessageEvent("message", { data: JSON.stringify({ event: "remote_active_selection_changed", payload: snapshot.activeContext }) }));
    });
    expect(screen.getByTestId("remote-terminal")).toHaveAttribute("data-session-id", "created-terminal");
    expect(button).toBeEnabled();
  });

  it("does not confirm creation from an unchanged terminal and reports rejected requests", async () => {
    stubDesktopMatchMedia();
    localStorage.setItem("ferryx_remote_token", "test-token");
    vi.stubGlobal("WebSocket", EventWebSocket);
    const response = deferred<Response>();
    const request = vi.fn<typeof fetch>(async (_input, init) => init?.method === "POST" ? response.promise : jsonResponse(focusedState));
    vi.stubGlobal("fetch", ticketed(request));
    await act(async () => { render(<RemoteApp />); });
    await switchToTerminalMode();
    const button = await screen.findByRole("button", { name: "New terminal tab" });
    await waitFor(() => expect(button).toBeEnabled());
    await act(async () => { fireEvent.click(button); fireEvent.click(button); });
    expect(request.mock.calls.filter(([, init]) => init?.method === "POST")).toHaveLength(1);
    await act(async () => {
      eventSocket().onmessage?.(new MessageEvent("message", { data: JSON.stringify({ event: "remote_active_selection_changed", payload: focusedState.activeContext }) }));
    });
    expect(button).toBeDisabled();
    await act(async () => { response.resolve(jsonResponse({}, false)); });
    expect(screen.getByRole("alert")).toBeInTheDocument();
    expect(button).toBeEnabled();
    expect(screen.getByTestId("remote-terminal")).toHaveAttribute("data-session-id", "focused-terminal");
  });

  it("shrinks the mobile shell on visual viewport resize without a screen-height minimum", async () => {
    localStorage.setItem("ferryx_remote_token", "test-token");
    const viewport = Object.assign(new EventTarget(), { height: 720 });
    vi.stubGlobal("visualViewport", viewport);
    vi.stubGlobal("fetch", ticketed(vi.fn<typeof fetch>().mockResolvedValue(jsonResponse(focusedState))));
    await act(async () => { render(<RemoteApp />); });
    const shell = screen.getByTestId("mobile-top-bar").closest(".remote-app-root");
    expect(shell).toHaveStyle({ height: "720px" });
    act(() => { viewport.height = 320; viewport.dispatchEvent(new Event("resize")); });
    expect(shell).toHaveStyle({ height: "320px" });
    expect(shell).not.toHaveClass("min-h-screen");
  });

  it("pins the shell to the visual viewport offset when iOS scrolls the layout viewport under the keyboard", async () => {
    localStorage.setItem("ferryx_remote_token", "test-token");
    const viewport = Object.assign(new EventTarget(), { height: 720, offsetTop: 0 });
    vi.stubGlobal("visualViewport", viewport);
    vi.stubGlobal("fetch", ticketed(vi.fn<typeof fetch>().mockResolvedValue(jsonResponse(focusedState))));
    await act(async () => { render(<RemoteApp />); });
    const shell = screen.getByTestId("mobile-top-bar").closest(".remote-app-root");
    act(() => { viewport.height = 380; viewport.offsetTop = 260; viewport.dispatchEvent(new Event("scroll")); });
    expect(shell).toHaveStyle({ position: "fixed", top: "260px", height: "380px" });
  });

  it("keeps long workspace identifiers within the vertical worktree picker", async () => {
    localStorage.setItem("ferryx_remote_token", "test-token");
    const workspaceId = "workspace-" + "unbroken".repeat(40);
    vi.stubGlobal("fetch", ticketed(vi.fn<typeof fetch>().mockResolvedValue(jsonResponse({
      activeContext: { workspaceId, activeTerminal: null },
      projects: [{ workspaceId, worktrees: [{ worktreeSlug: "feature", worktreeLabel: "long".repeat(100) }] }],
    }))));
    publishSidebarRows([{ workspaceId, slug: "feature", label: "long".repeat(100), projectLabel: workspaceId }]);
    await act(async () => { render(<RemoteApp />); });
    await openWorktreeDrawer();
    const row = await findSidebarRow(workspaceId, "feature");
    // The tree scrolls vertically only; long project and worktree names truncate in place.
    expect(row.closest(".overflow-y-auto")).toHaveClass("overflow-x-hidden", "min-h-0");
    expect(within(row).getByText("long".repeat(100))).toHaveClass("min-w-0", "truncate");
    const header = screen.getByRole("button", { name: workspaceId });
    // The project label truncates inside a min-w-0 flex item (the monogram header wraps the label
    // and its optional owner line), which is what lets it shrink below its content width.
    const headerLabel = within(header).getByText(workspaceId);
    expect(headerLabel).toHaveClass("truncate");
    expect(headerLabel.parentElement).toHaveClass("min-w-0", "flex-1");
    // The phone renders its New terminal action inside the empty terminal view when no session is open.
    await switchToTerminalMode();
    expect(screen.getByRole("button", { name: "New terminal" })).toBeEnabled();
  });

  it("keeps the hook order stable when a session token is cleared", async () => {
    localStorage.setItem("ferryx_remote_token", "test-token");
    vi.stubGlobal("WebSocket", EventWebSocket);
    vi.stubGlobal("fetch", ticketed(vi.fn<typeof fetch>().mockResolvedValue(jsonResponse(focusedState))));
    await act(async () => { render(<RemoteApp />); });
    await switchToTerminalMode();
    expect(screen.getByTestId("remote-terminal")).toBeInTheDocument();
    // Disconnect drops the session token, so the same mount renders the login
    // screen; a hook declared below that early return changes the hook count.
    await openWorktreeDrawer();
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: "Computers" })); });
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: "Computers" })); });
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: "Remove pairing" })); });
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: "Confirm disconnect" })); });
    expect(screen.getByRole("heading", { name: "Sign in to Ferryx" })).toBeInTheDocument();
    expect(screen.queryByTestId("remote-terminal")).toBeNull();
  });

  it("PairingPage renders the Ferryx Desktop PIN flow", () => {
    render(<PairingPage onPaired={vi.fn()} onContinue={vi.fn()} />);

    const input = screen.getByLabelText("Pairing code");
    expect(input).toHaveAttribute("maxLength", "6");
    expect(screen.getByText(/Ferryx Desktop settings/i)).toBeInTheDocument();
  });

  it("renders the native active-only state as one mirrored terminal without exposing paths", async () => {
    localStorage.setItem("ferryx_remote_token", "test-token");
    vi.stubGlobal(
      "fetch",
      ticketed(vi.fn<typeof fetch>().mockResolvedValue(jsonResponse(currentNativeState))),
    );

    render(<RemoteApp />);
    await switchToTerminalMode();

    const terminal = await screen.findByTestId("remote-terminal");
    expect(terminal).toHaveAttribute("data-session-id", "focused-terminal");
    expect(screen.getAllByTestId("remote-terminal")).toHaveLength(1);
    // The phone header names the checkout; the project name is not repeated under it.
    expect(screen.getByTestId("mobile-top-bar")).toHaveTextContent("main");
    expect(document.body).not.toHaveTextContent("/Users/alice/secret");
  });

  it("renders the current safe server workspace contract without local paths", async () => {
    localStorage.setItem("ferryx_remote_token", "test-token");
    vi.stubGlobal(
      "fetch",
      ticketed(vi.fn<typeof fetch>().mockResolvedValue(jsonResponse(safeServerWorkspaceState))),
    );
    publishSidebarRows([
      { workspaceId: "remote-e2e", slug: "mobile-control" },
      { workspaceId: "other-project", slug: "other-worktree" },
    ]);

    render(<RemoteApp />);
    await switchToTerminalMode();

    expect(await screen.findByTestId("remote-terminal")).toHaveAttribute(
      "data-session-id",
      "focused-terminal",
    );
    // The phone header names the checkout; the project name is not repeated under it.
    expect(screen.getByTestId("mobile-top-bar")).toHaveTextContent("mobile-control");
    await openWorktreeDrawer();
    expect(await findSidebarRow("other-project", "other-worktree")).not.toHaveAttribute("aria-disabled");
    expect(document.body.textContent).not.toMatch(/\/(Users|private|Volumes)\//);
  });

  it("mirrors only the server-declared terminal and safely confirms a context selection", async () => {
    localStorage.setItem("ferryx_remote_token", "test-token");
    const selectionResponse = deferred<Response>();
    const fetchMock = vi
      .fn<typeof fetch>()
      .mockResolvedValueOnce(jsonResponse(focusedState))
      .mockImplementationOnce(() => selectionResponse.promise)
      .mockResolvedValueOnce(jsonResponse(confirmedNoFocusState));
    vi.stubGlobal("fetch", ticketed(fetchMock));
    vi.stubGlobal("WebSocket", EventWebSocket);
    publishSidebarRows([
      { workspaceId: "ferryx-ui", slug: "main" },
      { workspaceId: "api-service", slug: "feature/remote-safe" },
    ]);

    render(<RemoteApp />);
    await switchToTerminalMode();

    const terminal = await screen.findByTestId("remote-terminal");
    expect(terminal).toHaveAttribute("data-session-id", "focused-terminal");
    expect(screen.getAllByTestId("remote-terminal")).toHaveLength(1);
    expect(screen.queryByText(/background-terminal|private-background|Hidden/i)).not.toBeInTheDocument();
    expect(document.body).not.toHaveTextContent("/Users/alice/secret");
    expect(document.body).not.toHaveTextContent("/Volumes/private");

    // The phone header names the checkout; the project name is not repeated under it.
    expect(screen.getByTestId("mobile-top-bar")).toHaveTextContent("main");
    await openWorktreeDrawer();
    fireEvent.click(await findSidebarRow("api-service", "feature/remote-safe"));

    // Picking a worktree dismisses the selector instead of leaving it stuck open.
    expect(screen.queryByRole("dialog", { name: /Workspace context/i })).toBeNull();
    // Scoped to the terminal contract: the selection POST is the 2nd of the workspace calls
    // (the first is the initial state read), whatever any other lane requests.
    expect(workspaceCalls(fetchMock)).toHaveLength(2);
    expect(workspaceCalls(fetchMock)[1]).toMatchObject({
      url: "/api/v1/workspace/select",
      init: expect.objectContaining({
        method: "POST",
        headers: { "Content-Type": "application/json", Authorization: "Bearer test-token" },
        body: JSON.stringify({
          workspaceId: "api-service",
          worktreeSlug: "feature/remote-safe", worktreeLabel: "feature/remote-safe",
        }),
      }),
    });

    await act(async () => {
      selectionResponse.resolve(jsonResponse({ accepted: true }));
      await selectionResponse.promise;
    });

    act(() => {
      eventSocket().onmessage?.(
        new MessageEvent("message", {
          data: JSON.stringify({
            event: "remote_active_selection_changed",
            payload: {
              workspaceId: "api-service",
              worktreeSlug: "feature/remote-safe",
            },
          }),
        }),
      );
    });

    await waitFor(() => {
      // The phone header names the checkout; the project name is not repeated under it.
    expect(screen.getByTestId("mobile-top-bar")).toHaveTextContent("feature/remote-safe");
    });
    // Another worktree opens in Chat; the terminal stays one explicit switch away.
    // On a phone the terminal's tab strip shows only in the terminal view.
    expect(screen.queryByTestId("remote-terminal-tab-strip")).toBeNull();
    await switchToTerminalMode();
    expect(screen.queryByTestId("remote-terminal")).not.toBeInTheDocument();
    expect(screen.getByText("No focused terminal")).toBeInTheDocument();
    // The phone shows the mirror's one empty state (e81e38ea), with its own phone copy.
    expect(screen.getByTestId("remote-terminal-empty")).toHaveTextContent(/Pick a terminal from the tabs above|no terminal open in this worktree/);
    expect(document.body).not.toHaveTextContent("background-terminal");
  });

  it("waits for the desktop active-selection event when the first confirmation read is stale", async () => {
    localStorage.setItem("ferryx_remote_token", "test-token");
    const fetchMock = vi
      .fn<typeof fetch>()
      .mockResolvedValueOnce(jsonResponse(focusedState))
      .mockResolvedValueOnce(jsonResponse({ accepted: true }))
      .mockResolvedValueOnce(jsonResponse(confirmedNoFocusState));
    vi.stubGlobal("fetch", ticketed(fetchMock));
    vi.stubGlobal("WebSocket", EventWebSocket);
    publishSidebarRows([
      { workspaceId: "ferryx-ui", slug: "main" },
      { workspaceId: "api-service", slug: "feature/remote-safe" },
    ]);

    render(<RemoteApp />);
    await switchToTerminalMode();

    await screen.findByTestId("remote-terminal");
    expect(eventSocket().url).toMatch(/\/api\/v1\/events\?ticket=ui-test-ticket$/);
    await openWorktreeDrawer();
    fireEvent.click(await findSidebarRow("api-service", "feature/remote-safe"));

    // The selection POST is in flight; the desktop has not confirmed yet. Counted per endpoint,
    // so the assertion says exactly what it means: one state read and one selection POST.
    await waitFor(() => {
      expect(stateReads(fetchMock)).toHaveLength(1);
      expect(selectCalls(fetchMock)).toHaveLength(1);
    });

    act(() => {
      eventSocket().onmessage?.(
        new MessageEvent("message", {
          data: JSON.stringify({
            event: "remote_active_selection_changed",
            payload: {
              workspaceId: "api-service",
              worktreeSlug: "feature/remote-safe",
              sessionId: "new-focused-terminal",
            },
          }),
        }),
      );
    });

    await waitFor(() => {
      // The phone header names the checkout; the project name is not repeated under it.
    expect(screen.getByTestId("mobile-top-bar")).toHaveTextContent("feature/remote-safe");
    });
  });

  it("recovers from a desktop that never confirms so the picker stays usable", async () => {
    vi.useFakeTimers();
    try {
      localStorage.setItem("ferryx_remote_token", "test-token");
      // The desktop accepts the request over HTTP but never republishes a
      // matching selection, which is exactly what a stale/unreachable desktop
      // listener looks like from the phone.
      const fetchMock = vi
        .fn<typeof fetch>()
        .mockResolvedValueOnce(jsonResponse(focusedState))
        .mockResolvedValueOnce(jsonResponse({ accepted: true }))
        .mockResolvedValue(jsonResponse(focusedState));
      vi.stubGlobal("fetch", ticketed(fetchMock));
      vi.stubGlobal("WebSocket", EventWebSocket);
      publishSidebarRows([
        { workspaceId: "ferryx-ui", slug: "main" },
        { workspaceId: "api-service", slug: "feature/remote-safe" },
      ]);

      render(<RemoteApp />);

      await act(async () => {
        await vi.advanceTimersByTimeAsync(0);
      });
      await openWorktreeDrawer();
      const row = querySidebarRow("api-service", "feature/remote-safe");
      if (!row) throw new Error("api-service / feature/remote-safe row not rendered");
      fireEvent.click(row);

      await act(async () => {
        await vi.advanceTimersByTimeAsync(0);
      });
      expect(fetchMock).toHaveBeenCalledWith(
        expect.stringContaining("/api/v1/workspace/select"),
        expect.anything(),
      );

      // A selection that is never confirmed must not strand the UI forever:
      // the pending lock has to expire so the picker becomes usable again.
      await act(async () => {
        await vi.advanceTimersByTimeAsync(10_000);
      });

      await openWorktreeDrawer();
      const released = querySidebarRow("api-service", "feature/remote-safe");
      expect(released).not.toBeNull();
      expect(released).not.toHaveAttribute("aria-disabled");
    } finally {
      vi.useRealTimers();
    }
  });

  it("refreshes the mirrored terminal after an unsolicited desktop focus change", async () => {
    localStorage.setItem("ferryx_remote_token", "test-token");
    const fetchMock = vi
      .fn<typeof fetch>()
      .mockResolvedValueOnce(jsonResponse(focusedState))
      .mockResolvedValueOnce(jsonResponse(secondFocusedState));
    vi.stubGlobal("fetch", ticketed(fetchMock));
    vi.stubGlobal("WebSocket", EventWebSocket);

    render(<RemoteApp />);
    await switchToTerminalMode();

    captureOnFailure("refreshes the mirrored terminal on unsolicited focus", fetchMock);
    expect(await screen.findByTestId("remote-terminal")).toHaveAttribute(
      "data-session-id",
      "focused-terminal",
    );

    act(() => {
      eventSocket().onmessage?.(
        new MessageEvent("message", {
          data: JSON.stringify({
            event: "remote_active_selection_changed",
            payload: {
              workspaceId: "api-service",
              worktreeSlug: "feature/remote-safe",
              sessionId: "new-focused-terminal",
            },
          }),
        }),
      );
    });

    await waitFor(() => {
      expect(screen.getByTestId("remote-terminal")).toHaveAttribute(
        "data-session-id",
        "new-focused-terminal",
      );
    });
    // The phone header names the checkout; the project name is not repeated under it.
    expect(screen.getByTestId("mobile-top-bar")).toHaveTextContent("feature/remote-safe");
  });

  it("keeps the newest desktop focus when focus events arrive during a refresh", async () => {
    localStorage.setItem("ferryx_remote_token", "test-token");
    const firstFocusRefresh = deferred<Response>();
    const fetchMock = vi
      .fn<typeof fetch>()
      .mockResolvedValueOnce(jsonResponse(focusedState))
      .mockImplementationOnce(() => firstFocusRefresh.promise)
      .mockResolvedValueOnce(jsonResponse(secondFocusedState));
    vi.stubGlobal("fetch", ticketed(fetchMock));
    vi.stubGlobal("WebSocket", EventWebSocket);

    render(<RemoteApp />);
    await switchToTerminalMode();

    await screen.findByTestId("remote-terminal");
    act(() => {
      eventSocket().onmessage?.(
        new MessageEvent("message", {
          data: JSON.stringify({
            event: "remote_active_selection_changed",
            payload: { workspaceId: "ferryx-ui", worktreeSlug: "main" },
          }),
        }),
      );
      eventSocket().onmessage?.(
        new MessageEvent("message", {
          data: JSON.stringify({
            event: "remote_active_selection_changed",
            payload: { workspaceId: "api-service", worktreeSlug: "feature/remote-safe" },
          }),
        }),
      );
    });

    await act(async () => {
      firstFocusRefresh.resolve(jsonResponse(focusedState));
      await firstFocusRefresh.promise;
    });

    await waitFor(() => {
      expect(screen.getByTestId("remote-terminal")).toHaveAttribute(
        "data-session-id",
        "new-focused-terminal",
      );
    });
  });

  it("clears the mirrored terminal when desktop no longer focuses a terminal", async () => {
    localStorage.setItem("ferryx_remote_token", "test-token");
    const fetchMock = vi
      .fn<typeof fetch>()
      .mockResolvedValueOnce(jsonResponse(focusedState))
      .mockResolvedValueOnce(jsonResponse(confirmedNoFocusState));
    vi.stubGlobal("fetch", ticketed(fetchMock));
    vi.stubGlobal("WebSocket", EventWebSocket);

    render(<RemoteApp />);
    await switchToTerminalMode();

    await screen.findByTestId("remote-terminal");
    act(() => {
      eventSocket().onmessage?.(
        new MessageEvent("message", {
          data: JSON.stringify({
            event: "remote_active_selection_changed",
            payload: null,
          }),
        }),
      );
    });

    expect(await screen.findByText("No focused terminal")).toBeInTheDocument();
    expect(screen.queryByTestId("remote-terminal")).not.toBeInTheDocument();
  });

  it("shows no focused terminal when only undeclared background sessions are present", async () => {
    localStorage.setItem("ferryx_remote_token", "test-token");
    vi.stubGlobal(
      "fetch",
      ticketed(vi.fn<typeof fetch>().mockResolvedValue(
        jsonResponse({
          ...confirmedNoFocusState,
          sessions: [focusedState.sessions[1]],
        }),
      )),
    );

    render(<RemoteApp />);
    await switchToTerminalMode();

    expect(await screen.findByText("No focused terminal")).toBeInTheDocument();
    expect(screen.queryByTestId("remote-terminal")).not.toBeInTheDocument();
    expect(document.body).not.toHaveTextContent("background-terminal");
    expect(document.body).not.toHaveTextContent("Hidden /Users/alice/secret shell");
  });

  it("MobileKeyDock dispatches primary key actions and latches modifiers", () => {
    const handleSendKey = vi.fn();
    render(<MobileKeyDock onSendKey={handleSendKey} />);

    fireEvent.click(screen.getByText("Ctrl-C"));
    expect(handleSendKey).toHaveBeenCalledWith("ctrl-c");

    fireEvent.click(screen.getByText("Ctrl"));
    fireEvent.click(screen.getByText("Tab"));
    expect(handleSendKey).toHaveBeenCalledWith("ctrl-tab");
  });

  it("retains legacy authentication without rendering old Orca branding", async () => {
    localStorage.setItem("rorca_remote_token", "legacy-token");
    vi.stubGlobal("fetch", ticketed(vi.fn<typeof fetch>().mockResolvedValue(jsonResponse(confirmedNoFocusState))));

    render(<RemoteApp />);

    // Chat is the default surface and renders its own <header>, so the app shell's header is no
    // longer the only banner landmark. Every banner is checked, which is stricter than before.
    const banners = await screen.findAllByRole("banner");
    expect(banners.length).toBeGreaterThan(0);
    expect(banners.some((banner) => banner.textContent?.includes("Ferryx Remote"))).toBe(true);
    for (const banner of banners) {
      expect(banner.textContent?.toLowerCase()).not.toContain("orca");
    }
  });

  it("sets browser document.title to active tab or terminal title on initial authenticated load", async () => {
    localStorage.setItem("ferryx_remote_token", "test-token");
    const stateWithTabs = {
      ...focusedState,
      activeContext: {
        ...focusedState.activeContext,
        tabId: "tab-2",
        terminalTabs: [
          { id: "tab-1", label: "Editor" },
          { id: "tab-2", label: "Dev Server" },
        ],
      },
    };
    vi.stubGlobal("fetch", ticketed(vi.fn<typeof fetch>().mockResolvedValue(jsonResponse(stateWithTabs))));
    vi.stubGlobal("WebSocket", EventWebSocket);

    render(<RemoteApp />);

    await waitFor(() => {
      expect(document.title).toBe("Dev Server - Ferryx");
    });
  });

  it("does not treat a worktree row id as a terminal tab id", () => {
    const parsed = normalizeRemoteWorkspaceState({
      projects: [
        {
          id: "workspace-1",
          worktrees: [{ id: "worktree-row-1", slug: "feature/fast-switch" }],
        },
      ],
    });

    expect(parsed.options).toContainEqual({
      workspaceId: "workspace-1",
      worktreeSlug: "feature/fast-switch",
      worktreeLabel: "feature/fast-switch",
    });
  });

  it("updates document.title on unsolicited desktop focus and active tab change and falls back to Ferryx", async () => {
    localStorage.setItem("ferryx_remote_token", "test-token");
    const firstState = {
      ...focusedState,
      activeContext: {
        ...focusedState.activeContext,
        tabId: "tab-1",
        terminalTabs: [
          { id: "tab-1", label: "Editor" },
          { id: "tab-2", label: "Dev Server" },
        ],
      },
    };
    const secondState = {
      ...focusedState,
      activeContext: {
        ...focusedState.activeContext,
        tabId: "tab-2",
        terminalTabs: [
          { id: "tab-1", label: "Editor" },
          { id: "tab-2", label: "Dev Server" },
        ],
      },
    };

    const fetchMock = vi
      .fn<typeof fetch>()
      .mockResolvedValueOnce(jsonResponse(firstState))
      .mockResolvedValueOnce(jsonResponse(secondState))
      .mockResolvedValueOnce(jsonResponse(confirmedNoFocusState));
    vi.stubGlobal("fetch", ticketed(fetchMock));
    vi.stubGlobal("WebSocket", EventWebSocket);

    const { unmount } = render(<RemoteApp />);

    await waitFor(() => {
      expect(document.title).toBe("Editor - Ferryx");
    });

    // Unsolicited desktop tab change
    act(() => {
      eventSocket().onmessage?.(
        new MessageEvent("message", {
          data: JSON.stringify({
            event: "remote_active_selection_changed",
            payload: {
              workspaceId: "ferryx-ui",
              worktreeSlug: "main",
              tabId: "tab-2",
            },
          }),
        }),
      );
    });

    await waitFor(() => {
      expect(document.title).toBe("Dev Server - Ferryx");
    });

    // Desktop unfocuses terminal/tab
    act(() => {
      eventSocket().onmessage?.(
        new MessageEvent("message", {
          data: JSON.stringify({
            event: "remote_active_selection_changed",
            payload: null,
          }),
        }),
      );
    });

    await waitFor(() => {
      expect(document.title).toBe("Ferryx");
    });

    unmount();
    expect(document.title).toBe("Ferryx");
  });

  it("resets document.title to Ferryx when unpaired or disconnected", async () => {
    render(<RemoteApp />);
    expect(document.title).toBe("Ferryx");
  });

  it("allows sequential traversal using previous and next terminal tab controls and ordinal indicator", async () => {
    stubDesktopMatchMedia();
    localStorage.setItem("ferryx_remote_token", "test-token");
    const multiTabState1 = {
      ...focusedState,
      activeContext: {
        ...focusedState.activeContext,
        tabId: "tab-1",
        sessionId: "session-tab-1",
        activeTerminal: {
          sessionId: "session-tab-1",
          title: "Editor",
          running: true,
        },
        terminalTabs: [
          { id: "tab-1", label: "Editor" },
          { id: "tab-2", label: "Build" },
          { id: "tab-3", label: "Server" },
        ],
      },
      sessions: [
        { sessionId: "session-tab-1", title: "Editor", workspaceId: "ferryx-ui", worktreeLabel: "main", running: true },
        { sessionId: "session-tab-2", title: "Build", workspaceId: "ferryx-ui", worktreeLabel: "main", running: true },
        { sessionId: "session-tab-3", title: "Server", workspaceId: "ferryx-ui", worktreeLabel: "main", running: true },
      ],
    };
    const multiTabState2 = {
      ...multiTabState1,
      activeContext: {
        ...multiTabState1.activeContext,
        tabId: "tab-2",
        sessionId: "session-tab-2",
        activeTerminal: {
          sessionId: "session-tab-2",
          title: "Build",
          running: true,
        },
      },
    };
    const multiTabState3 = {
      ...multiTabState1,
      activeContext: {
        ...multiTabState1.activeContext,
        tabId: "tab-3",
        sessionId: "session-tab-3",
        activeTerminal: {
          sessionId: "session-tab-3",
          title: "Server",
          running: true,
        },
      },
    };

    const fetchMock = vi
      .fn<typeof fetch>()
      .mockResolvedValueOnce(jsonResponse(multiTabState1))
      .mockResolvedValueOnce(jsonResponse({ accepted: true }))
      .mockResolvedValueOnce(jsonResponse(multiTabState2))
      .mockResolvedValueOnce(jsonResponse({ accepted: true }))
      .mockResolvedValueOnce(jsonResponse(multiTabState3))
      .mockResolvedValueOnce(jsonResponse({ accepted: true }))
      .mockResolvedValueOnce(jsonResponse(multiTabState2));

    vi.stubGlobal("fetch", ticketed(fetchMock));
    vi.stubGlobal("WebSocket", EventWebSocket);

    render(<RemoteApp />);
    await switchToTerminalMode();

    const terminal = await screen.findByTestId("remote-terminal");
    expect(terminal).toHaveAttribute("data-session-id", "session-tab-1");

    // Ordinal indicator
    await screen.findByRole("tablist", { name: /terminal tabs/i });
    expect(screen.getByText("1 / 3")).toBeInTheDocument();

    const prevBtn = screen.getByRole("button", { name: /Previous terminal tab/i });
    const nextBtn = screen.getByRole("button", { name: /Next terminal tab/i });
    expect(prevBtn).toBeDisabled();
    expect(nextBtn).toBeEnabled();

    // Traverse to next tab (tab-2)
    fireEvent.click(nextBtn);

    // The traversal's own selections, scoped to the terminal contract's endpoints so their
    // order is the order the test drove, not the order any other lane happened to request in.
    expect(selectCalls(fetchMock)[0]).toMatchObject({
      url: "/api/v1/workspace/select",
      init: expect.objectContaining({
        method: "POST",
        headers: { "Content-Type": "application/json", Authorization: "Bearer test-token" },
        body: JSON.stringify({
          workspaceId: "ferryx-ui",
          worktreeSlug: "main", worktreeLabel: "main",
          tabId: "tab-2",
        }),
      }),
    });

    // Simulate desktop focus event
    act(() => {
      eventSocket().onmessage?.(
        new MessageEvent("message", {
          data: JSON.stringify({
            event: "remote_active_selection_changed",
            payload: {
              workspaceId: "ferryx-ui",
              worktreeSlug: "main",
              tabId: "tab-2",
              sessionId: "session-tab-2",
            },
          }),
        }),
      );
    });

    await waitFor(() => {
      expect(screen.getByTestId("remote-terminal")).toHaveAttribute(
        "data-session-id",
        "session-tab-2",
      );
    });
    expect(screen.getByText("2 / 3")).toBeInTheDocument();
    expect(prevBtn).toBeEnabled();
    expect(nextBtn).toBeEnabled();

    // Traverse to next tab (tab-3)
    fireEvent.click(nextBtn);

    expect(selectCalls(fetchMock)[1]).toMatchObject({
      url: "/api/v1/workspace/select",
      init: expect.objectContaining({
        method: "POST",
        body: JSON.stringify({
          workspaceId: "ferryx-ui",
          worktreeSlug: "main", worktreeLabel: "main",
          tabId: "tab-3",
        }),
      }),
    });

    act(() => {
      eventSocket().onmessage?.(
        new MessageEvent("message", {
          data: JSON.stringify({
            event: "remote_active_selection_changed",
            payload: {
              workspaceId: "ferryx-ui",
              worktreeSlug: "main",
              tabId: "tab-3",
              sessionId: "session-tab-3",
            },
          }),
        }),
      );
    });

    await waitFor(() => {
      expect(screen.getByTestId("remote-terminal")).toHaveAttribute(
        "data-session-id",
        "session-tab-3",
      );
    });
    expect(screen.getByText("3 / 3")).toBeInTheDocument();
    expect(prevBtn).toBeEnabled();
    expect(nextBtn).toBeDisabled();

    // Traverse back to previous tab (tab-2)
    fireEvent.click(prevBtn);

    expect(selectCalls(fetchMock)[2]).toMatchObject({
      url: "/api/v1/workspace/select",
      init: expect.objectContaining({
        method: "POST",
        body: JSON.stringify({
          workspaceId: "ferryx-ui",
          worktreeSlug: "main", worktreeLabel: "main",
          tabId: "tab-2",
        }),
      }),
    });

    act(() => {
      eventSocket().onmessage?.(
        new MessageEvent("message", {
          data: JSON.stringify({
            event: "remote_active_selection_changed",
            payload: {
              workspaceId: "ferryx-ui",
              worktreeSlug: "main",
              tabId: "tab-2",
              sessionId: "session-tab-2",
            },
          }),
        }),
      );
    });

    await waitFor(() => {
      expect(screen.getByTestId("remote-terminal")).toHaveAttribute(
        "data-session-id",
        "session-tab-2",
      );
    });
    expect(screen.getByText("2 / 3")).toBeInTheDocument();
    expect(prevBtn).toBeEnabled();
    expect(nextBtn).toBeEnabled();
  });

  it("renders safe tab items under active worktree and dispatches tab switch request", async () => {
    localStorage.setItem("ferryx_remote_token", "test-token");
    const stateWithTabs = {
      ...focusedState,
      activeContext: {
        ...focusedState.activeContext,
        tabId: "tab-1",
        terminalTabs: [
          { id: "tab-1", label: "Editor" },
          { id: "tab-2", label: "Dev Server" },
          { id: "tab-3", label: "/Users/secret/path/run" },
        ],
      },
    };

    const fetchMock = vi.fn<typeof fetch>().mockResolvedValue(jsonResponse(stateWithTabs));
    vi.stubGlobal("fetch", ticketed(fetchMock));
    vi.stubGlobal("WebSocket", EventWebSocket);

    render(<RemoteApp />);
    await switchToTerminalMode();

    await screen.findByTestId("remote-terminal");

    const sheet = await openWorktreeSheet();
    expect(sheet).toBeInTheDocument();

    const editorTab = within(sheet).getByRole("button", { name: /editor/i });
    const devServerTab = within(sheet).getByRole("button", { name: /dev server/i });
    expect(editorTab).toHaveAttribute("aria-current", "true");
    expect(devServerTab).not.toHaveAttribute("aria-current");

    expect(within(sheet).queryByText("/Users/secret/path/run")).not.toBeInTheDocument();
    expect(within(sheet).getByText("Terminal")).toBeInTheDocument();

    fireEvent.click(devServerTab);

    await waitFor(() => {
      expect(fetchMock).toHaveBeenCalledWith(
        expect.stringContaining("/api/v1/workspace/select"),
        expect.objectContaining({
          method: "POST",
          body: JSON.stringify({
            workspaceId: "ferryx-ui",
            worktreeSlug: "main", worktreeLabel: "main",
            tabId: "tab-2",
          }),
        }),
      );
    });
  });

  it("cycles published terminal tabs only after Desktop confirms the selected tab", async () => {
    stubDesktopMatchMedia();
    localStorage.setItem("ferryx_remote_token", "test-token");
    const editorState = {
      ...focusedState,
      activeContext: {
        ...focusedState.activeContext,
        activeTerminal: {
          sessionId: "focused-terminal",
          title: "Editor",
          running: true,
        },
        tabId: "tab-1",
        terminalTabs: [
          { id: "tab-1", label: "Editor" },
          { id: "tab-2", label: "Dev Server" },
          { id: "tab-3", label: "Tests" },
        ],
      },
    };
    const devServerState = {
      ...editorState,
      activeContext: {
        ...editorState.activeContext,
        activeTerminal: {
          sessionId: "dev-server-terminal",
          title: "Dev Server",
          running: true,
        },
        tabId: "tab-2",
      },
      sessions: [
        {
          sessionId: "dev-server-terminal",
          workspaceId: "ferryx-ui",
          worktreeLabel: "main",
          running: true,
        },
      ],
    };
    const fetchMock = vi
      .fn<typeof fetch>()
      .mockResolvedValueOnce(jsonResponse(editorState))
      .mockResolvedValueOnce(jsonResponse({ accepted: true }))
      .mockResolvedValueOnce(jsonResponse(devServerState))
      .mockResolvedValueOnce(jsonResponse({ accepted: true }))
      .mockResolvedValueOnce(jsonResponse(editorState));
    vi.stubGlobal("fetch", ticketed(fetchMock));
    vi.stubGlobal("WebSocket", EventWebSocket);

    render(<RemoteApp />);
    await switchToTerminalMode();

    expect(await screen.findByTestId("remote-terminal")).toHaveAttribute(
      "data-session-id",
      "focused-terminal",
    );
    await screen.findByRole("tablist", { name: /terminal tabs/i });
    expect(screen.getByLabelText("Terminal position: Tab 1 of 3")).toHaveTextContent("1 / 3");

    fireEvent.click(screen.getByRole("button", { name: "Next terminal tab" }));

    await waitFor(() => {
      expect(fetchMock).toHaveBeenCalledWith(
        expect.stringContaining("/api/v1/workspace/select"),
        expect.objectContaining({
          body: JSON.stringify({
            workspaceId: "ferryx-ui",
            worktreeSlug: "main", worktreeLabel: "main",
            tabId: "tab-2",
          }),
        }),
      );
    });
    expect(screen.getByTestId("remote-terminal")).toHaveAttribute(
      "data-session-id",
      "focused-terminal",
    );

    act(() => {
      eventSocket().onmessage?.(
        new MessageEvent("message", {
          data: JSON.stringify({
            event: "remote_active_selection_changed",
            payload: { workspaceId: "ferryx-ui", worktreeSlug: "main", tabId: "tab-2" },
          }),
        }),
      );
    });

    await waitFor(() => {
      expect(screen.getByTestId("remote-terminal")).toHaveAttribute(
        "data-session-id",
        "dev-server-terminal",
      );
    });
    expect(screen.getByLabelText("Terminal position: Tab 2 of 3")).toHaveTextContent("2 / 3");

    fireEvent.click(screen.getByRole("button", { name: "Previous terminal tab" }));

    await waitFor(() => {
      expect(fetchMock).toHaveBeenCalledWith(
        expect.stringContaining("/api/v1/workspace/select"),
        expect.objectContaining({
          body: JSON.stringify({
            workspaceId: "ferryx-ui",
            worktreeSlug: "main", worktreeLabel: "main",
            tabId: "tab-1",
          }),
        }),
      );
    });

    act(() => {
      eventSocket().onmessage?.(
        new MessageEvent("message", {
          data: JSON.stringify({
            event: "remote_active_selection_changed",
            payload: { workspaceId: "ferryx-ui", worktreeSlug: "main", tabId: "tab-1" },
          }),
        }),
      );
    });

    await waitFor(() => {
      expect(screen.getByTestId("remote-terminal")).toHaveAttribute(
        "data-session-id",
        "focused-terminal",
      );
    });
    expect(screen.getByLabelText("Terminal position: Tab 1 of 3")).toHaveTextContent("1 / 3");
  });

  it("retains authorization across normal page reload when server returns transient error", async () => {
    localStorage.setItem("ferryx_remote_token", "paired-device-token");
    const fetchMock = vi.fn<typeof fetch>().mockResolvedValue(jsonResponse({ error: "gateway busy" }, false));
    vi.stubGlobal("fetch", ticketed(fetchMock));

    render(<RemoteApp />);

    // Wait for the fetch attempt
    await waitFor(() => expect(fetchMock).toHaveBeenCalled());

    // Authorization token must NOT be cleared from localStorage on non-401/403 failure
    expect(localStorage.getItem(`ferryx_remote_token_local:${window.location.origin}`)).toBe("paired-device-token");
    expect(screen.queryByPlaceholderText(/6-digit PIN/i)).not.toBeInTheDocument();
  });

  // Plan ordering constraint (.omo/plans/account-issued-remote-grants.md): browser account attach retired the PIN surface in favour of the account sign-in surface.
  it("returns to the account sign-in surface when the session token is revoked (401)", async () => {
    localStorage.setItem("ferryx_remote_token", "revoked-device-token");
    const fetchMock = vi.fn<typeof fetch>().mockResolvedValue({
      ok: false,
      status: 401,
      json: vi.fn(async () => ({ error: "Invalid or revoked token" })),
    } as unknown as Response);
    vi.stubGlobal("fetch", ticketed(fetchMock));

    render(<RemoteApp />);

    // Must navigate to account sign-in surface and clear token
    expect(await screen.findByRole("heading", { name: /Sign in to Ferryx/i })).toBeInTheDocument();
    expect(screen.getByPlaceholderText("name@example.com")).toBeInTheDocument();
    expect(localStorage.getItem("ferryx_remote_token")).toBeNull();
  });

  it("normalizeRemoteWorkspaceState parses activityState, agentType, and attention and drops invalid values defensively", () => {
    const rawState = {
      activeWorkspaceId: "project-1",
      activeContext: {
        workspaceId: "project-1",
        worktreeSlug: "wt-main",
        worktreeLabel: "main",
        tabId: "tab-1",
        terminalTabs: [
          { id: "tab-1", label: "Claude Agent", activityState: "working", agentType: "claude" },
          { id: "tab-2", label: "Codex Agent", activityState: "waiting", agentType: "codex" },
          { id: "tab-3", label: "Omo Agent", activityState: "done", agentType: "omo" },
          { id: "tab-4", label: "Invalid State", activityState: "unknown_state", agentType: "/bin/sh" },
          { id: "tab-5", label: "Invalid State 2", activityState: "starting", agentType: "copilot" },
        ],
      },
      projects: [
        {
          workspaceId: "project-1",
          worktrees: [
            { worktreeSlug: "wt-main", worktreeLabel: "main", attention: "waiting" },
            { worktreeSlug: "wt-feature", worktreeLabel: "feature", attention: "working" },
            { worktreeSlug: "wt-done", worktreeLabel: "done-wt", attention: "done" },
            { worktreeSlug: "wt-invalid", worktreeLabel: "invalid-wt", attention: "unsupported" },
          ],
        },
      ],
      worktrees: [
        { worktreeSlug: "wt-main", worktreeLabel: "main", attention: "waiting" },
      ],
      sessions: [],
    };

    const model = normalizeRemoteWorkspaceState(rawState);
    const tabs = model.context.terminalTabs!;
    expect(tabs).toHaveLength(5);
    expect(tabs[0]).toEqual({ id: "tab-1", label: "Claude Agent", activityState: "working", agentType: "claude" });
    expect(tabs[1]).toEqual({ id: "tab-2", label: "Codex Agent", activityState: "waiting", agentType: "codex" });
    expect(tabs[2]).toEqual({ id: "tab-3", label: "Omo Agent", activityState: "done", agentType: "omo" });
    expect(tabs[3]).toEqual({ id: "tab-4", label: "Invalid State" });
    expect(tabs[4]).toEqual({ id: "tab-5", label: "Invalid State 2", agentType: "copilot" });

    const mainOpt = model.options.find((opt) => opt.worktreeSlug === "wt-main");
    expect(mainOpt?.attention).toBe("waiting");

    const featOpt = model.options.find((opt) => opt.worktreeSlug === "wt-feature");
    expect(featOpt?.attention).toBe("working");

    const doneOpt = model.options.find((opt) => opt.worktreeSlug === "wt-done");
    expect(doneOpt?.attention).toBe("done");

    const invalidOpt = model.options.find((opt) => opt.worktreeSlug === "wt-invalid");
    expect(invalidOpt?.attention).toBeUndefined();
  });

  it("keeps running false for a declared exited terminal and its published tab", () => {
    const model = normalizeRemoteWorkspaceState({
      activeWorkspaceId: "project-1",
      activeContext: {
        workspaceId: "project-1",
        sessionId: "pty-exited",
        tabId: "tab-exited",
        terminalTabs: [{
          id: "tab-exited",
          label: "claude",
          sessionId: "pty-exited",
          agentType: "claude",
          running: false,
          providerSession: { key: "session_id", id: "prov-exited" },
        }],
      },
      sessions: [],
    });
    expect(model.context.activeTerminal).toEqual({
      sessionId: "pty-exited",
      running: false,
    });
    expect(model.context.terminalTabs?.[0]).toMatchObject({
      id: "tab-exited",
      sessionId: "pty-exited",
      running: false,
      providerSession: { key: "session_id", id: "prov-exited" },
    });
  });

  it("binds an exited focused tab when the selection session id is absent and ignores a standby id", () => {
    const bound = normalizeRemoteWorkspaceState({
      activeContext: {
        workspaceId: "project-1",
        sessionId: null,
        tabId: "tab-exited",
        terminalTabs: [{
          id: "tab-exited",
          label: "claude",
          sessionId: "pty-real",
          running: false,
        }],
      },
    });
    expect(bound.context.activeTerminal).toEqual({ sessionId: "pty-real", running: false });
    const standby = normalizeRemoteWorkspaceState({
      activeContext: {
        workspaceId: "project-1",
        sessionId: "standby:tab-exited",
        tabId: "tab-exited",
        terminalTabs: [{
          id: "tab-exited",
          label: "claude",
          sessionId: "standby:tab-exited",
          running: false,
        }],
      },
    });
    expect(standby.context.activeTerminal).toBeNull();
  });

  it("tab strip renders state indicators for waiting and working tabs discoverable by accessible name", async () => {
    stubDesktopMatchMedia();
    localStorage.setItem("ferryx_remote_token", "test-token");
    const stateWithActivity = {
      ...focusedState,
      activeContext: {
        ...focusedState.activeContext,
        tabId: "tab-1",
        terminalTabs: [
          { id: "tab-1", label: "Editor", activityState: "working" },
          { id: "tab-2", label: "Dev Server", activityState: "waiting" },
          { id: "tab-3", label: "Tests" },
        ],
      },
    };
    vi.stubGlobal("fetch", ticketed(vi.fn<typeof fetch>().mockResolvedValue(jsonResponse(stateWithActivity))));
    vi.stubGlobal("WebSocket", EventWebSocket);

    render(<RemoteApp />);
    await switchToTerminalMode();

    await screen.findByTestId("remote-terminal");

    const tablist = await screen.findByRole("tablist", { name: /terminal tabs/i });
    expect(tablist).toBeInTheDocument();

    const workingTab = within(tablist).getByRole("tab", { name: /editor.*working/i });
    expect(workingTab).toBeInTheDocument();
    expect(within(workingTab).getByTestId("tab-working-indicator")).toBeInTheDocument();

    const waitingTab = within(tablist).getByRole("tab", { name: /dev server.*waiting/i });
    expect(waitingTab).toBeInTheDocument();
    expect(within(waitingTab).getByTestId("tab-waiting-indicator")).toBeInTheDocument();
  });

  it("lists a published terminal pane even when the desktop has nothing focused", async () => {
    localStorage.setItem("ferryx_remote_token", "test-token");
    const inventoryWithoutFocus = {
      ...focusedState,
      activeContext: {
        workspaceId: "ferryx-ui",
        worktreeSlug: "main",
        worktreeLabel: "main",
        terminalTabs: [{ id: "tab-1", label: "Editor", worktreeSlug: "main", worktreeLabel: "main" }],
      },
    };
    vi.stubGlobal("fetch", ticketed(vi.fn<typeof fetch>().mockResolvedValue(jsonResponse(inventoryWithoutFocus))));
    vi.stubGlobal("WebSocket", EventWebSocket);

    render(<RemoteApp />);
    await switchToTerminalMode();

    const sheet = await openWorktreeSheet();
    // One entry is enough to render the list, and no mirrored terminal is required to browse it.
    const rows = within(sheet).getAllByRole("button").filter((el) => el.dataset.testid?.startsWith("session-switcher-tab-"));
    expect(rows).toHaveLength(1);
    expect(within(sheet).getByRole("button", { name: /editor/i })).toBeInTheDocument();
    expect(screen.queryByTestId("remote-terminal")).not.toBeInTheDocument();
    expect(screen.getByText("No focused terminal")).toBeInTheDocument();
  });

  it("selects a pane from another worktree using that pane's own worktree", async () => {
    localStorage.setItem("ferryx_remote_token", "test-token");
    const crossWorktreeState = {
      ...focusedState,
      activeContext: {
        ...focusedState.activeContext,
        tabId: "tab-1",
        terminalTabs: [
          { id: "tab-1", label: "Editor", worktreeSlug: "main", worktreeLabel: "main" },
          {
            id: "tab-2::leaf-b",
            label: "Build (2)",
            worktreeSlug: "feature/remote-safe",
            worktreeLabel: "feature/remote-safe",
          },
        ],
      },
    };
    const fetchMock = vi.fn<typeof fetch>().mockResolvedValue(jsonResponse(crossWorktreeState));
    vi.stubGlobal("fetch", ticketed(fetchMock));
    vi.stubGlobal("WebSocket", EventWebSocket);

    render(<RemoteApp />);
    await switchToTerminalMode();

    const sheet = await openWorktreeSheet();
    fireEvent.click(within(sheet).getByRole("button", { name: /build.*feature\/remote-safe/i }));

    await waitFor(() =>
      expect(fetchMock).toHaveBeenCalledWith(
        "/api/v1/workspace/select",
        expect.objectContaining({
          method: "POST",
          // The pane's own worktree travels with the request; the mirrored context is not assumed.
          body: JSON.stringify({
            workspaceId: "ferryx-ui",
            worktreeSlug: "feature/remote-safe", worktreeLabel: "feature/remote-safe",
            tabId: "tab-2::leaf-b",
          }),
        }),
      ),
    );
  });

  it("tab strip renders brand logo image for supported agentType and fallback terminal icon for unknown/missing agentType", async () => {
    stubDesktopMatchMedia();
    localStorage.setItem("ferryx_remote_token", "test-token");
    const stateWithAgents = {
      ...focusedState,
      activeContext: {
        ...focusedState.activeContext,
        tabId: "tab-1",
        terminalTabs: [
          { id: "tab-1", label: "Claude Agent", agentType: "claude" },
          { id: "tab-2", label: "Unknown Agent", agentType: "unsupported-tool" },
          { id: "tab-3", label: "Plain Terminal" },
        ],
      },
    };
    vi.stubGlobal("fetch", ticketed(vi.fn<typeof fetch>().mockResolvedValue(jsonResponse(stateWithAgents))));
    vi.stubGlobal("WebSocket", EventWebSocket);

    render(<RemoteApp />);
    await switchToTerminalMode();

    await screen.findByTestId("remote-terminal");

    const tablist = await screen.findByRole("tablist", { name: /terminal tabs/i });
    const claudeTab = within(tablist).getByRole("tab", { name: /claude agent/i });
    const unknownTab = within(tablist).getByRole("tab", { name: /unknown agent/i });
    const plainTab = within(tablist).getByRole("tab", { name: /plain terminal/i });

    // Claude tab has img with claude logo
    const claudeImg = within(claudeTab).getByTestId("tab-agent-icon");
    expect(claudeImg).toHaveAttribute("src", resolveAgentLogo("claude")!);
    expect(claudeImg).toHaveAttribute("data-agent-type", "claude");
    expect(within(claudeTab).queryByTestId("tab-terminal-icon")).not.toBeInTheDocument();

    // Unknown agent and plain tab do not have agent logo img, they have terminal fallback icon
    const unknownIcon = within(unknownTab).getByTestId("tab-terminal-icon");
    expect(unknownIcon).toBeInTheDocument();
    expect(within(unknownTab).queryByTestId("tab-agent-icon")).not.toBeInTheDocument();

    const plainIcon = within(plainTab).getByTestId("tab-terminal-icon");
    expect(plainIcon).toBeInTheDocument();
    expect(within(plainTab).queryByTestId("tab-agent-icon")).not.toBeInTheDocument();
  });

  it("context selector shows each worktree's declared attention in its row state", async () => {
    localStorage.setItem("ferryx_remote_token", "test-token");
    const stateWithAttention = {
      ...focusedState,
      projects: [
        {
          workspaceId: "ferryx-ui",
          worktrees: [
            { worktreeSlug: "main", worktreeLabel: "main", attention: "waiting" },
          ],
        },
        {
          workspaceId: "api-service",
          worktrees: [
            { worktreeSlug: "feature/remote-safe", worktreeLabel: "feature/remote-safe", attention: "working" },
          ],
        },
      ],
    };
    vi.stubGlobal("fetch", ticketed(vi.fn<typeof fetch>().mockResolvedValue(jsonResponse(stateWithAttention))));
    vi.stubGlobal("WebSocket", EventWebSocket);
    publishSidebarRows([
      { workspaceId: "ferryx-ui", slug: "main" },
      { workspaceId: "api-service", slug: "feature/remote-safe" },
    ]);

    render(<RemoteApp />);
    await switchToTerminalMode();

    await screen.findByTestId("remote-terminal");

    await openWorktreeDrawer();
    // Each worktree row carries the attention its gateway declared in the shared state slot.
    const waitingOption = await findSidebarRow("ferryx-ui", "main");
    await waitFor(() => expect(waitingOption.querySelector('[data-status-state="waiting"]')).not.toBeNull());
    const workingOption = await findSidebarRow("api-service", "feature/remote-safe");
    expect(workingOption.querySelector('[data-status-state="working"]')).not.toBeNull();
    expect(workingOption.querySelector('[data-status-state="waiting"]')).toBeNull();
  });

  it("immediately remounts RemoteTerminal to session when selecting a tab with sessionId before confirmation", async () => {
    localStorage.setItem("ferryx_remote_token", "test-token");
    const selectionResponse = deferred<Response>();
    const stateWithSessions = {
      ...focusedState,
      activeContext: {
        ...focusedState.activeContext,
        activeTerminal: {
          sessionId: "session-editor",
          title: "Editor",
          running: true,
        },
        tabId: "tab-1",
        terminalTabs: [
          { id: "tab-1", label: "Editor", sessionId: "session-editor" },
          { id: "tab-2", label: "Dev Server", sessionId: "session-dev" },
        ],
      },
    };
    const switchedState = {
      ...stateWithSessions,
      activeContext: {
        ...stateWithSessions.activeContext,
        activeTerminal: {
          sessionId: "session-dev",
          title: "Dev Server",
          running: true,
        },
        tabId: "tab-2",
      },
    };
    const fetchMock = vi
      .fn<typeof fetch>()
      .mockResolvedValueOnce(jsonResponse(stateWithSessions))
      .mockImplementationOnce(() => selectionResponse.promise)
      .mockResolvedValueOnce(jsonResponse(switchedState));
    vi.stubGlobal("fetch", ticketed(fetchMock));
    vi.stubGlobal("WebSocket", EventWebSocket);

    render(<RemoteApp />);
    await switchToTerminalMode();

    const terminal = await screen.findByTestId("remote-terminal");
    expect(terminal).toHaveAttribute("data-session-id", "session-editor");

    const sheet = await openWorktreeSheet();
    const devTab = within(sheet).getByRole("button", { name: /dev server/i });

    // Click dev server tab
    fireEvent.click(devTab);

    const optimisticTerminal = screen.getByTestId("remote-terminal");
    expect(optimisticTerminal).toHaveAttribute("data-session-id", "session-dev");
    const optimisticInstanceId = optimisticTerminal.getAttribute("data-instance-id");
    fireEvent.doubleClick(optimisticTerminal);

    // Tab buttons should be disabled during pending selection
    expect(await sheetTab("Dev Server")).toBeDisabled();

    // Resolve POST request
    await act(async () => {
      selectionResponse.resolve(jsonResponse({ accepted: true }));
      await selectionResponse.promise;
    });

    // RemoteTerminal is still on session-dev
    expect(screen.getByTestId("remote-terminal")).toHaveAttribute("data-session-id", "session-dev");

    // Desktop confirms selection via WebSocket event
    act(() => {
      eventSocket().onmessage?.(
        new MessageEvent("message", {
          data: JSON.stringify({
            event: "remote_active_selection_changed",
            payload: {
              workspaceId: "ferryx-ui",
              worktreeSlug: "main",
              tabId: "tab-2",
            },
          }),
        }),
      );
    });

    await waitFor(async () => {
      expect(await sheetTab("Dev Server")).toBeEnabled();
    });
    expect(screen.getByTestId("remote-terminal")).toHaveAttribute("data-session-id", "session-dev");
    expect(screen.getByTestId("remote-terminal")).toHaveAttribute(
      "data-instance-id",
      optimisticInstanceId,
    );
  });

  it("remounts the optimistic terminal after confirmation when its socket closed before opening", async () => {
    localStorage.setItem("ferryx_remote_token", "test-token");
    const stateWithSessions = {
      ...focusedState,
      activeContext: {
        ...focusedState.activeContext,
        activeTerminal: { sessionId: "session-editor", running: true },
        tabId: "tab-1",
        terminalTabs: [
          { id: "tab-1", label: "Editor", sessionId: "session-editor" },
          { id: "tab-2", label: "Dev Server", sessionId: "session-dev" },
        ],
      },
    };
    const switchedState = {
      ...stateWithSessions,
      activeContext: {
        ...stateWithSessions.activeContext,
        activeTerminal: { sessionId: "session-dev", running: true },
        tabId: "tab-2",
      },
    };
    vi.stubGlobal("fetch", ticketed(vi
      .fn<typeof fetch>()
      .mockResolvedValueOnce(jsonResponse(stateWithSessions))
      .mockResolvedValueOnce(jsonResponse({ accepted: true }))
      .mockResolvedValueOnce(jsonResponse(switchedState))));
    vi.stubGlobal("WebSocket", EventWebSocket);

    render(<RemoteApp />);
    await switchToTerminalMode();
    await screen.findByTestId("remote-terminal");
    fireEvent.click(within(await openWorktreeSheet()).getByRole("button", { name: /dev server/i }));

    const optimisticTerminal = screen.getByTestId("remote-terminal");
    const optimisticInstanceId = optimisticTerminal.getAttribute("data-instance-id");
    fireEvent.click(optimisticTerminal);

    act(() => {
      eventSocket().onmessage?.(new MessageEvent("message", {
        data: JSON.stringify({
          event: "remote_active_selection_changed",
          payload: { workspaceId: "ferryx-ui", worktreeSlug: "main", tabId: "tab-2" },
        }),
      }));
    });

    await waitFor(() => {
      expect(screen.getByTestId("remote-terminal")).not.toHaveAttribute(
        "data-instance-id",
        optimisticInstanceId,
      );
    });
    expect(screen.getByTestId("remote-terminal")).toHaveAttribute("data-session-id", "session-dev");
  });

  it("remounts on confirmation when the optimistic socket opened and then closed", async () => {
    localStorage.setItem("ferryx_remote_token", "test-token");
    const stateWithSessions = {
      ...focusedState,
      activeContext: {
        ...focusedState.activeContext,
        activeTerminal: { sessionId: "session-editor", running: true },
        tabId: "tab-1",
        terminalTabs: [
          { id: "tab-1", label: "Editor", sessionId: "session-editor" },
          { id: "tab-2", label: "Dev Server", sessionId: "session-dev" },
        ],
      },
    };
    const switchedState = {
      ...stateWithSessions,
      activeContext: {
        ...stateWithSessions.activeContext,
        activeTerminal: { sessionId: "session-dev", running: true },
        tabId: "tab-2",
      },
    };
    vi.stubGlobal("fetch", ticketed(vi
      .fn<typeof fetch>()
      .mockResolvedValueOnce(jsonResponse(stateWithSessions))
      .mockResolvedValueOnce(jsonResponse({ accepted: true }))
      .mockResolvedValueOnce(jsonResponse(switchedState))));
    vi.stubGlobal("WebSocket", EventWebSocket);

    render(<RemoteApp />);
    await switchToTerminalMode();
    await screen.findByTestId("remote-terminal");
    fireEvent.click(within(await openWorktreeSheet()).getByRole("button", { name: /dev server/i }));

    const optimisticTerminal = screen.getByTestId("remote-terminal");
    const optimisticInstanceId = optimisticTerminal.getAttribute("data-instance-id");
    fireEvent.doubleClick(optimisticTerminal);
    fireEvent.click(optimisticTerminal);

    act(() => {
      eventSocket().onmessage?.(new MessageEvent("message", {
        data: JSON.stringify({
          event: "remote_active_selection_changed",
          payload: { workspaceId: "ferryx-ui", worktreeSlug: "main", tabId: "tab-2" },
        }),
      }));
    });

    await waitFor(() => {
      expect(screen.getByTestId("remote-terminal")).not.toHaveAttribute(
        "data-instance-id",
        optimisticInstanceId,
      );
    });
  });

  it("remounts when the optimistic socket reports its failed handshake after confirmation", async () => {
    localStorage.setItem("ferryx_remote_token", "test-token");
    const stateWithSessions = {
      ...focusedState,
      activeContext: {
        ...focusedState.activeContext,
        activeTerminal: { sessionId: "session-editor", running: true },
        tabId: "tab-1",
        terminalTabs: [
          { id: "tab-1", label: "Editor", sessionId: "session-editor" },
          { id: "tab-2", label: "Dev Server", sessionId: "session-dev" },
        ],
      },
    };
    const switchedState = {
      ...stateWithSessions,
      activeContext: {
        ...stateWithSessions.activeContext,
        activeTerminal: { sessionId: "session-dev", running: true },
        tabId: "tab-2",
      },
    };
    vi.stubGlobal("fetch", ticketed(vi
      .fn<typeof fetch>()
      .mockResolvedValueOnce(jsonResponse(stateWithSessions))
      .mockResolvedValueOnce(jsonResponse({ accepted: true }))
      .mockResolvedValueOnce(jsonResponse(switchedState))));
    vi.stubGlobal("WebSocket", EventWebSocket);

    render(<RemoteApp />);
    await switchToTerminalMode();
    await screen.findByTestId("remote-terminal");
    fireEvent.click(within(await openWorktreeSheet()).getByRole("button", { name: /dev server/i }));

    const optimisticTerminal = screen.getByTestId("remote-terminal");
    const optimisticInstanceId = optimisticTerminal.getAttribute("data-instance-id");
    act(() => {
      eventSocket().onmessage?.(new MessageEvent("message", {
        data: JSON.stringify({
          event: "remote_active_selection_changed",
          payload: { workspaceId: "ferryx-ui", worktreeSlug: "main", tabId: "tab-2" },
        }),
      }));
    });

    const devServerPane = within(await openWorktreeSheet()).getByRole("button", { name: /dev server/i });
    await waitFor(() => {
      expect(devServerPane).toBeEnabled();
    });
    expect(screen.getByTestId("remote-terminal")).toHaveAttribute(
      "data-instance-id",
      optimisticInstanceId,
    );

    fireEvent.click(screen.getByTestId("remote-terminal"));
    // Attribution (Task 7/8): Stale pre-Task-7/8 test expected parent RemoteApp to remount RemoteTerminal
    // on socket closure. Under approved Task 7/8 recovery contract, RemoteTerminal owns its own indefinite
    // recovery loop; once selection is confirmed, RemoteApp retains the existing terminal instance (preventing
    // duplicate socket mounts/state teardown) and retains the active session binding.
    expect(screen.getByTestId("remote-terminal")).toHaveAttribute(
      "data-instance-id",
      optimisticInstanceId,
    );
    expect(screen.getByTestId("remote-terminal")).toHaveAttribute("data-session-id", "session-dev");
  });

  // Attribution (Task 7/8): Stale pre-Task-7/8 test expected second socket closure to test remount cap.
  // Under approved Task 7/8 recovery contract, RemoteTerminal owns indefinite recovery without parent
  // remounting; repeated closures retain the mounted terminal instance and session binding.
  it("retains terminal instance and session binding across repeated socket closures without duplicate remount", async () => {
    localStorage.setItem("ferryx_remote_token", "test-token");
    const stateWithSessions = {
      ...focusedState,
      activeContext: {
        ...focusedState.activeContext,
        activeTerminal: { sessionId: "session-editor", running: true },
        tabId: "tab-1",
        terminalTabs: [
          { id: "tab-1", label: "Editor", sessionId: "session-editor" },
          { id: "tab-2", label: "Dev Server", sessionId: "session-dev" },
        ],
      },
    };
    const switchedState = {
      ...stateWithSessions,
      activeContext: {
        ...stateWithSessions.activeContext,
        activeTerminal: { sessionId: "session-dev", running: true },
        tabId: "tab-2",
      },
    };
    vi.stubGlobal("fetch", ticketed(vi
      .fn<typeof fetch>()
      .mockResolvedValueOnce(jsonResponse(stateWithSessions))
      .mockResolvedValueOnce(jsonResponse({ accepted: true }))
      .mockResolvedValueOnce(jsonResponse(switchedState))));
    vi.stubGlobal("WebSocket", EventWebSocket);

    render(<RemoteApp />);
    await switchToTerminalMode();
    await screen.findByTestId("remote-terminal");
    fireEvent.click(within(await openWorktreeSheet()).getByRole("button", { name: /dev server/i }));
    const firstInstanceId = screen.getByTestId("remote-terminal").getAttribute("data-instance-id");

    act(() => {
      eventSocket().onmessage?.(new MessageEvent("message", {
        data: JSON.stringify({
          event: "remote_active_selection_changed",
          payload: { workspaceId: "ferryx-ui", worktreeSlug: "main", tabId: "tab-2" },
        }),
      }));
    });
    const devServerPaneInList = within(await openWorktreeSheet()).getByRole("button", { name: /dev server/i });
    await waitFor(() => expect(devServerPaneInList).toBeEnabled());

    fireEvent.click(screen.getByTestId("remote-terminal"));
    const confirmedTerminal = screen.getByTestId("remote-terminal");
    // Under Task 7/8 terminal-owned recovery: instance is preserved without duplicate remount
    expect(confirmedTerminal).toHaveAttribute("data-instance-id", firstInstanceId);
    expect(confirmedTerminal).toHaveAttribute("data-session-id", "session-dev");

    fireEvent.click(confirmedTerminal);
    expect(screen.getByTestId("remote-terminal")).toHaveAttribute(
      "data-instance-id",
      firstInstanceId,
    );
    expect(screen.getByTestId("remote-terminal")).toHaveAttribute("data-session-id", "session-dev");
  });

  it("does not perform immediate post-POST workspace/state refresh on selection", async () => {
    localStorage.setItem("ferryx_remote_token", "test-token");
    const stateWithSessions = {
      ...focusedState,
      activeContext: {
        ...focusedState.activeContext,
        tabId: "tab-1",
        terminalTabs: [
          { id: "tab-1", label: "Editor", sessionId: "session-editor" },
          { id: "tab-2", label: "Dev Server", sessionId: "session-dev" },
        ],
      },
    };
    const switchedState = {
      ...stateWithSessions,
      activeContext: {
        ...stateWithSessions.activeContext,
        tabId: "tab-2",
        activeTerminal: {
          sessionId: "session-dev",
          running: true,
        },
      },
    };
    const fetchMock = vi
      .fn<typeof fetch>()
      .mockResolvedValueOnce(jsonResponse(stateWithSessions))
      .mockResolvedValueOnce(jsonResponse({ accepted: true }))
      .mockResolvedValueOnce(jsonResponse(switchedState));
    vi.stubGlobal("fetch", ticketed(fetchMock));
    vi.stubGlobal("WebSocket", EventWebSocket);

    render(<RemoteApp />);
    await switchToTerminalMode();

    await screen.findByTestId("remote-terminal");
    expect(stateReads(fetchMock)).toHaveLength(1);
    expect(selectCalls(fetchMock)).toHaveLength(0);

    const sheet = await openWorktreeSheet();
    fireEvent.click(within(sheet).getByRole("button", { name: /dev server/i }));

    // Wait for POST to complete
    await waitFor(() => {
      expect(selectCalls(fetchMock)).toHaveLength(1);
    });
    expect(selectCalls(fetchMock)[0].url).toContain("/api/v1/workspace/select");

    // Crucial check: selection flow must NOT immediately call /api/v1/workspace/state. The
    // counter is scoped to that endpoint, so no other lane's request can mask a stray read.
    expect(stateReads(fetchMock)).toHaveLength(1);

    // Desktop confirms selection via WebSocket event
    act(() => {
      eventSocket().onmessage?.(
        new MessageEvent("message", {
          data: JSON.stringify({
            event: "remote_active_selection_changed",
            payload: {
              workspaceId: "ferryx-ui",
              worktreeSlug: "main",
              tabId: "tab-2",
            },
          }),
        }),
      );
    });

    // Now confirmation fetch is triggered
    await waitFor(() => {
      expect(stateReads(fetchMock)).toHaveLength(2);
    });
    // The confirmation refresh is authenticated, so it carries a bearer header.
    expect(stateReads(fetchMock)[1].init).toMatchObject({
      headers: { Authorization: "Bearer test-token" },
    });
  });

  it("clears optimistic session override and reverts when confirmation times out", async () => {
    vi.useFakeTimers();
    try {
      localStorage.setItem("ferryx_remote_token", "test-token");
      const stateWithSessions = {
        ...focusedState,
        activeContext: {
          ...focusedState.activeContext,
          activeTerminal: {
            sessionId: "session-editor",
            title: "Editor",
            running: true,
          },
          tabId: "tab-1",
          terminalTabs: [
            { id: "tab-1", label: "Editor", sessionId: "session-editor" },
            { id: "tab-2", label: "Dev Server", sessionId: "session-dev" },
          ],
        },
      };
      const fetchMock = vi
        .fn<typeof fetch>()
        .mockResolvedValueOnce(jsonResponse(stateWithSessions))
        .mockResolvedValueOnce(jsonResponse({ accepted: true }));
      vi.stubGlobal("fetch", ticketed(fetchMock));
      vi.stubGlobal("WebSocket", EventWebSocket);

      render(<RemoteApp />);
    await switchToTerminalMode();

      await act(async () => {
        await vi.advanceTimersByTimeAsync(0);
      });

      const sheet = await openWorktreeSheet();
      fireEvent.click(within(sheet).getByRole("button", { name: /dev server/i }));

      // Optimistically shows session-dev
      expect(screen.getByTestId("remote-terminal")).toHaveAttribute("data-session-id", "session-dev");

      // Advance past confirmation timeout (6000ms)
      await act(async () => {
        await vi.advanceTimersByTimeAsync(7000);
      });

      // Optimistic override should clear and revert to authoritative session-editor
      expect(screen.getByTestId("remote-terminal")).toHaveAttribute("data-session-id", "session-editor");
      expect(await sheetTab(/dev server/i)).toBeEnabled();
    } finally {
      vi.useRealTimers();
    }
  });

  it("clears optimistic session override when selection request fails", async () => {
    localStorage.setItem("ferryx_remote_token", "test-token");
    const stateWithSessions = {
      ...focusedState,
      activeContext: {
        ...focusedState.activeContext,
        activeTerminal: {
          sessionId: "session-editor",
          title: "Editor",
          running: true,
        },
        tabId: "tab-1",
        terminalTabs: [
          { id: "tab-1", label: "Editor", sessionId: "session-editor" },
          { id: "tab-2", label: "Dev Server", sessionId: "session-dev" },
        ],
      },
    };
    const fetchMock = vi
      .fn<typeof fetch>()
      .mockResolvedValueOnce(jsonResponse(stateWithSessions))
      .mockResolvedValueOnce(jsonResponse({ error: "gateway busy" }, false));
    vi.stubGlobal("fetch", ticketed(fetchMock));
    vi.stubGlobal("WebSocket", EventWebSocket);

    render(<RemoteApp />);
    await switchToTerminalMode();

    const terminal = await screen.findByTestId("remote-terminal");
    expect(terminal).toHaveAttribute("data-session-id", "session-editor");

    const sheet = await openWorktreeSheet();
    const devTab = within(sheet).getByRole("button", { name: /dev server/i });

    fireEvent.click(devTab);

    // After failure resolves, optimistic override reverts and lock is released
    await waitFor(async () => {
      expect(await sheetTab("Dev Server")).toBeEnabled();
    });
    expect(screen.getByTestId("remote-terminal")).toHaveAttribute("data-session-id", "session-editor");
  });

  // Plan ordering constraint (.omo/plans/account-issued-remote-grants.md): browser account attach retired the PIN surface in favour of the account sign-in surface.
  it("clears optimistic session override and returns to account sign-in when user disconnects", async () => {
    localStorage.setItem("ferryx_remote_token", "test-token");
    const selectionResponse = deferred<Response>();
    const stateWithSessions = {
      ...focusedState,
      activeContext: {
        ...focusedState.activeContext,
        activeTerminal: {
          sessionId: "session-editor",
          title: "Editor",
          running: true,
        },
        tabId: "tab-1",
        terminalTabs: [
          { id: "tab-1", label: "Editor", sessionId: "session-editor" },
          { id: "tab-2", label: "Dev Server", sessionId: "session-dev" },
        ],
      },
    };
    const fetchMock = vi
      .fn<typeof fetch>()
      .mockResolvedValueOnce(jsonResponse(stateWithSessions))
      .mockImplementationOnce(() => selectionResponse.promise);
    vi.stubGlobal("fetch", ticketed(fetchMock));
    vi.stubGlobal("WebSocket", EventWebSocket);

    render(<RemoteApp />);
    await switchToTerminalMode();

    await screen.findByTestId("remote-terminal");

    const sheet = await openWorktreeSheet();
    fireEvent.click(within(sheet).getByRole("button", { name: /dev server/i }));

    expect(screen.getByTestId("remote-terminal")).toHaveAttribute("data-session-id", "session-dev");

    // Disconnect now lives in the Machines drawer, behind a confirmation step.
    await openWorktreeDrawer();
    fireEvent.click(screen.getByRole("button", { name: "Computers" }));
    fireEvent.click(screen.getByRole("button", { name: "Remove pairing" }));

    expect(screen.queryByRole("heading", { name: /Sign in to Ferryx/i })).not.toBeInTheDocument();
    expect(screen.getByTestId("remote-terminal")).toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "Confirm disconnect" }));

    expect(screen.queryByTestId("remote-terminal")).not.toBeInTheDocument();
    expect(await screen.findByRole("heading", { name: /Sign in to Ferryx/i })).toBeInTheDocument();
    expect(screen.getByPlaceholderText("name@example.com")).toBeInTheDocument();
  });

  it("requires confirmation before Disconnect removes the pairing", async () => {
    localStorage.setItem("ferryx_remote_token", "test-token");
    const fetchMock = vi
      .fn<typeof fetch>()
      .mockResolvedValueOnce(jsonResponse(focusedState));
    vi.stubGlobal("fetch", ticketed(fetchMock));
    vi.stubGlobal("WebSocket", EventWebSocket);

    render(<RemoteApp />);
    await switchToTerminalMode();

    await screen.findByTestId("remote-terminal");

    await openWorktreeDrawer();
    fireEvent.click(screen.getByRole("button", { name: "Computers" }));
    fireEvent.click(screen.getByRole("button", { name: "Remove pairing" }));

    expect(screen.queryByPlaceholderText(/6-digit PIN/i)).not.toBeInTheDocument();
    expect(screen.getByTestId("remote-terminal")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Confirm disconnect" })).toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "Cancel" }));

    expect(screen.getByRole("button", { name: "Remove pairing" })).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Confirm disconnect" })).not.toBeInTheDocument();
    expect(screen.queryByPlaceholderText(/6-digit PIN/i)).not.toBeInTheDocument();
    expect(screen.getByTestId("remote-terminal")).toBeInTheDocument();
  });

  it("Cancel keeps the remote session paired", async () => {
    localStorage.setItem("ferryx_remote_token", "test-token");
    const fetchMock = vi
      .fn<typeof fetch>()
      .mockResolvedValueOnce(jsonResponse(focusedState));
    vi.stubGlobal("fetch", ticketed(fetchMock));
    vi.stubGlobal("WebSocket", EventWebSocket);

    render(<RemoteApp />);
    await switchToTerminalMode();

    await screen.findByTestId("remote-terminal");

    await openWorktreeDrawer();
    fireEvent.click(screen.getByRole("button", { name: "Computers" }));
    fireEvent.click(screen.getByRole("button", { name: "Remove pairing" }));
    expect(screen.getByRole("button", { name: "Confirm disconnect" })).toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "Cancel" }));

    expect(screen.queryByPlaceholderText(/6-digit PIN/i)).not.toBeInTheDocument();
    expect(screen.getByTestId("remote-terminal")).toBeInTheDocument();
  });

  it("clears optimistic session override when a different authoritative state arrives", async () => {
    localStorage.setItem("ferryx_remote_token", "test-token");
    const selectionResponse = deferred<Response>();
    const stateWithThreeTabs = {
      ...focusedState,
      activeContext: {
        ...focusedState.activeContext,
        activeTerminal: {
          sessionId: "session-editor",
          title: "Editor",
          running: true,
        },
        tabId: "tab-1",
        terminalTabs: [
          { id: "tab-1", label: "Editor", sessionId: "session-editor" },
          { id: "tab-2", label: "Dev Server", sessionId: "session-dev" },
          { id: "tab-3", label: "Tests", sessionId: "session-tests" },
        ],
      },
    };
    const differentAuthoritativeState = {
      ...stateWithThreeTabs,
      activeContext: {
        ...stateWithThreeTabs.activeContext,
        activeTerminal: {
          sessionId: "session-tests",
          title: "Tests",
          running: true,
        },
        tabId: "tab-3",
      },
    };
    const fetchMock = vi
      .fn<typeof fetch>()
      .mockResolvedValueOnce(jsonResponse(stateWithThreeTabs))
      .mockImplementationOnce(() => selectionResponse.promise)
      .mockResolvedValueOnce(jsonResponse(differentAuthoritativeState));
    vi.stubGlobal("fetch", ticketed(fetchMock));
    vi.stubGlobal("WebSocket", EventWebSocket);

    render(<RemoteApp />);
    await switchToTerminalMode();

    await screen.findByTestId("remote-terminal");

    const sheet = await openWorktreeSheet();
    // User requested tab-2 (session-dev)
    fireEvent.click(within(sheet).getByRole("button", { name: /dev server/i }));

    expect(screen.getByTestId("remote-terminal")).toHaveAttribute("data-session-id", "session-dev");

    // Desktop unexpectedly switches to tab-3 (session-tests) instead
    act(() => {
      eventSocket().onmessage?.(
        new MessageEvent("message", {
          data: JSON.stringify({
            event: "remote_active_selection_changed",
            payload: {
              workspaceId: "ferryx-ui",
              worktreeSlug: "main",
              tabId: "tab-3",
            },
          }),
        }),
      );
    });

    await waitFor(() => {
      expect(screen.getByTestId("remote-terminal")).toHaveAttribute(
        "data-session-id",
        "session-tests",
      );
    });
  });

  it("prioritizes account magic-link consumption at /login?code=... over saved active host, device token, and stored account token", async () => {
    const pageOrigin = window.location.origin;
    const savedHostOrigin = "https://saved-machine.example.com";
    const savedHostId = "https://saved-machine.example.com/host/m-123";

    // Seed saved remote host store with an active host and device token on a distinct origin
    remoteHostStore.reset();
    remoteHostStore.upsertHost({
      hostId: savedHostId,
      name: "Saved Remote Machine",
      address: savedHostOrigin,
      relayOrigin: savedHostOrigin,
      machineId: "m-123",
      transport: "relay",
      authStatus: "paired",
      online: true,
      deviceToken: "saved-device-token-abc",
    });
    remoteHostStore.setActiveHost(savedHostId);

    // Seed device token and account token via storage helpers
    setRemoteAuthToken("saved-device-token-abc", savedHostId);
    storeAccountSessionToken("existing-account-token", pageOrigin);

    // Setup URL navigation to /login?code=<hex>
    const magicCode = "e1f2a3b4c5d6e7f8091a2b3c4d5e6f70";
    const originalLocation = window.location;
    delete (window as any).location;
    window.location = {
      ...originalLocation,
      pathname: "/login",
      search: `?code=${magicCode}`,
      hash: "",
    } as any;

    const consumeDeferred = deferred<Response>();
    const interceptedRequests: Array<{ url: string; method?: string; body?: any }> = [];

    const fetchMock = vi.fn<typeof fetch>(async (input, init) => {
      const url = String(input instanceof Request ? input.url : input);
      let body: any = null;
      if (init?.body && typeof init.body === "string") {
        try {
          body = JSON.parse(init.body);
        } catch {
          body = init.body;
        }
      }
      interceptedRequests.push({ url, method: init?.method, body });

      if (url.includes("/api/account/v1/login/consume")) {
        return consumeDeferred.promise;
      }
      if (url.includes("/api/account/v1/machines")) {
        return jsonResponse([]);
      }
      if (url.includes("/api/v1/workspace/state")) {
        return jsonResponse(focusedState);
      }
      return jsonResponse({});
    });

    vi.stubGlobal("fetch", ticketed(fetchMock));
    vi.stubGlobal("WebSocket", EventWebSocket);

    try {
      render(<RemoteApp />);
    await switchToTerminalMode();

      // RemoteApp must prioritize /login?code=... at page origin and mount AccountLoginPage
      // while consume promise is pending:
      // 1. AccountLoginPage sign-in surface is rendered, NOT terminal or device session
      expect(screen.queryByTestId("remote-terminal")).toBeNull();
      expect(screen.getByRole("heading", { name: /sign in to ferryx/i })).not.toBeNull();

      // 2. Consume request is sent to page origin with intercepted code
      await waitFor(() => {
        const consumeReq = interceptedRequests.find((r) =>
          r.url.includes("/api/account/v1/login/consume")
        );
        expect(consumeReq).toBeDefined();
        expect(consumeReq?.url).toContain(pageOrigin);
        expect(consumeReq?.body).toMatchObject({ code: magicCode });
      });

      // 3. No old-host workspace state request was issued while prioritizing magic-link consume
      const stateReq = interceptedRequests.find((r) => r.url.includes("/api/v1/workspace/state"));
      expect(stateReq).toBeUndefined();

      // 4. Deferred consume avoids premature terminal transition while still pending
      expect(screen.queryByTestId("remote-terminal")).toBeNull();

      // 5. Complete consumption: resolves token and transitions to the account worktree picker
      // without jumping back to saved host or permanently overriding host switching
      await act(async () => {
        consumeDeferred.resolve(
          jsonResponse({
            token: "jwt-session-token-new",
            accountId: "acc-new",
            email: "new-user@example.com",
          })
        );
      });

      // Verify the phone home's panel (with its start-a-session button) is present and magic link override is released
      expect(
        await screen.findByTestId("phone-panel-start-session")
      ).not.toBeNull();

      // 6. User switches to saved host: must now issue workspace state request to saved origin
      act(() => {
        remoteHostStore.setActiveHost(savedHostId);
      });

      await waitFor(() => {
        const savedStateReq = interceptedRequests.find(
          (r) => r.url.includes("/api/v1/workspace/state") && r.url.startsWith(savedHostOrigin)
        );
        expect(savedStateReq).toBeDefined();
      });
    } finally {
      remoteHostStore.reset();
      clearStoredAccountSessionToken();
      clearRemoteAuthToken(savedHostId);
      Object.defineProperty(window, "location", {
        configurable: true,
        value: originalLocation,
      });
    }
  });

  describe("remote consumer recovery and uncertainty retention", () => {
    it("retains selection, chat mode, and activity while socket is open-but-not-attached during pending selection recovery", async () => {
      localStorage.setItem("ferryx_remote_token", "test-token");
      const selectionResponse = deferred<Response>();
      const stateWithSessions = {
        ...focusedState,
        activeContext: {
          ...focusedState.activeContext,
          activeTerminal: {
            sessionId: "session-editor",
            title: "Editor",
            running: true,
          },
          tabId: "tab-1",
          terminalTabs: [
            { id: "tab-1", label: "Editor", sessionId: "session-editor" },
            { id: "tab-2", label: "Dev Server", sessionId: "session-dev", activityState: "working", agentType: "claude" },
          ],
        },
      };
      const switchedState = {
        ...stateWithSessions,
        activeContext: {
          ...stateWithSessions.activeContext,
          activeTerminal: {
            sessionId: "session-dev",
            title: "Dev Server",
            running: true,
          },
          tabId: "tab-2",
        },
      };
      const fetchMock = vi
        .fn<typeof fetch>()
        .mockResolvedValueOnce(jsonResponse(stateWithSessions))
        .mockImplementationOnce(() => selectionResponse.promise)
        .mockResolvedValueOnce(jsonResponse(switchedState));
      vi.stubGlobal("fetch", ticketed(fetchMock));
      vi.stubGlobal("WebSocket", EventWebSocket);

      render(<RemoteApp />);
      await switchToTerminalMode();

      const initialTerminal = await screen.findByTestId("remote-terminal");
      expect(initialTerminal).toHaveAttribute("data-session-id", "session-editor");

      const sheet = await openWorktreeSheet();
      const devTab = within(sheet).getByRole("button", { name: /dev server/i });

      // Optimistically select dev server
      fireEvent.click(devTab);

      const optimisticTerminal = screen.getByTestId("remote-terminal");
      expect(optimisticTerminal).toHaveAttribute("data-session-id", "session-dev");

      // Double-click triggers onSocketLifecycle("session-dev", "open")
      // In this open-but-not-attached state, selection response is still pending
      fireEvent.doubleClick(optimisticTerminal);

      // 1. Retained selection: terminal continues to point to session-dev
      expect(screen.getByTestId("remote-terminal")).toHaveAttribute("data-session-id", "session-dev");

      // 2. Retained activity: Dev Server row in sheet retains working state label
      expect(within(await sheetTab(/dev server/i)).getByText("Working")).toBeInTheDocument();

      // 3. Retained chat mode transition: can switch to chat mode and back without losing selection
      fireEvent.click(screen.getByTestId("remote-view-mode-chat"));
      expect(screen.queryByTestId("remote-terminal")).toBeNull();

      // Switch back to terminal mode
      await switchToTerminalMode();
      expect(screen.getByTestId("remote-terminal")).toHaveAttribute("data-session-id", "session-dev");

      // Clean up in-flight request
      await act(async () => {
        selectionResponse.resolve(jsonResponse({ accepted: true }));
        await selectionResponse.promise;
      });
    });

    it("retains selection, chat mode, and activity when socket reports closed while recovery is uncertain", async () => {
      localStorage.setItem("ferryx_remote_token", "test-token");
      const activeDevState = {
        ...focusedState,
        activeContext: {
          ...focusedState.activeContext,
          activeTerminal: {
            sessionId: "session-dev",
            title: "Dev Server",
            running: true,
          },
          tabId: "tab-2",
          terminalTabs: [
            { id: "tab-1", label: "Editor", sessionId: "session-editor" },
            { id: "tab-2", label: "Dev Server", sessionId: "session-dev", activityState: "working", agentType: "claude" },
          ],
        },
      };
      const fetchMock = vi
        .fn<typeof fetch>()
        .mockResolvedValueOnce(jsonResponse(activeDevState));
      vi.stubGlobal("fetch", ticketed(fetchMock));
      vi.stubGlobal("WebSocket", EventWebSocket);

      render(<RemoteApp />);
      await switchToTerminalMode();

      const terminal = await screen.findByTestId("remote-terminal");
      expect(terminal).toHaveAttribute("data-session-id", "session-dev");

      // Socket unexpectedly closes while recovery is uncertain (single-click triggers onSocketLifecycle("session-dev", "closed"))
      fireEvent.click(terminal);

      // 1. Retained selection: terminal stays mounted and retains session-dev identity
      expect(screen.getByTestId("remote-terminal")).toHaveAttribute("data-session-id", "session-dev");

      // 2. Retained activity: Sessions sheet row remains selected and displays working label
      const sheet = await openWorktreeSheet();
      const devTab = within(sheet).getByRole("button", { name: /dev server/i });
      expect(devTab).toHaveAttribute("aria-current", "true");
      expect(within(devTab).getByText("Working")).toBeInTheDocument();

      // 3. Retained chat mode: switching to chat preserves accessible context surface state
      fireEvent.click(screen.getByTestId("remote-view-mode-chat"));
      expect(screen.queryByTestId("remote-terminal")).toBeNull();
      // Assert actual accessible context surface state in mobile-top-bar and drawer trigger: the
      // header keeps naming the worktree, not the agent pane's own title.
      expect(within(screen.getByTestId("mobile-top-bar")).getByText("main")).toBeInTheDocument();
      expect(within(screen.getByTestId("mobile-top-bar")).queryByText("Dev Server")).toBeNull();
      expect(screen.getByRole("button", { name: /Change workspace context/i })).toBeInTheDocument();

      // Switching back to terminal mode preserves session-dev
      await switchToTerminalMode();
      expect(screen.getByTestId("remote-terminal")).toHaveAttribute("data-session-id", "session-dev");
    });
  });
});
