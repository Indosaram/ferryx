import { act, renderHook, waitFor } from "@testing-library/react";
import { useState } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";

import { inventorySessionsFor, parseSessionsPayload, rememberLayoutPlaces, type RemoteSessionInventory } from "./remoteSessionInventory";
import type { SharedTabPane } from "./remoteSidebarSource";
import type { RemoteSidebarMachine } from "./useRemoteSidebarModel";
import { arrangeBySharedLayout, nameBySharedLayout, useSharedTabPanes } from "./useSharedTabPanes";

const leaf = (id: string) => ({ type: "leaf", leafId: `leaf-${id}`, backendSessionId: id });
const tab = (label: string, paneTree: object) => ({ id: label, kind: "terminal", label, pinned: false, paneTree });

describe("shared tab panes on a phone", () => {
  it("follow the shared order and names, and keep a session no layout names", () => {
    const tabs = [{ sessionId: "loose", label: "a" }, { sessionId: "second", label: "b" }, { sessionId: "first", label: "c", unnamed: true as const }];
    expect(arrangeBySharedLayout(tabs, [{ sessionId: "first", label: "Build (2)" }, { sessionId: "second", label: "Terminal" }, { sessionId: "gone", label: "x" }]))
      .toEqual([{ sessionId: "first", label: "Build", tabLabel: "Build", unnamed: true }, { sessionId: "second", label: "b" }, { sessionId: "loose", label: "a" }]);
  });

  it.each([{}, { split: true as const }])("name a pane by its tab only where the pane has no name of its own (%o)", (split) => {
    const tabs = [{ sessionId: "named", label: "vim" }, { sessionId: "bare", label: "Terminal" }];
    expect(arrangeBySharedLayout(tabs, [{ sessionId: "bare", label: "Build", ...split }, { sessionId: "named", label: "Build", ...split }]))
      .toEqual([{ sessionId: "bare", label: "Build", tabLabel: "Build" }, { sessionId: "named", label: "vim" }]);
  });

  it("name a tab nobody named as a desktop does, and an agent by itself", () => {
    const tabs = [
      { sessionId: "shell", label: "bash · project", unnamed: true as const },
      { sessionId: "branch", label: "bash · project", unnamed: true as const },
      { sessionId: "agent", label: "Claude", agentType: "claude", unnamed: true as const },
    ];
    expect(arrangeBySharedLayout(tabs, [{ sessionId: "shell", label: "Terminal" }, { sessionId: "branch", label: "main" }, { sessionId: "agent", label: "Terminal" }])
      .map(({ label }) => label)).toEqual(["Terminal", "main", "Claude"]);
  });

  it("put the name a person gave a tab over every pane's own, split or not", () => {
    const tabs = [{ sessionId: "one", label: "vim" }, { sessionId: "two", label: "Terminal" }, { sessionId: "three", label: "bun test" }];
    const logs = { label: "zsh", givenName: "~/logs" };
    expect(arrangeBySharedLayout(tabs, [{ sessionId: "one", ...logs, split: true }, { sessionId: "two", ...logs, split: true }, { sessionId: "three", label: "zsh", givenName: "Tests" }]))
      .toEqual([{ sessionId: "one", label: "~/logs", givenName: "~/logs" }, { sessionId: "two", label: "~/logs", givenName: "~/logs" }, { sessionId: "three", label: "Tests", givenName: "Tests" }]);
  });

  it("name the rows of sessions that have no tab on screen", () => {
    const options = [{ sessionId: "one", sessionLabel: "zsh" }, { sessionId: "two", sessionLabel: "zsh" }, { sessionId: null }];
    expect(nameBySharedLayout(options, [{ sessionId: "one", label: "zsh", givenName: "Tests" }, { sessionId: "two", label: "Build" }]))
      .toEqual([{ sessionId: "one", sessionLabel: "Tests", givenName: "Tests" }, options[1], options[2]]);
  });

  it("are read again when another device changes the layout of this project", async () => {
    let tabs = [tab("one", leaf("one"))];
    const fetchLike = vi.fn(async (path: string) => ({
      status: 200,
      body: new TextEncoder().encode(JSON.stringify({ layout: { tabs: path.includes("worktreeKey=main") ? tabs : [] } })),
    }));
    let emit: (frame: unknown) => void = () => {};
    const machine = {
      machineId: "mac", connectionId: "1", fetchLike,
      subscribe: (handler: (frame: unknown) => void) => { emit = handler; return () => {}; },
    } as unknown as RemoteSidebarMachine;
    const selection = { workspaceId: "ws", worktreeSlug: null };
    const { result } = renderHook(() => {
      const [panes, setPanes] = useState<readonly SharedTabPane[]>([]);
      useSharedTabPanes(machine, selection, setPanes);
      return panes;
    });
    await waitFor(() => expect(result.current).toEqual([{ sessionId: "one", label: "one" }]));

    tabs = [tab("split", { type: "split", direction: "horizontal", ratio: 0.5, first: leaf("two"), second: leaf("one") })];
    const reads = fetchLike.mock.calls.length;
    act(() => emit(JSON.stringify({ type: "workspaceLayoutChanged", workspaceId: "other" })));
    expect(fetchLike).toHaveBeenCalledTimes(reads);
    act(() => emit(JSON.stringify({ type: "workspaceLayoutChanged", workspaceId: "ws" })));
    await waitFor(() => expect(result.current).toEqual(
      [{ sessionId: "two", label: "split", split: true }, { sessionId: "one", label: "split", split: true }]));

    for (const customLabel of ["mine", ""]) {
      tabs = [{ ...tab("one", leaf("one")), ...{ customLabel } }];
      act(() => emit(JSON.stringify({ type: "workspaceLayoutChanged", workspaceId: "ws" })));
      await waitFor(() => expect(result.current).toEqual([{ sessionId: "one", label: "one", ...(customLabel ? { givenName: customLabel } : {}) }]));
    }
  });
});

