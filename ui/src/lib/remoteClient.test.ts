import { afterEach, beforeEach, describe, expect, it, onTestFinished, vi } from "vitest";
import { deferred } from "../mail/app/test/deferred";
import type { TunnelWebSocket } from "../remote/attachTunnel";
import { registerRelayE2E } from "../remote/relayE2E";
import {
  clearRemoteAuthToken,
  getRemoteAuthToken,
  RemoteClient,
  setRemoteAuthToken,
  STALE_HIDDEN_SOCKET_MS,
} from "./remoteClient";

describe("remoteClient storage helpers", () => {
  beforeEach(() => {
    localStorage.clear();
  });

  it("reads canonical token when set", () => {
    localStorage.setItem("ferryx_remote_token", "test-canonical-token");
    expect(getRemoteAuthToken()).toBe("test-canonical-token");
  });

  it("reads legacy token as fallback and migrates on setRemoteAuthToken", () => {
    localStorage.setItem("rorca_remote_token", "test-legacy-token");
    expect(getRemoteAuthToken()).toBe("test-legacy-token");

    setRemoteAuthToken("test-new-token");
    expect(localStorage.getItem("ferryx_remote_token")).toBe("test-new-token");
    expect(localStorage.getItem("rorca_remote_token")).toBeNull();
    expect(getRemoteAuthToken()).toBe("test-new-token");
  });

  it("clears both canonical and legacy tokens on clearRemoteAuthToken", () => {
    localStorage.setItem("ferryx_remote_token", "canonical");
    localStorage.setItem("rorca_remote_token", "legacy");

    clearRemoteAuthToken();
    expect(localStorage.getItem("ferryx_remote_token")).toBeNull();
    expect(localStorage.getItem("rorca_remote_token")).toBeNull();
    expect(getRemoteAuthToken()).toBeNull();
  });
});

describe("RemoteClient on a relay host", () => {
  const base = "https://relay.example.com/host/machine-a";

  afterEach(() => {
    vi.unstubAllGlobals();
  });

  it("sends nothing outside the tunnel when the host has none", async () => {
    const plainFetch = vi.fn();
    vi.stubGlobal("fetch", plainFetch);

    await expect(new RemoteClient(base, "device-token").fetchJson("/api/v1/terminal/preferences"))
      .rejects.toMatchObject({ code: "REPAIR_REQUIRED" });
    expect(plainFetch).not.toHaveBeenCalled();
  });

  it("carries requests and the event stream inside the host's tunnel", async () => {
    const plainFetch = vi.fn();
    vi.stubGlobal("fetch", plainFetch);
    const opened = deferred<void>();
    const socket: TunnelWebSocket = { readyState: 1, binaryType: "arraybuffer", send: vi.fn(), close: vi.fn(),
      onopen: null, onmessage: null, onerror: null, onclose: null };
    const transport = {
      fetchLike: vi.fn(async () => ({ status: 200, headers: {}, body: new TextEncoder().encode('{"ok":true}') })),
      openWebSocket: vi.fn(async () => {
        opened.resolve(undefined);
        return socket;
      }),
    };
    const unregister = registerRelayE2E(base, transport);
    onTestFinished(unregister);
    const client = new RemoteClient(base, "device-token");
    onTestFinished(() => client.dispose());

    await expect(client.fetchJson("/api/v1/terminal/preferences")).resolves.toEqual({ ok: true });
    client.listen("session-update", vi.fn());
    await opened.promise;

    expect(transport.fetchLike).toHaveBeenCalledWith("/api/v1/terminal/preferences", expect.objectContaining({
      headers: { "Content-Type": "application/json", Authorization: "Bearer device-token" },
    }));
    expect(transport.openWebSocket).toHaveBeenCalledWith("/api/v1/events", { Authorization: "Bearer device-token" });
    expect(plainFetch).not.toHaveBeenCalled();
  });
});

describe("RemoteClient listWorktrees (P15 regression)", () => {
  beforeEach(() => {
    localStorage.clear();
    vi.restoreAllMocks();
  });

  it("forwards workspaceId in listWorktrees and returns that workspace's worktrees", async () => {
    const client = new RemoteClient("http://localhost:5173", "test-token");
    let requestedUrl = "";
    global.fetch = vi.fn().mockImplementation(async (url: string) => {
      requestedUrl = url;
      if (url === "http://localhost:5173/api/v1/workspace/worktrees?workspaceId=target-ws") {
        return {
          ok: true,
          status: 200,
          json: async () => ({
            revision: "1",
            worktrees: [
              {
                workspaceId: "target-ws",
                path: "/path/to/target-ws",
                head: "commit-1",
                branch: "refs/heads/main",
                bare: false,
                detached: false,
                locked: null,
                prunable: null,
              },
            ],
          }),
        };
      }
      return {
        ok: false,
        status: 404,
        text: async () => JSON.stringify({ error: { code: "PROJECT_NOT_FOUND" } }),
      };
    });

    const worktrees = await client.listWorktrees("target-ws");
    expect(requestedUrl).toBe("http://localhost:5173/api/v1/workspace/worktrees?workspaceId=target-ws");
    expect(worktrees).toHaveLength(1);
    expect(worktrees[0].path).toBe("/path/to/target-ws");
  });

  it("rejects when unknown workspaceId returns 404 rather than silently returning another workspace", async () => {
    const client = new RemoteClient("http://localhost:5173", "test-token");
    global.fetch = vi.fn().mockImplementation(async (url: string) => {
      if (url.includes("/api/v1/workspace/worktrees?workspaceId=unknown-ws")) {
        return {
          ok: false,
          status: 404,
          text: async () => JSON.stringify({ error: { code: "PROJECT_NOT_FOUND" } }),
        };
      }
      return {
        ok: true,
        status: 200,
        json: async () => ({
          activeWorkspaceId: "different-ws",
          worktrees: [{ path: "/path/to/different-ws" }],
        }),
      };
    });

    await expect(client.listWorktrees("unknown-ws")).rejects.toThrow("404");
  });
});

