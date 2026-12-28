import { openRemoteTerminalView } from "./testOpenTerminal";
import { act, cleanup, render, screen, waitFor } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";

import { RemoteApp } from "./RemoteApp";
import { referenceDrafts } from "./chat/referenceDraft";

vi.mock("./RemoteTerminal", () => ({
  RemoteTerminal: ({ sessionId }: { sessionId: string }) => <div data-testid="session">{sessionId}</div>,
}));

class EventSocket {
  static instances: EventSocket[] = [];
  onopen: (() => void) | null = null;
  onclose: (() => void) | null = null;
  onmessage: ((event: MessageEvent) => void) | null = null;
  close = vi.fn();
  constructor(readonly url: string) {
    EventSocket.instances.push(this);
  }
}

afterEach(() => {
  cleanup();
  vi.useRealTimers();
  vi.unstubAllGlobals();
  localStorage.clear();
  EventSocket.instances = [];
});

function ticketed(inner: typeof fetch): typeof fetch {
  return vi.fn<typeof fetch>(async (input, init) => {
    const url = String(input instanceof Request ? input.url : input);
    if (url.includes("/api/v1/socket-ticket")) {
      return new Response(JSON.stringify({ ticket: "ui-test-ticket", expiresAt: 9999999999 }), {
        status: 200,
        headers: { "Content-Type": "application/json" },
      });
    }
    return inner(input, init);
  }) as unknown as typeof fetch;
}

it("reconnects events and refreshes missed focus without losing pairing", async () => {
  // Given a paired browser that has loaded one desktop selection.
  vi.useFakeTimers();
  localStorage.setItem(`ferryx_remote_token_local:${window.location.origin}`, "paired");
  vi.stubGlobal("WebSocket", EventSocket);
  let sessionId: string | null = "before-outage";
  const fetcher = vi.fn(async () => new Response(JSON.stringify({
    activeContext: { workspaceId: "workspace", sessionId, terminalTabs: [] },
    projects: [],
    sessions: [],
  })));
  vi.stubGlobal("fetch", ticketed(fetcher));
  let unmount = () => {};
  await act(async () => { unmount = render(<RemoteApp />).unmount; });
  // Chat is the default surface: the mirrored terminal is asked for explicitly.
  // Timer-free readiness: flush the mocked state read, then read the switch synchronously.
  await act(async () => {});
  await act(async () => {
    openRemoteTerminalView();
  });
  expect(screen.getByTestId("session").textContent).toBe("before-outage");
  const first = EventSocket.instances[0];
  if (!first) throw new Error("Missing initial event socket");

  // When the socket is lost and the desktop clears focus while disconnected.
  await act(async () => { first.onclose?.(); });
  sessionId = null;
  await act(async () => { await vi.advanceTimersByTimeAsync(1000); });
  expect(EventSocket.instances).toHaveLength(2);
  const recovered = EventSocket.instances[1];
  if (!recovered) throw new Error("Missing recovered event socket");
  await act(async () => { recovered.onopen?.(); });

  // Then reconnect itself refreshes state, even without a selection event.
  expect(screen.queryByTestId("session")).toBeNull();
  expect(localStorage.getItem(`ferryx_remote_token_local:${window.location.origin}`)).toBe("paired");
  await act(async () => { recovered.onclose?.(); unmount(); });
  await act(async () => { await vi.advanceTimersByTimeAsync(10000); });
  expect(EventSocket.instances).toHaveLength(2);
});