describe("a session its host lists without a worktree", () => {
  /** What the host answers, and keeps answering, for a session listed while it started. */
  const listing = () => {
    const parsed = parseSessionsPayload("mac", {
      completeness: "complete",
      sessions: ["new", "root"].map((sessionId) => ({ workspaceId: "ws-places", worktree: null, sessionId, daemonEpoch: 1, running: true, cwd: "." })),
    });
    if (!parsed.ok) throw new Error(parsed.error);
    return parsed.inventory;
  };
  const shownIn = (inventory: RemoteSessionInventory, slug: string | null) =>
    inventorySessionsFor(inventory, "ws-places", slug).map((entry) => entry.sessionId).sort();

  it("is shown in the worktree whose shared layout has it", async () => {
    const before = listing();
    expect([shownIn(before, "fifth"), shownIn(before, null)]).toEqual([[], ["new", "root"]]);
    const fetchLike = vi.fn(async (_path: string) => ({
      status: 200, body: new TextEncoder().encode(JSON.stringify({ layout: { tabs: [tab("one", leaf("new"))] } })),
    }));
    const machine = {
      machineId: "mac", connectionId: "1", fetchLike, inventory: before, subscribe: () => () => {},
    } as unknown as RemoteSidebarMachine;
    const selection = { workspaceId: "ws-places", worktreeSlug: "fifth" };
    const onMisplaced = vi.fn();
    const onPanes = vi.fn();
    const { unmount } = renderHook(() => useSharedTabPanes(machine, selection, onPanes, onMisplaced));
    await waitFor(() => expect(onMisplaced).toHaveBeenCalledTimes(1));
    unmount();
    const after = listing();
    expect([shownIn(after, "fifth"), shownIn(after, null)]).toEqual([["new"], ["root"]]);

    // The main checkout's layout has it now.
    rememberLayoutPlaces("ws-places", null, ["new"]);
    expect(shownIn(listing(), null)).toEqual(["new", "root"]);
  });
});

describe("a project removed while a phone shows it", () => {
  it("is only read again, and shows no tab", async () => {
    let tabs = [tab("one", leaf("one"))];
    const fetchLike = vi.fn(async (_path: string, _init?: { method?: string }) => ({
      status: 200, body: new TextEncoder().encode(JSON.stringify({ layout: { revision: tabs.length, tabs } })),
    }));
    let emit: (frame: unknown) => void = () => {};
    const machine = {
      machineId: "mac", connectionId: "1", fetchLike,
      subscribe: (handler: (frame: unknown) => void) => { emit = handler; return () => {}; },
    } as unknown as RemoteSidebarMachine;
    const selection = { workspaceId: "ws", worktreeSlug: null };
    const { result } = renderHook(() => {
      const [panes, setPanes] = useState<readonly SharedTabPane[]>([]);
      useSharedTabPanes(machine, selection, setPanes);
      return panes;
    });
    await waitFor(() => expect(result.current).toEqual([{ sessionId: "one", label: "one" }]));
    tabs = [];
    act(() => emit(JSON.stringify({ type: "workspaceLayoutChanged", workspaceId: "ws", worktreeKey: "main", revision: "0" })));
    await waitFor(() => expect(result.current).toEqual([]));
    expect(fetchLike.mock.calls.filter(([, init]) => (init?.method ?? "GET") !== "GET")).toEqual([]);
  });
});

