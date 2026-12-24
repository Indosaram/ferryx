import { openRemoteTerminalView } from "./testOpenTerminal";
import { RELAY_ATTACH_INFO, stubRelayTunnels } from "../test/relayTunnel";
// Permanent security regressions derived from the 2026-09-10 final audit probes.
import { act, cleanup, render } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, onTestFailed, vi } from "vitest";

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


/** Freeze the report now and emit it only if the test fails - for boundaries that normally pass. */
function captureOnFailure(label: string, ...mocks: unknown[]): void {
  const frozen = buildFailureTrace(label, ...mocks);
  onTestFailed(() => {
    for (const line of frozen) emitLine(line);
  });
}

import { remoteHostStore, remoteHostKey } from "../state/remoteHostStore";
import { RemoteApp } from "./RemoteApp";

/** A deadline that fails loudly and names what never arrived; never a synchronization delay. */
async function bounded<T>(signal: Promise<T>, what: string): Promise<T> {
  let timer: ReturnType<typeof setTimeout> | undefined;
  try {
    return await Promise.race([
      signal,
      new Promise<never>((_, reject) => {
        timer = setTimeout(() => reject(new Error(`Timed out waiting for ${what}`)), 2000);
      }),
    ]);
  } finally {
    if (timer !== undefined) clearTimeout(timer);
  }
}

class Socket {
  static instances: Socket[] = [];
  /**
   * Waiters for the next terminal socket. The terminal is loaded lazily and the socket is opened
   * asynchronously, so a caller must subscribe BEFORE the action that opens it and await the event,
   * instead of reading Socket.instances immediately afterwards.
   */
  static waiters: Array<(socket: Socket) => void> = [];
  static readonly OPEN = 1;
  readyState = 0;
  binaryType = "arraybuffer";
  onopen: (() => void) | null = null;
  onclose: (() => void) | null = null;
  onerror: (() => void) | null = null;
  onmessage: ((event: MessageEvent) => void) | null = null;
  close = vi.fn();
  send = vi.fn();
  constructor(readonly url: string) {
    Socket.instances.push(this);
    if (url.includes("/terminal/")) {
      const waiters = Socket.waiters;
      Socket.waiters = [];
      for (const resolve of waiters) resolve(this);
    }
  }

  /** Resolves with the next terminal socket, whenever it opens. Subscribe before triggering. */
  static whenTerminalOpened(): Promise<Socket> {
    return new Promise<Socket>((resolve) => { Socket.waiters.push(resolve); });
  }
}

function fetcher() {
  return vi.fn(async (url: string, _init?: RequestInit) => {
    if (url.includes("socket-ticket")) return Response.json({ ticket: "audit-ticket" });
    if (url.includes("pair/exchange")) return Response.json({
      token: "audit-device", device: { id: "audit-device-id", name: "Browser Device", permission: "control" },
      machineId: "audit-new", displayName: "New",
    });
    if (url.endsWith("/api/v1/health")) {
      return Response.json({ status: "ok", version: "0.1.0" });
    }
    return Response.json({
      activeContext: { workspaceId: "audit-workspace", sessionId: "audit-terminal", terminalTabs: [] },
      projects: [], sessions: [],
    });
  });
}

function paired(hints: { type: "lan"; url: string; priority: number }[] = [], machineId = "audit-a") {
  const origin = window.location.origin;
  remoteHostStore.upsertHost({ machineId, displayName: "A", relayOrigin: origin,
    deviceToken: "audit-device-a", lastSeenAt: 1, directHints: hints, ...RELAY_ATTACH_INFO });
  remoteHostStore.setActiveHost(remoteHostKey(origin, machineId));
}

async function mount(fetch: ReturnType<typeof fetcher>) {
  vi.stubGlobal("fetch", fetch);
  vi.stubGlobal("WebSocket", Socket);
  await act(async () => { render(<RemoteApp />); });
  // Explicitly deliver the navigation signal; never depend on jsdom's queued hash event.
  await act(async () => { window.dispatchEvent(new HashChangeEvent("hashchange")); });
}

let tunnels: ReturnType<typeof stubRelayTunnels>;

