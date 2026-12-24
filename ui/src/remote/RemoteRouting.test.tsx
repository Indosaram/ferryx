import { openRemoteTerminalView } from "./testOpenTerminal";
import { act, cleanup, render, screen } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";
import { createRemoteHostStore, remoteHostKey, remoteHostStore, REMOTE_HOST_STORAGE_KEY } from "../state/remoteHostStore";
import { hostTransportUrl, remoteSocketUrl, SocketTicketError } from "./remoteClient";
import { RemoteApp } from "./RemoteApp";
import { RELAY_ATTACH_INFO, stubRelayTunnels } from "../test/relayTunnel";

vi.mock("./RemoteTerminal", () => ({
  RemoteTerminal: ({ transportUrl, onTransportFailure, daemonEpoch }: { transportUrl: string; onTransportFailure?: () => void; daemonEpoch?: string | number | null }) => (
    <button data-testid="terminal-transport" data-epoch={daemonEpoch ?? ""} onClick={onTransportFailure}>{transportUrl}</button>
  ),
}));

class EventSocket {
  static instances: EventSocket[] = [];
  onopen: (() => void) | null = null;
  onclose: (() => void) | null = null;
  onerror: (() => void) | null = null;
  close = vi.fn();
  constructor(readonly url: string) { EventSocket.instances.push(this); }
}

const workspace = () => new Response(JSON.stringify({
  activeContext: { workspaceId: "workspace", sessionId: "terminal", terminalTabs: [] },
  projects: [], sessions: [],
}));

/**
 * The chat lane's own reads. Chat is the default surface, so these fire on mount in every test in
 * this file - and they would otherwise be the LAST calls a transport assertion sees. They are
 * answered by URL here, so the routing assertions keep describing the routing lane alone.
 */
