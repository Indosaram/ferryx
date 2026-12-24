import { openRemoteTerminalView } from "./testOpenTerminal";
import { RELAY_ATTACH_INFO, stubRelayTunnels } from "../test/relayTunnel";
import { act, cleanup, render, screen } from "@testing-library/react";
import { afterEach, expect, it, onTestFinished, vi } from "vitest";
import { RemoteApp } from "./RemoteApp";
import { RemoteTerminal } from "./RemoteTerminal";
import { withSymbolFontFallback } from "./terminalFonts";
import { remoteHostKey, remoteHostStore } from "../state/remoteHostStore";
import { getRemoteAuthToken, setRemoteAuthToken } from "../lib/remoteClient";
import * as tauriBridge from "../lib/tauri";
import { FALLBACK_PREFERENCES, resetTerminalPreferencesCache, saveTerminalSettings } from "../lib/terminalSettings";

const runtime = vi.hoisted(() => ({ desktop: false, invoke: vi.fn() }));
vi.mock("@tauri-apps/api/core", () => ({ isTauri: () => runtime.desktop, invoke: runtime.invoke }));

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

function deferred<T>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((done) => { resolve = done; });
  return { promise, resolve };
}

// A timeout is only a failing deadline, never a synchronization delay.
async function bounded<T>(signal: Promise<T>): Promise<T> {
  let timer: ReturnType<typeof setTimeout> | undefined;
  try {
    return await Promise.race([signal, new Promise<never>((_, reject) => {
      timer = setTimeout(() => reject(new Error("Expected preferences signal did not arrive")), 1500);
    })]);
  } finally { clearTimeout(timer); }
}

/** Opening another host lands in Chat (the chat-first rule), so its terminal is asked for again. */
async function switchHostInTerminal(hostKey: string): Promise<void> {
  await act(async () => { remoteHostStore.setActiveHost(hostKey); });
  await act(async () => {});
  await act(async () => { openRemoteTerminalView(); });
}

function appearance(fontSize: number, background: string) {
  return { ...FALLBACK_PREFERENCES, fontFamily: `HostFont${fontSize}`, fontSize,
    theme: { ...FALLBACK_PREFERENCES.theme, background }, source: "ghostty", status: "imported" };
}

function expectAppearance(fontSize: number, background: string) {
  const terminal = screen.getByTestId("remote-terminal-grid");
  expect(terminal.style.fontSize).toBe(`${fontSize}px`);
  expect(terminal.style.backgroundColor).toBe(background);
}

class Socket {
  static OPEN = 1;
  readyState = 0;
  onopen = null;
  onclose = null;
  onmessage = null;
  close = vi.fn();
  send = vi.fn();
}

function transport() {
  const requests: Array<{ url: string; authorization: string | null }> = [];
  type Gate = {
    response: ReturnType<typeof deferred<Response>>;
    arrived: ReturnType<typeof deferred<void>>;
    /** The preference read this gate's request belongs to; settles once the client parsed it. */
    read?: Promise<unknown>;
  };
  const gates = new Map<string, Gate>();
  const reads = vi.spyOn(tauriBridge, "getTerminalPreferences");
  const gate = (base: string) => {
    const pending: Gate = { response: deferred<Response>(), arrived: deferred<void>() };
    gates.set(base, pending);
    return pending;
  };
  vi.stubGlobal("WebSocket", Socket);
  vi.stubGlobal("fetch", vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    // The page's own gateway is requested by path, a tunneled host by its full base URL.
    const url = new URL(String(input), window.location.origin).href;
    if (url.endsWith("/api/v1/terminal/preferences")) {
      const base = url.slice(0, -"/api/v1/terminal/preferences".length);
      requests.push({ url, authorization: new Headers(init?.headers).get("Authorization") });
      const pending = gates.get(base);
      if (!pending) throw new Error(`Unexpected preferences request: ${url}`);
      pending.read = reads.mock.results[reads.mock.results.length - 1]!.value;
      pending.arrived.resolve();
      return (await pending.response.promise).clone();
    }
    if (url.endsWith("/socket-ticket")) return Response.json({ ticket: "preference-contract-ticket" });
    if (url.endsWith("/workspace/state")) return Response.json({
      activeContext: { workspaceId: "workspace", sessionId: "terminal", terminalTabs: [] },
      projects: [], sessions: [],
    });
    throw new Error(`Unexpected transport request: ${url}`);
  }));
  return { gate, requests };
}

async function release(gate: ReturnType<ReturnType<typeof transport>["gate"]>, fontSize: number, background: string) {
  await act(async () => {
    gate.response.resolve(Response.json(appearance(fontSize, background)));
    await gate.read;
  });
}

