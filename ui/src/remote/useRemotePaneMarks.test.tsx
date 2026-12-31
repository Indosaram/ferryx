// Viewing a pane on the phone clears its mark on the owner, by episode, and nothing else does.
import { act, cleanup, render, renderHook, screen, waitFor, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import { worktreeActivityKey } from "../components/sidebar/sidebarModel";
import { PANE_CONTINUITY_CAPABILITY } from "../lib/types";
import { worktreePathDigest } from "../state/layoutSync";
import { workspaceViewStore } from "../state/workspaceViewSync";
import type { PaneMark, PaneMarkRead } from "../lib/workspaceView";
import { RemoteApp } from "./RemoteApp";
import type { RemoteSessionInventoryEntry } from "./remoteSessionInventory";
import { sessionLeafIds, type SidebarFetch } from "./remoteSidebarSource";
import { openRemoteSessionSwitcher } from "./testOpenTerminal";
import { paneSelection, useRemotePaneMarks, withWorktreePath, WORKSPACE_VIEW_CAPABILITY, type RemotePaneMarksInput } from "./useRemotePaneMarks";
import { useRemoteSidebarModel, type RemoteSidebarMachine } from "./useRemoteSidebarModel";

vi.mock("./chat/MobileChatWorkspace", () => ({ MobileChatWorkspace: () => <div /> }));
vi.mock("./RemoteTerminal", () => ({ RemoteTerminal: () => <div /> }));

const ROOT = "/repos/alpha";
const ROW = worktreeActivityKey("alpha", ROOT);
const mark = (episodeId: string, leafId = "leaf"): PaneMark => ({ leafId, episodeId, state: "unread" });

type Write = { workspaceId: string; baseRevision: number; read: PaneMarkRead[] };

type OwnerOptions = {
  workspaceId?: string;
  worktrees?: unknown[];
  /** The layout document that shows both panes. */
  shownIn?: string;
  /** What this device hears when the marks change. */
  event?: unknown;
};

/** One owner with the gateway's compare-and-set view route and its change event. */
function fakeOwner(marks: PaneMark[], {
  workspaceId = "alpha",
  worktrees = [{ path: ROOT }],
  shownIn = "main",
  event = { type: "inventoryInvalidated", workspaceId, payload: { workspaceId } },
}: OwnerOptions = {}) {
  let view = { workspaceId, revision: 1, marks };
  const handlers = new Set<(frame: unknown) => void>();
  const writes: Write[] = [];
  const reads: string[] = [];
  let answered = 0;
  const answer = (status: number, body: unknown) => ({ status, body: JSON.stringify(body) });
  const change = (next: PaneMark[]) => {
    view = { ...view, revision: view.revision + 1, marks: next };
    for (const handler of handlers) handler(event);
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
    /** Writes whose answer went out. */
    get answered() {
      return answered;
    },
    get marks() {
      return view.marks;
    },
    change: (next: PaneMark[]) => act(() => change(next)),
    put,
    /** Replaceable: how the owner answers a write. */
    onWrite: async (write: Write) => put(write),
  };
  const layouts: Record<string, unknown> = {
    [shownIn]: { tabs: [{ paneTree: {
      type: "split",
      first: { type: "leaf", leafId: "leaf", backendSessionId: "s1" },
      second: { type: "leaf", leafId: "other", backendSessionId: "s2" },
    } }] },
  };
  const fetchLike: SidebarFetch = async (path, init) => {
    if (init?.method === "PUT" && path === "/api/v1/workspace/view") {
      const write = JSON.parse(init.body ?? "") as Write;
      writes.push(write);
      const answer = await owner.onWrite(write);
      answered += 1;
      return answer;
    }
    const url = new URL(path, "http://owner.invalid");
    const asked = url.searchParams.get("workspaceId");
    reads.push(url.pathname);
    switch (url.pathname) {
      case "/api/v1/workspace/sidebar": return answer(200, { model: null });
      case "/api/v1/workspace/projects": return answer(200, { projects: [{ workspaceId, repoRoot: ROOT, availability: "ready" }] });
      case "/api/v1/workspace/worktrees": return answer(200, { worktrees });
      case "/api/v1/workspace/view": return answer(200, {
        view: asked === workspaceId ? view : { workspaceId: asked, revision: 0, marks: [] },
      });
      case "/api/v1/workspace/layout": return answer(200, {
        layout: (asked === workspaceId ? layouts[url.searchParams.get("worktreeKey") ?? ""] : null) ?? { tabs: [] },
      });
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

const show = (owner: Owner, over: Partial<RemotePaneMarksInput> = {}) => renderHook((next: Partial<RemotePaneMarksInput>) => useRemotePaneMarks({
  machine: owner.machine, selection: { workspaceId: "alpha", worktreeSlug: null }, sessionId: "s1", supported: true, viewing: true, ...next,
}), { initialProps: over });

const setVisibility = (state: "visible" | "hidden") => act(() => {
  Object.defineProperty(document, "visibilityState", { configurable: true, value: state });
  document.dispatchEvent(new Event("visibilitychange"));
});
const viewReads = (owner: Owner) => owner.reads.filter((path) => path === "/api/v1/workspace/view").length;
const layoutReads = (owner: Owner) => owner.reads.filter((path) => path === "/api/v1/workspace/layout").length;
/** Every episode written so far, in order: a later write proves which earlier ones never happened. */
const writtenEpisodes = (owner: Owner) => owner.writes.flatMap((write) => write.read.map((read) => read.episodeId));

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
    await waitFor(() => expect(owner.answered).toBe(1));
    expect(owner.marks).toEqual([mark("done:2")]);

    setVisibility("visible");
    await waitFor(() => expect(owner.marks).toEqual([{ ...mark("done:2"), readAt: 1 }]));
    expect(writtenEpisodes(owner)).toEqual(["done:1", "done:2"]);
  });

  it("asks nothing of an owner without the capability", async () => {
    const owner = fakeOwner([mark("done:1")]);
    const { rerender } = show(owner, { supported: false });
    owner.change([mark("done:2")]);
    // Following an owner asks it at once, so nothing is still on its way here.
    expect(owner.reads).toEqual([]);

    rerender({ supported: true });
    await waitFor(() => expect(owner.marks).toEqual([{ ...mark("done:2"), readAt: 1 }]));
    expect(owner.writes).toHaveLength(1);
  });

  it("writes nothing when the viewed pane has no unread mark", async () => {
    const owner = fakeOwner([{ ...mark("done:1"), readAt: 1 }, mark("done:9", "other")]);
    show(owner);
    await waitFor(() => expect(layoutReads(owner)).toBeGreaterThan(0));

    owner.change([mark("done:2"), mark("done:9", "other")]);
    await waitFor(() => expect(owner.answered).toBeGreaterThan(0));
    expect(writtenEpisodes(owner)).toEqual(["done:2"]);
  });

  it("leaves the views this window shows to the shared store", async () => {
    const follow = vi.spyOn(workspaceViewStore, "follow");
    const owner = fakeOwner([mark("done:1")]);
    const { unmount } = show(owner);
    await waitFor(() => expect(writtenEpisodes(owner)).toEqual(["done:1"]));
    unmount();
    expect(follow).not.toHaveBeenCalled();
    follow.mockRestore();
  });

  it("reads a layout that could not be read again on the owner's next event", async () => {
    vi.spyOn(console, "warn").mockImplementation(() => {});
    const owner = fakeOwner([mark("done:1")]);
    const { fetchLike, subscribe } = owner.machine;
    const handlers = new Set<(frame: unknown) => void>();
    let refused = 0;
    let broken = true;
    const machine: RemoteSidebarMachine = {
      ...owner.machine,
      fetchLike: async (...args: Parameters<SidebarFetch>) => {
        if (!broken || !String(args[0]).includes("/workspace/layout")) return fetchLike!(...args);
        refused += 1;
        throw new Error("lost");
      },
      subscribe: (handler: Parameters<typeof subscribe>[0]) => {
        handlers.add(handler as (frame: unknown) => void);
        return subscribe(handler);
      },
    };
    show(owner, { machine });
    await waitFor(() => expect(console.warn).toHaveBeenCalledTimes(1));
    expect(refused).toBeGreaterThan(0);
    expect(owner.writes).toEqual([]);

    // The marks did not change, so only the failed read asks for this.
    broken = false;
    act(() => {
      for (const handler of handlers) handler({ type: "inventoryInvalidated", workspaceId: "beta", payload: { workspaceId: "beta" } });
    });
    await waitFor(() => expect(writtenEpisodes(owner)).toEqual(["done:1"]));
  });

  it("does not repeat a refused write when the owner reports another change", async () => {
    vi.spyOn(console, "warn").mockImplementation(() => {});
    const owner = fakeOwner([mark("done:1")]);
    owner.onWrite = async () => ({ status: 403, body: "{}" });
    show(owner);
    await waitFor(() => expect(owner.answered).toBe(1));
    const before = layoutReads(owner);

    // The other pane's mark makes the hook look the panes up again.
    owner.change([mark("done:1"), mark("done:9", "other")]);
    await waitFor(() => expect(layoutReads(owner)).toBeGreaterThan(before));
    expect(owner.marks[0]).toEqual(mark("done:1"));

    owner.change([mark("done:2"), mark("done:9", "other")]);
    await waitFor(() => expect(owner.answered).toBeGreaterThan(1));
    expect(writtenEpisodes(owner)).toEqual(["done:1", "done:2"]);
  });

  it("does not clear a mark while the app is in the background or another screen is shown", async () => {
    const owner = fakeOwner([mark("done:1")]);
    show(owner, { viewing: false });
    setVisibility("hidden");
    show(owner);
    owner.change([mark("done:2")]);
    expect(owner.reads).toEqual([]);

    setVisibility("visible");

    await waitFor(() => expect(owner.marks).toEqual([{ ...mark("done:2"), readAt: 1 }]));
    expect(owner.writes).toHaveLength(1);
  });

  it.each([
    ["a managed", `${ROOT}/.ferryx-worktrees/alpha/fix`, { wsId: "alpha", slug: "fix" }],
    ["an external", "/elsewhere/side", undefined],
  ])("clears the mark of a main checkout pane that moved into %s worktree's folder", async (_kind, path, identity) => {
    const worktrees = [{ path: ROOT }, { path, identity }];
    const owner = fakeOwner([mark("done:1")], { worktrees });
    const machines = [owner.machine];
    const sidebar = renderHook(() => useRemoteSidebarModel({ machines }));
    await waitFor(() => expect(sidebar.result.current[0]?.state).toBe("ok"));
    const selection = paneSelection({
      machineId: "m1", workspaceId: "alpha", worktreeSlug: null, worktreeLabel: null, cwd: path, sessionId: "s1",
      daemonEpoch: null, title: null, running: true, agentType: null, providerSessionId: null, activityState: null,
    }, null, sidebar.result.current[0])!;
    expect(selection).toEqual(identity
      ? { workspaceId: "alpha", worktreeSlug: "fix", worktreePath: path }
      : { workspaceId: "alpha", worktreeSlug: null, worktreePath: path });

    show(owner, { selection });

    await waitFor(() => expect(owner.marks).toEqual([{ ...mark("done:1"), readAt: 1 }]));
    expect(owner.writes).toHaveLength(1);

    // The first layout that holds the pane ends the search.
    const direct = fakeOwner([], { worktrees, shownIn: identity ? "wt:fix" : "main" });
    expect(await sessionLeafIds(direct.machine.fetchLike!, selection, "s1")).toEqual(new Set(["leaf"]));
    expect(layoutReads(direct)).toBe(1);
  });

  it("reads an SSH target's marks again when the desktop republishes its sidebar", async () => {
    const owner = fakeOwner([], { workspaceId: "ssh:box", event: { type: "sidebarChanged", payload: { revision: 2 } } });
    show(owner, { selection: { workspaceId: "ssh:box", worktreeSlug: null } });
    await waitFor(() => expect(viewReads(owner)).toBeGreaterThan(0));

    owner.change([mark("done:1")]);

    await waitFor(() => expect(owner.marks).toEqual([{ ...mark("done:1"), readAt: 1 }]));
  });
});