function chatLaneFixture(url: string): Response | null {
  if (url.includes("/api/v1/capabilities")) {
    return Response.json({ apiVersion: 1, machineId: "mach-1", platform: "linux" });
  }
  if (url.includes("/api/v1/sessions")) return Response.json({ sessions: [] });
  if (url.includes("/reference-chat/") && url.includes("/history")) {
    return Response.json({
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
    return Response.json({ prompt: null, screenRevision: "rev-1", cols: 80, rows: 24 });
  }
  return null;
}

function ticketed(inner: (input: any, init?: any) => any): typeof fetch {
  return vi.fn<typeof fetch>(async (input, init) => {
    const url = String(input instanceof Request ? input.url : input);
    if (url.includes("/api/v1/socket-ticket")) {
      return new Response(JSON.stringify({ ticket: "ui-test-ticket", expiresAt: 9999999999 }), {
        status: 200,
        headers: { "Content-Type": "application/json" },
      });
    }
    const lane = chatLaneFixture(url);
    if (lane !== null) return lane;
    return inner(input, init);
  }) as unknown as typeof fetch;
}

afterEach(() => {
  cleanup();
  remoteHostStore.reset();
  localStorage.clear();
  window.history.replaceState(null, "", "/");
  EventSocket.instances = [];
  vi.unstubAllGlobals();
});

it("retains the published context epoch when session discovery is unavailable without creating a terminal", async () => {
  localStorage.setItem(`ferryx_remote_token_local:${window.location.origin}`, "local-token");
  const fetcher = vi.fn(async (input: RequestInfo | URL) => {
    const url = String(input);
    if (url.includes("/api/v1/socket-ticket")) return Response.json({ ticket: "ticket" });
    if (url.includes("/api/v1/sessions")) return Response.json({ error: "OWNER_UNAVAILABLE" }, { status: 503 });
    if (url.includes("/api/v1/workspace/state")) return Response.json({
      activeContext: { workspaceId: "workspace", sessionId: "terminal", daemonEpoch: "42", terminalTabs: [] },
      projects: [], sessions: [],
    });
    return chatLaneFixture(url) ?? Response.json({});
  });
  vi.stubGlobal("fetch", fetcher);
  vi.stubGlobal("WebSocket", EventSocket);
  await act(async () => { render(<RemoteApp />); });
  await act(async () => { openRemoteTerminalView(); });
  expect(screen.getByTestId("terminal-transport")).toHaveAttribute("data-epoch", "42");
  expect(fetcher.mock.calls.some(([url]) => String(url).includes("/api/v1/workspace/select"))).toBe(false);
});

it("switches API and event sockets to the selected host without reusing local credentials", async () => {
  localStorage.setItem(`ferryx_remote_token_local:${window.location.origin}`, "local-token");
  localStorage.setItem("ferryx_remote_token_host-b", "host-b-token");
  remoteHostStore.setHosts([{ hostId: "host-b", name: "B", address: "http://192.168.1.9:8787", transport: "mdns", authStatus: "paired", online: true }]);
  const fetcher = vi.fn(async (_input: unknown, _init?: unknown) => workspace());
  vi.stubGlobal("fetch", ticketed(fetcher));
  vi.stubGlobal("WebSocket", EventSocket);
  await act(async () => { render(<RemoteApp />); });
  const first = EventSocket.instances[0];
  await act(async () => { remoteHostStore.setActiveHost("host-b"); });
  expect(first.close).toHaveBeenCalledOnce();
  // Scoped to the workspace endpoint: the switch's own state read is the last such call, whatever
  // another lane requests, so the ordinal cannot be moved by a request it does not own.
  const stateCalls = fetcher.mock.calls.filter(([url]) => String(url).includes("/api/v1/workspace/state"));
  expect(stateCalls.at(-1)).toEqual([
    "http://192.168.1.9:8787/api/v1/workspace/state",
    { headers: { Authorization: "Bearer host-b-token" }, signal: expect.any(AbortSignal) },
  ]);
  expect(EventSocket.instances.at(-1)?.url).toBe("ws://192.168.1.9:8787/api/v1/events?ticket=ui-test-ticket");
  await act(async () => {});
  await act(async () => {
    openRemoteTerminalView();
  });
  expect(screen.getByTestId("terminal-transport").textContent).toBe("http://192.168.1.9:8787");
});

it("routes shared-relay hosts through isolated encrypted tunnels", async () => {
  const relayOrigin = "https://relay.example";
  for (const machineId of ["machine-a", "machine-b"]) remoteHostStore.upsertHost({
    machineId, relayOrigin, displayName: machineId, deviceToken: `${machineId}-token`, lastSeenAt: 1, directHints: [],
    ...RELAY_ATTACH_INFO,
  });
  const tunnels = stubRelayTunnels();
  const fetcher = vi.fn(async (_url: string, _init?: RequestInit) => workspace());
  vi.stubGlobal("fetch", fetcher);
  vi.stubGlobal("WebSocket", EventSocket);
  remoteHostStore.setActiveHost(remoteHostKey(relayOrigin, "machine-a"));
  await act(async () => { render(<RemoteApp />); });
  await act(async () => {});
  const first = EventSocket.instances[0];
  expect(first.url).toBe("wss://relay.example/host/machine-a/api/v1/events");
  expect(tunnels.of("machine-a").openWebSocket).toHaveBeenCalledWith("/api/v1/events", { Authorization: "Bearer machine-a-token" });
  await act(async () => { remoteHostStore.setActiveHost(remoteHostKey(relayOrigin, "machine-b")); });
  await act(async () => {});
  expect(first.close).toHaveBeenCalledOnce();
  expect(tunnels.of("machine-b").fetchLike).toHaveBeenCalledWith("/api/v1/workspace/state", expect.objectContaining({
    headers: { Authorization: "Bearer machine-b-token" },
    // Host requests are bounded by a deadline signal.
    signal: expect.any(AbortSignal),
  }));
  expect(EventSocket.instances.at(-1)?.url).toBe("wss://relay.example/host/machine-b/api/v1/events");
  expect(tunnels.of("machine-b").openWebSocket).toHaveBeenCalledWith("/api/v1/events", { Authorization: "Bearer machine-b-token" });
  for (const machineId of ["machine-a", "machine-b"]) {
    expect(tunnels.open).toHaveBeenCalledWith(expect.objectContaining({
      relayOrigin, machineId, bearer: `${machineId}-token`,
    }));
    for (const [, init] of tunnels.of(machineId).fetchLike.mock.calls) {
      expect(init?.headers?.Authorization ?? init?.headers?.authorization).toBe(`Bearer ${machineId}-token`);
    }
  }
  // Nothing reaches the relay outside a tunnel: no plaintext request and no socket ticket.
  const tunneled = ["machine-a", "machine-b"].reduce((count, id) => count + tunnels.of(id).fetchLike.mock.calls.length, 0);
  expect(fetcher.mock.calls.filter(([url]) => String(url).includes("/host/"))).toHaveLength(tunneled);
  expect(fetcher.mock.calls.filter(([url]) => String(url).includes("socket-ticket"))).toEqual([]);
  const restored = createRemoteHostStore().getState();
  expect(restored.activeHostId).toBe(remoteHostKey(relayOrigin, "machine-b"));
  expect(restored.hosts[remoteHostKey(relayOrigin, "machine-a")].deviceToken).toBe("machine-a-token");
  expect(restored.hosts[remoteHostKey(relayOrigin, "machine-b")].deviceToken).toBe("machine-b-token");
});

it("requests a new target-bound ticket for every terminal dial without exposing the token", async () => {
  const fetcher = vi.fn(async () => new Response(JSON.stringify({ ticket: `ticket-${fetcher.mock.calls.length}` })));
  vi.stubGlobal("fetch", fetcher);
  const host = { hostId: "a", name: "A", address: "https://relay.example", machineId: "machine-a", relayOrigin: "https://relay.example", transport: "relay" as const, authStatus: "paired" as const, online: true };
  const base = hostTransportUrl(host, host.relayOrigin);
  const first = await remoteSocketUrl(base, "/api/v1/terminal/session-a", "secret");
  const second = await remoteSocketUrl(base, "/api/v1/terminal/session-a", "secret");
  expect(first).toBe("wss://relay.example/host/machine-a/api/v1/terminal/session-a?ticket=ticket-1");
  expect(second).toContain("ticket=ticket-2");
  expect(fetcher).toHaveBeenCalledWith(`${base}/api/v1/socket-ticket`, {
    method: "POST", headers: { Authorization: "Bearer secret", "Content-Type": "application/json" },
    body: JSON.stringify({ target: "/api/v1/terminal/session-a" }), signal: expect.any(AbortSignal),
  });
});

it("never includes device token or token/access_token parameters in socket URLs for direct or relay transports", async () => {
  const fetcher = vi.fn(async (url: string | Request) => {
    const targetUrl = String(url instanceof Request ? url.url : url);
    if (targetUrl.includes("/api/v1/socket-ticket")) {
      return new Response(JSON.stringify({ ticket: "regression-ticket-123", expiresAt: 9999999999 }), {
        status: 200,
        headers: { "Content-Type": "application/json" },
      });
    }
    return new Response("not found", { status: 404 });
  });
  vi.stubGlobal("fetch", fetcher);

  const deviceToken = "super-secret-device-token-xyz";
  const transports = [
    { name: "relay transport", baseUrl: "https://relay.example/host/machine-a", target: "/api/v1/events" },
    { name: "direct transport", baseUrl: "http://192.168.1.9:8787", target: "/api/v1/events" },
    { name: "direct terminal", baseUrl: "http://192.168.1.9:8787", target: "/api/v1/terminal/session-1" },
    { name: "relay terminal", baseUrl: "https://relay.example/host/machine-a", target: "/api/v1/terminal/session-1" },
  ];

  for (const { name, baseUrl, target } of transports) {
    const socketUrl = await remoteSocketUrl(baseUrl, target, deviceToken);
    const parsed = new URL(socketUrl);

    expect(socketUrl, `${name} must not contain device token`).not.toContain(deviceToken);
    expect(parsed.searchParams.has("token"), `${name} must not contain token query param`).toBe(false);
    expect(parsed.searchParams.has("access_token"), `${name} must not contain access_token query param`).toBe(false);
    expect(parsed.searchParams.get("ticket"), `${name} must contain ticket query param`).toBe("regression-ticket-123");
  }
});

it("migrates a single-host inventory and its scoped token without borrowing an origin-wide token", () => {
  localStorage.setItem("ferryx_remote_token", "unrelated-token");
  localStorage.setItem("ferryx_remote_token_old-a", "a-token");
  localStorage.setItem(REMOTE_HOST_STORAGE_KEY, JSON.stringify({
    hostId: "old-a", machineId: "a", displayName: "A", relayOrigin: "https://relay.example",
  }));
  const store = createRemoteHostStore();
  const key = remoteHostKey("https://relay.example", "a");
  expect(store.getState().hosts[key].deviceToken).toBe("a-token");
  store.upsertHost({ machineId: "b", displayName: "B", relayOrigin: "https://relay.example", deviceToken: null, lastSeenAt: null, directHints: [] });
  expect(store.getState().hosts[remoteHostKey("https://relay.example", "b")].deviceToken).toBeNull();
  store.setHosts([]);
  expect(store.getState().hosts[key].deviceToken).toBe("a-token");
});

it("ignores pairing fragments, filters query hints and keeps transport on the relay", async () => {
  // QR pairing is retired: a #pair= fragment is inert and only query hints are read.
  localStorage.setItem(`ferryx_remote_token_local:${window.location.origin}`, "paired");
  window.history.replaceState(null, "", "/?hints=" + encodeURIComponent("http://192.168.1.20:8787,https://evil.example") + "#pair=123456");
  // The real gateway health route is unauthenticated and returns only { status, version }.
  // It therefore cannot prove the responder owns the paired machine identity.
  const fetcher = vi.fn(async (url: string, _init?: RequestInit) => {
    if (url.endsWith("/api/v1/health")) {
      return new Response(JSON.stringify({ status: "ok", version: "0.1.0" }), { status: 200 });
    }
    return workspace();
  });
  vi.stubGlobal("fetch", ticketed(fetcher));
  vi.stubGlobal("WebSocket", EventSocket);
  await act(async () => { render(<RemoteApp />); });
  expect(fetcher.mock.calls.some(([url]) => url.includes("pair/exchange"))).toBe(false);
  expect(fetcher.mock.calls.some(([url]) => url.includes("evil.example"))).toBe(false);
  expect(localStorage.getItem(`ferryx_remote_direct_candidates_local:${window.location.origin}`)).not.toContain("evil.example");

  // A reachable-but-unverified LAN hint must NOT capture the terminal transport: a
  // health 200 proves reachability only, so the credential-bearing transport stays
  // on the relay origin.
  await act(async () => {});
  await act(async () => {
    openRemoteTerminalView();
  });
  expect(screen.getByTestId("terminal-transport").textContent).toBe(window.location.origin);

  // A browser page runs no direct-route probe at all (the authenticated route race is native
  // mobile only), so nothing, credential-bearing or not, reaches the unverified LAN hint.
  expect(fetcher.mock.calls.some(([url]) => String(url).includes("192.168.1.20"))).toBe(false);
  const healthCalls = fetcher.mock.calls.filter(([url]) => String(url).endsWith("/api/v1/health"));
  for (const [url, requestInit] of healthCalls as unknown as [string, RequestInit][]) {
    expect(new Headers(requestInit?.headers).get("Authorization")).toBeNull();
    expect(String(url)).not.toContain("paired");
  }

  await act(async () => { screen.getByTestId("terminal-transport").click(); });
  expect(screen.getByTestId("terminal-transport").textContent).toBe(window.location.origin);
  expect(EventSocket.instances.at(-1)?.url).toContain(window.location.host);
});

it("remoteSocketUrl throws structured SocketTicketError distinguishing authoritative 401/403 from 5xx", async () => {
  let status = 401;
  const fetcher = vi.fn(async () => new Response("Ticket denied", { status }));
  vi.stubGlobal("fetch", fetcher);

  const baseUrl = "https://relay.example";
  await expect(remoteSocketUrl(baseUrl, "/api/v1/terminal/session", "tok"))
    .rejects.toMatchObject({ name: "SocketTicketError", status: 401, isAuthDenial: true });

  status = 403;
  await expect(remoteSocketUrl(baseUrl, "/api/v1/terminal/session", "tok"))
    .rejects.toMatchObject({ name: "SocketTicketError", status: 403, isAuthDenial: true });

  status = 500;
  await expect(remoteSocketUrl(baseUrl, "/api/v1/terminal/session", "tok"))
    .rejects.toMatchObject({ name: "SocketTicketError", status: 500, isAuthDenial: false });
  expect(new SocketTicketError(401)).toBeInstanceOf(Error);
});
