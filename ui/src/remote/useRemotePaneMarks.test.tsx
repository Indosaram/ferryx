// Viewing a pane on the phone clears its mark on the owner, by episode, and nothing else does.
import { act, cleanup, render, renderHook, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import { worktreeActivityKey } from "../components/sidebar/sidebarModel";
import type { PaneMark, PaneMarkRead } from "../lib/workspaceView";
import { RemoteApp } from "./RemoteApp";
import type { SidebarFetch } from "./remoteSidebarSource";
import { useRemotePaneMarks, WORKSPACE_VIEW_CAPABILITY, type RemotePaneMarksInput } from "./useRemotePaneMarks";
import { useRemoteSidebarModel, type RemoteSidebarMachine } from "./useRemoteSidebarModel";

vi.mock("./chat/MobileChatWorkspace", () => ({ MobileChatWorkspace: () => <div /> }));
vi.mock("./RemoteTerminal", () => ({ RemoteTerminal: () => <div /> }));

const ROOT = "/repos/alpha";
const ROW = worktreeActivityKey("alpha", ROOT);
const mark = (episodeId: string, leafId = "leaf"): PaneMark => ({ leafId, episodeId, state: "unread" });

type Write = { workspaceId: string; baseRevision: number; read: PaneMarkRead[] };

/** One owner with the gateway's compare-and-set view route and its change event. */
function fakeOwner(marks: PaneMark[]) {
  let view = { workspaceId: "alpha", revision: 1, marks };
  const handlers = new Set<(frame: unknown) => void>();
  const writes: Write[] = [];
  const reads: string[] = [];
  const answer = (status: number, body: unknown) => ({ status, body: JSON.stringify(body) });
  const change = (next: PaneMark[]) => {
    view = { ...view, revision: view.revision + 1, marks: next };
    for (const handler of handlers) handler({ type: "inventoryInvalidated", workspaceId: "alpha", payload: { workspaceId: "alpha" } });
  };
  const put = (write: Write) => {
    if (write.baseRevision !== view.revision) return answer(409, { view, conflict: true });
    change(view.marks.map((row) => write.read.some((read) => read.leafId === row.leafId && read.episodeId === row.episodeId)
      ? { ...row, readAt: 1 }
      : row));
    return answer(200, { view });
  };
  const owner = {
    writes,
    reads,
    get marks() {
      return view.marks;
    },
    change: (next: PaneMark[]) => act(() => change(next)),
    put,
    /** Replaceable: how the owner answers a write. */
    onWrite: async (write: Write) => put(write),
  };
  const layouts: Record<string, unknown> = {
    main: { tabs: [{ paneTree: {
      type: "split",
      first: { type: "leaf", leafId: "leaf", backendSessionId: "s1" },
      second: { type: "leaf", leafId: "other", backendSessionId: "s2" },
    } }] },
  };
  const fetchLike: SidebarFetch = async (path, init) => {
    if (init?.method === "PUT" && path === "/api/v1/workspace/view") {
      const write = JSON.parse(init.body ?? "") as Write;
      writes.push(write);
      return owner.onWrite(write);
    }
    const url = new URL(path, "http://owner.invalid");
    reads.push(url.pathname);
    switch (url.pathname) {
      case "/api/v1/workspace/sidebar": return answer(200, { model: null });
      case "/api/v1/workspace/projects": return answer(200, { projects: [{ workspaceId: "alpha", repoRoot: ROOT, availability: "ready" }] });
      case "/api/v1/workspace/worktrees": return answer(200, { worktrees: [{ path: ROOT }] });
      case "/api/v1/workspace/view": return answer(200, { view });
      case "/api/v1/workspace/layout": return answer(200, { layout: layouts[url.searchParams.get("worktreeKey") ?? ""] ?? { tabs: [] } });
      default: return answer(404, {});
    }
  };
  const machine: RemoteSidebarMachine = {
    machineId: "m1", platform: "unknown", label: "Studio", fetchLike, inventory: null, selection: null, connectionId: "1",
    subscribe: (handler) => {
      handlers.add(handler);
      return () => handlers.delete(handler);
    },
  };
  return Object.assign(owner, { machine });
}

type Owner = ReturnType<typeof fakeOwner>;

const show = (owner: Owner, over: Partial<RemotePaneMarksInput> = {}) => renderHook(() => useRemotePaneMarks({
  machine: owner.machine, selection: { workspaceId: "alpha", worktreeSlug: null }, sessionId: "s1", supported: true, viewing: true, ...over,
}));

const setVisibility = (state: "visible" | "hidden") => act(() => {
  Object.defineProperty(document, "visibilityState", { configurable: true, value: state });
  document.dispatchEvent(new Event("visibilitychange"));
});
const viewReads = (owner: Owner) => owner.reads.filter((path) => path === "/api/v1/workspace/view").length;
const layoutReads = (owner: Owner) => owner.reads.filter((path) => path === "/api/v1/workspace/layout").length;
/** Drains the chain of already settled requests. */
const settle = () => act(async () => {});

afterEach(() => {
  cleanup();
  Reflect.deleteProperty(document, "visibilityState");
  localStorage.clear();
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

describe("useRemotePaneMarks", () => {
  it("clears a viewed pane's mark on the owner and in this device's sidebar", async () => {
    const owner = fakeOwner([mark("done:1"), mark("done:9", "other")]);
    const machines = [owner.machine];
    const sidebar = renderHook(() => useRemoteSidebarModel({ machines }));
    const unread = () => sidebar.result.current[0]?.model?.signals?.unreadWorktreeKeys ?? {};
    await waitFor(() => expect(unread()).toEqual({ [ROW]: true }));

    const first = show(owner);

    await waitFor(() => expect(owner.marks).toEqual([{ ...mark("done:1"), readAt: 1 }, mark("done:9", "other")]));
    expect(owner.writes).toEqual([{ workspaceId: "alpha", baseRevision: 1, read: [{ leafId: "leaf", episodeId: "done:1" }] }]);
    expect(unread()).toEqual({ [ROW]: true });

    // The row stays unread for its other pane until that one is viewed too.
    first.unmount();
    show(owner, { sessionId: "s2" });
    await waitFor(() => expect(unread()).toEqual({}));
  });

  it("leaves an episode that arrived after the pane was left unread", async () => {
    const owner = fakeOwner([mark("done:1")]);
    let release!: () => void;
    const held = new Promise<void>((resolve) => { release = resolve; });
    owner.onWrite = async (write) => {
      await held;
      return owner.put(write);
    };
    show(owner);
    await waitFor(() => expect(owner.writes).toHaveLength(1));

    setVisibility("hidden");
    owner.change([mark("done:2")]);
    release();
    await settle();

    expect(owner.writes).toHaveLength(1);
    expect(owner.marks).toEqual([mark("done:2")]);
  });

  it("asks nothing of an owner without the capability", async () => {
    const owner = fakeOwner([mark("done:1")]);
    show(owner, { supported: false });
    await settle();

    expect(owner.reads).toEqual([]);
    expect(owner.writes).toEqual([]);
  });

  it("writes nothing when the viewed pane has no unread mark", async () => {
    const owner = fakeOwner([{ ...mark("done:1"), readAt: 1 }, mark("done:9", "other")]);
    show(owner);
    await waitFor(() => expect(layoutReads(owner)).toBeGreaterThan(0));
    await settle();

    expect(owner.writes).toEqual([]);
  });

  it("does not repeat a refused write when the owner reports another change", async () => {
    vi.spyOn(console, "warn").mockImplementation(() => {});
    const owner = fakeOwner([mark("done:1")]);
    owner.onWrite = async () => ({ status: 403, body: "{}" });
    show(owner);
    await waitFor(() => expect(owner.writes).toHaveLength(1));
    const before = viewReads(owner);

    owner.change([mark("done:1"), mark("done:9", "other")]);
    await waitFor(() => expect(viewReads(owner)).toBeGreaterThan(before));
    await settle();

    expect(owner.writes).toHaveLength(1);
    expect(owner.marks[0]).toEqual(mark("done:1"));
  });

  it("does not clear a mark while the app is in the background or another screen is shown", async () => {
    const owner = fakeOwner([mark("done:1")]);
    show(owner, { viewing: false });
    setVisibility("hidden");
    show(owner);
    owner.change([mark("done:2")]);
    await settle();
    expect(owner.reads).toEqual([]);
    expect(owner.writes).toEqual([]);

    setVisibility("visible");

    await waitFor(() => expect(owner.marks).toEqual([{ ...mark("done:2"), readAt: 1 }]));
  });
});

describe("RemoteApp", () => {
  it("clears the mark of the session it opens on", async () => {
    const owner = fakeOwner([mark("done:1")]);
    localStorage.setItem("ferryx_remote_token", "test-token");
    vi.stubGlobal("WebSocket", class {
      readyState = 1;
      send() {}
      close() {}
    });
    const tokens: (string | null)[] = [];
    vi.stubGlobal("fetch", vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = new URL(String(input instanceof Request ? input.url : input), "http://owner.invalid");
      const respond = (body: unknown) => new Response(JSON.stringify(body), { status: 200 });
      if (url.pathname.endsWith("/api/v1/capabilities")) {
        return respond({ apiVersion: 1, machineId: "m1", daemonEpoch: "42", referenceOwnerId: "owner", capabilities: [WORKSPACE_VIEW_CAPABILITY] });
      }
      if (url.pathname.endsWith("/api/v1/workspace/state")) {
        return respond({ activeContext: {
          workspaceId: "alpha", worktreeSlug: null, worktreeLabel: "main", activeTabId: "tab",
          activeTerminal: { sessionId: "s1", title: "claude", running: true },
          terminalTabs: [{ id: "tab", sessionId: "s1", label: "claude", agentType: "claude", activityState: "idle", worktreeLabel: "main" }],
        } });
      }
      if (!/\/api\/v1\/workspace\/(sidebar|projects|worktrees|view|layout)$/.test(url.pathname)) return respond({});
      if (init?.method === "PUT") tokens.push(new Headers(init.headers).get("Authorization"));
      const answer = await owner.machine.fetchLike!(url.pathname + url.search, {
        method: init?.method,
        body: typeof init?.body === "string" ? init.body : undefined,
      });
      return new Response(answer.body as string, { status: answer.status });
    }));

    render(<RemoteApp />);

    await waitFor(() => expect(owner.marks).toEqual([{ ...mark("done:1"), readAt: 1 }]));
    expect(owner.writes).toHaveLength(1);
    expect(tokens).toEqual(["Bearer test-token"]);
  });
});