describe("paneSelection", () => {
  it("names the external worktree that holds the pane's folder, else the selection", async () => {
    const owner = fakeOwner([], { worktrees: [{ path: ROOT }, { path: "/elsewhere/side" }] });
    const machines = [owner.machine];
    const sidebar = renderHook(() => useRemoteSidebarModel({ machines }));
    await waitFor(() => expect(sidebar.result.current[0]?.state).toBe("ok"));
    const selection = { workspaceId: "beta", worktreeSlug: "old" };
    const entry: RemoteSessionInventoryEntry = {
      machineId: "m1", workspaceId: "alpha", worktreeSlug: null, worktreeLabel: null, cwd: "/elsewhere/side/src", sessionId: "s1",
      daemonEpoch: null, title: null, running: true, agentType: null, providerSessionId: null, activityState: null,
    };

    expect(paneSelection(entry, selection, sidebar.result.current[0]))
      .toEqual({ workspaceId: "alpha", worktreeSlug: null, worktreePath: "/elsewhere/side" });
    expect(paneSelection(undefined, selection, sidebar.result.current[0])).toEqual(selection);
  });

  it("names the managed worktree that holds the folder of a pane without a slug", async () => {
    const path = `${ROOT}/.ferryx-worktrees/alpha/fix`;
    const owner = fakeOwner([], { worktrees: [{ path: ROOT }, { path, identity: { wsId: "alpha", slug: "fix" } }] });
    const machines = [owner.machine];
    const sidebar = renderHook(() => useRemoteSidebarModel({ machines }));
    await waitFor(() => expect(sidebar.result.current[0]?.state).toBe("ok"));
    const entry: RemoteSessionInventoryEntry = {
      machineId: "m1", workspaceId: "alpha", worktreeSlug: null, worktreeLabel: null, cwd: `${path}/src`, sessionId: "s1",
      daemonEpoch: null, title: null, running: true, agentType: null, providerSessionId: null, activityState: null,
    };

    expect(paneSelection(entry, null, sidebar.result.current[0]))
      .toEqual({ workspaceId: "alpha", worktreeSlug: "fix", worktreePath: path });
  });

  it.each([
    ["a folder another project id left", ".ferryx-worktrees/old/fix", "fix"],
    ["a slug no key can hold", ".ferryx-worktrees/alpha/fix/login", "fix/login"],
  ])("reads the document of the folder for %s", async (_kind, folder, worktreeSlug) => {
    const path = `${ROOT}/${folder}`;
    const worktrees = [{ path: ROOT }, { path, identity: { wsId: "alpha", slug: worktreeSlug } }];
    const owner = fakeOwner([], { worktrees, shownIn: `ext:${worktreePathDigest(path)}` });
    const machines = [owner.machine];
    const sidebar = renderHook(() => useRemoteSidebarModel({ machines }));
    await waitFor(() => expect(sidebar.result.current[0]?.state).toBe("ok"));
    const selection = withWorktreePath({ workspaceId: "alpha", worktreeSlug }, sidebar.result.current[0])!;
    expect(await sessionLeafIds(owner.machine.fetchLike!, selection, "s1")).toEqual(new Set(["leaf"]));
  });
});