it("event socket reconnect refreshes context without retrying selection mutations across deferred refreshed state and race", async () => {
  vi.useFakeTimers();
  localStorage.setItem(`ferryx_remote_token_local:${window.location.origin}`, "paired");
  vi.stubGlobal("WebSocket", EventSocket);

  let currentContext = { workspaceId: "ws-1", sessionId: "session-1", terminalTabs: [] };
  const fetchCalls: { url: string; method: string }[] = [];

  let resolveDeferredState: ((val: Response) => void) | null = null;
  let deferNextState = false;

  const fetcher = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input instanceof Request ? input.url : input);
    const method = init?.method ?? (input instanceof Request ? input.method : "GET");
    fetchCalls.push({ url, method });

    if (url.includes("/api/v1/workspace/state")) {
      if (deferNextState) {
        deferNextState = false;
        return new Promise<Response>((resolve) => {
          resolveDeferredState = resolve;
        });
      }
      return new Response(JSON.stringify({
        activeContext: currentContext,
        projects: [],
        sessions: [],
      }));
    }
    return new Response(JSON.stringify({
      activeContext: currentContext,
      projects: [],
      sessions: [],
    }));
  });
  vi.stubGlobal("fetch", ticketed(fetcher));

  let unmount = () => {};
  await act(async () => { unmount = render(<RemoteApp />).unmount; });
  await act(async () => {
    openRemoteTerminalView();
  });
  expect(screen.getByTestId("session").textContent).toBe("session-1");

  const firstSocket = EventSocket.instances[0];
  if (!firstSocket) throw new Error("Missing event socket");

  // Drop event socket
  await act(async () => { firstSocket.onclose?.(); });
  await act(async () => { await vi.advanceTimersByTimeAsync(1000); });
  const reconnectedSocket = EventSocket.instances[1];
  if (!reconnectedSocket) throw new Error("Missing reconnected socket");

  // Next state read on reconnect is deferred
  deferNextState = true;
  fetchCalls.length = 0;

  // Event socket reconnects and triggers background state refresh
  await act(async () => { reconnectedSocket.onopen?.(); });

  // During the deferred state read, event socket delivers a selection signal for chosen target ws-2 / session-2
  currentContext = { workspaceId: "ws-2", sessionId: "session-2", terminalTabs: [] };
  await act(async () => {
    reconnectedSocket.onmessage?.(new MessageEvent("message", {
      data: JSON.stringify({
        type: "selection",
        workspaceId: "ws-2",
        sessionId: "session-2",
      }),
    }));
  });

  // Now resolve the deferred state read with the updated chosen target
  await act(async () => {
    resolveDeferredState?.(new Response(JSON.stringify({
      activeContext: currentContext,
      projects: [],
      sessions: [],
    })));
  });

  // No duplicate POST selection mutations should be fired on reconnect
  const postSelectCalls = fetchCalls.filter((c) => c.url.includes("/api/v1/workspace/select") && c.method === "POST");
  expect(postSelectCalls).toHaveLength(0);

  const getStateCalls = fetchCalls.filter((c) => c.url.includes("/api/v1/workspace/state") && c.method === "GET");
  expect(getStateCalls.length).toBeGreaterThanOrEqual(1);

  // Mirrored terminal reflects updated target
  expect(screen.getByTestId("session").textContent).toBe("session-2");

  unmount();
});

it("gives a direct connection the ended-pane Retry and follows the pane that replaced it", async () => {
  localStorage.setItem(`ferryx_remote_token_local:${window.location.origin}`, "paired");
  vi.stubGlobal("WebSocket", EventSocket);
  const json = (body: unknown, status = 200) => new Response(JSON.stringify(body), { status });
  const row = (sessionId: string, extra: Record<string, unknown>) => ({
    target: { machineId: "direct-host", sessionId, daemonEpoch: "7" }, workspaceId: "ws-direct", sessionId, ...extra,
  });
  let selected = "s-old";
  let rows = [row("s-old", { running: false, continuity: { state: "failed", owned: true, reason: "spawnFailed" } })];
  const posts: string[] = [];
  vi.stubGlobal("fetch", ticketed(vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const path = new URL(String(input instanceof Request ? input.url : input), window.location.origin).pathname;
    if (init?.method === "POST") { posts.push(path); return json({}); }
    if (path === "/api/v1/capabilities") return json({ daemonEpoch: "7", referenceHostId: "local",
      referenceOwnerId: "owner-direct", machineId: "direct-host", capabilities: ["paneContinuityV1"] });
    if (path === "/api/v1/sessions") return json({ sessions: rows, completeness: "complete", revision: "1" });
    if (path === "/api/v1/sessions/s-old") return json({ error: { details: { replacementSessionId: "s-new" } } }, 404);
    if (path === "/api/v1/workspace/state") return json({
      activeContext: { workspaceId: "ws-direct", sessionId: selected, terminalTabs: [] }, projects: [], sessions: [],
    });
    return json({}, 404);
  }) as unknown as typeof fetch));
  render(<RemoteApp />);
  await act(async () => {});
  act(() => { openRemoteTerminalView(); });

  const retry = await screen.findByRole("button", { name: "Retry" });
  await act(async () => { retry.click(); });
  expect(posts).toContain("/api/v1/sessions/s-old/restore");

  const draft = (backendSessionId: string) => ({
    target: { hostId: "local", ownerId: "owner-direct", epoch: "7", backendSessionId },
  });
  referenceDrafts.set(draft("s-old"), "half-written");
  selected = "s-new";
  rows = [row("s-new", { running: true })];
  const events = EventSocket.instances[EventSocket.instances.length - 1]!;
  await act(async () => {
    events.onmessage?.({ data: JSON.stringify({ type: "inventoryInvalidated", sequence: "2", payload: {} }) } as MessageEvent);
  });

  await screen.findByText("s-new", { selector: "[data-testid=session]" });
  await waitFor(() => expect(referenceDrafts.read(draft("s-new")).text).toBe("half-written"));
  expect(referenceDrafts.read(draft("s-old")).text).toBe("");
});

