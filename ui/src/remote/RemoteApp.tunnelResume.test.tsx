import { hasRemoteWorkspaceHeader, openRemoteTerminalView } from "./testOpenTerminal";
import "@testing-library/jest-dom/vitest";
import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi, type Mock } from "vitest";
import { RemoteApp } from "./RemoteApp";
import { openWorkspacePicker } from "./home/phoneHomeTestUtils";
import { requireSidebarRow } from "./remoteSidebarTestUtils";
import { clearStoredAccountSessionToken, storeAccountSessionToken } from "./accountSession";
import * as attachTunnelModule from "./attachTunnel";
import { TunnelError } from "./attachTunnel";
import * as accountAttachModule from "./accountAttach";
import { MACHINE_EVENTS_HIDDEN_GRACE_MS } from "./home/machineSupervisorSources";
import { remoteHostStore } from "../state/remoteHostStore";
import { deviceDiagnosticsRing } from "../lib/deviceDiagnostics";
import { TAKEOVER_PRESS_LIFETIME_MS } from "../lib/takeoverPresses";

const MACHINE = "2773ab38-d556-4a81-ae49-18a3b0fb83af";
const WS = "project-2a54aface19a497491abc9ed791fd65d";

class MockSocket {
  static readonly OPEN = 1;
  readyState = 1;
  binaryType = "arraybuffer";
  onopen: (() => void) | null = null;
  onclose: (() => void) | null = null;
  onmessage: ((event: MessageEvent) => void) | null = null;
  onerror: (() => void) | null = null;
  constructor(public url: string) {}
  send() {}
  close() {
    this.readyState = 3;
    this.onclose?.();
  }
}

function body(value: unknown) {
  return { status: 200, headers: {}, body: new TextEncoder().encode(JSON.stringify(value)) };
}

type FetchLike = (path: string, init?: { method?: string; body?: string; signal?: AbortSignal }) => Promise<unknown>;

type FakeTunnel = {
  isClosed: boolean;
  fetchLike: Mock<FetchLike>;
  openWebSocket: Mock<(path: string) => Promise<unknown>>;
  close: Mock<() => void>;
};

function makeTunnel(): FakeTunnel {
  const tunnel: FakeTunnel = {
    isClosed: false,
    fetchLike: vi.fn<FetchLike>(),
    openWebSocket: vi.fn<(path: string) => Promise<unknown>>(),
    close: vi.fn<() => void>(() => {
      tunnel.isClosed = true;
    }),
  };
  tunnel.fetchLike.mockImplementation((path: string) => {
    if (tunnel.isClosed) return Promise.reject(new Error("STREAM_CLOSED: transport has been closed"));
    if (path === "/api/v1/pair/exchange") return Promise.resolve(body({ token: "device-token-123", displayName: "omarchy" }));
    if (path === "/api/v1/workspace/projects") {
      return Promise.resolve(body({ revision: 2, completeness: "complete", projects: [{ workspaceId: WS, repoRoot: "/srv/repo", availability: "ready", revision: 1 }], unavailableWorkspaceIds: [] }));
    }
    if (path.startsWith("/api/v1/workspace/worktrees?workspaceId=")) {
      return Promise.resolve(body({ revision: 1, worktrees: [{ workspaceId: WS, identity: null, path: "/srv/repo", head: "abc1234", branch: "refs/heads/main", bare: false, detached: false, locked: null, prunable: null, managed: false }] }));
    }
    if (path === "/api/v1/sessions") {
      return Promise.resolve(body({ revision: "1", completeness: "complete", sessions: [{ workspaceId: WS, worktree: null, target: { machineId: MACHINE, sessionId: "machine-sess-1", daemonEpoch: "1" }, running: true, title: "main", agentType: "maho" }] }));
    }
    return Promise.resolve({ status: 404, headers: {}, body: new Uint8Array(0) });
  });
  tunnel.openWebSocket.mockImplementation((path: string) =>
    tunnel.isClosed ? Promise.reject(new Error("STREAM_CLOSED: transport has been closed")) : Promise.resolve(new MockSocket(path)),
  );
  return tunnel;
}