/** The app on a direct pairing with `owner`. */
function openApp(owner: Owner, activeContext: unknown, sessions: unknown[]) {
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
      return respond({ apiVersion: 1, machineId: "m1", daemonEpoch: "42", referenceOwnerId: "owner",
        capabilities: [WORKSPACE_VIEW_CAPABILITY, PANE_CONTINUITY_CAPABILITY] });
    }
    if (url.pathname.endsWith("/api/v1/workspace/state")) return respond({ activeContext });
    if (url.pathname.endsWith("/api/v1/sessions")) {
      return respond({ revision: "1", completeness: "complete", unavailableWorkspaceIds: [], sessions });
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
  return tokens;
}

describe("RemoteApp", () => {
  it("clears the mark of the session it opens on", async () => {
    const owner = fakeOwner([mark("done:1")]);
    const tokens = openApp(owner, {
      workspaceId: "alpha", worktreeSlug: null, worktreeLabel: "main", activeTabId: "tab",
      activeTerminal: { sessionId: "s1", title: "claude", running: true },
      terminalTabs: [{ id: "tab", sessionId: "s1", label: "claude", agentType: "claude", activityState: "idle", worktreeLabel: "main" }],
    }, []);

    await waitFor(() => expect(owner.marks).toEqual([{ ...mark("done:1"), readAt: 1 }]));
    expect(owner.writes).toHaveLength(1);
    expect(tokens).toEqual(["Bearer test-token"]);
  });

  it("clears the mark of a pane picked in another project with no desktop window", async () => {
    const path = `${ROOT}/.ferryx-worktrees/alpha/fix`;
    const owner = fakeOwner([mark("done:1")], {
      worktrees: [{ path: ROOT }, { path, identity: { wsId: "alpha", slug: "fix" } }], shownIn: "wt:fix",
    });
    const row = (sessionId: string, workspaceId: string, slug: string | null, cwd: string) => ({
      target: { machineId: "m1", sessionId, daemonEpoch: "42" }, workspaceId,
      worktree: slug ? { wsId: workspaceId, slug } : null, cwd, running: true,
    });
    // No window has published a tab, so the phone's context stays on the first project.
    openApp(owner, {
      workspaceId: "beta", sessionId: "s-first", terminalTabs: [{ id: "s-first", sessionId: "s-first", label: "Terminal" }],
    }, [row("s-first", "beta", null, "/repos/beta"), row("s1", "alpha", "fix", path)]);
    await screen.findByRole("button", { name: "More actions" });
    act(() => { openRemoteSessionSwitcher(); });
    const picked = await within(await screen.findByRole("dialog", { name: "Sessions" }))
      .findByTestId("session-switcher-tab-session:s1");
    expect(owner.writes).toEqual([]);

    await act(async () => { picked.click(); });

    await waitFor(() => expect(owner.marks).toEqual([{ ...mark("done:1"), readAt: 1 }]));
    expect(owner.writes).toEqual([{ workspaceId: "alpha", baseRevision: 1, read: [{ leafId: "leaf", episodeId: "done:1" }] }]);
  });
});