it.each([
  ["rejects", () => Promise.reject(new TypeError("listing refused"))],
  ["never answers", () => new Promise<Response>(() => {})],
])("keeps following the desktop when the session listing %s", async (_name, listing) => {
  localStorage.setItem(`ferryx_remote_token_local:${window.location.origin}`, "paired");
  vi.stubGlobal("WebSocket", EventSocket);
  vi.spyOn(console, "warn").mockImplementation(() => {});
  const json = (body: unknown, status = 200) => new Response(JSON.stringify(body), { status });
  let selected = "s-first";
  const asked: string[] = [];
  vi.stubGlobal("fetch", ticketed(vi.fn(async (input: RequestInfo | URL) => {
    const path = new URL(String(input instanceof Request ? input.url : input), window.location.origin).pathname;
    if (path === "/api/v1/capabilities") return json({ daemonEpoch: "7", machineId: "direct-host",
      capabilities: ["paneContinuityV1"] });
    if (path === "/api/v1/sessions") { asked.push(path); return listing(); }
    if (path === "/api/v1/workspace/state") return json({
      activeContext: { workspaceId: "ws-direct", sessionId: selected, terminalTabs: [] }, projects: [], sessions: [],
    });
    return json({}, 404);
  }) as unknown as typeof fetch));
  render(<RemoteApp />);
  await act(async () => {});
  act(() => { openRemoteTerminalView(); });
  await screen.findByText("s-first", { selector: "[data-testid=session]" });
  await waitFor(() => expect(asked.length).toBeGreaterThan(0));

  selected = "s-next";
  const events = EventSocket.instances[EventSocket.instances.length - 1]!;
  await act(async () => {
    events.onmessage?.({ data: JSON.stringify({ type: "inventoryInvalidated", sequence: "2", payload: {} }) } as MessageEvent);
  });

  await screen.findByText("s-next", { selector: "[data-testid=session]" });
});

it("opens a failed pane picked on a direct connection while the desktop stays on another", async () => {
  localStorage.setItem(`ferryx_remote_token_local:${window.location.origin}`, "paired");
  vi.stubGlobal("WebSocket", EventSocket);
  const json = (body: unknown, status = 200) => new Response(JSON.stringify(body), { status });
  const row = (sessionId: string, extra: Record<string, unknown>) => ({
    target: { machineId: "direct-host", sessionId, daemonEpoch: "7" }, workspaceId: "ws-direct", sessionId, ...extra,
  });
  const picks: string[] = [];
  vi.stubGlobal("fetch", ticketed(vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const path = new URL(String(input instanceof Request ? input.url : input), window.location.origin).pathname;
    if (path === "/api/v1/workspace/select") { picks.push(String(init?.body)); return json({}); }
    if (path === "/api/v1/capabilities") return json({ daemonEpoch: "7", machineId: "direct-host",
      capabilities: ["paneContinuityV1"] });
    if (path === "/api/v1/sessions") return json({ completeness: "complete", revision: "1", sessions: [
      row("s-live", { running: true }),
      row("s-failed", { running: false, continuity: { state: "failed", owned: true } }),
    ] });
    if (path === "/api/v1/workspace/state") return json({
      activeContext: { workspaceId: "ws-direct", sessionId: "s-live", terminalTabs: [
        { id: "live", sessionId: "s-live", label: "live" }, { id: "failed", sessionId: "s-failed", label: "broken" },
      ] }, projects: [], sessions: [],
    });
    return json({}, 404);
  }) as unknown as typeof fetch));
  render(<RemoteApp />);
  await act(async () => {});
  act(() => { openRemoteTerminalView(); });
  await screen.findByText("s-live", { selector: "[data-testid=session]" });

  const tab = await screen.findByRole("tab", { name: /broken/ });
  await act(async () => { tab.click(); });

  expect(await screen.findByRole("button", { name: "Retry" })).toBeDefined();
  expect(picks.some((body) => body.includes("s-failed"))).toBe(true);
});