beforeEach(() => {
  tunnels = stubRelayTunnels();
  // This file owns its inventory before it reads it. `remoteHostStore` is a module singleton
  // whose `hosts` map hydrates from the persisted inventory at module load, and that inventory is
  // shared with every other file in the run: `Sidebar.remote.test.tsx` writes its own `host-alpha`
  // record through `setState` (which persists), and this file's first test then hydrates it. An
  // exact host count is only meaningful against a store this file seeded, so start from the same
  // empty state the teardown below already enforces after every test.
  remoteHostStore.reset();
  localStorage.clear();
  vi.spyOn(HTMLElement.prototype, "getBoundingClientRect").mockImplementation(function (this: HTMLElement) {
    const cell = this.hasAttribute("data-terminal-cell-measure");
    return { x: 0, y: 0, top: 0, left: 0, right: cell ? 10 : 800, bottom: cell ? 20 : 400,
      width: cell ? 10 : 800, height: cell ? 20 : 400, toJSON: () => ({}) };
  });
});
afterEach(() => {
  cleanup();
  remoteHostStore.reset();
  localStorage.clear();
  window.history.replaceState(null, "", "/");
  Socket.instances = [];
  Socket.waiters = [];
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

it("retains the machine prefix and grid geometry on the real encrypted terminal socket", async () => {
  paired();
  const fetch = fetcher();
  await mount(fetch);
  // Chat is the default surface: the real terminal socket is only opened in terminal mode. The
  // open is asynchronous, so subscribe to the exact event BEFORE triggering the switch and await
  // it - reading Socket.instances straight after the click races the lazy terminal chunk.
  const socketOpened = Socket.whenTerminalOpened();
  await act(async () => {});
  await act(async () => {
    openRemoteTerminalView();
  });
  await bounded(socketOpened, "the terminal socket to open");
  captureOnFailure("zero-config terminal socket URL", fetch);
  const socket = Socket.instances.find(({ url }) => url.includes("/terminal/"));
  expect(socket).toBeDefined();
  const url = new URL(socket!.url);
  expect(url.pathname).toBe("/host/audit-a/api/v1/terminal/audit-terminal");
  expect(Object.fromEntries(url.searchParams)).toEqual({ render: "grid", cols: "80", rows: "20", inputAck: "1" });
  const tunnel = tunnels.of("audit-a");
  expect(tunnel.openWebSocket).toHaveBeenCalledWith(
    "/api/v1/terminal/audit-terminal?render=grid&cols=80&rows=20&inputAck=1",
    { Authorization: "Bearer audit-device-a" },
  );
  // Terminal preferences still load over plain fetch; every other host request is tunneled.
  const carried = tunnel.fetchLike.mock.calls.map(([path]) => `${window.location.origin}/host/audit-a${path}`);
  const relayed = fetch.mock.calls.map(([url]) => url)
    .filter((url) => url.includes("/host/") && !url.endsWith("/api/v1/terminal/preferences"));
  expect(relayed.sort()).toEqual(carried.sort());
  expect(fetch.mock.calls.filter(([url]) => url.includes("socket-ticket"))).toEqual([]);
});

it("never discloses credentials to an unverified direct candidate and stays on relay", async () => {
  const direct = "https://192.168.1.99:8787";
  paired([{ type: "lan", url: direct, priority: 30 }]);
  const fetch = fetcher();
  await mount(fetch);
  // The web/PWA runtime is relay-only: only the native shell races direct routes, and only through
  // an authenticated Noise IK handshake. A browser page sends nothing at all to a direct candidate.
  expect(fetch.mock.calls.length).toBeGreaterThan(0);
  expect(fetch.mock.calls.filter(([url]) => url.includes("192.168.1.99"))).toHaveLength(0);
  expect(Socket.instances.every(({ url }) => !url.includes("192.168.1.99"))).toBe(true);
});

// F09b: a permanent device token must never appear in any request URL. URLs are
// recorded in browser history, proxy/server access logs and Referer headers, so a
// credential placed there outlives the request and escapes the client's control.
it("never places the device token in an HTTP or WebSocket request URL", async () => {
  const fetch = fetcher();
  paired();
  await mount(fetch);

  const tokens = ["audit-device-a", "audit-device"];
  const httpUrls = fetch.mock.calls.map(([url]) => String(url));
  expect(httpUrls.length).toBeGreaterThan(0);
  for (const url of httpUrls) {
    for (const secret of tokens) {
      expect(url).not.toContain(secret);
    }
    expect(url).not.toMatch(/[?&](token|access_token)=/);
  }

  // Authenticated calls must carry the credential in the Authorization header instead.
  const authenticated = fetch.mock.calls.filter(([, init]) =>
    new Headers((init as RequestInit | undefined)?.headers).has("Authorization"));
  expect(authenticated.length).toBeGreaterThan(0);

  for (const socket of Socket.instances) {
    for (const secret of tokens) {
      expect(socket.url).not.toContain(secret);
    }
    expect(socket.url).not.toMatch(/[?&](token|access_token)=/);
  }
});

// The direct-gateway terminal transport is not reached by the probe above, because
// that test only inspects sockets the mounted app opens. It is the one remaining
// place that put a PERMANENT device token in a WebSocket URL, so it needs its own
// regression: the URL must carry a single-use ticket minted over HTTP instead.
it("attaches the direct terminal socket with a single-use ticket, not the device token", async () => {
  const { WebSocketTerminalTransport } = await import("../lib/terminalTransport/remoteTransport");
  const token = "audit-device";
  const fetch = vi.fn(async (_url: RequestInfo | URL, _init?: RequestInit) =>
    new Response(JSON.stringify({ ticket: "one-shot-ticket-123", expiresAt: 99 }), {
      status: 200,
      headers: { "Content-Type": "application/json" },
    }));
  vi.stubGlobal("fetch", fetch);
  vi.stubGlobal("WebSocket", Socket);

  const transport = new WebSocketTerminalTransport("https://gateway.example", token);
  await transport.attach("session-42");

  const socket = Socket.instances.at(-1);
  expect(socket, "the transport must open a socket").toBeDefined();
  expect(socket!.url).not.toContain(token);
  expect(socket!.url).not.toMatch(/[?&](token|access_token)=/);
  expect(socket!.url).toContain("ticket=one-shot-ticket-123");

  // The bearer is spent on the ticket request, in the header rather than the URL.
  const [url, init] = fetch.mock.calls.at(-1)!;
  expect(String(url)).toContain("/api/v1/socket-ticket");
  expect(String(url)).not.toContain(token);
  expect(new Headers(init?.headers).get("Authorization")).toBe(`Bearer ${token}`);
});
