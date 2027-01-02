import { openRemoteChatView, openRemoteTerminalView, openRemoteSessionSwitcher } from "./testOpenTerminal";
import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";

import { chatNoAgentText, chatNoReaderText } from "../lib/chatHostRefusal";
import { RemoteApp } from "./RemoteApp";
import { findSidebarRow } from "./remoteSidebarTestUtils";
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

it("puts a draft that moves after the desktop was followed into the box, keeping what was typed since", async () => {
  localStorage.setItem(`ferryx_remote_token_local:${window.location.origin}`, "paired");
  vi.stubGlobal("WebSocket", EventSocket);
  const json = (body: unknown, status = 200) => new Response(JSON.stringify(body), { status });
  const row = (sessionId: string) => ({
    target: { machineId: "direct-host", sessionId, daemonEpoch: "7" }, workspaceId: "ws-direct", sessionId, running: true,
  });
  let selected = "s-late-old";
  let listed = Promise.resolve([row("s-late-old")]);
  vi.stubGlobal("fetch", ticketed(vi.fn(async (input: RequestInfo | URL) => {
    const path = new URL(String(input instanceof Request ? input.url : input), window.location.origin).pathname;
    if (path === "/api/v1/capabilities") return json({ daemonEpoch: "7", referenceHostId: "local",
      referenceOwnerId: "owner-late-list", machineId: "direct-host", capabilities: ["paneContinuityV1"] });
    if (path === "/api/v1/sessions") return json({ sessions: await listed, completeness: "complete", revision: "1" });
    if (path === "/api/v1/sessions/s-late-old") return json({ error: { details: { replacementSessionId: "s-late-new" } } }, 404);
    if (path === "/api/v1/workspace/state") return json({
      activeContext: { workspaceId: "ws-direct", sessionId: selected, terminalTabs: [] }, projects: [], sessions: [],
    });
    return json({}, 404);
  }) as unknown as typeof fetch));
  referenceDrafts.set({ target: { hostId: "local", ownerId: "owner-late-list", epoch: "7", backendSessionId: "s-late-old" } },
    "half-written");
  render(<RemoteApp />);
  await waitFor(() => expect(screen.getByTestId("chat-composer-textarea")).toHaveProperty("value", "half-written"));

  // The state read answers first; the session list is still on its way.
  let release!: () => void;
  listed = new Promise((resolve) => { release = () => resolve([row("s-late-new")]); });
  selected = "s-late-new";
  const events = EventSocket.instances[EventSocket.instances.length - 1]!;
  await act(async () => {
    events.onmessage?.({ data: JSON.stringify({ type: "inventoryInvalidated", sequence: "2", payload: {} }) } as MessageEvent);
  });
  await waitFor(() => expect(screen.getByTestId("chat-composer-textarea")).toHaveProperty("value", ""));
  fireEvent.change(screen.getByTestId("chat-composer-textarea"), { target: { value: "typed meanwhile" } });

  await act(async () => { release(); });

  await waitFor(() => expect(screen.getByTestId("chat-composer-textarea"))
    .toHaveProperty("value", "half-written\n\ntyped meanwhile"));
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

/** A phone that picked a failed pane while the desktop window sits on the live tab. */
async function pickHeldPane() {
  localStorage.setItem(`ferryx_remote_token_local:${window.location.origin}`, "paired");
  vi.stubGlobal("WebSocket", EventSocket);
  const json = (body: unknown, status = 200) => new Response(JSON.stringify(body), { status });
  const row = (sessionId: string, extra: Record<string, unknown>) => ({
    target: { machineId: "direct-host", sessionId, daemonEpoch: "7" }, workspaceId: "ws-direct", sessionId, ...extra,
  });
  // Its notice shows only once the phone holds the session rows, which a pick of a held pane needs.
  const live = row("s-live", { running: true, continuity: { state: "restoring", owned: true } });
  const desktop = { tabId: "live", sessionId: "s-live", liveLabel: "live", heldSessionId: "s-failed" };
  let rows = [live, row("s-other", { running: true }),
    row("s-failed", { running: false, continuity: { state: "failed", owned: true } })];
  const picks: string[] = [];
  vi.stubGlobal("fetch", ticketed(vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const path = new URL(String(input instanceof Request ? input.url : input), window.location.origin).pathname;
    if (path === "/api/v1/workspace/select") { picks.push(String(init?.body)); return json({}); }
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
  await screen.findByTestId("remote-pane-continuity");

  // A phone has no tab strip beside the terminal: its panes are in the Sessions sheet.
  const sheetRow = async (tabId: string) => {
    act(() => { openRemoteSessionSwitcher(); });
    return within(await screen.findByRole("dialog", { name: "Sessions" }))
      .findByTestId(`session-switcher-tab-${tabId}`);
  };
  const failed = await sheetRow("failed");
  await act(async () => { failed.click(); });
  await screen.findByRole("button", { name: "Retry" });

  let sequence = 1;
  /** The desktop publishes, and the phone re-reads it. */
  const report = async (change: Partial<typeof desktop>, nextRows = rows) => {
    Object.assign(desktop, change);
    rows = nextRows;
    sequence += 1;
    const events = EventSocket.instances[EventSocket.instances.length - 1]!;
    await act(async () => {
      events.onmessage?.({ data: JSON.stringify({ type: "inventoryInvalidated", sequence: String(sequence), payload: {} }) } as MessageEvent);
    });
  };
  const restored = () => [live, row("s-other", { running: true }),
    row("s-new", { running: true, continuity: { state: "restored", owned: true, recoveredFrom: "s-failed" } })];
  return { report, restored, sheetRow, picks };
}

const shownSession = (id: string) => screen.findByText(id, { selector: "[data-testid=session]" });

it("opens a failed pane picked on a direct connection while the desktop stays on another", async () => {
  const { picks } = await pickHeldPane();

  expect(screen.getByRole("button", { name: "Retry" })).toBeDefined();
  expect(picks.some((body) => body.includes("s-failed"))).toBe(true);
});

it("keeps a picked held pane through a report that still names the old tab", async () => {
  const { report, sheetRow } = await pickHeldPane();

  await report({ liveLabel: "renamed" });

  const renamed = await sheetRow("live");
  await waitFor(() => expect(renamed.textContent).toContain("renamed"));
  expect(screen.getByRole("button", { name: "Retry", hidden: true })).toBeDefined();
});

it("follows the desktop again once it switches tabs after a held pick", async () => {
  const { report } = await pickHeldPane();

  await report({ tabId: "other", sessionId: "s-other" });

  await shownSession("s-other");
  expect(screen.queryByRole("button", { name: "Retry", hidden: true })).toBeNull();
});

it("resumes following after Retry restores the pane and the desktop shows it", async () => {
  const { report, restored } = await pickHeldPane();
  await act(async () => { screen.getByRole("button", { name: "Retry" }).click(); });

  await report({ tabId: "failed", sessionId: "s-new", heldSessionId: "s-new" }, restored());
  await shownSession("s-new");
  await report({ tabId: "live", sessionId: "s-live" });

  await shownSession("s-live");
});

it("shows the restored pane of a held pick the desktop never focused", async () => {
  const { report, restored } = await pickHeldPane();
  await act(async () => { screen.getByRole("button", { name: "Retry" }).click(); });

  await report({ heldSessionId: "s-new" }, restored());

  await shownSession("s-new");
});

/** A direct phone after the computer rebooted: no desktop window has published a worktree or a tab. */
/** `queued`: the rows the host's send queue holds for every pane (only with `takesText`). */
async function openWithoutDesktop(restoreRefused = true, takesText = false, queued: readonly { id: string; text: string; state: string }[] = []) {
  localStorage.setItem(`ferryx_remote_token_local:${window.location.origin}`, "paired");
  vi.stubGlobal("WebSocket", EventSocket);
  const json = (body: unknown, status = 200) => new Response(JSON.stringify(body), { status });
  // The gateway's session row (machine_protocol::Session).
  const row = (sessionId: string, extra: Record<string, unknown>) => ({
    target: { machineId: "direct-host", sessionId, daemonEpoch: "7" }, workspaceId: "ws-direct", worktree: null,
    cwd: "/repo", cols: 80, rows: 24, startSequence: "0", endSequence: "0", ...extra,
  });
  const live = row("s-live", { running: true, continuity: { state: "restoring", owned: true } });
  // A second project, whose only pane sits in a managed worktree.
  const elsewhere = { workspaceId: "ws-other", worktree: { wsId: "ws-other", slug: "fix" }, cwd: "/other/.ferryx-worktrees/ws-other/fix" };
  const mixed = { workspaceId: "ws-other", worktree: { wsId: "ws-other", slug: "mix" }, cwd: "/other/.ferryx-worktrees/ws-other/mix" };
  let rows = [live, row("s-failed", { running: false, continuity: { state: "failed", owned: true } }),
    row("s-away", { ...elsewhere, running: false, continuity: { state: "failed", owned: true } }),
    // A worktree whose ended pane is listed before its running one.
    row("s-mix-ended", { ...mixed, running: false, agentType: "claude", continuity: { state: "failed", owned: true } }),
    row("s-mix-running", { ...mixed, running: true, agentType: "claude", providerSession: { key: "session_id", id: "prov-mix" } }),
    // A plain shell, where typed text starts a chat.
    row("s-mix-shell", { ...mixed, running: true }),
    // A pane of a worktree Ferryx does not manage; its published tab leaves the folder out.
    row("s-external", { running: true, cwd: "/elsewhere/outside" })];
  const project = (workspaceId: string, repoRoot: string) => ({ workspaceId, repoRoot, gitRoot: repoRoot,
    gitCommonDir: null, gitRemote: null, gitBranch: "main", gitHead: "111", availability: "ready", revision: "1" });
  const worktree = (workspaceId: string, path: string, slug: string | null) => ({ workspaceId,
    identity: slug ? { wsId: workspaceId, slug } : null, path, head: "111", branch: slug ?? "main", bare: false,
    detached: false, locked: null, prunable: null, managed: slug !== null, root: slug === null });
  // No desktop window is open until `openDesktop`.
  let desktop: Record<string, unknown> | null = null;
  vi.stubGlobal("fetch", ticketed(vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = new URL(String(input instanceof Request ? input.url : input), window.location.origin);
    const path = url.pathname;
    if (path.endsWith("/submit")) {
      return json({ ok: true, data: { receipt: { requestId: "r-1", target: {}, stage: "accepted" } }, requestId: "r-1" });
    }
    if (path.endsWith("/queue")) {
      const { requestId } = JSON.parse(String(init?.body ?? "{}")) as { requestId?: string };
      return json({ ok: true, data: { rows: queued }, requestId: requestId ?? "q-read" });
    }
    if (path.endsWith("/restore") && restoreRefused) return json({ error: { code: "PANE_NOT_RESTORABLE",
      message: "This pane cannot be restored.", retryable: false, requestId: "req-1",
      details: { survivorPid: 4242, survivorCommand: "codex" } } }, 409);
    if (init?.method === "POST" && path === "/api/v1/sessions") {
      return json({ sessionId: "s-started", daemonEpoch: "7", running: true }, 201);
    }
    if (init?.method === "POST") return json({});
    if (path === "/api/v1/capabilities") return json({ apiVersion: 1, schemaMajor: 1, daemonEpoch: "7", platform: "linux",
      accessScope: "machine", permission: "control", machineId: "direct-host",
      ...(takesText ? { referenceOwnerId: "owner-1" } : {}),
      capabilities: ["paneContinuityV1", "terminalContinueV1", "externalWorktreeSpawnV1", "sessionAgentLaunchV1",
        ...(takesText ? ["sendQueueV1"] : [])] });
    if (path === "/api/v1/sessions") return json({
      revision: "1", completeness: "complete", sessions: rows, unavailableWorkspaceIds: [],
    });
    // No desktop has published a sidebar, so the phone builds it from projects and worktrees.
    if (path === "/api/v1/workspace/sidebar") return json({ model: null });
    if (path === "/api/v1/workspace/projects") return json({
      revision: "1", completeness: "complete", unavailableWorkspaceIds: [],
      projects: [project("ws-direct", "/repo"), project("ws-other", "/other")],
    });
    if (path === "/api/v1/workspace/worktrees") return json({ revision: "1",
      worktrees: url.searchParams.get("workspaceId") === "ws-other"
        ? [worktree("ws-other", "/other", null), worktree("ws-other", elsewhere.cwd, "fix"),
          worktree("ws-other", mixed.cwd, "mix"), worktree("ws-other", "/other/.ferryx-worktrees/ws-other/empty", "empty")]
        : [worktree("ws-direct", "/repo", null),
          { ...worktree("ws-direct", "/elsewhere/outside", null), branch: "outside", root: false }],
    });
    if (path === "/api/v1/workspace/state") return json({
      projects: [{ workspaceId: "ws-direct", worktrees: [{ worktreeSlug: null, worktreeLabel: "main" }] }],
      activeContext: desktop ?? { workspaceId: "ws-direct", sessionId: "s-live", attentionInventory: [],
        terminalTabs: [{ id: "s-live", sessionId: "s-live", label: "Terminal" },
          { id: "s-external", sessionId: "s-external", label: "Outside" }] },
      activeWorkspaceId: "ws-direct", worktrees: [], sessions: [],
    });
    return json({}, 404);
  }) as unknown as typeof fetch));
  render(<RemoteApp />);
  await act(async () => {});
  act(() => { openRemoteTerminalView(); });
  await screen.findByTestId("remote-pane-continuity");
  const pickFromSheet = async (sessionId: string) => {
    act(() => { openRemoteSessionSwitcher(); });
    const found = await within(await screen.findByRole("dialog", { name: "Sessions" }))
      .findByTestId(`session-switcher-tab-session:${sessionId}`);
    const text = found.textContent ?? "";
    await act(async () => { found.click(); });
    return text;
  };
  const report = async (nextRows: typeof rows) => {
    rows = nextRows;
    const events = EventSocket.instances[EventSocket.instances.length - 1]!;
    await act(async () => {
      events.onmessage?.({ data: JSON.stringify({ type: "inventoryInvalidated", sequence: "2", payload: {} }) } as MessageEvent);
    });
  };
  /** A desktop window shows the running pane of worktree "mix", with the agent it runs now. */
  const openDesktop = async (agentType: string | null = "claude", sessionId = "s-mix-running") => {
    const agent = agentType ? { agentType } : {};
    desktop = { workspaceId: "ws-other", worktreeSlug: "mix", worktreeLabel: "mix", sessionId,
      tabId: "tab-mix", attentionInventory: [],
      terminalTabs: [{ id: "tab-mix", sessionId, label: "Terminal", ...agent }] };
    await report(rows.map((entry) => entry.target.sessionId === sessionId
      ? row(sessionId, { ...mixed, running: true, ...agent }) : entry));
  };
  return { row, live, elsewhere, pickFromSheet, report, openDesktop };
}

it("lists a failed pane with no desktop window and keeps a refused Retry in plain words", async () => {
  const { pickFromSheet } = await openWithoutDesktop();
  await pickFromSheet("s-failed");

  const retry = await screen.findByRole("button", { name: "Retry" });
  await act(async () => { retry.click(); });

  const refusal = await screen.findByRole("alert");
  const visible = refusal.querySelector("span")?.textContent ?? "";
  expect(visible).toContain("codex, pid 4242");
  expect(visible).not.toContain("PANE_NOT_RESTORABLE");
  const details = refusal.querySelector("details");
  expect(details).not.toBeNull();
  expect(details?.open).toBe(false);
  expect(within(refusal).getByTestId("error-detail").textContent).toContain("PANE_NOT_RESTORABLE");
});

it("retries a failed pane with no desktop window and keeps the restored pane open", async () => {
  const { row, live, report, pickFromSheet } = await openWithoutDesktop(false);
  await pickFromSheet("s-failed");
  const retry = await screen.findByRole("button", { name: "Retry" });
  await act(async () => { retry.click(); });

  await report([live, row("s-new", { running: true,
    continuity: { state: "restored", owned: true, recoveredFrom: "s-failed" } })]);

  await screen.findByText("s-new", { selector: "[data-testid=session]" });
});

it("opens, retries and keeps a failed pane of another project's worktree with no desktop", async () => {
  const { row, live, elsewhere, pickFromSheet, report } = await openWithoutDesktop(false);

  expect(await pickFromSheet("s-away")).toContain("fix");
  const retry = await screen.findByRole("button", { name: "Retry" });
  await act(async () => { retry.click(); });
  await report([live, row("s-back", { ...elsewhere, running: true,
    continuity: { state: "restored", owned: true, recoveredFrom: "s-away" } })]);

  await screen.findByText("s-back", { selector: "[data-testid=session]" });
});

it("opens a tapped worktree's held pane with no desktop", async () => {
  await openWithoutDesktop();

  await act(async () => { screen.getByRole("button", { name: "Change workspace context" }).click(); });
  const row = await findSidebarRow("ws-other", "fix");
  await act(async () => { row.click(); });

  await screen.findByRole("button", { name: "Retry" });
});

it("names the project of a pane picked with no desktop and starts the next terminal there", async () => {
  const { pickFromSheet } = await openWithoutDesktop();
  await pickFromSheet("s-away");
  await screen.findByRole("button", { name: "Retry" });

  expectPhoneTitle("fix");
  await askForTerminal();

  expect(terminalsAsked()).toEqual([expect.objectContaining({ workspaceId: "ws-other", worktreeSlug: "fix" })]);
});

/** The phone's top bar names what is open beside its picker button, which is only an icon. */
function expectPhoneTitle(title: string) {
  within(screen.getByTestId("mobile-top-bar")).getByText(title);
}

/** A phone has no tab strip: New terminal is in the More actions sheet. */
async function askForTerminal() {
  await act(async () => { fireEvent.click(screen.getByRole("button", { name: "More actions" })); });
  await act(async () => { fireEvent.click(screen.getByTestId("overflow-action-new-terminal")); });
}

/** The bodies of every new terminal asked for. */
function terminalsAsked() {
  return postedBodies().filter((body) => body.createTerminal === true);
}

/** The bodies of every agent started. */
function agentsStarted() {
  return postedBodies().filter((body) => body.startup !== undefined);
}

function postedBodies() {
  return vi.mocked(fetch).mock.calls.flatMap(([, init]) =>
    typeof init?.body === "string" ? [JSON.parse(init.body) as Record<string, unknown>] : []);
}

it("asks for the next terminal in the picked project again after an unconfirmed one", async () => {
  const { pickFromSheet } = await openWithoutDesktop();
  await pickFromSheet("s-away");
  await screen.findByRole("button", { name: "Retry" });
  vi.useFakeTimers();

  await askForTerminal();
  await act(async () => { await vi.advanceTimersByTimeAsync(6000); });
  expectPhoneTitle("fix");
  await askForTerminal();

  const there = expect.objectContaining({ workspaceId: "ws-other", worktreeSlug: "fix" });
  expect(terminalsAsked()).toEqual([there, there]);
});

it("starts the next terminal in the external worktree of a picked published tab", async () => {
  await openWithoutDesktop();
  act(() => { openRemoteSessionSwitcher(); });
  const sheet = within(await screen.findByRole("dialog", { name: "Sessions" }));
  // This row needs the worktree list, which also holds the picked tab's folder.
  await sheet.findByTestId("session-switcher-tab-session:s-away");
  await act(async () => { sheet.getByTestId("session-switcher-tab-s-external").click(); });
  await screen.findByText("s-external", { selector: "[data-testid=session]" });
  expectPhoneTitle("outside");

  await askForTerminal();

  expect(terminalsAsked()).toEqual([
    expect.objectContaining({ workspaceId: "ws-direct", worktreePath: "/elsewhere/outside" }),
  ]);
});

it("continues a picked conversation in its own project and shows the new pane", async () => {
  const { pickFromSheet } = await openWithoutDesktop();
  await pickFromSheet("s-mix-running");
  await screen.findByText("s-mix-running", { selector: "[data-testid=session]" });
  act(() => { openRemoteChatView(); });

  const fork = await screen.findByTestId("continue-in-new-pane-fork");
  await act(async () => { fork.click(); });
  act(() => { openRemoteTerminalView(); });

  await screen.findByText("s-started", { selector: "[data-testid=session]" });
  expect(agentsStarted()).toEqual([
    expect.objectContaining({ workspaceId: "ws-other", worktree: { wsId: "ws-other", slug: "mix" } }),
  ]);
});

it("starts a chat from a picked pane in its own project and shows the new pane", async () => {
  const { pickFromSheet } = await openWithoutDesktop();
  await pickFromSheet("s-mix-shell");
  await screen.findByText("s-mix-shell", { selector: "[data-testid=session]" });
  await startChatWithText();
  act(() => { openRemoteTerminalView(); });

  await screen.findByText("s-started", { selector: "[data-testid=session]" });
  expect(agentsStarted()).toEqual([
    expect.objectContaining({ workspaceId: "ws-other", worktree: { wsId: "ws-other", slug: "mix" } }),
  ]);
});

async function sendText(text: string) {
  fireEvent.change(await screen.findByTestId("chat-composer-textarea"), { target: { value: text } });
  await act(async () => { fireEvent.click(screen.getByTestId("send-button")); });
}

/** Types into a plain shell's chat, and waits until the agent it starts has a pane. */
async function startChatWithText() {
  act(() => { openRemoteChatView(); });
  await sendText("explain this repo");
  await waitFor(() => { expect(screen.getByTestId("chat-composer-textarea")).toHaveValue(""); });
  await waitFor(() => { expect(screen.queryByTestId("remote-chat-launch-status")).toBeNull(); });
}

/** The sessions typed text was delivered to. */
/** The actions this phone asked of the host's send queue, in order. */
function queueActions() {
  return vi.mocked(fetch).mock.calls.flatMap(([input, init]) => {
    const path = String(input instanceof Request ? input.url : input);
    if (!path.includes("/queue")) return [];
    const { params } = JSON.parse(String(init?.body ?? "{}")) as { params?: { action?: string } };
    return params?.action ? [params.action] : [];
  });
}

function textDeliveredTo() {
  return vi.mocked(fetch).mock.calls.flatMap(([input]) => {
    const path = String(input instanceof Request ? input.url : input);
    return path.includes("/submit") ? [/\/reference-chat\/([^/]+)\/submit/.exec(path)?.[1]] : [];
  });
}

it("sends text typed on a picked running agent to that agent", async () => {
  const { pickFromSheet } = await openWithoutDesktop(true, true);
  await pickFromSheet("s-mix-running");
  await screen.findByText("s-mix-running", { selector: "[data-testid=session]" });
  act(() => { openRemoteChatView(); });
  await sendText("carry on");

  await waitFor(() => { expect(screen.getByTestId("chat-composer-textarea")).toHaveValue(""); });
  expect(textDeliveredTo()).toEqual(["s-mix-running"]);
  expect(agentsStarted()).toEqual([]);
});

it.each(["s-away", "s-mix-ended"])("keeps text typed on the ended pane %s and offers Retry", async (sessionId) => {
  const { pickFromSheet } = await openWithoutDesktop();
  await pickFromSheet(sessionId);
  await screen.findByRole("button", { name: "Retry" });
  act(() => { openRemoteChatView(); });
  await sendText("carry on");

  expect(screen.getByTestId("chat-composer-textarea")).toHaveValue("carry on");
  await screen.findByText(/This terminal has ended, so nothing was sent\. Press Retry/);
  expect(screen.getByRole("button", { name: "Retry" })).toBeDefined();
  expect(textDeliveredTo()).toEqual([]);
  expect(agentsStarted()).toEqual([]);
});

it("keeps text typed on a retried agent pane that came back as a plain shell", async () => {
  const { row, live, pickFromSheet, report } = await openWithoutDesktop(false, true);
  await pickFromSheet("s-mix-ended");
  const retry = await screen.findByRole("button", { name: "Retry" });
  await act(async () => { retry.click(); });
  await report([live, row("s-back", { workspaceId: "ws-other", worktree: { wsId: "ws-other", slug: "mix" }, running: true,
    continuity: { state: "restored", owned: true, recoveredFrom: "s-mix-ended" } })]);
  await screen.findByText("s-back", { selector: "[data-testid=session]" });
  act(() => { openRemoteChatView(); });
  await sendText("carry on");

  expect(screen.getByTestId("chat-composer-textarea")).toHaveValue("carry on");
  await screen.findByText(chatNoAgentText());
  expect(textDeliveredTo()).toEqual([]);
  expect(agentsStarted()).toEqual([]);
});

it("keeps a second message typed before the started agent is listed", async () => {
  const { pickFromSheet } = await openWithoutDesktop();
  await pickFromSheet("s-mix-shell");
  await screen.findByText("s-mix-shell", { selector: "[data-testid=session]" });
  await startChatWithText();
  await sendText("and the tests");

  expect(screen.getByTestId("chat-composer-textarea")).toHaveValue("and the tests");
  await screen.findByText(/This terminal is still starting, so nothing was sent\./);
  expect(agentsStarted()).toHaveLength(1);
});

it("sends text to the pane of a desktop window that opens after an ended pick", async () => {
  const { pickFromSheet, openDesktop } = await openWithoutDesktop(true, true);
  await pickFromSheet("s-away");
  await screen.findByRole("button", { name: "Retry" });
  act(() => { openRemoteChatView(); });
  await openDesktop();
  await waitFor(() => { expectPhoneTitle("mix"); });
  await sendText("carry on");

  await waitFor(() => { expect(screen.getByTestId("chat-composer-textarea")).toHaveValue(""); });
  expect(textDeliveredTo()).toEqual(["s-mix-running"]);
  expect(agentsStarted()).toEqual([]);
});

/** The desktop's agent pane is on the phone's screen, picked by nobody. */
async function followDesktop(agentType: string | null, sessionId: string, queued: readonly { id: string; text: string; state: string }[] = []) {
  const opened = await openWithoutDesktop(true, true, queued);
  act(() => { openRemoteChatView(); });
  await opened.openDesktop(agentType, sessionId);
  await waitFor(() => { expectPhoneTitle("mix"); });
  return opened;
}

it("keeps text typed after the shown pane's agent quit, until a list names the agent again", async () => {
  const { openDesktop } = await followDesktop("claude", "s-mix-running");
  await openDesktop(null);
  await waitFor(() => { expect(screen.getByTestId("chat-history-warning")).toHaveTextContent(chatNoReaderText()); });
  await sendText("carry on");

  expect(screen.getByTestId("chat-composer-textarea")).toHaveValue("carry on");
  expect(screen.getByTestId("chat-composer-warning")).toHaveTextContent(chatNoAgentText());
  expect(screen.getByTestId("mobile-topbar-new-chat")).toBeEnabled();
  expect(textDeliveredTo()).toEqual([]);
  expect(agentsStarted()).toEqual([]);

  await openDesktop("claude");
  await waitFor(() => { expect(screen.queryByText(chatNoReaderText(), { exact: false })).toBeNull(); });
  await act(async () => { fireEvent.click(screen.getByTestId("send-button")); });
  await waitFor(() => { expect(screen.getByTestId("chat-composer-textarea")).toHaveValue(""); });
  expect(textDeliveredTo()).toEqual(["s-mix-running"]);
  expect(agentsStarted()).toEqual([]);
});

it("starts a chat from a shown plain shell that never had an agent", async () => {
  await followDesktop(null, "s-mix-shell");
  await sendText("explain this repo");

  await waitFor(() => { expect(agentsStarted()).toHaveLength(1); });
  expect(textDeliveredTo()).toEqual([]);
});

it("says that a queued message stays in its row when the shown pane's agent quit", async () => {
  const { openDesktop } = await followDesktop("claude", "s-mix-running", [{ id: "q1", text: "queued text", state: "queued" }]);
  await openDesktop(null);
  await waitFor(() => { expect(screen.getByTestId("chat-history-warning")).toHaveTextContent(chatNoReaderText()); });
  await act(async () => { fireEvent.click(await screen.findByTestId("queued-follow-up-send-now-q1")); });

  expect(screen.getByTestId("chat-composer-warning")).toHaveTextContent(
    "No agent is running in this terminal, so that message wasn't sent. It is still in the list by the message box.");
  expect(screen.getByTestId("queued-follow-up-q1")).toHaveTextContent("queued text");
  expect(screen.getByTestId("chat-composer-textarea")).toHaveValue("");
  expect(textDeliveredTo()).toEqual([]);
  expect(queueActions()).not.toContain("sendNow");
});

async function findDrawerRow(workspaceId: string, slug: string) {
  await act(async () => { screen.getByRole("button", { name: "Change workspace context" }).click(); });
  return findSidebarRow(workspaceId, slug);
}

it("opens a tapped worktree's running pane before its ended one with no desktop", async () => {
  await openWithoutDesktop();
  const row = await findDrawerRow("ws-other", "mix");

  await act(async () => { row.click(); });

  await screen.findByText("s-mix-running", { selector: "[data-testid=session]" });
});

it("says why an empty worktree did not open, and drops that once a pane is opened", async () => {
  const { pickFromSheet } = await openWithoutDesktop();
  const row = await findDrawerRow("ws-other", "empty");
  vi.useFakeTimers();
  await act(async () => { row.click(); });
  await act(async () => { await vi.advanceTimersByTimeAsync(6000); });
  expect(screen.getByRole("alert", { hidden: true })).toBeDefined();
  vi.useRealTimers();

  await pickFromSheet("s-failed");

  await screen.findByRole("button", { name: "Retry" });
  expect(screen.queryByRole("alert", { hidden: true })).toBeNull();
});