/** A phone that picked a failed pane while the desktop window sits on the live tab. */
async function pickHeldPane() {
  localStorage.setItem(`ferryx_remote_token_local:${window.location.origin}`, "paired");
  vi.stubGlobal("WebSocket", EventSocket);
  const json = (body: unknown, status = 200) => new Response(JSON.stringify(body), { status });
  const row = (sessionId: string, extra: Record<string, unknown>) => ({
    target: { machineId: "direct-host", sessionId, daemonEpoch: "7" }, workspaceId: "ws-direct", sessionId, ...extra,
  });
  const desktop = { tabId: "live", sessionId: "s-live", liveLabel: "live", heldSessionId: "s-failed" };
  let rows = [
    row("s-live", { running: true }), row("s-other", { running: true }),
    row("s-failed", { running: false, continuity: { state: "failed", owned: true } }),
  ];
  vi.stubGlobal("fetch", ticketed(vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const path = new URL(String(input instanceof Request ? input.url : input), window.location.origin).pathname;
    if (init?.method === "POST") return json({});
    if (path === "/api/v1/capabilities") return json({ daemonEpoch: "7", machineId: "direct-host",
      capabilities: ["paneContinuityV1"] });
    if (path === "/api/v1/sessions") return json({ sessions: rows, completeness: "complete", revision: "1" });
    if (path === "/api/v1/workspace/state") return json({
      activeContext: { workspaceId: "ws-direct", sessionId: desktop.sessionId, tabId: desktop.tabId, terminalTabs: [
        { id: "live", sessionId: "s-live", label: desktop.liveLabel },
        { id: "other", sessionId: "s-other", label: "other" },
        { id: "failed", sessionId: desktop.heldSessionId, label: "broken" },
      ] }, projects: [], sessions: [],
    });
    return json({}, 404);
  }) as unknown as typeof fetch));
  render(<RemoteApp />);
  await act(async () => {});
  act(() => { openRemoteTerminalView(); });
  await screen.findByText("s-live", { selector: "[data-testid=session]" });
  const tab = await screen.findByRole("tab", { name: /broken/ });
  await act(async () => { tab.click(); });
  await screen.findByRole("button", { name: "Retry" });

  /** The desktop publishes, and the phone re-reads it. */
  const report = async (change: Partial<typeof desktop>, nextRows = rows) => {
    Object.assign(desktop, change);
    rows = nextRows;
    const events = EventSocket.instances[EventSocket.instances.length - 1]!;
    await act(async () => {
      events.onmessage?.({ data: JSON.stringify({ type: "inventoryInvalidated", sequence: "2", payload: {} }) } as MessageEvent);
    });
  };
  return { report, row };
}

const shownSession = (id: string) => screen.findByText(id, { selector: "[data-testid=session]" });

it("keeps a picked held pane through a report that still names the old tab", async () => {
  const { report } = await pickHeldPane();

  await report({ liveLabel: "renamed" });

  await screen.findByRole("tab", { name: /renamed/ });
  expect(screen.getByRole("button", { name: "Retry" })).toBeDefined();
});

it("follows the desktop again once it switches tabs after a held pick", async () => {
  const { report } = await pickHeldPane();

  await report({ tabId: "other", sessionId: "s-other" });

  await shownSession("s-other");
  expect(screen.queryByRole("button", { name: "Retry" })).toBeNull();
});

it("resumes following after Retry restores the pane and the desktop shows it", async () => {
  const { report, row } = await pickHeldPane();
  await act(async () => { screen.getByRole("button", { name: "Retry" }).click(); });

  await report({ tabId: "failed", sessionId: "s-new", heldSessionId: "s-new" }, [
    row("s-live", { running: true }), row("s-other", { running: true }),
    row("s-new", { running: true, continuity: { state: "restored", owned: true, recoveredFrom: "s-failed" } }),
  ]);
  await shownSession("s-new");
  await report({ tabId: "live", sessionId: "s-live" });

  await shownSession("s-live");
});
