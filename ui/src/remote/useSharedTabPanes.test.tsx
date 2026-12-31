import { act, renderHook, waitFor } from "@testing-library/react";
import { useState } from "react";
import { describe, expect, it, vi } from "vitest";

import type { SharedTabPane } from "./remoteSidebarSource";
import type { RemoteSidebarMachine } from "./useRemoteSidebarModel";
import { arrangeBySharedLayout, useSharedTabPanes } from "./useSharedTabPanes";

const leaf = (id: string) => ({ type: "leaf", leafId: `leaf-${id}`, backendSessionId: id });
const tab = (label: string, paneTree: object) => ({ id: label, kind: "terminal", label, pinned: false, paneTree });

describe("shared tab panes on a phone", () => {
  it("follow the shared order and names, and keep a session no layout names", () => {
    const tabs = [{ sessionId: "loose", label: "a" }, { sessionId: "second", label: "b" }, { sessionId: "first", label: "c" }];
    expect(arrangeBySharedLayout(tabs, [{ sessionId: "first", label: "Build" }, { sessionId: "second", label: "Terminal" }, { sessionId: "gone", label: "x" }]))
      .toEqual([{ sessionId: "first", label: "Build" }, { sessionId: "second", label: "b" }, { sessionId: "loose", label: "a" }]);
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
    await waitFor(() => expect(result.current).toEqual([{ sessionId: "two", label: null }, { sessionId: "one", label: null }]));
  });
});