/** Signs in to an account with one computer, reached through what `openTunnel` gives. */
function signInTo(openTunnel: () => FakeTunnel) {
  storeAccountSessionToken("test-account-session-token-xyz", window.location.origin);
  globalThis.fetch = vi.fn().mockImplementation((input: RequestInfo | URL) => {
    const url = typeof input === "string" ? input : input.toString();
    if (url.endsWith("/api/account/v1/machines")) {
      return Promise.resolve(new Response(JSON.stringify([{ machineId: MACHINE, machineRecordId: "rec-1", publicKey: "pub-1", attachPublicKey: "attach-pub", relayOrigin: "https://relay.example.com", displayName: "omarchy", platform: "linux", online: true, enrollmentEpoch: "1", lastSeenAt: Date.now() }]), { status: 200 }));
    }
    if (url.includes("/grants")) {
      return Promise.resolve(new Response(JSON.stringify({ grantId: "grant-1", pairingToken: "grant-pairing-token", relayOrigin: "https://relay.example.com", machineAttachPublicKey: "attach-pub" }), { status: 200 }));
    }
    if (url.endsWith("/api/v1/attach/session")) {
      return Promise.resolve(new Response(JSON.stringify({ sessionId: "sess-alloc" }), { status: 200 }));
    }
    return Promise.resolve(new Response("Not Found", { status: 404 }));
  });
  vi.spyOn(attachTunnelModule, "openAccountTunnel").mockImplementation(async () => {
    const tunnel = openTunnel();
    return { transport: tunnel as never, close: () => tunnel.close() };
  });
  vi.spyOn(accountAttachModule, "getOrCreateAttachKey").mockResolvedValue({
    publicKey: "phone-initiator-pub-key-base64",
    privateKey: "phone-initiator-priv-key-base64",
  });
}