describe("RemoteClient event stream lifecycle & mobile foreground recovery", () => {
  class MockSocket {
    static readonly CONNECTING = 0;
    static readonly OPEN = 1;
    static readonly CLOSING = 2;
    static readonly CLOSED = 3;
    static instances: MockSocket[] = [];

    readonly url: string;
    readyState = MockSocket.OPEN;
    onopen: (() => void) | null = null;
    onclose: (() => void) | null = null;
    onmessage: ((event: { data: string }) => void) | null = null;
    close = vi.fn(() => {
      this.readyState = MockSocket.CLOSED;
      this.onclose?.();
    });

    constructor(url: string) {
      this.url = url;
      MockSocket.instances.push(this);
    }
  }

  let visibility: DocumentVisibilityState;

  beforeEach(() => {
    vi.useFakeTimers();
    MockSocket.instances = [];
    visibility = "visible";
    Object.defineProperty(document, "visibilityState", {
      configurable: true,
      get: () => visibility,
    });
    vi.stubGlobal("WebSocket", MockSocket);
  });

  afterEach(() => {
    Reflect.deleteProperty(document, "visibilityState");
    vi.useRealTimers();
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });

  it("deduplicates concurrent listen() ticket mints onto one WebSocket", async () => {
    let ticketCounter = 0;
    global.fetch = vi.fn().mockImplementation(async () => ({
      ok: true,
      status: 200,
      json: async () => ({ ticket: `ticket-${++ticketCounter}` }),
    }));

    const client = new RemoteClient("https://relay.example.com", "test-token");
    const unsubA = client.listen("session-update", vi.fn());
    const unsubB = client.listen("workspace-update", vi.fn());

    await vi.advanceTimersByTimeAsync(0);

    expect(global.fetch).toHaveBeenCalledTimes(1);
    expect(MockSocket.instances).toHaveLength(1);

    unsubA();
    unsubB();
    client.dispose();
  });

  it("reconnects immediately on foreground visibility instead of sitting out a 30s backoff, and replaces zombie OPEN sockets after long background sleep", async () => {
    let ticketCounter = 0;
    let failTicket = true;
    global.fetch = vi.fn().mockImplementation(async () => {
      if (failTicket) {
        return { ok: false, status: 502, text: async () => "Bad Gateway" };
      }
      return {
        ok: true,
        status: 200,
        json: async () => ({ ticket: `ticket-${++ticketCounter}` }),
      };
    });

    const client = new RemoteClient("https://relay.example.com", "test-token");
    const unsub = client.listen("session-update", vi.fn());

    await vi.advanceTimersByTimeAsync(0);
    expect(MockSocket.instances).toHaveLength(0);

    // Network recovers and page returns to foreground before backoff fires -> connects at once.
    failTicket = false;
    visibility = "hidden";
    document.dispatchEvent(new Event("visibilitychange"));
    visibility = "visible";
    document.dispatchEvent(new Event("visibilitychange"));

    await vi.advanceTimersByTimeAsync(0);
    expect(MockSocket.instances).toHaveLength(1);
    const firstSocket = MockSocket.instances[0];

    // Simulate mobile background freeze longer than STALE_HIDDEN_SOCKET_MS where OS left readyState OPEN.
    visibility = "hidden";
    document.dispatchEvent(new Event("visibilitychange"));
    vi.advanceTimersByTime(STALE_HIDDEN_SOCKET_MS + 1000);
    visibility = "visible";
    document.dispatchEvent(new Event("visibilitychange"));

    await vi.advanceTimersByTimeAsync(0);
    expect(firstSocket.close).toHaveBeenCalledTimes(1);
    expect(MockSocket.instances).toHaveLength(2);

    // A rapid online event right after the replacement socket opens must not churn it.
    const secondSocket = MockSocket.instances[1];
    secondSocket.onopen?.();
    window.dispatchEvent(new Event("online"));
    await vi.advanceTimersByTimeAsync(0);
    expect(secondSocket.close).not.toHaveBeenCalled();
    expect(MockSocket.instances).toHaveLength(2);

    unsub();
    client.dispose();
  });
});