describe("a failed shared layout read on a phone", () => {
  afterEach(() => {
    vi.useRealTimers();
    vi.restoreAllMocks();
  });

  type Answer = { status: number; body: string } | "offline";
  const answered = (...ids: string[]): Answer =>
    ({ status: 200, body: JSON.stringify({ layout: { tabs: ids.map((id) => tab(id, leaf(id))) } }) });
  const failed: Answer = { status: 503, body: "" };
  const panes = (...ids: string[]) => ids.map((id) => ({ sessionId: id, label: id }));
  const advance = (ms: number) => act(async () => { await vi.advanceTimersByTimeAsync(ms); });

  async function mount(first: Answer) {
    vi.useFakeTimers();
    const owner = { answer: first };
    const reads: string[] = [];
    const fetchLike = vi.fn(async (path: string) => {
      reads.push(path);
      if (owner.answer === "offline") throw new Error("offline");
      return { status: owner.answer.status, body: new TextEncoder().encode(owner.answer.body) };
    });
    let emit: (frame: unknown) => void = () => {};
    const machine = {
      machineId: "mac", connectionId: "1", fetchLike,
      subscribe: (handler: (frame: unknown) => void) => { emit = handler; return () => {}; },
    } as unknown as RemoteSidebarMachine;
    const view = renderHook(({ workspaceId }) => {
      const [shown, setShown] = useState<readonly SharedTabPane[]>([]);
      const [selection, setSelection] = useState({ workspaceId, worktreeSlug: null as string | null });
      if (selection.workspaceId !== workspaceId) setSelection({ workspaceId, worktreeSlug: null });
      useSharedTabPanes(machine, selection, setShown);
      return shown;
    }, { initialProps: { workspaceId: "ws" } });
    await advance(0);
    return {
      owner, reads, view,
      changed: async () => {
        act(() => emit(JSON.stringify({ type: "workspaceLayoutChanged" })));
        await advance(0);
      },
    };
  }

  async function show(state: DocumentVisibilityState) {
    vi.spyOn(document, "visibilityState", "get").mockReturnValue(state);
    act(() => { document.dispatchEvent(new Event("visibilitychange")); });
    await advance(0);
  }

  it("is retried after 1 s, doubling to 30 s, until it succeeds", async () => {
    const { owner, reads, view } = await mount("offline");
    expect(reads).toHaveLength(1);
    let expected = 1;
    for (const delay of [1000, 2000, 4000, 8000, 16000, 30000, 30000]) {
      owner.answer = expected % 2 ? failed : "offline";
      await advance(delay - 1);
      expect(reads).toHaveLength(expected);
      await advance(1);
      expect(reads).toHaveLength(++expected);
    }
    owner.answer = answered("b", "a");
    await advance(30000);
    expect(view.result.current).toEqual(panes("b", "a"));
    await advance(600000);
    expect(reads).toHaveLength(expected + 1);
  });

  it("is not retried once the owner answers 404", async () => {
    const { reads, view } = await mount({ status: 404, body: "" });
    await advance(600000);
    expect(reads).toHaveLength(1);
    expect(view.result.current).toEqual([]);
  });

  it.each([
    ["is not JSON", "<html>"],
    ["has no layout", "{}"],
    ["has no tab list", JSON.stringify({ layout: { tabs: "gone" } })],
  ])("keeps the order shown and is retried when the answer %s", async (_case, body) => {
    const { owner, view, changed } = await mount(answered("b", "a"));
    owner.answer = { status: 200, body };
    await changed();
    expect(view.result.current).toEqual(panes("b", "a"));
    owner.answer = answered("a", "b");
    await advance(1000);
    expect(view.result.current).toEqual(panes("a", "b"));
  });

  it("is dropped when the selection changes", async () => {
    const { owner, reads, view } = await mount(failed);
    owner.answer = answered("a");
    view.rerender({ workspaceId: "next" });
    await advance(0);
    const after = reads.length;
    await advance(600000);
    expect(reads).toHaveLength(after);
    expect(reads.slice(1).every((path) => path.includes("workspaceId=next"))).toBe(true);
  });

  it.each(["an owner event", "showing the page", "a 404"])("waits 1 s again after %s", async (cause) => {
    const { owner, reads, changed } = await mount(failed);
    await advance(1000);
    await advance(2000);
    if (cause === "a 404") {
      owner.answer = { status: 404, body: "" };
      await advance(4000);
      owner.answer = failed;
      await changed();
    } else if (cause === "an owner event") await changed();
    else await show("visible");
    const before = reads.length;
    await advance(1000);
    expect(reads).toHaveLength(before + 1);
  });

  it("is read once more when the page is hidden and shown again", async () => {
    const { owner, reads, view } = await mount(answered("a"));
    owner.answer = answered("b", "a");
    await show("hidden");
    expect(reads).toHaveLength(1);
    await show("visible");
    expect(reads).toHaveLength(2);
    expect(view.result.current).toEqual(panes("b", "a"));
  });

  it("is read at once when the page is shown while a retry waits", async () => {
    const { owner, reads, view } = await mount(failed);
    await show("hidden");
    owner.answer = answered("a");
    await show("visible");
    expect(view.result.current).toEqual(panes("a"));
    await advance(600000);
    expect(reads).toHaveLength(2);
  });
});