afterEach(() => {
  cleanup();
  remoteHostStore.reset();
  localStorage.clear();
  resetTerminalPreferencesCache();
  document.documentElement.style.removeProperty("--terminal");
  document.documentElement.style.removeProperty("--terminal-rgb");
  window.history.replaceState(null, "", "/");
  runtime.desktop = false;
  runtime.invoke.mockReset();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

it("migrates real scoped auth and loads only the selected host's preferences across gated host switches", async () => {
  const { gate, requests } = transport();
  const origin = window.location.origin;
  const local = gate(origin);
  const relay = "https://relay.example";
  const baseA = `${relay}/host/machine-a`;
  const baseB = `${relay}/host/machine-b`;
  const a = gate(baseA);
  const b = gate(baseB);
  setRemoteAuthToken("legacy-device");
  const tunnels = stubRelayTunnels();
  for (const machineId of ["machine-a", "machine-b"]) remoteHostStore.upsertHost({
    machineId, relayOrigin: relay, displayName: machineId, deviceToken: `${machineId}-device`, lastSeenAt: 1, directHints: [],
    ...RELAY_ATTACH_INFO,
  });
  await act(async () => { render(<RemoteApp />); });
  // The terminal (and its preferences request) is only mounted once the terminal mode is chosen.
  // Timer-free readiness: flush the mocked state read, then read the switch synchronously.
  await act(async () => {});
  await act(async () => {
    openRemoteTerminalView();
  });
  try {
    await bounded(local.arrived.promise);
  } catch (error) {
    emitFailureTrace("preferences: local host signal", globalThis.fetch);
    throw error;
  }
  expect(getRemoteAuthToken()).toBeNull();
  expect(getRemoteAuthToken(`local:${origin}`)).toBe("legacy-device");
  await release(local, 17, "#112233");
  expectAppearance(17, "rgb(17, 34, 51)");

  await switchHostInTerminal(remoteHostKey(relay, "machine-a"));
  await bounded(a.arrived.promise);
  expect(screen.getByTestId("remote-terminal-grid").style.fontSize).not.toBe("17px");
  await switchHostInTerminal(remoteHostKey(relay, "machine-b"));
  await bounded(b.arrived.promise);
  await release(b, 23, "#445566");
  expectAppearance(23, "rgb(68, 85, 102)");
  await release(a, 19, "#778899");
  expectAppearance(23, "rgb(68, 85, 102)");
  expect(document.documentElement.style.getPropertyValue("--terminal")).toBe("#445566");

  const returnedA = gate(baseA);
  await switchHostInTerminal(remoteHostKey(relay, "machine-a"));
  await bounded(returnedA.arrived.promise);
  expect(screen.getByTestId("remote-terminal-grid").style.fontSize).not.toBe("23px");
  await release(returnedA, 19, "#778899");
  expectAppearance(19, "rgb(119, 136, 153)");
  expect(requests.length).toBeGreaterThanOrEqual(4);
  // A relay host's preferences only ever travel inside that host's tunnel.
  for (const [machineId, base] of [["machine-a", baseA], ["machine-b", baseB]]) {
    const carried = tunnels.of(machineId).fetchLike.mock.calls.filter(([path]) => path === "/api/v1/terminal/preferences");
    expect(carried).toHaveLength(requests.filter((request) => request.url.startsWith(base)).length);
  }
  for (const request of requests) {
    const expected = request.url.startsWith(baseA) ? "machine-a-device"
      : request.url.startsWith(baseB) ? "machine-b-device" : "legacy-device";
    expect(request.authorization).toBe(`Bearer ${expected}`);
    expect([origin, baseA, baseB].some((base) => request.url === `${base}/api/v1/terminal/preferences`)).toBe(true);
  }
});

it("rejects late preferences after an in-place credential change and retains local override precedence", async () => {
  const { gate, requests } = transport();
  const base = "https://relay.example/host/machine-a";
  const tunnels = stubRelayTunnels();
  const unregister = tunnels.register("https://relay.example", "machine-a");
  onTestFinished(unregister);
  const old = gate(base);
  const view = render(<RemoteTerminal sessionId="terminal" token="old-device" transportUrl={base} />);
  await bounded(old.arrived.promise);
  const current = gate(base);
  await act(async () => { view.rerender(<RemoteTerminal sessionId="terminal" token="new-device" transportUrl={base} />); });
  await bounded(current.arrived.promise);
  await release(current, 25, "#223344");
  expectAppearance(25, "rgb(34, 51, 68)");
  await release(old, 18, "#556677");
  expectAppearance(25, "rgb(34, 51, 68)");
  act(() => { saveTerminalSettings({ fontSize: 21, fontFamily: "LocalFont", scrollback: 10000 }); });
  expectAppearance(21, "rgb(34, 51, 68)");
  expect(screen.getByTestId("remote-terminal-grid").style.fontFamily).toBe(withSymbolFontFallback("LocalFont"));
  expect(requests.some((r) => r.authorization === "Bearer old-device")).toBe(true);
  expect(requests.at(-1)?.authorization).toBe("Bearer new-device");
  expect(tunnels.of("machine-a").fetchLike.mock.calls.filter(([path]) => path === "/api/v1/terminal/preferences"))
    .toHaveLength(requests.length);
});

it("keeps desktop-embedded appearance local even with remote transport credentials", async () => {
  const { requests } = transport();
  runtime.desktop = true;
  const invoked = deferred<void>();
  runtime.invoke.mockImplementation(async (command: string) => {
    if (command === "cmd_terminal_preferences") { invoked.resolve(); return appearance(22, "#334455"); }
    if (command === "cmd_terminal_apply_overrides") return;
    throw new Error(`Unexpected native command: ${command}`);
  });
  await act(async () => { render(<RemoteTerminal embedded sessionId="terminal" token="remote-device" transportUrl="https://relay.example/host/machine-a" />); });
  await bounded(invoked.promise);
  expectAppearance(22, "rgb(51, 68, 85)");
  expect(requests).toEqual([]);
});