describe("RemoteApp account tunnel resume", () => {
  beforeEach(() => {
    vi.stubGlobal("WebSocket", MockSocket);
    clearStoredAccountSessionToken();
    localStorage.clear();
    remoteHostStore.reset();
  });

  afterEach(() => {
    vi.useRealTimers();
    cleanup();
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
    clearStoredAccountSessionToken();
    localStorage.clear();
    remoteHostStore.reset();
  });

  it("replaces a tunnel the relay dropped while the phone was in the background as soon as it is visible again", async () => {
    const tunnels: FakeTunnel[] = [];
    storeAccountSessionToken("test-account-session-token-xyz", window.location.origin);
    globalThis.fetch = vi.fn().mockImplementation((input: RequestInfo | URL) => {
      const url = typeof input === "string" ? input : input.toString();
      if (url.endsWith("/api/account/v1/machines")) {
        return Promise.resolve(new Response(JSON.stringify([{ machineId: MACHINE, machineRecordId: "rec-1", publicKey: "pub-1", attachPublicKey: "attach-pub", relayOrigin: "https://relay.example.com", displayName: "omarchy", platform: "linux", online: true, enrollmentEpoch: "1", lastSeenAt: Date.now() }]), { status: 200 }));
      }
      if (url.includes("/grants")) {
        return Promise.resolve(new Response(JSON.stringify({ grantId: "grant-1", pairingToken: "grant-pairing-token", relayOrigin: "https://relay.example.com", machineAttachPublicKey: "attach-pub" }), { status: 200 }));
      }
      if (url.endsWith("/api/v1/attach/session")) {
        return Promise.resolve(new Response(JSON.stringify({ sessionId: `sess-alloc-${tunnels.length}` }), { status: 200 }));
      }
      return Promise.resolve(new Response("Not Found", { status: 404 }));
    });
    vi.spyOn(attachTunnelModule, "openAccountTunnel").mockImplementation(async () => {
      const tunnel = makeTunnel();
      tunnels.push(tunnel);
      return { transport: tunnel as never, close: () => { tunnel.close(); } };
    });
    vi.spyOn(accountAttachModule, "getOrCreateAttachKey").mockResolvedValue({
      publicKey: "phone-initiator-pub-key-base64",
      privateKey: "phone-initiator-priv-key-base64",
    });

    // Given a worktree open on a live tunnel
    render(<RemoteApp />);
    const picker = await openWorkspacePicker();
    const row = await waitFor(() => requireSidebarRow(WS, null, picker));
    await act(async () => { fireEvent.click(row); });
    await waitFor(() => expect(hasRemoteWorkspaceHeader()).toBe(true));

    // When the relay drops every tunnel while hidden and the page becomes visible again
    for (const tunnel of tunnels) tunnel.isClosed = true;
    const openedBefore = tunnels.length;
    await act(async () => {
      document.dispatchEvent(new Event("visibilitychange"));
    });

    // Then a fresh tunnel is acquired without any user action, and no raw transport error shows
    await waitFor(() => expect(tunnels.length).toBeGreaterThan(openedBefore));
    await waitFor(() => {
      const fresh = tunnels.slice(openedBefore);
      expect(fresh.some((tunnel) => !tunnel.isClosed)).toBe(true);
    });
    expect(screen.queryByText(/STREAM_CLOSED/)).toBeNull();
  });

  it.each([
    ["at once", 0, true, null],
    ["long after it was opened", TAKEOVER_PRESS_LIFETIME_MS, false, null],
    ["as the connection breaks", 0, true, 0],
    ["as the connection breaks and somebody takes it meanwhile", 0, false, 4],
    ["as its request gets no answer for two minutes", 0, false, 0, 120_000],
  ])("names the phone as the opener of a first shell started before the host's capabilities are known, and its terminal shown %s", async (_when, waitedMs, takes, takenMeanwhile, silentMs = 0) => {
    const created: Record<string, unknown>[] = [];
    const tunnel = makeTunnel();
    const answer = tunnel.fetchLike.getMockImplementation()!;
    let isPicked = false;
    tunnel.fetchLike.mockImplementation((path: string, init?: { method?: string; body?: string }) => {
      // Nothing read before the person picks the project answers, as on a phone that just connected.
      if (path === "/api/v1/capabilities") {
        return isPicked
          ? Promise.resolve(body({ daemonEpoch: "1", capabilities: ["sessionOpenerV1"] }))
          : Promise.resolve({ status: 503, headers: {}, body: new Uint8Array(0) });
      }
      if (path === "/api/v1/sessions") {
        if (init?.method !== "POST") return Promise.resolve(body({ revision: "1", completeness: "complete", sessions: [] }));
        created.push(JSON.parse(init.body!));
        return Promise.resolve({ ...body({ workspaceId: WS, worktree: null, target: { machineId: MACHINE, sessionId: "first", daemonEpoch: "1" }, running: true, title: "main" }), status: 201 });
      }
      return answer(path, init);
    });
    storeAccountSessionToken("test-account-session-token-xyz", window.location.origin);
    globalThis.fetch = vi.fn().mockImplementation((input: RequestInfo | URL) => {
      const url = typeof input === "string" ? input : input.toString();
      if (url.endsWith("/api/account/v1/machines")) {
        return Promise.resolve(new Response(JSON.stringify([{ machineId: MACHINE, machineRecordId: "rec-1", publicKey: "pub-1", attachPublicKey: "attach-pub", relayOrigin: "https://relay.example.com", displayName: "omarchy", platform: "linux", online: true, enrollmentEpoch: "1", lastSeenAt: Date.now() }]), { status: 200 }));
      }
      if (url.includes("/grants")) {
        return Promise.resolve(new Response(JSON.stringify({ grantId: "grant-1", pairingToken: "grant-pairing-token", relayOrigin: "https://relay.example.com", machineAttachPublicKey: "attach-pub" }), { status: 200 }));
      }
      if (url.endsWith("/api/v1/attach/session")) {
        return Promise.resolve(new Response(JSON.stringify({ sessionId: "sess-alloc" }), { status: 200 }));
      }
      return Promise.resolve(new Response("Not Found", { status: 404 }));
    });
    const opened: { isClosed: boolean }[] = [];
    vi.spyOn(attachTunnelModule, "openAccountTunnel").mockImplementation(async () => {
      const transport = {
        ...tunnel,
        isClosed: false,
        openWebSocket: (path: string) => transport.isClosed
          ? Promise.reject(new TunnelError("STREAM_CLOSED", "transport has been closed"))
          : tunnel.openWebSocket(path),
        close: () => { transport.isClosed = true; },
      };
      opened.push(transport);
      return { transport: transport as never, close: () => transport.close() };
    });
    vi.spyOn(accountAttachModule, "getOrCreateAttachKey").mockResolvedValue({
      publicKey: "phone-initiator-pub-key-base64",
      privateKey: "phone-initiator-priv-key-base64",
    });

    render(<RemoteApp />);
    const picker = await openWorkspacePicker();
    const row = await waitFor(() => requireSidebarRow(WS, null, picker));
    isPicked = true;
    await act(async () => { fireEvent.click(row); });

    await waitFor(() => expect(created).toHaveLength(1));
    expect(created[0]).toMatchObject({ startup: { kind: "shell" }, opener: "viewer" });

    // A desktop that shows the new tab may have attached to it first: the person who opened it gets it, once.
    const answered: string[] = [];
    let isBroken = false;
    let brokenTerminal: HTMLElement | null = null;
    let now = 0;
    tunnel.openWebSocket.mockImplementation(async (path: string) => {
      if (path.startsWith("/api/v1/terminal/first")) {
        if (takenMeanwhile !== null && !isBroken) {
          isBroken = true;
          brokenTerminal = screen.getByTestId("remote-terminal-grid");
          if (silentMs > 0) throw new TunnelError("TIMEOUT", "no answer");
          for (const transport of opened) transport.isClosed = true;
        }
        // Nothing gets through before the page has another connection, which draws the terminal anew.
        if (silentMs === 0 && brokenTerminal?.isConnected) throw new TunnelError("STREAM_CLOSED", "transport has been closed");
        answered.push(path);
        if (takenMeanwhile !== null && !path.includes("takeover=1")) {
          throw new TunnelError("CONTROL_CONFLICT", "refused", 409, "Studio", true, takenMeanwhile);
        }
      }
      return new MockSocket(path);
    });
    await waitFor(() => expect(hasRemoteWorkspaceHeader()).toBe(true));
    now = Date.now() + waitedMs;
    vi.spyOn(Date, "now").mockImplementation(() => now);
    await act(async () => { openRemoteTerminalView(); });
    const dials = () => tunnel.openWebSocket.mock.calls.map(([path]) => String(path)).filter((path) => path.startsWith("/api/v1/terminal/first"));
    await waitFor(() => expect(dials()).not.toHaveLength(0));
    // Becoming visible, the page replaces a broken connection at once.
    if (takenMeanwhile !== null && silentMs === 0) await act(async () => { document.dispatchEvent(new Event("visibilitychange")); });
    // The minute ends while nothing draws the page again.
    if (silentMs > 0) {
      await waitFor(() => expect(isBroken).toBe(true));
      await act(async () => {});
      now += silentMs;
    }
    await waitFor(() => expect(answered).not.toHaveLength(0));
    if (takes) await waitFor(() => expect(answered.some((path) => path.includes("takeover=1"))).toBe(true));
    else if (takenMeanwhile !== null) await screen.findByTestId("remote-terminal-takeover");
    // Whether the lost takeover was carried out is not known, so the phone asks before it repeats it.
    // A plain request displaces nobody, so the page may send more of them as it replaces the connection.
    expect(answered[0].includes("takeover=1")).toBe(takes && takenMeanwhile === null);
    expect(answered.filter((path) => path.includes("takeover=1"))).toHaveLength(takes ? 1 : 0);
  });

  it("opens a first shell before the phone gives up on it when the host never says what it supports", async () => {
    const created: Record<string, unknown>[] = [];
    let isPicked = false;
    const openTunnel = () => {
      const tunnel = makeTunnel();
      const answer = tunnel.fetchLike.getMockImplementation()!;
      let isHeldUp = false;
      tunnel.fetchLike.mockImplementation((path: string, init?: { method?: string; body?: string; signal?: AbortSignal }) => {
        if (path === "/api/v1/capabilities" && !isPicked) return Promise.resolve({ status: 503, headers: {}, body: new Uint8Array(0) });
        // A tunnel answers in order: an aborted request ends for its caller, and still holds up the next.
        if (path === "/api/v1/capabilities") isHeldUp = true;
        if (isHeldUp) {
          return new Promise((_, reject) => {
            init?.signal?.addEventListener("abort", () => reject(new Error("HTTP_ABORTED")), { once: true });
          });
        }
        if (path === "/api/v1/sessions") {
          if (init?.method !== "POST") return Promise.resolve(body({ revision: "1", completeness: "complete", sessions: [] }));
          created.push(JSON.parse(init.body!));
          return Promise.resolve({ ...body({ workspaceId: WS, worktree: null, target: { machineId: MACHINE, sessionId: "first", daemonEpoch: "1" }, running: true, title: "main" }), status: 201 });
        }
        return answer(path, init);
      });
      return tunnel;
    };
    signInTo(openTunnel);

    render(<RemoteApp />);
    const picker = await openWorkspacePicker();
    const row = await waitFor(() => requireSidebarRow(WS, null, picker));
    isPicked = true;
    vi.useFakeTimers();
    await act(async () => { fireEvent.click(row); });
    await act(async () => { await vi.advanceTimersByTimeAsync(3_000); });

    // As an older host is asked, and once.
    expect(created).toHaveLength(1);
    expect(created[0]).toMatchObject({ startup: { kind: "shell" } });
    expect(created[0]).not.toHaveProperty("opener");
    await act(async () => { await vi.advanceTimersByTimeAsync(10_000); });
    expect(screen.queryByText(/didn't confirm/)).toBeNull();
    expect(created).toHaveLength(1);
  });

  it("opens a first shell when the page reads the empty worktree while the host is still being asked", async () => {
    const created: Record<string, unknown>[] = [];
    const reads: string[] = [];
    let isPicked = false;
    let isListening = false;
    let answerCapabilities = () => {};
    signInTo(() => {
      const tunnel = makeTunnel();
      const answer = tunnel.fetchLike.getMockImplementation()!;
      tunnel.openWebSocket.mockImplementation(async (path: string) => {
        if (isPicked && path === "/api/v1/events") isListening = true;
        return new MockSocket(path);
      });
      tunnel.fetchLike.mockImplementation((path: string, init?: { method?: string; body?: string }) => {
        if (isListening) reads.push(path);
        if (path === "/api/v1/capabilities") {
          if (!isPicked) return Promise.resolve({ status: 503, headers: {}, body: new Uint8Array(0) });
          return new Promise((resolve) => {
            const waiting = answerCapabilities;
            answerCapabilities = () => { waiting(); resolve(body({ daemonEpoch: "1", capabilities: ["sessionOpenerV1"] })); };
          });
        }
        if (path === "/api/v1/sessions") {
          if (init?.method !== "POST") return Promise.resolve(body({ revision: "1", completeness: "complete", sessions: [] }));
          created.push(JSON.parse(init.body!));
          return Promise.resolve({ ...body({ workspaceId: WS, worktree: null, target: { machineId: MACHINE, sessionId: "first", daemonEpoch: "1" }, running: true, title: "main" }), status: 201 });
        }
        return answer(path, init);
      });
      return tunnel;
    });

    render(<RemoteApp />);
    const picker = await openWorkspacePicker();
    const row = await waitFor(() => requireSidebarRow(WS, null, picker));
    isPicked = true;
    await act(async () => { fireEvent.click(row); });
    await waitFor(() => expect(reads).toContain("/api/v1/sessions"));
    await act(async () => {});
    expect(created).toHaveLength(0);

    await act(async () => { answerCapabilities(); });
    await waitFor(() => expect(created).toHaveLength(1));
    expect(created[0]).toMatchObject({ startup: { kind: "shell" }, opener: "viewer" });
  });

  it("reopens the events socket after a long sleep even when the old one never reported a close", async () => {
    // Given a worktree open on a live tunnel with its events socket open
    const { tunnels } = await openLiveAccountWorktree();
    const eventOpens = () => tunnels.reduce(
      (count, tunnel) => count + tunnel.openWebSocket.mock.calls.filter(([path]) => path === "/api/v1/events").length, 0);
    await waitFor(() => expect(eventOpens()).toBeGreaterThan(0));
    const start = Date.now();
    const now = vi.spyOn(Date, "now").mockReturnValue(start);
    const visibility = vi.spyOn(document, "visibilityState", "get");
    const showAfter = async (ms: number) => {
      visibility.mockReturnValue("hidden");
      await act(async () => { document.dispatchEvent(new Event("visibilitychange")); });
      now.mockReturnValue(Date.now() + ms);
      visibility.mockReturnValue("visible");
      await act(async () => { document.dispatchEvent(new Event("visibilitychange")); });
    };

    // A quick app switch keeps the socket
    const before = eventOpens();
    await showAfter(1_000);
    expect(eventOpens()).toBe(before);

    // A sleep replaces it
    await showAfter(MACHINE_EVENTS_HIDDEN_GRACE_MS);
    await waitFor(() => expect(eventOpens()).toBeGreaterThan(before));
  });

  it("marks a working session on a home that opened no worktree", async () => {
    const { tunnels } = await openLiveAccountHome();
    const sockets = () => tunnels.flatMap((tunnel) => tunnel.openWebSocket.mock.calls.flatMap(([path], index) =>
      path === "/api/v1/events" ? [tunnel.openWebSocket.mock.results[index]!.value as Promise<MockSocket>] : []));
    await waitFor(() => expect(sockets().length).toBeGreaterThan(0));
    const socket = await sockets().at(-1)!;
    await waitFor(() => expect(socket.onmessage).not.toBeNull());
    expect(screen.queryByText("Working")).toBeNull();

    const say = (state: string) => act(async () => {
      socket.onmessage!(new MessageEvent("message", {
        data: JSON.stringify({ type: "panel.session", sessionId: "machine-sess-1", state }),
      }));
    });
    await say("working");
    expect((await screen.findAllByText("Working")).length).toBeGreaterThan(0);

    await say("idle");
    await waitFor(() => expect(screen.queryByText("Working")).toBeNull());
  });

  it("a resume the relay refuses with a changed machine key names the cause and offers sign-in", async () => {
    // Given a worktree open on a live account tunnel
    const { tunnels, opened } = await openLiveAccountWorktree();

    // When the tunnel dies and the retry is refused because the machine's attach key changed
    for (const tunnel of tunnels) tunnel.isClosed = true;
    opened.mockRejectedValue(new TunnelError("MACHINE_KEY_CHANGED", "attach key mismatch"));
    await act(async () => {
      document.dispatchEvent(new Event("visibilitychange"));
    });

    // Then the strip names that cause once, and offers the one action that can fix it
    await waitFor(() => {
      expect(screen.getByTestId("remote-connection-strip")).toHaveAttribute("data-reason", "MACHINE_KEY_CHANGED");
    });
    const action = screen.getByTestId("remote-connection-reconnect");
    expect(action).toHaveAttribute("data-action", "sign-in");
    expect(action).toHaveTextContent("Sign in again");
  });

  it("a resume the relay refuses as unauthorized offers sign-in", async () => {
    // Given a worktree open on a live account tunnel
    const { tunnels, opened } = await openLiveAccountWorktree();

    // When the tunnel dies and the retry is refused because the account session is no longer valid
    for (const tunnel of tunnels) tunnel.isClosed = true;
    opened.mockRejectedValue(new TunnelError("UNAUTHORIZED", "session expired", 401));
    await act(async () => {
      document.dispatchEvent(new Event("visibilitychange"));
    });

    // Then the strip reports that cause and its action is sign-in
    await waitFor(() => {
      expect(screen.getByTestId("remote-connection-strip")).toHaveAttribute("data-reason", "UNAUTHORIZED");
    });
    expect(screen.getByTestId("remote-connection-reconnect")).toHaveAttribute("data-action", "sign-in");
  });

  it("a rate-limited resume stays quiet for its 2.5 s grace, then shows Reconnecting… with a spinner, no button, and retries automatically", async () => {
    // Given a worktree open on a live account tunnel
    const { tunnels, opened } = await openLiveAccountWorktree();
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
    const ring = deviceDiagnosticsRing();
    ring.clear();
    const refusalRecorded = () => ring.snapshot()
      .some((event) => event.kind === "tunnel_resume_probe" && event.code === "RATE_LIMITED");
    let markRecorded!: () => void;
    const recorded = new Promise<void>((resolve) => { markRecorded = resolve; });
    const record = ring.record.bind(ring);
    vi.spyOn(ring, "record").mockImplementation((raw) => {
      const stored = record(raw);
      if (refusalRecorded()) markRecorded();
      return stored;
    });

    // When the tunnel dies and the relay answers the retry with 429 and Retry-After: 5s
    for (const tunnel of tunnels) tunnel.isClosed = true;
    const callsBefore = opened.mock.calls.length;
    let refuse!: () => void;
    const refusal = new Promise<never>((_, reject) => {
      refuse = () => reject(Object.assign(new TunnelError("RATE_LIMITED", "slow down", 429), { retryAfterSeconds: 5 }));
    });
    opened.mockImplementation(() => refusal);
    await act(async () => {
      document.dispatchEvent(new Event("visibilitychange"));
    });
    // vi.waitFor advances the fake clock on every check, so it may only wait for the request,
    // never for the refusal: the grace timer must not be armed while it polls.
    await vi.waitFor(() => expect(opened.mock.calls.length).toBeGreaterThan(callsBefore));
    expect(refusalRecorded()).toBe(false);
    // The grace starts when the refusal is recorded, not when the resume began.
    await act(async () => {
      refuse();
      await recorded;
    });
    expect(refusalRecorded()).toBe(true);

    // Then a transient cause is not shown inside its grace window
    await act(async () => {
      await vi.advanceTimersByTimeAsync(2_499);
    });
    expect(screen.queryByTestId("remote-connection-strip")?.getAttribute("data-reason") ?? null).not.toBe("RATE_LIMITED");

    // Once the grace has passed it shows only the reconnecting spinner with no button
    await act(async () => {
      await vi.advanceTimersByTimeAsync(1);
    });
    const strip = screen.getByTestId("remote-connection-strip");
    expect(strip).toHaveAttribute("data-reason", "RATE_LIMITED");
    expect(strip).toHaveTextContent("Reconnecting…");
    expect(screen.getByTestId("remote-connection-spinner")).toBeInTheDocument();
    expect(screen.queryByTestId("remote-connection-reconnect")).toBeNull();

    // And the automatic retry honours retryAfterSeconds (5s total): still waiting at 4,999 ms, fires at 5,000 ms
    const callsAtGrace = opened.mock.calls.length;
    await act(async () => {
      await vi.advanceTimersByTimeAsync(2_499);
    });
    expect(opened.mock.calls.length).toBe(callsAtGrace);
    await act(async () => {
      await vi.advanceTimersByTimeAsync(1);
    });
    expect(opened.mock.calls.length).toBeGreaterThan(callsAtGrace);
  });
});

/** Opens WS on a live account tunnel; `opened` controls every later tunnel acquisition. */
async function openLiveAccountHome() {
  const tunnels: FakeTunnel[] = [];
  storeAccountSessionToken("test-account-session-token-xyz", window.location.origin);
  vi.stubGlobal("fetch", vi.fn().mockImplementation((input: RequestInfo | URL) => {
    const url = typeof input === "string" ? input : input.toString();
    if (url.endsWith("/api/account/v1/machines")) {
      return Promise.resolve(new Response(JSON.stringify([{ machineId: MACHINE, machineRecordId: "rec-1", publicKey: "pub-1", attachPublicKey: "attach-pub", relayOrigin: "https://relay.example.com", displayName: "omarchy", platform: "linux", online: true, enrollmentEpoch: "1", lastSeenAt: Date.now() }]), { status: 200 }));
    }
    if (url.includes("/grants")) {
      return Promise.resolve(new Response(JSON.stringify({ grantId: "grant-1", pairingToken: "grant-pairing-token", relayOrigin: "https://relay.example.com", machineAttachPublicKey: "attach-pub" }), { status: 200 }));
    }
    if (url.endsWith("/api/v1/attach/session")) {
      return Promise.resolve(new Response(JSON.stringify({ sessionId: `sess-alloc-${tunnels.length}` }), { status: 200 }));
    }
    return Promise.resolve(new Response("Not Found", { status: 404 }));
  }));
  const opened = vi.spyOn(attachTunnelModule, "openAccountTunnel").mockImplementation(async () => {
    const tunnel = makeTunnel();
    tunnels.push(tunnel);
    return { transport: tunnel as never, close: () => { tunnel.close(); } };
  });
  vi.spyOn(accountAttachModule, "getOrCreateAttachKey").mockResolvedValue({
    publicKey: "phone-initiator-pub-key-base64",
    privateKey: "phone-initiator-priv-key-base64",
  });
  render(<RemoteApp />);
  const picker = await openWorkspacePicker();
  const row = await waitFor(() => requireSidebarRow(WS, null, picker));
  return { tunnels, opened, row };
}

async function openLiveAccountWorktree() {
  const { tunnels, opened, row } = await openLiveAccountHome();
  await act(async () => { fireEvent.click(row); });
  await waitFor(() => expect(hasRemoteWorkspaceHeader()).toBe(true));
  return { tunnels, opened };
}
